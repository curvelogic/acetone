//! Query execution: a clause pipeline over materialised row sets.
//!
//! Planning per spec §5.3 is the choice of each pattern's anchor
//! ([`crate::exec::anchor`], ADR-0100); the spec's scan/expand operators are
//! the matcher's internals rather than reified structs. Row sets are materialised —
//! at workbench scale (spec §1) streaming buys nothing yet.
//!
//! Relationship uniqueness: per openCypher, a relationship is traversed
//! at most once per MATCH clause (across all its comma patterns and
//! within var-length expansions).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::ControlFlow;

use crate::ast::{AtRef, Direction};
use crate::bind::bound::*;
use crate::exec::anchor::{Found, Step, Walk, choose, node_at};
use crate::exec::eval::ResourceLimit;
use crate::exec::eval::{
    EvalCtx, ExecError, ExpandEntry, Row, absent, deleted, eval, eval_held, truth,
};
use crate::exec::filter::{Filter, Settled, When};
use crate::exec::governor::{Governor, QueryLimits};
use crate::exec::source::{
    GraphSource, NoProcedures, OlderVersion, ProcedureProvider, SingleVersion, VersionResolver,
};
use crate::exec::value::{EntityId, MAX_VALUE_DEPTH, NodeValue, PathValue, RelValue, Value};
use crate::exec::write::{MutableGraph, WriteChanges, WriteSummary};

/// A completed query's output.
#[derive(Debug, Clone)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    /// Per-column identifier provenance, aligned with `columns` (acetone-0ds):
    /// `true` marks a column whose values are identifier-shaped repository
    /// text — a direct `labels()`/`keys()`/`type()` projection, an alias
    /// carrying one through `WITH`/`UNWIND`, or a procedure yield column
    /// declared as an identifier (`ProcedureDef::identifier_yields`). A
    /// terminal renderer applies the stricter identifier escaping
    /// (zero-width/invisible characters) to these columns; JSON-style output
    /// ignores the flag and keeps the raw round-trip. Best-effort provenance:
    /// identifier-ness is not tracked through other expressions (e.g.
    /// `head(labels(n))`) — a recorded residual.
    pub identifier_columns: Vec<bool>,
    /// Side effects of any write clauses (all zero for a read query).
    pub stats: WriteSummary,
    /// Non-error diagnostics about the query that do not change its result —
    /// e.g. a schema-free `MATCH` on an undeclared label that returned no rows
    /// (acetone-7bn.5). The executor leaves this empty; the session layer, which
    /// holds the schema catalogue, populates it. A caller may surface these
    /// (the CLI prints them to stderr) but they never affect rows or exit status.
    pub advisories: Vec<String>,
}

/// Execute against a single fixed graph. `AT <ref>` clauses are
/// unsupported on this path (no repository to resolve refs against) —
/// used by the TCK backend and executor tests.
pub fn execute(
    query: &BoundQuery,
    graph: &dyn GraphSource,
    parameters: &BTreeMap<String, Value>,
) -> Result<QueryResult, ExecError> {
    execute_versioned(query, &SingleVersion::new(graph), parameters)
}

/// Execute against a single fixed graph under explicit [`QueryLimits`] — the
/// configurable counterpart of [`execute`], used by governor tests.
pub fn execute_with_limits(
    query: &BoundQuery,
    graph: &dyn GraphSource,
    parameters: &BTreeMap<String, Value>,
    limits: &QueryLimits,
) -> Result<QueryResult, ExecError> {
    let governor = Governor::new(*limits);
    Ok(execute_with_governor(
        query,
        &SingleVersion::new(graph),
        &NoProcedures,
        parameters,
        &governor,
    )?
    .0)
}

/// Execute against a version resolver, so `MATCH ... AT <ref>` clauses
/// (spec §5.2) query the graph at that commit while the rest of the
/// query sees the base version.
///
/// Cross-version identity: a node bound in an `AT` clause carries its
/// values (labels, properties) as a snapshot of that version, but is
/// identified by its natural key (Load-Bearing Invariant #3), which is
/// stable across versions. So re-anchoring it in a later base-version
/// clause — `MATCH (h) AT old MATCH (h)-[:R]->(x)` — deterministically
/// walks the *base* topology from that node's identity: the old node's
/// values with current edges. This blend is the only coherent behaviour
/// under natural-key identity.
pub fn execute_versioned(
    query: &BoundQuery,
    resolver: &dyn VersionResolver,
    parameters: &BTreeMap<String, Value>,
) -> Result<QueryResult, ExecError> {
    let governor = Governor::new(QueryLimits::default());
    Ok(run_versioned(query, resolver, &NoProcedures, parameters, &governor)?.0)
}

/// Execute against a version resolver and a procedure provider, so
/// `CALL acetone.*` clauses (spec §5.2) run against the repository. The
/// workbench read path uses this; pure-executor callers use the simpler
/// [`execute_versioned`], whose procedures are unavailable.
pub fn execute_versioned_with(
    query: &BoundQuery,
    resolver: &dyn VersionResolver,
    procedures: &dyn ProcedureProvider,
    parameters: &BTreeMap<String, Value>,
) -> Result<QueryResult, ExecError> {
    let governor = Governor::new(QueryLimits::default());
    Ok(run_versioned(query, resolver, procedures, parameters, &governor)?.0)
}

/// Execute against a resolver and procedure provider under explicit
/// [`QueryLimits`] — the read path the CLI and the (0.2) library facade use
/// when a caller wants to set the caps rather than take the defaults.
pub fn execute_versioned_with_limits(
    query: &BoundQuery,
    resolver: &dyn VersionResolver,
    procedures: &dyn ProcedureProvider,
    parameters: &BTreeMap<String, Value>,
    limits: &QueryLimits,
) -> Result<QueryResult, ExecError> {
    let governor = Governor::new(*limits);
    Ok(run_versioned(query, resolver, procedures, parameters, &governor)?.0)
}

/// The lowest-level governed entry point: the caller owns the [`Governor`], so
/// it can inspect the charged work after the run (used by the determinism
/// test) and reuse a pre-configured budget. Every other entry point is a thin
/// wrapper that constructs a governor and calls through here.
pub fn execute_with_governor(
    query: &BoundQuery,
    resolver: &dyn VersionResolver,
    procedures: &dyn ProcedureProvider,
    parameters: &BTreeMap<String, Value>,
    governor: &Governor,
) -> Result<(QueryResult, WriteChanges), ExecError> {
    run_versioned(query, resolver, procedures, parameters, governor)
}

/// Execute and also return the net [`WriteChanges`] a persistence layer
/// (acetone-mex.2) replays into the graph store. For a read-only query the
/// changes are empty.
pub fn execute_write(
    query: &BoundQuery,
    resolver: &dyn VersionResolver,
    parameters: &BTreeMap<String, Value>,
) -> Result<(QueryResult, WriteChanges), ExecError> {
    let governor = Governor::new(QueryLimits::default());
    run_versioned(query, resolver, &NoProcedures, parameters, &governor)
}

/// Execute a write query under explicit [`QueryLimits`], returning the net
/// [`WriteChanges`] alongside the result — the write counterpart of
/// [`execute_versioned_with_limits`].
pub fn execute_write_with_limits(
    query: &BoundQuery,
    resolver: &dyn VersionResolver,
    parameters: &BTreeMap<String, Value>,
    limits: &QueryLimits,
) -> Result<(QueryResult, WriteChanges), ExecError> {
    let governor = Governor::new(*limits);
    run_versioned(query, resolver, &NoProcedures, parameters, &governor)
}

fn run_versioned(
    query: &BoundQuery,
    resolver: &dyn VersionResolver,
    procedures: &dyn ProcedureProvider,
    parameters: &BTreeMap<String, Value>,
    governor: &Governor,
) -> Result<(QueryResult, WriteChanges), ExecError> {
    // Parameter ingestion is the one door where a value deeper than the
    // construction cap (acetone-19x) can arrive pre-built — handed straight
    // to the library API by an embedder, bypassing every `ensure_nestable`
    // seam. Refuse it here, before any recursive walk (`distinct_key`,
    // comparison, format, clone, drop of derived values) can touch it; the
    // checker itself is iterative, so it is safe on any depth. Every public
    // entry point (`run_query`, the `execute*` family, `Session::run_with`,
    // `Session::query_at_with`) funnels through this function.
    for value in parameters.values() {
        if value.nesting_exceeds(MAX_VALUE_DEPTH) {
            return Err(ExecError::ResourceExceeded {
                limit: ResourceLimit::ValueDepth,
                span: crate::span::Span::new(0, 0),
            });
        }
    }
    let base = resolver.base();
    // Write clauses mutate an overlay over the base version; reads in later
    // clauses see it. `AT` clauses resolve their own read-only sources.
    let mut graph = MutableGraph::new(base);
    let mut rows = vec![Row::default()];
    let mut result = None;
    // Variables currently carrying identifier-shaped repository text
    // (acetone-0ds): procedure identifier yields, and `WITH`/`UNWIND` aliases
    // of identifier expressions. Feeds `QueryResult::identifier_columns`.
    let mut identifier_vars: HashSet<VarId> = HashSet::new();

    for (index, clause) in query.clauses.iter().enumerate() {
        // Between clauses only the rows are alive. Starting each clause from
        // their size also means a slip in one clause's counting ends with it.
        governor.settle(0, rows.iter().map(Row::held_bytes).sum())?;
        // A lookup among the changed nodes files them, so reads add to this.
        governor.set_pending(graph.held_bytes())?;
        governor.poll_clock()?;
        match clause {
            BoundClause::Match {
                optional,
                patterns,
                at_ref,
                where_clause,
                span,
            } => {
                // A clause-group AT resolves this MATCH against another
                // version; the resolved source is held for this clause.
                let at_graph = match at_ref {
                    None => None,
                    Some(at) => {
                        let refspec = resolve_at_ref(at, parameters)?;
                        let at = resolver.at(&refspec).map_err(|message| {
                            ExecError::InvalidArgument {
                                message,
                                span: *span,
                            }
                        })?;
                        Some(OlderVersion(at))
                    }
                };
                let clause_ctx = match &at_graph {
                    Some(at) => EvalCtx {
                        pending: Some(&graph),
                        ..EvalCtx::new(at, parameters, governor)
                    },
                    None => EvalCtx::over(&graph, parameters, governor),
                };
                rows = match_clause(
                    rows,
                    *optional,
                    patterns,
                    where_clause.as_ref(),
                    demand(&query.clauses[index + 1..], &clause_ctx)?,
                    &clause_ctx,
                )?;
            }
            BoundClause::Unwind { expr, alias, span } => {
                if is_identifier_expr(expr, &identifier_vars) {
                    // Unwinding e.g. `labels(n)` binds individual identifier
                    // strings to the alias.
                    identifier_vars.insert(*alias);
                }
                let ctx = EvalCtx::over(&graph, parameters, governor);
                // UNWIND makes (and charges) only the rows that the clauses
                // after it can use (acetone-2ck.5).
                let demand = demand(&query.clauses[index + 1..], &ctx)?;
                let mut out = Vec::new();
                'rows: for row in rows {
                    // The list counts until its last item has a row.
                    let mark = governor.held();
                    let list = eval_held(expr, &row, &ctx)?;
                    let list_bytes = governor.held() - mark;
                    match list {
                        Value::Null => {} // UNWIND null produces no rows
                        Value::List(items) => {
                            for item in items {
                                if out.len() >= demand.rows {
                                    break 'rows;
                                }
                                governor.row()?;
                                let mut next = row.clone();
                                next.set(*alias, item);
                                governor.hold(next.held_bytes())?;
                                out.push(next);
                            }
                        }
                        other => {
                            return Err(ExecError::Type {
                                message: format!("UNWIND needs a list, got {}", other.type_name()),
                                span: *span,
                            });
                        }
                    }
                    governor.release(list_bytes + row.held_bytes());
                }
                rows = out;
            }
            BoundClause::With(projection) => {
                // Re-scope identifier provenance to the projected aliases
                // (computed against the *old* scope before it is replaced).
                let rescoped: HashSet<VarId> = projection
                    .items
                    .iter()
                    .filter(|item| is_identifier_expr(&item.expr, &identifier_vars))
                    .map(|item| item.var)
                    .collect();
                identifier_vars = rescoped;
                let ctx = EvalCtx::over(&graph, parameters, governor);
                rows = project(rows, projection, &ctx, true)?.1;
            }
            BoundClause::Return(projection) => {
                let identifier_columns = projection
                    .items
                    .iter()
                    .map(|item| is_identifier_expr(&item.expr, &identifier_vars))
                    .collect();
                let ctx = EvalCtx::over(&graph, parameters, governor);
                let (columns, projected) = project(rows, projection, &ctx, false)?;
                let output = projected
                    .into_iter()
                    .map(|row| {
                        projection
                            .items
                            .iter()
                            .map(|item| row.get(item.var))
                            .collect()
                    })
                    .collect();
                result = Some(QueryResult {
                    columns,
                    rows: output,
                    identifier_columns,
                    stats: WriteSummary::default(),
                    advisories: Vec::new(),
                });
                rows = Vec::new();
            }
            BoundClause::Create { patterns, .. } => {
                rows = create_clause(rows, patterns, &mut graph, parameters, governor)?;
            }
            BoundClause::Set { items, .. } => {
                rows = set_clause(rows, items, &mut graph, parameters, governor)?;
            }
            BoundClause::Remove { items, .. } => {
                rows = remove_clause(rows, items, &mut graph, governor)?;
            }
            BoundClause::Delete {
                detach, targets, ..
            } => {
                rows = delete_clause(rows, *detach, targets, &mut graph, parameters, governor)?;
            }
            BoundClause::Merge {
                pattern,
                on_create,
                on_match,
                ..
            } => {
                rows = merge_clause(
                    rows, pattern, on_create, on_match, &mut graph, parameters, governor,
                )?;
            }
            BoundClause::Call {
                procedure,
                args,
                yields,
                where_clause,
                span,
            } => {
                // Yield variables bound from the procedure's declared
                // identifier columns carry identifier-shaped text from here
                // on (independent of how many rows the call produces).
                for y in yields {
                    if procedure.identifier_yields.contains(&y.column.as_str()) {
                        identifier_vars.insert(y.var);
                    }
                }
                // The binder validated every YIELD column against the
                // procedure's declared yields, so the position is always
                // found; resolve once, outside the row loop.
                let positions: Vec<(usize, VarId)> = yields
                    .iter()
                    .map(|y| {
                        let index = procedure
                            .yields
                            .iter()
                            .position(|column| *column == y.column.as_str())
                            .expect("bound yield column is declared");
                        (index, y.var)
                    })
                    .collect();
                // For each incoming row, evaluate the arguments in its
                // context, run the procedure, and emit one row per result
                // tuple with the requested YIELD columns bound.
                let mut produced = Vec::new();
                for row in &rows {
                    let ctx = EvalCtx::over(&graph, parameters, governor);
                    let arg_values = args
                        .iter()
                        .map(|arg| eval(arg, row, &ctx))
                        .collect::<Result<Vec<_>, _>>()?;
                    let result_rows =
                        procedures
                            .call(procedure.name, &arg_values)
                            .map_err(|message| ExecError::InvalidArgument {
                                message,
                                span: *span,
                            })?;
                    governor.poll_clock()?;
                    for tuple in result_rows {
                        // The provider contract is one value per declared
                        // yield column; a mis-sized tuple binds nulls or leaks
                        // cells, so catch it in debug builds.
                        debug_assert_eq!(
                            tuple.len(),
                            procedure.yields.len(),
                            "provider returned {} column(s) for {}, expected {}",
                            tuple.len(),
                            procedure.name,
                            procedure.yields.len()
                        );
                        let mut next = row.clone();
                        for (index, var) in &positions {
                            next.set(*var, tuple.get(*index).cloned().unwrap_or(Value::Null));
                        }
                        let tuple_bytes: u64 = tuple.iter().map(Value::held_bytes).sum();
                        let bytes = next.held_bytes().saturating_add(tuple_bytes);
                        governor.hold(bytes)?;
                        if let Some(pred) = where_clause {
                            let pred_ctx = EvalCtx::over(&graph, parameters, governor);
                            if truth(&eval(pred, &next, &pred_ctx)?, pred.span())? != Some(true) {
                                governor.release(bytes);
                                continue;
                            }
                        }
                        governor.row()?;
                        produced.push((next, tuple));
                    }
                }
                if yields.is_empty() {
                    // A standalone `CALL p(args)` with no YIELD: the
                    // procedure's declared columns are the query result.
                    result = Some(QueryResult {
                        columns: procedure.yields.iter().map(|c| c.to_string()).collect(),
                        rows: produced.into_iter().map(|(_, tuple)| tuple).collect(),
                        identifier_columns: procedure
                            .yields
                            .iter()
                            .map(|c| procedure.identifier_yields.contains(c))
                            .collect(),
                        stats: WriteSummary::default(),
                        advisories: Vec::new(),
                    });
                    rows = Vec::new();
                } else {
                    rows = produced.into_iter().map(|(row, _)| row).collect();
                }
            }
        }
    }
    // The last clause has no next one to read the clock for it.
    governor.poll_clock()?;
    // A trailing `CALL p YIELD cols` with no RETURN projects its yielded
    // columns as the result (openCypher's implicit projection), after those of
    // the CALLs before it. A WITH ends what the clauses before it named.
    if result.is_none()
        && let Some(BoundClause::Call { yields: last, .. }) = query.clauses.last()
        && !last.is_empty()
    {
        let since = query
            .clauses
            .iter()
            .rposition(|clause| matches!(clause, BoundClause::With(_)))
            .map_or(0, |with| with + 1);
        let yields: Vec<_> = query.clauses[since..]
            .iter()
            .filter_map(|clause| match clause {
                BoundClause::Call { yields, .. } => Some(yields),
                _ => None,
            })
            .flatten()
            .collect();
        result = Some(QueryResult {
            columns: yields.iter().map(|y| y.name.clone()).collect(),
            rows: std::mem::take(&mut rows)
                .into_iter()
                .map(|row| yields.iter().map(|y| row.get(y.var)).collect())
                .collect(),
            // The Call clause registered identifier yield variables above.
            identifier_columns: yields
                .iter()
                .map(|y| identifier_vars.contains(&y.var))
                .collect(),
            stats: WriteSummary::default(),
            advisories: Vec::new(),
        });
    }
    if let Some(result) = &result {
        governor.result_rows(result.rows.len())?;
    }
    let stats = graph.summary().clone();
    let mut result = result.unwrap_or(QueryResult {
        columns: Vec::new(),
        rows: Vec::new(),
        identifier_columns: Vec::new(),
        stats: WriteSummary::default(),
        advisories: Vec::new(),
    });
    result.stats = stats;
    // Nothing reads the rows again, and the changes are about to be copied.
    drop(rows);
    let changes = graph.into_changes();
    Ok((result, changes))
}

/// Whether a projection expression yields identifier-shaped repository text —
/// label, property-key or relationship-type names — as plain strings
/// (acetone-0ds): a direct `labels()`, `keys()` or `type()` call, or a
/// variable already carrying such values (a `WITH`/`UNWIND` alias, or a
/// procedure's identifier yield column). Best-effort provenance: it is not
/// tracked through other expressions (`head(labels(n))`, list indexing,
/// string functions) — a recorded residual; those cells fall back to the
/// ordinary value escaping.
fn is_identifier_expr(expr: &BoundExpr, identifier_vars: &HashSet<VarId>) -> bool {
    match expr {
        BoundExpr::Function { def, .. } => matches!(def.name, "labels" | "keys" | "type"),
        BoundExpr::Variable { id, .. } => identifier_vars.contains(id),
        _ => false,
    }
}

// --- CREATE -----------------------------------------------------------------

/// Execute a CREATE clause: for each incoming row, create the unbound
/// elements of every pattern and bind the new variables (openCypher: each
/// row drives one instantiation; created elements are visible to later
/// clauses through the [`MutableGraph`] overlay).
fn create_clause(
    rows: Vec<Row>,
    patterns: &[BoundPathPattern],
    graph: &mut MutableGraph,
    parameters: &BTreeMap<String, Value>,
    governor: &Governor,
) -> Result<Vec<Row>, ExecError> {
    let mut out = Vec::with_capacity(rows.len());
    for mut row in rows {
        // `mark` leaves this row out: it is counted again, grown, below.
        governor.release(row.held_bytes());
        let mark = governor.held();
        governor.hold(row.held_bytes())?;
        for pattern in patterns {
            create_path(pattern, &mut row, graph, false, parameters, governor)?;
            governor.settle(mark, row.held_bytes())?;
        }
        governor.row()?;
        out.push(row);
    }
    Ok(out)
}

/// Create a pattern. `merging` says that it is a `MERGE` that matched nothing.
fn create_path(
    pattern: &BoundPathPattern,
    row: &mut Row,
    graph: &mut MutableGraph,
    merging: bool,
    parameters: &BTreeMap<String, Value>,
    governor: &Governor,
) -> Result<(), ExecError> {
    let start = resolve_or_create_node(&pattern.start, row, graph, merging, parameters, governor)?;
    governor.hold(start.held_bytes())?;
    let mut path_nodes = vec![start.clone()];
    let mut path_rels = Vec::new();
    let mut prev = start;

    for (rel_pattern, node_pattern) in &pattern.steps {
        let target =
            resolve_or_create_node(node_pattern, row, graph, merging, parameters, governor)?;
        // The binder guarantees exactly one type.
        let rel_type = rel_pattern.types[0].clone();
        let props = {
            let ctx = EvalCtx::over(graph, parameters, governor);
            eval_property_map(rel_pattern.properties.as_ref(), row, &ctx, rel_pattern.span)?
        };
        check_created(&props, merging, rel_pattern.span)?;
        let (start_id, end_id) = match rel_pattern.direction {
            // Undirected only from MERGE, which matched neither way:
            // openCypher then creates it left to right.
            Direction::Out | Direction::Undirected => (prev.id.clone(), target.id.clone()),
            Direction::In => (target.id.clone(), prev.id.clone()),
        };
        graph.writing(rel_pattern.span);
        let rel = graph.create_rel(start_id, rel_type, end_id, props);
        governor.set_pending(graph.held_bytes())?;
        if let Some(var) = rel_pattern.var {
            row.set(var, Value::Relationship(rel.clone()));
        }
        // Copies in the row, the path and `prev`, until the row is counted.
        governor.hold(rel.held_bytes().saturating_mul(2))?;
        governor.hold(target.held_bytes().saturating_mul(2))?;
        path_rels.push(rel);
        path_nodes.push(target.clone());
        prev = target;
    }

    if let Some(var) = pattern.path_var {
        let path = Value::Path(PathValue {
            nodes: path_nodes,
            rels: path_rels,
        });
        governor.hold(path.held_bytes())?;
        row.set(var, path);
    }
    Ok(())
}

/// A CREATE node position: an already-bound variable references an
/// existing node; a fresh (or anonymous) position creates one.
fn resolve_or_create_node(
    node: &BoundNodePattern,
    row: &mut Row,
    graph: &mut MutableGraph,
    merging: bool,
    parameters: &BTreeMap<String, Value>,
    governor: &Governor,
) -> Result<NodeValue, ExecError> {
    if let Some(var) = node.var
        && row.contains(var)
    {
        return match row.get(var) {
            // A relationship may not lead to or from a node that is gone.
            Value::Node(existing) if graph.is_deleted_node(&existing.id) => {
                Err(deleted(&Value::Node(existing), node.span))
            }
            Value::Node(existing) if !graph.has_node(&existing.id) => {
                Err(absent(&Value::Node(existing), node.span))
            }
            Value::Node(existing) => Ok(existing),
            other => Err(ExecError::Type {
                message: format!(
                    "CREATE cannot reference a bound {} as a node",
                    other.type_name()
                ),
                span: node.span,
            }),
        };
    }
    let mut props = {
        let ctx = EvalCtx::over(graph, parameters, governor);
        eval_property_map(node.properties.as_ref(), row, &ctx, node.span)?
    };
    check_created(&props, merging, node.span)?;
    // Surrogate identity (spec §2, acetone-yx1o.4): mint the ULID key at
    // creation — here, not at persist, so the created row (and RETURN)
    // carries the key the node will persist under. An explicit `_id` in
    // the property map is respected (deterministic import).
    if node.mint_surrogate {
        use acetone_model::schema::SURROGATE_KEY_PROPERTY;
        props
            .entry(SURROGATE_KEY_PROPERTY.to_owned())
            .or_insert_with(|| Value::String(acetone_model::schema::mint_surrogate_id()));
    }
    graph.writing(node.span);
    let created = graph.create_node(node.labels.clone(), props);
    governor.set_pending(graph.held_bytes())?;
    if let Some(var) = node.var {
        governor.hold(created.held_bytes())?;
        row.set(var, Value::Node(created.clone()));
    }
    Ok(created)
}

/// Refuse to create a node or relationship with a property that nothing can
/// store, or, for a `MERGE`, with one that is null: a null equals nothing, so
/// the same `MERGE` could never find what it made.
fn check_created(
    properties: &BTreeMap<String, Value>,
    merging: bool,
    span: crate::span::Span,
) -> Result<(), ExecError> {
    for (name, value) in properties {
        if merging && value.is_null() {
            let property = name.clone();
            return Err(ExecError::MergeOnNull { property, span });
        }
        check_storable(name, value, span)?;
    }
    Ok(())
}

/// Refuse a value that no property can hold.
fn check_storable(name: &str, value: &Value, span: crate::span::Span) -> Result<(), ExecError> {
    let Some(kind) = value.unstorable() else {
        return Ok(());
    };
    let holds = if matches!(value, Value::List(_)) {
        "a list that holds "
    } else {
        ""
    };
    Err(ExecError::Type {
        message: format!("property {name:?} cannot hold {holds}a {kind}"),
        span,
    })
}

// --- MERGE ------------------------------------------------------------------

/// Execute a MERGE clause: for each incoming row, try to match the whole
/// pattern; if it matches (one or more times) apply `ON MATCH SET` to each
/// match, otherwise create the pattern whole and apply `ON CREATE SET`.
///
/// The pattern's property maps serve double duty — as match filters
/// (`match_path` via `node_satisfies`) and as create values (`create_path`
/// via `eval_property_map`) — which is exactly openCypher MERGE. Created
/// elements are visible to later clauses through the overlay, so a second
/// MERGE of the same key in the same query matches the first (idempotent).
#[allow(clippy::too_many_arguments)]
fn merge_clause(
    rows: Vec<Row>,
    pattern: &BoundPathPattern,
    on_create: &[BoundSetItem],
    on_match: &[BoundSetItem],
    graph: &mut MutableGraph,
    parameters: &BTreeMap<String, Value>,
    governor: &Governor,
) -> Result<Vec<Row>, ExecError> {
    let mut out = Vec::new();
    for row in rows {
        governor.release(row.held_bytes());
        let mut mark = governor.held();
        governor.hold(row.held_bytes())?;
        // Try to match the whole pattern against the current graph.
        let matched: Vec<Row> = {
            let ctx = EvalCtx::over(graph, parameters, governor);
            let state = MatchState::new(row.clone());
            governor.hold(state.held_bytes())?;
            let mut matched = Vec::new();
            let _ = match_path(pattern, &Filter::none(), state, false, &ctx, &mut |state| {
                governor.hold(state.row.held_bytes())?;
                matched.push(state.row);
                Ok(ControlFlow::Continue(()))
            })?;
            matched
        };
        if matched.is_empty() {
            // Create the pattern whole, then apply ON CREATE SET.
            let mut created = row;
            create_path(pattern, &mut created, graph, true, parameters, governor)?;
            for item in on_create {
                apply_set_item(item, &mut created, graph, parameters, governor)?;
            }
            refresh_entities(&mut created, graph);
            governor.row()?;
            governor.settle(mark, created.held_bytes())?;
            out.push(created);
        } else {
            // Apply ON MATCH SET to every match. `kept` is what the matches
            // still to come hold.
            let mut kept: u64 = matched.iter().map(Row::held_bytes).sum();
            governor.settle(mark, kept)?;
            for mut matched_row in matched {
                kept -= matched_row.held_bytes();
                for item in on_match {
                    apply_set_item(item, &mut matched_row, graph, parameters, governor)?;
                }
                refresh_entities(&mut matched_row, graph);
                governor.row()?;
                mark += matched_row.held_bytes();
                governor.settle(mark, kept)?;
                out.push(matched_row);
            }
        }
    }
    Ok(out)
}

// --- SET / REMOVE -----------------------------------------------------------

/// Execute a SET clause: apply each assignment to every row, in order.
/// Items in one clause see each other's effects (`SET n.a = 1, n.b = n.a`),
/// so every copy of the target in the row is rebound after each item. A
/// final refresh brings in what other rows' assignments changed.
fn set_clause(
    rows: Vec<Row>,
    items: &[BoundSetItem],
    graph: &mut MutableGraph,
    parameters: &BTreeMap<String, Value>,
    governor: &Governor,
) -> Result<Vec<Row>, ExecError> {
    let mut out = Vec::with_capacity(rows.len());
    for mut row in rows {
        for item in items {
            apply_set_item(item, &mut row, graph, parameters, governor)?;
        }
        let before = row.held_bytes();
        refresh_entities(&mut row, graph);
        governor.row()?;
        governor.recount(before, row.held_bytes())?;
        out.push(row);
    }
    Ok(out)
}

/// Apply one assignment, and count what it changed in `row` and `graph`.
fn apply_set_item(
    item: &BoundSetItem,
    row: &mut Row,
    graph: &mut MutableGraph,
    parameters: &BTreeMap<String, Value>,
    governor: &Governor,
) -> Result<(), ExecError> {
    let before = row.held_bytes();
    copies_an_entity(row, governor)?;
    match item {
        BoundSetItem::Property {
            target,
            key,
            value,
            span,
        } => {
            let new_value = {
                let ctx = EvalCtx::over(graph, parameters, governor);
                eval(value, row, &ctx)?
            };
            // openCypher: `SET x.p = null` removes the property.
            let value = if new_value.is_null() {
                None
            } else {
                // A null entity takes no value, so any will do (below).
                if !row.get_ref(*target).is_null() {
                    check_storable(key, &new_value, *span)?;
                }
                Some(new_value)
            };
            graph.writing(*span);
            match live_target(row, *target, graph, *span)? {
                Value::Null => {} // SET on a null entity is a no-op
                Value::Node(node) => {
                    let updated = graph
                        .set_node_property(&node.id, key.clone(), value)
                        .ok_or_else(|| absent(row.get_ref(*target), *span))?;
                    row.rebind(*target, &Value::Node(updated));
                }
                Value::Relationship(rel) => {
                    let updated = graph
                        .set_rel_property(rel, key.clone(), value)
                        .ok_or_else(|| absent(row.get_ref(*target), *span))?;
                    row.rebind(*target, &Value::Relationship(updated));
                }
                other => return Err(not_an_entity(other, *span)),
            }
        }
        BoundSetItem::Replace {
            target,
            value,
            span,
        } => apply_set_map(
            *target, value, false, row, graph, parameters, governor, *span,
        )?,
        BoundSetItem::Merge {
            target,
            value,
            span,
        } => apply_set_map(
            *target, value, true, row, graph, parameters, governor, *span,
        )?,
        BoundSetItem::AddLabels {
            target,
            labels,
            span,
        } => match live_target(row, *target, graph, *span)? {
            Value::Null => {}
            Value::Node(node) => {
                let mut current = node.clone();
                graph.writing(*span);
                for label in labels {
                    current = graph
                        .add_node_label(&current.id, label.clone())
                        .ok_or_else(|| absent(row.get_ref(*target), *span))?;
                }
                row.rebind(*target, &Value::Node(current));
            }
            other => {
                return Err(ExecError::Type {
                    message: format!("only nodes carry labels, got {}", other.type_name()),
                    span: *span,
                });
            }
        },
    }
    governor.recount(before, row.held_bytes())?;
    governor.set_pending(graph.held_bytes())
}

/// What a SET or REMOVE writes to, refused if the query has deleted it.
fn live_target<'r>(
    row: &'r Row,
    target: VarId,
    graph: &MutableGraph,
    span: crate::span::Span,
) -> Result<&'r Value, ExecError> {
    let value = row.get_ref(target);
    if graph.is_deleted(value) {
        return Err(deleted(value, span));
    }
    Ok(value)
}

/// Changing an entity copies it while its old value is still in the row and
/// in the pending changes. The clock is read too, as a copy takes time.
fn copies_an_entity(row: &Row, governor: &Governor) -> Result<(), ExecError> {
    governor.poll_clock()?;
    governor.check_memory(row.held_bytes())
}

/// `SET x = {..}` (replace) or `SET x += {..}` (merge).
#[allow(clippy::too_many_arguments)]
fn apply_set_map(
    target: VarId,
    value: &BoundExpr,
    merge: bool,
    row: &mut Row,
    graph: &mut MutableGraph,
    parameters: &BTreeMap<String, Value>,
    governor: &Governor,
    span: crate::span::Span,
) -> Result<(), ExecError> {
    let map = {
        let ctx = EvalCtx::over(graph, parameters, governor);
        let source = eval(value, row, &ctx)?;
        ctx.check_live(&source, span)?;
        match source {
            Value::Map(map) => map,
            // openCypher: a node or relationship source copies its
            // property map, exactly as if a map literal had been written
            // (TCK Merge6/Merge7 `SET r = a`; bead acetone-q9m).
            Value::Node(node) => node.properties,
            Value::Relationship(rel) => rel.properties,
            // openCypher: `SET x = null` clears all properties; `SET x +=
            // null` is a no-op.
            Value::Null if merge => return Ok(()),
            Value::Null => BTreeMap::new(),
            other => {
                return Err(ExecError::Type {
                    message: format!(
                        "SET {} needs a map, got {}",
                        if merge { "+=" } else { "=" },
                        other.type_name()
                    ),
                    span,
                });
            }
        }
    };
    if !row.get_ref(target).is_null() {
        for (name, value) in &map {
            check_storable(name, value, span)?;
        }
    }
    graph.writing(span);
    match live_target(row, target, graph, span)? {
        Value::Null => {}
        Value::Node(node) => {
            let updated = graph
                .set_node_properties(&node.id, map, merge)
                .ok_or_else(|| absent(row.get_ref(target), span))?;
            row.rebind(target, &Value::Node(updated));
        }
        Value::Relationship(rel) => {
            let updated = graph
                .set_rel_properties(rel, map, merge)
                .ok_or_else(|| absent(row.get_ref(target), span))?;
            row.rebind(target, &Value::Relationship(updated));
        }
        other => return Err(not_an_entity(other, span)),
    }
    Ok(())
}

/// Execute a REMOVE clause.
fn remove_clause(
    rows: Vec<Row>,
    items: &[BoundRemoveItem],
    graph: &mut MutableGraph,
    governor: &Governor,
) -> Result<Vec<Row>, ExecError> {
    let mut out = Vec::with_capacity(rows.len());
    for mut row in rows {
        for item in items {
            let before = row.held_bytes();
            copies_an_entity(&row, governor)?;
            match item {
                BoundRemoveItem::Property { target, key, span } => {
                    graph.writing(*span);
                    match live_target(&row, *target, graph, *span)? {
                        Value::Null => {}
                        Value::Node(node) => {
                            let updated = graph
                                .set_node_property(&node.id, key.clone(), None)
                                .ok_or_else(|| absent(row.get_ref(*target), *span))?;
                            row.set(*target, Value::Node(updated));
                        }
                        Value::Relationship(rel) => {
                            let updated = graph
                                .set_rel_property(rel, key.clone(), None)
                                .ok_or_else(|| absent(row.get_ref(*target), *span))?;
                            row.set(*target, Value::Relationship(updated));
                        }
                        other => return Err(not_an_entity(other, *span)),
                    }
                }
                BoundRemoveItem::Labels {
                    target,
                    labels,
                    span,
                } => match live_target(&row, *target, graph, *span)? {
                    Value::Null => {}
                    Value::Node(node) => {
                        let mut current = node.clone();
                        graph.writing(*span);
                        for label in labels {
                            current = graph
                                .remove_node_label(&current.id, label)
                                .ok_or_else(|| absent(row.get_ref(*target), *span))?;
                        }
                        row.set(*target, Value::Node(current));
                    }
                    other => {
                        return Err(ExecError::Type {
                            message: format!("only nodes carry labels, got {}", other.type_name()),
                            span: *span,
                        });
                    }
                },
            }
            governor.recount(before, row.held_bytes())?;
            governor.set_pending(graph.held_bytes())?;
        }
        let before = row.held_bytes();
        refresh_entities(&mut row, graph);
        governor.recount(before, row.held_bytes())?;
        out.push(row);
    }
    Ok(out)
}

/// Execute a DELETE / DETACH DELETE clause.
///
/// openCypher validates node connectivity against *every* deletion the
/// clause schedules, not row by row, so this is two-phase across the whole
/// row set: first collect all target node/relationship identities and
/// delete the relationships; then delete the nodes — DETACH removing any
/// remaining incident edges, while a plain DELETE of a node still connected
/// after all the clause's edge deletions is an error. This makes the
/// canonical `MATCH (a)-[r]->(x) DELETE r, a` (delete a node and all its
/// relationships) succeed even when `a` has several relationships spread
/// across rows.
fn delete_clause(
    rows: Vec<Row>,
    detach: bool,
    targets: &[BoundExpr],
    graph: &mut MutableGraph,
    parameters: &BTreeMap<String, Value>,
    governor: &Governor,
) -> Result<Vec<Row>, ExecError> {
    // Phase 1 (read-only): resolve every target of every row to identities.
    let mut node_ids = Vec::new();
    let mut rels = Vec::new();
    {
        let ctx = EvalCtx::over(graph, parameters, governor);
        for row in &rows {
            for target in targets {
                // Counted until the clause ends: the relationships are kept.
                collect_delete_target(
                    eval_held(target, row, &ctx)?,
                    target.span(),
                    &mut node_ids,
                    &mut rels,
                )?;
            }
        }
    }
    // Phase 2: relationships first, across the whole clause...
    for rel in &rels {
        governor.poll_clock()?;
        graph.delete_rel(rel);
        governor.set_pending(graph.held_bytes())?;
    }
    // ...then nodes. DETACH removes remaining incident edges; a plain
    // DELETE of a still-connected node is an error (checked only now that
    // all the clause's edge deletions have been applied).
    for id in &node_ids {
        governor.poll_clock()?;
        if detach {
            graph.detach_delete_node(id);
        } else {
            if graph.has_incident_rels(id) {
                return Err(ExecError::InvalidArgument {
                    message: "cannot delete a node with relationships; use DETACH DELETE".into(),
                    span: targets[0].span(),
                });
            }
            graph.delete_node(id);
        }
        governor.set_pending(graph.held_bytes())?;
    }
    Ok(rows)
}

/// Classify a DELETE target value into node/relationship identities. A path
/// deletes all its elements; null is a no-op.
fn collect_delete_target(
    value: Value,
    span: crate::span::Span,
    node_ids: &mut Vec<EntityId>,
    rels: &mut Vec<RelValue>,
) -> Result<(), ExecError> {
    match value {
        Value::Null => {}
        Value::Node(node) => node_ids.push(node.id),
        Value::Relationship(rel) => rels.push(rel),
        Value::Path(path) => {
            for rel in path.rels {
                rels.push(rel);
            }
            for node in path.nodes {
                node_ids.push(node.id);
            }
        }
        other => {
            return Err(ExecError::Type {
                message: format!(
                    "DELETE needs a node, relationship or path, got {}",
                    other.type_name()
                ),
                span,
            });
        }
    }
    Ok(())
}

fn not_an_entity(value: &Value, span: crate::span::Span) -> ExecError {
    ExecError::Type {
        message: format!(
            "SET/REMOVE needs a node or relationship, got {}",
            value.type_name()
        ),
        span,
    }
}

/// Re-resolve every entity value in a row from the graph overlay, so
/// aliased variables and path values reflect writes made this clause.
///
/// Override-only (never a fallback to base): a value that was not mutated
/// this query is left exactly as it was bound — critical for `AT <ref>`
/// node snapshots, which share a base node's identity (Invariant #3) but
/// carry a different version's properties and must not be rewritten to the
/// base version by a later write clause.
fn refresh_entities(row: &mut Row, graph: &MutableGraph) {
    row.update_all(|value| match value {
        Value::Node(node) => {
            if !node.id.is_older()
                && let Some(current) = graph.node_override(&node.id)
            {
                *node = current;
            }
        }
        Value::Relationship(rel) => {
            if !rel.id.is_older()
                && let Some(current) = graph.rel_override(&rel.id)
            {
                *rel = current;
            }
        }
        Value::Path(path) => {
            for node in path.nodes.iter_mut().filter(|n| !n.id.is_older()) {
                if let Some(current) = graph.node_override(&node.id) {
                    *node = current;
                }
            }
            for rel in path.rels.iter_mut().filter(|r| !r.id.is_older()) {
                if let Some(current) = graph.rel_override(&rel.id) {
                    *rel = current;
                }
            }
        }
        _ => {}
    });
}

/// Evaluate a pattern property map (a map literal or a parameter) to a
/// concrete property map. An absent map is empty; a non-map value is an
/// error.
fn eval_property_map(
    properties: Option<&BoundExpr>,
    row: &Row,
    ctx: &EvalCtx,
    span: crate::span::Span,
) -> Result<BTreeMap<String, Value>, ExecError> {
    match properties {
        None => Ok(BTreeMap::new()),
        Some(expr) => match eval(expr, row, ctx)? {
            Value::Map(map) => Ok(map),
            other => Err(ExecError::Type {
                message: format!("a property map must be a map, got {}", other.type_name()),
                span,
            }),
        },
    }
}

/// Resolve a clause-group `AT` reference to a refspec string. A
/// parameter form (`AT $ref`) reads the parameter, which must be a
/// string.
fn resolve_at_ref(at: &AtRef, parameters: &BTreeMap<String, Value>) -> Result<String, ExecError> {
    match at {
        AtRef::Refspec { value, .. } => Ok(value.clone()),
        AtRef::Parameter { name, span } => match parameters.get(name) {
            Some(Value::String(s)) => Ok(s.clone()),
            Some(other) => Err(ExecError::Type {
                message: format!("AT parameter must be a string, got {}", other.type_name()),
                span: *span,
            }),
            None => Err(ExecError::MissingParameter {
                name: name.clone(),
                span: *span,
            }),
        },
    }
}

// --- MATCH ------------------------------------------------------------------

pub(crate) struct MatchState {
    pub(crate) row: Row,
    pub(crate) used_rels: HashSet<EntityId>,
    /// Which conjuncts of the `WHERE` this match has settled already.
    pub(super) settled: Settled,
}

impl MatchState {
    /// A match that has not started, from `row`.
    pub(crate) fn new(row: Row) -> MatchState {
        MatchState {
            row,
            used_rels: HashSet::new(),
            settled: Settled::default(),
        }
    }

    /// Estimated bytes (ADR-0087). Constant time. An entry of `used_rels` is
    /// a shared pointer in a hash table with room to spare.
    pub(crate) fn held_bytes(&self) -> u64 {
        self.row
            .held_bytes()
            .saturating_add(40 * self.used_rels.len() as u64)
    }

    fn copy(&self) -> MatchState {
        MatchState {
            row: self.row.clone(),
            used_rels: self.used_rels.clone(),
            settled: self.settled,
        }
    }
}

/// What is done with each match as it is found: `Break` ends the search.
pub(crate) type Sink<'s> = dyn FnMut(MatchState) -> Result<ControlFlow<()>, ExecError> + 's;

/// How many nodes the patterns matched inside one another may have between
/// them. Each takes stack, so a long list of patterns is matched in groups.
const NODES_PER_GROUP: usize = 32;

/// `patterns` in runs of at most [`NODES_PER_GROUP`] nodes, or one pattern.
fn groups(patterns: &[BoundPathPattern]) -> Vec<&[BoundPathPattern]> {
    let mut out = Vec::new();
    let (mut from, mut nodes) = (0, 0);
    for (at, pattern) in patterns.iter().enumerate() {
        let more = pattern.steps.len() + 1;
        if at > from && nodes + more > NODES_PER_GROUP {
            out.push(&patterns[from..at]);
            (from, nodes) = (at, 0);
        }
        nodes += more;
    }
    out.push(&patterns[from..]);
    out
}

fn match_clause(
    rows: Vec<Row>,
    optional: bool,
    patterns: &[BoundPathPattern],
    where_clause: Option<&BoundExpr>,
    demand: Demand,
    ctx: &EvalCtx,
) -> Result<Vec<Row>, ExecError> {
    let governor = ctx.governor;
    // Variables this clause mentions; on an empty optional match, those
    // not already bound in the incoming row get nulls.
    let mut mentioned: Vec<VarId> = Vec::new();
    for pattern in patterns {
        if let Some(var) = pattern.path_var {
            mentioned.push(var);
        }
        mentioned.extend(pattern.start.var);
        for (rel, node) in &pattern.steps {
            mentioned.extend(rel.var);
            mentioned.extend(node.var);
        }
    }

    let filter = Filter::new(where_clause, &mentioned);
    let groups = groups(patterns);
    let mut out: Vec<Row> = Vec::new();
    for row in rows {
        if out.len() >= demand.rows {
            break;
        }
        governor.release(row.held_bytes());
        let mark = governor.held();
        governor.hold(row.held_bytes())?;
        // The first group starts from a copy of `row`, counted here; each
        // later one from states counted as they matched.
        let mut first = MatchState::new(row.clone());
        governor.hold(first.held_bytes())?;
        let before = out.len();
        let mut states = Vec::new();
        if filter.allows(&mut first, When::Bound, ctx)? {
            states.push(first);
        }
        for (index, group) in groups.iter().enumerate() {
            let last = index + 1 == groups.len();
            let mut next = Vec::new();
            for state in states {
                let state_bytes = state.held_bytes();
                let mut keep = |state: MatchState| {
                    if !last {
                        governor.row()?;
                        governor.hold(state.held_bytes())?;
                        next.push(state);
                        return Ok(ControlFlow::Continue(()));
                    }
                    // The WHERE participates in the match (essential for
                    // OPTIONAL).
                    if !filter.passes(&state, ctx)? {
                        return Ok(ControlFlow::Continue(()));
                    }
                    governor.row()?;
                    governor.hold(state.row.held_bytes())?;
                    out.push(state.row);
                    Ok(if out.len() >= demand.rows {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    })
                };
                let flow = match_patterns(group, &filter, state, demand.limited, ctx, &mut keep)?;
                governor.release(state_bytes);
                if flow.is_break() {
                    break;
                }
            }
            states = next;
        }
        if out.len() == before && optional {
            let mut nulled = row;
            for var in &mentioned {
                if !nulled.contains(*var) {
                    nulled.set(*var, Value::Null);
                }
            }
            governor.row()?;
            out.push(nulled);
        }
        governor.settle(mark, out[before..].iter().map(Row::held_bytes).sum())?;
    }
    Ok(out)
}

/// Hand `sink` every match of all `patterns` that `state` allows, each
/// pattern matched inside each match of the one before. So nothing holds the
/// whole of a cross product, and a search that has enough can stop.
fn match_patterns(
    patterns: &[BoundPathPattern],
    filter: &Filter,
    state: MatchState,
    lazy: bool,
    ctx: &EvalCtx,
    sink: &mut Sink,
) -> Result<ControlFlow<()>, ExecError> {
    let Some((pattern, rest)) = patterns.split_first() else {
        return sink(state);
    };
    match_path(pattern, filter, state, lazy, ctx, &mut |mut state| {
        // The end of the clause applies what is left after the last one.
        if !rest.is_empty() && !filter.allows(&mut state, When::PatternEnds, ctx)? {
            return Ok(ControlFlow::Continue(()));
        }
        match_patterns(rest, filter, state, lazy, ctx, sink)
    })
}

/// Hand `sink` every match of `pattern` that `state` allows. `filter` is of
/// the `WHERE` the pattern's hints were made with: it narrows the lookup and
/// drops matches early, and the caller still has to apply it at the end.
/// `lazy` says that the search may well stop early, so a scan should read
/// nodes only as they are needed.
pub(crate) fn match_path(
    pattern: &BoundPathPattern,
    filter: &Filter,
    state: MatchState,
    lazy: bool,
    ctx: &EvalCtx,
    sink: &mut Sink,
) -> Result<ControlFlow<()>, ExecError> {
    let (at, found) = choose(pattern, &filter.conjuncts, &state.row, ctx)?;
    let start = node_at(pattern, at);
    let mut search = Search {
        walk: Walk {
            pattern,
            anchor: at,
        },
        filter,
        ctx,
        sink,
    };
    // Examining anchor candidates is work whether or not any survives
    // filtering. A pattern comprehension may introduce a FRESH anchor and is
    // evaluated once per row, so an unbound anchor rescans the whole node map
    // per row — unbounded at zero charge until this call (Phase 9 security
    // review). Charged for seek results too: a candidate superset still costs
    // what it costs — and charged identically on cache hits, so memoisation
    // changes where the time goes, never where a limit trips (ADR-0069). A
    // PINNED anchor is a lookup, not a scan: charging it would let an
    // ordinary row-by-row match burn the scan budget (PR #219 review
    // finding 6). Each candidate is charged as it is reached, so a search
    // that stops early pays for what it examined.
    let mut examine = |anchor: &NodeValue| {
        ctx.governor.scan(1)?;
        search.start_at(anchor, start, &state)
    };
    match found {
        Found::Nothing => Ok(ControlFlow::Continue(())),
        Found::Bound(node) => search.start_at(&node, start, &state),
        // `node_satisfies` still filters, so a lookup only needs to return a
        // candidate superset.
        Found::Candidates(nodes) => each(&nodes, examine),
        // Memoised per evaluation context (acetone-7qw.6): a fresh anchor in
        // a pattern comprehension is evaluated once per row, and re-reading
        // the node set from the store each time is what made the scan budget
        // minutes of real work (ADR-0069). Lookups depend on the row, and
        // stay uncached.
        Found::Scan if lazy => {
            ctx.scans
                .visit_by_labels(ctx.graph, &start.labels, ctx.governor, &mut examine)
        }
        Found::Scan => {
            let nodes = ctx
                .scans
                .nodes_by_labels(ctx.graph, &start.labels, ctx.governor);
            each(&nodes, examine)
        }
    }
}

/// `f` for each node in turn, until it says to stop.
pub(super) fn each(
    nodes: &[NodeValue],
    mut f: impl FnMut(&NodeValue) -> Result<ControlFlow<()>, ExecError>,
) -> Result<ControlFlow<()>, ExecError> {
    for node in nodes {
        if f(node)?.is_break() {
            return Ok(ControlFlow::Break(()));
        }
    }
    Ok(ControlFlow::Continue(()))
}

/// The nodes and relationships walked so far, in the order they were walked.
#[derive(Clone)]
struct PathBuild {
    nodes: Vec<NodeValue>,
    rels: Vec<RelValue>,
    /// How many relationships came before the walk went back to the anchor to
    /// go left, once it has.
    turn: Option<usize>,
    /// Estimated bytes of both.
    bytes: u64,
}

impl PathBuild {
    /// The path in the pattern's written order.
    fn written_order(&self) -> PathValue {
        let turn = self.turn.unwrap_or(self.rels.len());
        let left = self.nodes[turn + 1..].iter().rev();
        let right = self.nodes[..=turn].iter();
        PathValue {
            nodes: left.chain(right).cloned().collect(),
            rels: self.rels[turn..]
                .iter()
                .rev()
                .chain(&self.rels[..turn])
                .cloned()
                .collect(),
        }
    }

    fn push(&mut self, rel: &RelValue, node: &NodeValue) {
        self.bytes = self
            .bytes
            .saturating_add(rel.held_bytes())
            .saturating_add(node.held_bytes());
        self.rels.push(rel.clone());
        self.nodes.push(node.clone());
    }
}

/// One search for a pattern's matches from one chosen anchor.
struct Search<'s, 'c> {
    walk: Walk<'s>,
    filter: &'s Filter<'s>,
    ctx: &'s EvalCtx<'c>,
    sink: &'s mut Sink<'s>,
}

impl<'s> Search<'s, '_> {
    /// Search from `anchor`, a candidate for the pattern's node `start`.
    fn start_at(
        &mut self,
        anchor: &NodeValue,
        start: &BoundNodePattern,
        state: &MatchState,
    ) -> Result<ControlFlow<()>, ExecError> {
        if !node_satisfies(anchor, start, &state.row, self.ctx)? {
            return Ok(ControlFlow::Continue(()));
        }
        let mut state = state.copy();
        if let Some(var) = start.var {
            state.row.set(var, Value::Node(anchor.clone()));
        }
        if !self.filter.allows(&mut state, When::Bound, self.ctx)? {
            return Ok(ControlFlow::Continue(()));
        }
        let path = PathBuild {
            nodes: vec![anchor.clone()],
            rels: Vec::new(),
            turn: None,
            bytes: anchor.held_bytes(),
        };
        // Patterns nest, so what each has in hand adds up.
        let bytes = state.held_bytes().saturating_add(path.bytes);
        self.ctx.governor.hold(bytes)?;
        let flow = self.walk(Box::new(Arrival {
            at: 0,
            from: anchor.clone(),
            state,
            path,
            held: 0,
        }))?;
        self.ctx.governor.release(bytes);
        Ok(flow)
    }

    /// Hand the sink every match that goes on from `first`, depth first. The
    /// steps under way are kept in a list and not in nested calls, because a
    /// pattern may have as many steps as fit in a query's text. Arrivals are
    /// boxed to keep this frame small, since a pattern in the sink's
    /// expressions is walked on top of it.
    fn walk(&mut self, first: Box<Arrival>) -> Result<ControlFlow<()>, ExecError> {
        let mut under_way: Vec<Expanding> = Vec::new();
        let mut arrival = Some(first);
        loop {
            if let Some(here) = arrival.take() {
                if here.at < self.walk.pattern.steps.len() {
                    self.expand_from(here, &mut under_way)?;
                } else if self.matched(here)?.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
            let Some(last) = under_way.last_mut() else {
                return Ok(ControlFlow::Continue(()));
            };
            arrival = match last {
                Expanding::Edges(edges) => self.next_edge(edges)?,
                Expanding::Hops(hops) => self.next_hops(hops)?,
            };
            if arrival.is_none() {
                self.ctx.governor.release(last.held());
                under_way.pop();
            }
        }
    }

    /// Hand over a match of the whole pattern.
    fn matched(&mut self, here: Box<Arrival>) -> Result<ControlFlow<()>, ExecError> {
        let governor = self.ctx.governor;
        let Arrival {
            state: mut done,
            path,
            held,
            ..
        } = *here;
        if let Some(var) = self.walk.pattern.path_var {
            done.row.set(var, Value::Path(path.written_order()));
        }
        governor.row()?;
        let bytes = done.held_bytes();
        governor.hold(bytes)?;
        let flow = (self.sink)(done)?;
        governor.release(bytes);
        governor.release(held);
        Ok(flow)
    }

    /// Start on the next step from `here`, if there is one.
    fn expand_from(
        &self,
        here: Box<Arrival>,
        under_way: &mut Vec<Expanding<'s>>,
    ) -> Result<(), ExecError> {
        let Some(step) = self.walk.step(here.at) else {
            return Ok(());
        };
        let ctx = self.ctx;
        let Arrival {
            at,
            from,
            state,
            mut path,
            held,
        } = *here;
        let from = if step.leftwards && step.from_anchor {
            path.turn = Some(path.rels.len());
            path.nodes[0].clone()
        } else {
            from
        };
        let Some(bounds) = step.rel.var_length else {
            // An expansion is a store read, or a walk over a write's pending
            // relationships: slow beside the one unit an edge is charged.
            ctx.governor.poll_clock()?;
            let edges = ctx.scans.expand(
                ctx.graph,
                &from.id,
                step.direction,
                &step.rel.types,
                ctx.governor,
            );
            under_way.push(Expanding::Edges(Edges {
                at,
                step,
                state,
                path,
                edges,
                next: 0,
                held,
            }));
            return Ok(());
        };
        let pinned = match pinned_hops(&step, &state.row) {
            Pinned::Not => None,
            Pinned::To(ids) => Some(ids),
            Pinned::Never => {
                under_way.push(Expanding::Hops(Hops {
                    at,
                    step,
                    pinned: None,
                    min: 0,
                    max: 0,
                    current: None,
                    stack: Vec::new(),
                    held,
                }));
                return Ok(());
            }
        };
        let first = VarHopFrame {
            from,
            state,
            path,
            hops: Vec::new(),
            hops_bytes: 0,
        };
        ctx.governor.hold(first.held_bytes())?;
        under_way.push(Expanding::Hops(Hops {
            at,
            step,
            pinned,
            min: bounds.min.unwrap_or(1) as usize,
            max: bounds.max.map(|m| m as usize).unwrap_or(usize::MAX),
            current: None,
            stack: vec![first],
            held,
        }));
        Ok(())
    }

    /// Where the next relationship that matches leads.
    fn next_edge(&self, edges: &mut Edges) -> Result<Option<Box<Arrival>>, ExecError> {
        let ctx = self.ctx;
        let (rel_pattern, node_pattern) = (edges.step.rel, edges.step.to);
        let state = &edges.state;
        while let Some((rel, neighbour)) = edges.edges.get(edges.next) {
            edges.next += 1;
            // Every edge traversal is an expansion step, so a dense
            // fixed-length pattern is bounded like a var-length one.
            // Charged on cache hits too (ADR-0069).
            ctx.governor.hop()?;
            if state.used_rels.contains(&rel.id) {
                continue;
            }
            if !rel_satisfies(rel, rel_pattern, &state.row, ctx)? {
                continue;
            }
            if !node_satisfies(neighbour, node_pattern, &state.row, ctx)? {
                continue;
            }
            // Before the row is copied, so that an edge that does not
            // match costs no more than the unit it is charged.
            if !rel_is_the_bound_one(rel, rel_pattern.var, &state.row) {
                continue;
            }
            let mut next = state.copy();
            next.used_rels.insert(rel.id.clone());
            if let Some(var) = rel_pattern.var
                && !next.row.contains(var)
            {
                next.row.set(var, Value::Relationship(rel.clone()));
            }
            // One already bound is this neighbour: `node_satisfies`.
            if let Some(var) = node_pattern.var
                && !next.row.contains(var)
            {
                next.row.set(var, Value::Node(neighbour.clone()));
            }
            if !self.filter.allows(&mut next, When::Bound, ctx)? {
                continue;
            }
            let mut path = edges.path.clone();
            path.push(rel, neighbour);
            // Counted while the rest of the pattern is walked from here.
            let held = next.held_bytes().saturating_add(path.bytes);
            ctx.governor.hold(held)?;
            return Ok(Some(Box::new(Arrival {
                at: edges.at + 1,
                from: neighbour.clone(),
                state: next,
                path,
                held,
            })));
        }
        Ok(None)
    }

    /// The next place that a variable-length relationship leads to. A `*`
    /// over a large or cyclic graph can be thousands of hops long, so the
    /// hops outstanding are a list too. A node's expansions go on it in
    /// reverse, so that they are taken in their own order.
    fn next_hops(&self, walk: &mut Hops) -> Result<Option<Box<Arrival>>, ExecError> {
        let ctx = self.ctx;
        let rel_pattern = walk.step.rel;
        loop {
            // A node is expanded once every match that ends there has been
            // walked to its end.
            let frame = match walk.current.take() {
                Some(frame) => frame,
                None => {
                    let Some(frame) = walk.stack.pop() else {
                        return Ok(None);
                    };
                    ctx.governor.poll_clock()?;
                    if let Some(state) = self.hops_end(walk, &frame)? {
                        let arrival = Arrival {
                            at: walk.at + 1,
                            from: frame.from.clone(),
                            state,
                            path: frame.path.clone(),
                            held: 0,
                        };
                        walk.current = Some(frame);
                        return Ok(Some(Box::new(arrival)));
                    }
                    frame
                }
            };
            let frame_bytes = frame.held_bytes();
            let VarHopFrame {
                from,
                state,
                path,
                hops,
                hops_bytes,
            } = frame;
            if hops.len() >= walk.max {
                ctx.governor.release(frame_bytes);
                continue;
            }
            let from_here = walk.stack.len();
            for (rel, neighbour) in ctx
                .scans
                .expand(
                    ctx.graph,
                    &from.id,
                    walk.step.direction,
                    &rel_pattern.types,
                    ctx.governor,
                )
                .iter()
            {
                // Charge every edge considered — this is the primary bound on an
                // unbounded `*` walk over a dense or cyclic graph. Charged on
                // cache hits too (ADR-0069).
                ctx.governor.hop()?;
                // A pinned sequence prunes to its next relationship (and to
                // its own length: past the end, nothing expands).
                if let Some(ids) = &walk.pinned {
                    match ids.get(hops.len()) {
                        Some(id) if *id == rel.id => {}
                        _ => continue,
                    }
                }
                if state.used_rels.contains(&rel.id) {
                    continue;
                }
                if !rel_satisfies(rel, rel_pattern, &state.row, ctx)? {
                    continue;
                }
                let mut next_state = state.copy();
                next_state.used_rels.insert(rel.id.clone());
                let mut next_path = path.clone();
                next_path.push(rel, neighbour);
                let mut next_hops = hops.clone();
                next_hops.push(rel.clone());
                let child = VarHopFrame {
                    from: neighbour.clone(),
                    state: next_state,
                    path: next_path,
                    hops: next_hops,
                    hops_bytes: hops_bytes.saturating_add(rel.held_bytes()),
                };
                ctx.governor.hold(child.held_bytes())?;
                walk.stack.push(child);
            }
            ctx.governor.release(frame_bytes);
            walk.stack[from_here..].reverse();
        }
    }

    /// The match so far if the variable-length relationship ends at `frame`,
    /// or `None` if it may not.
    fn hops_end(&self, walk: &Hops, frame: &VarHopFrame) -> Result<Option<MatchState>, ExecError> {
        let ctx = self.ctx;
        let (rel_pattern, node_pattern) = (walk.step.rel, walk.step.to);
        let VarHopFrame {
            from, state, hops, ..
        } = frame;
        let pinned_complete = walk.pinned.as_ref().is_none_or(|ids| {
            ids.len() == hops.len() && ids.iter().zip(hops).all(|(id, hop)| *id == hop.id)
        });
        if hops.len() < walk.min
            || !pinned_complete
            || !node_satisfies(from, node_pattern, &state.row, ctx)?
        {
            return Ok(None);
        }
        let mut next = state.copy();
        if let Some(var) = rel_pattern.var
            && walk.pinned.is_none()
        {
            let mut rels: Vec<Value> = hops.iter().cloned().map(Value::Relationship).collect();
            if walk.step.leftwards {
                rels.reverse();
            }
            next.row.set(var, Value::List(rels));
        }
        let target_ok = match node_pattern.var {
            Some(var) if next.row.contains(var) => {
                matches!(next.row.get_ref(var), Value::Node(bound) if bound.id == from.id)
            }
            Some(var) => {
                next.row.set(var, Value::Node(from.clone()));
                true
            }
            None => true,
        };
        Ok((target_ok && self.filter.allows(&mut next, When::Bound, ctx)?).then_some(next))
    }
}

/// A match of the pattern's steps before `at`.
struct Arrival {
    at: usize,
    /// The node the walk has come to.
    from: NodeValue,
    state: MatchState,
    path: PathBuild,
    /// Estimated bytes counted for this until all that follows from it has
    /// been walked.
    held: u64,
}

/// A step of the pattern whose expansions are being walked one by one.
enum Expanding<'p> {
    Edges(Edges<'p>),
    Hops(Hops<'p>),
}

impl Expanding<'_> {
    /// As [`Arrival::held`], for the arrival this step left from.
    fn held(&self) -> u64 {
        match self {
            Expanding::Edges(edges) => edges.held,
            Expanding::Hops(hops) => hops.held,
        }
    }
}

/// A step of one relationship.
struct Edges<'p> {
    at: usize,
    step: Step<'p>,
    state: MatchState,
    path: PathBuild,
    edges: ExpandEntry,
    /// Which of `edges` is next.
    next: usize,
    held: u64,
}

/// A step of a variable number of relationships.
struct Hops<'p> {
    at: usize,
    step: Step<'p>,
    /// The hops to take, if the relationship's variable is already bound.
    pinned: Option<Vec<EntityId>>,
    min: usize,
    max: usize,
    /// What the match now being walked onwards ends at, still to be expanded.
    current: Option<VarHopFrame>,
    stack: Vec<VarHopFrame>,
    held: u64,
}

/// What a row says about the hops of a variable-length relationship.
enum Pinned {
    Not,
    To(Vec<EntityId>),
    /// The variable is bound to something that no path matches.
    Never,
}

/// A rel variable already bound in the incoming row pins the exact hop
/// sequence (openCypher bound relationships, TCK Match4 [8]): the pattern
/// matches only the path traversing that list, in order.
fn pinned_hops(step: &Step, row: &Row) -> Pinned {
    let Some(var) = step.rel.var.filter(|var| row.contains(*var)) else {
        return Pinned::Not;
    };
    // Bound null or a non-list matches nothing.
    let Value::List(items) = row.get_ref(var) else {
        return Pinned::Never;
    };
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Value::Relationship(rel) => ids.push(rel.id.clone()),
            // A non-relationship element matches nothing.
            _ => return Pinned::Never,
        }
    }
    if step.leftwards {
        ids.reverse();
    }
    Pinned::To(ids)
}

/// One outstanding node to expand in the variable-length walk.
struct VarHopFrame {
    from: NodeValue,
    state: MatchState,
    path: PathBuild,
    hops: Vec<RelValue>,
    /// Estimated bytes of `hops`.
    hops_bytes: u64,
}

impl VarHopFrame {
    /// Estimated bytes (ADR-0087). Constant time in the path's length.
    fn held_bytes(&self) -> u64 {
        self.from
            .held_bytes()
            .saturating_add(self.state.held_bytes())
            .saturating_add(self.path.bytes)
            .saturating_add(self.hops_bytes)
    }
}

pub(super) fn node_satisfies(
    node: &NodeValue,
    pattern: &BoundNodePattern,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<bool, ExecError> {
    if !pattern.labels.iter().all(|l| node.labels.contains(l)) {
        return Ok(false);
    }
    // A bound node variable pins identity (bound null matches nothing).
    if let Some(var) = pattern.var
        && row.contains(var)
    {
        match row.get_ref(var) {
            Value::Node(bound) if bound.id == node.id => {}
            _ => return Ok(false),
        }
    }
    properties_satisfy(&pattern.properties, &node.properties, row, ctx)
}

/// Does `rel` agree with `var`, if the row already binds it? Null, or a value
/// that is not a relationship, matches nothing.
fn rel_is_the_bound_one(rel: &RelValue, var: Option<VarId>, row: &Row) -> bool {
    match var {
        Some(var) if row.contains(var) => {
            matches!(row.get_ref(var), Value::Relationship(bound) if bound.id == rel.id)
        }
        _ => true,
    }
}

fn rel_satisfies(
    rel: &RelValue,
    pattern: &BoundRelPattern,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<bool, ExecError> {
    properties_satisfy(&pattern.properties, &rel.properties, row, ctx)
}

pub(super) fn properties_satisfy(
    pattern_properties: &Option<BoundExpr>,
    actual: &BTreeMap<String, Value>,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<bool, ExecError> {
    let Some(expr) = pattern_properties else {
        return Ok(true);
    };
    let expected = eval(expr, row, ctx)?;
    let Value::Map(expected) = expected else {
        return Ok(false);
    };
    for (key, want) in &expected {
        let Some(have) = actual.get(key) else {
            return Ok(false);
        };
        if have.eq3(want) != Some(true) {
            return Ok(false);
        }
    }
    Ok(true)
}

// --- Projection (WITH / RETURN) ----------------------------------------------

/// Wrapper giving Value a total order (the global sort order) for use as
/// grouping keys.
#[derive(Debug, Clone)]
struct OrdValue(Value);

impl PartialEq for OrdValue {
    fn eq(&self, other: &Self) -> bool {
        self.0.equivalent(&other.0)
    }
}
impl Eq for OrdValue {}
impl PartialOrd for OrdValue {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for OrdValue {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.global_cmp(&other.0)
    }
}

fn project(
    rows: Vec<Row>,
    projection: &BoundProjection,
    ctx: &EvalCtx,
    is_with: bool,
) -> Result<(Vec<String>, Vec<Row>), ExecError> {
    let columns: Vec<String> = projection
        .items
        .iter()
        .map(|item| item.name.clone())
        .collect();

    // Rows carrying the projected values, and for ORDER BY / WITH..WHERE,
    // which read the union scope, the pre-projection slots too. Those are
    // dropped before the rows leave this clause: a later clause must not pay
    // for variables that went out of scope (acetone-7qw.24).
    let keep_scope = !projection.order_by.is_empty() || projection.where_clause.is_some();
    let mut merged: Vec<Row> = Vec::new();

    if projection.aggregating {
        // Group by the non-aggregating items' values, hash-keyed on the same
        // canonical `distinct_key` DISTINCT dedups with, so grouping is O(n)
        // rather than an O(n log n) `BTreeMap` walk whose `global_cmp`
        // comparisons the odometer never saw (acetone-bzr, the grouping
        // sibling of the acetone-8ln DISTINCT fix). Each value's key is
        // self-delimiting, so concatenating the tuple's keys is
        // collision-free. Groups are held (and later emitted) in first-seen
        // order — deterministic, since the input row order is — and each
        // *new* group is charged against the collection cap as it is
        // created, the same accounting a DISTINCT aggregate's value set
        // pays; the emitted row per group is charged separately below.
        let mut group_index: HashMap<Vec<u8>, usize> = HashMap::new();
        let mut groups: Vec<Vec<Row>> = Vec::new();
        for row in rows {
            let mut key = Vec::new();
            for &index in &projection.grouping_items {
                let value = eval(&projection.items[index].expr, &row, ctx)?;
                key.extend(value.distinct_key());
            }
            let key_bytes = key.len() as u64;
            ctx.governor.hold(key_bytes)?;
            match group_index.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => {
                    ctx.governor.release(key_bytes);
                    groups[*entry.get()].push(row);
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    ctx.governor.collection_push(groups.len())?;
                    entry.insert(groups.len());
                    groups.push(vec![row]);
                }
            }
        }
        // Aggregating over zero rows with no grouping keys still yields
        // one output row (count(*) = 0 and friends).
        if groups.is_empty() && projection.grouping_items.is_empty() {
            groups.push(Vec::new());
        }
        let no_row = Row::default();
        for group in groups {
            let mark = ctx.governor.held();
            let group_bytes: u64 = group.iter().map(Row::held_bytes).sum();
            let representative = group.first().unwrap_or(&no_row);
            let mut out = output_row(representative, keep_scope);
            ctx.governor.hold(out.held_bytes())?;
            for item in &projection.items {
                let value = eval_with_group(&item.expr, &group, representative, ctx)?;
                out.set(item.var, value);
            }
            ctx.governor.row()?;
            ctx.governor.settle(mark, out.held_bytes())?;
            ctx.governor.release(group_bytes);
            merged.push(out);
        }
    } else {
        for row in rows {
            let mark = ctx.governor.held();
            let mut out = output_row(&row, keep_scope);
            ctx.governor.hold(out.held_bytes())?;
            for item in &projection.items {
                let value = eval_held(&item.expr, &row, ctx)?;
                out.set(item.var, value);
            }
            ctx.governor.row()?;
            ctx.governor.settle(mark, out.held_bytes())?;
            ctx.governor.release(row.held_bytes());
            merged.push(out);
        }
    }

    // DISTINCT over the projected values. Dedup in O(n) via a canonical hash
    // key (consistent with `equivalent`) rather than an O(n²) linear scan, so
    // the governor's per-kept-row charge actually bounds the work — a linear
    // scan does uncharged quadratic comparison work the odometer cannot see
    // (acetone-8ln). Each value's key is self-delimiting, so concatenating the
    // tuple's keys is collision-free.
    if projection.distinct {
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        let mut kept: Vec<Row> = Vec::new();
        for row in merged {
            let mut key = Vec::new();
            for item in &projection.items {
                key.extend(row.get_ref(item.var).distinct_key());
            }
            let key_bytes = key.len() as u64;
            ctx.governor.hold(key_bytes)?;
            if seen.insert(key) {
                ctx.governor.row()?;
                kept.push(row);
            } else {
                ctx.governor.release(key_bytes);
                ctx.governor.release(row.held_bytes());
            }
        }
        merged = kept;
    }

    // ORDER BY in the union scope, on the global sort order.
    if !projection.order_by.is_empty() {
        let mut keyed: Vec<(Vec<(OrdValue, bool)>, Row)> = Vec::new();
        for row in merged {
            let mut key = Vec::new();
            for (expr, descending) in &projection.order_by {
                key.push((OrdValue(eval_held(expr, &row, ctx)?), *descending));
            }
            keyed.push((key, row));
        }
        keyed.sort_by(|(a, _), (b, _)| {
            for ((x, descending), (y, _)) in a.iter().zip(b) {
                let ordering = x.cmp(y);
                let ordering = if *descending {
                    ordering.reverse()
                } else {
                    ordering
                };
                if ordering != std::cmp::Ordering::Equal {
                    return ordering;
                }
            }
            std::cmp::Ordering::Equal
        });
        merged = keyed.into_iter().map(|(_, row)| row).collect();
    }

    // SKIP / LIMIT (constants or parameters).
    let constant = Row::default();
    if let Some(expr) = &projection.skip {
        let count = usize_bound(eval(expr, &constant, ctx)?, expr.span())?;
        merged = merged.into_iter().skip(count).collect();
    }
    if let Some(expr) = &projection.limit {
        let count = usize_bound(eval(expr, &constant, ctx)?, expr.span())?;
        merged.truncate(count);
    }

    // WITH ... WHERE filters in the union scope, LAST — openCypher's
    // sub-clause order is ORDER BY -> SKIP -> LIMIT -> WHERE, i.e. the
    // predicate sees the truncated result (acetone-2ck.9; previously it
    // ran before SKIP/LIMIT, a recorded divergence). After DISTINCT or an
    // aggregation the row's old slots are those of one row of the group; the
    // binder admits only expressions that are the same for all of them.
    if is_with && let Some(predicate) = &projection.where_clause {
        let mut kept = Vec::new();
        for row in merged {
            if truth(&eval(predicate, &row, ctx)?, predicate.span())? == Some(true) {
                kept.push(row);
            }
        }
        merged = kept;
    }

    if keep_scope {
        for row in &mut merged {
            let before = row.held_bytes();
            row.keep_only(projection.items.iter().map(|item| item.var));
            ctx.governor
                .release(before.saturating_sub(row.held_bytes()));
        }
    }

    Ok((columns, merged))
}

/// The row a projection fills in: empty, or with `row`'s slots for the
/// sub-clauses that read them.
fn output_row(row: &Row, keep_scope: bool) -> Row {
    if keep_scope {
        row.clone()
    } else {
        Row::default()
    }
}

/// How many of a clause's rows the clauses after it can use.
#[derive(Clone, Copy)]
struct Demand {
    rows: usize,
    /// Whether a `LIMIT` sets that, and not the cap on a query's result.
    limited: bool,
}

/// How many rows `after`, the clauses after a `MATCH` or `UNWIND`, can use.
///
/// A projection with no `DISTINCT`, `ORDER BY` or aggregate turns each row it
/// is given into one row, so its `SKIP` and `LIMIT` bound what it is given.
/// With neither a `LIMIT` nor a `WHERE` it passes on the bound of the clause
/// after it. A `WHERE` comes after the `LIMIT` (acetone-2ck.9), so it does not
/// matter to one. The `RETURN` can use one row more than a result may have,
/// which is enough to refuse it. Sorting, `DISTINCT` and aggregates need every
/// row, as does any other clause.
///
/// An error that a row beyond the bound would have raised never surfaces.
fn demand(after: &[BoundClause], ctx: &EvalCtx) -> Result<Demand, ExecError> {
    let all = Demand {
        rows: usize::MAX,
        limited: false,
    };
    let constant = Row::default();
    let mut skipped: usize = 0;
    for clause in after {
        let (projection, returns) = match clause {
            BoundClause::With(projection) => (projection, false),
            BoundClause::Return(projection) => (projection, true),
            _ => return Ok(all),
        };
        if projection.distinct || projection.aggregating || !projection.order_by.is_empty() {
            return Ok(all);
        }
        if let Some(skip) = &projection.skip {
            let skip = usize_bound(eval(skip, &constant, ctx)?, skip.span())?;
            skipped = skipped.saturating_add(skip);
        }
        let most = if returns {
            ctx.governor.most_result_rows().saturating_add(1)
        } else {
            usize::MAX
        };
        if let Some(limit) = &projection.limit {
            let limit = usize_bound(eval(limit, &constant, ctx)?, limit.span())?;
            return Ok(Demand {
                rows: skipped.saturating_add(limit.min(most)),
                limited: limit < most,
            });
        }
        if returns {
            return Ok(Demand {
                rows: skipped.saturating_add(most),
                limited: false,
            });
        }
        if projection.where_clause.is_some() {
            return Ok(all);
        }
    }
    Ok(all)
}

fn usize_bound(value: Value, span: crate::span::Span) -> Result<usize, ExecError> {
    match value {
        Value::Int(n) if n >= 0 => Ok(n as usize),
        other => Err(ExecError::InvalidArgument {
            message: format!(
                "SKIP/LIMIT needs a non-negative integer, got {}",
                other.format()
            ),
            span,
        }),
    }
}

/// Evaluate a projection item over a group: aggregates are accumulated
/// across the group's rows and non-aggregate parts use a representative
/// row.
fn eval_with_group(
    expr: &BoundExpr,
    group: &[Row],
    representative: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    let mark = ctx.governor.held();
    let mut aggregates = Vec::new();
    collect_aggregates(expr, &mut aggregates);
    let mut slots = std::collections::HashMap::with_capacity(aggregates.len());
    for aggregate in aggregates {
        slots.insert(
            crate::exec::eval::expr_identity(aggregate),
            accumulate(aggregate, group, ctx)?,
        );
    }
    let inner = EvalCtx {
        graph: ctx.graph,
        parameters: ctx.parameters,
        governor: ctx.governor,
        aggregates: Some(&slots),
        // SHARE the outer context's memo — this function runs once per
        // group per projection item, and a cold cache here re-materialised
        // the store per group, reproducing the pre-fix pathology one clause
        // shape sideways (PR #239 review blocker 1). Same graph borrow, so
        // the ownership-invalidation argument is unchanged.
        scans: std::rc::Rc::clone(&ctx.scans),
        pending: ctx.pending,
    };
    let value = eval(expr, representative, &inner)?;
    ctx.governor.settle(mark, value.held_bytes())?;
    Ok(value)
}

/// Enumerate every Aggregate node in the expression for accumulation.
/// Order is irrelevant — evaluation looks slots up by node identity and
/// may skip nodes (untaken CASE arms). Iteration bodies are NO_AGG-bound
/// (acetone-2ck.7), so recursion into them finds nothing today; it is
/// kept as defence in depth — a binder regression would then still
/// accumulate and resolve correctly rather than miss the slot. Aggregate
/// arguments cannot contain aggregates (binder-enforced), so no
/// recursion into them.
fn collect_aggregates<'e>(expr: &'e BoundExpr, out: &mut Vec<&'e BoundExpr>) {
    match expr {
        BoundExpr::Aggregate { .. } => out.push(expr),
        BoundExpr::Literal { .. } | BoundExpr::Parameter { .. } | BoundExpr::Variable { .. } => {}
        BoundExpr::Property { base, .. } => collect_aggregates(base, out),
        BoundExpr::Unary { operand, .. } | BoundExpr::IsNull { operand, .. } => {
            collect_aggregates(operand, out);
        }
        BoundExpr::HasLabels { subject, .. } => collect_aggregates(subject, out),
        // Every sub-expression (pattern properties, WHERE, map) is
        // NO_AGG-bound, so a comprehension can never contain an
        // aggregate — and its map runs per match, which the slot
        // machinery could not honour anyway.
        BoundExpr::PatternComprehension { .. } => {}
        BoundExpr::Binary { lhs, rhs, .. } => {
            collect_aggregates(lhs, out);
            collect_aggregates(rhs, out);
        }
        BoundExpr::Function { args, .. } => {
            for arg in args {
                collect_aggregates(arg, out);
            }
        }
        BoundExpr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => {
            if let Some(operand) = operand {
                collect_aggregates(operand, out);
            }
            for (condition, value) in whens {
                collect_aggregates(condition, out);
                collect_aggregates(value, out);
            }
            if let Some(else_expr) = else_expr {
                collect_aggregates(else_expr, out);
            }
        }
        BoundExpr::ListLiteral { items, .. } => {
            for item in items {
                collect_aggregates(item, out);
            }
        }
        BoundExpr::ListComprehension {
            list,
            where_clause,
            map,
            ..
        } => {
            collect_aggregates(list, out);
            if let Some(expr) = where_clause {
                collect_aggregates(expr, out);
            }
            if let Some(expr) = map {
                collect_aggregates(expr, out);
            }
        }
        BoundExpr::Quantifier {
            list, predicate, ..
        } => {
            collect_aggregates(list, out);
            collect_aggregates(predicate, out);
        }
        BoundExpr::Reduce {
            init, list, expr, ..
        } => {
            collect_aggregates(init, out);
            collect_aggregates(list, out);
            collect_aggregates(expr, out);
        }
        BoundExpr::MapLiteral { entries, .. } => {
            for (_, value) in entries {
                collect_aggregates(value, out);
            }
        }
        BoundExpr::Index { base, index, .. } => {
            collect_aggregates(base, out);
            collect_aggregates(index, out);
        }
        BoundExpr::Slice { base, from, to, .. } => {
            collect_aggregates(base, out);
            if let Some(expr) = from {
                collect_aggregates(expr, out);
            }
            if let Some(expr) = to {
                collect_aggregates(expr, out);
            }
        }
        BoundExpr::PatternPredicate { .. } => {}
    }
}

fn accumulate(aggregate: &BoundExpr, group: &[Row], ctx: &EvalCtx) -> Result<Value, ExecError> {
    let BoundExpr::Aggregate {
        def,
        distinct,
        arg,
        span,
    } = aggregate
    else {
        unreachable!("collect_aggregates only yields Aggregate nodes");
    };
    // Gather the argument values, skipping nulls (openCypher aggregates
    // ignore null inputs; count(*) counts rows).
    let mut values = Vec::new();
    for row in group {
        match arg {
            // count(*)
            None => {
                ctx.governor.hold(0)?;
                values.push(Value::Int(1));
            }
            Some(expr) => {
                let mark = ctx.governor.held();
                let value = eval_held(expr, row, ctx)?;
                if value.is_null() || (def.name == "count" && !*distinct) {
                    // Nothing to keep: count() needs only how many there are.
                    ctx.governor.settle(mark, 0)?;
                }
                if !value.is_null() {
                    values.push(if def.name == "count" && !*distinct {
                        Value::Int(1)
                    } else {
                        value
                    });
                }
            }
        }
    }
    if *distinct {
        // O(n) canonical-key dedup + a per-element governor charge, so a
        // DISTINCT aggregate over many rows cannot do uncharged quadratic
        // comparison work (acetone-8ln).
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        let mut unique: Vec<Value> = Vec::new();
        for value in values {
            let key = value.distinct_key();
            let key_bytes = key.len() as u64;
            ctx.governor.hold(key_bytes)?;
            if seen.insert(key) {
                ctx.governor.collection_push(unique.len())?;
                unique.push(value);
            } else {
                ctx.governor.release(key_bytes);
                ctx.governor.release(value.held_bytes());
            }
        }
        values = unique;
    }

    match def.name {
        "count" => Ok(Value::Int(values.len() as i64)),
        "collect" => {
            // collect() materialises a list; hold it to the collection cap.
            ctx.governor.collection(values.len() as u64)?;
            // Each collected value gains a container level — hold it to the
            // construction-time depth cap too (acetone-19x). O(1) for the
            // common scalar/entity elements.
            for value in &values {
                crate::exec::eval::ensure_nestable(value, *span)?;
            }
            Ok(Value::List(values))
        }
        "sum" => {
            // Wide enough for any number of rows, so whether the sum fits is
            // judged once, at the end, whatever order the rows come in.
            let mut int_sum = 0i128;
            let mut float_sum = 0.0f64;
            let mut is_float = false;
            for value in &values {
                match value {
                    Value::Int(n) => int_sum += i128::from(*n),
                    Value::Float(x) => {
                        is_float = true;
                        float_sum += x;
                    }
                    other => {
                        return Err(ExecError::Type {
                            message: format!("sum() needs numbers, got {}", other.type_name()),
                            span: *span,
                        });
                    }
                }
            }
            if is_float {
                Ok(Value::Float(float_sum + int_sum as f64))
            } else {
                i64::try_from(int_sum)
                    .map(Value::Int)
                    .map_err(|_| ExecError::Overflow { span: *span })
            }
        }
        "avg" => {
            if values.is_empty() {
                return Ok(Value::Null);
            }
            let mut total = 0.0f64;
            for value in &values {
                match value {
                    Value::Int(n) => total += *n as f64,
                    Value::Float(x) => total += x,
                    other => {
                        return Err(ExecError::Type {
                            message: format!("avg() needs numbers, got {}", other.type_name()),
                            span: *span,
                        });
                    }
                }
            }
            Ok(Value::Float(total / values.len() as f64))
        }
        "min" => Ok(values
            .into_iter()
            .min_by(|a, b| a.global_cmp(b))
            .unwrap_or(Value::Null)),
        "max" => Ok(values
            .into_iter()
            .max_by(|a, b| a.global_cmp(b))
            .unwrap_or(Value::Null)),
        other => Err(ExecError::Unsupported {
            feature: "aggregate",
            span: *span,
        })
        .inspect_err(|_e| {
            let _ = other;
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Direction;
    use crate::exec::eval::row_copies::COUNT as COPIES;
    use crate::exec::source::{EmptyGraph, MemoryGraph};
    use std::time::Duration;

    fn run(
        cypher: &str,
        graph: &dyn GraphSource,
        limits: QueryLimits,
    ) -> Result<QueryResult, ExecError> {
        let ast = crate::parser::parse(cypher).expect("parses");
        let catalogue = crate::bind::Catalogue::empty();
        let mode = crate::bind::BindMode::Lenient;
        let query = crate::bind::bind(cypher, &ast, &catalogue, mode).expect("binds");
        execute_with_limits(&query, graph, &BTreeMap::new(), &limits)
    }

    /// An edge that does not match is charged one unit, so it must not cost a
    /// copy of the row, whatever the row holds.
    #[test]
    fn an_edge_that_does_not_match_copies_no_row() {
        let mut graph = MemoryGraph::new();
        let hub = graph.add_node(["H"], BTreeMap::new());
        let n = 500;
        for i in 0..n {
            let leaf = graph.add_node(["L"], BTreeMap::from([("i".to_owned(), Value::Int(i))]));
            graph.add_rel(&hub, "R", &leaf, BTreeMap::new());
        }
        for (first, second) in [
            ("MATCH (:H)-[r]->(:L {i: 0}) WITH r", "(:H)-[r]->(x)"),
            ("MATCH (l:L {i: 0}) WITH l", "(:H)-->(l)"),
        ] {
            let before = COPIES.with(|count| count.get());
            let cypher = format!("{first} MATCH {second} RETURN count(*)");
            let result = run(&cypher, &graph, QueryLimits::default()).expect("runs");
            assert!(matches!(result.rows[0][..], [Value::Int(1)]), "{cypher}");
            let copies = COPIES.with(|count| count.get()) - before;
            // The first pattern of the second case starts from every leaf.
            assert!(copies < 40, "{cypher}: {copies} copies");
        }
    }

    /// Variables that went out of scope are gone from the rows, so a clause
    /// costs the same however many went before it.
    #[test]
    fn a_projection_copies_no_dropped_variable() {
        use crate::exec::eval::row_copies::VALUES;
        let copied = |with: &str, clauses: usize| {
            let cypher = format!(
                "UNWIND range(1, 20) AS x {}RETURN count(*)",
                with.repeat(clauses)
            );
            let before = VALUES.with(|count| count.get());
            run(&cypher, &EmptyGraph, QueryLimits::default()).expect("runs");
            VALUES.with(|count| count.get()) - before
        };
        for with in [
            "WITH x + 1 AS x ",
            "WITH x + 1 AS x WHERE x > 0 ",
            "WITH x + 1 AS x ORDER BY x ",
            "WITH DISTINCT x + 1 AS x WHERE x > 0 ",
            "WITH x + 1 AS x, count(*) AS c ",
            "WITH x + 1 AS x, count(*) AS c ORDER BY x ",
        ] {
            let (ten, twenty, forty) = (copied(with, 10), copied(with, 20), copied(with, 40));
            assert_eq!(forty - twenty, 2 * (twenty - ten), "{with}");
        }
    }

    /// A graph whose reads take a while and find nothing.
    struct Slow(Duration);

    impl GraphSource for Slow {
        fn all_nodes(&self) -> Vec<NodeValue> {
            std::thread::sleep(self.0);
            Vec::new()
        }

        fn expand(&self, _: &EntityId, _: Direction, _: &[String]) -> Vec<(RelValue, NodeValue)> {
            Vec::new()
        }

        fn node(&self, _: &EntityId) -> Option<NodeValue> {
            None
        }
    }

    /// Nothing follows the last clause to read the clock for it.
    #[test]
    fn the_end_of_a_query_reads_the_clock() {
        let limits = |ms| QueryLimits::default().with_wall_clock(Some(Duration::from_millis(ms)));
        let graph = Slow(Duration::from_millis(400));
        let cypher = "RETURN size([(a)-->() | 1])";
        assert!(matches!(
            run(cypher, &graph, limits(200)),
            Err(ExecError::ResourceExceeded {
                limit: ResourceLimit::WallClock,
                ..
            })
        ));
        assert!(run(cypher, &graph, limits(600_000)).is_ok());
    }

    /// Each assignment copies the entity, so each one reads the clock.
    #[test]
    fn every_assignment_reads_the_clock() {
        let span = crate::span::Span::default();
        let empty = EmptyGraph;
        let mut graph = MutableGraph::new(&empty);
        let mut row = Row::default();
        row.set(
            VarId(0),
            Value::Node(graph.create_node(vec!["N".into()], BTreeMap::new())),
        );
        let limits = QueryLimits::default().with_wall_clock(Some(Duration::ZERO));
        let governor = Governor::new(limits);
        let set = BoundSetItem::Property {
            target: VarId(0),
            key: "a".into(),
            value: BoundExpr::Variable { id: VarId(0), span },
            span,
        };
        let remove = BoundRemoveItem::Property {
            target: VarId(0),
            key: "a".into(),
            span,
        };
        let rows = || vec![row.clone()];
        let stopped = set_clause(rows(), &[set], &mut graph, &BTreeMap::new(), &governor);
        assert!(stopped.is_err());
        let stopped = remove_clause(rows(), &[remove], &mut graph, &governor);
        assert!(stopped.is_err());
        assert_eq!(graph.summary().properties_set, 0);
    }
}
