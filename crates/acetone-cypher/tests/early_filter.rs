//! A `WHERE` that applies while its patterns are matched, and a `LIMIT` that
//! stops the match (ADR-0104): what they save, and that neither changes the
//! rows.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ops::ControlFlow;

use acetone_cypher::ast::Direction;
use acetone_cypher::bind::{BindMode, Catalogue, bind};
use acetone_cypher::exec::source::{GraphSource, MemoryGraph};
use acetone_cypher::exec::value::{EntityId, NodeValue, RelValue, Value};
use acetone_cypher::exec::{
    ExecError, Governor, NoProcedures, QueryLimits, QueryResult, ResourceLimit, SingleVersion,
    execute_with_governor,
};
use proptest::prelude::*;

fn run_with(
    query: &str,
    graph: &dyn GraphSource,
    limits: QueryLimits,
) -> (Result<QueryResult, ExecError>, u64) {
    let ast = acetone_cypher::parse(query).unwrap_or_else(|e| panic!("{query}: {e}"));
    let bound = bind(query, &ast, &Catalogue::empty(), BindMode::Lenient)
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    let governor = Governor::new(limits);
    let result = execute_with_governor(
        &bound,
        &SingleVersion::new(graph),
        &NoProcedures,
        &BTreeMap::new(),
        &governor,
    );
    (result.map(|(result, _)| result), governor.work_units())
}

fn rows(query: &str, graph: &dyn GraphSource) -> Vec<String> {
    let result = run_with(query, graph, QueryLimits::default())
        .0
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    texts(&result)
}

fn texts(result: &QueryResult) -> Vec<String> {
    result
        .rows
        .iter()
        .map(|row| row.iter().map(Value::format).collect::<Vec<_>>().join(" "))
        .collect()
}

/// `n` nodes `(:N {i: 0..n})`, each related to the next.
fn chain(n: i64) -> MemoryGraph {
    let mut graph = MemoryGraph::new();
    let ids: Vec<_> = (0..n)
        .map(|i| graph.add_node(["N"], BTreeMap::from([("i".to_owned(), Value::Int(i))])))
        .collect();
    for pair in ids.windows(2) {
        graph.add_rel(&pair[0], "R", &pair[1], BTreeMap::new());
    }
    graph
}

/// Counts the nodes a scan hands over.
struct Counting {
    inner: MemoryGraph,
    read: Cell<usize>,
}

impl GraphSource for Counting {
    fn all_nodes(&self) -> Vec<NodeValue> {
        let nodes = self.inner.all_nodes();
        self.read.set(self.read.get() + nodes.len());
        nodes
    }
    fn visit_nodes(&self, labels: &[String], f: &mut dyn FnMut(NodeValue) -> ControlFlow<()>) {
        self.inner.visit_nodes(labels, &mut |node| {
            self.read.set(self.read.get() + 1);
            f(node)
        });
    }
    fn expand(&self, n: &EntityId, d: Direction, t: &[String]) -> Vec<(RelValue, NodeValue)> {
        self.inner.expand(n, d, t)
    }
    fn node(&self, id: &EntityId) -> Option<NodeValue> {
        self.inner.node(id)
    }
}

fn limit(result: Result<QueryResult, ExecError>) -> ResourceLimit {
    match result {
        Err(ExecError::ResourceExceeded { limit, .. }) => limit,
        other => panic!("expected a limit, got {other:?}"),
    }
}

/// The two queries of acetone-yljb.4. Each cross product has over a million
/// rows.
#[test]
fn a_self_join_and_a_limited_cross_product_answer() {
    let graph = chain(1_100);
    // Memory for a few thousand rows, not for a million.
    let limits = QueryLimits::default().with_max_memory_bytes(5_000_000);
    let join = "MATCH (a:N), (b:N) WHERE a.i = b.i + 1 RETURN count(*)";
    let (result, _) = run_with(join, &graph, limits);
    assert_eq!(texts(&result.expect("joins")), ["1099"]);
    let one = "MATCH (a:N), (b:N) RETURN a.i LIMIT 1";
    let (result, work) = run_with(one, &graph, limits);
    assert_eq!(texts(&result.expect("limited")), ["0"]);
    assert!(work < 20, "{work}");
    // It is the filter and the limit that make the difference.
    let all = "MATCH (a:N), (b:N) RETURN count(*)";
    assert_eq!(
        limit(run_with(all, &graph, limits).0),
        ResourceLimit::MemoryBytes
    );
}

/// The work done says how early each condition applied.
#[test]
fn a_condition_applies_as_soon_as_its_variables_are_bound() {
    let graph = chain(200);
    let work = |query: &str| {
        let (result, work) = run_with(query, &graph, QueryLimits::default());
        result.unwrap_or_else(|e| panic!("{query}: {e}"));
        work
    };
    for (query, most) in [
        // On the first node, before the second pattern.
        ("MATCH (a:N), (b:N) WHERE a.i = 3 RETURN count(*)", 1_100),
        (
            "MATCH (a:N), (b:N) WHERE b.i > 190 AND a.i = 3 RETURN count(*)",
            500,
        ),
        // What walks a pattern or a list does so once the pattern ends.
        (
            "MATCH (a:N), (b:N) WHERE (a)-->(:N {i: 1}) RETURN count(*)",
            1_500,
        ),
        (
            "MATCH (a:N), (b:N) WHERE any(x IN [3] WHERE x = a.i) RETURN count(*)",
            2_000,
        ),
        (
            "MATCH p = (a:N), (b:N) WHERE nodes(p)[0].i = 3 RETURN count(*)",
            1_500,
        ),
        // Before anything is walked.
        ("MATCH (a:N), (b:N) WHERE 1 = 2 RETURN count(*)", 5),
        ("WITH 1 AS x MATCH (a:N) WHERE x = 2 RETURN count(*)", 5),
        // On each step of a walk: 200 first nodes, and then an edge or two.
        ("MATCH (a:N)-->(b)-->(c) WHERE a.i = 3 RETURN count(*)", 215),
        ("MATCH (a:N)-->(b)-->(c) WHERE b.i = 3 RETURN count(*)", 415),
        (
            "MATCH (a:N)-[*1..1]->(b)-->(c) WHERE b.i = 3 RETURN count(*)",
            415,
        ),
        (
            "OPTIONAL MATCH (a:N), (b:N) WHERE a.i = 3 RETURN count(*)",
            1_100,
        ),
    ] {
        assert!(work(query) < most, "{query}: {}", work(query));
    }
    assert!(work("MATCH (a:N), (b:N) WHERE a.i + b.i = 3 RETURN count(*)") > 40_000);
}

/// A limit stops the match, through plain projections, and the scan reads no
/// further.
#[test]
fn a_limit_stops_the_match_that_feeds_it() {
    for (query, most) in [
        ("MATCH (n:N) RETURN n.i LIMIT 1", 1),
        ("MATCH (n:N) RETURN n.i SKIP 2 LIMIT 3", 5),
        ("MATCH (n:N) WHERE n.i > 6 RETURN n.i LIMIT 1", 8),
        ("MATCH (n:N) WITH n.i AS i RETURN i + 1 AS j LIMIT 2", 2),
        (
            "MATCH (n:N) WITH n SKIP 1 WITH n SKIP 2 RETURN n.i LIMIT 1",
            4,
        ),
        ("MATCH (n:N) WITH n LIMIT 4 WHERE n.i > 2 RETURN n.i", 4),
        ("MATCH (n:N) RETURN n.i LIMIT 0", 0),
        ("OPTIONAL MATCH (n:N) RETURN n.i LIMIT 1", 1),
        ("UNWIND [1, 2] AS x MATCH (n:N) RETURN n.i LIMIT 1", 1),
        // These need every row.
        ("MATCH (n:N) RETURN n.i ORDER BY n.i DESC LIMIT 1", 100),
        ("MATCH (n:N) RETURN DISTINCT n.i LIMIT 1", 100),
        ("MATCH (n:N) RETURN count(n) AS c LIMIT 1", 100),
        ("MATCH (n:N) WITH n WHERE n.i > 1 RETURN n.i LIMIT 1", 100),
        ("MATCH (n:N) SET n.x = 1 RETURN n.i LIMIT 1", 100),
    ] {
        let graph = Counting {
            inner: chain(100),
            read: Cell::new(0),
        };
        let limited = rows(query, &graph);
        assert_eq!(graph.read.get(), most, "{query}");
        assert!(limited.len() <= 3, "{query}: {limited:?}");
    }
    let graph = chain(100);
    assert_eq!(
        rows("MATCH (n:N) RETURN n.i SKIP 2 LIMIT 3", &graph),
        ["2", "3", "4"]
    );
    assert_eq!(
        rows(
            "MATCH (n:N) WITH n SKIP 1 WITH n SKIP 2 RETURN n.i LIMIT 1",
            &graph
        ),
        ["3"]
    );
    assert_eq!(
        rows(
            "MATCH (n:N) WITH n LIMIT 4 WHERE n.i > 2 RETURN n.i",
            &graph
        ),
        ["3"]
    );
}

/// A second scan of the label, inside the first, is still made only once.
#[test]
fn a_limited_scan_that_ends_is_kept() {
    let graph = Counting {
        inner: chain(50),
        read: Cell::new(0),
    };
    let query = "MATCH (a:N), (b:N) WHERE b.i = a.i - 40 RETURN a.i LIMIT 1";
    assert_eq!(rows(query, &graph), ["40"]);
    // 41 of the first scan, and the whole of the second, once.
    assert_eq!(graph.read.get(), 91);
}

/// A limited scan sees what the statement has written so far.
#[test]
fn a_limited_scan_sees_pending_changes() {
    for write in [
        "MATCH (n:N {i: 1}) SET n:M SET n.i = 7 WITH count(*) AS c",
        "MATCH (n:N) WHERE n.i < 2 REMOVE n:N SET n:M WITH count(*) AS c",
        "MATCH (n:N {i: 0}) DETACH DELETE n WITH count(*) AS c",
        "CREATE (m:M:N {i: 8}) CREATE (:M {i: 9}) SET m.i = 5 WITH count(*) AS c",
        "CREATE (m:M {i: 8}) WITH m DELETE m WITH count(*) AS c",
    ] {
        for label in ["N", "M"] {
            let graph = chain(4);
            let all = format!("{write} MATCH (x:{label}) RETURN x.i");
            let expected = rows(&all, &graph);
            for limit in 0..6 {
                let query = format!("{all} LIMIT {limit}");
                let first = &expected[..limit.min(expected.len())];
                assert_eq!(rows(&query, &graph), first, "{query}");
            }
        }
    }
}

/// The limit on rows counts those returned, and a query that returns too many
/// is told so without making them all.
#[test]
fn the_row_limit_counts_what_is_returned() {
    let graph = chain(60);
    let limits = QueryLimits::default().with_max_result_rows(60);
    for query in [
        "MATCH (n:N) RETURN n.i",
        "MATCH (a:N), (b:N) RETURN count(*)",
        "MATCH (a:N), (b:N) RETURN a.i LIMIT 60",
        "MATCH (a:N), (b:N) RETURN DISTINCT a.i",
        "MATCH (a:N), (b:N) WITH a, b LIMIT 1000 RETURN a.i, count(b)",
        "UNWIND range(1, 1000) AS x WITH x WHERE x > 940 RETURN x",
        "UNWIND range(1, 1000) AS x CREATE (:M {x: x})",
    ] {
        let (result, _) = run_with(query, &graph, limits);
        result.unwrap_or_else(|e| panic!("{query}: {e}"));
    }
    for query in [
        "MATCH (a:N), (b:N) RETURN a.i",
        "MATCH (a:N), (b:N) RETURN a.i LIMIT 61",
        "MATCH (a:N), (b:N) RETURN DISTINCT a.i + b.i",
        "UNWIND range(1, 61) AS x RETURN x",
        "UNWIND range(1, 61) AS x RETURN x ORDER BY x",
        "UNWIND range(1, 61) AS x CREATE (m:M {x: x}) RETURN m",
    ] {
        let (result, _) = run_with(query, &graph, limits);
        assert_eq!(limit(result), ResourceLimit::ResultRows, "{query}");
    }
    let (_, work) = run_with("MATCH (a:N), (b:N) RETURN a.i", &graph, limits);
    assert!(work < 500, "{work}");
}

/// Applying a condition early raises no error that the `WHERE` as written
/// would not.
#[test]
fn an_early_condition_raises_no_error() {
    let graph = chain(4);
    // `10 / a.i` divides by zero on the first node.
    for guarded in [
        "MATCH (a:N), (b:N) WHERE b.i > 9 AND 10 / a.i > 1 RETURN a.i, b.i",
        "MATCH (a:N), (b:N) WHERE b.i > 9 AND a.i RETURN a.i, b.i",
        "MATCH (a:N) WHERE a.i > 9 AND 1 / 0 = 1 RETURN a.i",
        "MATCH (a:Nothing) WHERE 1 / 0 = 1 RETURN a.i",
    ] {
        assert_eq!(rows(guarded, &graph), [""; 0], "{guarded}");
    }
    assert_eq!(
        rows(
            "MATCH (a:N), (b:N) WHERE a.i + b.i = 6 AND 6 / a.i = 2 RETURN a.i, b.i",
            &graph
        ),
        ["3 3"]
    );
    for (query, message) in [
        (
            "MATCH (a:N), (b:N) WHERE b.i > 0 AND 10 / a.i > 1 RETURN a.i",
            "division by zero",
        ),
        ("MATCH (a:N) WHERE 1 / 0 = 1 RETURN a.i", "division by zero"),
        ("MATCH (a:N), (b:N) WHERE a.i RETURN a.i", "boolean"),
    ] {
        let error = run_with(query, &graph, QueryLimits::default())
            .0
            .expect_err(query)
            .to_string();
        assert!(error.contains(message), "{query}: {error}");
    }
}

/// What a condition had in hand when it failed is no longer counted once its
/// error has been put aside.
#[test]
fn a_failed_condition_leaves_nothing_counted() {
    let graph = chain(300);
    let query = "MATCH (n:N), (m:N {i: 1}) \
                 WHERE all(x IN range(0, 2000 + n.i) WHERE 10 / x > 1) AND m.i < 0 \
                 RETURN n.i";
    let limits = QueryLimits::default().with_max_memory_bytes(2_000_000);
    let result = run_with(query, &graph, limits).0;
    assert!(result.unwrap_or_else(|e| panic!("{e}")).rows.is_empty());
}

/// A costly condition is not evaluated for a match that one written before it
/// has yet to pass.
#[test]
fn a_costly_condition_waits_for_those_before_it() {
    let graph = chain(300);
    for costly in [
        "all(x IN range(0, 2000 + n.i) WHERE x >= 0)",
        "size(range(0, 2000 + n.i)) > 0",
    ] {
        let query = format!("MATCH (n:N), (m:N {{i: 1}}) WHERE m.i < 0 AND {costly} RETURN n.i");
        let (result, work) = run_with(&query, &graph, QueryLimits::default());
        assert!(result.expect("answers").rows.is_empty(), "{query}");
        assert!(work < 200_000, "{query}: {work}");
    }
}

/// Patterns are matched one inside another, which must not take stack without
/// bound.
#[test]
fn a_long_list_of_patterns_takes_bounded_stack() {
    let graph = chain(1);
    let query = format!("MATCH (a){} RETURN count(*)", ", (a)".repeat(20_000));
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || assert_eq!(rows(&query, &graph), ["1"]))
        .expect("spawns")
        .join()
        .expect("does not overflow");
}

const CONDITIONS: [&str; 15] = [
    "a.i = 1",
    "a.i < b.i",
    "a.i = b.j",
    "b.j IS NULL",
    "(a.i = 0 OR c.j > 1)",
    "NOT b.i IN [0, 2]",
    "c:M",
    "a.j = c.j",
    "(a)-->(b)",
    "size([(b)-->(x) | x]) > 0",
    "any(x IN [a.i, c.i] WHERE x > 1)",
    "CASE WHEN a.i > 1 THEN b.i > 1 ELSE true END",
    "6 / a.i > 2",
    "2 / c.i = b.i",
    "c.j",
];

const PATTERNS: [&str; 6] = [
    "(a:N), (b), (c:N)",
    "(a)-->(b), (c)",
    "(a)-->(b)-->(c)",
    "(a:N), (b)-->(c:M)",
    "(a)-[*1..2]->(b), (b)--(c)",
    "(c:M), (a)-->(b)<--(c)",
];

proptest! {
    /// The rows are those of a `WHERE` applied to whole matches, in the same
    /// order; a limit gives the first of them; and there is no new error.
    #[test]
    fn filtering_and_stopping_early_change_no_row(
        nodes in prop::collection::vec((any::<bool>(), prop::option::of(0i64..3)), 1..5),
        rels in prop::collection::vec((0usize..5, 0usize..5), 0..7),
        pattern in prop::sample::select(&PATTERNS[..]),
        conditions in prop::collection::vec(prop::sample::select(&CONDITIONS[..]), 1..5),
        optional in any::<bool>(),
        skip in 0usize..3,
        limit in 0usize..5,
    ) {
        let mut graph = MemoryGraph::new();
        let ids: Vec<_> = nodes
            .iter()
            .enumerate()
            .map(|(i, (second, j))| {
                let mut properties = BTreeMap::from([("i".to_owned(), Value::Int(i as i64))]);
                properties.extend(j.map(|j| ("j".to_owned(), Value::Int(j))));
                graph.add_node(if *second { vec!["N", "M"] } else { vec!["N"] }, properties)
            })
            .collect();
        for (from, to) in rels {
            if let (Some(from), Some(to)) = (ids.get(from), ids.get(to)) {
                graph.add_rel(from, "R", to, BTreeMap::new());
            }
        }
        let run = |query: &str| {
            run_with(query, &graph, QueryLimits::default()).0.map(|result| texts(&result))
        };
        let condition = conditions.join(" AND ");
        let early = format!("MATCH {pattern} WHERE {condition} RETURN a.i, b.i, c.i");
        let late = format!("MATCH {pattern} WITH a, b, c WHERE {condition} RETURN a.i, b.i, c.i");
        if let Ok(expected) = run(&late) {
            prop_assert_eq!(run(&early).expect("no new error"), expected.clone(), "{}", early);
            let limited = format!("{early} SKIP {skip} LIMIT {limit}");
            let first: Vec<_> = expected.iter().skip(skip).take(limit).cloned().collect();
            prop_assert_eq!(run(&limited).expect("no new error"), first, "{}", limited);
            if optional {
                let query = format!("OPTIONAL {early}");
                let nulls = vec!["null null null".to_owned()];
                let expected = if expected.is_empty() { nulls } else { expected };
                prop_assert_eq!(run(&query).expect("no new error"), expected, "{}", query);
            }
        }
    }
}

/// What is held for one way through a pattern is let go before the next.
#[test]
fn a_walk_holds_only_the_way_it_is_on() {
    let mut graph = MemoryGraph::new();
    let hub = graph.add_node(["F"], BTreeMap::new());
    for i in 0..300 {
        let node = graph.add_node(["N"], BTreeMap::from([("i".to_owned(), Value::Int(i))]));
        graph.add_rel(&hub, "R", &node, BTreeMap::new());
        let end = graph.add_node(["E"], BTreeMap::new());
        graph.add_rel(&node, "S", &end, BTreeMap::new());
    }
    let limits = QueryLimits::default().with_max_memory_bytes(40_000);
    for pattern in [
        "(f)-[:R]->(a)",
        "(f)-[:R]->(a)-[:S]->(b)",
        "(f)-[:R]->(a)-[:S*0..1]->(b)",
    ] {
        let query = format!("MATCH (f:F) RETURN size([{pattern} WHERE a.i < 0 | 1])");
        let result = run_with(&query, &graph, limits).0;
        let result = result.unwrap_or_else(|e| panic!("{pattern}: {e}"));
        assert_eq!(texts(&result), ["0"], "{pattern}");
    }
}

/// A match that ends at a node comes before those that go on from it, and a
/// node's relationships are taken in the order the graph gives them.
#[test]
fn a_variable_length_walk_goes_depth_first_in_order() {
    let mut graph = MemoryGraph::new();
    let mut node = |i| graph.add_node(["N"], BTreeMap::from([("i".to_owned(), Value::Int(i))]));
    let ids: Vec<_> = (0..6).map(&mut node).collect();
    for (from, to) in [(0, 1), (0, 2), (1, 3), (1, 4), (2, 5)] {
        graph.add_rel(&ids[from], "R", &ids[to], BTreeMap::new());
    }
    assert_eq!(
        rows("MATCH (:N {i: 0})-[*0..2]->(b) RETURN b.i", &graph),
        ["0", "1", "3", "4", "2", "5"]
    );
}

/// A pattern in a `WHERE` goes both ways from the node it is about.
#[test]
fn a_pattern_condition_goes_both_ways_from_its_node() {
    let query = "MATCH (a:N) WHERE ()-->(a)-->() RETURN a.i";
    assert_eq!(rows(query, &chain(3)), ["1"]);
}

/// Hops given as a list match nothing if one of them is no relationship.
#[test]
fn given_hops_must_all_be_relationships() {
    for (hops, count) in [("[r]", "1"), ("[r, null]", "0"), ("[r, 1]", "0")] {
        let query = format!(
            "MATCH (x:N {{i: 0}})-[r]->() WITH x, {hops} AS hops \
             MATCH (x)-[hops*]->(b) RETURN count(*)"
        );
        assert_eq!(rows(&query, &chain(3)), [count], "{hops}");
    }
}
