//! The bound IR: the AST with names resolved to variable ids, functions
//! resolved against the registry, and planner-facing annotations (index
//! hints, grouping keys). The planner (yzc.5) consumes this; it never
//! sees raw names.

use crate::ast::{BinaryOp, Direction, Literal, UnaryOp, VarLength};
use crate::span::Span;

/// A resolved variable. Ids are dense and stable within one BoundQuery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VarId(pub u32);

/// What a variable denotes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityKind {
    Node,
    Relationship,
    /// A var-length relationship variable: a list of relationships.
    RelationshipList,
    Path,
    /// Any computed value (UNWIND element, projection alias).
    Value,
}

impl EntityKind {
    pub fn describe(self) -> &'static str {
        match self {
            EntityKind::Node => "node",
            EntityKind::Relationship => "relationship",
            EntityKind::RelationshipList => "relationship list",
            EntityKind::Path => "path",
            EntityKind::Value => "value",
        }
    }
}

/// One variable's binding record.
#[derive(Debug, Clone)]
pub struct VarBinding {
    pub id: VarId,
    pub name: String,
    pub kind: EntityKind,
    /// Labels known for a node variable from the pattern that bound it
    /// (planner: scan pruning).
    pub labels: Vec<String>,
}

#[derive(Debug)]
pub struct BoundQuery {
    pub clauses: Vec<BoundClause>,
    /// All bindings, indexed by VarId.
    pub variables: Vec<VarBinding>,
    /// Expression-position labels (`n:Label`) absent from a non-empty
    /// catalogue — advisory material, never an error (acetone-2ck.3).
    pub undeclared_expr_labels: Vec<String>,
    /// Relationship types coined by this query under autodeclare
    /// (ADR-0060): create-position types the catalogue does not know,
    /// recorded instead of erroring when the session opts in. Sorted and
    /// deduplicated. The write path appends each to the schema in the
    /// same transaction as the data it carries.
    pub autodeclared_rel_types: Vec<String>,
    /// `(label, property, suggestion)` for property names used in node-pattern
    /// map literals or `SET` targets that a types()-bearing label does not
    /// declare. Open shape (ADR-0070): these bind and execute normally — the
    /// session renders them as typo advisories, never errors.
    pub undeclared_shape_properties: Vec<(String, String, Option<String>)>,
}

#[derive(Debug)]
pub enum BoundClause {
    Match {
        optional: bool,
        patterns: Vec<BoundPathPattern>,
        at_ref: Option<crate::ast::AtRef>,
        where_clause: Option<BoundExpr>,
        span: Span,
    },
    Unwind {
        expr: BoundExpr,
        alias: VarId,
        span: Span,
    },
    With(BoundProjection),
    Return(BoundProjection),
    /// Level W (Phase 3): create the unbound elements of each pattern.
    /// Already-bound node variables are referenced, not recreated;
    /// relationship variables must be fresh.
    Create {
        patterns: Vec<BoundPathPattern>,
        span: Span,
    },
    /// Level W: `SET` property/label assignments.
    Set {
        items: Vec<BoundSetItem>,
        span: Span,
    },
    /// Level W: `REMOVE` property/label removals.
    Remove {
        items: Vec<BoundRemoveItem>,
        span: Span,
    },
    /// Level W: `DELETE` / `DETACH DELETE` of the target expressions.
    Delete {
        detach: bool,
        targets: Vec<BoundExpr>,
        span: Span,
    },
    /// Level W: `MERGE` — match the pattern or create it whole, with
    /// conditional `ON CREATE SET`/`ON MATCH SET`.
    Merge {
        pattern: BoundPathPattern,
        on_create: Vec<BoundSetItem>,
        on_match: Vec<BoundSetItem>,
        span: Span,
    },
    Call {
        /// Index into the procedure registry.
        procedure: &'static ProcedureDef,
        args: Vec<BoundExpr>,
        /// Yielded columns bound as fresh Value variables.
        yields: Vec<BoundYield>,
        where_clause: Option<BoundExpr>,
        span: Span,
    },
}

/// One bound `YIELD` item: which declared procedure column is read, and the
/// name it is bound under (the `AS` alias, or the column name itself).
#[derive(Debug)]
pub struct BoundYield {
    pub column: String,
    pub name: String,
    pub var: VarId,
}

/// A resolved `SET` assignment. `target` is the bound entity variable
/// (node or relationship, resolved dynamically at execution).
#[derive(Debug)]
pub enum BoundSetItem {
    Property {
        target: VarId,
        key: String,
        value: BoundExpr,
        span: Span,
    },
    Replace {
        target: VarId,
        value: BoundExpr,
        span: Span,
    },
    Merge {
        target: VarId,
        value: BoundExpr,
        span: Span,
    },
    AddLabels {
        target: VarId,
        labels: Vec<String>,
        span: Span,
    },
}

/// A resolved `REMOVE` item.
#[derive(Debug)]
pub enum BoundRemoveItem {
    Property {
        target: VarId,
        key: String,
        span: Span,
    },
    Labels {
        target: VarId,
        labels: Vec<String>,
        span: Span,
    },
}

#[derive(Debug)]
pub struct BoundProjection {
    pub distinct: bool,
    pub items: Vec<BoundProjectionItem>,
    pub order_by: Vec<(BoundExpr, bool)>,
    pub skip: Option<BoundExpr>,
    pub limit: Option<BoundExpr>,
    pub where_clause: Option<BoundExpr>,
    /// Item indices that contain no aggregate — the grouping keys when
    /// any item aggregates (planner: Aggregate operator input).
    pub grouping_items: Vec<usize>,
    /// Whether any item aggregates.
    pub aggregating: bool,
    pub span: Span,
}

#[derive(Debug)]
pub struct BoundProjectionItem {
    pub expr: BoundExpr,
    /// The output column name (alias, or the rendered expression text).
    pub name: String,
    /// The variable this item binds in the next scope.
    pub var: VarId,
    pub span: Span,
}

#[derive(Debug)]
pub struct BoundPathPattern {
    pub path_var: Option<VarId>,
    pub start: BoundNodePattern,
    pub steps: Vec<(BoundRelPattern, BoundNodePattern)>,
    pub span: Span,
}

#[derive(Debug)]
pub struct BoundNodePattern {
    pub var: Option<VarId>,
    pub labels: Vec<String>,
    pub properties: Option<BoundExpr>,
    /// A label here is declared `KEY SURROGATE` (spec §2): when this
    /// pattern CREATEs and the property map supplies no `_id`, the
    /// executor mints a ULID at creation so the row (and any RETURN)
    /// sees the key the node persists under. Match positions ignore it.
    pub mint_surrogate: bool,
    /// Planner hint: an equality the primary key map can seek on
    /// (`label` key-prefix property equated to a literal/parameter in the
    /// pattern's property map), or a declared secondary index.
    /// Ordered seek candidates. The executor tries each in turn and falls
    /// through when one declines, so a hint the cost model rejects at
    /// runtime does not discard a usable alternative (acetone-2ck.2).
    pub index_hints: Vec<IndexHint>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IndexHint {
    /// The pattern pins the leading key property of `label`. `key` is the
    /// label's full declared key tuple, so the executor can point-look-up
    /// the primary map when every key property is pinned
    /// (acetone-6g5.3.3) and fall back to a scan otherwise.
    KeySeek {
        label: String,
        key: Vec<String>,
        /// Pinned key values when the equality came from a `WHERE`
        /// clause; `None` means read them from the pattern map
        /// (acetone-7qw.9).
        values: Option<Vec<RangeBound>>,
    },
    /// A declared index `name` on `(label, properties)` covers an
    /// equality on every indexed property (single or composite,
    /// ADR-0027/acetone-0c7). `properties` is the index's declared order.
    IndexSeek {
        name: String,
        label: String,
        properties: Vec<String>,
        /// Pinned values when the equality came from a `WHERE` clause
        /// rather than the pattern's inline property map (acetone-7qw.9).
        /// `None` keeps the original behaviour: the executor reads the
        /// values out of the pattern map.
        values: Option<Vec<RangeBound>>,
    },
    /// A declared index `name` on `(label, property)` covers WHERE-level
    /// range predicate(s) on the anchor variable (acetone-6g5.3.3). Each
    /// bound is `(endpoint, inclusive)`; `None` is an open end. The
    /// WHERE still evaluates afterwards — the hint only prunes anchors.
    IndexRange {
        name: String,
        label: String,
        property: String,
        lower: Option<(RangeBound, bool)>,
        upper: Option<(RangeBound, bool)>,
    },
}

/// A constant-ish range endpoint, resolvable without a row.
#[derive(Debug, Clone, PartialEq)]
pub enum RangeBound {
    Literal(Literal),
    Parameter(String),
}

#[derive(Debug)]
pub struct BoundRelPattern {
    pub var: Option<VarId>,
    pub types: Vec<String>,
    pub direction: Direction,
    pub var_length: Option<VarLength>,
    pub properties: Option<BoundExpr>,
    pub span: Span,
}

#[derive(Debug)]
pub enum BoundExpr {
    Literal {
        value: Literal,
        span: Span,
    },
    Parameter {
        name: String,
        span: Span,
    },
    Variable {
        id: VarId,
        span: Span,
    },
    Property {
        base: Box<BoundExpr>,
        key: String,
        span: Span,
    },
    Unary {
        op: UnaryOp,
        operand: Box<BoundExpr>,
        span: Span,
    },
    Binary {
        op: BinaryOp,
        lhs: Box<BoundExpr>,
        rhs: Box<BoundExpr>,
        span: Span,
    },
    IsNull {
        operand: Box<BoundExpr>,
        negated: bool,
        span: Span,
    },
    /// Label predicate in expression position: `n:A:B` — true when every
    /// named label holds on the subject (a relationship subject tests its
    /// type); null subject stays null.
    HasLabels {
        subject: Box<BoundExpr>,
        labels: Vec<String>,
        span: Span,
    },
    /// A pattern comprehension: enumerate the pattern's matches anchored
    /// on the row's bound variables, filter, and collect the map
    /// expression. Fresh pattern variables (and the path variable) are
    /// comprehension-local.
    PatternComprehension {
        pattern: Box<BoundPathPattern>,
        where_clause: Option<Box<BoundExpr>>,
        map: Box<BoundExpr>,
        span: Span,
    },
    Function {
        def: &'static FunctionDef,
        args: Vec<BoundExpr>,
        span: Span,
    },
    Aggregate {
        def: &'static AggregateDef,
        distinct: bool,
        arg: Option<Box<BoundExpr>>,
        span: Span,
    },
    Case {
        operand: Option<Box<BoundExpr>>,
        whens: Vec<(BoundExpr, BoundExpr)>,
        else_expr: Option<Box<BoundExpr>>,
        span: Span,
    },
    ListLiteral {
        items: Vec<BoundExpr>,
        span: Span,
    },
    ListComprehension {
        variable: VarId,
        list: Box<BoundExpr>,
        where_clause: Option<Box<BoundExpr>>,
        map: Option<Box<BoundExpr>>,
        span: Span,
    },
    Quantifier {
        kind: crate::ast::QuantifierKind,
        variable: VarId,
        list: Box<BoundExpr>,
        predicate: Box<BoundExpr>,
        span: Span,
    },
    Reduce {
        accumulator: VarId,
        init: Box<BoundExpr>,
        variable: VarId,
        list: Box<BoundExpr>,
        expr: Box<BoundExpr>,
        span: Span,
    },
    MapLiteral {
        entries: Vec<(String, BoundExpr)>,
        span: Span,
    },
    Index {
        base: Box<BoundExpr>,
        index: Box<BoundExpr>,
        span: Span,
    },
    Slice {
        base: Box<BoundExpr>,
        from: Option<Box<BoundExpr>>,
        to: Option<Box<BoundExpr>>,
        span: Span,
    },
    PatternPredicate {
        pattern: Box<BoundPathPattern>,
        span: Span,
    },
}

// --- Registries -------------------------------------------------------------

/// A scalar/list/string function in the read subset (spec §5.1). Arity is
/// `min..=max` arguments.
#[derive(Debug, PartialEq, Eq)]
pub struct FunctionDef {
    pub name: &'static str,
    pub min_args: usize,
    pub max_args: usize,
}

/// An aggregate function (spec §5.1). All take exactly one argument
/// except `count`, which also has the `count(*)` form.
#[derive(Debug, PartialEq, Eq)]
pub struct AggregateDef {
    pub name: &'static str,
}

/// spec §5.1: "list/string functions" and the core expression helpers the
/// TCK read scenarios use. Names are case-insensitive at lookup.
pub const FUNCTIONS: &[FunctionDef] = &[
    FunctionDef {
        name: "abs",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "ceil",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "coalesce",
        min_args: 1,
        max_args: usize::MAX,
    },
    FunctionDef {
        name: "endNode",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "floor",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "head",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "keys",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "labels",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "last",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "left",
        min_args: 2,
        max_args: 2,
    },
    FunctionDef {
        name: "length",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "lTrim",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "nodes",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "properties",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "range",
        min_args: 2,
        max_args: 3,
    },
    FunctionDef {
        name: "relationships",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "replace",
        min_args: 3,
        max_args: 3,
    },
    FunctionDef {
        name: "reverse",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "right",
        min_args: 2,
        max_args: 2,
    },
    FunctionDef {
        name: "round",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "rTrim",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "sign",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "size",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "split",
        min_args: 2,
        max_args: 2,
    },
    FunctionDef {
        name: "sqrt",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "startNode",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "substring",
        min_args: 2,
        max_args: 3,
    },
    FunctionDef {
        name: "tail",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "toBoolean",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "toFloat",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "toInteger",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "toLower",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "toString",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "toUpper",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "trim",
        min_args: 1,
        max_args: 1,
    },
    FunctionDef {
        name: "type",
        min_args: 1,
        max_args: 1,
    },
];

pub const AGGREGATES: &[AggregateDef] = &[
    AggregateDef { name: "avg" },
    AggregateDef { name: "collect" },
    AggregateDef { name: "count" },
    AggregateDef { name: "max" },
    AggregateDef { name: "min" },
    AggregateDef { name: "sum" },
];

/// An acetone procedure (spec §5.2). Yield columns are the procedure's
/// output row shape; they firm up with the executor (yzc.5/7).
#[derive(Debug, PartialEq, Eq)]
pub struct ProcedureDef {
    pub name: &'static str,
    pub min_args: usize,
    pub max_args: usize,
    pub yields: &'static [&'static str],
    /// The subset of `yields` whose values are identifier-shaped repository
    /// text (label / relationship-type / property-key names) carried as plain
    /// strings (acetone-0ds). The executor flags these columns in
    /// `QueryResult::identifier_columns` so terminal renderers apply the
    /// stricter identifier escaping. Rendered-key columns (`key`) are not
    /// listed: they are built by the display layer's `{:?}`-escaping
    /// renderers, or echo caller-supplied arguments.
    pub identifier_yields: &'static [&'static str],
}

pub const PROCEDURES: &[ProcedureDef] = &[
    ProcedureDef {
        name: "acetone.log",
        min_args: 0,
        max_args: 1,
        yields: &["commit", "subject"],
        // `commit` is hex, `subject` is sentence-shaped (value policy).
        identifier_yields: &[],
    },
    ProcedureDef {
        name: "acetone.diff",
        min_args: 2,
        max_args: 2,
        // `node` is the diff virtual graph (acetone-14c.1): a changed *node*
        // as a virtual value labelled `_Added`/`_Removed`/`_Modified`, so
        // `YIELD node WHERE node:_Added` queries the diff as a graph. It is
        // null for a relationship change (virtual relationships are a
        // follow-up).
        yields: &["kind", "label", "key", "node"],
        identifier_yields: &["label"],
    },
    ProcedureDef {
        name: "acetone.blame",
        min_args: 2,
        max_args: 2,
        // A label declared in the workspace schema is arity-checked against
        // the key argument (a mismatch is a typed error, acetone-596); an
        // *undeclared* label is probed schema-free and simply yields no rows
        // when nothing matches. `subject` is the commit's first message
        // line, so "why is this fact here" is answerable in one call
        // (acetone-zavr.6).
        yields: &["label", "key", "commit", "subject"],
        identifier_yields: &["label"],
    },
    ProcedureDef {
        name: "acetone.conflicts",
        min_args: 0,
        max_args: 0,
        // `kind` classifies the conflict (acetone-jm8): `cell` for a cell-level
        // clash, or a graph-level violation class — `dangling-edge`,
        // `missing-required`, `wrong-type` (a node's declared-type breach),
        // `rel-wrong-type` (a relationship's, acetone-7qw.12 — its `label`
        // column carries the RELATIONSHIP TYPE and `node` is null),
        // `rel-stale-discriminator` (a relationship written under another
        // discriminator than the merged schema declares, acetone-7qw.26 —
        // `label` is the relationship type, `property` and `base` the
        // declared discriminator, `ours` the one it was written under, null
        // for none), `stale-key` (a node written under another key than the
        // merged schema declares, ADR-0096 — `property` is null, and `base`
        // and `ours` hold the declared key and the one it was written under,
        // each a list of property names or null), `unique` — re-derived live over the workspace
        // graph once every cell conflict is resolved (ADR-0058), so a
        // violation the merge composed or a resolution introduced is visible
        // before `commit` refuses it. A UNIQUE collision yields one row per
        // colliding node.
        // `property` names the single conflicted property of a cell-wise merge
        // (ADR-0035, null for a whole-record conflict), the missing required
        // or UNIQUE property of a violation, or which endpoint of a dangling
        // relationship is absent (`src`/`dst`). `base`/`ours`/`theirs` are a
        // cell conflict's property value on each side of the merge
        // (acetone-s7d), so the three-way is visible in one call; null for a
        // whole-record conflict, a relationship (edge three-way values are a
        // follow-up), a schema key, or a graph violation. `node` is the
        // `_Conflict` virtual subgraph (acetone-14c.4b): the conflicting node
        // as a value labelled `_Conflict`, so `YIELD node WHERE '_Conflict' IN
        // labels(node)` queries the merge's conflicts as a graph. Null for a
        // relationship or schema conflict; for a graph violation it is the
        // violating node's *workspace* record.
        // `entity` (acetone-y629) is the conflicted entity as typed data,
        // so a client matches a conflict to its node or edge without parsing
        // the display `key`: `{label, key}` for a node, `{rel_type, src:
        // {label, key}, dst: {label, key}, disc}` for a relationship, null for
        // a schema-key conflict.
        yields: &[
            "kind", "label", "key", "property", "base", "ours", "theirs", "node", "entity",
        ],
        // `kind` is a fixed vocabulary (cell / dangling-edge / missing-required
        // / wrong-type / rel-wrong-type / rel-stale-discriminator / stale-key
        // / unique), not repository text, so it is not an identifier yield.
        identifier_yields: &["label", "property"],
    },
];

/// Every callable name — scalar/list/string functions and aggregates — for
/// "did you mean" suggestions on an unknown function call.
pub fn function_names() -> impl Iterator<Item = &'static str> {
    FUNCTIONS
        .iter()
        .map(|f| f.name)
        .chain(AGGREGATES.iter().map(|a| a.name))
}

pub fn lookup_function(name: &str) -> Option<&'static FunctionDef> {
    FUNCTIONS.iter().find(|f| f.name.eq_ignore_ascii_case(name))
}

pub fn lookup_aggregate(name: &str) -> Option<&'static AggregateDef> {
    AGGREGATES
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(name))
}

pub fn lookup_procedure(name: &str) -> Option<&'static ProcedureDef> {
    PROCEDURES
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
}
