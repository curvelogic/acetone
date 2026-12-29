//! Scenario classification: what one TCK scenario says about acetone.
//!
//! Each query is parsed and bound, then run against a graph in memory where
//! the scenario can be. The graph has no schema and labels bind leniently,
//! as the TCK's graphs are schema-free. The rules:
//!
//! - **Passed**: the rows, side effects and control queries matched, or the
//!   TCK demanded a compile-time error and acetone gave it. A binder error is
//!   checked against the error the TCK names. A parse error is not, because
//!   the parser has no such name to give.
//! - **Failed**: acetone disagrees with the TCK. It accepted a query the TCK
//!   refuses at compile time, refused a query the TCK accepts, or gave a
//!   wrong result ([`FailureKind`]).
//! - **Unsupported**: acetone declined a construct it does not claim to
//!   support, refused an invalid query with a different error, or the harness
//!   cannot run the scenario ([`UnsupportedReason`]).
//!
//! A refusal counts as a decline only where it names a deferred function or
//! the query uses deferred syntax. Being a write is not a reason.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use acetone_cypher::bind::{BindError, BindMode, Catalogue, bind};
use acetone_cypher::exec::value::{EntityId, Value};
use acetone_cypher::exec::{
    self, EmptyGraph, ExecError, GraphSource, MemoryGraph, SingleVersion, execute_write,
};
use acetone_cypher::lex::{TokenKind, lex};

use crate::expected;
use crate::scenario::{Expectation, ScenarioPlan};
use crate::vocabulary::ErrorPhase;

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// The outcome the TCK demands was observed.
    Passed,
    /// Acetone demonstrably disagrees with the TCK.
    Failed {
        kind: FailureKind,
        reason: String,
    },
    Unsupported(UnsupportedReason),
}

/// A [`Verdict`] without its details.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Passed,
    Failed,
    Unsupported,
}

impl Verdict {
    pub fn outcome(&self) -> Outcome {
        match self {
            Verdict::Passed => Outcome::Passed,
            Verdict::Failed { .. } => Outcome::Failed,
            Verdict::Unsupported(_) => Outcome::Unsupported,
        }
    }
}

/// How acetone disagrees with the TCK.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// Compiled a query the TCK requires to be refused at compile time.
    AcceptedInvalid,
    /// Refused to compile a query the TCK requires to compile.
    RefusedValid,
    /// Ran a valid query and got the wrong rows, side effects or an error.
    WrongResult,
}

fn refused_valid(reason: String) -> Verdict {
    Verdict::Failed {
        kind: FailureKind::RefusedValid,
        reason,
    }
}

fn wrong_result(reason: String) -> Verdict {
    Verdict::Failed {
        kind: FailureKind::WrongResult,
        reason,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsupportedReason {
    /// The harness cannot run or check the scenario, or the executor
    /// declined it as unsupported.
    Executor,
    /// Acetone refuses the query at compile time, as the TCK demands, but
    /// with a different error from the one the TCK names.
    CompileClassification,
    /// Acetone refuses syntax or a function it does not claim to support.
    DeferredSyntax,
}

/// Whether the query uses syntax outside the v0.1 subset: `FOREACH` and the
/// shortest-path functions, which spec §5.1 defers, and `UNION` and `EXISTS`,
/// which it does not list. Asked only about a query acetone refused: such a
/// refusal is neither Failed nor Passed, because declining a construct
/// wholesale proves nothing about the flaw the scenario tests.
///
/// It reads tokens, with what follows them, so a string or a property that
/// merely shares the name does not count. A query that does not lex uses no
/// deferred syntax: its refusal is about the text itself.
///
/// The other §5.1 deferrals (`CALL {}` subqueries, map projections) have no
/// keyword to find, so refusing one counts as Failed, against acetone.
fn uses_deferred_syntax(query: &str) -> bool {
    let Ok(tokens) = lex(query) else {
        return false;
    };
    let word = |kind: &TokenKind| match kind {
        TokenKind::Ident {
            name,
            backquoted: false,
        } => Some(name.to_ascii_uppercase()),
        _ => None,
    };
    (0..tokens.len().saturating_sub(1)).any(|i| {
        let Some(name) = word(&tokens[i].kind) else {
            return false;
        };
        // `n.union` is a property, and `AS union` names a variable.
        if i > 0 {
            let before = &tokens[i - 1].kind;
            if *before == TokenKind::Dot || word(before).as_deref() == Some("AS") {
                return false;
            }
        }
        let next = &tokens[i + 1].kind;
        match name.as_str() {
            "FOREACH" | "SHORTESTPATH" | "ALLSHORTESTPATHS" => matches!(next, TokenKind::LParen),
            // The function form and the subquery form.
            "EXISTS" => matches!(next, TokenKind::LParen | TokenKind::LBrace),
            // Followed by `ALL` or the next query's first clause.
            "UNION" => word(next).is_some_and(|next| {
                [
                    "ALL", "MATCH", "OPTIONAL", "UNWIND", "WITH", "RETURN", "CALL", "CREATE",
                    "MERGE",
                ]
                .contains(&next.as_str())
            }),
            _ => false,
        }
    })
}

/// Functions outside the v0.1 subset whose absence is deliberate:
/// temporal constructors (spec §5.1 defers "full temporal arithmetic"),
/// spatial (not in scope), and aggregates beyond the §5.1 list (count,
/// sum, avg, min, max, collect). An UnknownFunction rejection naming one
/// of these is deferral, not a defect.
const DEFERRED_FUNCTIONS: &[&str] = &[
    "date",
    "datetime",
    "localdatetime",
    "localtime",
    "time",
    "duration",
    "point",
    "distance",
    "percentileCont",
    "percentileDisc",
    "stDev",
    "stDevP",
    // Nondeterministic; not in the §5.1 subset.
    "rand",
];

fn is_deferred_bind_error(error: &BindError) -> bool {
    match error {
        BindError::UnknownFunction { name, .. } => {
            // Namespaced temporal functions (`datetime.truncate`,
            // `duration.between`) defer with their namespace.
            let head = name.split('.').next().unwrap_or(name);
            DEFERRED_FUNCTIONS
                .iter()
                .any(|f| f.eq_ignore_ascii_case(head))
        }
        _ => false,
    }
}

pub fn classify(plan: &ScenarioPlan) -> Verdict {
    let Some(query) = &plan.query else {
        // No `When executing query:` step, so nothing to judge.
        return Verdict::Unsupported(UnsupportedReason::Executor);
    };
    // Parse, then bind leniently against an empty catalogue: TCK graphs are
    // schema-free.
    let front_end = match acetone_cypher::parse(query) {
        Err(e) => FrontEnd::ParseRejected(e),
        Ok(parsed) => match bind(query, &parsed, &Catalogue::empty(), BindMode::Lenient) {
            // Scenarios that register their own stub procedures need
            // executor-side procedure infrastructure; the binder refusing
            // the unregistered name is not a defect.
            Err(BindError::ProcedureNotFound { .. }) if plan.needs_procedures => {
                return Verdict::Unsupported(UnsupportedReason::Executor);
            }
            Err(e) => FrontEnd::BindRejected(e),
            Ok(_) => FrontEnd::Accepted {
                writes: parsed.clauses.iter().any(|clause| clause.is_write()),
            },
        },
    };

    match &plan.expectation {
        Expectation::Error {
            error_type,
            phase: ErrorPhase::CompileTime,
            detail,
        } => match &front_end {
            // The parser or binder rejects a deferred construct
            // wholesale, so the rejection says nothing about the flaw
            // under test — crediting it would inflate the pass rate with
            // passes that evaporate when the deferred syntax lands.
            FrontEnd::ParseRejected(_) if uses_deferred_syntax(query) => {
                Verdict::Unsupported(UnsupportedReason::DeferredSyntax)
            }
            FrontEnd::BindRejected(e)
                if uses_deferred_syntax(query) || is_deferred_bind_error(e) =>
            {
                Verdict::Unsupported(UnsupportedReason::DeferredSyntax)
            }
            // The TCK demanded a compile-time SyntaxError and the parser
            // delivered one. (The rejection *reason* is not verified —
            // the parser cannot know it.)
            FrontEnd::ParseRejected(_) if error_type == "SyntaxError" => Verdict::Passed,
            FrontEnd::ParseRejected(_) => {
                Verdict::Unsupported(UnsupportedReason::CompileClassification)
            }
            // The binder rejected: Passed only on a detail-verified match
            // (SyntaxError covers post-parse compile errors in TCK
            // vocabulary; ProcedureError maps to ProcedureNotFound).
            FrontEnd::BindRejected(e) => {
                let class_matches = match error_type.as_str() {
                    "SyntaxError" => !matches!(e, BindError::ProcedureNotFound { .. }),
                    "ProcedureError" => matches!(e, BindError::ProcedureNotFound { .. }),
                    _ => false,
                };
                match e.tck_detail() {
                    Some(our_detail) if class_matches && our_detail == detail => Verdict::Passed,
                    _ => Verdict::Unsupported(UnsupportedReason::CompileClassification),
                }
            }
            // An error when the query runs would not count either: whether
            // one comes depends on the data, and the TCK demands it before.
            FrontEnd::Accepted { .. } => Verdict::Failed {
                kind: FailureKind::AcceptedInvalid,
                reason: format!(
                    "TCK requires {error_type} ({detail}) at compile time, acetone accepted the query"
                ),
            },
        },
        Expectation::Error {
            phase: ErrorPhase::Runtime,
            ..
        } => match &front_end {
            // Runtime-error scenarios are compile-valid by definition: a
            // front-end rejection is a defect unless the syntax is
            // deferred.
            FrontEnd::ParseRejected(e) if !uses_deferred_syntax(query) => refused_valid(format!(
                "TCK requires this query to compile, parser rejected it: {e}"
            )),
            FrontEnd::BindRejected(e)
                if !uses_deferred_syntax(query) && !is_deferred_bind_error(e) =>
            {
                refused_valid(format!(
                    "TCK requires this query to compile, binder rejected it: {e}"
                ))
            }
            FrontEnd::ParseRejected(_) | FrontEnd::BindRejected(_) => {
                Verdict::Unsupported(UnsupportedReason::DeferredSyntax)
            }
            FrontEnd::Accepted { .. } => Verdict::Unsupported(UnsupportedReason::Executor),
        },
        Expectation::Error {
            phase: ErrorPhase::AnyTime,
            ..
        } => match &front_end {
            // "Any time" allows compile-time rejection, but the TCK still
            // pins the error class, which we do not verify here.
            FrontEnd::ParseRejected(_) | FrontEnd::BindRejected(_) => {
                Verdict::Unsupported(UnsupportedReason::CompileClassification)
            }
            FrontEnd::Accepted { .. } => Verdict::Unsupported(UnsupportedReason::Executor),
        },
        expectation @ (Expectation::Rows { .. } | Expectation::EmptyResult | Expectation::None) => {
            match &front_end {
                FrontEnd::ParseRejected(e) if !uses_deferred_syntax(query) => refused_valid(
                    format!("TCK requires this query to be valid, parser rejected it: {e}"),
                ),
                FrontEnd::BindRejected(e)
                    if !uses_deferred_syntax(query) && !is_deferred_bind_error(e) =>
                {
                    refused_valid(format!(
                        "TCK requires this query to be valid, binder rejected it: {e}"
                    ))
                }
                FrontEnd::ParseRejected(_) | FrontEnd::BindRejected(_) => {
                    Verdict::Unsupported(UnsupportedReason::DeferredSyntax)
                }
                // Write scenarios (acetone-1h7) run their setup graph and
                // the query under test in memory, then verify both the
                // returned rows and the openCypher side effects.
                FrontEnd::Accepted { writes: true } => fixture_verify(plan, query, expectation),
                FrontEnd::Accepted { writes: false } => {
                    execute_and_verify(plan, query, expectation)
                }
            }
        }
    }
}

/// Execute a front-end-accepted scenario when its fixtures need nothing
/// the executor lacks (named fixture graphs, parameter tables and stub
/// procedures need harness plumbing), and verify the result against the
/// expected table. A read scenario carrying `having executed:` setup or
/// control queries routes through the same fixture machinery as the
/// write path (acetone-cbl.2): the setup graph is built statement by
/// statement, the read runs against it, and the "no side effects"
/// assertion stays load-bearing.
fn execute_and_verify(plan: &ScenarioPlan, query: &str, expectation: &Expectation) -> Verdict {
    let executable = plan.named_graph.is_none() && !plan.has_parameters && !plan.needs_procedures;
    if !executable {
        return Verdict::Unsupported(UnsupportedReason::Executor);
    }
    if !plan.setup_queries.is_empty() || !plan.controls.is_empty() {
        return fixture_verify(plan, query, expectation);
    }
    let outcome = exec::run_query(query, &EmptyGraph, &std::collections::BTreeMap::new());
    let result = match outcome {
        // Feature gaps stay Unsupported; genuine runtime failures on a
        // scenario the TCK requires to succeed are defects.
        Err(exec::QueryError::Exec(ExecError::Unsupported { .. })) => {
            return Verdict::Unsupported(UnsupportedReason::Executor);
        }
        Err(e) => {
            return wrong_result(format!(
                "TCK requires this query to succeed, execution failed: {e}"
            ));
        }
        Ok(result) => result,
    };
    verify_rows(expectation, &result)
}

/// A write query's execution failure, distinguishing a front-end rejection
/// (only reachable for setup statements) from an executor error.
enum WriteRunError {
    Front,
    Exec(ExecError),
}

/// Parse, bind (leniently, schema-free like the rest of the TCK backend)
/// and execute one write statement against `graph`, returning its result
/// and net changes.
fn run_write_once(
    query: &str,
    graph: &MemoryGraph,
    params: &std::collections::BTreeMap<String, acetone_cypher::exec::Value>,
) -> Result<(exec::QueryResult, exec::WriteChanges), WriteRunError> {
    let parsed = acetone_cypher::parse(query).map_err(|_| WriteRunError::Front)?;
    let bound = bind(query, &parsed, &Catalogue::empty(), BindMode::Lenient)
        .map_err(|_| WriteRunError::Front)?;
    let resolver = SingleVersion::new(graph);
    execute_write(&bound, &resolver, params).map_err(WriteRunError::Exec)
}

/// Run a fixture-backed scenario end to end in memory (acetone-1h7 for
/// writes; acetone-cbl.2 extends it to reads): build the setup graph one
/// statement at a time, execute the query under test, and verify its
/// rows, its openCypher side effects (a read must show none) and any
/// control queries. Fixtures needing a named graph, parameters or stub
/// procedures remain beyond the harness.
///
/// Side effects are read from the *graph delta* (state before the query vs
/// state after its changes are applied), not from the executor's per-op
/// counters, because openCypher counts graph-state changes: distinct label
/// tokens (`CREATE (:L),(:L)` is `+labels 1`), net node identities
/// (`CREATE (n) DELETE n` is `+nodes 0`) and net property values.
fn fixture_verify(plan: &ScenarioPlan, query: &str, expectation: &Expectation) -> Verdict {
    if plan.named_graph.is_some() || plan.has_parameters || plan.needs_procedures {
        return Verdict::Unsupported(UnsupportedReason::Executor);
    }
    let params = BTreeMap::new();
    let mut graph = MemoryGraph::new();
    // A setup statement the front end or executor cannot handle means the
    // fixture cannot be built — Unsupported, not a defect in the query.
    for setup in &plan.setup_queries {
        match run_write_once(setup, &graph, &params) {
            Ok((_, changes)) => graph.apply(&changes),
            Err(_) => return Verdict::Unsupported(UnsupportedReason::Executor),
        }
    }
    let before = GraphMetrics::of(&graph);
    let (result, changes) = match run_write_once(query, &graph, &params) {
        Ok(pair) => pair,
        Err(WriteRunError::Exec(ExecError::Unsupported { .. })) | Err(WriteRunError::Front) => {
            return Verdict::Unsupported(UnsupportedReason::Executor);
        }
        Err(WriteRunError::Exec(e)) => {
            return wrong_result(format!(
                "TCK requires this write to succeed, execution failed: {e}"
            ));
        }
    };
    // A write scenario asserts its side effects even when it returns no
    // rows, so check them first (against the graph delta).
    graph.apply(&changes);
    if let Some(expected) = &plan.side_effects {
        let actual = GraphMetrics::of(&graph).delta_from(&before);
        if let Some(reason) = compare_side_effects(expected, &actual) {
            return wrong_result(reason);
        }
    }
    let main = verify_rows(expectation, &result);
    if main != Verdict::Passed {
        return main;
    }
    // Control queries verify the graph the write left behind: each runs
    // read-only against the post-write state, with its own expectation.
    for check in &plan.controls {
        if matches!(
            check.expectation,
            Expectation::Error { .. } | Expectation::None
        ) {
            // No control table the harness models — not verifiable.
            return Verdict::Unsupported(UnsupportedReason::Executor);
        }
        let (control_result, _) = match run_write_once(&check.query, &graph, &params) {
            Ok(pair) => pair,
            Err(WriteRunError::Exec(ExecError::Unsupported { .. })) | Err(WriteRunError::Front) => {
                return Verdict::Unsupported(UnsupportedReason::Executor);
            }
            Err(WriteRunError::Exec(e)) => {
                return wrong_result(format!("control query failed to execute: {e}"));
            }
        };
        match verify_rows(&check.expectation, &control_result) {
            Verdict::Passed => {}
            Verdict::Failed { reason, .. } => {
                return wrong_result(format!("control query: {reason}"));
            }
            unsupported => return unsupported,
        }
    }
    Verdict::Passed
}

/// A snapshot of the graph properties openCypher side effects are counted
/// against: node and relationship identities, the set of distinct label
/// tokens, and every element property keyed by `(element id, key)`.
struct GraphMetrics {
    node_ids: HashSet<EntityId>,
    rel_ids: HashSet<EntityId>,
    labels: HashSet<String>,
    props: HashMap<(EntityId, String), Value>,
}

impl GraphMetrics {
    fn of(graph: &MemoryGraph) -> Self {
        let mut m = GraphMetrics {
            node_ids: HashSet::new(),
            rel_ids: HashSet::new(),
            labels: HashSet::new(),
            props: HashMap::new(),
        };
        // A null-valued property does not exist in openCypher (`{p: null}`
        // stores nothing), so it must not count towards `±properties`.
        for node in graph.all_nodes() {
            m.node_ids.insert(node.id.clone());
            for label in &node.labels {
                m.labels.insert(label.clone());
            }
            for (key, value) in &node.properties {
                if !value.is_null() {
                    m.props
                        .insert((node.id.clone(), key.clone()), value.clone());
                }
            }
        }
        for rel in graph.all_rels() {
            m.rel_ids.insert(rel.id.clone());
            for (key, value) in &rel.properties {
                if !value.is_null() {
                    m.props.insert((rel.id.clone(), key.clone()), value.clone());
                }
            }
        }
        m
    }

    /// The openCypher side effects that turn `before` into `self`, named as
    /// the TCK does (`+nodes`, `-properties`, …); zero effects are omitted.
    fn delta_from(&self, before: &GraphMetrics) -> BTreeMap<String, u64> {
        let mut effects = BTreeMap::new();
        let mut put = |name: &str, count: usize| {
            if count > 0 {
                effects.insert(name.to_string(), count as u64);
            }
        };
        put("+nodes", self.node_ids.difference(&before.node_ids).count());
        put("-nodes", before.node_ids.difference(&self.node_ids).count());
        put(
            "+relationships",
            self.rel_ids.difference(&before.rel_ids).count(),
        );
        put(
            "-relationships",
            before.rel_ids.difference(&self.rel_ids).count(),
        );
        put("+labels", self.labels.difference(&before.labels).count());
        put("-labels", before.labels.difference(&self.labels).count());
        // openCypher counts properties per operation, not by net state:
        // overwriting an existing value both removes the old (`-1`) and sets
        // the new (`+1`). So a *changed* value counts on both sides; a newly
        // present one only on `+`, and a vanished one only on `-`.
        let changed = self
            .props
            .iter()
            .filter(|(k, v)| {
                before
                    .props
                    .get(*k)
                    .is_some_and(|old| !values_equal(old, v))
            })
            .count();
        let newly_present = self
            .props
            .iter()
            .filter(|(k, _)| !before.props.contains_key(*k))
            .count();
        let gone = before
            .props
            .keys()
            .filter(|k| !self.props.contains_key(*k))
            .count();
        put("+properties", newly_present + changed);
        put("-properties", gone + changed);
        effects
    }
}

/// Structural equality of two property values. `Value` has no `PartialEq`
/// (three-valued comparison; `Float`), so compare canonical debug forms —
/// exact for the property value types (primitives and lists thereof), and
/// type-distinct (`1` ≠ `1.0`).
fn values_equal(a: &Value, b: &Value) -> bool {
    format!("{a:?}") == format!("{b:?}")
}

/// Compare expected against actual side effects: every named effect must
/// match, and any effect not named must be zero. Returns a mismatch
/// description, or `None` on an exact match.
fn compare_side_effects(
    expected: &BTreeMap<String, u64>,
    actual: &BTreeMap<String, u64>,
) -> Option<String> {
    let names: BTreeSet<&String> = expected.keys().chain(actual.keys()).collect();
    for name in names {
        let want = expected.get(name).copied().unwrap_or(0);
        let got = actual.get(name).copied().unwrap_or(0);
        if want != got {
            return Some(format!("side effect {name}: expected {want}, got {got}"));
        }
    }
    None
}

/// Verify a query's result rows against the scenario's expected table.
fn verify_rows(expectation: &Expectation, result: &exec::QueryResult) -> Verdict {
    match expectation {
        Expectation::EmptyResult => {
            if result.rows.is_empty() {
                Verdict::Passed
            } else {
                wrong_result(format!(
                    "expected an empty result, got {} rows",
                    result.rows.len()
                ))
            }
        }
        Expectation::Rows {
            header,
            rows,
            ordered,
            lists_unordered,
        } => {
            if *lists_unordered {
                // List-order-insensitive comparison is not modelled yet.
                return Verdict::Unsupported(UnsupportedReason::Executor);
            }
            match expected::parse_table(header, rows, *ordered) {
                Err(expected::ExpectedError::UnsupportedNotation(_)) => {
                    Verdict::Unsupported(UnsupportedReason::Executor)
                }
                Err(expected::ExpectedError::Malformed(cell)) => {
                    wrong_result(format!("harness cannot parse expected cell {cell:?}"))
                }
                Ok(table) => match expected::compare(&table, result) {
                    None => Verdict::Passed,
                    Some(mismatch) => wrong_result(format!("result mismatch: {mismatch}")),
                },
            }
        }
        // No modelled outcome: executing without error is all we can
        // check, which is not verification.
        Expectation::None => Verdict::Unsupported(UnsupportedReason::Executor),
        Expectation::Error { .. } => unreachable!("handled by caller"),
    }
}

enum FrontEnd {
    ParseRejected(acetone_cypher::ParseError),
    BindRejected(BindError),
    Accepted {
        /// The query has a clause that writes to the graph.
        writes: bool,
    },
}

/// Parse statistics over the corpus's queries-under-test: how much of the
/// TCK's query surface the parser accepts today. Setup queries are excluded
/// (they are Level W by construction).
#[derive(Debug, Default, serde::Serialize)]
pub struct ParseStats {
    pub queries: usize,
    pub parse_ok: usize,
    pub parse_err_deferred: usize,
    pub parse_err_other: usize,
    /// Every rejection, named, so that the conformance statement can list
    /// and justify each one.
    pub rejections: Vec<ParseRejection>,
}

/// One query the parser declines, with enough identity to look it up in
/// the corpus and enough of the error to justify the decline.
#[derive(Debug, serde::Serialize)]
pub struct ParseRejection {
    pub feature_path: String,
    pub scenario_name: String,
    /// True when the query uses syntax outside the v0.1 target subset —
    /// spec §5.1's explicit deferrals plus the wider set
    /// `uses_deferred_syntax` covers (e.g. `UNION`, `EXISTS { … }`).
    /// False marks a rejection needing its own reason.
    pub deferred_syntax: bool,
    /// The verdict on the scenario this rejection belongs to.
    pub outcome: Outcome,
    pub error: String,
}

/// `verdicts` are those of `plans`, in the same order.
pub fn parse_stats(plans: &[ScenarioPlan], verdicts: &[Verdict]) -> ParseStats {
    let mut stats = ParseStats::default();
    for (plan, verdict) in plans.iter().zip(verdicts) {
        let Some(query) = &plan.query else { continue };
        stats.queries += 1;
        match acetone_cypher::parse(query) {
            Ok(_) => stats.parse_ok += 1,
            Err(err) => {
                let deferred_syntax = uses_deferred_syntax(query);
                if deferred_syntax {
                    stats.parse_err_deferred += 1;
                } else {
                    stats.parse_err_other += 1;
                }
                stats.rejections.push(ParseRejection {
                    feature_path: plan.feature_path.clone(),
                    scenario_name: plan.scenario_name.clone(),
                    deferred_syntax,
                    outcome: verdict.outcome(),
                    error: err.to_string(),
                });
            }
        }
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenario::Expectation;

    fn plan(query: &str, expectation: Expectation) -> ScenarioPlan {
        ScenarioPlan {
            feature_path: "test.feature".into(),
            scenario_name: "test".into(),
            setup_queries: vec![],
            named_graph: None,
            has_parameters: false,
            needs_procedures: false,
            query: Some(query.into()),
            expectation,
            controls: Vec::new(),
            side_effects: None,
        }
    }

    fn compile_error(error_type: &str) -> Expectation {
        Expectation::Error {
            error_type: error_type.into(),
            phase: ErrorPhase::CompileTime,
            detail: "whatever".into(),
        }
    }

    /// A write scenario: optional setup graph, the query under test, its
    /// expected rows and side effects.
    fn write_plan(
        setup: &[&str],
        query: &str,
        expectation: Expectation,
        effects: &[(&str, u64)],
    ) -> ScenarioPlan {
        let mut p = plan(query, expectation);
        p.setup_queries = setup.iter().map(|s| s.to_string()).collect();
        p.side_effects = Some(effects.iter().map(|(k, v)| (k.to_string(), *v)).collect());
        p
    }

    fn empty_rows(cols: &[&str]) -> Expectation {
        Expectation::Rows {
            header: cols.iter().map(|c| c.to_string()).collect(),
            rows: vec![],
            ordered: false,
            lists_unordered: false,
        }
    }

    #[test]
    fn create_side_effects_are_verified() {
        // +nodes, +labels (one distinct token per label name), +properties.
        let v = classify(&write_plan(
            &[],
            "CREATE (:A:B {x: 1, y: 2})",
            Expectation::EmptyResult,
            &[("+nodes", 1), ("+labels", 2), ("+properties", 2)],
        ));
        assert_eq!(v, Verdict::Passed);
    }

    #[test]
    fn duplicate_label_token_counts_once() {
        // openCypher counts distinct label tokens, not per-node labels.
        let v = classify(&write_plan(
            &[],
            "CREATE (:L), (:L)",
            Expectation::EmptyResult,
            &[("+nodes", 2), ("+labels", 1)],
        ));
        assert_eq!(v, Verdict::Passed);
    }

    #[test]
    fn created_then_deleted_node_nets_out() {
        let v = classify(&write_plan(
            &[],
            "CREATE (n) DELETE n",
            Expectation::EmptyResult,
            &[],
        ));
        assert_eq!(v, Verdict::Passed);
    }

    #[test]
    fn null_valued_property_is_not_counted() {
        let v = classify(&write_plan(
            &[],
            "CREATE ({id: 12, name: null})",
            Expectation::EmptyResult,
            &[("+nodes", 1), ("+properties", 1)],
        ));
        assert_eq!(v, Verdict::Passed);
    }

    #[test]
    fn setup_graph_and_overwrite_counts_both_sides() {
        // Overwriting an existing value is `+properties 1` and
        // `-properties 1`; the setup graph is built first.
        let v = classify(&write_plan(
            &["CREATE (:N {num: 42})"],
            "MATCH (n:N) SET n.num = 43 RETURN n LIMIT 0",
            empty_rows(&["n"]),
            &[("+properties", 1), ("-properties", 1)],
        ));
        assert_eq!(v, Verdict::Passed);
    }

    #[test]
    fn delete_of_a_node_with_a_property_removes_it() {
        let v = classify(&write_plan(
            &["CREATE (:N {num: 42})"],
            "MATCH (n:N) DELETE n",
            Expectation::EmptyResult,
            &[("-nodes", 1), ("-labels", 1), ("-properties", 1)],
        ));
        assert_eq!(v, Verdict::Passed);
    }

    #[test]
    fn a_wrong_side_effect_count_fails() {
        let v = classify(&write_plan(
            &[],
            "CREATE (:A)",
            Expectation::EmptyResult,
            &[("+nodes", 2)],
        ));
        assert!(matches!(v, Verdict::Failed { .. }));
    }

    #[test]
    fn parser_rejection_passes_expected_syntax_error() {
        let verdict = classify(&plan(
            "MATCH (n:Host RETURN n",
            compile_error("SyntaxError"),
        ));
        assert_eq!(verdict, Verdict::Passed);
    }

    fn failed_as(verdict: &Verdict) -> Option<FailureKind> {
        match verdict {
            Verdict::Failed { kind, .. } => Some(*kind),
            _ => None,
        }
    }

    #[test]
    fn accepting_a_query_the_tck_refuses_is_a_failure() {
        // openCypher types `size` over a path as a compile-time error.
        let verdict = classify(&plan(
            "MATCH p = (a)-[*]->(b) RETURN size(p)",
            compile_error("SyntaxError"),
        ));
        assert_eq!(failed_as(&verdict), Some(FailureKind::AcceptedInvalid));
        let Verdict::Failed { reason, .. } = verdict else {
            unreachable!()
        };
        assert!(reason.contains("SyntaxError (whatever)"), "{reason}");
        // A name shared with a deferred keyword does not excuse it.
        let verdict = classify(&plan(
            "MATCH p = (a)-[*]->(b) WHERE a.exists = 'UNION' RETURN size(p)",
            compile_error("SyntaxError"),
        ));
        assert_eq!(failed_as(&verdict), Some(FailureKind::AcceptedInvalid));
    }

    #[test]
    fn refusing_with_another_error_is_unsupported() {
        let verdict = classify(&plan("MATCH (n) RETURN m", compile_error("SyntaxError")));
        assert_eq!(
            verdict,
            Verdict::Unsupported(UnsupportedReason::CompileClassification)
        );
    }

    fn rows(header: &[&str], cells: &[&[&str]], ordered: bool) -> Expectation {
        Expectation::Rows {
            header: header.iter().map(|s| s.to_string()).collect(),
            rows: cells
                .iter()
                .map(|row| row.iter().map(|s| s.to_string()).collect())
                .collect(),
            ordered,
            lists_unordered: false,
        }
    }

    #[test]
    fn valid_query_that_fails_to_parse_is_a_failure() {
        // A read query the TCK expects to succeed; if the parser rejected
        // it, that must surface as Failed, not vanish into Unsupported.
        // (An empty graph makes MATCH yield no rows: expected table empty.)
        let verdict = classify(&plan("MATCH (n) RETURN n", rows(&["n"], &[], false)));
        assert_eq!(verdict, Verdict::Passed);

        let verdict = classify(&plan("MATCH (n) RETURN n AS", rows(&["n"], &[], false)));
        assert!(matches!(verdict, Verdict::Failed { .. }));
    }

    #[test]
    fn deferred_syntax_is_unsupported_not_failed() {
        // FOREACH remains deferred syntax.
        let verdict = classify(&plan(
            "FOREACH (x IN [1] | SET n.p = x)",
            rows(&["n"], &[], false),
        ));
        assert_eq!(
            verdict,
            Verdict::Unsupported(UnsupportedReason::DeferredSyntax)
        );
        // A deferred function in a write is deferred too.
        let verdict = classify(&plan(
            "CREATE ({created: date('2026-01-01')})",
            Expectation::EmptyResult,
        ));
        assert_eq!(
            verdict,
            Verdict::Unsupported(UnsupportedReason::DeferredSyntax)
        );
        // A write clause we support is verified, not bucketed
        // (acetone-1h7).
        let verdict = classify(&write_plan(
            &[],
            "CREATE (:A)",
            Expectation::EmptyResult,
            &[("+nodes", 1), ("+labels", 1)],
        ));
        assert_eq!(verdict, Verdict::Passed);
    }

    #[test]
    fn execution_verifies_results() {
        // A pure-expression scenario is executed and verified for real.
        let verdict = classify(&plan("RETURN 1 + 2 AS x", rows(&["x"], &[&["3"]], false)));
        assert_eq!(verdict, Verdict::Passed);
        // A wrong expectation is a failure, not an accident.
        let verdict = classify(&plan("RETURN 1 + 2 AS x", rows(&["x"], &[&["4"]], false)));
        assert!(matches!(verdict, Verdict::Failed { .. }));
        // Integer vs float expectations are distinct.
        let verdict = classify(&plan("RETURN 2 ^ 2 AS x", rows(&["x"], &[&["4"]], false)));
        assert!(matches!(verdict, Verdict::Failed { .. }));
        let verdict = classify(&plan("RETURN 2 ^ 2 AS x", rows(&["x"], &[&["4.0"]], false)));
        assert_eq!(verdict, Verdict::Passed);
    }

    #[test]
    fn refusing_a_valid_write_is_a_failure() {
        // The binder's refusal, then the parser's.
        for query in [
            "MATCH (a), (b) MERGE (a)-[r:R]-(b) RETURN r",
            "MATCH (n) SET n.p = 1 RETURN n AS",
        ] {
            let verdict = classify(&plan(query, rows(&["r"], &[], false)));
            assert_eq!(
                failed_as(&verdict),
                Some(FailureKind::RefusedValid),
                "{query}"
            );
        }
    }

    /// A refused read is a failure even when a string in it reads like a
    /// write or a deferred construct.
    #[test]
    fn a_string_does_not_excuse_a_refusal() {
        for text in ["SET", "FOREACH (", "exists(", "UNION ALL"] {
            let query = format!("MATCH (n) WHERE n.p = '{text}' RETURN n AS");
            let verdict = classify(&plan(&query, rows(&["n"], &[], false)));
            assert_eq!(
                failed_as(&verdict),
                Some(FailureKind::RefusedValid),
                "{query}"
            );
        }
    }

    #[test]
    fn a_query_acetone_accepts_is_run_whatever_its_names() {
        let verdict = classify(&plan(
            "RETURN {exists: 1}.exists AS x, 'CREATE' AS y",
            rows(&["x", "y"], &[&["1", "'CREATE'"]], false),
        ));
        assert_eq!(verdict, Verdict::Passed);
    }

    #[test]
    fn deferred_syntax_is_found_by_its_shape() {
        for deferred in [
            "FOREACH (x IN [1] | SET n.p = x)",
            "RETURN 1 AS x UNION RETURN 2 AS x",
            "RETURN 1 AS x union all RETURN 2 AS x",
            "MATCH (n) WHERE exists { (n)-->() } RETURN n",
            "MATCH (n) WHERE exists((n)-->()) RETURN n",
            "MATCH p = shortestPath((a)-[*]->(b)) RETURN p",
        ] {
            assert!(uses_deferred_syntax(deferred), "{deferred}");
        }
        for ordinary in [
            "MATCH (n) RETURN n.offset, n.exists",
            "MATCH (n) SET n.p = 1",
            "RETURN {exists: 1, union: 2}",
            "RETURN n.union AS u, n AS",
            "MATCH (n) WITH n.union RETURN 1",
            "WITH 1 AS union UNWIND [union] AS x RETURN x AS",
            "RETURN 1 AS union ORDER BY union DESC",
            "RETURN 'x UNION y', `foreach`",
            "RETURN 'unterminated UNION ALL",
        ] {
            assert!(!uses_deferred_syntax(ordinary), "{ordinary}");
        }
    }
}
