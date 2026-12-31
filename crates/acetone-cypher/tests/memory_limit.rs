//! The memory limit, the query text limit and the time limit on writes
//! (ADR-0087).
//!
//! The memory limit counts an estimate of what the rows and values alive at
//! one moment hold. So there are two ways to get it wrong, and a test for
//! each: something that grows and is not counted, and something that is gone
//! and still counts.

use std::collections::BTreeMap;
use std::time::Duration;

use acetone_cypher::exec::source::MemoryGraph;
use acetone_cypher::exec::{
    ExecError, QueryError, QueryLimits, QueryResult, ResourceLimit, Value, run_query_with_limits,
};
use acetone_cypher::parser::MAX_QUERY_BYTES;
use acetone_cypher::session::{self, Session};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value as ModelValue;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};

const MIB: u64 = 1 << 20;

fn run(graph: &MemoryGraph, cypher: &str, mib: u64) -> Result<QueryResult, QueryError> {
    let limits = QueryLimits::default().with_max_memory_bytes(mib * MIB);
    let parameters = BTreeMap::from([("text".to_owned(), Value::String("x".repeat(100_000)))]);
    run_query_with_limits(cypher, graph, &parameters, &limits)
}

fn is_memory(error: &QueryError) -> bool {
    matches!(
        error,
        QueryError::Exec(ExecError::ResourceExceeded {
            limit: ResourceLimit::MemoryBytes,
            ..
        })
    )
}

/// `n` nodes in a chain, each with a 1,000-byte property.
fn chain(n: usize) -> MemoryGraph {
    let mut graph = MemoryGraph::new();
    let properties = |i: usize| {
        BTreeMap::from([
            ("i".to_owned(), Value::Int(i as i64)),
            ("text".to_owned(), Value::String("x".repeat(1_000))),
        ])
    };
    let ids: Vec<_> = (0..n)
        .map(|i| graph.add_node(["N"], properties(i)))
        .collect();
    for pair in ids.windows(2) {
        graph.add_rel(&pair[0], "R", &pair[1], BTreeMap::new());
    }
    graph
}

/// `body` inside itself, `deep` times, over a row that holds a long list.
fn nested(body: &str, deep: usize) -> String {
    let inner = (0..deep).fold("1".to_owned(), |inner, _| body.replace("{}", &inner));
    format!("MATCH (a:N {{i: 0}}) WITH a, range(1, 50000) AS big RETURN {inner}, size(big)")
}

/// Each of these keeps more than 16 MiB, in a different place.
#[test]
fn whatever_a_query_keeps_is_counted() {
    let graph = chain(300);
    for cypher in [
        // Values inside one value.
        "RETURN [i IN range(1, 1000) | $text]",
        "RETURN size([i IN range(1, 1000) | $text])",
        "RETURN reduce(s = [], i IN range(1, 1000) | s + [$text])",
        "RETURN reduce(s = [$text], i IN range(1, 10) | s + s)",
        "RETURN {a: range(1, 100000), b: range(1, 100000)}",
        "RETURN split($text + $text, 'x')",
        "RETURN size(range(1, 1000000))",
        // Rows.
        "UNWIND range(1, 1000) AS i RETURN $text",
        "UNWIND range(1, 1000) AS i WITH i, $text AS t RETURN count(t)",
        "UNWIND range(1, 100000) AS i RETURN i",
        "WITH range(1, 100000) AS big UNWIND range(1, 100) AS i RETURN i",
        "MATCH (a:N), (b:N) RETURN count(*)",
        // Grouping, ordering and removing duplicates.
        "UNWIND range(1, 1000) AS i RETURN collect($text)",
        "UNWIND range(1, 500) AS i RETURN collect($text + i)",
        "UNWIND range(1, 500) AS i RETURN i ORDER BY $text + i",
        "UNWIND range(1, 500) AS i RETURN DISTINCT $text + i",
        // Paths: 300 long, so their total grows with the square of that.
        "MATCH p = (a:N {i: 0})-[*]->(b) RETURN count(p)",
        "MATCH (a:N {i: 0}) RETURN size([p = (a)-[*]->(b) | p])",
        // The copy of the row that each nested body sees: 5 MiB each time.
        &nested("[x IN [1] | {}]", 4),
        &nested("reduce(s = 0, x IN [1] | {})", 4),
        &nested("any(x IN [1] WHERE {} IS NOT NULL)", 4),
        &nested("[(a)-->() | {}]", 1),
    ] {
        match run(&graph, cypher, 16) {
            Err(error) if is_memory(&error) => {}
            Err(error) => panic!("{cypher}: {error}"),
            Ok(_) => panic!("{cypher}: kept too much and was not refused"),
        }
        run(&graph, cypher, 2_048).unwrap_or_else(|error| panic!("{cypher}: {error}"));
    }
}

/// Each of these builds far more than the limit in all, and holds little at
/// any one time.
#[test]
fn what_a_query_has_finished_with_is_not_counted() {
    let graph = chain(300);
    for cypher in [
        "UNWIND range(1, 2000) AS i RETURN sum(size($text))",
        "UNWIND range(1, 500) AS i WITH i, size($text + i) AS s RETURN sum(s)",
        "RETURN reduce(s = 0, i IN range(1, 2000) | s + size($text))",
        "RETURN size([i IN range(1, 2000) WHERE size($text) > 0 | i])",
        "RETURN all(i IN range(1, 2000) WHERE size($text) > 0)",
        "UNWIND range(1, 2000) AS i WITH i WHERE size($text) > 0 RETURN count(*)",
        "UNWIND range(1, 2000) AS i RETURN i ORDER BY size($text) LIMIT 1",
        "UNWIND range(1, 100) AS i MATCH (n:N) WHERE n.i = i RETURN count(n)",
        "UNWIND range(1, 30) AS i OPTIONAL MATCH (a:N)-->(b:N) WHERE a.i < 0 RETURN count(b)",
        "MATCH (a:N)-->(b)-->(c) RETURN count(*)",
        "UNWIND range(1, 70) AS i WITH $text + i AS t WITH t AS u RETURN count(u)",
        "WITH range(1, 20000) AS l RETURN size([i IN l | size([x IN [i] | x])])",
        "UNWIND range(1, 90) AS i WITH $text + i AS t RETURN DISTINCT size(t)",
        // The key of a row that joins a group, or repeats a value.
        "UNWIND range(1, 2000) AS i RETURN $text AS t, count(*)",
        "UNWIND range(1, 90) AS i RETURN count(DISTINCT $text)",
        "MATCH (n:N) WITH n WITH n WITH n WITH n WITH n WITH n RETURN count(n)",
    ] {
        run(&graph, cypher, 16).unwrap_or_else(|error| panic!("{cypher}: {error}"));
    }
}

#[test]
fn the_limit_is_met_at_the_same_point_every_time() {
    let graph = chain(100);
    let cypher = "MATCH p = (a:N)-[*1..5]->(b) RETURN collect(p)";
    let passes = |bytes: u64| {
        let limits = QueryLimits::default().with_max_memory_bytes(bytes);
        run_query_with_limits(cypher, &graph, &BTreeMap::new(), &limits).is_ok()
    };
    let (mut low, mut high) = (0, 1 << 30);
    assert!(passes(high));
    while high - low > 1 {
        let middle = (low + high) / 2;
        if passes(middle) {
            high = middle;
        } else {
            low = middle;
        }
    }
    for _ in 0..3 {
        assert!(passes(high) && !passes(low));
    }
}

#[test]
fn query_text_has_a_size_limit() {
    let graph = MemoryGraph::new();
    let padded = |len: usize| format!("RETURN 1{}", " ".repeat(len - "RETURN 1".len()));
    assert!(run(&graph, &padded(MAX_QUERY_BYTES), 16).is_ok());
    let error = run(&graph, &padded(MAX_QUERY_BYTES + 1), 16).expect_err("too long");
    assert!(matches!(error, QueryError::Parse(_)), "{error:?}");
    assert!(error.to_string().contains("1048576"), "{error}");
}

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    (dir, repo)
}

fn declare(repo: &Repository, entries: &[SchemaEntry]) {
    let mut txn = repo.begin_write().expect("begin");
    for entry in entries {
        txn.put_schema(entry).expect("schema");
    }
    txn.save().expect("save");
}

fn label(name: &str, mut types: BTreeMap<String, PropertyType>) -> SchemaEntry {
    types.entry("id".into()).or_insert(PropertyType::Int);
    SchemaEntry::Label {
        name: name.into(),
        def: LabelDef::new(vec!["id".into()], types, [], []).expect("label"),
    }
}

fn count(repo: &Repository) -> String {
    let outcome = Session::new(repo).run("MATCH (n:N) RETURN count(n)");
    format!("{:?}", outcome.expect("count").result().rows[0][0])
}

#[test]
fn a_write_is_held_to_the_memory_limit_and_changes_nothing() {
    let (_dir, repo) = repo();
    let rel = SchemaEntry::RelType {
        name: "R".into(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("def"),
    };
    declare(&repo, &[label("N", BTreeMap::new()), rel]);
    let parameters = BTreeMap::from([("text".to_owned(), Value::String("x".repeat(100_000)))]);
    let limits = QueryLimits::default().with_max_memory_bytes(16 * MIB);
    let session = Session::new(&repo);
    for cypher in [
        // The rows are small: what grows is the change waiting to be saved.
        "UNWIND range(1, 1000) AS i CREATE (:N {id: i, text: $text})",
        "UNWIND range(1, 1000) AS i MERGE (n:N {id: i}) SET n.text = $text WITH 1 AS x RETURN x",
    ] {
        let error = session
            .run_with(cypher, &parameters, &limits)
            .expect_err(cypher);
        assert!(error.to_string().contains("memory"), "{cypher}: {error}");
        assert_eq!(count(&repo), "Int(0)");
    }
    // Ten MiB of changes, and as much again in the records made from them.
    let anonymous = "UNWIND range(1, 100) AS i CREATE (:N {id: i, text: $text})";
    // The same changes, with a copy in the row and one in the path.
    let named: Vec<String> = (0..100)
        .map(|i| format!("(n{i}:N {{id: {i}, text: $text}})"))
        .collect();
    let named = format!("CREATE {}", named.join("-[:R]->"));
    for (cypher, mib) in [(anonymous, 16), (&named, 25)] {
        let limits = QueryLimits::default().with_max_memory_bytes(mib * MIB);
        let error = session
            .run_with(cypher, &parameters, &limits)
            .expect_err(cypher);
        assert!(error.to_string().contains("memory"), "{error}");
        assert_eq!(count(&repo), "Int(0)");
    }
    let limits = QueryLimits::default().with_max_memory_bytes(25 * MIB);
    session
        .run_with(anonymous, &parameters, &limits)
        .expect("it fits");
    session
        .run("MATCH (n:N) DELETE n")
        .expect("delete them again");
    // Setting one property again and again replaces, and does not add.
    session
        .run_with(
            &format!("CREATE (n:N {{id: 1}}){}", " SET n.a = $text".repeat(50)),
            &parameters,
            &QueryLimits::default().with_max_memory_bytes(MIB),
        )
        .expect("one node");
    assert_eq!(count(&repo), "Int(1)");
}

/// A key is copied for each relationship at its node, and the statement holds
/// far less text than those copies.
#[test]
fn the_keys_a_write_copies_are_counted() {
    let (_dir, repo) = repo();
    let rel = SchemaEntry::RelType {
        name: "R".into(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("def"),
    };
    let types = BTreeMap::from([("id".to_owned(), PropertyType::String)]);
    declare(&repo, &[label("N", types), rel]);
    let parameters = BTreeMap::from([("text".to_owned(), Value::String("x".repeat(100_000)))]);
    let session = Session::new(&repo);
    let run = |cypher: &str, mib: u64| {
        let limits = QueryLimits::default().with_max_memory_bytes(mib * MIB);
        session.run_with(cypher, &parameters, &limits)
    };
    let star: String = (0..100)
        .map(|i| format!(", (a)-[:R]->(:N {{id: '{i}'}})"))
        .collect();
    let star = format!("CREATE (a:N {{id: $text}}){star}");
    // Each 10 MB of keys, in several copies.
    let nodes = "UNWIND range(1, 100) AS i CREATE (:N {id: $text + i})";
    for cypher in [&star, nodes] {
        let error = run(cypher, 25).expect_err("too many copies");
        assert!(error.to_string().contains("memory"), "{error}");
        assert_eq!(count(&repo), "Int(0)");
        run(cypher, 100).expect("it fits");
        if cypher == star {
            let set = "MATCH (:N)-[r:R]->(:N) SET r.a = 1";
            assert!(run(set, 25).is_err(), "changed relationships");
        }
        let delete = "MATCH (n:N) DETACH DELETE n";
        assert!(run(delete, 16).is_err(), "deleted keys");
        run(delete, 100).expect("it fits");
    }
}

fn manifest(repo: &Repository) -> Vec<u8> {
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    snapshot.manifest().encode()
}

/// A save copies an indexed value into the index, several times over, so a
/// statement that fits without the index can be too much with it.
#[test]
fn the_index_entries_a_write_makes_are_counted() {
    let parameters = BTreeMap::from([("text".to_owned(), Value::String("x".repeat(100_000)))]);
    let limits = |mib: u64| QueryLimits::default().with_max_memory_bytes(mib * MIB);
    // 10 MB of text.
    let create = "UNWIND range(1, 100) AS i CREATE (:N {id: i, text: $text + i})";
    let replace = "MATCH (n:N) SET n.text = $text + 'y' + n.id";
    let remove = "MATCH (n:N) REMOVE n.text";
    for indexed in [false, true] {
        let (_dir, repo) = repo();
        let types = BTreeMap::from([("text".to_owned(), PropertyType::String)]);
        declare(&repo, &[label("N", types)]);
        if indexed {
            let def = IndexDef::new("N", vec!["text".into()]).expect("index");
            let name = "by_text".into();
            declare(&repo, &[SchemaEntry::Index { name, def }]);
        }
        let session = Session::new(&repo);
        for (cypher, mib) in [(create, 30), (replace, 40), (remove, 12)] {
            let before = manifest(&repo);
            let small = session.run_with(cypher, &parameters, &limits(mib));
            if indexed {
                let error = small.expect_err(cypher);
                assert!(error.to_string().contains("memory"), "{error}");
                assert_eq!(manifest(&repo), before, "{cypher}");
                session
                    .run_with(cypher, &parameters, &limits(100))
                    .expect(cypher);
            } else {
                small.expect(cypher);
            }
        }
    }
}

/// So does the map of secondary labels: with the label and the node's key, once
/// for each label (ADR-0139).
#[test]
fn the_secondary_label_entries_a_write_makes_are_counted() {
    let limits = |mib: u64| QueryLimits::default().with_max_memory_bytes(mib * MIB);
    let key = "x".repeat(100_000);
    let parameters = BTreeMap::from([("text".to_owned(), Value::String(key))]);
    // Without secondary labels each step fits.
    let labels: String = (0..20).map(|i| format!(":L{i}")).collect();
    let plain = "UNWIND range(1, 10) AS i CREATE (:N {id: $text + i})";
    let set = format!("MATCH (n:N) SET n{labels}");
    let remove = format!("MATCH (n:N) REMOVE n{labels}");
    let (_dir, repo) = repo();
    let types = BTreeMap::from([("id".to_owned(), PropertyType::String)]);
    let keyless = |i| SchemaEntry::Label {
        name: format!("L{i}"),
        def: LabelDef::keyless(BTreeMap::new(), [], []).expect("def"),
    };
    declare(&repo, &[label("N", types)]);
    declare(&repo, &(0..20).map(keyless).collect::<Vec<_>>());
    let session = Session::new(&repo);
    let run = |cypher: &str, mib| session.run_with(cypher, &parameters, &limits(mib));
    run(plain, 15).expect("no labels");
    run("MATCH (n:N) SET n.a = 1", 15).expect("no labels");
    for cypher in [set.as_str(), remove.as_str()] {
        let before = manifest(&repo);
        let error = run(cypher, 15).expect_err(cypher);
        assert!(error.to_string().contains("memory"), "{error}");
        assert_eq!(manifest(&repo), before, "{cypher}");
        run(cypher, 200).expect(cypher);
    }
}

/// Counting the entries comes before the save, and refuses what the save would.
#[test]
fn a_value_no_index_entry_can_hold_is_refused() {
    let (_dir, repo) = repo();
    let def = IndexDef::new("N", vec!["deep".into()]).expect("index");
    let name = "by_deep".into();
    declare(
        &repo,
        &[
            label("N", BTreeMap::new()),
            SchemaEntry::Index { name, def },
        ],
    );
    let deep = (0..acetone_model::keys::MAX_DEPTH)
        .fold(Value::List(Vec::new()), |v, _| Value::List(vec![v]));
    let parameters = BTreeMap::from([("deep".to_owned(), deep)]);
    let session = Session::new(&repo);
    let run = |cypher| session.run_with(cypher, &parameters, &QueryLimits::default());
    let error = run("CREATE (:N {id: 1, deep: $deep})").expect_err("refused");
    assert!(error.to_string().contains("deep"), "{error}");
    assert_eq!(count(&repo), "Int(0)");
    run("CREATE (:N {id: 1, other: $deep})").expect("not indexed");
}

/// The names a statement decides on are kept for each node, removed ones too,
/// though nothing else of them is left.
#[test]
fn the_names_a_write_decides_on_are_counted() {
    let (_dir, repo) = repo();
    declare(&repo, &[label("N", BTreeMap::new())]);
    let session = Session::new(&repo);
    session
        .run("UNWIND range(1, 100) AS i CREATE (:N {id: i})")
        .expect("create");
    let name = "x".repeat(100_000);
    let remove = format!("MATCH (n:N) REMOVE n.{name}");
    let run = |mib: u64| {
        let limits = QueryLimits::default().with_max_memory_bytes(mib * MIB);
        session.run_with(&remove, &BTreeMap::new(), &limits)
    };
    let error = run(25).expect_err("four copies of 10 MB");
    assert!(error.to_string().contains("memory"), "{error}");
    run(100).expect("it fits");
}

/// The save keeps each value of a UNIQUE property twice, to compare them.
#[test]
fn the_unique_values_a_write_compares_are_counted() {
    let label = |name: &str, unique: &[&str]| {
        let unique = unique.iter().map(|name| (*name).to_owned());
        let def = LabelDef::new(
            vec!["id".into()],
            [("id".to_owned(), PropertyType::Int)].into(),
            [],
            unique,
        );
        let def = def.expect("label");
        SchemaEntry::Label {
            name: name.to_owned(),
            def,
        }
    };
    let parameters = BTreeMap::from([("v".to_owned(), Value::String("x".repeat(100_000)))]);
    let run = |unique: &[&str], mib: u64| {
        let (_dir, repo) = repo();
        declare(&repo, &[label("N", unique)]);
        let limits = QueryLimits::default().with_max_memory_bytes(mib * MIB);
        Session::new(&repo).run_with(
            "UNWIND range(1, 100) AS i CREATE (:N {id: i, u: $v + i})",
            &parameters,
            &limits,
        )
    };
    run(&[], 30).expect("nothing to compare");
    let error = run(&["u"], 30).expect_err("two copies of 10 MB more");
    assert!(error.to_string().contains("memory"), "{error}");
    run(&["u"], 60).expect("it fits");

    // A secondary label's too (ADR-0130). Only an import or the library stores
    // one that has a key.
    let change = |unique: &[&str], mib: u64| {
        let (_dir, repo) = repo();
        declare(&repo, &[label("N", &[]), label("M", unique)]);
        let mut tx = repo.begin_write().expect("begin");
        for id in 1..=100 {
            let key = NodeKey::new("N", vec![ModelValue::Int(id)]).expect("key");
            let record = NodeRecord::new(["M".to_owned()], BTreeMap::new());
            tx.put_node(&key, &record).expect("put");
        }
        tx.save().expect("save");
        let limits = QueryLimits::default().with_max_memory_bytes(mib * MIB);
        Session::new(&repo).run_with("MATCH (n:N) SET n.u = $v + n.id", &parameters, &limits)
    };
    change(&[], 40).expect("nothing to compare");
    let error = change(&["u"], 40).expect_err("two copies of 10 MB more");
    assert!(error.to_string().contains("memory"), "{error}");
    change(&["u"], 80).expect("it fits");
}

/// The clock is read while the statement runs and again before it is saved,
/// so a write out of time leaves the workspace and the writer lock alone.
#[test]
fn a_write_out_of_time_changes_nothing() {
    let (_dir, repo) = repo();
    declare(&repo, &[label("N", BTreeMap::new())]);
    let limits = QueryLimits::default().with_wall_clock(Some(Duration::ZERO));
    for cypher in [
        "CREATE (:N {id: 1})",
        "UNWIND range(1, 10) AS i CREATE (:N {id: i})",
    ] {
        let error = Session::new(&repo)
            .run_with(cypher, &BTreeMap::new(), &limits)
            .expect_err(cypher);
        assert!(
            matches!(
                error,
                session::QueryError::Exec(ExecError::ResourceExceeded {
                    limit: ResourceLimit::WallClock,
                    ..
                })
            ),
            "{error:?}"
        );
    }
    assert_eq!(count(&repo), "Int(0)");
    Session::new(&repo)
        .run("CREATE (:N {id: 1})")
        .expect("the lock is free");
}

/// A seek on many numeric properties has two spellings of each value to try.
/// Past a few it is cheaper to scan, and the count must not wrap round.
#[test]
fn an_index_on_very_many_properties_falls_back_to_a_scan() {
    let (_dir, repo) = repo();
    let names: Vec<String> = (0..64).map(|i| format!("p{i}")).collect();
    let types = names
        .iter()
        .map(|name| (name.clone(), PropertyType::Int))
        .collect();
    let index = SchemaEntry::Index {
        name: "wide".into(),
        def: IndexDef::new("N", names.clone()).expect("index"),
    };
    declare(&repo, &[label("N", types), index]);
    let map: Vec<String> = names.iter().map(|name| format!("{name}: 1")).collect();
    let map = map.join(", ");
    let session = Session::new(&repo);
    session
        .run(&format!("CREATE (:N {{id: 1, {map}}})"))
        .expect("create");
    let outcome = session
        .run(&format!("MATCH (n:N {{{map}}}) RETURN n.id"))
        .expect("match");
    assert_eq!(outcome.result().rows.len(), 1);
}

/// Patterns are matched one inside another, so the rows in hand add up, and
/// each is counted: for each pattern, one row at its first node, one at its
/// second and one for the whole.
#[test]
fn nested_patterns_count_every_row_in_hand() {
    let mut graph = MemoryGraph::new();
    let node = graph.add_node(["N"], BTreeMap::new());
    for _ in 0..12 {
        graph.add_rel(&node, "R", &node, BTreeMap::new());
    }
    let runs_in = |patterns: usize, bytes: u64| {
        let nested = vec!["(:N)-->()"; patterns].join(", ");
        let query = format!(
            "WITH range(1, 10000) AS xs MATCH {nested} WITH size(xs) AS s LIMIT 1 RETURN s"
        );
        let limits = QueryLimits::default().with_max_memory_bytes(bytes);
        run_query_with_limits(&query, &graph, &BTreeMap::new(), &limits).is_ok()
    };
    let row = 960_000;
    assert!(runs_in(2, 12 * row));
    assert!(runs_in(12, 42 * row));
    assert!(!runs_in(12, 36 * row));
}

/// A lookup files the nodes the statement has changed by the value looked up
/// (ADR-0123), and that copy of the values counts from the next clause on.
#[test]
fn the_values_filed_for_a_lookup_are_counted() {
    use acetone_cypher::bind::{BindMode, bind};
    use acetone_cypher::exec::{
        GraphSnapshot, SingleVersion, catalogue_from_schema, execute_write_with_limits,
    };
    const NODES: u64 = 500;
    const BYTES: u64 = 4_000;
    let run = |indexed: bool| {
        let mut schema = vec![label("L", BTreeMap::new())];
        if indexed {
            schema.push(SchemaEntry::Index {
                name: "v".into(),
                def: IndexDef::new("L", vec!["v".into()]).expect("index"),
            });
        }
        let text = format!(
            "UNWIND range(1, {NODES}) AS i CREATE (:L {{id: i, v: $v}}) \
             WITH count(*) AS c MATCH (n:L {{v: 'none'}}) WITH count(n) AS c RETURN c"
        );
        let parsed = acetone_cypher::parse(&text).expect("parses");
        let catalogue = catalogue_from_schema(schema.clone());
        let bound = bind(&text, &parsed, &catalogue, BindMode::Lenient).expect("binds");
        let graph = GraphSnapshot::from_records_with_schema(&[], &[], &schema);
        let parameters =
            BTreeMap::from([("v".to_owned(), Value::String("x".repeat(BYTES as usize)))]);
        // Room for the values of the created nodes twice, but for nothing else.
        let limits = QueryLimits::default().with_max_memory_bytes(2 * NODES * BYTES);
        execute_write_with_limits(&bound, &SingleVersion::new(&graph), &parameters, &limits)
            .map(drop)
    };
    run(false).expect("a scan keeps no second copy");
    let error = run(true).expect_err("a lookup keeps one");
    assert!(error.to_string().contains("memory"), "{error}");
}
