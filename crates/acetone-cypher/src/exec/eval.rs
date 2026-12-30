//! Expression evaluation over the bound IR with openCypher null
//! semantics, TCK-verified. Aggregate sub-expressions are computed by the
//! Aggregate operator; here they read from a map keyed by the aggregate
//! node's identity, so traversal order is deliberately not load-bearing.

use std::collections::{BTreeMap, HashMap};
use std::ops::ControlFlow;

use crate::ast::QuantifierKind;
use crate::ast::{BinaryOp, Literal, UnaryOp};
use crate::bind::bound::{BoundExpr, BoundPathPattern, FunctionDef, VarId};
use crate::exec::anchor::{Step, Walk, node_at};
use crate::exec::run::{node_satisfies, properties_satisfy};
use crate::exec::source::GraphSource;
use crate::exec::value::{self, EntityId, MAX_VALUE_DEPTH, NodeValue, Ternary, Value};
use crate::exec::write::MutableGraph;
use crate::span::Span;

use acetone_model::display::{format_edge_key, format_node_key};
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ExecError {
    #[error("type error: {message}")]
    Type { message: String, span: Span },

    #[error("integer overflow")]
    Overflow { span: Span },

    #[error("division by zero")]
    DivisionByZero { span: Span },

    #[error("missing parameter '{name}'")]
    MissingParameter { name: String, span: Span },

    #[error("{feature} is not implemented yet")]
    Unsupported { feature: &'static str, span: Span },

    #[error("invalid argument: {message}")]
    InvalidArgument { message: String, span: Span },

    /// A write to, or a read from, a node or relationship that an earlier
    /// clause of the query deleted.
    #[error(
        "this {entity} was deleted earlier in the query: take what you need from it with WITH \
         before the DELETE"
    )]
    DeletedEntity { entity: &'static str, span: Span },

    /// A `MERGE` would create an element with a null property, which it could
    /// never find again: a null equals nothing.
    #[error(
        "MERGE cannot look for a null, and property {property:?} is null: leave it out of the \
         pattern, and give it a value with ON CREATE SET if it may have one"
    )]
    MergeOnNull { property: String, span: Span },

    /// A write to a node or relationship that the query read from another
    /// version, and that the graph being written to does not have.
    #[error(
        "{entity} is not in the graph being written to: the query read it from another version. \
         To bring it back, CREATE it again"
    )]
    AbsentEntity { entity: String, span: Span },

    #[error("query exceeded the {limit} resource limit")]
    ResourceExceeded { limit: ResourceLimit, span: Span },
}

/// Which governed resource a query exhausted (see [`crate::exec::governor`]).
/// Carried by [`ExecError::ResourceExceeded`] so a caller can tell *which*
/// cap tripped without string-matching the message.
///
/// **Non-exhaustive from 0.4**, for the same reason as [`QueryLimits`]: this
/// enum grows a variant whenever the governor grows a cap (`ScannedCandidates`
/// arrived with ADR-0064), and each addition used to break every downstream
/// exhaustive `match`. Carry a wildcard arm.
///
/// [`QueryLimits`]: crate::exec::QueryLimits
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResourceLimit {
    /// The canonical deterministic work-unit odometer.
    WorkUnits,
    /// The number of rows a query returns.
    ResultRows,
    /// Cumulative variable-length / expansion hops.
    ExpansionSteps,
    /// Cumulative anchor candidates examined by scans (PR #219 review).
    ScannedCandidates,
    /// The length of a single list/collection.
    CollectionLen,
    /// The estimated memory the query's rows and values hold (ADR-0087).
    MemoryBytes,
    /// The optional wall-clock backstop.
    WallClock,
    /// The container nesting depth of a single constructed value
    /// (`MAX_VALUE_DEPTH` in `exec::value` — a fixed structural cap that
    /// keeps recursive value walks stack-safe, not a
    /// [`crate::exec::governor::QueryLimits`] field).
    ValueDepth,
}

impl std::fmt::Display for ResourceLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            ResourceLimit::WorkUnits => "work-unit",
            ResourceLimit::ResultRows => "result-row",
            ResourceLimit::ExpansionSteps => "expansion-step",
            ResourceLimit::ScannedCandidates => "scanned-candidate",
            ResourceLimit::CollectionLen => "collection-size",
            ResourceLimit::MemoryBytes => "memory",
            ResourceLimit::WallClock => "wall-clock",
            ResourceLimit::ValueDepth => "value-nesting-depth",
        };
        f.write_str(name)
    }
}

impl ExecError {
    /// The source span this error points at. Every execution error carries a
    /// span so it can be located in the query the same way parse and bind
    /// errors are.
    pub fn span(&self) -> Span {
        match self {
            ExecError::Type { span, .. }
            | ExecError::Overflow { span }
            | ExecError::DivisionByZero { span }
            | ExecError::MissingParameter { span, .. }
            | ExecError::Unsupported { span, .. }
            | ExecError::InvalidArgument { span, .. }
            | ExecError::DeletedEntity { span, .. }
            | ExecError::MergeOnNull { span, .. }
            | ExecError::AbsentEntity { span, .. }
            | ExecError::ResourceExceeded { span, .. } => *span,
        }
    }

    /// Render the error with 1-based line/column against the source it came
    /// from, matching [`crate::error::ParseError::render`] and
    /// [`crate::bind::BindError::render`] so every layer locates errors the
    /// same way.
    pub fn render(&self, source: &str) -> String {
        let (line, col) = self.span().line_col(source);
        format!("line {line}, column {col}: {self}")
    }
}

/// One result row: values indexed by VarId.
#[derive(Debug, Default)]
pub struct Row {
    slots: BTreeMap<u32, Value>,
    /// Estimated heap bytes of the values, kept as they change.
    values_bytes: u64,
}

/// How many rows this thread has copied, and how many values they held, for
/// tests of what a loop copies.
#[cfg(test)]
pub(crate) mod row_copies {
    thread_local! {
        pub(crate) static COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        pub(crate) static VALUES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }
}

impl Clone for Row {
    fn clone(&self) -> Row {
        #[cfg(test)]
        {
            row_copies::COUNT.with(|count| count.set(count.get() + 1));
            row_copies::VALUES.with(|count| count.set(count.get() + self.slots.len() as u64));
        }
        Row {
            slots: self.slots.clone(),
            values_bytes: self.values_bytes,
        }
    }
}

impl Row {
    pub fn get(&self, var: VarId) -> Value {
        self.slots.get(&var.0).cloned().unwrap_or(Value::Null)
    }

    /// As [`Self::get`], without copying the value.
    pub(crate) fn get_ref(&self, var: VarId) -> &Value {
        self.slots.get(&var.0).unwrap_or(&Value::Null)
    }

    /// Estimated bytes this row holds (ADR-0087). Constant time.
    pub(crate) fn held_bytes(&self) -> u64 {
        value::map_bytes(self.slots.len(), 8).saturating_add(self.values_bytes)
    }

    /// Distinguishes a variable bound to null (matches nothing in a
    /// pattern) from one not bound at all (a fresh pattern variable).
    pub fn contains(&self, var: VarId) -> bool {
        self.slots.contains_key(&var.0)
    }

    pub fn set(&mut self, var: VarId, value: Value) {
        self.values_bytes = self.values_bytes.saturating_add(value.heap_bytes());
        if let Some(old) = self.slots.insert(var.0, value) {
            self.values_bytes = self.values_bytes.saturating_sub(old.heap_bytes());
        }
    }

    /// Unbind every variable but `vars`.
    pub(crate) fn keep_only(&mut self, vars: impl Iterator<Item = VarId>) {
        let mut old = std::mem::take(self);
        for var in vars {
            if let Some(value) = old.slots.remove(&var.0) {
                self.set(var, value);
            }
        }
    }

    /// Apply `f` to every bound value in place — used after a write clause
    /// to re-resolve entity values (nodes/relationships) from the graph
    /// overlay so aliases and downstream clauses observe the update.
    pub fn update_all(&mut self, mut f: impl FnMut(&mut Value)) {
        for value in self.slots.values_mut() {
            f(value);
        }
        self.values_bytes = self.slots.values().map(Value::heap_bytes).sum();
    }

    /// Put `updated`, just written to through `target`, in place of every copy
    /// of it in the row, whichever variable or path holds it, but for copies
    /// from an older version. Values that do not hold it cost no more than a
    /// look at their ids.
    pub(crate) fn rebind(&mut self, target: VarId, updated: &Value) {
        for (var, value) in &mut self.slots {
            if *var != target.0 && !holds(value, updated) {
                continue;
            }
            let before = value.heap_bytes();
            match (&mut *value, updated) {
                (Value::Path(path), Value::Node(new)) => {
                    for node in path.nodes.iter_mut().filter(|n| is_now(&n.id, &new.id)) {
                        *node = new.clone();
                    }
                }
                (Value::Path(path), Value::Relationship(new)) => {
                    for rel in path.rels.iter_mut().filter(|r| is_now(&r.id, &new.id)) {
                        *rel = new.clone();
                    }
                }
                (value, _) => *value = updated.clone(),
            }
            self.values_bytes = self
                .values_bytes
                .saturating_add(value.heap_bytes())
                .saturating_sub(before);
        }
    }
}

/// Whether `value` is the node or relationship `entity` as it is now, or a
/// path through it.
fn holds(value: &Value, entity: &Value) -> bool {
    match (value, entity) {
        (Value::Node(a), Value::Node(b)) => is_now(&a.id, &b.id),
        (Value::Relationship(a), Value::Relationship(b)) => is_now(&a.id, &b.id),
        (Value::Path(path), Value::Node(b)) => path.nodes.iter().any(|n| is_now(&n.id, &b.id)),
        (Value::Path(path), Value::Relationship(b)) => {
            path.rels.iter().any(|r| is_now(&r.id, &b.id))
        }
        _ => false,
    }
}

/// Whether `held`, the id of a value in a row, is `id` and not from an older
/// version.
fn is_now(held: &EntityId, id: &EntityId) -> bool {
    held == id && !held.is_older()
}

/// An expansion-probe cache key: which node, walked which way, under which
/// relationship types.
type ExpandKey = (
    crate::exec::value::EntityId,
    crate::ast::Direction,
    Vec<String>,
);
/// One shared expansion result: (relationship, neighbour) pairs.
pub(crate) type ExpandEntry = std::rc::Rc<Vec<(crate::exec::value::RelValue, NodeValue)>>;

/// Upper bound on the TOTAL (relationship, neighbour) tuples the expansion
/// memo may retain per context. The memo is not bounded by the expansion
/// budget — a probe that returns early charges one hop but caches the whole
/// adjacency — so without this cap a wide graph could turn a typed refusal
/// into an OOM (PR #239 review major 3). Past the cap, probes still run and
/// still charge; their results just stop being retained, degrading to the
/// pre-memo cost profile rather than growing memory. A deterministic
/// constant, so cacheability — and therefore timing, but never charges or
/// results — is reproducible.
const EXPAND_MEMO_TUPLE_CAP: usize = 1_000_000;

/// Retention cap for the label-scan memo, in nodes (Phase 10 security
/// review MAJOR 1) — same shape and rationale as
/// [`EXPAND_MEMO_TUPLE_CAP`]: past the cap, scans still run and charge;
/// their results just stop being retained.
const SCAN_MEMO_NODE_CAP: usize = 1_000_000;

/// The most estimated bytes the two memos of one context may keep between
/// them. Entities vary in size, so the counts above do not bound memory.
const MEMO_BYTE_CAP: u64 = 512 << 20;

/// Whether a probe result of `len` tuples may be retained when `retained`
/// tuples are already held. Extracted so the boundary is unit-testable —
/// the cap is the mitigation for unbounded memo retention (PR #239 review
/// major 3), and nothing else exercises the branch on small fixtures.
fn retention_fits(retained: usize, len: usize) -> bool {
    retained.saturating_add(len) <= EXPAND_MEMO_TUPLE_CAP
}

/// As [`retention_fits`], for the label-scan memo's node cap.
fn retention_fits_scan(retained: usize, len: usize) -> bool {
    retained.saturating_add(len) <= SCAN_MEMO_NODE_CAP
}

/// Memoises full label-scan materialisations for the lifetime of one
/// evaluation context (acetone-7qw.6). A fresh (unbound) anchor in expression
/// position — a pattern comprehension or pattern predicate — is evaluated
/// once per row, and each evaluation used to re-materialise the whole
/// candidate node set from the source (30–47 µs per node over the
/// store-backed source), which is how the deterministic scan budget came to
/// be reached through minutes of real work (Phase 9 security review;
/// acetone-7qw.7, ADR-0069).
///
/// Correctness comes from context lifetime, not an invalidation protocol:
/// the cache is held by [`EvalCtx`], which borrows the graph source, so any
/// mutation of a write overlay requires the context — and its hold on the
/// cache — to be gone. (Since the grouped-projection fix the cache sits
/// behind `Rc`; the guarantee therefore also rests on the crate-internal
/// discipline documented on [`EvalCtx::scans`]: derived contexts may share
/// it only over the same graph, within the parent's borrow.) Governor
/// charges are deliberately **not** affected: a cache hit
/// charges exactly what a miss charges, so limits trip at the same point,
/// just cheaply.
///
/// Only plain label scans and expansion probes are cached. Seek results
/// (key/index/range) are pin-dependent and already cheap; pinned anchors are
/// lookups, not scans.
#[derive(Default)]
pub(crate) struct ScanCache {
    by_labels: std::cell::RefCell<HashMap<Vec<String>, std::rc::Rc<Vec<NodeValue>>>>,
    /// Total nodes retained in `by_labels`, against
    /// [`SCAN_MEMO_NODE_CAP`] — the label memo's counterpart of
    /// `expand_tuples` (Phase 10 security review MAJOR 1: without a cap,
    /// distinct label keys each retain a full materialisation for one
    /// scan charge apiece — 2.4 GB measured from a 2.5 KB query).
    label_nodes: std::cell::Cell<usize>,
    /// Expansion probes, keyed by (node, direction, types). Measurement
    /// showed these — not the anchor materialisation — dominate the shipped
    /// path: every anchor candidate costs one `expand()` store read per
    /// evaluation, and an edge-less anchor charges no hops, so the work was
    /// both unmemoised and invisible to the expansion budget (ADR-0069).
    expands: std::cell::RefCell<HashMap<ExpandKey, ExpandEntry>>,
    /// Total tuples retained in `expands`, against [`EXPAND_MEMO_TUPLE_CAP`].
    expand_tuples: std::cell::Cell<usize>,
    /// Estimated bytes kept in both memos, against [`MEMO_BYTE_CAP`].
    bytes: std::cell::Cell<u64>,
}

impl ScanCache {
    /// Whether an entry of `bytes` fits the byte cap; counts it if it does.
    fn admit(&self, bytes: u64, governor: &super::governor::Governor) -> bool {
        let total = self.bytes.get().saturating_add(bytes);
        let fits = total <= governor.memo_cap(MEMO_BYTE_CAP);
        if fits {
            self.bytes.set(total);
        }
        fits
    }

    /// The nodes carrying `labels`, materialised from `graph` on first use
    /// and shared thereafter.
    pub(crate) fn nodes_by_labels(
        &self,
        graph: &dyn GraphSource,
        labels: &[String],
        governor: &super::governor::Governor,
    ) -> std::rc::Rc<Vec<NodeValue>> {
        // Normalised key: `:L:L` and `:L` denote the same candidate set,
        // and the raw vector let repeated tokens mint distinct keys each
        // retaining a full copy (security review MAJOR 1). Sorting also
        // makes `:A:B` and `:B:A` share one entry.
        let mut key: Vec<String> = labels.to_vec();
        key.sort();
        key.dedup();
        if let Some(hit) = self.by_labels.borrow().get(&key) {
            return std::rc::Rc::clone(hit);
        }
        let nodes = std::rc::Rc::new(graph.nodes_by_labels(labels));
        self.keep_scan(key, &nodes, governor);
        nodes
    }

    fn keep_scan(
        &self,
        key: Vec<String>,
        nodes: &std::rc::Rc<Vec<NodeValue>>,
        governor: &super::governor::Governor,
    ) {
        if retention_fits_scan(self.label_nodes.get(), nodes.len())
            && self.admit(nodes.iter().map(NodeValue::held_bytes).sum(), governor)
        {
            self.label_nodes.set(self.label_nodes.get() + nodes.len());
            self.by_labels
                .borrow_mut()
                .insert(key, std::rc::Rc::clone(nodes));
        }
    }

    /// As [`Self::nodes_by_labels`], but each node goes to `f` as it is read,
    /// and nothing past the one where `f` stops is read. A scan that gets to
    /// the end is kept like any other.
    pub(crate) fn visit_by_labels(
        &self,
        graph: &dyn GraphSource,
        labels: &[String],
        governor: &super::governor::Governor,
        f: &mut dyn FnMut(&NodeValue) -> Result<ControlFlow<()>, ExecError>,
    ) -> Result<ControlFlow<()>, ExecError> {
        let mut key: Vec<String> = labels.to_vec();
        key.sort();
        key.dedup();
        let hit = self.by_labels.borrow().get(&key).cloned();
        if let Some(nodes) = hit {
            return super::run::each(&nodes, f);
        }
        let mut read = Vec::new();
        let mut fits = true;
        let mut end = Ok(ControlFlow::Continue(()));
        graph.visit_nodes(labels, &mut |node| {
            end = f(&node);
            if !matches!(end, Ok(ControlFlow::Continue(()))) {
                return ControlFlow::Break(());
            }
            fits = fits && retention_fits_scan(self.label_nodes.get(), read.len() + 1);
            if fits {
                read.push(node);
            } else {
                read = Vec::new();
            }
            ControlFlow::Continue(())
        });
        if fits && matches!(end, Ok(ControlFlow::Continue(()))) {
            self.keep_scan(key, &std::rc::Rc::new(read), governor);
        }
        end
    }

    /// The expansion of `node` in `direction` under `types`, probed against
    /// `graph` on first use and shared thereafter.
    pub(crate) fn expand(
        &self,
        graph: &dyn GraphSource,
        node: &crate::exec::value::EntityId,
        direction: crate::ast::Direction,
        types: &[String],
        governor: &super::governor::Governor,
    ) -> ExpandEntry {
        let key = (node.clone(), direction, types.to_vec());
        if let Some(hit) = self.expands.borrow().get(&key) {
            return std::rc::Rc::clone(hit);
        }
        let result = std::rc::Rc::new(graph.expand(node, direction, types));
        // Retention is capped (never the probe itself, and never its
        // charges): past the cap the result is returned uncached.
        let retained = self.expand_tuples.get();
        if retention_fits(retained, result.len())
            && self.admit(
                result
                    .iter()
                    .map(|(rel, node)| rel.held_bytes() + node.held_bytes())
                    .sum(),
                governor,
            )
        {
            self.expand_tuples.set(retained + result.len());
            self.expands
                .borrow_mut()
                .insert(key, std::rc::Rc::clone(&result));
        }
        result
    }
}

pub struct EvalCtx<'a> {
    pub graph: &'a dyn GraphSource,
    pub parameters: &'a BTreeMap<String, Value>,
    /// The per-query resource budget. Shared by reference (interior-mutable
    /// counters) because `EvalCtx` is rebuilt per clause but the budget spans
    /// the whole query — see [`crate::exec::governor`].
    pub governor: &'a super::governor::Governor,
    /// Accumulated aggregate results, keyed by the identity of the
    /// `Aggregate` node in the projection's expression tree. Identity
    /// (not traversal order) is what makes evaluation robust to
    /// branches `eval` skips — an untaken CASE arm simply never looks
    /// its aggregate up, where a sequential cursor would desync and
    /// hand a downstream aggregate the skipped one's value
    /// (acetone-2ck.8).
    pub aggregates: Option<&'a HashMap<usize, Value>>,
    /// Per-clause label-scan/expansion memo (acetone-7qw.6), behind `Rc` so a
    /// derived context (the grouped-projection inner context) SHARES its
    /// parent's memo rather than starting cold — a per-group cold cache was
    /// the residual 700-second pathology (PR #239 review blocker 1).
    ///
    /// **Invariant (crate-internal discipline, not compiler-enforced now
    /// that the cache is behind `Rc`)**: clone this ONLY into a derived
    /// context over the SAME graph, within the parent context's borrow. A
    /// clone into a context over a different source, or one outliving the
    /// parent's graph borrow, would compile and serve stale scans. Private:
    /// external callers construct contexts through [`EvalCtx::new`], which
    /// starts it empty.
    pub(crate) scans: std::rc::Rc<ScanCache>,
    /// The query's pending changes, which say what it has deleted.
    pub(crate) pending: Option<&'a MutableGraph<'a>>,
}

impl<'a> EvalCtx<'a> {
    pub fn new(
        graph: &'a dyn GraphSource,
        parameters: &'a BTreeMap<String, Value>,
        governor: &'a super::governor::Governor,
    ) -> Self {
        EvalCtx {
            graph,
            parameters,
            governor,
            aggregates: None,
            scans: std::rc::Rc::new(ScanCache::default()),
            pending: None,
        }
    }

    /// A context over the graph as the query has changed it so far. Reading
    /// what the query has deleted is then an error.
    pub(crate) fn over(
        graph: &'a MutableGraph<'a>,
        parameters: &'a BTreeMap<String, Value>,
        governor: &'a super::governor::Governor,
    ) -> Self {
        EvalCtx {
            pending: Some(graph),
            ..EvalCtx::new(graph, parameters, governor)
        }
    }

    /// Whether `value` is a node or relationship that the query has deleted.
    /// Deleting one now does not delete it in an older version.
    fn is_deleted(&self, value: &Value) -> bool {
        let older = match value {
            Value::Node(node) => node.id.is_older(),
            Value::Relationship(rel) => rel.id.is_older(),
            _ => return false,
        };
        !older && self.pending.is_some_and(|graph| graph.is_deleted(value))
    }

    /// Refuse to read `value` if it is a node or relationship that the query
    /// has deleted.
    pub(crate) fn check_live(&self, value: &Value, span: Span) -> Result<(), ExecError> {
        if self.is_deleted(value) {
            return Err(deleted(value, span));
        }
        Ok(())
    }

    /// Refuse to give the node at the end of a relationship if the query has
    /// deleted that node. In a `MATCH … AT` it is the older version's.
    fn check_end(&self, id: &EntityId, span: Span) -> Result<(), ExecError> {
        if self.pending.is_some_and(|graph| graph.is_deleted_node(id))
            && self.graph.node(id).is_none()
        {
            return Err(ExecError::DeletedEntity {
                entity: "node",
                span,
            });
        }
        Ok(())
    }
}

/// The error for touching `value`, which the query has deleted.
pub(crate) fn deleted(value: &Value, span: Span) -> ExecError {
    ExecError::DeletedEntity {
        entity: match value {
            Value::Relationship(_) => "relationship",
            _ => "node",
        },
        span,
    }
}

/// The error for writing to `value`, which the graph being written to does not
/// have.
pub(crate) fn absent(value: &Value, span: Span) -> ExecError {
    let entity = match value {
        Value::Node(node) => NodeKey::decode(node.id.bytes()).map_or_else(
            |_| "this node".to_owned(),
            |key| format!("node {}", format_node_key(&key)),
        ),
        Value::Relationship(rel) => EdgeKey::decode_fwd(rel.id.bytes()).map_or_else(
            |_| "this relationship".to_owned(),
            |key| format!("relationship {}", format_edge_key(&key)),
        ),
        _ => "this value".to_owned(),
    };
    ExecError::AbsentEntity { entity, span }
}

/// The identity of an expression node within its (owned, un-moved)
/// bound tree — the address is stable between aggregate collection and
/// evaluation of the same projection item, and distinct even for
/// syntactically identical aggregates (`min(x) + min(x)`).
pub(crate) fn expr_identity(expr: &BoundExpr) -> usize {
    expr as *const BoundExpr as usize
}

/// Evaluate `expr`. Everything built on the way, the result included, counts
/// towards the memory limit until this returns; a caller that keeps the
/// result counts it where it puts it (ADR-0087).
pub fn eval(expr: &BoundExpr, row: &Row, ctx: &EvalCtx) -> Result<Value, ExecError> {
    let mark = ctx.governor.held();
    let value = eval_held(expr, row, ctx)?;
    ctx.governor.settle(mark, 0)?;
    Ok(value)
}

/// As [`eval`], but the result still counts when this returns. An expression
/// evaluates its operands with this, so all that are alive together count
/// together; its own call then replaces them with its result.
pub(crate) fn eval_held(expr: &BoundExpr, row: &Row, ctx: &EvalCtx) -> Result<Value, ExecError> {
    let mark = ctx.governor.held();
    let value = eval_node(expr, row, ctx)?;
    ctx.governor.settle(mark, value.held_bytes())?;
    Ok(value)
}

/// Evaluate one node. Operators can be chained [`MAX_AST_DEPTH`] deep, and in
/// a debug build a function's stack frame has room for every arm of its
/// `match` at once. So each kind of node that has operands has a function of
/// its own, and this one stays small.
///
/// [`MAX_AST_DEPTH`]: crate::parser::MAX_AST_DEPTH
fn eval_node(expr: &BoundExpr, row: &Row, ctx: &EvalCtx) -> Result<Value, ExecError> {
    match expr {
        BoundExpr::Literal { value, .. } => Ok(literal(value)),
        BoundExpr::Parameter { name, span } => parameter(name, *span, ctx),
        BoundExpr::Variable { id, .. } => Ok(row.get(*id)),
        BoundExpr::Property { base, key, span } => eval_property(base, key, *span, row, ctx),
        BoundExpr::Unary { op, operand, span } => eval_unary(*op, operand, *span, row, ctx),
        BoundExpr::Binary { op, lhs, rhs, span } => eval_binary(*op, lhs, rhs, *span, row, ctx),
        BoundExpr::IsNull {
            operand, negated, ..
        } => eval_is_null(operand, *negated, row, ctx),
        BoundExpr::HasLabels {
            subject,
            labels,
            span,
        } => eval_has_labels(subject, labels, *span, row, ctx),
        BoundExpr::Function { def, args, span } => eval_function(def, args, *span, row, ctx),
        BoundExpr::Aggregate { span, .. } => aggregate(expr, *span, ctx),
        BoundExpr::Case {
            operand,
            whens,
            else_expr,
            ..
        } => eval_case(operand.as_deref(), whens, else_expr.as_deref(), row, ctx),
        BoundExpr::ListLiteral { items, span } => eval_list(items, *span, row, ctx),
        BoundExpr::ListComprehension {
            variable,
            list,
            where_clause,
            map,
            span,
        } => eval_list_comprehension(
            *variable,
            list,
            where_clause.as_deref(),
            map.as_deref(),
            *span,
            row,
            ctx,
        ),
        BoundExpr::Quantifier {
            kind,
            variable,
            list,
            predicate,
            span,
        } => eval_quantifier(*kind, *variable, list, predicate, *span, row, ctx),
        BoundExpr::Reduce {
            accumulator,
            init,
            variable,
            list,
            expr,
            span,
        } => eval_reduce(
            (*accumulator, init),
            (*variable, list),
            expr,
            *span,
            row,
            ctx,
        ),
        BoundExpr::MapLiteral { entries, span } => eval_map(entries, *span, row, ctx),
        BoundExpr::Index { base, index, span } => eval_index(base, index, *span, row, ctx),
        BoundExpr::Slice {
            base,
            from,
            to,
            span,
        } => eval_slice(base, from.as_deref(), to.as_deref(), *span, row, ctx),
        BoundExpr::PatternPredicate { pattern, span: _ } => {
            Ok(Value::Bool(pattern_exists(pattern, row, ctx)?))
        }
        BoundExpr::PatternComprehension {
            pattern,
            where_clause,
            map,
            span,
        } => eval_pattern_comprehension(pattern, where_clause.as_deref(), map, *span, row, ctx),
    }
}

fn literal(value: &Literal) -> Value {
    match value {
        Literal::Null => Value::Null,
        Literal::Boolean(b) => Value::Bool(*b),
        Literal::Integer(n) => Value::Int(*n),
        Literal::Float(x) => Value::Float(*x),
        Literal::String(s) => Value::String(s.clone()),
    }
}

fn parameter(name: &str, span: Span, ctx: &EvalCtx) -> Result<Value, ExecError> {
    ctx.parameters
        .get(name)
        .cloned()
        .ok_or_else(|| ExecError::MissingParameter {
            name: name.to_owned(),
            span,
        })
}

fn eval_is_null(
    operand: &BoundExpr,
    negated: bool,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    let value = eval_held(operand, row, ctx)?;
    Ok(Value::Bool(value.is_null() != negated))
}

/// The result accumulated for the aggregate `expr`.
fn aggregate(expr: &BoundExpr, span: Span, ctx: &EvalCtx) -> Result<Value, ExecError> {
    let Some(slots) = &ctx.aggregates else {
        return Err(ExecError::Unsupported {
            feature: "aggregate outside projection",
            span,
        });
    };
    slots
        .get(&expr_identity(expr))
        .cloned()
        .ok_or(ExecError::Unsupported {
            feature: "aggregate slot mismatch",
            span,
        })
}

fn eval_property(
    base: &BoundExpr,
    key: &str,
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    // Reading one property of a variable need not copy the whole value.
    if let BoundExpr::Variable { id, .. } = base {
        let base = row.get_ref(*id);
        ctx.check_live(base, span)?;
        return property_access(base, key, span);
    }
    let base = eval_held(base, row, ctx)?;
    ctx.check_live(&base, span)?;
    property_access(&base, key, span)
}

fn eval_unary(
    op: UnaryOp,
    operand: &BoundExpr,
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    // A read carrier decays to its string rendering the moment an
    // operator consumes it (ADR-0038): from here on it is a string.
    let value = eval_decayed(operand, row, ctx)?;
    unary(op, value, span)
}

fn eval_binary(
    op: BinaryOp,
    lhs: &BoundExpr,
    rhs: &BoundExpr,
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    if matches!(op, BinaryOp::And | BinaryOp::Or | BinaryOp::Xor) {
        return eval_logic(op, lhs, rhs, span, row, ctx);
    }
    // Everything but AND, OR and XOR evaluates strictly. Both operands decay
    // a read carrier to its string rendering before any comparison,
    // arithmetic, `+`, `IN` or `STARTS WITH`/`CONTAINS` (ADR-0038).
    let a = eval_decayed(lhs, row, ctx)?;
    let b = eval_decayed(rhs, row, ctx)?;
    binary(op, a, b, span, ctx.governor)
}

/// AND/OR/XOR work on ternary truth values, and AND and OR stop at a left side
/// that decides them.
fn eval_logic(
    op: BinaryOp,
    lhs: &BoundExpr,
    rhs: &BoundExpr,
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    let a = eval_truth(lhs, span, row, ctx)?;
    let decided = matches!(
        (op, a),
        (BinaryOp::And, Some(false)) | (BinaryOp::Or, Some(true))
    );
    // A right side that can never be a boolean is a mistake
    // in the query, so it is still reported.
    if decided && !is_never_boolean(rhs) {
        return Ok(ternary_to_value(a));
    }
    let b = eval_truth(rhs, span, row, ctx)?;
    Ok(ternary_to_value(logic(op, a, b)))
}

fn eval_truth(
    expr: &BoundExpr,
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Ternary, ExecError> {
    truth(&eval_held(expr, row, ctx)?, span)
}

/// As [`eval_held`], with a read carrier decayed to its string rendering.
fn eval_decayed(expr: &BoundExpr, row: &Row, ctx: &EvalCtx) -> Result<Value, ExecError> {
    eval_held(expr, row, ctx).map(Value::decayed)
}

fn eval_has_labels(
    subject: &BoundExpr,
    labels: &[String],
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    match eval_decayed(subject, row, ctx)? {
        Value::Null => Ok(Value::Null),
        node @ Value::Node(_) if ctx.is_deleted(&node) => Err(deleted(&node, span)),
        Value::Node(node) => Ok(Value::Bool(
            labels.iter().all(|label| node.labels.contains(label)),
        )),
        // A relationship's "labels" are its single type, which it keeps when
        // it is deleted, as type() does.
        Value::Relationship(rel) => Ok(Value::Bool(
            labels.iter().all(|label| *label == rel.rel_type),
        )),
        other => Err(ExecError::InvalidArgument {
            message: format!(
                "the label predicate needs a node or relationship, got {}",
                other.type_name()
            ),
            span,
        }),
    }
}

fn eval_function(
    def: &FunctionDef,
    args: &[BoundExpr],
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    let mut values = Vec::with_capacity(args.len());
    for arg in args {
        // A carrier passed to a function decays to its string rendering
        // (ADR-0038), so `toUpper`/`substring`/`toString`/… see the same
        // string the runtime saw before the carrier existed.
        values.push(eval_decayed(arg, row, ctx)?);
    }
    match (def.name, values.as_slice()) {
        ("properties" | "keys" | "labels", [entity]) => ctx.check_live(entity, span)?,
        ("startNode", [Value::Relationship(rel)]) => ctx.check_end(&rel.start, span)?,
        ("endNode", [Value::Relationship(rel)]) => ctx.check_end(&rel.end, span)?,
        _ => {}
    }
    crate::exec::functions::call(def.name, values, span, ctx.graph, ctx.governor)
}

fn eval_case(
    operand: Option<&BoundExpr>,
    whens: &[(BoundExpr, BoundExpr)],
    else_expr: Option<&BoundExpr>,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    match operand {
        Some(operand) => {
            let subject = eval_held(operand, row, ctx)?;
            for (candidate, result) in whens {
                let candidate = eval_held(candidate, row, ctx)?;
                if subject.eq3(&candidate) == Some(true) {
                    return eval_held(result, row, ctx);
                }
            }
        }
        None => {
            for (condition, result) in whens {
                let condition = eval_held(condition, row, ctx)?;
                if truth(&condition, result.span())? == Some(true) {
                    return eval_held(result, row, ctx);
                }
            }
        }
    }
    match else_expr {
        Some(expr) => eval_held(expr, row, ctx),
        None => Ok(Value::Null),
    }
}

fn eval_list(
    items: &[BoundExpr],
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    let mut values = Vec::with_capacity(items.len());
    for item in items {
        let value = eval_held(item, row, ctx)?;
        // The construction-time depth cap (acetone-19x): a list
        // literal inside a reduce is exactly how a shallow AST builds
        // an arbitrarily deep value.
        ensure_nestable(&value, span)?;
        values.push(value);
    }
    Ok(Value::List(values))
}

fn eval_list_comprehension(
    variable: VarId,
    list: &BoundExpr,
    where_clause: Option<&BoundExpr>,
    map: Option<&BoundExpr>,
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    let list = eval_held(list, row, ctx)?;
    let items = match list {
        Value::Null => return Ok(Value::Null),
        Value::List(items) => items,
        other => {
            return Err(ExecError::Type {
                message: format!("expected a list, got {}", other.type_name()),
                span,
            });
        }
    };
    let mut out = Vec::new();
    // The copy of the row the body sees, and in it a copy of the item.
    let mut inner = row.clone();
    ctx.governor.hold(inner.held_bytes())?;
    for item in items {
        let item_bytes = item.held_bytes();
        ctx.governor.hold(item_bytes)?;
        inner.set(variable, item.clone());
        if let Some(predicate) = where_clause
            && truth(&eval(predicate, &inner, ctx)?, span)? != Some(true)
        {
            ctx.governor.release(item_bytes);
            continue;
        }
        // Charge each produced element (linear work) against the
        // collection cap so a comprehension over a large source list is
        // bounded without over-charging quadratically.
        ctx.governor.collection_push(out.len())?;
        let value = match map {
            Some(map) => {
                let value = eval_held(map, &inner, ctx)?;
                ctx.governor.release(item_bytes);
                value
            }
            // Kept, so it stays counted.
            None => item,
        };
        // Construction-time depth cap (acetone-19x).
        ensure_nestable(&value, span)?;
        out.push(value);
    }
    Ok(Value::List(out))
}

fn eval_quantifier(
    kind: QuantifierKind,
    variable: VarId,
    list: &BoundExpr,
    predicate: &BoundExpr,
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    let list = eval_held(list, row, ctx)?;
    let items = match list {
        Value::Null => return Ok(Value::Null),
        Value::List(items) => items,
        other => {
            return Err(ExecError::Type {
                message: format!("expected a list, got {}", other.type_name()),
                span,
            });
        }
    };
    quantify(kind, variable, &items, predicate, row, ctx, span)
}

fn eval_reduce(
    (accumulator, init): (VarId, &BoundExpr),
    (variable, list): (VarId, &BoundExpr),
    expr: &BoundExpr,
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    let list = eval_held(list, row, ctx)?;
    let items = match list {
        Value::Null => return Ok(Value::Null),
        Value::List(items) => items,
        other => {
            return Err(ExecError::Type {
                message: format!("reduce expects a list, got {}", other.type_name()),
                span,
            });
        }
    };
    let mut inner = row.clone();
    ctx.governor.hold(inner.held_bytes())?;
    // `mark` leaves out the accumulator, which each step replaces.
    let mark = ctx.governor.held();
    let mut acc = eval_held(init, row, ctx)?;
    for (index, item) in items.into_iter().enumerate() {
        // Charge each fold step so a reduce over a large list is
        // CPU-accounted, not just bounded by the source list's size.
        ctx.governor.collection_push(index)?;
        inner.set(accumulator, acc);
        inner.set(variable, item);
        let before = ctx.governor.held();
        acc = eval_held(expr, &inner, ctx)?;
        ctx.governor.settle(mark, ctx.governor.held() - before)?;
    }
    Ok(acc)
}

fn eval_map(
    entries: &[(String, BoundExpr)],
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    let mut map = BTreeMap::new();
    for (key, value) in entries {
        let value = eval_held(value, row, ctx)?;
        // Construction-time depth cap (acetone-19x).
        ensure_nestable(&value, span)?;
        map.insert(key.clone(), value);
    }
    Ok(Value::Map(map))
}

fn eval_index(
    base: &BoundExpr,
    index: &BoundExpr,
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    // Decay a carrier used as a container or a map/list key (ADR-0038);
    // a carrier is a scalar, so as a base it errors exactly as its
    // string rendering would, and as a key it matches by that string.
    let base = eval_decayed(base, row, ctx)?;
    let index = eval_decayed(index, row, ctx)?;
    ctx.check_live(&base, span)?;
    index_access(base, index, span)
}

fn eval_slice(
    base: &BoundExpr,
    from: Option<&BoundExpr>,
    to: Option<&BoundExpr>,
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    // A carrier decays before slicing (ADR-0038): as a scalar base it
    // errors as its string rendering would; the bounds are integers.
    let bound = |expr: Option<&BoundExpr>| expr.map(|e| eval_decayed(e, row, ctx)).transpose();
    let base = eval_decayed(base, row, ctx)?;
    let from = bound(from)?;
    let to = bound(to)?;
    slice_access(base, from, to, span)
}

fn eval_pattern_comprehension(
    pattern: &BoundPathPattern,
    where_clause: Option<&BoundExpr>,
    map: &BoundExpr,
    span: Span,
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Value, ExecError> {
    // Enumerate matches with the full MATCH machinery (var-length,
    // path variables, relationship uniqueness within the pattern),
    // anchored on the current row's bindings.
    let state = crate::exec::run::MatchState::new(row.clone());
    ctx.governor.hold(state.held_bytes())?;
    let mut items = Vec::new();
    let filter = crate::exec::filter::Filter::at_the_end(where_clause);
    let _ = crate::exec::run::match_path(pattern, &filter, state, false, ctx, &mut |matched| {
        if filter.passes(&matched, ctx)? {
            let value = eval_held(map, &matched.row, ctx)?;
            ensure_nestable(&value, span)?;
            // Charge each collected element like other
            // comprehensions.
            ctx.governor.collection_push(items.len())?;
            items.push(value);
        }
        Ok(std::ops::ControlFlow::Continue(()))
    })?;
    Ok(Value::List(items))
}

/// Refuse to nest `value` under one more container level once its own
/// container nesting has reached [`MAX_VALUE_DEPTH`] (acetone-19x). Called at
/// every construction seam that can deepen a runtime value — list/map
/// literals, comprehension elements, the list-push arms of `+`, and
/// `collect()` — so no constructible value ever exceeds the cap, and the
/// recursive walks over values (`distinct_key`, `global_cmp`, `eq3`,
/// `format`, clone, drop glue, persist) are bounded on a default stack.
/// Seams that cannot deepen a value need no check: list concatenation and
/// slicing reuse already-capped children, and the flat builders
/// (`range`/`split`/`keys`/`labels`) produce scalars.
pub(crate) fn ensure_nestable(value: &Value, span: Span) -> Result<(), ExecError> {
    if value.nesting_exceeds(MAX_VALUE_DEPTH - 1) {
        return Err(ExecError::ResourceExceeded {
            limit: ResourceLimit::ValueDepth,
            span,
        });
    }
    Ok(())
}

/// openCypher truth: booleans as themselves, null as unknown, anything
/// else a type error.
pub fn truth(value: &Value, span: Span) -> Result<Ternary, ExecError> {
    match value {
        Value::Bool(b) => Ok(Some(*b)),
        Value::Null => Ok(None),
        other => Err(ExecError::Type {
            message: format!("expected a boolean, got {}", other.type_name()),
            span,
        }),
    }
}

/// Whether an expression is written as a value of another type.
fn is_never_boolean(expr: &BoundExpr) -> bool {
    use crate::ast::Literal;
    match expr {
        BoundExpr::Literal { value, .. } => !matches!(value, Literal::Boolean(_) | Literal::Null),
        BoundExpr::ListLiteral { .. } | BoundExpr::MapLiteral { .. } => true,
        _ => false,
    }
}

fn ternary_to_value(t: Ternary) -> Value {
    match t {
        Some(b) => Value::Bool(b),
        None => Value::Null,
    }
}

fn logic(op: BinaryOp, a: Ternary, b: Ternary) -> Ternary {
    match op {
        BinaryOp::And => match (a, b) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        },
        BinaryOp::Or => match (a, b) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        },
        BinaryOp::Xor => match (a, b) {
            (Some(a), Some(b)) => Some(a != b),
            _ => None,
        },
        _ => unreachable!("logic() called for non-logical op"),
    }
}

fn unary(op: UnaryOp, value: Value, span: Span) -> Result<Value, ExecError> {
    match op {
        UnaryOp::Not => Ok(ternary_to_value(truth(&value, span)?.map(|b| !b))),
        UnaryOp::Minus => match value {
            Value::Null => Ok(Value::Null),
            Value::Int(n) => n
                .checked_neg()
                .map(Value::Int)
                .ok_or(ExecError::Overflow { span }),
            Value::Float(x) => Ok(Value::Float(-x)),
            other => Err(ExecError::Type {
                message: format!("cannot negate {}", other.type_name()),
                span,
            }),
        },
        UnaryOp::Plus => match value {
            Value::Null | Value::Int(_) | Value::Float(_) => Ok(value),
            other => Err(ExecError::Type {
                message: format!("cannot apply unary + to {}", other.type_name()),
                span,
            }),
        },
    }
}

fn binary(
    op: BinaryOp,
    a: Value,
    b: Value,
    span: Span,
    governor: &super::governor::Governor,
) -> Result<Value, ExecError> {
    use BinaryOp::*;
    match op {
        Eq => Ok(ternary_to_value(a.eq3(&b))),
        Ne => Ok(ternary_to_value(a.eq3(&b).map(|x| !x))),
        // NaN compared with any number is false, not null (TCK
        // Comparison2 [5]); cross-type and null comparisons stay null.
        Lt | Le | Gt | Ge if nan_comparison(&a, &b) => Ok(Value::Bool(false)),
        Lt => Ok(ternary_to_value(
            a.cmp3(&b).map(|o| o == std::cmp::Ordering::Less),
        )),
        Le => Ok(ternary_to_value(
            a.cmp3(&b).map(|o| o != std::cmp::Ordering::Greater),
        )),
        Gt => Ok(ternary_to_value(
            a.cmp3(&b).map(|o| o == std::cmp::Ordering::Greater),
        )),
        Ge => Ok(ternary_to_value(
            a.cmp3(&b).map(|o| o != std::cmp::Ordering::Less),
        )),
        Add => add(a, b, span, governor),
        Sub => arith(a, b, span, i64::checked_sub, |x, y| x - y),
        Mul => arith(a, b, span, i64::checked_mul, |x, y| x * y),
        Div => divide(a, b, span),
        Mod => modulo(a, b, span),
        Pow => power(a, b, span),
        In => list_membership(a, b, span),
        StartsWith => string_pred(a, b, |s, t| s.starts_with(t)),
        EndsWith => string_pred(a, b, |s, t| s.ends_with(t)),
        Contains => string_pred(a, b, |s, t| s.contains(t)),
        RegexMatch => Err(ExecError::Unsupported {
            feature: "regular expressions",
            span,
        }),
        And | Or | Xor => unreachable!("handled in eval"),
    }
}

/// Both operands numeric and at least one NaN.
fn nan_comparison(a: &Value, b: &Value) -> bool {
    let is_number = |v: &Value| matches!(v, Value::Int(_) | Value::Float(_));
    let is_nan = |v: &Value| matches!(v, Value::Float(x) if x.is_nan());
    is_number(a) && is_number(b) && (is_nan(a) || is_nan(b))
}

fn add(
    a: Value,
    b: Value,
    span: Span,
    governor: &super::governor::Governor,
) -> Result<Value, ExecError> {
    use Value::*;
    // `+` is the one operator that materialises an unboundedly larger value
    // than its inputs — repeated `acc + acc` (a doubling `reduce`) or `s + x`
    // over a large list. Charge the *resulting* collection/string size against
    // the governor before allocating it, so those are bounded up front.
    let concat = |governor: &super::governor::Governor, len: usize| governor.collection(len as u64);
    match (a, b) {
        (Null, _) | (_, Null) => Ok(Null),
        (Int(a), Int(b)) => a
            .checked_add(b)
            .map(Int)
            .ok_or(ExecError::Overflow { span }),
        (Int(a), Float(b)) => Ok(Float(a as f64 + b)),
        (Float(a), Int(b)) => Ok(Float(a + b as f64)),
        (Float(a), Float(b)) => Ok(Float(a + b)),
        (String(a), String(b)) => {
            concat(governor, a.len() + b.len())?;
            Ok(String(a + &b))
        }
        // Charge the *exact* rendered length of the number (f64 Display can be
        // up to ~309 bytes), so the collection cap is never overshot.
        (String(a), Int(b)) => {
            let r = b.to_string();
            concat(governor, a.len() + r.len())?;
            Ok(String(a + &r))
        }
        (String(a), Float(b)) => {
            let r = crate::exec::functions::format_float(b);
            concat(governor, a.len() + r.len())?;
            Ok(String(a + &r))
        }
        (Int(a), String(b)) => {
            let r = a.to_string();
            concat(governor, r.len() + b.len())?;
            Ok(String(r + &b))
        }
        (Float(a), String(b)) => {
            let r = crate::exec::functions::format_float(a);
            concat(governor, r.len() + b.len())?;
            Ok(String(r + &b))
        }
        (List(mut a), List(b)) => {
            // Concatenation cannot deepen: the result's children are the
            // operands' already-capped children, so no depth check is needed.
            concat(governor, a.len() + b.len())?;
            a.extend(b);
            Ok(List(a))
        }
        (List(mut a), b) => {
            concat(governor, a.len() + 1)?;
            // The pushed element gains a container level (acetone-19x); the
            // receiving list's own children keep their depth.
            ensure_nestable(&b, span)?;
            a.push(b);
            Ok(List(a))
        }
        (a, List(mut b)) => {
            concat(governor, b.len() + 1)?;
            ensure_nestable(&a, span)?;
            b.insert(0, a);
            Ok(List(b))
        }
        (a, b) => Err(ExecError::Type {
            message: format!("cannot add {} and {}", a.type_name(), b.type_name()),
            span,
        }),
    }
}

fn arith(
    a: Value,
    b: Value,
    span: Span,
    int_op: fn(i64, i64) -> Option<i64>,
    float_op: fn(f64, f64) -> f64,
) -> Result<Value, ExecError> {
    use Value::*;
    match (a, b) {
        (Null, _) | (_, Null) => Ok(Null),
        (Int(a), Int(b)) => int_op(a, b).map(Int).ok_or(ExecError::Overflow { span }),
        (Int(a), Float(b)) => Ok(Float(float_op(a as f64, b))),
        (Float(a), Int(b)) => Ok(Float(float_op(a, b as f64))),
        (Float(a), Float(b)) => Ok(Float(float_op(a, b))),
        (a, b) => Err(ExecError::Type {
            message: format!(
                "arithmetic needs numbers, got {} and {}",
                a.type_name(),
                b.type_name()
            ),
            span,
        }),
    }
}

fn divide(a: Value, b: Value, span: Span) -> Result<Value, ExecError> {
    use Value::*;
    match (&a, &b) {
        (Int(_), Int(0)) => Err(ExecError::DivisionByZero { span }),
        // `i64::MIN / -1` overflows i64 — an error, not a silent wrap.
        (Int(x), Int(y)) => x
            .checked_div(*y)
            .map(Int)
            .ok_or(ExecError::Overflow { span }),
        _ => arith(a, b, span, i64::checked_div, |x, y| x / y),
    }
}

fn modulo(a: Value, b: Value, span: Span) -> Result<Value, ExecError> {
    use Value::*;
    match (&a, &b) {
        (Int(_), Int(0)) => Err(ExecError::DivisionByZero { span }),
        (Int(x), Int(y)) => x
            .checked_rem(*y)
            .map(Int)
            .ok_or(ExecError::Overflow { span }),
        _ => arith(a, b, span, i64::checked_rem, |x, y| x % y),
    }
}

fn power(a: Value, b: Value, span: Span) -> Result<Value, ExecError> {
    use Value::*;
    match (a, b) {
        (Null, _) | (_, Null) => Ok(Null),
        // openCypher exponentiation always yields a float.
        (a @ (Int(_) | Float(_)), b @ (Int(_) | Float(_))) => {
            let (x, y) = (as_f64(&a), as_f64(&b));
            Ok(Float(x.powf(y)))
        }
        (a, b) => Err(ExecError::Type {
            message: format!("cannot raise {} to {}", a.type_name(), b.type_name()),
            span,
        }),
    }
}

fn as_f64(value: &Value) -> f64 {
    match value {
        Value::Int(n) => *n as f64,
        Value::Float(x) => *x,
        _ => unreachable!("checked by caller"),
    }
}

/// `x IN list` with openCypher null semantics: null list -> null; any
/// null-valued comparison without a definite true -> null.
fn list_membership(needle: Value, haystack: Value, span: Span) -> Result<Value, ExecError> {
    match haystack {
        Value::Null => Ok(Value::Null),
        Value::List(items) => {
            let mut saw_null = needle.is_null() && !items.is_empty();
            for item in &items {
                match needle.eq3(item) {
                    Some(true) => return Ok(Value::Bool(true)),
                    None => saw_null = true,
                    Some(false) => {}
                }
            }
            if needle.is_null() && items.is_empty() {
                return Ok(Value::Bool(false));
            }
            Ok(if saw_null {
                Value::Null
            } else {
                Value::Bool(false)
            })
        }
        other => Err(ExecError::Type {
            message: format!("IN needs a list, got {}", other.type_name()),
            span,
        }),
    }
}

fn string_pred(a: Value, b: Value, pred: fn(&str, &str) -> bool) -> Result<Value, ExecError> {
    match (a, b) {
        (Value::String(a), Value::String(b)) => Ok(Value::Bool(pred(&a, &b))),
        // Null or non-string operands yield null, per openCypher.
        _ => Ok(Value::Null),
    }
}

fn property_access(base: &Value, key: &str, span: Span) -> Result<Value, ExecError> {
    match base {
        Value::Null => Ok(Value::Null),
        Value::Node(node) => Ok(node.properties.get(key).cloned().unwrap_or(Value::Null)),
        Value::Relationship(rel) => Ok(rel.properties.get(key).cloned().unwrap_or(Value::Null)),
        Value::Map(map) => Ok(map.get(key).cloned().unwrap_or(Value::Null)),
        other => Err(ExecError::Type {
            message: format!("cannot access property on {}", other.type_name()),
            span,
        }),
    }
}

fn index_access(base: Value, index: Value, span: Span) -> Result<Value, ExecError> {
    match (base, index) {
        (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
        (Value::List(items), Value::Int(i)) => {
            let len = items.len() as i64;
            let at = if i < 0 { i + len } else { i };
            if at < 0 || at >= len {
                Ok(Value::Null)
            } else {
                Ok(items[at as usize].clone())
            }
        }
        (Value::Map(map), Value::String(key)) => Ok(map.get(&key).cloned().unwrap_or(Value::Null)),
        (Value::Node(node), Value::String(key)) => {
            Ok(node.properties.get(&key).cloned().unwrap_or(Value::Null))
        }
        (Value::Relationship(rel), Value::String(key)) => {
            Ok(rel.properties.get(&key).cloned().unwrap_or(Value::Null))
        }
        (Value::List(_), other) => Err(ExecError::Type {
            message: format!("list index must be an integer, got {}", other.type_name()),
            span,
        }),
        (base, _) => Err(ExecError::Type {
            message: format!("cannot index {}", base.type_name()),
            span,
        }),
    }
}

fn slice_access(
    base: Value,
    from: Option<Value>,
    to: Option<Value>,
    span: Span,
) -> Result<Value, ExecError> {
    let items = match base {
        Value::Null => return Ok(Value::Null),
        Value::List(items) => items,
        other => {
            return Err(ExecError::Type {
                message: format!("cannot slice {}", other.type_name()),
                span,
            });
        }
    };
    let len = items.len() as i64;
    let resolve = |bound: Option<Value>, default: i64| -> Result<Option<i64>, ExecError> {
        match bound {
            None => Ok(Some(default)),
            Some(Value::Null) => Ok(None),
            Some(Value::Int(i)) => Ok(Some((if i < 0 { i + len } else { i }).clamp(0, len))),
            Some(other) => Err(ExecError::Type {
                message: format!("slice bound must be an integer, got {}", other.type_name()),
                span,
            }),
        }
    };
    let Some(start) = resolve(from, 0)? else {
        return Ok(Value::Null);
    };
    let Some(end) = resolve(to, len)? else {
        return Ok(Value::Null);
    };
    if start >= end {
        return Ok(Value::List(Vec::new()));
    }
    Ok(Value::List(items[start as usize..end as usize].to_vec()))
}

/// Does any assignment of the pattern's unbound (anonymous) parts exist,
/// anchored on the row's bound variables? Pattern predicates cannot
/// introduce variables (binder-enforced), so this is a pure probe. It starts
/// from the first node with a variable, which the row binds, and scans only
/// where every node is anonymous.
fn pattern_exists(pattern: &BoundPathPattern, row: &Row, ctx: &EvalCtx) -> Result<bool, ExecError> {
    let pinned: Vec<NodeValue>;
    let scanned: std::rc::Rc<Vec<NodeValue>>;
    let named = (0..=pattern.steps.len()).find(|at| node_at(pattern, *at).var.is_some());
    let anchor = named.unwrap_or(0);
    let start = node_at(pattern, anchor);
    let starts: &[NodeValue] = match start.var {
        Some(var) => match row.get_ref(var) {
            Value::Node(node) => {
                pinned = vec![node.clone()];
                &pinned
            }
            _ => return Ok(false),
        },
        // An ANONYMOUS start node is a fresh anchor in expression
        // position, and a pattern predicate is evaluated once per row.
        // The materialisation is memoised per context (acetone-7qw.6),
        // but every evaluation still charges like any other anchor scan
        // (PR #219 review blocker 2 — the sibling path the match_path fix
        // missed; charges are deliberately cache-oblivious, ADR-0069).
        None => {
            let candidates = ctx
                .scans
                .nodes_by_labels(ctx.graph, &start.labels, ctx.governor);
            ctx.governor.scan(candidates.len())?;
            scanned = candidates;
            &scanned
        }
    };
    let walk = Walk { pattern, anchor };
    for node in starts {
        if node_satisfies(node, start, row, ctx)? && probe(walk, node, row, ctx)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the walk's steps can be matched from `anchor`. The steps under way
/// are kept in a list and not in nested calls, because a pattern may have as
/// many as fit in a query's text.
fn probe(walk: Walk, anchor: &NodeValue, row: &Row, ctx: &EvalCtx) -> Result<bool, ExecError> {
    let start = |at: usize, from: &NodeValue| -> Result<Option<(Step, ExpandEntry)>, ExecError> {
        let Some(step) = walk.step(at) else {
            return Ok(None);
        };
        if step.rel.var_length.is_some() {
            return Err(ExecError::Unsupported {
                feature: "var-length pattern predicates",
                span: step.rel.span,
            });
        }
        ctx.governor.poll_clock()?;
        let from = if step.from_anchor { anchor } else { from };
        let edges = ctx.scans.expand(
            ctx.graph,
            &from.id,
            step.direction,
            &step.rel.types,
            ctx.governor,
        );
        Ok(Some((step, edges)))
    };
    let Some((step, edges)) = start(0, anchor)? else {
        return Ok(true);
    };
    // Each step under way, and which of its relationships is next.
    let mut under_way = vec![(step, edges, 0)];
    // The relationship each step but the last has taken, as a pattern takes
    // each only once.
    let mut used: Vec<crate::exec::value::EntityId> = Vec::new();
    while let Some((step, edges, next)) = under_way.last_mut() {
        let Some((rel_value, neighbour)) = edges.get(*next) else {
            under_way.pop();
            used.pop();
            continue;
        };
        *next += 1;
        // Every edge considered is an expansion step, here as in
        // match_path (PR #219 review blocker 2). Charged on cache hits
        // too (ADR-0069).
        ctx.governor.hop()?;
        if used.contains(&rel_value.id) {
            continue;
        }
        // A bound relationship variable pins the exact relationship.
        if let Some(var) = step.rel.var
            && !matches!(row.get_ref(var), Value::Relationship(bound) if bound.id == rel_value.id)
        {
            continue;
        }
        // A bound node variable pins the neighbour.
        if let Some(var) = step.to.var
            && !matches!(row.get_ref(var), Value::Node(bound) if bound.id == neighbour.id)
        {
            continue;
        }
        if !properties_satisfy(&step.rel.properties, &rel_value.properties, row, ctx)?
            || !node_satisfies(neighbour, step.to, row, ctx)?
        {
            continue;
        }
        used.push(rel_value.id.clone());
        let Some((step, edges)) = start(used.len(), neighbour)? else {
            return Ok(true);
        };
        under_way.push((step, edges, 0));
    }
    Ok(false)
}

/// Evaluate a list-predicate quantifier with openCypher three-valued
/// semantics. Counting elements whose predicate is true (T), false (F)
/// or null (N):
/// - any:    T>=1 -> true; T=0,N>=1 -> null; else false
/// - all:    F>=1 -> false; F=0,N>=1 -> null; else true
/// - none:   T>=1 -> false; T=0,N>=1 -> null; else true
/// - single: T=1,N=0 -> true; T>=2 -> false; T=0,N=0 -> false; else null
#[allow(clippy::too_many_arguments)]
fn quantify(
    kind: QuantifierKind,
    variable: VarId,
    items: &[Value],
    predicate: &BoundExpr,
    row: &Row,
    ctx: &EvalCtx,
    span: Span,
) -> Result<Value, ExecError> {
    let mut t = 0usize;
    let mut n = 0usize;
    let mut inner = row.clone();
    ctx.governor.hold(inner.held_bytes())?;
    for (index, item) in items.iter().enumerate() {
        // Charge each predicate evaluation so a quantifier over a large list
        // is CPU-accounted.
        ctx.governor.collection_push(index)?;
        let item_bytes = item.held_bytes();
        ctx.governor.hold(item_bytes)?;
        inner.set(variable, item.clone());
        match truth(&eval(predicate, &inner, ctx)?, span)? {
            Some(true) => t += 1,
            Some(false) => {}
            None => n += 1,
        }
        ctx.governor.release(item_bytes);
    }
    let f = items.len() - t - n;
    let value = match kind {
        QuantifierKind::Any => {
            if t >= 1 {
                Value::Bool(true)
            } else if n >= 1 {
                Value::Null
            } else {
                Value::Bool(false)
            }
        }
        QuantifierKind::All => {
            if f >= 1 {
                Value::Bool(false)
            } else if n >= 1 {
                Value::Null
            } else {
                Value::Bool(true)
            }
        }
        QuantifierKind::None => {
            if t >= 1 {
                Value::Bool(false)
            } else if n >= 1 {
                Value::Null
            } else {
                Value::Bool(true)
            }
        }
        QuantifierKind::Single => {
            if t == 1 && n == 0 {
                Value::Bool(true)
            } else if t >= 2 || (t == 0 && n == 0) {
                Value::Bool(false)
            } else {
                Value::Null
            }
        }
    };
    Ok(value)
}

impl BoundExpr {
    pub fn span(&self) -> Span {
        match self {
            BoundExpr::Literal { span, .. }
            | BoundExpr::Parameter { span, .. }
            | BoundExpr::Variable { span, .. }
            | BoundExpr::Property { span, .. }
            | BoundExpr::Unary { span, .. }
            | BoundExpr::Binary { span, .. }
            | BoundExpr::IsNull { span, .. }
            | BoundExpr::Function { span, .. }
            | BoundExpr::Aggregate { span, .. }
            | BoundExpr::Case { span, .. }
            | BoundExpr::ListLiteral { span, .. }
            | BoundExpr::ListComprehension { span, .. }
            | BoundExpr::Quantifier { span, .. }
            | BoundExpr::Reduce { span, .. }
            | BoundExpr::MapLiteral { span, .. }
            | BoundExpr::Index { span, .. }
            | BoundExpr::Slice { span, .. }
            | BoundExpr::PatternPredicate { span, .. }
            | BoundExpr::HasLabels { span, .. }
            | BoundExpr::PatternComprehension { span, .. } => *span,
        }
    }
}

#[cfg(test)]
mod scan_cache_tests {
    use super::*;

    /// A scan that was cut short is not taken for the whole of one.
    #[test]
    fn a_partial_scan_is_not_kept() {
        let mut graph = crate::exec::source::MemoryGraph::new();
        for _ in 0..3 {
            graph.add_node(["N"], BTreeMap::new());
        }
        let governor = crate::exec::governor::Governor::new(Default::default());
        let cache = ScanCache::default();
        let mut seen = 0;
        let mut visit = |most: usize| {
            let flow = cache.visit_by_labels(&graph, &[], &governor, &mut |_| {
                seen += 1;
                Ok(if seen == most {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            });
            assert!(flow.is_ok());
            cache.by_labels.borrow().len()
        };
        assert_eq!(visit(1), 0);
        assert_eq!(visit(0), 1);
        assert_eq!(cache.nodes_by_labels(&graph, &[], &governor).len(), 3);
        assert_eq!(seen, 4);
    }

    #[test]
    fn retention_boundary_is_exact_and_overflow_safe() {
        // The cap is the mitigation for unbounded memo retention (PR #239
        // review major 3); this pins the branch nothing else crosses on
        // small fixtures. A `<=`→`>=` flip fails here; a dropped
        // accumulator update fails the sibling test below.
        assert!(retention_fits(EXPAND_MEMO_TUPLE_CAP - 1, 1)); // exactly at cap
        assert!(retention_fits(0, EXPAND_MEMO_TUPLE_CAP)); // one giant result
        assert!(retention_fits(EXPAND_MEMO_TUPLE_CAP, 0)); // empty results always fit
        assert!(!retention_fits(EXPAND_MEMO_TUPLE_CAP, 1)); // one past
        assert!(!retention_fits(EXPAND_MEMO_TUPLE_CAP - 1, 2)); // straddles
        assert!(!retention_fits(usize::MAX, 1)); // saturates, never wraps
    }

    #[test]
    fn expand_accumulator_advances_by_result_len() {
        // The predicate test above cannot catch a dropped
        // `expand_tuples.set(...)` in `ScanCache::expand` (reviewer nit,
        // PR #239 sign-off); this drives the cache itself and pins the
        // accumulator.
        use crate::ast::Direction;
        use crate::exec::value::{EntityId, RelValue};

        struct TwoEdges;
        impl GraphSource for TwoEdges {
            fn all_nodes(&self) -> Vec<NodeValue> {
                Vec::new()
            }
            fn node(&self, _: &EntityId) -> Option<NodeValue> {
                None
            }
            fn expand(
                &self,
                node: &EntityId,
                _: Direction,
                _: &[String],
            ) -> Vec<(RelValue, NodeValue)> {
                let neighbour = NodeValue {
                    id: EntityId::from_bytes(b"x".to_vec()),
                    labels: Vec::new(),
                    properties: BTreeMap::new(),
                };
                (0..2)
                    .map(|i| {
                        (
                            RelValue {
                                id: EntityId::from_bytes(vec![i]),
                                rel_type: "R".into(),
                                start: node.clone(),
                                end: neighbour.id.clone(),
                                properties: BTreeMap::new(),
                            },
                            neighbour.clone(),
                        )
                    })
                    .collect()
            }
        }

        let cache = ScanCache::default();
        let a = EntityId::from_bytes(b"a".to_vec());
        let b = EntityId::from_bytes(b"b".to_vec());
        let governor = crate::exec::Governor::new(crate::exec::QueryLimits::default());
        cache.expand(&TwoEdges, &a, Direction::Out, &[], &governor);
        assert_eq!(cache.expand_tuples.get(), 2, "first probe retains 2 tuples");
        cache.expand(&TwoEdges, &a, Direction::Out, &[], &governor);
        assert_eq!(cache.expand_tuples.get(), 2, "a hit retains nothing new");
        cache.expand(&TwoEdges, &b, Direction::Out, &[], &governor);
        assert_eq!(
            cache.expand_tuples.get(),
            4,
            "each distinct probe adds its len"
        );
    }
}
