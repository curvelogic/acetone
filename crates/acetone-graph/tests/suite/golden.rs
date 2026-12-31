//! Golden byte vectors for what this crate alone decides about the stored
//! form: the keys of the `conflicts` map, and the key an integer gets under a
//! float key. `acetone-model` and `acetone-prolly` pin the encodings beneath.
//!
//! **Do not "fix" a failing vector by updating it.** A change here means the
//! stored form moved, which needs a new `format_version` (spec §10).

use std::collections::BTreeMap;

use crate::common::{init, record};
use acetone_graph::conflicts::build_conflicts_map;
use acetone_graph::merge::{CellConflict, ConflictMap, Endpoint, GraphViolation, MergeConflict};
use acetone_graph::repo::Repository;
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::manifest::MapRoot;
use acetone_model::records::EdgeRecord;
use acetone_model::schema::{LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_prolly::{Root, scan};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A map's entries in hex, in map order.
fn entries(repo: &Repository, root: &Root) -> Vec<(String, String)> {
    scan(repo.store(), root, ..)
        .expect("scan")
        .map(|entry| entry.expect("entry"))
        .map(|(key, value)| (hex(&key), hex(&value)))
        .collect()
}

/// Every kind of conflict entry. Short stand-ins serve for the node and edge
/// keys, whose own form `acetone-model` pins. The value is always empty.
#[test]
fn golden_conflicts_map_entries() {
    let cell = |map, property: Option<&str>| {
        MergeConflict::Cell(CellConflict {
            map,
            key: vec![0xaa, 0xbb],
            property: property.map(str::to_owned),
            base: None,
            ours: Some(vec![1]),
            theirs: Some(vec![2]),
        })
    };
    let (node, edge) = (vec![0xcc], vec![0xdd, 0xee]);
    let dangling = |role| GraphViolation::DanglingEdge {
        edge: edge.clone(),
        endpoint: node.clone(),
        role,
    };
    let stale_edge = |declared: Option<&str>| GraphViolation::StaleDiscriminator {
        edge: edge.clone(),
        declared: declared.map(str::to_owned),
        minted: Some("old".into()),
    };
    let stale_node = |declared: Option<&[&str]>| GraphViolation::StaleKey {
        node: node.clone(),
        declared: declared.map(|names| names.iter().map(|n| (*n).to_owned()).collect()),
        minted: Some(vec!["old".into()]),
    };
    // A cell is 00, the map's number, the key and the property, if there is
    // one. A graph violation is 01, its kind's number and its own fields. Each
    // field has a four-byte length before it.
    let cases = [
        (cell(ConflictMap::Schema, None), "00 00 00000002aabb 00"),
        (cell(ConflictMap::Nodes, None), "00 01 00000002aabb 00"),
        (
            cell(ConflictMap::Nodes, Some("os")),
            "00 01 00000002aabb 01 000000026f73",
        ),
        (
            cell(ConflictMap::Edges, Some("port")),
            "00 02 00000002aabb 01 00000004706f7274",
        ),
        (
            MergeConflict::Graph(dangling(Endpoint::Src)),
            "01 00 00 00000002ddee",
        ),
        (
            MergeConflict::Graph(dangling(Endpoint::Dst)),
            "01 00 01 00000002ddee",
        ),
        (
            MergeConflict::Graph(GraphViolation::MissingRequired {
                node: node.clone(),
                property: "os".into(),
            }),
            "01 01 000000026f73 00000001cc",
        ),
        (
            MergeConflict::Graph(GraphViolation::UniqueViolation {
                label: "Host".into(),
                property: "ip".into(),
                value: vec![0xff],
                nodes: vec![node.clone(), vec![0xce]],
            }),
            "01 02 00000004486f7374 000000026970 00000001ff",
        ),
        (
            MergeConflict::Graph(GraphViolation::WrongType {
                node: node.clone(),
                property: "os".into(),
                declared: PropertyType::Int,
                actual: PropertyType::String,
            }),
            "01 03 000000026f73 00000003696e74 00000001cc",
        ),
        (
            MergeConflict::Graph(GraphViolation::EdgeWrongType {
                edge: edge.clone(),
                property: "port".into(),
                declared: PropertyType::Bool,
                actual: PropertyType::Int,
            }),
            "01 04 00000004706f7274 00000004626f6f6c 00000002ddee",
        ),
        (
            MergeConflict::Graph(stale_edge(None)),
            "01 05 00 00000002ddee",
        ),
        (
            MergeConflict::Graph(stale_edge(Some("port"))),
            "01 05 01 00000004706f7274 00000002ddee",
        ),
        (
            MergeConflict::Graph(stale_node(None)),
            "01 06 00 00000001cc",
        ),
        (
            // A label declared with no key (ADR-0133).
            MergeConflict::Graph(stale_node(Some(&[]))),
            "01 06 01 000000080000000000000000 00000001cc",
        ),
        (
            // The number of names, itself a field of eight bytes, then each.
            MergeConflict::Graph(stale_node(Some(&["a", "b"]))),
            "01 06 01 000000080000000000000002 0000000161 0000000162 00000001cc",
        ),
        (
            MergeConflict::Graph(GraphViolation::UndeclaredType { edge: edge.clone() }),
            "01 07 00000002ddee",
        ),
    ];

    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let params = repo.workspace_manifest().expect("manifest").chunk_params;
    for (conflict, expected) in cases {
        let one = std::slice::from_ref(&conflict);
        let root = build_conflicts_map(repo.store(), params, one).expect("map");
        assert_eq!(
            entries(&repo, &root),
            [(expected.replace(' ', ""), String::new())],
            "{conflict:?}"
        );
    }
}

/// An integer written under a float key, or a float discriminator, is stored
/// as the float (ADR-0116): in the node's key, in both edge maps, and so in
/// everything found by them.
#[test]
fn golden_integer_under_a_float_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let float = |name: &str| BTreeMap::from([(name.to_owned(), PropertyType::Float)]);
    let label = LabelDef::new(vec!["id".into()], float("id"), [], []).expect("label");
    let rel_type = RelTypeDef::new(Some("d".into()), float("d"), []).expect("type");
    let node = |id| NodeKey::new("N", vec![Value::Int(id)]).expect("key");
    let edge = EdgeKey::new(node(1), "D", node(2), Value::Int(7)).expect("key");

    let mut tx = repo.begin_write().expect("begin");
    for entry in [
        SchemaEntry::Label {
            name: "N".into(),
            def: label,
        },
        SchemaEntry::RelType {
            name: "D".into(),
            def: rel_type,
        },
    ] {
        tx.put_schema(&entry).expect("declare");
    }
    for id in [1, 2] {
        tx.put_node(&node(id), &record(&[])).expect("put node");
    }
    tx.put_edge(&edge, &EdgeRecord::new(BTreeMap::new()))
        .expect("put edge");
    tx.save().expect("save");

    let manifest = repo.workspace_manifest().expect("manifest");
    let keys = |root: &MapRoot| -> Vec<String> {
        let root = root.to_root(manifest.chunk_params).expect("root");
        let entries = entries(&repo, &root).into_iter();
        entries.map(|(key, _)| key).collect()
    };
    // The list of the label "N" and the float: 1.0, then 2.0.
    let one = "0c 064e00000000000000f8 05bff0000000000000 00".replace(' ', "");
    let two = "0c 064e00000000000000f8 05c000000000000000 00".replace(' ', "");
    // The type "D", and the discriminator 7.0.
    let (d, seven) = ("064400000000000000f8", "05c01c000000000000");
    assert_eq!(keys(&manifest.nodes), [one.clone(), two.clone()]);
    assert_eq!(keys(&manifest.edges_fwd), [format!("{one}{d}{two}{seven}")]);
    assert_eq!(keys(&manifest.edges_rev), [format!("{two}{d}{one}{seven}")]);
}
