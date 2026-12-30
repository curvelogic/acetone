//! Property-value parsing and display for the plumbing commands.
//!
//! A key, `--prop` or `--disc` argument is a Cypher literal, as `--param` is
//! (ADR-0114). If the schema declares a type for the property, the coercion
//! table that import uses (ADR-0101) then makes the literal a value of it.

use acetone_core::model::Value;
use acetone_core::model::schema::PropertyType;
use anyhow::{Result, anyhow, bail};

/// Read one CLI argument as a Cypher literal, by the grammar of `--param`: a
/// bare word is an error, never silently a string (ADR-0114). A property
/// declared as `declared` then makes it a value of its type.
pub fn read_literal(raw: &str, declared: Option<PropertyType>) -> Result<Value> {
    let value = literal(acetone_core::cypher::parse_literal(raw)?)?;
    typed(value, declared)
}

/// `value`, read from an argument, as the type that its property declares.
pub fn typed(value: Value, declared: Option<PropertyType>) -> Result<Value> {
    let Some(declared) = declared else {
        return Ok(value);
    };
    let is_text = matches!(value, Value::String(_));
    declared.coerce(value).map_err(|e| {
        if declared == PropertyType::String && !is_text {
            anyhow!("{e} — quote text, even if it is all digits: \"007\"")
        } else {
            e.into()
        }
    })
}

/// `value` as one that can be stored. The parser bounds the depth, so this may
/// recurse.
fn literal(value: acetone_core::cypher::exec::Value) -> Result<Value> {
    use acetone_core::cypher::exec::Value as Literal;
    Ok(match value {
        Literal::Null => Value::Null,
        Literal::Bool(b) => Value::Bool(b),
        Literal::Int(n) => Value::Int(n),
        // The grammar has no word for infinity, so this was a number.
        Literal::Float(x) if x.is_infinite() => bail!("a number does not fit a 64-bit float"),
        Literal::Float(x) => Value::Float(x),
        Literal::String(s) => Value::String(s),
        Literal::List(items) => Value::List(items.into_iter().map(literal).collect::<Result<_>>()?),
        _ => bail!("a map cannot be stored as a property value"),
    })
}

/// Split a `KEY=VALUE` argument on its first `=`, for `--prop`/`--trailer`.
/// Errors with the offending argument quoted, not a parser Debug dump.
pub fn parse_kv<'a>(raw: &'a str, flag: &str) -> Result<(&'a str, &'a str)> {
    match raw.split_once('=') {
        Some((key, value)) if !key.is_empty() => Ok((key, value)),
        _ => bail!("invalid {flag} argument {raw:?}: expected KEY=VALUE"),
    }
}

/// Bidirectional / directional-formatting control characters that reorder how
/// the surrounding text is displayed without being [`char::is_control`]
/// (Unicode "Trojan Source", CVE-2021-42574). A hostile-clone commit subject,
/// property value or branch name could otherwise rearrange what the terminal
/// shows, so a line reads differently from the bytes it holds. These have no
/// legitimate use in visible content, so they are escaped everywhere
/// repository-controlled text reaches the terminal — matching the identifier
/// renderer, whose `{:?}` already escapes them.
///
/// Scope is deliberately the *directional* set only, not zero-width or other
/// format (Cf) characters: those enable invisibility/homoglyph confusion (a
/// lesser, non-reordering concern) and escaping them would mangle legitimate
/// data such as emoji zero-width-joiner sequences in property values.
pub(crate) fn is_bidi_control(c: char) -> bool {
    matches!(c,
        '\u{061C}'                     // ARABIC LETTER MARK
        | '\u{200E}' | '\u{200F}'      // LEFT-TO-RIGHT / RIGHT-TO-LEFT MARK
        | '\u{202A}'..='\u{202E}'      // LRE, RLE, PDF, LRO, RLO
        | '\u{2066}'..='\u{2069}'      // LRI, RLI, FSI, PDI
    )
}

/// Whether a character must be escaped before it reaches the terminal in
/// repository-controlled text: the C0/C1/DEL controls ([`char::is_control`])
/// plus the bidirectional formatting characters ([`is_bidi_control`]).
pub(crate) fn is_unsafe_for_display(c: char) -> bool {
    c.is_control() || is_bidi_control(c)
}

/// Zero-width / invisible format characters (acetone-0ds): rendered with no
/// glyph, they enable identifier spoofing by invisibility — `Host` and
/// `Ho<ZWSP>st` display identically while naming different labels, branches
/// or property keys. Unlike the bidi set they have legitimate uses in
/// *values* (emoji ZWJ sequences, soft hyphenation), so they are escaped
/// only on identifier-shaped output ([`sanitise_identifier`]) — the bar the
/// canonical identifier renderer [`format_label`]'s `{:?}` already meets —
/// and never in sentence/value output ([`sanitise_line`]).
///
/// Homoglyph confusables (e.g. Cyrillic а for Latin a) are a recorded
/// residual: they cannot be escaped without mangling legitimate non-ASCII
/// identifiers, and `{:?}` does not treat them either.
pub(crate) fn is_zero_width(c: char) -> bool {
    matches!(c,
        '\u{00AD}'                 // SOFT HYPHEN
        | '\u{180E}'               // MONGOLIAN VOWEL SEPARATOR
        | '\u{200B}'..='\u{200D}'  // ZWSP, ZWNJ, ZWJ
        | '\u{2060}'..='\u{2064}'  // WORD JOINER, invisible operators
        | '\u{FEFF}'               // ZERO WIDTH NO-BREAK SPACE / BOM
    )
}

/// Escape every character matching `is_unsafe` with its `escape_default`
/// form, leaving the rest untouched (allocation-free when clean).
fn escape_matching(s: &str, is_unsafe: impl Fn(char) -> bool) -> String {
    if s.chars().any(&is_unsafe) {
        s.chars()
            .map(|c| {
                if is_unsafe(c) {
                    c.escape_default().to_string()
                } else {
                    c.to_string()
                }
            })
            .collect()
    } else {
        s.to_owned()
    }
}

/// Neutralise dangerous characters in a repository-controlled line of text
/// destined for the terminal, leaving everything printable untouched.
///
/// Unlike [`format_label`]'s `{:?}` (right for identifier-shaped strings,
/// where the quotes aid reading), this is for sentence- or line-shaped
/// output — commit subjects, trailers, fsck findings — where quoting the
/// whole line would hurt readability but ANSI/C1 sequences and bidirectional
/// overrides from a hostile clone must never reach the terminal raw (see
/// [`is_unsafe_for_display`]). Zero-width characters are deliberately left
/// alone here: values legitimately contain emoji ZWJ sequences
/// ([`is_zero_width`]).
pub fn sanitise_line(s: &str) -> String {
    escape_matching(s, is_unsafe_for_display)
}

/// Neutralise dangerous characters in a repository-controlled
/// **identifier-shaped** string — a label, relationship type, property key
/// or branch name — destined for the terminal unquoted. Everything
/// [`sanitise_line`] escapes, plus the zero-width/invisible format set
/// ([`is_zero_width`]): identifiers distinguished only by an invisible
/// character must never render identically. This matches the escaping bar
/// of [`format_label`]'s `{:?}`, minus the surrounding quotes.
pub fn sanitise_identifier(s: &str) -> String {
    escape_matching(s, |c| is_unsafe_for_display(c) || is_zero_width(c))
}

/// Render a label, relationship type or other identifier-shaped string for
/// output. Thin re-export of the canonical renderer in [`acetone_core::model`] so
/// the CLI and every layer's error messages format identifiers identically
/// (and escape attacker-writable control characters the same way).
pub use acetone_core::model::display::format_label;

/// Render a value for human-readable output (`get-node`, `list-nodes`). Thin
/// re-export of the canonical renderer in [`acetone_core::model`], shared with the
/// error-message paths so a value never renders two different ways.
pub use acetone_core::model::display::format_value;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_argument_is_a_cypher_literal() {
        for (raw, value) in [
            ("42", Value::Int(42)),
            ("-9223372036854775808", Value::Int(i64::MIN)),
            ("9223372036854775807", Value::Int(i64::MAX)),
            ("1.5", Value::Float(1.5)),
            ("true", Value::Bool(true)),
            ("null", Value::Null),
            ("'007'", Value::String("007".into())),
            ("\"it's\"", Value::String("it's".into())),
            (
                "[1, ['a']]",
                Value::List(vec![
                    Value::Int(1),
                    Value::List(vec![Value::String("a".into())]),
                ]),
            ),
        ] {
            assert_eq!(read_literal(raw, None).expect(raw), value, "{raw}");
        }
        for raw in [
            "bob",
            "",
            "007x",
            "1 + 1",
            "$p",
            "9223372036854775808",
            "1e999",
            "{a: 1}",
            "[{a: 1}]",
        ] {
            assert!(read_literal(raw, None).is_err(), "{raw}");
        }
        // As deep as the parser goes, in either way it can nest.
        for deep in [100_000, 200] {
            let _ = read_literal(&("[".repeat(deep) + &"]".repeat(deep)), None);
        }
    }

    #[test]
    fn kv_splits_on_first_equals() {
        assert_eq!(parse_kv("a=b=c", "--prop").unwrap(), ("a", "b=c"));
        assert_eq!(parse_kv("name=Alice", "--prop").unwrap(), ("name", "Alice"));
    }

    #[test]
    fn kv_rejects_missing_equals_or_empty_key() {
        assert!(parse_kv("noequals", "--prop").is_err());
        assert!(parse_kv("=value", "--prop").is_err());
    }

    #[test]
    fn format_label_escapes_control_characters() {
        assert_eq!(format_label("Person"), "\"Person\"");
        assert_eq!(format_label("a\x1b[31mb"), "\"a\\u{1b}[31mb\"");
        assert_eq!(format_label("a\nb"), "\"a\\nb\"");
    }

    #[test]
    fn sanitise_line_neutralises_control_characters() {
        // Printable text, including unicode, quotes and emoji, passes
        // untouched — even emoji built from zero-width-joiner sequences,
        // which are deliberately out of the directional-control scope.
        assert_eq!(
            sanitise_line("add web3 (\"fast\") — déjà vu 👩‍👧"),
            "add web3 (\"fast\") — déjà vu 👩‍👧"
        );
        // ANSI escape, bell, carriage return: escaped, never raw.
        let hostile = "ok\x1b[8m hidden\x07\rspoof";
        let clean = sanitise_line(hostile);
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains('\x07'));
        assert!(!clean.contains('\r'));
        assert_eq!(
            clean,
            "ok\\u{{1b}}[8m hidden\\u{{7}}\\rspoof"
                .replace("{{", "{")
                .replace("}}", "}")
        );
    }

    #[test]
    fn sanitise_identifier_escapes_zero_width_characters() {
        // Invisible format characters enable identifier spoofing ("Host" vs
        // "Ho<ZWSP>st"): on identifier-shaped output they are escaped, the
        // same bar `format_label`'s `{:?}` already meets (acetone-0ds).
        for c in [
            '\u{ad}',   // SOFT HYPHEN
            '\u{180e}', // MONGOLIAN VOWEL SEPARATOR
            '\u{200b}', // ZERO WIDTH SPACE
            '\u{200c}', // ZERO WIDTH NON-JOINER
            '\u{200d}', // ZERO WIDTH JOINER
            '\u{2060}', // WORD JOINER
            '\u{2064}', // INVISIBLE PLUS
            '\u{feff}', // ZERO WIDTH NO-BREAK SPACE / BOM
        ] {
            let out = sanitise_identifier(&format!("Ho{c}st"));
            assert!(!out.contains(c), "raw {c:?} leaked: {out}");
            assert_eq!(out, format!("Ho{}st", c.escape_default()));
        }
        // Controls and bidi overrides keep the sanitise_line bar.
        assert_eq!(sanitise_identifier("a\u{202e}b"), "a\\u{202e}b");
        assert_eq!(sanitise_identifier("a\x1bb"), "a\\u{1b}b");
        // Ordinary identifiers, including non-ASCII, pass untouched.
        assert_eq!(sanitise_identifier("déjà_vu"), "déjà_vu");
    }

    #[test]
    fn sanitise_line_leaves_zero_width_in_values_untouched() {
        // Value output is exempt from the zero-width treatment (acetone-0ds):
        // emoji ZWJ sequences are legitimate property data.
        assert_eq!(sanitise_line("👩‍👧"), "👩‍👧"); // family emoji: U+200D inside
        assert_eq!(sanitise_line("soft\u{ad}hyphen"), "soft\u{ad}hyphen");
    }

    #[test]
    fn sanitise_line_neutralises_bidi_overrides() {
        // A right-to-left override (U+202E) reorders following text — the
        // Trojan-source trick. It is not `char::is_control()`, so it must be
        // caught by the bidi guard, not the control guard.
        assert!(!'\u{202e}'.is_control());
        let hostile = "safe\u{202e}txet_desrever\u{202c}";
        let clean = sanitise_line(hostile);
        assert!(!clean.contains('\u{202e}'));
        assert!(!clean.contains('\u{202c}'));
        assert_eq!(clean, "safe\\u{202e}txet_desrever\\u{202c}");
    }
}
