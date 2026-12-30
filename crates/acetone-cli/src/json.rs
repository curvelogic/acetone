//! Shared machine-readable (`--json`) output for the read commands.
//!
//! **Stability:** the JSON *shape* emitted here is deliberately NOT a
//! stability commitment pre-1.0 and may change at any minor release, with the
//! change noted in the CHANGELOG (acetone-lk1: the CLI is its own product
//! surface, spec §7, and is not covered by the ADR-0046 library freeze —
//! see `STABILITY.md`). Pin your acetone version if you script against exact
//! field names or nesting.
//!
//! All emission goes through `serde_json`, so string escaping is correct: it
//! handles quotes, backslashes and the C0 controls (`< 0x20`). But
//! `serde_json` leaves DEL (`0x7f`), the C1 range (`0x80..=0x9f`) and the
//! bidirectional formatting overrides (Trojan source) raw, and
//! graph property values, labels and commit messages are attacker-writable
//! (a hostile clone). To meet the same terminal-safety bar the human paths
//! meet with `sanitise_line` — and that the query engine's JSON path meets in
//! `json_string` (Phase 2 security review MINOR-1; bidi added in 7bn.19) —
//! [`emit_json`] escapes those remaining characters to `\u…` on the way out. The escapes
//! round-trip: a JSON parser reads `` back to the original byte.

use acetone_core::cypher::exec::value::Value as QueryValue;
use acetone_core::model::Value;
pub use acetone_core::model::json::to_json as value_to_json;
use acetone_core::model::json::{TYPE_MEMBER, float_to_json};
use serde_json::{Value as Json, json};

use crate::output::outln;

/// Print a JSON value as pretty-printed text (one document, trailing
/// newline), through the pipe-safe `outln!` macro.
pub fn emit_json(value: &Json) {
    outln!("{}", pretty(value));
}

/// A JSON document as acetone writes it: indented, and safe to show.
pub(crate) fn pretty(value: &Json) -> String {
    escape_residual_controls(&format!("{value:#}"))
}

/// Whether `serde_json`'s serialiser leaves this character raw where it is
/// unsafe to reach the terminal: DEL (`0x7f`), the C1 range (`0x80..=0x9f`),
/// and the bidirectional formatting overrides (Trojan source). The C0 controls
/// (`< 0x20`) `serde_json` already escapes inside strings, and it never emits a
/// raw C0 in structure except the pretty-printer's layout newlines — which we
/// must keep — so this deliberately excludes them. The bidi characters never
/// occur in JSON structure either, only in string content, so replacing them
/// document-wide is safe.
fn is_residual_unsafe(c: char) -> bool {
    c == '\u{7f}' || ('\u{80}'..='\u{9f}').contains(&c) || crate::value::is_bidi_control(c)
}

/// Escape the characters `serde_json` leaves raw yet unsafe for the terminal
/// ([`is_residual_unsafe`]) as `\uXXXX`. Those characters never occur in JSON
/// structure, so replacing them across the whole document is safe, keeps it
/// valid, and round-trips (a parser reads `` back to the original character).
/// The pretty-printer's structural newlines and indentation are untouched.
pub(crate) fn escape_residual_controls(text: &str) -> String {
    if !text.chars().any(is_residual_unsafe) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if is_residual_unsafe(c) {
            out.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// How deep a value may nest and still be written as JSON. The engine stops a
/// query that nests lists and maps 256 deep, and a node in the innermost one
/// adds at most what a record can hold, so no result meets this limit: it
/// keeps the recursion here bounded whatever the engine does.
const MAX_NESTING: usize = 512;

/// A value nests too deep to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooDeep;

impl std::fmt::Display for TooDeep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a value nested more than {MAX_NESTING} deep cannot be written as JSON"
        )
    }
}

impl std::error::Error for TooDeep {}

/// Whether [`query_to_json`] can write `value`.
pub fn check_nesting(value: &QueryValue) -> Result<(), TooDeep> {
    fn fits(value: &QueryValue, room: usize) -> bool {
        match value {
            QueryValue::List(items) => room > 0 && items.iter().all(|item| fits(item, room - 1)),
            QueryValue::Map(entries) => {
                room > 0 && entries.values().all(|entry| fits(entry, room - 1))
            }
            QueryValue::Node(node) => {
                room > 0 && node.properties.values().all(|value| fits(value, room - 1))
            }
            _ => true,
        }
    }
    if fits(value, MAX_NESTING) {
        Ok(())
    } else {
        Err(TooDeep)
    }
}

/// A query's value as JSON. A stored value has the one form every part of
/// acetone writes ([`value_to_json`]). A map is an object; one with a key
/// `$type` is `{"$type": "map", "entries": {…}}`, so that no map can pass for
/// a stored value.
pub fn query_to_json(value: &QueryValue) -> Result<Json, TooDeep> {
    check_nesting(value)?;
    Ok(convert(value))
}

fn convert(value: &QueryValue) -> Json {
    let object = |entries: &std::collections::BTreeMap<String, QueryValue>| {
        Json::Object(
            entries
                .iter()
                .map(|(name, value)| (name.clone(), convert(value)))
                .collect(),
        )
    };
    match value {
        QueryValue::Null => Json::Null,
        QueryValue::Bool(b) => Json::Bool(*b),
        QueryValue::Int(i) => Json::from(*i),
        QueryValue::Float(f) => float_to_json(*f),
        QueryValue::String(s) => Json::String(s.clone()),
        QueryValue::List(items) => Json::Array(items.iter().map(convert).collect()),
        QueryValue::Map(entries) if entries.contains_key(TYPE_MEMBER) => {
            json!({ TYPE_MEMBER: "map", "entries": object(entries) })
        }
        QueryValue::Map(entries) => object(entries),
        QueryValue::Node(node) => {
            json!({ "labels": node.labels, "properties": object(&node.properties) })
        }
        QueryValue::Relationship(rel) => json!({ "type": rel.rel_type }),
        QueryValue::Path(path) => json!({ "length": path.rels.len() }),
        QueryValue::Stored(stored) => value_to_json(stored),
    }
}

/// A key tuple as a JSON array of its element values.
pub fn key_tuple_to_json(key: &[Value]) -> Json {
    Json::Array(key.iter().map(value_to_json).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use acetone_core::model::Date;

    #[test]
    fn a_query_value_has_the_form_of_the_stored_value() {
        let date = Value::Date(Date { days: 19_000 });
        let bytes = Value::Bytes(vec![0xde, 0xad]);
        let key = QueryValue::List(vec![
            QueryValue::Stored(date.clone()),
            QueryValue::Stored(bytes.clone()),
            QueryValue::Float(1e15),
            QueryValue::Float(f64::INFINITY),
        ]);
        assert_eq!(
            query_to_json(&key),
            Ok(key_tuple_to_json(&[
                date,
                bytes,
                Value::Float(1e15),
                Value::Float(f64::INFINITY)
            ]))
        );
    }

    #[test]
    fn a_map_never_passes_for_a_stored_value() {
        let map = |name: &str| {
            QueryValue::Map([(name.to_owned(), QueryValue::String("date".into()))].into())
        };
        assert_eq!(query_to_json(&map("type")), Ok(json!({ "type": "date" })));
        assert_eq!(
            query_to_json(&map("$type")),
            Ok(json!({ "$type": "map", "entries": { "$type": "date" } }))
        );
    }

    #[test]
    fn a_value_nested_too_deep_is_an_error() {
        let nested = |depth: usize| {
            (0..depth).fold(QueryValue::Int(1), |value, _| QueryValue::List(vec![value]))
        };
        assert!(query_to_json(&nested(MAX_NESTING)).is_ok());
        assert_eq!(query_to_json(&nested(MAX_NESTING + 1)), Err(TooDeep));
    }

    #[test]
    fn residual_pass_escapes_c1_del_and_bidi_but_keeps_layout() {
        // serde_json leaves DEL, the C1 range and the bidirectional overrides
        // raw in string content; the residual pass must escape all three while
        // preserving the pretty-printer's structural newlines and indentation.
        let doc = serde_json::to_string_pretty(&json!({
            "subject": "safe\u{202e}reversed\u{202c}\u{7f}\u{85}",
        }))
        .unwrap();
        let escaped = escape_residual_controls(&doc);

        // None of the dangerous characters survive raw.
        for c in ['\u{202e}', '\u{202c}', '\u{7f}', '\u{85}'] {
            assert!(!escaped.contains(c), "{c:?} leaked raw");
        }
        // Their escaped forms are present, and the result still parses.
        assert!(escaped.contains("\\u202e"));
        assert!(escaped.contains("\\u007f"));
        // Structural layout (newline + indentation) is untouched.
        assert!(escaped.contains("\n  \"subject\""));
        let reparsed: Json = serde_json::from_str(&escaped).unwrap();
        assert_eq!(
            reparsed["subject"],
            json!("safe\u{202e}reversed\u{202c}\u{7f}\u{85}")
        );
    }

    #[test]
    fn clean_document_is_returned_unchanged() {
        let doc = serde_json::to_string_pretty(&json!({ "os": "linux 👩‍👧" })).unwrap();
        assert_eq!(escape_residual_controls(&doc), doc);
    }
}
