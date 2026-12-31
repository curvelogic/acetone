//! Query results as text, to compare what two graphs answer.

use std::collections::BTreeMap;

use acetone_cypher::exec::value::{NodeValue, RelValue};
use acetone_cypher::exec::{QueryResult, Value};

/// Text that tells two values apart wherever a caller could: `1` from `1.0`,
/// and a node from another with the same properties. Ids are left out, as each
/// graph has its own.
fn show(value: &Value) -> String {
    match value {
        Value::List(items) => {
            let items: Vec<String> = items.iter().map(show).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Map(map) => show_map(map),
        Value::Node(node) => show_node(node),
        Value::Relationship(rel) => show_rel(rel),
        Value::Path(path) => {
            // Which way each relationship points is part of the path.
            let mut out = show_node(&path.nodes[0]);
            for (i, rel) in path.rels.iter().enumerate() {
                let (left, right) = if rel.start == path.nodes[i].id {
                    ("-", "->")
                } else {
                    ("<-", "-")
                };
                out += &format!(
                    "{left}{}{right}{}",
                    show_rel(rel),
                    show_node(&path.nodes[i + 1])
                );
            }
            out
        }
        plain => format!("{plain:?}"),
    }
}

fn show_map(map: &BTreeMap<String, Value>) -> String {
    let entries: Vec<String> = map
        .iter()
        .map(|(k, v)| format!("{k}: {}", show(v)))
        .collect();
    format!("{{{}}}", entries.join(", "))
}

pub fn show_node(node: &NodeValue) -> String {
    // The labels of a node are a set.
    let mut labels = node.labels.clone();
    labels.sort();
    format!("(:{} {})", labels.join(":"), show_map(&node.properties))
}

pub fn show_rel(rel: &RelValue) -> String {
    format!("[:{} {}]", rel.rel_type, show_map(&rel.properties))
}

/// The rows as text, sorted unless the query gives them an order.
pub fn rows(result: &QueryResult, ordered: bool) -> Vec<String> {
    let mut rows: Vec<String> = result
        .rows
        .iter()
        .map(|row| row.iter().map(show).collect::<Vec<_>>().join(" | "))
        .collect();
    if !ordered {
        rows.sort();
    }
    rows
}
