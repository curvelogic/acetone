//! Scenario classification: what one TCK scenario says about acetone.
//!
//! Each query is parsed and bound, then run against a graph in memory where
//! the scenario can be. The graph has no schema and labels bind leniently,
//! as the TCK's graphs are schema-free. The rules:
//!
//! - **Passed**: the rows, side effects and control queries matched, or the
//!   TCK demanded an error and acetone gave it. A binder error is checked
//!   against the error the TCK names, and an error when the query runs against
//!   its class ([`error_class`]). A parse error is checked against neither,
//!   because the parser has no such name to give.
//! - **Failed**: acetone disagrees with the TCK. It accepted a query the TCK
//!   refuses at compile time, refused a query the TCK accepts, or gave a
//!   wrong result, such as no error where one is due ([`FailureKind`]).
//! - **Unsupported**: acetone declined a construct it does not claim to
//!   support, gave a different error from the one demanded, or the harness
//!   cannot run the scenario ([`UnsupportedReason`]).
//!
//! A refusal counts as a decline only where it names a deferred function or
//! the query uses deferred syntax. Being a write is not a reason.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use acetone_cypher::bind::{BindError, BindMode, Catalogue, bind};
use acetone_cypher::exec::value::{EntityId, Value};
use acetone_cypher::exec::{
    self, ExecError, GraphSource, MemoryGraph, SingleVersion, execute_write,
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
    /// Ran a query and got the wrong rows or side effects, an error where
    /// none is due, or no error where one is.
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

/// Why a scenario counts neither for acetone nor against it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnsupportedReason {
    /// Acetone refuses syntax or a function it does not claim to support.
    DeferredSyntax,
    /// Acetone gives an error, as the TCK demands, but not the one it names.
    DifferentError,
    /// Acetone compiled the query and then said, when it ran, that it does
    /// not implement part of it.
    DeclinedWhenRun,
    /// Acetone refused one of the scenario's own set-up or control queries.
    FixtureRefused,
    /// The scenario registers a procedure of its own, which the harness
    /// cannot do.
    StubProcedure,
    /// The scenario starts from a named graph, which the vendored corpus does
    /// not include.
    NamedGraph,
    /// The harness cannot read the result the scenario expects.
    UnreadableResult,
}

impl UnsupportedReason {
    /// The reason as the conformance statement and the summary name it.
    pub fn name(self) -> &'static str {
        match self {
            UnsupportedReason::DeferredSyntax => "deferred syntax",
            UnsupportedReason::DifferentError => "different error",
            UnsupportedReason::DeclinedWhenRun => "declined when run",
            UnsupportedReason::FixtureRefused => "set-up refused",
            UnsupportedReason::StubProcedure => "stub procedure",
            UnsupportedReason::NamedGraph => "named graph",
            UnsupportedReason::UnreadableResult => "unreadable result",
        }
    }

    pub fn meaning(self) -> &'static str {
        match self {
            UnsupportedReason::DeferredSyntax => {
                "acetone refused syntax or a function it does not claim to support"
            }
            UnsupportedReason::DifferentError => {
                "the TCK demands an error, and acetone gave a different one"
            }
            UnsupportedReason::DeclinedWhenRun => {
                "acetone said, when it ran the query, that it does not implement part of it"
            }
            UnsupportedReason::FixtureRefused => {
                "acetone refused one of the scenario's own set-up or control queries"
            }
            UnsupportedReason::StubProcedure => {
                "the scenario registers a procedure of its own, which the harness cannot do"
            }
            UnsupportedReason::NamedGraph => {
                "the scenario starts from a named graph that the vendored corpus does not include"
            }
            UnsupportedReason::UnreadableResult => {
                "the harness cannot read the result the scenario expects"
            }
        }
    }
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
        return Verdict::Unsupported(UnsupportedReason::UnreadableResult);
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
                return Verdict::Unsupported(UnsupportedReason::StubProcedure);
            }
            Err(e) => FrontEnd::BindRejected(e),
            Ok(_) => FrontEnd::Accepted,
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
            FrontEnd::ParseRejected(_) => Verdict::Unsupported(UnsupportedReason::DifferentError),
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
                    _ => Verdict::Unsupported(UnsupportedReason::DifferentError),
                }
            }
            // An error when the query runs would not count either: whether
            // one comes depends on the data, and the TCK demands it before.
            FrontEnd::Accepted => Verdict::Failed {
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
            FrontEnd::Accepted => run_scenario(plan, query),
        },
        Expectation::Error {
            phase: ErrorPhase::AnyTime,
            ..
        } => match &front_end {
            // "Any time" allows a refusal at compile time, but the TCK still
            // names a class, and the front end's errors have none to compare.
            FrontEnd::ParseRejected(_) | FrontEnd::BindRejected(_) => {
                Verdict::Unsupported(UnsupportedReason::DifferentError)
            }
            FrontEnd::Accepted => run_scenario(plan, query),
        },
        Expectation::Rows { .. } | Expectation::EmptyResult | Expectation::None => match &front_end
        {
            FrontEnd::ParseRejected(e) if !uses_deferred_syntax(query) => refused_valid(format!(
                "TCK requires this query to be valid, parser rejected it: {e}"
            )),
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
            FrontEnd::Accepted => run_scenario(plan, query),
        },
    }
}

/// Why a query did not run to the end.
enum RunError {
    /// The parser or the binder refused it.
    Refused {
        /// It uses syntax or a function acetone does not claim to support.
        deferred: bool,
    },
    Exec(ExecError),
}

/// Parse, bind (leniently, schema-free like the rest of the TCK backend)
/// and execute one statement, a read or a write, against `graph`, returning
/// its result and net changes.
fn run_once(
    query: &str,
    graph: &MemoryGraph,
    params: &BTreeMap<String, Value>,
) -> Result<(exec::QueryResult, exec::WriteChanges), RunError> {
    let parsed = acetone_cypher::parse(query).map_err(|_| RunError::Refused {
        deferred: uses_deferred_syntax(query),
    })?;
    let bound = bind(query, &parsed, &Catalogue::empty(), BindMode::Lenient).map_err(|e| {
        RunError::Refused {
            deferred: uses_deferred_syntax(query) || is_deferred_bind_error(&e),
        }
    })?;
    let resolver = SingleVersion::new(graph);
    execute_write(&bound, &resolver, params).map_err(RunError::Exec)
}

/// The TCK's name for the class of an error raised when a query runs, or
/// `None` where the TCK has no such class.
fn error_class(error: &ExecError) -> Option<&'static str> {
    match error {
        ExecError::Type { .. } => Some("TypeError"),
        ExecError::Overflow { .. } | ExecError::DivisionByZero { .. } => Some("ArithmeticError"),
        ExecError::InvalidArgument { .. } => Some("ArgumentError"),
        ExecError::MissingParameter { .. } => Some("ParameterMissing"),
        ExecError::MergeOnNull { .. } => Some("SemanticError"),
        ExecError::DeletedEntity { .. } | ExecError::AbsentEntity { .. } => Some("EntityNotFound"),
        ExecError::Unsupported { .. } | ExecError::ResourceExceeded { .. } => None,
    }
}

/// The verdict on an error given when a query ran, where the TCK demands one.
fn verify_error(error_type: &str, error: &ExecError) -> Verdict {
    if error_class(error) == Some(error_type) {
        Verdict::Passed
    } else {
        Verdict::Unsupported(UnsupportedReason::DifferentError)
    }
}

/// The verdict on a query that ran to the end where the TCK demands an error.
fn no_error(error_type: &str, detail: &str, result: &exec::QueryResult) -> Verdict {
    wrong_result(format!(
        "TCK requires {error_type} ({detail}) when the query runs, \
         acetone gave no error and {} rows",
        result.rows.len()
    ))
}

/// A set-up or control query that acetone did not run says nothing about the
/// query under test.
fn fixture_refused(error: &RunError) -> Verdict {
    Verdict::Unsupported(match error {
        RunError::Refused { deferred: true } => UnsupportedReason::DeferredSyntax,
        _ => UnsupportedReason::FixtureRefused,
    })
}

/// Run a scenario whose query acetone accepts, end to end in memory: build
/// the set-up graph one statement at a time, execute the query under test
/// with the scenario's parameters, and verify its rows or its error, its
/// openCypher side effects (a read must show none) and any control queries.
///
/// Side effects are read from the *graph delta* (state before the query vs
/// state after its changes are applied), not from the executor's per-op
/// counters, because openCypher counts graph-state changes: distinct label
/// tokens (`CREATE (:L),(:L)` is `+labels 1`), net node identities
/// (`CREATE (n) DELETE n` is `+nodes 0`) and net property values.
fn run_scenario(plan: &ScenarioPlan, query: &str) -> Verdict {
    if plan.needs_procedures {
        return Verdict::Unsupported(UnsupportedReason::StubProcedure);
    }
    if plan.named_graph.is_some() {
        return Verdict::Unsupported(UnsupportedReason::NamedGraph);
    }
    let mut graph = MemoryGraph::new();
    for setup in &plan.setup_queries {
        match run_once(setup, &graph, &BTreeMap::new()) {
            Ok((_, changes)) => graph.apply(&changes),
            Err(e) => return fixture_refused(&e),
        }
    }
    let before = GraphMetrics::of(&graph);
    let outcome = run_once(query, &graph, &plan.parameters);
    if let Err(RunError::Exec(ExecError::Unsupported { .. })) = outcome {
        return Verdict::Unsupported(UnsupportedReason::DeclinedWhenRun);
    }
    if let Expectation::Error {
        error_type, detail, ..
    } = &plan.expectation
    {
        return match outcome {
            Err(RunError::Exec(e)) => verify_error(error_type, &e),
            Err(RunError::Refused { .. }) => {
                Verdict::Unsupported(UnsupportedReason::DifferentError)
            }
            Ok((result, _)) => no_error(error_type, detail, &result),
        };
    }
    let (result, changes) = match outcome {
        Ok(pair) => pair,
        Err(RunError::Refused { .. }) => unreachable!("the caller has parsed and bound it"),
        Err(RunError::Exec(e)) => {
            return wrong_result(format!(
                "TCK requires this query to succeed, execution failed: {e}"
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
    let main = verify_rows(&plan.expectation, &result);
    if main != Verdict::Passed {
        return main;
    }
    // Control queries verify the graph the write left behind: each runs
    // read-only against the post-write state, with its own expectation.
    for check in &plan.controls {
        let (control_result, _) = match run_once(&check.query, &graph, &plan.parameters) {
            Ok(pair) => pair,
            Err(e @ (RunError::Refused { .. } | RunError::Exec(ExecError::Unsupported { .. }))) => {
                return fixture_refused(&e);
            }
            Err(RunError::Exec(e)) => match &check.expectation {
                Expectation::Error { error_type, .. } => match verify_error(error_type, &e) {
                    Verdict::Passed => continue,
                    other => return other,
                },
                _ => return wrong_result(format!("control query failed to execute: {e}")),
            },
        };
        let verdict = match &check.expectation {
            Expectation::Error {
                error_type, detail, ..
            } => no_error(error_type, detail, &control_result),
            expectation => verify_rows(expectation, &control_result),
        };
        match verdict {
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
        } => match expected::parse_table(header, rows, *ordered, *lists_unordered) {
            Err(expected::ExpectedError::UnsupportedNotation(_)) => {
                Verdict::Unsupported(UnsupportedReason::UnreadableResult)
            }
            Err(expected::ExpectedError::Malformed(cell)) => {
                wrong_result(format!("harness cannot parse expected cell {cell:?}"))
            }
            Ok(table) => match expected::compare(&table, result) {
                None => Verdict::Passed,
                Some(mismatch) => wrong_result(format!("result mismatch: {mismatch}")),
            },
        },
        // No outcome to compare rows with: executing without error is all we
        // can check, which is not verification.
        Expectation::None | Expectation::Error { .. } => {
            Verdict::Unsupported(UnsupportedReason::UnreadableResult)
        }
    }
}

enum FrontEnd {
    ParseRejected(acetone_cypher::ParseError),
    BindRejected(BindError),
    Accepted,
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
            parameters: BTreeMap::new(),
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
            Verdict::Unsupported(UnsupportedReason::DifferentError)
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
            "CREATE () WITH * CREATE ()",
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

    fn runtime_error(error_type: &str) -> Expectation {
        Expectation::Error {
            error_type: error_type.into(),
            phase: ErrorPhase::Runtime,
            detail: "whatever".into(),
        }
    }

    #[test]
    fn an_error_when_the_query_runs_is_compared_by_class() {
        let query = "WITH 1 AS x RETURN {a: 1}[x]";
        let verdict = classify(&plan(query, runtime_error("TypeError")));
        assert_eq!(verdict, Verdict::Passed);
        let verdict = classify(&plan(query, runtime_error("ArgumentError")));
        assert_eq!(
            verdict,
            Verdict::Unsupported(UnsupportedReason::DifferentError)
        );
        // `range` with a step of zero is a bad argument, not a bad type.
        let verdict = classify(&plan(
            "RETURN range(1, 3, 0)",
            runtime_error("ArgumentError"),
        ));
        assert_eq!(verdict, Verdict::Passed);
        // Arithmetic errors have a class of their own.
        for query in ["RETURN 1 / 0", "RETURN 9223372036854775807 + 1"] {
            let verdict = classify(&plan(query, runtime_error("ArithmeticError")));
            assert_eq!(verdict, Verdict::Passed, "{query}");
        }
        // No error at all is a failure.
        let verdict = classify(&plan("RETURN 1 AS x", runtime_error("TypeError")));
        assert_eq!(failed_as(&verdict), Some(FailureKind::WrongResult));
        // An error that depends on the graph needs the set-up run first.
        let mut p = plan("MATCH (n) RETURN {a: 1}[n.i]", runtime_error("TypeError"));
        p.setup_queries = vec!["CREATE ({i: 1})".into()];
        assert_eq!(classify(&p), Verdict::Passed);
    }

    #[test]
    fn a_control_query_that_must_fail_is_judged_like_the_main_one() {
        let verdict = |query: &str, error_type: &str| {
            let mut p = plan("RETURN 1 AS x", rows(&["x"], &[&["1"]], false));
            p.controls.push(crate::scenario::ControlCheck {
                query: query.into(),
                expectation: runtime_error(error_type),
            });
            classify(&p)
        };
        let failing = "WITH 1 AS x RETURN {a: 1}[x]";
        assert_eq!(verdict(failing, "TypeError"), Verdict::Passed);
        assert_eq!(
            verdict(failing, "ArgumentError"),
            Verdict::Unsupported(UnsupportedReason::DifferentError)
        );
        let no_error = verdict("RETURN 1 AS x", "TypeError");
        assert_eq!(failed_as(&no_error), Some(FailureKind::WrongResult));
    }

    #[test]
    fn a_query_gets_the_parameters_of_its_scenario() {
        let mut p = plan("RETURN $list[$i] AS x", rows(&["x"], &[&["'b'"]], false));
        // Without them the query fails, and that is an error of its own class.
        assert_eq!(failed_as(&classify(&p)), Some(FailureKind::WrongResult));
        for (name, literal) in [("list", "['a', 'b']"), ("i", "1")] {
            let value = acetone_cypher::parse_literal(literal).unwrap();
            p.parameters.insert(name.into(), value);
        }
        assert_eq!(classify(&p), Verdict::Passed);
        // A control query gets them too.
        p.controls.push(crate::scenario::ControlCheck {
            query: "RETURN $i AS i".into(),
            expectation: rows(&["i"], &[&["1"]], false),
        });
        assert_eq!(classify(&p), Verdict::Passed);
    }

    #[test]
    fn a_scenario_that_cannot_be_checked_says_why() {
        let one = || rows(&["x"], &[&["1"]], false);
        let reason = |p: &ScenarioPlan| match classify(p) {
            Verdict::Unsupported(reason) => reason,
            other => panic!("expected an unsupported scenario, got {other:?}"),
        };
        let mut p = plan("RETURN 1 AS x", one());
        p.needs_procedures = true;
        assert_eq!(reason(&p), UnsupportedReason::StubProcedure);
        let mut p = plan("RETURN 1 AS x", one());
        p.named_graph = Some("some-graph".into());
        assert_eq!(reason(&p), UnsupportedReason::NamedGraph);
        // A set-up query acetone defers, and one it refuses for another reason.
        let mut p = plan("RETURN 1 AS x", one());
        p.setup_queries = vec!["CREATE ({d: date('2026-01-01')})".into()];
        assert_eq!(reason(&p), UnsupportedReason::DeferredSyntax);
        p.setup_queries = vec!["CREATE (".into()];
        assert_eq!(reason(&p), UnsupportedReason::FixtureRefused);
        let p = plan("RETURN 1 AS x", rows(&["x"], &[&["?"]], false));
        assert_eq!(reason(&p), UnsupportedReason::UnreadableResult);
        let mut p = plan(
            "MATCH (n) WHERE (n)-[:T*]->() RETURN n",
            rows(&["n"], &[], false),
        );
        p.setup_queries = vec!["CREATE ()".into()];
        assert_eq!(reason(&p), UnsupportedReason::DeclinedWhenRun);
    }
}
