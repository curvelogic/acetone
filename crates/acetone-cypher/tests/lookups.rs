//! Where a pattern's match starts (ADR-0100), over the stored graph: which
//! query shapes use a lookup and which scan, and that the choice never
//! changes the rows.

use std::cell::Cell;
use std::collections::BTreeMap;

use acetone_cypher::ast::Direction;
use acetone_cypher::bind::bound::{BoundClause, BoundPathPattern, BoundQuery};
use acetone_cypher::bind::{BindMode, bind};
use acetone_cypher::exec::source::{GraphSource, SeekProbe};
use acetone_cypher::exec::store_source::StoreBackedSource;
use acetone_cypher::exec::value::{EntityId, NodeValue, RelValue, Value};
use acetone_cypher::exec::{
    ExecError, Governor, GraphSnapshot, NoProcedures, QueryLimits, ResourceLimit, SingleVersion,
    catalogue_from_schema, execute_with_governor,
};
use acetone_cypher::parse;
use acetone_graph::repo::{InitOptions, Repository, WORKTREE_WORKSPACE_REF};
use acetone_model::Value as MV;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::manifest::LabelMap;
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_prolly::reachable_chunks;
use proptest::prelude::*;
use stored_schema::store_schema_as_0_7_0;

/// Definitions as an earlier version stored them.
#[path = "../../acetone-graph/tests/suite/common/stored_schema.rs"]
mod stored_schema;

/// Counts what reaches the stored graph.
struct Counting<'a> {
    inner: &'a dyn GraphSource,
    /// Lookups that gave an answer.
    seeks: Cell<usize>,
    scans: Cell<usize>,
    expands: Cell<usize>,
}

impl<'a> Counting<'a> {
    fn new(inner: &'a dyn GraphSource) -> Self {
        Counting {
            inner,
            seeks: Cell::new(0),
            scans: Cell::new(0),
            expands: Cell::new(0),
        }
    }

    fn seek(&self, found: Option<Vec<NodeValue>>) -> Option<Vec<NodeValue>> {
        self.seeks
            .set(self.seeks.get() + usize::from(found.is_some()));
        found
    }
}

impl GraphSource for Counting<'_> {
    fn all_nodes(&self) -> Vec<NodeValue> {
        self.scans.set(self.scans.get() + 1);
        self.inner.all_nodes()
    }
    fn nodes_by_index(&self, n: &str, p: &[String], v: &[&Value]) -> Option<Vec<NodeValue>> {
        self.seek(self.inner.nodes_by_index(n, p, v))
    }
    fn nodes_by_index_range(
        &self,
        name: &str,
        property: &str,
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
    ) -> Option<Vec<NodeValue>> {
        self.seek(
            self.inner
                .nodes_by_index_range(name, property, lower, upper),
        )
    }
    fn nodes_by_key(&self, label: &str, values: &[Value]) -> Option<Vec<NodeValue>> {
        self.seek(self.inner.nodes_by_key(label, values))
    }
    fn expand(&self, n: &EntityId, d: Direction, t: &[String]) -> Vec<(RelValue, NodeValue)> {
        self.expands.set(self.expands.get() + 1);
        self.inner.expand(n, d, t)
    }
    fn node(&self, id: &EntityId) -> Option<NodeValue> {
        self.inner.node(id)
    }
    fn seek_count(&self, probe: &SeekProbe) -> Option<usize> {
        self.inner.seek_count(probe)
    }
    fn seek_budget(&self) -> usize {
        self.inner.seek_budget()
    }
}

/// `L` is keyed by `k`, with an index on `(a, b)`; `M` by `(i, j)`, with one
/// on `g`. `u` is on both and in no index.
fn schema() -> Vec<SchemaEntry> {
    let label = |name: &str, key: &[&str], ints: &[&str]| SchemaEntry::Label {
        name: name.into(),
        def: LabelDef::new(
            key.iter().map(|k| (*k).to_owned()).collect(),
            ints.iter()
                .map(|p| ((*p).to_owned(), PropertyType::Int))
                .collect(),
            [],
            [],
        )
        .expect("label"),
    };
    let index = |name: &str, label: &str, properties: &[&str]| SchemaEntry::Index {
        name: name.into(),
        def: IndexDef::new(label, properties.iter().map(|p| (*p).to_owned()).collect())
            .expect("index"),
    };
    let mut entries = vec![
        label("L", &["k"], &["k", "a", "b", "u"]),
        label("M", &["i", "j"], &["i", "j", "g", "u"]),
        index("l_ab", "L", &["a", "b"]),
        index("m_g", "M", &["g"]),
    ];
    for name in ["R", "S"] {
        entries.push(SchemaEntry::RelType {
            name: name.into(),
            def: RelTypeDef::new(None, BTreeMap::new(), []).expect("rel type"),
        });
    }
    entries
}

fn l(k: i64) -> NodeKey {
    NodeKey::new("L", vec![MV::Int(k)]).expect("key")
}

fn m(i: i64) -> NodeKey {
    NodeKey::new("M", vec![MV::Int(i), MV::Int(i % 3)]).expect("key")
}

fn ints(properties: &[(&str, i64)]) -> BTreeMap<String, MV> {
    properties
        .iter()
        .map(|(p, v)| ((*p).to_owned(), MV::Int(*v)))
        .collect()
}

/// `size` nodes of each label, and `edges` between nodes numbered over both.
fn graph(size: i64, edges: &[(i64, &str, i64)]) -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
    let mut tx = repo.begin_write().expect("begin");
    for entry in schema() {
        tx.put_schema(&entry).expect("schema");
    }
    for n in 0..size {
        let record = |p: &[(&str, i64)]| NodeRecord::new([], ints(p));
        tx.put_node(&l(n), &record(&[("a", n % 7), ("b", n % 5), ("u", n % 4)]))
            .expect("node");
        tx.put_node(&m(n), &record(&[("g", n / 2), ("u", n % 3)]))
            .expect("node");
    }
    let key = |n: i64| if n < size { l(n) } else { m(n - size) };
    for (from, rel, to) in edges {
        tx.put_edge(
            &EdgeKey::new(key(*from), *rel, key(*to), MV::Null).expect("edge"),
            &EdgeRecord::new(ints(&[("w", (from + to) % 2)])),
        )
        .expect("edge");
    }
    tx.save().expect("save");
    (dir, repo)
}

fn bound(query: &str) -> BoundQuery {
    let parsed = parse(query).unwrap_or_else(|e| panic!("{query}: {e}"));
    bind(
        query,
        &parsed,
        &catalogue_from_schema(schema()),
        BindMode::Strict,
    )
    .unwrap_or_else(|e| panic!("{query}: {e}"))
}

/// The rows, sorted, and the work charged.
fn rows(query: &BoundQuery, graph: &dyn GraphSource) -> (Vec<String>, u64) {
    let governor = Governor::new(QueryLimits::default());
    let list = Value::List(vec![Value::Int(3), Value::Null, Value::Float(5.0)]);
    let parameters = BTreeMap::from([
        ("five".to_owned(), Value::Int(5)),
        ("list".to_owned(), list),
    ]);
    let (result, _) = execute_with_governor(
        query,
        &SingleVersion::new(graph),
        &NoProcedures,
        &parameters,
        &governor,
    )
    .expect("query");
    let mut rows: Vec<String> = result.rows.iter().map(|row| format!("{row:?}")).collect();
    rows.sort();
    (rows, governor.work_units())
}

/// Take away everything a pattern's start could be chosen by, so that it is
/// matched from a scan of its leftmost node.
fn leftmost(mut query: BoundQuery) -> BoundQuery {
    let plain = |pattern: &mut BoundPathPattern| {
        pattern.own_reads = None;
        pattern.start.index_hints.clear();
        for (_, node) in &mut pattern.steps {
            node.index_hints.clear();
        }
    };
    for clause in &mut query.clauses {
        if let BoundClause::Match { patterns, .. } = clause {
            patterns.iter_mut().for_each(plain);
        }
    }
    query
}

#[test]
fn each_query_shape_seeks_and_scans_as_expected() {
    let chain: Vec<(i64, &str, i64)> = (0..399).map(|n| (n, "R", n + 1)).collect();
    let (_dir, repo) = graph(400, &chain);
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let store = StoreBackedSource::new(&snapshot, &schema());
    for (query, seeks, scans) in [
        // Constants, in either place, and in both together.
        ("MATCH (n:L {k: 5}) RETURN n", 1, 0),
        ("MATCH (n:L) WHERE n.k = $five RETURN n", 1, 0),
        ("MATCH (n:M {i: 5}) WHERE n.j = 2 RETURN n", 1, 0),
        ("MATCH (n:L {a: 5}) WHERE 0 = n.b RETURN n", 1, 0),
        ("MATCH (n:L {a: 5}) RETURN n", 0, 1),
        // A value from an earlier row, or built from one.
        ("UNWIND [1, 2, 3] AS x MATCH (n:L {k: x}) RETURN n", 3, 0),
        (
            "UNWIND [{k: 1}, {k: 2}] AS r MATCH (n:L) WHERE n.k = r.k + 1 RETURN n",
            2,
            0,
        ),
        (
            "MATCH (m:M {i: 5, j: 2}) MATCH (n:L {k: m.i}) RETURN n",
            2,
            0,
        ),
        (
            "MATCH (m:M {i: 5, j: 2}), (n:L) WHERE n.k = m.i RETURN n",
            2,
            0,
        ),
        (
            "UNWIND [1, 2] AS x MATCH (n:M) WHERE n.g = x RETURN n",
            2,
            0,
        ),
        (
            "UNWIND [1, 2] AS x MATCH (n:M) WHERE n.g > x AND n.g < x + 3 RETURN n",
            2,
            0,
        ),
        // A key that no node has is answered by the lookup.
        ("MATCH (n:L {k: 9999}) RETURN n", 1, 0),
        ("MATCH (n:M {i: 5, j: 1}) RETURN n", 1, 0),
        ("MATCH (n:L) WHERE n.k IN [1, 9999, 9998] RETURN n", 3, 0),
        (
            "UNWIND range(1000, 1009) AS x MATCH (n:L {k: x}) RETURN n",
            10,
            0,
        ),
        ("MERGE (n:L {k: 9999}) RETURN n.k", 1, 0),
        // A list: one lookup for each item that can equal something.
        ("MATCH (n:L) WHERE n.k IN [1, 2, 3] RETURN n", 3, 0),
        ("MATCH (n:L) WHERE n.k IN $list RETURN n", 2, 0),
        ("MATCH (n:L) WHERE n.k IN [] RETURN n", 0, 0),
        ("MATCH (n:M) WHERE n.g IN [1, 2] RETURN n", 2, 0),
        ("MATCH (n:L) WHERE n.k IN range(0, 300) RETURN n", 0, 1),
        // At any position, and from what is bound before all else.
        ("MATCH (a)-[:R]->(b:L {k: 5}) RETURN a", 1, 0),
        ("MATCH (a)-[:R]->(b:L {k: 5})-[:R]->(c) RETURN a, c", 1, 0),
        ("MATCH (b:L {k: 5}) MATCH (a)-[:R]->(b) RETURN a", 1, 0),
        ("MATCH (a:M {g: 2})-[:R]->(b:L {k: 5}) RETURN a", 1, 0),
        ("MATCH (a)-[:R]->(b:L) RETURN count(*)", 0, 1),
        // A map that reads its own pattern waits for the written order.
        ("MATCH (a:L)-[:R]->(b:L {k: a.k + 1}) RETURN count(*)", 0, 1),
        // Other clauses' patterns.
        ("UNWIND [1, 2, 3] AS x MERGE (n:L {k: x}) RETURN n", 3, 0),
        (
            "UNWIND [1, 2] AS x RETURN [(n:L)-->() WHERE n.k = x | n.k] AS ks",
            2,
            0,
        ),
        ("MATCH (b:L {k: 5}) WHERE (:L)-[:R]->(b) RETURN b", 1, 0),
    ] {
        let counting = Counting::new(&store);
        let query_bound = bound(query);
        let (found, _) = rows(&query_bound, &counting);
        assert_eq!(
            (counting.seeks.get(), counting.scans.get()),
            (seeks, scans),
            "{query}"
        );
        assert_eq!(found, rows(&leftmost(query_bound), &store).0, "{query}");
    }
    assert!(store.take_error().is_none());
}

#[test]
fn both_spellings_of_a_pattern_cost_the_same() {
    let chain: Vec<(i64, &str, i64)> = (0..399).map(|n| (n, "R", n + 1)).collect();
    let (_dir, repo) = graph(400, &chain);
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let store = StoreBackedSource::new(&snapshot, &schema());
    for (one, other) in [
        (
            "MATCH (a:L)-[:R]->(b:L {k: 200}) RETURN a, b",
            "MATCH (b:L {k: 200})<-[:R]-(a:L) RETURN a, b",
        ),
        (
            "MATCH (a:L)-[:R*1..3]->(b:L {k: 200}) RETURN a, b",
            "MATCH (b:L {k: 200})<-[:R*1..3]-(a:L) RETURN a, b",
        ),
        (
            "MATCH (b:L {k: 200}) MATCH (a)-[:R]->(b) RETURN a, b",
            "MATCH (b:L {k: 200}) MATCH (b)<-[:R]-(a) RETURN a, b",
        ),
    ] {
        let run = |query: &str| {
            let counting = Counting::new(&store);
            let (found, work) = rows(&bound(query), &counting);
            (found, work, counting.expands.get(), counting.scans.get())
        };
        assert_eq!(run(one), run(other), "{one}");
    }
}

/// An error in a value being looked up is the query's to raise, and only if
/// some node gets as far as being compared with it.
#[test]
fn a_value_that_cannot_be_evaluated_is_left_to_the_scan() {
    let (_dir, repo) = graph(3, &[]);
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let store = StoreBackedSource::new(&snapshot, &schema());
    let fails = |query: &str| {
        execute_with_governor(
            &bound(query),
            &SingleVersion::new(&store),
            &NoProcedures,
            &BTreeMap::new(),
            &Governor::new(QueryLimits::default()),
        )
        .is_err()
    };
    assert!(fails(
        "UNWIND [0] AS x MATCH (n:L) WHERE n.k = 1 / x RETURN n"
    ));
    assert!(fails("UNWIND [1] AS x MATCH (n:L) WHERE n.k IN x RETURN n"));
    assert!(fails("MATCH (n:L) WHERE n.k = $missing RETURN n"));
    assert!(!fails(
        "UNWIND [0] AS x MATCH (n:L) WHERE n.u = 99 AND n.k = 1 / x RETURN n"
    ));
}

/// Values being looked up count towards the memory limit (ADR-0087), and the
/// copies made for one combination go before the next is made.
#[test]
fn looked_up_values_count_once_however_many_lookups_they_make() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
    let types = BTreeMap::from([
        ("s".to_owned(), PropertyType::String),
        ("j".to_owned(), PropertyType::Int),
    ]);
    let label = SchemaEntry::Label {
        name: "T".into(),
        def: LabelDef::new(vec!["s".into(), "j".into()], types, [], []).expect("label"),
    };
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&label).expect("schema");
    for j in 0..30 {
        let key = NodeKey::new("T", vec![MV::String("a".into()), MV::Int(j)]).expect("key");
        tx.put_node(&key, &NodeRecord::new([], BTreeMap::new()))
            .expect("node");
    }
    tx.save().expect("save");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let store = StoreBackedSource::new(&snapshot, std::slice::from_ref(&label));
    let query = "MATCH (n:T) WHERE n.s = $text AND n.j IN range(0, 15) RETURN count(n)";
    let parsed = parse(query).expect("parse");
    let catalogue = catalogue_from_schema(vec![label]);
    let query = bind(query, &parsed, &catalogue, BindMode::Strict).expect("bind");
    let parameters = BTreeMap::from([("text".to_owned(), Value::String("x".repeat(4 << 20)))]);
    let run = |mib: u64| {
        execute_with_governor(
            &query,
            &SingleVersion::new(&store),
            &NoProcedures,
            &parameters,
            &Governor::new(QueryLimits::default().with_max_memory_bytes(mib << 20)),
        )
    };
    // The value and one copy of it are 8 MiB; the WHERE alone needs 4.
    assert!(matches!(
        run(6),
        Err(ExecError::ResourceExceeded {
            limit: ResourceLimit::MemoryBytes,
            ..
        })
    ));
    run(12).expect("sixteen lookups hold no more than one");
}

/// Pattern predicates used to ignore the properties they were given, and to
/// take one relationship twice.
#[test]
fn a_pattern_predicate_tests_its_properties() {
    // 0 -> 1 has w = 1; 0 -> 2 has w = 0.
    let (_dir, repo) = graph(4, &[(0, "R", 1), (0, "R", 2)]);
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let store = StoreBackedSource::new(&snapshot, &schema());
    for (predicate, expected) in [
        ("(n)-[:R]->({k: 1})", vec![0]),
        ("(n)-[:R]->(:L {k: 3})", vec![]),
        ("({k: 0})-[:R]->(n)", vec![1, 2]),
        ("({k: 3})-[:R]->(n)", vec![]),
        ("(n)-[:R {w: 1}]->()", vec![0]),
        ("(n)-[:R {w: 7}]->()", vec![]),
        ("(n)-[:R]->({k: n.k + 2})", vec![0]),
        // There and back is two relationships, not one taken twice.
        ("(n)<-[:R]-()-[:R]->()", vec![1, 2]),
        ("(n)-[:R]->()<-[:R]-()", vec![]),
    ] {
        let query = format!("MATCH (n:L) WHERE {predicate} RETURN n.k");
        let expected: Vec<String> = expected
            .iter()
            .map(|k: &i64| format!("{:?}", [Value::Int(*k)]))
            .collect();
        assert_eq!(rows(&bound(&query), &store).0, expected, "{query}");
    }
}

/// `N` keyed by `key`, none of it typed, and `P` keyed by `p`.
fn two_labels(key: &[&str]) -> Vec<SchemaEntry> {
    [("N", key), ("P", &["p"])]
        .map(|(name, key)| SchemaEntry::Label {
            name: name.into(),
            def: LabelDef::new(
                key.iter().map(|k| (*k).to_owned()).collect(),
                BTreeMap::new(),
                [],
                [],
            )
            .expect("label"),
        })
        .to_vec()
}

/// The rows of `query`, bound against `schema`.
fn answer(query: &str, schema: &[SchemaEntry], graph: &dyn GraphSource) -> Vec<String> {
    let parsed = parse(query).expect("parse");
    let catalogue = catalogue_from_schema(schema.to_vec());
    let bound = bind(query, &parsed, &catalogue, BindMode::Strict).expect("bind");
    rows(&bound, graph).0
}

/// Make the workspace what storage format 1 has: no map of secondary labels.
fn as_version_1(repo: &Repository) {
    let store = repo.store();
    let mut manifest = repo
        .workspace_snapshot()
        .expect("snapshot")
        .manifest()
        .clone();
    manifest.secondary_labels = LabelMap::Unrecorded;
    let roots = [
        &manifest.schema,
        &manifest.nodes,
        &manifest.edges_fwd,
        &manifest.edges_rev,
    ];
    let anchors: Vec<_> = roots
        .into_iter()
        .chain(manifest.indexes.values())
        .flat_map(|root| {
            let root = root.to_root(manifest.chunk_params).expect("root");
            reachable_chunks(store, &root).expect("chunks")
        })
        .collect();
    let tree = store
        .write_workspace_tree(&manifest.encode(), &anchors)
        .expect("tree");
    store
        .overwrite_ref(WORKTREE_WORKSPACE_REF, &tree)
        .expect("ref");
}

/// A node that bears the label as a secondary one is not stored under its key,
/// and is found all the same (ADR-0140). `import --labels` writes such nodes.
#[test]
fn a_node_is_looked_up_by_the_key_of_its_secondary_label() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
    let schema = two_labels(&["k"]);
    store_schema_as_0_7_0(&repo, &schema);
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(
        &NodeKey::new("P", vec![MV::Int(1)]).expect("key"),
        &NodeRecord::new(["N".to_owned()], ints(&[("k", 7)])),
    )
    .expect("node");
    tx.save().expect("save");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let store = StoreBackedSource::new(&snapshot, &schema);
    let whole = GraphSnapshot::from_records_with_schema(
        &snapshot.nodes().expect("nodes"),
        &snapshot.edges().expect("edges"),
        &schema,
    );
    let keyed = |k| store.nodes_by_key("N", &[Value::Int(k)]).map(|n| n.len());
    assert_eq!((keyed(7), keyed(8)), (Some(1), Some(0)));
    // `P` is nobody's secondary label.
    assert!(
        store
            .nodes_by_key("P", &[Value::Int(2)])
            .is_some_and(|found| found.is_empty())
    );
    for graph in [&store as &dyn GraphSource, &whole] {
        assert_eq!(
            answer("MATCH (n:N {k: 7}) RETURN n", &schema, graph).len(),
            1
        );
        assert_eq!(
            answer("MATCH (n:N {k: 8}) RETURN n", &schema, graph).len(),
            0
        );
    }
    assert!(store.take_error().is_none());
}

/// Earlier versions could declare a label over nodes that contradict it, and
/// such a graph still reads as it did (ADR-0094). The source is given the
/// declaration here, because a save now refuses it.
#[test]
fn a_missed_key_is_not_absent_where_a_node_contradicts_its_label() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
    let typed = |name: &str, key: &[&str]| SchemaEntry::Label {
        name: name.into(),
        def: LabelDef::new(
            key.iter().map(|k| (*k).to_owned()).collect(),
            BTreeMap::from([("s".to_owned(), PropertyType::String)]),
            [],
            [],
        )
        .expect("label"),
    };
    let schema = [
        typed("Other", &["k"]),
        typed("Short", &["k", "j"]),
        typed("Bytes", &["s"]),
        typed("Same", &["k"]),
    ];
    let mut tx = repo.begin_write().expect("begin");
    for (label, key, record) in [
        // The record holds another value for the key.
        ("Other", MV::Int(1), ints(&[("k", 5)])),
        // The key has one value of two, and the record has the second.
        ("Short", MV::Int(1), ints(&[("j", 2)])),
        // Reads as the string "ab", and is stored as something else.
        ("Bytes", MV::Bytes(vec![0xab]), ints(&[])),
        // The record repeats the key, and agrees.
        ("Same", MV::Int(1), ints(&[("k", 1)])),
    ] {
        let key = NodeKey::new(label, vec![key]).expect("key");
        tx.put_node(&key, &NodeRecord::new([], record))
            .expect("node");
    }
    tx.save().expect("save");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let store = StoreBackedSource::new(&snapshot, &schema);
    for query in [
        "MATCH (n:Other {k: 5}) RETURN n",
        "MATCH (n:Short {k: 1, j: 2}) RETURN n",
        "MATCH (n:Bytes {s: 'ab'}) RETURN n",
    ] {
        assert_eq!(answer(query, &schema, &store).len(), 1, "{query}");
    }
    assert!(
        store
            .nodes_by_key("Same", &[Value::Int(5)])
            .is_some_and(|found| found.is_empty())
    );
    assert!(store.take_error().is_none());
}

/// Until a merge is finished, a node may be stored under one branch's key
/// while the schema declares the other's.
#[test]
fn a_missed_key_is_not_absent_during_a_merge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
    let declare = |key: &[&str]| {
        store_schema_as_0_7_0(&repo, &two_labels(key));
        let tx = repo.begin_write().expect("begin");
        tx.commit("declare", &[], None).expect("commit")
    };
    let base = declare(&["k"]);
    repo.create_branch("other", Some(&base.to_hex()))
        .expect("branch");
    repo.checkout_branch("other").expect("checkout");
    declare(&["k", "j"]);
    repo.checkout_branch("main").expect("checkout");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(
        &NodeKey::new("N", vec![MV::Int(1)]).expect("key"),
        &NodeRecord::new([], ints(&[("j", 2)])),
    )
    .expect("node");
    tx.commit("a node under the old key", &[], None)
        .expect("commit");
    repo.merge("other", "merge").expect("merge");

    let snapshot = repo.workspace_snapshot().expect("snapshot");
    assert!(snapshot.merge_in_progress());
    let schema = snapshot.schema_entries().expect("schema");
    let store = StoreBackedSource::new(&snapshot, &schema);
    assert!(store.has_key("N", &["k".to_owned(), "j".to_owned()]));
    let query = "MATCH (n:N {k: 1, j: 2}) RETURN n";
    assert_eq!(answer(query, &schema, &store).len(), 1);
}

/// A query is bound against one version's schema, and `AT` runs it on
/// another's. Its key values are then no lookup of this version's key.
#[test]
fn a_key_of_another_version_is_not_looked_up_in_this_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
    let schema = two_labels(&["k"]);
    store_schema_as_0_7_0(&repo, &schema);
    let mut tx = repo.begin_write().expect("begin");
    // Each one's `j` is the other's key, or no key at all.
    for (k, j) in [(1, 2), (2, 9)] {
        tx.put_node(
            &NodeKey::new("N", vec![MV::Int(k)]).expect("key"),
            &NodeRecord::new([], ints(&[("j", j)])),
        )
        .expect("node");
    }
    tx.save().expect("save");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let store = StoreBackedSource::new(&snapshot, &schema);
    let whole = GraphSnapshot::from_records_with_schema(
        &snapshot.nodes().expect("nodes"),
        &snapshot.edges().expect("edges"),
        &schema,
    );
    let changed = acetone_cypher::exec::write::MutableGraph::new(&whole);
    let later = two_labels(&["j"]);
    for graph in [&store as &dyn GraphSource, &whole, &changed] {
        for j in [2, 9] {
            let query = format!("MATCH (n:N {{j: {j}}}) RETURN n");
            assert_eq!(answer(&query, &later, graph).len(), 1, "{query}");
        }
    }
}

/// A key value, of every kind that can equal one of another kind.
fn key_value() -> impl Strategy<Value = MV> {
    prop_oneof![
        4 => (0..4i64).prop_map(MV::Int),
        2 => (0..8i64).prop_map(|n| MV::Float(n as f64 / 2.0)),
        1 => Just(MV::Int((1 << 53) + 1)),
        1 => Just(MV::Float((1i64 << 53) as f64)),
        1 => Just(MV::String("ab".into())),
        1 => Just(MV::Bytes(vec![0xab])),
        1 => any::<bool>().prop_map(MV::Bool),
    ]
}

/// A node position: a label or none, then at most one property map.
fn node_text() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => Just(String::new()),
        2 => Just(":L".to_owned()),
        2 => Just(":M".to_owned()),
        2 => (0..5i64).prop_map(|k| format!(":L {{k: {k}}}")),
        1 => (0..5i64).prop_map(|g| format!(":M {{g: {g}}}")),
        1 => Just(":L {k: x}".to_owned()),
        1 => Just("{u: x}".to_owned()),
        1 => Just(":L {k: n0.k + 1}".to_owned()),
    ]
}

fn step_text() -> impl Strategy<Value = String> {
    let body = prop_oneof![
        4 => Just(":R".to_owned()),
        2 => Just(String::new()),
        1 => Just(":R|S {w: 1}".to_owned()),
        1 => Just(":R*1..2".to_owned()),
        1 => Just("*0..2".to_owned()),
    ];
    (body, 0..3u8, any::<bool>()).prop_map(|(body, way, named)| {
        let name = if named { "NAME" } else { "" };
        match way {
            0 => format!("-[{name}{body}]->"),
            1 => format!("<-[{name}{body}]-"),
            _ => format!("-[{name}{body}]-"),
        }
    })
}

fn condition() -> impl Strategy<Value = String> {
    (0..4usize, 0..8u8, 0..6i64).prop_map(|(n, kind, v)| match kind {
        0 => format!("n{n}.k = {v}"),
        1 => format!("n{n}.g = {v}"),
        2 => format!("n{n}.k IN [{v}, x, {v}.0, null]"),
        3 => format!("n{n}.g >= {v} AND n{n}.g < {v} + 2"),
        4 => format!("n{n}.k = x"),
        5 => format!("n{n}.k = n0.k"),
        6 => format!("n{n}.i = {v} AND n{n}.j IN [0, 1, 2]"),
        _ => format!("n{n}.u = {v}"),
    })
}

proptest! {
    #![proptest_config(acetone_testkit::cases(120))]

    /// Wherever the match starts, the rows are those of a walk from a scan of
    /// the leftmost node: paths, relationship lists and all.
    #[test]
    fn the_start_of_a_match_never_changes_its_rows(
        edges in proptest::collection::vec((0..12i64, any::<bool>(), 0..12i64), 0..16),
        nodes in proptest::collection::vec(node_text(), 1..5),
        steps in proptest::collection::vec(step_text(), 4),
        conditions in proptest::collection::vec(condition(), 0..3),
        anchored in any::<bool>(),
    ) {
        let edges: Vec<(i64, &str, i64)> = edges
            .iter()
            .map(|(from, r, to)| (*from, if *r { "R" } else { "S" }, *to))
            .collect();
        let count = nodes.len();
        let mut pattern = String::new();
        for (at, node) in nodes.iter().enumerate() {
            if at > 0 {
                pattern += &steps[at - 1].replace("NAME", &format!("r{at}"));
            }
            // `n0` cannot be read before it is named.
            let node = if at == 0 { node.replace("n0.k", "x") } else { node.clone() };
            // A node bound by an earlier clause cannot take a label again.
            pattern += &format!("(n{at}{node})");
        }
        let last = count - 1;
        let before = if anchored {
            format!("OPTIONAL MATCH (n{last}:L {{u: x}})")
        } else {
            String::new()
        };
        let conditions: Vec<String> = conditions
            .into_iter()
            .filter(|c| (count..4).all(|n| !c.contains(&format!("n{n}."))))
            .collect();
        let filter = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        };
        let query = format!("UNWIND [1, 2] AS x {before} MATCH p = {pattern} {filter} RETURN *");
        let (_dir, repo) = graph(6, &edges);
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let store = StoreBackedSource::new(&snapshot, &schema());
        let expected = rows(&leftmost(bound(&query)), &store).0;
        prop_assert_eq!(&rows(&bound(&query), &store).0, &expected, "{}", query);
        let whole = GraphSnapshot::from_records_with_schema(&snapshot.nodes().expect("nodes"), &snapshot.edges().expect("edges"), &schema());
        prop_assert_eq!(&rows(&bound(&query), &whole).0, &expected, "{}", query);
        prop_assert!(store.take_error().is_none());
    }

    /// A key lookup finds what a scan does, in either storage format and in
    /// memory, whether the label is a node's primary one or a secondary one.
    #[test]
    fn a_key_lookup_never_says_too_little(
        nodes in proptest::collection::vec((key_value(), any::<bool>()), 0..8),
        pins in proptest::collection::vec(key_value(), 1..6),
        version_1 in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo =
            Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
        let schema = two_labels(&["k"]);
        store_schema_as_0_7_0(&repo, &schema);
        let mut tx = repo.begin_write().expect("begin");
        for (p, (k, primary)) in nodes.into_iter().enumerate() {
            let (key, record) = if primary {
                (NodeKey::new("N", vec![k]), NodeRecord::new([], BTreeMap::new()))
            } else {
                let properties = BTreeMap::from([("k".to_owned(), k)]);
                (
                    NodeKey::new("P", vec![MV::Int(p as i64)]),
                    NodeRecord::new(["N".to_owned()], properties),
                )
            };
            tx.put_node(&key.expect("key"), &record).expect("node");
        }
        tx.save().expect("save");
        if version_1 {
            as_version_1(&repo);
        }
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let recorded = snapshot.manifest().secondary_labels != LabelMap::Unrecorded;
        prop_assert_ne!(recorded, version_1);
        let store = StoreBackedSource::new(&snapshot, &schema);
        let whole = GraphSnapshot::from_records_with_schema(
            &snapshot.nodes().expect("nodes"),
            &snapshot.edges().expect("edges"),
            &schema,
        );
        for pin in pins {
            let pin = match pin {
                MV::Int(n) => Value::Int(n),
                MV::Float(f) => Value::Float(f),
                MV::String(s) => Value::String(s),
                MV::Bool(b) => Value::Bool(b),
                stored => Value::Stored(stored),
            };
            let matching = |found: Vec<NodeValue>| {
                let mut ids: Vec<EntityId> = found
                    .into_iter()
                    .filter(|n| n.properties["k"].eq3(&pin) == Some(true))
                    .map(|n| n.id)
                    .collect();
                ids.sort();
                ids
            };
            let scanned = matching(whole.nodes_by_labels(&["N".to_owned()]));
            let probe = std::slice::from_ref(&pin);
            if let Some(found) = store.nodes_by_key("N", probe) {
                prop_assert_eq!(&matching(found), &scanned, "{:?} in the store", pin);
            }
            if let Some(found) = whole.nodes_by_key("N", probe) {
                prop_assert_eq!(&matching(found), &scanned, "{:?} in memory", pin);
            }
        }
        prop_assert!(store.take_error().is_none());
    }

    /// The first property, for shapes that chance seldom makes, on small graphs with
    /// many ways through them.
    #[test]
    fn walking_back_gives_what_walking_forward_does(
        edges in proptest::collection::vec((0..4i64, 0..4i64), 4..10),
    ) {
        let edges: Vec<(i64, &str, i64)> =
            edges.iter().map(|(from, to)| (*from, "R", *to)).collect();
        let (_dir, repo) = graph(4, &edges);
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let store = StoreBackedSource::new(&snapshot, &schema());
        for query in [
            // Relationship lists and paths read in written order.
            "MATCH p = (a)-[r:R*1..3]->(b:L {k: 2}) RETURN *",
            "MATCH p = (a)-[r:R*0..2]-(b:L {k: 2})-[s:R*1..2]->(c) RETURN *",
            "MATCH p = (a)-[r]->(b)<-[s]-(c:L {k: 1})-[t]-(d) RETURN *",
            // A list bound earlier fixes the hops, in its own order.
            "MATCH (a)-[r:R*2]->(b) MATCH (x)-[r*]->(b) RETURN *",
            "MATCH (a)-[r:R*2]->(b) MATCH (x)-[r*]->(y:L {k: 2}) RETURN *",
            "MATCH ()-[r:R]->(b) MATCH p = (x)-[r]->(y)-[:R]->(b) RETURN *",
            // Maps that read their own pattern.
            "MATCH (a)-[:R]->(b:L {k: a.k + 1}) RETURN *",
            "MATCH (a:L {k: 1}) MATCH (b:L {k: a.k + 1})<-[:R]-(a) RETURN *",
            // The same node twice, and one property pinned twice.
            "MATCH (a)-[:R]->(b)-[:R]->(a:L {k: 1}) RETURN *",
            "MATCH (a:L {k: 1, k: 2}) RETURN *",
            "MATCH (a:L {k: 1}) WHERE a.k = 2 RETURN *",
            "MATCH (a:L), (b:L) WHERE b.k IN [a.k, a.k + 1] RETURN *",
        ] {
            let expected = rows(&leftmost(bound(query)), &store).0;
            prop_assert_eq!(&rows(&bound(query), &store).0, &expected, "{}", query);
        }
    }
}
