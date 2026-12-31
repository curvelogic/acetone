//! The relational projection (spec §9): a version of the graph as one table
//! for each label and for each relationship type.
//!
//! A node's key properties are put back under their declared names (its record
//! holds only the others, spec §2/§3), and a relationship's endpoint keys and
//! discriminator become columns. Each table says which of its columns are not
//! properties, so whoever reads it can rebuild the graph (ADR-0111).
//!
//! It works on what a [`Snapshot`](crate::Snapshot) returns and formats
//! nothing: CSV and JSON are the caller's.

use std::collections::{BTreeMap, BTreeSet};

use crate::constraints::without_nulls;
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{LabelDef, SchemaEntry};

/// A graph that has no faithful projection.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ProjectionError {
    /// A node has a label that the schema does not declare, so its key values
    /// have no names.
    #[error("label {label:?} is not declared, so its key has no column names")]
    UndeclaredLabel {
        /// The label.
        label: String,
    },
    /// The table asked for is of a label with no key. No node is stored under
    /// one: its nodes are in the tables of the labels that identify them.
    #[error(
        "label {label:?} is declared with no key, so it has no table: its nodes are in the \
         tables of the labels that identify them, with this one in the labels column"
    )]
    KeylessLabel {
        /// The label.
        label: String,
    },
    /// A node's key does not have as many values as its label declares.
    #[error("a node of label {label:?} has {found} key value(s) where its key has {declared}")]
    KeyLength {
        /// The label.
        label: String,
        /// How many values the declared key has.
        declared: usize,
        /// How many the node's key has.
        found: usize,
    },
}

/// Named columns, and rows that need not have a value in each.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Table {
    /// The column names, each of them once, in order.
    pub columns: Vec<String>,
    /// The rows. An absent property has no entry; a null one has a null.
    pub rows: Vec<BTreeMap<String, Value>>,
}

/// The nodes of one label: its key columns in key order, then the secondary
/// labels, then the other properties by name.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct NodeTable {
    /// The primary label.
    pub label: String,
    /// The column with a list of each node's secondary labels, if any node
    /// has one.
    pub labels: Option<String>,
    /// The nodes, in key order.
    pub table: Table,
}

/// Which columns hold the key of one end of a relationship.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EndpointColumns {
    /// The label of every node at this end.
    pub label: String,
    /// The columns with its key values, in key order.
    pub columns: Vec<String>,
}

/// The relationships of one type between nodes of one pair of labels: the
/// columns of the two keys, then the discriminator, then the properties by
/// name.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct EdgeTable {
    /// The relationship type.
    pub rtype: String,
    /// The source and the target. `None` only for a type that has no
    /// relationships, whose table is empty.
    pub ends: Option<(EndpointColumns, EndpointColumns)>,
    /// The column with the discriminator, if any relationship has one.
    pub disc: Option<String>,
    /// The relationships, in key order.
    pub table: Table,
}

/// The node table of `label`. A label with no nodes gives an empty table,
/// with its key columns if it is declared.
pub fn node_table(
    schema: &[SchemaEntry],
    nodes: &[(NodeKey, NodeRecord)],
    label: &str,
) -> Result<NodeTable, ProjectionError> {
    let defs = label_defs(schema);
    if defs.get(label).is_some_and(|def| def.is_keyless()) {
        return Err(ProjectionError::KeylessLabel {
            label: label.to_owned(),
        });
    }
    let nodes: Vec<_> = nodes.iter().filter(|(k, _)| k.label() == label).collect();
    nodes_of(&defs, label, &nodes)
}

/// The tables of the relationships of type `rtype`: one for each pair of
/// labels that they connect, by the labels' names. If there are none, one
/// empty table.
pub fn edge_tables(
    schema: &[SchemaEntry],
    edges: &[(EdgeKey, EdgeRecord)],
    rtype: &str,
) -> Result<Vec<EdgeTable>, ProjectionError> {
    let edges: Vec<_> = edges.iter().filter(|(k, _)| k.rtype() == rtype).collect();
    edges_of(&label_defs(schema), rtype, &edges)
}

/// Every table of the graph: the nodes by label, and the relationships by
/// type. It covers what the schema declares and what the graph holds.
pub fn project(
    schema: &[SchemaEntry],
    nodes: &[(NodeKey, NodeRecord)],
    edges: &[(EdgeKey, EdgeRecord)],
) -> Result<(Vec<NodeTable>, Vec<EdgeTable>), ProjectionError> {
    let defs = label_defs(schema);
    let mut by_label: BTreeMap<&str, Vec<&(NodeKey, NodeRecord)>> = BTreeMap::new();
    let mut by_type: BTreeMap<&str, Vec<&(EdgeKey, EdgeRecord)>> = BTreeMap::new();
    for entry in schema {
        match entry {
            // No node is stored under a label with no key, so it has no table.
            SchemaEntry::Label { def, .. } if def.is_keyless() => {}
            SchemaEntry::Label { name, .. } => drop(by_label.entry(name).or_default()),
            SchemaEntry::RelType { name, .. } => drop(by_type.entry(name).or_default()),
            SchemaEntry::Index { .. } => {}
        }
    }
    for node in nodes {
        by_label.entry(node.0.label()).or_default().push(node);
    }
    for edge in edges {
        by_type.entry(edge.0.rtype()).or_default().push(edge);
    }
    let node_tables = by_label
        .iter()
        .map(|(label, nodes)| nodes_of(&defs, label, nodes))
        .collect::<Result<_, _>>()?;
    let mut edge_tables = Vec::new();
    for (rtype, edges) in &by_type {
        edge_tables.extend(edges_of(&defs, rtype, edges)?);
    }
    Ok((node_tables, edge_tables))
}

fn label_defs(schema: &[SchemaEntry]) -> BTreeMap<&str, &LabelDef> {
    schema
        .iter()
        .filter_map(|entry| match entry {
            SchemaEntry::Label { name, def } => Some((name.as_str(), def)),
            _ => None,
        })
        .collect()
}

/// The declared names of `key`'s values.
fn key_names<'a>(
    defs: &BTreeMap<&str, &'a LabelDef>,
    key: &NodeKey,
) -> Result<&'a [String], ProjectionError> {
    let label = key.label();
    let names = defs
        .get(label)
        .ok_or_else(|| ProjectionError::UndeclaredLabel {
            label: label.to_owned(),
        })?
        .key();
    if names.len() != key.key().len() {
        return Err(ProjectionError::KeyLength {
            label: label.to_owned(),
            declared: names.len(),
            found: key.key().len(),
        });
    }
    Ok(names)
}

/// `base`, with as many `_` before it as it takes not to be in `taken`, which
/// then has it too. A property never loses its name to such a column.
fn free_column(base: String, taken: &mut BTreeSet<String>) -> String {
    let mut name = base;
    while !taken.insert(name.clone()) {
        name.insert(0, '_');
    }
    name
}

/// The properties that hold a value: a stored null reads as absent (ADR-0112).
fn values_of(properties: &BTreeMap<String, Value>) -> impl Iterator<Item = (&String, &Value)> {
    properties
        .iter()
        .filter(|(_, value)| !matches!(value, Value::Null))
}

fn nodes_of(
    defs: &BTreeMap<&str, &LabelDef>,
    label: &str,
    nodes: &[&(NodeKey, NodeRecord)],
) -> Result<NodeTable, ProjectionError> {
    let mut columns: Vec<String> = defs.get(label).map_or(Vec::new(), |d| d.key().to_vec());
    let key_columns: BTreeSet<String> = columns.iter().cloned().collect();
    let properties: BTreeSet<String> = nodes
        .iter()
        .flat_map(|(_, record)| values_of(record.properties()))
        .map(|(name, _)| name)
        .filter(|name| !key_columns.contains(*name))
        .cloned()
        .collect();
    let labels = nodes
        .iter()
        .any(|(_, record)| !record.secondary_labels().is_empty())
        .then(|| {
            let mut taken = key_columns.union(&properties).cloned().collect();
            free_column("labels".to_owned(), &mut taken)
        });
    columns.extend(labels.clone());
    columns.extend(properties);

    let mut rows = Vec::with_capacity(nodes.len());
    for (key, record) in nodes {
        let mut row = without_nulls(record.properties().clone());
        for (name, value) in key_names(defs, key)?.iter().zip(key.key()) {
            row.insert(name.clone(), value.clone());
        }
        if let Some(column) = &labels
            && !record.secondary_labels().is_empty()
        {
            let names = record.secondary_labels().iter().cloned();
            let list = Value::List(names.map(Value::String).collect());
            row.insert(column.clone(), list);
        }
        rows.push(row);
    }
    Ok(NodeTable {
        label: label.to_owned(),
        labels,
        table: Table { columns, rows },
    })
}

fn edges_of(
    defs: &BTreeMap<&str, &LabelDef>,
    rtype: &str,
    edges: &[&(EdgeKey, EdgeRecord)],
) -> Result<Vec<EdgeTable>, ProjectionError> {
    let mut by_ends: BTreeMap<(&str, &str), Vec<&(EdgeKey, EdgeRecord)>> = BTreeMap::new();
    for edge in edges {
        let ends = (edge.0.src().label(), edge.0.dst().label());
        by_ends.entry(ends).or_default().push(edge);
    }
    if by_ends.is_empty() {
        let columns = vec!["src".to_owned(), "dst".to_owned()];
        let rows = Vec::new();
        return Ok(vec![EdgeTable {
            rtype: rtype.to_owned(),
            ends: None,
            disc: None,
            table: Table { columns, rows },
        }]);
    }
    by_ends
        .into_values()
        .map(|edges| edges_between(defs, rtype, &edges))
        .collect()
}

/// The table of `edges`, which are not none and have the same two labels.
fn edges_between(
    defs: &BTreeMap<&str, &LabelDef>,
    rtype: &str,
    edges: &[&(EdgeKey, EdgeRecord)],
) -> Result<EdgeTable, ProjectionError> {
    let properties: BTreeSet<String> = edges
        .iter()
        .flat_map(|(_, record)| values_of(record.properties()))
        .map(|(name, _)| name)
        .cloned()
        .collect();
    let mut taken = properties.clone();
    let mut end = |side: &str, key: &NodeKey| -> Result<EndpointColumns, ProjectionError> {
        let columns = match key_names(defs, key)? {
            [_] => vec![free_column(side.to_owned(), &mut taken)],
            names => names
                .iter()
                .map(|name| free_column(format!("{side}.{name}"), &mut taken))
                .collect(),
        };
        Ok(EndpointColumns {
            label: key.label().to_owned(),
            columns,
        })
    };
    let (first, _) = edges[0];
    let (src, dst) = (end("src", first.src())?, end("dst", first.dst())?);
    let disc = edges
        .iter()
        .any(|(key, _)| !matches!(key.disc(), Value::Null))
        .then(|| free_column("disc".to_owned(), &mut taken));

    let mut rows = Vec::with_capacity(edges.len());
    for (key, record) in edges {
        let mut row = without_nulls(record.properties().clone());
        for (end, node) in [(&src, key.src()), (&dst, key.dst())] {
            key_names(defs, node)?;
            for (column, value) in end.columns.iter().zip(node.key()) {
                row.insert(column.clone(), value.clone());
            }
        }
        if let Some(column) = &disc
            && !matches!(key.disc(), Value::Null)
        {
            row.insert(column.clone(), key.disc().clone());
        }
        rows.push(row);
    }
    let mut columns = src.columns.clone();
    columns.extend(dst.columns.iter().cloned());
    columns.extend(disc.clone());
    columns.extend(properties);
    Ok(EdgeTable {
        rtype: rtype.to_owned(),
        ends: Some((src, dst)),
        disc,
        table: Table { columns, rows },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use acetone_model::schema::RelTypeDef;

    fn label(name: &str, key: &[&str]) -> SchemaEntry {
        let key = key.iter().map(|k| (*k).to_owned()).collect();
        let def = LabelDef::new(key, BTreeMap::new(), [], []).expect("label");
        SchemaEntry::Label {
            name: name.to_owned(),
            def,
        }
    }

    fn properties(values: &[(&str, i64)]) -> BTreeMap<String, Value> {
        let value = |(name, value): &(&str, i64)| ((*name).to_owned(), Value::Int(*value));
        values.iter().map(value).collect()
    }

    fn key(label: &str, values: &[i64]) -> NodeKey {
        NodeKey::new(label, values.iter().map(|v| Value::Int(*v)).collect()).expect("key")
    }

    fn edge(
        src: NodeKey,
        dst: NodeKey,
        disc: Value,
        props: &[(&str, i64)],
    ) -> (EdgeKey, EdgeRecord) {
        let key = EdgeKey::new(src, "R", dst, disc).expect("edge key");
        (key, EdgeRecord::new(properties(props)))
    }

    #[test]
    fn a_node_table_has_the_key_the_labels_and_the_union_of_properties() {
        let schema = [label("Host", &["site", "name"])];
        let node = |name, labels: &[&str], props: &[(&str, i64)]| {
            let labels = labels.iter().map(|l| (*l).to_owned());
            (
                key("Host", &[7, name]),
                NodeRecord::new(labels, properties(props)),
            )
        };
        let nodes = [
            node(1, &[], &[("os", 3)]),
            node(2, &["Spare", "Old"], &[("cores", 8)]),
        ];
        let made = node_table(&schema, &nodes, "Host").expect("table");
        assert_eq!(made.labels.as_deref(), Some("labels"));
        assert_eq!(
            made.table.columns,
            ["site", "name", "labels", "cores", "os"]
        );
        assert_eq!(
            made.table.rows[0],
            properties(&[("site", 7), ("name", 1), ("os", 3)])
        );
        let names = ["Old", "Spare"].map(|l| Value::String(l.to_owned()));
        assert_eq!(made.table.rows[1]["labels"], Value::List(names.to_vec()));

        // A property of that name keeps it.
        let nodes = [node(1, &["Spare"], &[("labels", 1), ("_labels", 2)])];
        let made = node_table(&schema, &nodes, "Host").expect("table");
        assert_eq!(made.labels.as_deref(), Some("__labels"));
        assert_eq!(made.table.rows[0]["labels"], Value::Int(1));
    }

    #[test]
    fn a_type_has_a_table_for_each_pair_of_labels() {
        let schema = [label("A", &["id"]), label("P", &["x", "y"])];
        let edges = [
            edge(key("A", &[1]), key("A", &[2]), Value::Null, &[]),
            edge(
                key("A", &[1]),
                key("P", &[3, 4]),
                Value::Int(5),
                &[("dst.x", 6)],
            ),
            edge(key("A", &[2]), key("P", &[3, 4]), Value::Null, &[]),
        ];
        let made = edge_tables(&schema, &edges, "R").expect("tables");
        assert_eq!(made.len(), 2);
        assert_eq!(made[0].table.columns, ["src", "dst"]);
        assert_eq!(made[0].disc, None);

        let (src, dst) = made[1].ends.as_ref().expect("ends");
        assert_eq!((src.label.as_str(), dst.label.as_str()), ("A", "P"));
        assert_eq!(dst.columns, ["_dst.x", "dst.y"]);
        assert_eq!(made[1].disc.as_deref(), Some("disc"));
        assert_eq!(
            made[1].table.columns,
            ["src", "_dst.x", "dst.y", "disc", "dst.x"]
        );
        assert_eq!(
            made[1].table.rows,
            [
                properties(&[
                    ("src", 1),
                    ("_dst.x", 3),
                    ("dst.y", 4),
                    ("disc", 5),
                    ("dst.x", 6)
                ]),
                properties(&[("src", 2), ("_dst.x", 3), ("dst.y", 4)]),
            ]
        );
    }

    #[test]
    fn a_projection_covers_what_is_declared_and_what_is_there() {
        let rtype = SchemaEntry::RelType {
            name: "UNUSED".to_owned(),
            def: RelTypeDef::new(None, BTreeMap::new(), []).expect("type"),
        };
        let schema = [label("A", &["id"]), label("Empty", &["id"]), rtype];
        let nodes = [(key("A", &[1]), NodeRecord::new([], BTreeMap::new()))];
        let edges = [edge(key("A", &[1]), key("A", &[1]), Value::Null, &[])];
        let (nodes, edges) = project(&schema, &nodes, &edges).expect("tables");
        let labels: Vec<_> = nodes.iter().map(|t| &t.label[..]).collect();
        assert_eq!(labels, ["A", "Empty"]);
        assert_eq!(nodes[1].table.columns, ["id"]);
        let rtypes: Vec<_> = edges
            .iter()
            .map(|t| (&t.rtype[..], t.ends.is_some()))
            .collect();
        assert_eq!(rtypes, [("R", true), ("UNUSED", false)]);
    }

    #[test]
    fn a_key_without_names_is_refused() {
        let record = || NodeRecord::new([], BTreeMap::new());
        let nodes = [(key("Ghost", &[1]), record())];
        assert!(matches!(
            node_table(&[], &nodes, "Ghost"),
            Err(ProjectionError::UndeclaredLabel { .. })
        ));
        let nodes = [(key("A", &[1, 2]), record())];
        assert!(matches!(
            project(&[label("A", &["id"])], &nodes, &[]),
            Err(ProjectionError::KeyLength {
                declared: 1,
                found: 2,
                ..
            })
        ));
    }
}
