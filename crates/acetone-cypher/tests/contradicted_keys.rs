//! Nodes that read as having another key than the one they are stored under:
//! the record holds another value for a key property, or the key has another
//! length than the label declares. An earlier version could store one (ADR-0094),
//! and a merge that is not finished may hold one (ADR-0096). A lookup by key or
//! by index must give what a scan gives, in either storage format (ADR-0142).

use acetone_cypher::exec::source::GraphSource;
use acetone_cypher::exec::store_source::StoreBackedSource;
use acetone_cypher::exec::value::{EntityId, NodeValue, Value as RtValue};
use acetone_cypher::session::{Outcome, Session};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::manifest::LabelMap;
use acetone_model::records::NodeRecord;
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, SchemaEntry};
use common::version_1::as_version_1;
use proptest::prelude::*;
use stored_schema::store_schema_as_0_7_0;

mod common {
    pub mod version_1;
}

#[path = "../../acetone-graph/tests/suite/common/stored_schema.rs"]
mod stored_schema;

type Node = (NodeKey, NodeRecord);

fn temp_repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
    (dir, repo)
}

fn label(name: &str, key: &[&str], ty: PropertyType) -> SchemaEntry {
    let key: Vec<String> = key.iter().map(|name| (*name).to_owned()).collect();
    let types = key.iter().map(|name| (name.clone(), ty)).collect();
    SchemaEntry::Label {
        name: name.into(),
        def: LabelDef::new(key, types, [], []).expect("label"),
    }
}

fn index(label: &str, properties: &[&str]) -> SchemaEntry {
    let properties: Vec<String> = properties.iter().map(|p| (*p).to_owned()).collect();
    SchemaEntry::Index {
        name: format!("{label}_{}", properties.join("_")),
        def: IndexDef::new(label, properties).expect("index"),
    }
}

fn node(label: &str, key: &[Value], other: Option<&str>, properties: &[(&str, Value)]) -> Node {
    let properties = properties
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect();
    (
        NodeKey::new(label, key.to_vec()).expect("key"),
        NodeRecord::new(other.map(str::to_owned), properties),
    )
}

/// `nodes`, whatever `labels` say of them, with `indexes` as acetone builds them.
fn graph(
    version: u8,
    nodes: &[Node],
    labels: &[SchemaEntry],
    indexes: &[SchemaEntry],
) -> (tempfile::TempDir, Repository) {
    let (dir, repo) = temp_repo();
    let mut tx = repo.begin_write().expect("begin");
    for (key, record) in nodes {
        tx.put_node(key, record).expect("put");
    }
    tx.save().expect("save");
    store_schema_as_0_7_0(&repo, labels);
    // What follows is the first write of this version.
    as_version_1(&repo);
    let mut tx = repo.begin_write().expect("begin");
    for index in indexes {
        tx.put_schema(index).expect("index");
    }
    tx.save().expect("save");
    if version == 1 {
        as_version_1(&repo);
    }
    let recorded = repo.workspace_manifest().expect("manifest");
    let recorded = recorded.secondary_labels != LabelMap::Unrecorded;
    assert_eq!(recorded, version == 2);
    (dir, repo)
}

fn count(repo: &Repository, query: &str) -> usize {
    match Session::new(repo).run(query) {
        Ok(Outcome::Read(result)) => result.rows.len(),
        other => panic!("{query}: {other:?}"),
    }
}

fn text(value: &str) -> Value {
    Value::String(value.into())
}

/// Two nodes of each label read as `id: 'ab'`, or 7 where it is a number. One
/// of them is stored under another key.
fn faulty(version: u8) -> (tempfile::TempDir, Repository) {
    let seven = Value::Int(7);
    let nodes = [
        node("Text", &[text("ab")], None, &[("p", Value::Int(1))]),
        node("Text", &[text("zz")], None, &[("id", text("ab"))]),
        node("Number", std::slice::from_ref(&seven), None, &[]),
        node("Number", &[Value::Int(1)], None, &[("id", seven.clone())]),
        // `Pair` is keyed by two properties. One node has the second beside it.
        node("Pair", &[seven.clone(), Value::Int(2)], None, &[]),
        node(
            "Pair",
            std::slice::from_ref(&seven),
            None,
            &[("j", Value::Int(2))],
        ),
        node("Own", &[Value::Int(1)], None, &[("id", seven.clone())]),
        node(
            "Number",
            &[Value::Int(2)],
            Some("Own"),
            &[("id", seven.clone())],
        ),
        node("Sound", std::slice::from_ref(&seven), None, &[]),
    ];
    let labels = [
        label("Text", &["id"], PropertyType::String),
        label("Number", &["id"], PropertyType::Int),
        label("Pair", &["i", "j"], PropertyType::Int),
        // Its key is not in doubt, but the values it is indexed by are.
        label("Own", &["own"], PropertyType::Int),
        label("Sound", &["sound"], PropertyType::Int),
    ];
    let indexes = [
        index("Text", &["id"]),
        index("Number", &["id"]),
        index("Pair", &["j"]),
        index("Pair", &["i", "j"]),
        index("Own", &["id"]),
        index("Text", &["p"]),
    ];
    graph(version, &nodes, &labels, &indexes)
}

#[test]
fn a_lookup_finds_a_node_that_contradicts_its_key() {
    for version in [1, 2] {
        let (_dir, repo) = faulty(version);
        for (condition, want) in [
            ("(n:Text) WHERE n.id = 'ab'", 2),
            ("(n:Text) WHERE n.id IN ['ab', 'q']", 2),
            ("(n:Text) WHERE n.id = 'zz'", 0),
            ("(n:Number) WHERE n.id = 7", 3),
            ("(n:Number) WHERE n.id > 6 AND n.id < 8", 3),
            ("(n:Number) WHERE n.id < 3", 0),
            ("(n:Pair) WHERE n.i = 7 AND n.j = 2", 2),
            ("(n:Pair) WHERE n.j = 2", 2),
            ("(n:Pair) WHERE n.j > 1", 2),
            ("(n:Own) WHERE n.id = 7", 2),
            ("(n:Own) WHERE n.id >= 7", 2),
        ] {
            let query = format!("MATCH {condition} RETURN n");
            assert_eq!(count(&repo, &query), want, "{version}: {query}");
        }
        let query = "UNWIND [7, 8] AS x MATCH (n:Number {id: x}) RETURN n";
        assert_eq!(count(&repo, query), 3, "{version}");
        // A write matches as a read does.
        let session = Session::new(&repo);
        session
            .run("MATCH (n:Number {id: 7}) DETACH DELETE n")
            .expect("delete");
        assert_eq!(count(&repo, "MATCH (n:Number) RETURN n"), 0, "{version}");
    }
}

fn values(values: &[i64]) -> Vec<RtValue> {
    values.iter().map(|value| RtValue::Int(*value)).collect()
}

/// What is not in doubt is looked up as ever: other labels, and an index on a
/// property that is in no such label's key.
#[test]
fn a_fault_in_one_key_leaves_the_other_lookups() {
    for version in [1, 2] {
        let (_dir, repo) = faulty(version);
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let schema = snapshot.schema_entries().expect("schema");
        let source = StoreBackedSource::new(&snapshot, &schema);
        let key = |label, key: &[i64]| source.nodes_by_key(label, &values(key)).map(|n| n.len());
        assert_eq!(key("Sound", &[7]), Some(1), "{version}");
        assert_eq!(key("Sound", &[8]), Some(0), "{version}");
        assert_eq!(key("Number", &[7]), None, "{version}");
        assert_eq!(key("Pair", &[7, 2]), None, "{version}");
        let by_p = source.nodes_by_index("Text_p", &["p".to_owned()], &[&RtValue::Int(1)]);
        assert_eq!(by_p.map(|n| n.len()), Some(1), "{version}");
        assert!(source.take_error().is_none());
    }
}

/// The steps of the report: each side declares a key of its own, and has a node.
#[test]
fn an_index_lookup_misses_no_node_during_a_merge() {
    let (_dir, repo) = temp_repo();
    merge_two_keys(&repo, &[(2, 1)], &[(5, 1)]);
    for (condition, want) in [
        ("n.b = 1", 2),
        ("n.b >= 1 AND n.b < 2", 2),
        ("n.b + 0 = 1", 2),
        ("n.b = 2", 0),
    ] {
        let query = format!("MATCH (n:L) WHERE {condition} RETURN n");
        assert_eq!(count(&repo, &query), want, "{query}");
    }
}

/// `L` is keyed by `a` on one side and by `b` on the other, where the merge
/// takes the second. Each side has its nodes, with the values of `a` and `b`.
fn merge_two_keys(repo: &Repository, by_a: &[(i64, i64)], by_b: &[(i64, i64)]) {
    let commit = |entries: &[SchemaEntry], nodes: Vec<Node>| {
        let mut tx = repo.begin_write().expect("begin");
        for entry in entries {
            tx.put_schema(entry).expect("schema");
        }
        for (key, record) in &nodes {
            tx.put_node(key, record).expect("put");
        }
        tx.commit("step", &[], None).expect("commit");
    };
    let (a, b) = (
        label("L", &["a"], PropertyType::Int),
        label("L", &["b"], PropertyType::Int),
    );
    let indexes = [index("L", &["a"]), index("L", &["b"])];
    commit(&[&[a][..], &indexes].concat(), Vec::new());
    repo.create_branch("other", None).expect("branch");
    let nodes = by_a.iter().map(|(a, b)| {
        let beside = [("b", Value::Int(*b))];
        node("L", &[Value::Int(*a)], None, &beside)
    });
    commit(&[], nodes.collect());
    repo.checkout_branch("other").expect("checkout");
    let nodes = by_b.iter().map(|(a, b)| {
        let beside = [("a", Value::Int(*a))];
        node("L", &[Value::Int(*b)], None, &beside)
    });
    commit(&[b], nodes.collect());
    repo.checkout_branch("main").expect("checkout");
    repo.merge("other", "merge").expect("merge");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    assert!(snapshot.merge_in_progress());
}

/// Compare every lookup of `values` with what a scan finds.
fn lookups_match_scans(repo: &Repository, labels: &[&str], pins: &[i64]) {
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let schema = snapshot.schema_entries().expect("schema");
    let source = StoreBackedSource::new(&snapshot, &schema);
    type Holds<'a> = &'a dyn Fn(&NodeValue) -> bool;
    let ids = |nodes: Vec<NodeValue>, holds: Holds<'_>| {
        let nodes = nodes.into_iter().filter(|node| holds(node));
        let mut ids: Vec<EntityId> = nodes.map(|node| node.id).collect();
        ids.sort();
        ids.dedup();
        ids
    };
    let is = |node: &NodeValue, name: &str, pin: &RtValue| {
        let held = node.properties.get(name);
        held.is_some_and(|held| held.eq3(pin) == Some(true))
    };
    let check = |what: String, label: &str, found: Option<Vec<NodeValue>>, holds: Holds<'_>| {
        if let Some(found) = found {
            let scanned = ids(source.nodes_by_labels(&[label.to_owned()]), holds);
            assert_eq!(ids(found, holds), scanned, "{what}");
        }
    };
    let pins = values(pins);
    for label in labels {
        let key = source.key_names(label).expect("declared").to_vec();
        for one in &pins {
            for two in &pins {
                let pinned = [one.clone(), two.clone()];
                let found = source.nodes_by_key(label, &pinned[..key.len()]);
                let holds = |node: &NodeValue| {
                    let mut pairs = key.iter().zip(&pinned);
                    pairs.all(|(name, pin)| is(node, name, pin))
                };
                check(format!("{label} by key {pinned:?}"), label, found, &holds);
            }
        }
        for entry in &schema {
            let SchemaEntry::Index { name, def } = entry else {
                continue;
            };
            if def.label() != *label {
                continue;
            }
            let properties = def.properties();
            for one in &pins {
                let pinned = vec![one; properties.len()];
                let found = source.nodes_by_index(name, properties, &pinned);
                let holds = |node: &NodeValue| properties.iter().all(|name| is(node, name, one));
                check(format!("{name} by {one:?}"), label, found, &holds);
                if let [property] = properties {
                    let lower = Some((one, true));
                    let found = source.nodes_by_index_range(name, property, lower, None);
                    let holds = |node: &NodeValue| {
                        let held = node.properties.get(property);
                        held.and_then(|held| held.cmp3(one))
                            .is_some_and(std::cmp::Ordering::is_ge)
                    };
                    check(format!("{name} from {one:?}"), label, found, &holds);
                }
            }
        }
    }
    assert!(source.take_error().is_none());
}

/// Its label, the values of its key, its secondary label, and what it holds for
/// `a` and `b`, where 3 is a null.
type Drawn = (usize, Vec<i64>, Option<usize>, Option<i64>, Option<i64>);

const LABELS: [&str; 3] = ["L", "M", "Both"];

fn drawn() -> impl Strategy<Value = Drawn> {
    let beside = || prop::option::weighted(0.4, 0..4i64);
    // Mostly of the length that the label declares.
    let key = |label: usize| {
        let declared = if label == 2 { 2 } else { 1 };
        prop_oneof![
            6 => prop::collection::vec(0..3i64, declared),
            1 => prop::collection::vec(0..3i64, 3 - declared),
        ]
    };
    (0..3usize).prop_flat_map(move |label| {
        let other = prop::option::weighted(0.4, 0..3usize);
        (Just(label), key(label), other, beside(), beside())
    })
}

proptest! {
    #![proptest_config(acetone_testkit::cases(120))]

    /// A lookup by key or by index finds what a scan does, whatever the nodes
    /// hold beside their keys, in either storage format.
    #[test]
    fn a_lookup_never_says_too_little(
        nodes in prop::collection::vec(drawn(), 0..8),
        version in 1..3u8,
    ) {
        let nodes: Vec<Node> = nodes
            .into_iter()
            .map(|(label, key, other, a, b)| {
                let key: Vec<Value> = key.into_iter().map(Value::Int).collect();
                let held = |value| if value == 3 { Value::Null } else { Value::Int(value) };
                let beside: Vec<_> = [("a", a), ("b", b)]
                    .into_iter()
                    .filter_map(|(name, value)| Some((name, held(value?))))
                    .collect();
                node(LABELS[label], &key, other.map(|at| LABELS[at]), &beside)
            })
            .collect();
        let keys: [&[&str]; 3] = [&["a"], &["b"], &["a", "b"]];
        let labels = [0, 1, 2].map(|at| label(LABELS[at], keys[at], PropertyType::Int));
        let indexes: Vec<_> = LABELS
            .iter()
            .flat_map(|label| keys.map(|properties| index(label, properties)))
            .collect();
        let (_dir, repo) = graph(version, &nodes, &labels, &indexes);
        lookups_match_scans(&repo, &LABELS, &[0, 1, 2]);
    }

    /// So it is while a merge is not finished.
    #[test]
    fn a_lookup_never_says_too_little_during_a_merge(
        by_a in prop::collection::btree_map(0..3i64, 0..3i64, 1..3),
        by_b in prop::collection::btree_map(0..3i64, 0..3i64, 0..3),
        version in 1..3u8,
    ) {
        let (_dir, repo) = temp_repo();
        let by_a: Vec<_> = by_a.into_iter().collect();
        let by_b: Vec<_> = by_b.into_iter().map(|(b, a)| (a, b)).collect();
        merge_two_keys(&repo, &by_a, &by_b);
        if version == 1 {
            // A merge that 0.7.0 began.
            as_version_1(&repo);
        }
        lookups_match_scans(&repo, &["L"], &[0, 1, 2]);
    }
}
