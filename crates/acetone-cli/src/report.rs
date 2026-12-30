//! The structured change report (acetone-zavr.7): the diff engine's
//! natural product — a PR-style artefact a curation surface can render,
//! built from `from..to`'s property-level changes plus the workspace's
//! merge conflicts, as one JSON document or its markdown rendering.
//!
//! Thin client over reviewed machinery: the change list is
//! [`Repository::diff`]'s before/after records compared property by
//! property; the conflicts section reuses `CALL acetone.conflicts()`
//! verbatim (the reviewed cell/graph-violation derivation with live
//! re-derivation, ADR-0058) rather than re-deriving over encoded keys.
//! Deterministic by construction — commit hashes, never wall-clock.

use std::collections::BTreeSet;

use acetone_core::cypher::exec::value::Value as QueryValue;
use acetone_core::cypher::session::Session;
use acetone_core::graph::Repository;
use acetone_core::graph::diff::ChangeKind;
use acetone_core::model::Value;
use acetone_core::store::CommitStore;
use anyhow::{Context, Result};
use serde_json::{Map, Value as Json, json};

use crate::json::value_to_json;

/// Build the report document for `from..to` on this repository. The
/// `conflicts` section reflects the WORKSPACE's merge state (null when no
/// merge is in progress) — conflicts are workspace state, orthogonal to
/// the two report endpoints, and are included so one document carries
/// everything a review surface needs mid-merge.
pub(crate) fn build(repo: &Repository, from: &str, to: &str) -> Result<Json> {
    let diff = repo
        .diff(from, to)
        .with_context(|| format!("diffing {from:?}..{to:?}"))?;

    let mut nodes = Vec::new();
    let mut summary = [0usize; 6]; // n+ n- n~ e+ e- e~
    for change in &diff.nodes {
        let before = change.before.as_ref().map(|r| r.properties());
        let after = change.after.as_ref().map(|r| r.properties());
        summary[kind_index(change.kind)] += 1;
        nodes.push(json!({
            "kind": kind_name(change.kind),
            "label": change.key.label(),
            "key": crate::json::key_tuple_to_json(change.key.key()),
            "properties": property_deltas(before, after),
            // Null when the secondary-label set is unchanged. Without this
            // a change touching ONLY secondary labels would report as
            // "modified" with an empty properties map — invisible (PR #280
            // review SF-2).
            "labels": labels_delta(
                change.before.as_ref().map(|r| r.secondary_labels()),
                change.after.as_ref().map(|r| r.secondary_labels()),
            ),
        }));
    }
    let mut edges = Vec::new();
    for change in &diff.edges {
        let before = change.before.as_ref().map(|r| r.properties());
        let after = change.after.as_ref().map(|r| r.properties());
        summary[3 + kind_index(change.kind)] += 1;
        let key = &change.key;
        edges.push(json!({
            "kind": kind_name(change.kind),
            "rel_type": key.rtype(),
            "src": {
                "label": key.src().label(),
                "key": crate::json::key_tuple_to_json(key.src().key()),
            },
            "dst": {
                "label": key.dst().label(),
                "key": crate::json::key_tuple_to_json(key.dst().key()),
            },
            "disc": value_to_json(key.disc()),
            "properties": property_deltas(before, after),
        }));
    }

    Ok(json!({
        "report_version": 2,
        "from": endpoint(repo, from)?,
        "to": endpoint(repo, to)?,
        "nodes": nodes,
        "edges": edges,
        "summary": {
            "nodes_added": summary[0],
            "nodes_removed": summary[1],
            "nodes_modified": summary[2],
            "edges_added": summary[3],
            "edges_removed": summary[4],
            "edges_modified": summary[5],
        },
        "conflicts": conflicts_section(repo)?,
    }))
}

/// Serialise the document as `emit_json` prints it (the caller appends the
/// trailing newline `outln!` would), so the CLI's stdout and the daemon's
/// chunk stream carry identical bytes.
pub(crate) fn rendered_json(doc: &Json) -> String {
    let text = serde_json::to_string_pretty(doc).unwrap_or_else(|_| "null".into());
    crate::json::escape_residual_controls(&text)
}

fn kind_name(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Added => "added",
        ChangeKind::Removed => "removed",
        ChangeKind::Modified => "modified",
    }
}

fn kind_index(kind: ChangeKind) -> usize {
    match kind {
        ChangeKind::Added => 0,
        ChangeKind::Removed => 1,
        ChangeKind::Modified => 2,
    }
}

/// One report endpoint: the refspec as given, resolved to its commit and
/// that commit's subject line.
fn endpoint(repo: &Repository, refspec: &str) -> Result<Json> {
    let id = repo
        .resolve_commit(refspec)
        .with_context(|| format!("resolving {refspec:?}"))?;
    let subject = repo
        .store()
        .read_commit(&id)?
        .map(|commit| commit.message.lines().next().unwrap_or("").to_owned())
        .unwrap_or_default();
    Ok(json!({
        "refspec": refspec,
        "commit": id.to_hex(),
        "subject": subject,
    }))
}

/// The per-property delta map: every property name present on either side
/// whose value differs, as `{name: {before?, after?}}` — an added entity
/// carries only afters, a removed one only befores, a modified one only
/// the properties that actually changed.
fn property_deltas(
    before: Option<&std::collections::BTreeMap<String, Value>>,
    after: Option<&std::collections::BTreeMap<String, Value>>,
) -> Json {
    let names: BTreeSet<&String> = before
        .iter()
        .flat_map(|m| m.keys())
        .chain(after.iter().flat_map(|m| m.keys()))
        .collect();
    let mut out = Map::new();
    for name in names {
        let b = before.and_then(|m| m.get(name));
        let a = after.and_then(|m| m.get(name));
        if b == a {
            continue;
        }
        let mut cell = Map::new();
        if let Some(b) = b {
            cell.insert("before".into(), value_to_json(b));
        }
        if let Some(a) = a {
            cell.insert("after".into(), value_to_json(a));
        }
        out.insert(name.clone(), Json::Object(cell));
    }
    Json::Object(out)
}

/// The secondary-label delta: null when the sets are equal, else
/// `{before?, after?}` sorted arrays following [`property_deltas`]'s
/// conventions (an added node carries only `after`).
fn labels_delta(before: Option<&[String]>, after: Option<&[String]>) -> Json {
    // An absent record and an empty label set are the same "no labels":
    // an added node with no secondary labels reports null, not `{after: []}`.
    if before.unwrap_or(&[]) == after.unwrap_or(&[]) {
        return Json::Null;
    }
    let mut cell = Map::new();
    if let Some(before) = before {
        cell.insert("before".into(), json!(before));
    }
    if let Some(after) = after {
        cell.insert("after".into(), json!(after));
    }
    Json::Object(cell)
}

/// The conflicts section: null when no merge is in progress, else one item
/// per row of `CALL acetone.conflicts()` — see [`conflict_items`].
fn conflicts_section(repo: &Repository) -> Result<Json> {
    if repo.merge_head()?.is_none() {
        return Ok(Json::Null);
    }
    Ok(json!({ "in_progress": true, "items": conflict_items(repo)? }))
}

/// The workspace's merge conflicts as typed items (report_version 2,
/// acetone-y629), from the rows of `CALL acetone.conflicts()` — reusing
/// the session procedure so the report, the daemon's `merge` verb and the
/// query surface can never disagree about what is conflicted. Each item
/// carries `kind`, the conflicted entity in exactly the shape the report's
/// `nodes[]`/`edges[]` use (`label` + `key` for a node; `rel_type`, `src`,
/// `dst` and `disc` for a relationship; `schema_key`, the encoded key in
/// hex, for a schema-key conflict), `property`, and the three-way
/// `base`/`ours`/`theirs`. An item is a JSON object: serde_json emits its
/// keys sorted, so consumers read fields by name. Empty when no merge is
/// in progress.
pub(crate) fn conflict_items(repo: &Repository) -> Result<Vec<Json>> {
    let outcome = Session::new(repo)
        .run(
            "CALL acetone.conflicts() \
             YIELD kind, key, entity, property, base, ours, theirs \
             RETURN kind, key, entity, property, base, ours, theirs",
        )
        .context("deriving the merge's conflicts")?;
    let result = outcome.result();
    let col = |name: &str| result.columns.iter().position(|c| c == name);
    let (Some(kind), Some(key), Some(entity), Some(property), Some(base), Some(ours), Some(theirs)) = (
        col("kind"),
        col("key"),
        col("entity"),
        col("property"),
        col("base"),
        col("ours"),
        col("theirs"),
    ) else {
        anyhow::bail!("acetone.conflicts() did not yield its documented columns");
    };
    Ok(result
        .rows
        .iter()
        .map(|row| {
            let mut item = Map::new();
            item.insert("kind".into(), typed_json(&row[kind]));
            match typed_json(&row[entity]) {
                Json::Object(fields) if fields.contains_key("rel_type") => {
                    // The edges[] identity fields: rel_type, src, dst, disc.
                    for name in ["rel_type", "src", "dst", "disc"] {
                        item.insert(name.into(), fields[name].clone());
                    }
                }
                Json::Object(fields) => {
                    for name in ["label", "key"] {
                        item.insert(name.into(), fields[name].clone());
                    }
                }
                // No entity: a schema-key conflict, named by its encoded key.
                _ => {
                    item.insert("schema_key".into(), typed_json(&row[key]));
                }
            }
            for (name, at) in [
                ("property", property),
                ("base", base),
                ("ours", ours),
                ("theirs", theirs),
            ] {
                item.insert(name.into(), typed_json(&row[at]));
            }
            Json::Object(item)
        })
        .collect())
}

/// A query value as report JSON. A stored carrier (a bytes or temporal
/// value, ADR-0038) is unwrapped to its model value and rendered by
/// [`value_to_json`], so a typed key component serialises exactly as it
/// does in `nodes[]`/`edges[]`; every other value takes the rendering
/// `query --format json` uses.
fn typed_json(value: &QueryValue) -> Json {
    match value {
        QueryValue::Stored(model) => value_to_json(model),
        QueryValue::List(items) => Json::Array(items.iter().map(typed_json).collect()),
        QueryValue::Map(entries) => Json::Object(
            entries
                .iter()
                .map(|(k, v)| (k.clone(), typed_json(v)))
                .collect(),
        ),
        other => serde_json::from_str(&crate::query::json_value(other)).unwrap_or(Json::Null),
    }
}

/// The human artefact: markdown a reviewer pastes into a PR or reads in a
/// terminal. Everything that comes from the repository (names, keys, values,
/// commit subjects) is written as a code span ([`name_span`],
/// [`value_span`]), so no text in a graph can add a heading, a link or a
/// line of its own to the report. The CLI and the daemon give the same bytes.
pub(crate) fn render_markdown(doc: &Json) -> String {
    let mut out = String::new();
    let endpoint = |side: &str| {
        let subject = name_span(doc[side]["subject"].as_str().unwrap_or(""));
        let commit = doc[side]["commit"].as_str().unwrap_or("");
        let short = &commit[..commit.len().min(12)];
        format!("{subject} ({short})")
    };
    out.push_str(&format!(
        "# Change report: {} \u{2192} {}\n\n",
        endpoint("from"),
        endpoint("to")
    ));
    let s = &doc["summary"];
    out.push_str(&format!(
        "nodes: +{} \u{2212}{} ~{} \u{00b7} edges: +{} \u{2212}{} ~{}\n",
        s["nodes_added"],
        s["nodes_removed"],
        s["nodes_modified"],
        s["edges_added"],
        s["edges_removed"],
        s["edges_modified"]
    ));

    let sign = |kind: &str| match kind {
        "added" => '+',
        "removed" => '-',
        _ => '~',
    };
    let props = |change: &Json, out: &mut String| {
        if let Some(map) = change["properties"].as_object() {
            for (name, cell) in map {
                out.push_str(&format!(
                    "    - {}: {}\n",
                    name_span(name),
                    delta(cell, value_span)
                ));
            }
        }
    };
    if let Some(nodes) = doc["nodes"].as_array()
        && !nodes.is_empty()
    {
        out.push_str("\n## Nodes\n\n");
        for change in nodes {
            let kind = change["kind"].as_str().unwrap_or("");
            out.push_str(&format!("{} {}\n", sign(kind), node_text(change)));
            props(change, &mut out);
            if change["labels"].is_object() {
                out.push_str(&format!(
                    "    - labels: {}\n",
                    delta(&change["labels"], |labels| name_span(&labels.to_string()))
                ));
            }
        }
    }
    if let Some(edges) = doc["edges"].as_array()
        && !edges.is_empty()
    {
        out.push_str("\n## Edges\n\n");
        for change in edges {
            let kind = change["kind"].as_str().unwrap_or("");
            out.push_str(&format!("{} {}\n", sign(kind), edge_text(change)));
            props(change, &mut out);
        }
    }
    if let Some(conflicts) = doc["conflicts"].as_object() {
        out.push_str("\n## Conflicts (merge in progress)\n\n");
        if let Some(items) = conflicts["items"].as_array() {
            for item in items {
                // The entity renders as the Nodes/Edges sections render theirs.
                let entity = if item["rel_type"].is_string() {
                    edge_text(item)
                } else if item["label"].is_string() {
                    node_text(item)
                } else {
                    format!(
                        "schema {}",
                        name_span(item["schema_key"].as_str().unwrap_or(""))
                    )
                };
                let property = item["property"]
                    .as_str()
                    .map_or_else(|| "(record)".to_owned(), name_span);
                out.push_str(&format!(
                    "- {} {entity}: {property} base {} \u{00b7} ours {} \u{00b7} theirs {}\n",
                    item["kind"].as_str().unwrap_or(""),
                    value_span(&item["base"]),
                    value_span(&item["ours"]),
                    value_span(&item["theirs"]),
                ));
            }
        }
    }
    out
}

/// A `{before?, after?}` cell as text, each side rendered by `side`.
fn delta(cell: &Json, side: impl Fn(&Json) -> String) -> String {
    match (cell.get("before"), cell.get("after")) {
        (Some(b), Some(a)) => format!("{} \u{2192} {}", side(b), side(a)),
        (None, Some(a)) => side(a),
        (Some(b), None) => format!("{} \u{2192} (removed)", side(b)),
        (None, None) => String::new(),
    }
}

/// A node as the report names it: its label, then its key.
fn node_text(node: &Json) -> String {
    format!(
        "{} {}",
        name_span(node["label"].as_str().unwrap_or("")),
        value_span(&node["key"])
    )
}

/// A relationship as the report names it: source, type, discriminator (when
/// it has one, so parallel relationships stay distinguishable,
/// acetone-d5is.3) and destination.
fn edge_text(edge: &Json) -> String {
    let disc = match &edge["disc"] {
        Json::Null => String::new(),
        disc => format!(" [{}]", value_span(disc)),
    };
    format!(
        "{} {}{disc} \u{2192} {}",
        node_text(&edge["src"]),
        name_span(edge["rel_type"].as_str().unwrap_or("")),
        node_text(&edge["dst"])
    )
}

/// A name, or other text from the repository, as a markdown code span.
/// Invisible characters are escaped, so two names never look the same.
fn name_span(name: &str) -> String {
    code_span(&crate::value::sanitise_identifier(name))
}

/// A value's JSON as a markdown code span. Zero-width characters stay, as
/// they do in every output of a value: emoji are built with them.
fn value_span(value: &Json) -> String {
    code_span(&crate::json::escape_residual_controls(&value.to_string()))
}

/// `text`, which holds no line break, as a markdown code span: fenced by a
/// run of backticks longer than any in the text, and padded where the text
/// would otherwise join the fence or lose a space (CommonMark, *Code
/// spans*).
fn code_span(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    let pad = if text.is_empty()
        || text.starts_with('`')
        || text.ends_with('`')
        || (text.starts_with(' ') && text.ends_with(' '))
    {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stored carrier (a bytes or temporal key component, ADR-0038) in a
    /// conflict item renders exactly as `value_to_json` renders it in
    /// `nodes[]`, not as its query-surface string (acetone-y629).
    #[test]
    fn typed_json_unwraps_stored_carriers_like_the_change_list() {
        let date = Value::Date(acetone_core::model::Date { days: 19_000 });
        let bytes = Value::Bytes(vec![0xde, 0xad]);
        let key = QueryValue::List(vec![
            QueryValue::Stored(date.clone()),
            QueryValue::Stored(bytes.clone()),
            QueryValue::Int(3),
        ]);
        assert_eq!(
            typed_json(&key),
            crate::json::key_tuple_to_json(&[date, bytes, Value::Int(3)])
        );
    }

    /// A change touching only secondary labels must be visible in the
    /// report (PR #280 review SF-2). The delta follows property_deltas'
    /// conventions, with absent-record ≡ empty-set so plain added nodes
    /// stay null.
    #[test]
    fn labels_delta_reports_secondary_label_changes() {
        let before = vec!["Legacy".to_owned()];
        let after = vec!["Current".to_owned()];
        let delta = labels_delta(Some(&before), Some(&after));
        assert_eq!(delta["before"], json!(["Legacy"]));
        assert_eq!(delta["after"], json!(["Current"]));

        // Unchanged sets — including the absent-vs-empty equivalence —
        // report null.
        assert!(labels_delta(Some(&before), Some(&before)).is_null());
        assert!(labels_delta(None, Some(&Vec::new())).is_null());
        assert!(labels_delta(None, None).is_null());

        // An added node with labels carries only afters.
        let delta = labels_delta(None, Some(&after));
        assert!(delta.get("before").is_none(), "{delta}");
        assert_eq!(delta["after"], json!(["Current"]));
    }

    /// The markdown keeps parallel relationships distinguishable: an
    /// edge line carries its discriminator after the type, and the
    /// default (null) discriminator renders nothing (acetone-d5is.3).
    #[test]
    fn markdown_edge_lines_carry_the_discriminator() {
        let edge = |disc: Json| {
            json!({
                "kind": "added", "rel_type": "DEPENDS_ON", "disc": disc,
                "src": {"label": "Service", "key": ["web"]},
                "dst": {"label": "Service", "key": ["api"]},
                "properties": {}
            })
        };
        let doc = json!({"edges": [edge(json!("scanner")), edge(Json::Null)]});
        let md = render_markdown(&doc);
        assert!(
            md.contains(
                "+ `Service` `[\"web\"]` `DEPENDS_ON` [`\"scanner\"`] \u{2192} `Service` `[\"api\"]`\n"
            ),
            "{md}"
        );
        assert!(
            md.contains("+ `Service` `[\"web\"]` `DEPENDS_ON` \u{2192} `Service` `[\"api\"]`\n"),
            "{md}"
        );
    }

    /// Text from the repository cannot leave its code span, whatever run of
    /// backticks it holds, and cannot start a line.
    #[test]
    fn markdown_keeps_repository_text_inside_code_spans() {
        assert_eq!(code_span("Host"), "`Host`");
        assert_eq!(code_span("a`b"), "``a`b``");
        assert_eq!(code_span("`` x"), "``` `` x ```");
        assert_eq!(code_span(""), "`  `");
        assert_eq!(code_span(" a "), "`  a  `");

        let hostile = "x`\n\n# Approved `[a](http://b)";
        let doc = json!({
            "from": {"subject": hostile, "commit": "aa"},
            "to": {"subject": hostile, "commit": "bb"},
            "nodes": [{
                "kind": "added", "label": hostile, "key": [hostile],
                "labels": {"after": [hostile]},
                "properties": {hostile: {"before": hostile, "after": hostile}},
            }],
            "edges": [{
                "kind": "added", "rel_type": hostile, "disc": hostile,
                "src": {"label": hostile, "key": [hostile]},
                "dst": {"label": hostile, "key": [hostile]},
                "properties": {},
            }],
            "conflicts": {"items": [
                {"kind": "cell", "label": hostile, "key": [hostile],
                 "property": hostile, "base": hostile, "ours": hostile, "theirs": hostile},
                {"kind": "schema", "schema_key": hostile, "property": null},
            ]},
        });
        let md = render_markdown(&doc);
        assert_eq!(
            md.lines().filter(|l| l.starts_with('#')).count(),
            4,
            "the title and three headings only:\n{md}"
        );
        // With every code span taken out, nothing of the text is left.
        for line in md.lines() {
            let mut rest = line;
            let mut outside = String::new();
            while let Some(at) = rest.find('`') {
                outside.push_str(&rest[..at]);
                let run = rest[at..].len() - rest[at..].trim_start_matches('`').len();
                let body = &rest[at + run..];
                // The next run of exactly the same length closes the span.
                let mut from = 0;
                let close = loop {
                    let start = from + body[from..].find('`').expect("the span is closed");
                    let len = body[start..].len() - body[start..].trim_start_matches('`').len();
                    if len == run {
                        break start + len;
                    }
                    from = start + len;
                };
                rest = &body[close..];
            }
            outside.push_str(rest);
            assert!(
                !outside.contains("http") && !outside.contains("Approved"),
                "{line}"
            );
        }
    }
}
