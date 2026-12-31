//! A graph with nodes that contradict a type their label declares, as one
//! written before types were enforced (ADR-0066) can be. A lookup of a text
//! value must not rely on such a type, in either storage format (ADR-0141).

use std::collections::BTreeMap;
use std::time::Duration;

use acetone_cypher::exec::QueryLimits;
use acetone_cypher::exec::StoreBackedSource;
use acetone_cypher::exec::source::GraphSource;
use acetone_cypher::exec::value::Value as RtValue;
use acetone_cypher::session::{Outcome, Session};
use acetone_graph::repo::{InitOptions, Repository, WORKTREE_WORKSPACE_REF};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::manifest::{LabelMap, Manifest};
use acetone_model::records::NodeRecord;
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, SchemaEntry};
use acetone_prolly::reachable_chunks;

#[path = "../../acetone-graph/tests/suite/common/stored_schema.rs"]
mod stored_schema;
use stored_schema::store_schema_as_0_7_0;

/// Reads as the text `"ab"`.
fn ab() -> Value {
    Value::Bytes(vec![0xab])
}

fn text(value: &str) -> Value {
    Value::String(value.into())
}

fn key(label: &str, id: Value) -> NodeKey {
    NodeKey::new(label, vec![id]).expect("key")
}

fn labels(typed: bool) -> Vec<SchemaEntry> {
    let types: BTreeMap<_, _> = ["id", "p"]
        .into_iter()
        .filter(|_| typed)
        .map(|name| (name.to_owned(), PropertyType::String))
        .collect();
    ["ByKey", "ByIndex", "Second", "Sound"]
        .map(|name| SchemaEntry::Label {
            name: name.into(),
            def: LabelDef::new(vec!["id".into()], types.clone(), [], []).expect("label"),
        })
        .into()
}

/// `ByKey` has two nodes whose keys read as `"ab"`, and each of `ByIndex` and
/// `Second` two whose `p` does; one of each pair is not text, though that is
/// what the labels declare. `Second` is a secondary label of its second node.
/// `Sound` has one of each. Labels other than `Sound` have the fault only if
/// `faulty`.
fn graph(version: u8, faulty: bool) -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    store_schema_as_0_7_0(&repo, &labels(false));
    let mut tx = repo.begin_write().expect("begin");
    for label in ["ByKey", "ByIndex", "Second", "Sound"] {
        tx.put_schema(&SchemaEntry::Index {
            name: format!("{label}_p"),
            def: IndexDef::new(label, vec!["p".into()]).expect("index"),
        })
        .expect("index");
    }
    let mut put = |key: NodeKey, p: Value, other: Option<&str>| {
        let p = BTreeMap::from([("p".to_owned(), p)]);
        let record = NodeRecord::new(other.map(str::to_owned), p);
        tx.put_node(&key, &record).expect("put");
    };
    for label in ["ByKey", "ByIndex", "Second", "Sound"] {
        put(key(label, text("ab")), text("ab"), None);
    }
    if faulty {
        put(key("ByKey", ab()), text("x"), None);
        put(key("ByIndex", text("y")), ab(), None);
        put(key("Sound", text("z")), ab(), Some("Second"));
    }
    tx.save().expect("save");
    if faulty {
        // `Sound` holds a value of another type here too, so leave it untyped.
        store_schema_as_0_7_0(&repo, &labels(true)[..3]);
    } else {
        store_schema_as_0_7_0(&repo, &labels(true));
    }
    as_version_1(&repo);
    if version == 2 {
        let mut tx = repo.begin_write().expect("begin");
        let record = NodeRecord::new([], BTreeMap::new());
        tx.put_node(&key("Sound", text("new")), &record)
            .expect("put");
        let manifest = tx.save().expect("save");
        assert_ne!(manifest.secondary_labels, LabelMap::Unrecorded);
    }
    (dir, repo)
}

fn as_version_1(repo: &Repository) {
    let manifest = Manifest {
        secondary_labels: LabelMap::Unrecorded,
        ..repo.workspace_manifest().expect("manifest")
    };
    let roots = [
        &manifest.schema,
        &manifest.nodes,
        &manifest.edges_fwd,
        &manifest.edges_rev,
    ];
    let roots = roots.into_iter().chain(manifest.indexes.values());
    let anchors: Vec<_> = roots
        .flat_map(|root| {
            let root = root.to_root(manifest.chunk_params).expect("root");
            reachable_chunks(repo.store(), &root).expect("chunks")
        })
        .collect();
    let tree = repo
        .store()
        .write_workspace_tree(&manifest.encode(), &anchors)
        .expect("tree");
    repo.store()
        .overwrite_ref(WORKTREE_WORKSPACE_REF, &tree)
        .expect("ref");
}

fn count(repo: &Repository, query: &str) -> usize {
    match Session::new(repo).run(query) {
        Ok(Outcome::Read(result)) => result.rows.len(),
        other => panic!("{query}: {other:?}"),
    }
}

#[test]
fn a_lookup_finds_what_a_scan_finds() {
    for version in [1, 2] {
        let (_dir, repo) = graph(version, true);
        for (what, pattern, on) in [
            ("a key", "(n:ByKey)", "n.id"),
            ("an index", "(n:ByIndex)", "n.p"),
            ("an index of a secondary label", "(n:Second)", "n.p"),
        ] {
            for condition in [
                format!("{on} = 'ab'"),
                format!("{on} IN ['ab', 'other']"),
                format!("{on} = 'a' + 'b'"),
                // Not one that a lookup serves.
                format!("{on} + '' = 'ab'"),
            ] {
                let query = format!("MATCH {pattern} WHERE {condition} RETURN n");
                assert_eq!(count(&repo, &query), 2, "{version}, {what}: {query}");
            }
            let query = format!("UNWIND ['ab', 'q'] AS x MATCH {pattern} WHERE {on} = x RETURN n");
            assert_eq!(count(&repo, &query), 2, "{version}, {what}: {query}");
        }
    }
}

/// A fault in one label takes the lookups from that one alone, and format 1 has
/// lookups where there is no fault.
#[test]
fn a_label_without_a_fault_is_looked_up() {
    let pin = [RtValue::String("ab".into())];
    let p = ["p".to_owned()];
    for version in [1, 2] {
        for faulty in [false, true] {
            let (_dir, repo) = graph(version, faulty);
            let snapshot = repo.workspace_snapshot().expect("snapshot");
            let schema = snapshot.schema_entries().expect("schema");
            let source = StoreBackedSource::new(&snapshot, &schema);
            let key = |label| source.nodes_by_key(label, &pin).map(|n| n.len());
            let index = |label: &str| {
                let name = format!("{label}_p");
                let found = source.nodes_by_index(&name, &p, &[&pin[0]]);
                found.map(|n| n.len())
            };
            for label in ["ByKey", "ByIndex", "Second"] {
                let want = (!faulty).then_some(1);
                assert_eq!(
                    (key(label), index(label)),
                    (want, want),
                    "{version} {label}"
                );
            }
            // It is declared in the sound graph alone.
            let want = (!faulty).then_some(1);
            assert_eq!(key("Sound"), want, "{version}");
            assert!(source.take_error().is_none());
        }
    }
}

/// Format 1 is judged in the time that the query has.
#[test]
fn a_query_that_has_no_time_to_judge_the_nodes_says_so() {
    let (_dir, repo) = graph(1, true);
    let limits = QueryLimits::default().with_wall_clock(Some(Duration::from_nanos(1)));
    let error = Session::new(&repo)
        .run_with(
            "MATCH (n:ByKey {id: 'ab'}) RETURN n",
            &BTreeMap::new(),
            &limits,
        )
        .expect_err("no time");
    assert!(error.to_string().contains("wall-clock"), "{error}");
}
