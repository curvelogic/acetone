//! Integers and floats compare by their exact values, past 2^53 too, and a
//! seek finds what a scan does (ADR-0122).

use std::collections::BTreeMap;

use acetone_cypher::exec::source::GraphSource;
use acetone_cypher::exec::store_source::StoreBackedSource;
use acetone_cypher::exec::{GraphSnapshot, Value};
use acetone_cypher::session::Session;
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value as Stored;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;
use acetone_model::schema::{IndexDef, LabelDef, SchemaEntry};
use stored_schema::store_schema_as_0_7_0;

/// Definitions as an earlier version stored them.
#[path = "../../acetone-graph/tests/suite/common/stored_schema.rs"]
mod stored_schema;

const P53: i64 = 1 << 53;

/// Each integer near an edge, and each float near or past it.
fn numbers() -> Vec<Stored> {
    let ints = [
        0,
        1,
        P53 - 1,
        P53,
        P53 + 1,
        P53 + 2,
        -P53,
        -P53 - 1,
        i64::MAX - 1,
        i64::MAX,
        i64::MIN,
        i64::MIN + 1,
    ];
    let floats = [
        0.0,
        0.5,
        1.0,
        P53 as f64,
        (P53 + 2) as f64,
        -P53 as f64,
        i64::MAX as f64, // 2^63
        i64::MIN as f64,
        1e300,
        f64::INFINITY,
    ];
    ints.map(Stored::Int)
        .into_iter()
        .chain(floats.map(Stored::Float))
        .collect()
}

fn runtime(value: &Stored) -> Value {
    match value {
        Stored::Int(n) => Value::Int(*n),
        Stored::Float(x) => Value::Float(*x),
        other => panic!("not a number: {other:?}"),
    }
}

/// A label keyed on the number `k` with an index on `v`, and a node with each
/// number in both. No type is declared, so `1` and `1.0` are two keys.
fn graph() -> (
    tempfile::TempDir,
    Repository,
    Vec<SchemaEntry>,
    Vec<(NodeKey, NodeRecord)>,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(dir.path(), InitOptions::default()).expect("init");
    let schema = vec![
        SchemaEntry::Label {
            name: "N".into(),
            def: LabelDef::new(vec!["k".into()], BTreeMap::new(), [], []).expect("label"),
        },
        SchemaEntry::Index {
            name: "n_v".into(),
            def: IndexDef::new("N", vec!["v".into()]).expect("index"),
        },
    ];
    let nodes: Vec<_> = numbers()
        .into_iter()
        .map(|number| {
            let record = NodeRecord::new([], BTreeMap::from([("v".to_owned(), number.clone())]));
            (NodeKey::new("N", vec![number]).expect("key"), record)
        })
        .collect();
    store_schema_as_0_7_0(&repo, &schema[..1]);
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&schema[1]).expect("schema");
    for (key, record) in &nodes {
        txn.put_node(key, record).expect("node");
    }
    txn.save().expect("save");
    (dir, repo, schema, nodes)
}

/// The values of `property` that `keep` takes, sorted for comparison.
fn kept(
    nodes: Vec<acetone_cypher::exec::value::NodeValue>,
    property: &str,
    keep: impl Fn(&Value) -> bool,
) -> Vec<String> {
    let mut out: Vec<String> = nodes
        .iter()
        .map(|node| &node.properties[property])
        .filter(|value| keep(value))
        .map(|value| format!("{value:?}"))
        .collect();
    out.sort();
    out
}

#[test]
fn a_seek_finds_what_a_scan_does_at_every_edge() {
    let (_dir, repo, schema, nodes) = graph();
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let stored = StoreBackedSource::new(&snapshot, &schema);
    let in_memory = GraphSnapshot::from_records_with_schema(&nodes, &[], &schema);
    let sources: [&dyn GraphSource; 2] = [&stored, &in_memory];
    let property = ["v".to_owned()];
    for source in sources {
        for pin in numbers().iter().map(runtime) {
            let equals = |value: &Value| value.eq3(&pin) == Some(true);
            let scanned = kept(source.all_nodes(), "k", equals);
            assert!(!scanned.is_empty(), "{pin:?} is stored");
            let by_key = source
                .nodes_by_key("N", std::slice::from_ref(&pin))
                .expect("a key that is there is served");
            assert_eq!(kept(by_key, "k", equals), scanned, "key {pin:?}");
            let by_index = source
                .nodes_by_index("n_v", &property, &[&pin])
                .expect("an index lookup of a number is served");
            // Every node it gives is equal: the probes are exact.
            assert_eq!(kept(by_index, "v", |_| true), scanned, "index {pin:?}");
            for inclusive in [true, false] {
                let bound = Some((&pin, inclusive));
                let below = |value: &Value| {
                    let order = value.cmp3(&pin).expect("numbers");
                    order.is_lt() || (inclusive && order.is_eq())
                };
                let above = |value: &Value| {
                    let order = value.cmp3(&pin).expect("numbers");
                    order.is_gt() || (inclusive && order.is_eq())
                };
                // A range may decline, and the scan then answers.
                if let Some(found) = source.nodes_by_index_range("n_v", "v", None, bound) {
                    let scanned = kept(source.all_nodes(), "v", below);
                    assert_eq!(kept(found, "v", below), scanned, "below {pin:?}");
                }
                if let Some(found) = source.nodes_by_index_range("n_v", "v", bound, None) {
                    let scanned = kept(source.all_nodes(), "v", above);
                    assert_eq!(kept(found, "v", above), scanned, "above {pin:?}");
                }
            }
        }
    }
}

/// A float that only a rounded integer would equal is no node's key, and a
/// lookup says so without a scan.
#[test]
fn a_float_past_the_edge_that_equals_nothing_is_a_miss() {
    let (_dir, repo, schema, _) = graph();
    let mut txn = repo.begin_write().expect("begin");
    let rounded = NodeKey::new("N", vec![Stored::Int(P53 + 5)]).expect("key");
    txn.put_node(&rounded, &NodeRecord::new([], BTreeMap::new()))
        .expect("node");
    txn.save().expect("save");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let source = StoreBackedSource::new(&snapshot, &schema);
    // 2^53 + 5 rounds to 2^53 + 4.
    let pin = Value::Float((P53 + 5) as f64);
    let found = source.nodes_by_key("N", &[pin]).expect("served");
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_query_tells_neighbouring_numbers_apart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(dir.path(), InitOptions::default()).expect("init");
    let session = Session::new(&repo);
    let run = |query: &str| -> Vec<Vec<Value>> {
        let outcome = session.run(query);
        outcome
            .unwrap_or_else(|e| panic!("{query}: {e}"))
            .result()
            .rows
            .clone()
    };
    // 2^53 + 1 rounds to 2^53, and 2^63 - 1 to 2^63.
    let rows = run("RETURN 9007199254740993 = 9007199254740992.0, \
         9007199254740993 > 9007199254740992.0, \
         9007199254740992 = 9007199254740992.0, \
         9223372036854775807 = 9223372036854775808.0, \
         9223372036854775807 < 9223372036854775808.0, \
         9007199254740993 IN [9007199254740992.0]");
    let truths: Vec<bool> = rows[0]
        .iter()
        .map(|v| matches!(v, Value::Bool(true)))
        .collect();
    assert_eq!(truths, [false, true, true, false, true, false]);

    let three = "UNWIND [9007199254740993, 9007199254740992.0, 9007199254740992] AS x";
    let count = |query: String| run(&query).len();
    assert_eq!(count(format!("{three} RETURN DISTINCT x")), 2);
    assert_eq!(count(format!("{three} RETURN x, count(*)")), 2);
    let sorted = run(&format!("{three} RETURN x ORDER BY x"));
    assert!(matches!(sorted[2][0], Value::Int(9_007_199_254_740_993)));
    let largest = run(&format!("{three} RETURN max(x), min(x)"));
    assert!(matches!(largest[0][0], Value::Int(9_007_199_254_740_993)));
}
