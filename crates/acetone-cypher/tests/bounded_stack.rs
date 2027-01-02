//! How much stack a query takes does not grow with the length of its
//! patterns, and long chains of operators and deep nesting fit the stack a
//! thread has by default.

use std::collections::BTreeMap;

use acetone_cypher::error::ParseError;
use acetone_cypher::exec::run_query;
use acetone_cypher::exec::source::MemoryGraph;
use acetone_cypher::exec::value::Value;
use acetone_cypher::parser::{MAX_AST_DEPTH, MAX_DEPTH, parse};

/// `n` nodes, each related to the next. The first is an `F`.
fn chain(n: usize) -> MemoryGraph {
    let mut graph = MemoryGraph::new();
    let ids: Vec<_> = (0..n)
        .map(|i| {
            let label = if i == 0 { "F" } else { "N" };
            graph.add_node(
                [label],
                BTreeMap::from([("i".to_owned(), Value::Int(i as i64))]),
            )
        })
        .collect();
    for pair in ids.windows(2) {
        graph.add_rel(&pair[0], "R", &pair[1], BTreeMap::new());
    }
    graph
}

/// The one value that `query` returns, run on a thread with `stack` bytes. A
/// thread that needs more ends the test process.
fn answer_within(stack: usize, query: String, nodes: usize) -> String {
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(move || {
            let shown: String = query.chars().take(60).collect();
            let result = run_query(&query, &chain(nodes), &BTreeMap::new())
                .unwrap_or_else(|e| panic!("{shown}: {e:?}"));
            assert_eq!(result.rows.len(), 1, "{shown}");
            result.rows[0][0].format()
        })
        .expect("spawns")
        .join()
        .expect("answers")
}

const SMALL: usize = 256 << 10;

/// What a thread gets if nothing else is asked for.
const DEFAULT: usize = 2 << 20;

#[test]
fn a_long_pattern_takes_no_more_stack() {
    const STEPS: usize = 600;
    for (query, answer) in [
        // Walked to the right, to the left, and both ways from the middle.
        (
            format!("MATCH (:F){} RETURN count(*)", "-->()".repeat(STEPS)),
            "1",
        ),
        (
            format!(
                "MATCH (){}(:F) RETURN count(*)",
                "<--()".repeat(STEPS - 1) + "<--"
            ),
            "1",
        ),
        (
            format!(
                "MATCH (m {{i: 300}}) MATCH (){}(m){} RETURN count(*)",
                "-->()".repeat(299) + "-->",
                "-->()".repeat(300)
            ),
            "1",
        ),
        (
            format!("MATCH (:F){} RETURN count(*)", "-[*1..1]->()".repeat(STEPS)),
            "1",
        ),
        (
            format!(
                "MATCH (:F) RETURN size([(:F){} | 1])",
                "-->()".repeat(STEPS)
            ),
            "1",
        ),
        (
            format!(
                "MATCH (f:F) WHERE (f){} RETURN count(*)",
                "-->()".repeat(STEPS)
            ),
            "1",
        ),
        // One step more than there is.
        (
            format!(
                "MATCH (f:F) WHERE (f){} RETURN count(*)",
                "-->()".repeat(STEPS + 1)
            ),
            "0",
        ),
    ] {
        let shown: String = query.chars().take(60).collect();
        assert_eq!(answer_within(SMALL, query, STEPS + 1), answer, "{shown}");
    }
}

/// Comprehensions and predicates nested through the property maps of their
/// patterns cost the parser more stack than any other nesting. They parse
/// within a thread's default stack up to the depth at which they are refused.
#[test]
fn the_deepest_patterns_parse_within_the_default_stack() {
    for (before, after) in [
        ("[(:F {a: ", "})-->() | 1]"),
        ("[(:F)-[:R {a: ", "}]->() | 1]"),
        ("[(:F)-->({a: ", "}) | 1]"),
        ("[p = (:F)-[r:R|S*1..2 {a: ", "}]->(n:N) WHERE true | 1]"),
        ("({a: ", "})-->()"),
        ("()-[{a: ", "}]->()"),
        ("()-->({a: ", "})"),
    ] {
        let nested = |n: usize| format!("RETURN {}1{} AS x", before.repeat(n), after.repeat(n));
        let parsed = |query: String| {
            std::thread::Builder::new()
                .stack_size(DEFAULT)
                .spawn(move || parse(&query).map(drop))
                .expect("spawns")
                .join()
                .expect("parses")
        };
        // The innermost `1` is an expression too.
        parsed(nested(MAX_DEPTH - 1)).unwrap_or_else(|e| panic!("{before}: {e:?}"));
        assert!(
            matches!(
                parsed(nested(MAX_DEPTH)),
                Err(ParseError::RecursionLimit { .. })
            ),
            "{before}"
        );
    }
}

/// Each operator that chains and each kind of nesting listed here, as deep as
/// the parser allows.
#[test]
fn deep_expressions_fit_the_default_stack() {
    let chained = MAX_AST_DEPTH - 1;
    let nested = MAX_DEPTH - 2;
    let chain = |before: &str, middle: &str, after: &str, n: usize| {
        format!(
            "RETURN {}{middle}{} AS x",
            before.repeat(n),
            after.repeat(n)
        )
    };
    let mut queries = vec![
        chain("", "1", " + 1", chained),
        chain("", "true", " AND true", chained),
        chain("NOT ", "true", "", chained),
        chain("-", "(1)", "", chained),
        chain("", "1", " IS NULL", chained),
        chain("", "{a: null}", ".a", chained - 1),
        chain("", "[null]", "[0]", chained - 1),
        chain("", "[1]", "[0..1]", chained - 1),
        chain("[", "1", "]", nested),
        chain("{a: ", "1", "}", nested),
        chain("coalesce(", "1", ")", nested),
        chain("CASE WHEN true THEN ", "1", " END", nested),
        chain("[x IN [1] | ", "1", "]", nested),
        chain("any(x IN [1] WHERE ", "true", ")", nested),
        chain("reduce(a = 0, x IN [1] | ", "1", ")", nested),
        chain("[(:F)-->() | ", "1", "]", nested),
        // Through the property maps of a pattern's nodes and relationships.
        chain("[(:F {a: ", "1", "})-->() | 1]", nested),
        chain("[(:F)-[:R {a: ", "1", "}]->() | 1]", nested),
        chain("[(:F)-->({a: ", "1", "}) | 1]", nested),
    ];
    // Both limits at once, with each kind of operator.
    for (before, middle, after) in [
        ("", "1", " + 1"),
        ("", "true", " = true"),
        ("", "true", " AND true"),
        ("", "false", " OR false"),
        ("", "true", " XOR true"),
        ("NOT ", "true", ""),
        ("", "1", " IS NULL"),
        ("", "[1]", "[0..1]"),
        ("", "[null]", "[0]"),
        ("", "{a: null}", ".a"),
    ] {
        let operators = MAX_AST_DEPTH - nested - 3;
        queries.push(format!(
            "RETURN {}{}{middle}{}{}",
            "[(:F)-->() | ".repeat(nested),
            before.repeat(operators),
            after.repeat(operators),
            "]".repeat(nested)
        ));
    }
    for query in queries {
        answer_within(DEFAULT, query, 2);
    }
}
