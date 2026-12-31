//! Typed, source-spanned AST for the v0.1 read subset (spec §5.1 Level R)
//! plus the acetone versioning surface (spec §5.2): `AT <ref>` on MATCH
//! clause groups and `CALL acetone.*` procedures.
//!
//! Every node carries a [`Span`] so the binder, planner and error paths
//! can always point back into the query text. Write clauses (Level W)
//! arrive with the Phase 3 write path; the [`Clause`] enum is deliberately
//! open for that extension.

use crate::span::Span;

/// A single openCypher query: a sequence of clauses ending in `RETURN`
/// (or a standalone procedure `CALL`).
#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub clauses: Vec<Clause>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Clause {
    Match(MatchClause),
    Unwind(UnwindClause),
    With(Projection),
    Return(Projection),
    Call(CallClause),
    /// Level W (Phase 3): `CREATE` of one or more path patterns.
    Create(CreateClause),
    /// Level W: `SET` property/label assignments.
    Set(SetClause),
    /// Level W: `REMOVE` property/label removals.
    Remove(RemoveClause),
    /// Level W: `DELETE` / `DETACH DELETE`.
    Delete(DeleteClause),
    /// Level W: `MERGE` (match-or-create) with `ON CREATE SET`/`ON MATCH SET`.
    Merge(MergeClause),
}

impl Clause {
    pub fn span(&self) -> Span {
        match self {
            Clause::Match(c) => c.span,
            Clause::Unwind(c) => c.span,
            Clause::With(p) | Clause::Return(p) => p.span,
            Clause::Call(c) => c.span,
            Clause::Create(c) => c.span,
            Clause::Set(c) => c.span,
            Clause::Remove(c) => c.span,
            Clause::Delete(c) => c.span,
            Clause::Merge(c) => c.span,
        }
    }

    /// Whether this clause writes to the graph (Level W). A query may end
    /// on a write clause with no trailing `RETURN`.
    pub fn is_write(&self) -> bool {
        matches!(
            self,
            Clause::Create(_)
                | Clause::Set(_)
                | Clause::Remove(_)
                | Clause::Delete(_)
                | Clause::Merge(_)
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MatchClause {
    pub optional: bool,
    pub patterns: Vec<PathPattern>,
    /// Acetone extension (spec §5.2): `AT <refspec>` addressing a commit
    /// other than the checked-out one. The refspec is a string literal or
    /// a parameter reference.
    pub at_ref: Option<AtRef>,
    pub where_clause: Option<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AtRef {
    Refspec { value: String, span: Span },
    Parameter { name: String, span: Span },
}

impl AtRef {
    pub fn span(&self) -> Span {
        match self {
            AtRef::Refspec { span, .. } | AtRef::Parameter { span, .. } => *span,
        }
    }
}

/// `CREATE (a:Label {..})-[:TYPE]->(b)`: one or more path patterns whose
/// unbound node/relationship variables are created (spec §5.1 Level W).
#[derive(Debug, Clone, PartialEq)]
pub struct CreateClause {
    pub patterns: Vec<PathPattern>,
    pub span: Span,
}

/// `SET` (spec §5.1 Level W): one or more assignments, comma-separated.
#[derive(Debug, Clone, PartialEq)]
pub struct SetClause {
    pub items: Vec<SetItem>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SetItem {
    /// `x.key = value` (a `null` value removes the property).
    Property {
        var: String,
        key: String,
        value: Expr,
        span: Span,
    },
    /// `x = {..}` — replace the whole property map.
    Replace {
        var: String,
        value: Expr,
        span: Span,
    },
    /// `x += {..}` — merge into the property map.
    Merge {
        var: String,
        value: Expr,
        span: Span,
    },
    /// `x:A:B` — add labels (nodes only).
    AddLabels {
        var: String,
        labels: Vec<String>,
        span: Span,
    },
}

impl SetItem {
    pub fn span(&self) -> Span {
        match self {
            SetItem::Property { span, .. }
            | SetItem::Replace { span, .. }
            | SetItem::Merge { span, .. }
            | SetItem::AddLabels { span, .. } => *span,
        }
    }
}

/// `MERGE` (spec §5.1 Level W): match the pattern, or create it whole if it
/// does not exist. `ON CREATE SET`/`ON MATCH SET` apply conditionally.
#[derive(Debug, Clone, PartialEq)]
pub struct MergeClause {
    pub pattern: PathPattern,
    pub on_create: Vec<SetItem>,
    pub on_match: Vec<SetItem>,
    pub span: Span,
}

/// `DELETE` / `DETACH DELETE` (spec §5.1 Level W): delete the entities the
/// listed expressions evaluate to. `DETACH` first removes a node's incident
/// relationships; plain `DELETE` of a connected node is an error.
#[derive(Debug, Clone, PartialEq)]
pub struct DeleteClause {
    pub detach: bool,
    pub targets: Vec<Expr>,
    pub span: Span,
}

/// `REMOVE` (spec §5.1 Level W): property or label removals.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoveClause {
    pub items: Vec<RemoveItem>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RemoveItem {
    /// `REMOVE x.key`.
    Property {
        var: String,
        key: String,
        span: Span,
    },
    /// `REMOVE x:A:B` — remove labels (nodes only).
    Labels {
        var: String,
        labels: Vec<String>,
        span: Span,
    },
}

impl RemoveItem {
    pub fn span(&self) -> Span {
        match self {
            RemoveItem::Property { span, .. } | RemoveItem::Labels { span, .. } => *span,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnwindClause {
    pub expr: Expr,
    pub alias: String,
    pub span: Span,
}

/// The shared body of `WITH` and `RETURN`.
#[derive(Debug, Clone, PartialEq)]
pub struct Projection {
    pub distinct: bool,
    pub items: Vec<ProjectionItem>,
    pub order_by: Vec<SortItem>,
    pub skip: Option<Expr>,
    pub limit: Option<Expr>,
    /// Only meaningful on `WITH`.
    pub where_clause: Option<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProjectionItem {
    /// `RETURN *`
    Star { span: Span },
    Expr {
        expr: Expr,
        alias: Option<String>,
        span: Span,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortItem {
    pub expr: Expr,
    pub descending: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CallClause {
    /// Dotted procedure name, e.g. `["acetone", "diff"]`.
    pub procedure: Vec<String>,
    /// Where the procedure's name stands.
    pub name_span: Span,
    pub args: Vec<Expr>,
    pub yield_items: Vec<YieldItem>,
    /// `YIELD *` — every declared column, expanded at bind time.
    pub yield_all: bool,
    pub where_clause: Option<Expr>,
    pub span: Span,
}

/// One `YIELD` item: a procedure column, optionally rebound `AS alias`.
#[derive(Debug, Clone, PartialEq)]
pub struct YieldItem {
    pub column: String,
    pub alias: Option<String>,
    pub span: Span,
}

// --- Patterns --------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct PathPattern {
    /// `p = (a)-[]->(b)` path binding.
    pub variable: Option<String>,
    pub start: NodePattern,
    pub steps: Vec<(RelPattern, NodePattern)>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodePattern {
    pub variable: Option<String>,
    pub labels: Vec<String>,
    /// Property map: a `MapLiteral` or a `Parameter` expression.
    pub properties: Option<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RelPattern {
    pub variable: Option<String>,
    /// Alternatives: `[:RUNS|HOSTS]`.
    pub types: Vec<String>,
    pub direction: Direction,
    pub var_length: Option<VarLength>,
    pub properties: Option<Expr>,
    pub span: Span,
}

// `Hash`: `Direction` is part of the executor's expansion-memo key
// (acetone-7qw.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    Out,
    In,
    Undirected,
}

/// `*`, `*n`, `*n..m`, `*n..`, `*..m`. An exact length `*n` is
/// represented as `min == max == Some(n)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VarLength {
    pub min: Option<u64>,
    pub max: Option<u64>,
}

// --- Expressions -------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal {
        value: Literal,
        span: Span,
    },
    Parameter {
        name: String,
        span: Span,
    },
    Variable {
        name: String,
        span: Span,
    },
    Property {
        base: Box<Expr>,
        key: String,
        span: Span,
    },
    Unary {
        op: UnaryOp,
        operand: Box<Expr>,
        span: Span,
    },
    Binary {
        op: BinaryOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
        span: Span,
    },
    IsNull {
        operand: Box<Expr>,
        negated: bool,
        span: Span,
    },
    /// Function or aggregate invocation; the binder distinguishes them.
    /// `star` is the `count(*)` form.
    FunctionCall {
        name: Vec<String>,
        distinct: bool,
        args: Vec<Expr>,
        star: bool,
        span: Span,
    },
    Case {
        /// `CASE <expr> WHEN ...` operand form; `None` is the searched form.
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        else_expr: Option<Box<Expr>>,
        span: Span,
    },
    ListLiteral {
        items: Vec<Expr>,
        span: Span,
    },
    ListComprehension {
        variable: String,
        list: Box<Expr>,
        where_clause: Option<Box<Expr>>,
        map: Option<Box<Expr>>,
        span: Span,
    },
    /// A list-predicate quantifier: `all|any|none|single (x IN list
    /// WHERE predicate)`.
    Quantifier {
        kind: QuantifierKind,
        variable: String,
        list: Box<Expr>,
        predicate: Box<Expr>,
        span: Span,
    },
    /// `reduce(acc = init, x IN list | expr)`.
    Reduce {
        accumulator: String,
        init: Box<Expr>,
        variable: String,
        list: Box<Expr>,
        expr: Box<Expr>,
        span: Span,
    },
    MapLiteral {
        entries: Vec<(String, Expr)>,
        span: Span,
    },
    Index {
        base: Box<Expr>,
        index: Box<Expr>,
        span: Span,
    },
    Slice {
        base: Box<Expr>,
        from: Option<Box<Expr>>,
        to: Option<Box<Expr>>,
        span: Span,
    },
    /// A relationship pattern used as a boolean predicate in `WHERE`.
    PatternPredicate {
        pattern: Box<PathPattern>,
        span: Span,
    },
    /// A label predicate in expression position: `n:Label1:Label2`
    /// (openCypher; true when every named label holds — for a
    /// relationship subject, when every name equals its type).
    HasLabels {
        subject: Box<Expr>,
        labels: Vec<String>,
        span: Span,
    },
    /// A pattern comprehension: `[ p = (a)-[r:T]->(b) WHERE pred | expr ]`.
    /// The pattern's own `variable` field carries the optional path
    /// variable; fresh pattern variables are local to the comprehension.
    PatternComprehension {
        pattern: Box<PathPattern>,
        where_clause: Option<Box<Expr>>,
        map: Box<Expr>,
        span: Span,
    },
}

impl Expr {
    pub fn span(&self) -> Span {
        match self {
            Expr::Literal { span, .. }
            | Expr::Parameter { span, .. }
            | Expr::Variable { span, .. }
            | Expr::Property { span, .. }
            | Expr::Unary { span, .. }
            | Expr::Binary { span, .. }
            | Expr::IsNull { span, .. }
            | Expr::FunctionCall { span, .. }
            | Expr::Case { span, .. }
            | Expr::ListLiteral { span, .. }
            | Expr::ListComprehension { span, .. }
            | Expr::MapLiteral { span, .. }
            | Expr::Index { span, .. }
            | Expr::Slice { span, .. }
            | Expr::Quantifier { span, .. }
            | Expr::Reduce { span, .. }
            | Expr::PatternPredicate { span, .. }
            | Expr::HasLabels { span, .. }
            | Expr::PatternComprehension { span, .. } => *span,
        }
    }

    /// Overwrite this node's span (parenthesised expressions cover their
    /// parentheses for faithful source rendering).
    pub fn set_span(&mut self, new_span: Span) {
        match self {
            Expr::Literal { span, .. }
            | Expr::Parameter { span, .. }
            | Expr::Variable { span, .. }
            | Expr::Property { span, .. }
            | Expr::Unary { span, .. }
            | Expr::Binary { span, .. }
            | Expr::IsNull { span, .. }
            | Expr::FunctionCall { span, .. }
            | Expr::Case { span, .. }
            | Expr::ListLiteral { span, .. }
            | Expr::ListComprehension { span, .. }
            | Expr::MapLiteral { span, .. }
            | Expr::Index { span, .. }
            | Expr::Slice { span, .. }
            | Expr::Quantifier { span, .. }
            | Expr::Reduce { span, .. }
            | Expr::PatternPredicate { span, .. }
            | Expr::HasLabels { span, .. }
            | Expr::PatternComprehension { span, .. } => *span = new_span,
        }
    }

    /// The **allocated size** of this subtree: expression nodes plus the
    /// pattern structure hanging off them (path steps, labels, relationship
    /// types). Structure must be counted, not just
    /// expressions: the chained-comparison desugar clones whole
    /// `PathPattern`s, so a pattern with thousands of steps is a free
    /// multiplier if only `Expr` nodes are counted — a 100 KB query reached
    /// 10.6 GB that way (PR #219 review blocker 1). Iterative, so no
    /// recursion whatever the shape.
    pub(crate) fn allocated_size(&self) -> usize {
        let mut stack: Vec<&Expr> = vec![self];
        let mut n = 0usize;
        while let Some(expr) = stack.pop() {
            n = n.saturating_add(1);
            // Payload bytes, not just node count: a node holding a long
            // string or identifier costs its bytes on every clone, so
            // counting it as 1 left a ~780x gap between this bound and the
            // real allocation — a 4MB query transiently reached 3.1GB
            // inside the cap (acetone-7qw.8). String-bearing fields weigh
            // their byte lengths; unit-sized nodes stay 1.
            //
            // Every variant and every field is named, with neither a
            // wildcard arm nor `..`, so a new one does not compile until it
            // is weighed here. `_` marks a field that is a child expression
            // (weighed when the loop reaches it) or of fixed size.
            n = n.saturating_add(match expr {
                Expr::Literal { value, span: _ } => match value {
                    Literal::String(s) => s.len(),
                    Literal::Null
                    | Literal::Boolean(_)
                    | Literal::Integer(_)
                    | Literal::Float(_) => 0,
                },
                Expr::Variable { name, span: _ } | Expr::Parameter { name, span: _ } => name.len(),
                // Binder-position identifiers are unbounded and cloned by
                // the chain desugar exactly like literals — missing them
                // left the amplifier open through reduce/quantifier/
                // comprehension variables (PR #242 review blocker 1).
                Expr::ListComprehension {
                    variable,
                    list: _,
                    where_clause: _,
                    map: _,
                    span: _,
                }
                | Expr::Quantifier {
                    kind: _,
                    variable,
                    list: _,
                    predicate: _,
                    span: _,
                } => variable.len(),
                Expr::Reduce {
                    accumulator,
                    init: _,
                    variable,
                    list: _,
                    expr: _,
                    span: _,
                } => accumulator.len().saturating_add(variable.len()),
                Expr::FunctionCall {
                    name,
                    distinct: _,
                    args: _,
                    star: _,
                    span: _,
                } => name.iter().map(String::len).sum(),
                Expr::Property {
                    base: _,
                    key,
                    span: _,
                } => key.len(),
                // Collection items (map keys, labels) weigh 1 + bytes:
                // they had no unit of their own before, and the floor
                // keeps a zero-length name from costing nothing.
                Expr::MapLiteral { entries, span: _ } => {
                    entries.iter().map(|(k, _)| 1 + k.len()).sum()
                }
                Expr::HasLabels {
                    subject: _,
                    labels,
                    span: _,
                } => labels.iter().map(|l| 1 + l.len()).sum(),
                Expr::PatternPredicate { pattern, span: _ }
                | Expr::PatternComprehension {
                    pattern,
                    where_clause: _,
                    map: _,
                    span: _,
                } => pattern_size(pattern),
                Expr::Unary {
                    op: _,
                    operand: _,
                    span: _,
                }
                | Expr::Binary {
                    op: _,
                    lhs: _,
                    rhs: _,
                    span: _,
                }
                | Expr::IsNull {
                    operand: _,
                    negated: _,
                    span: _,
                }
                | Expr::Case {
                    operand: _,
                    whens: _,
                    else_expr: _,
                    span: _,
                }
                | Expr::ListLiteral { items: _, span: _ }
                | Expr::Index {
                    base: _,
                    index: _,
                    span: _,
                }
                | Expr::Slice {
                    base: _,
                    from: _,
                    to: _,
                    span: _,
                } => 0,
            });
            stack.extend(expr.children());
        }
        n
    }

    /// Borrow every direct child expression, including those buried in an
    /// embedded pattern's property maps. Keep in step with
    /// [`Expr::take_children`].
    pub(crate) fn children(&self) -> Vec<&Expr> {
        let mut out = Vec::new();
        match self {
            Expr::Literal { .. } | Expr::Parameter { .. } | Expr::Variable { .. } => {}
            Expr::Property { base, .. } => out.push(&**base),
            Expr::Unary { operand, .. } => out.push(&**operand),
            Expr::Binary { lhs, rhs, .. } => {
                out.push(&**lhs);
                out.push(&**rhs);
            }
            Expr::IsNull { operand, .. } => out.push(&**operand),
            Expr::FunctionCall { args, .. } => out.extend(args.iter()),
            Expr::Case {
                operand,
                whens,
                else_expr,
                ..
            } => {
                out.extend(operand.iter().map(|b| &**b));
                for (condition, value) in whens {
                    out.push(condition);
                    out.push(value);
                }
                out.extend(else_expr.iter().map(|b| &**b));
            }
            Expr::ListLiteral { items, .. } => out.extend(items.iter()),
            Expr::ListComprehension {
                list,
                where_clause,
                map,
                ..
            } => {
                out.push(&**list);
                out.extend(where_clause.iter().map(|b| &**b));
                out.extend(map.iter().map(|b| &**b));
            }
            Expr::Quantifier {
                list, predicate, ..
            } => {
                out.push(&**list);
                out.push(&**predicate);
            }
            Expr::Reduce {
                init, list, expr, ..
            } => {
                out.push(&**init);
                out.push(&**list);
                out.push(&**expr);
            }
            Expr::MapLiteral { entries, .. } => out.extend(entries.iter().map(|(_, v)| v)),
            Expr::Index { base, index, .. } => {
                out.push(&**base);
                out.push(&**index);
            }
            Expr::Slice { base, from, to, .. } => {
                out.push(&**base);
                out.extend(from.iter().map(|b| &**b));
                out.extend(to.iter().map(|b| &**b));
            }
            Expr::PatternPredicate { pattern, .. } => {
                out.extend(pattern.start.properties.iter());
                for (rel, node) in &pattern.steps {
                    out.extend(rel.properties.iter());
                    out.extend(node.properties.iter());
                }
            }
            Expr::HasLabels { subject, .. } => out.push(&**subject),
            Expr::PatternComprehension {
                pattern,
                where_clause,
                map,
                ..
            } => {
                out.extend(pattern.start.properties.iter());
                for (rel, node) in &pattern.steps {
                    out.extend(rel.properties.iter());
                    out.extend(node.properties.iter());
                }
                out.extend(where_clause.iter().map(|b| &**b));
                out.push(&**map);
            }
        }
        out
    }

    /// Move every direct child expression out of `self`, leaving cheap
    /// placeholders behind. Used by the iterative `Drop`. Keep in step
    /// with [`Expr::children`].
    fn take_children(&mut self, out: &mut Vec<Expr>) {
        fn take_box(boxed: &mut Expr, out: &mut Vec<Expr>) {
            let placeholder = Expr::Literal {
                value: Literal::Null,
                span: Span::default(),
            };
            out.push(std::mem::replace(boxed, placeholder));
        }
        match self {
            Expr::Literal { .. } | Expr::Parameter { .. } | Expr::Variable { .. } => {}
            Expr::Property { base, .. } => take_box(base, out),
            Expr::Unary { operand, .. } => take_box(operand, out),
            Expr::Binary { lhs, rhs, .. } => {
                take_box(lhs, out);
                take_box(rhs, out);
            }
            Expr::IsNull { operand, .. } => take_box(operand, out),
            Expr::FunctionCall { args, .. } => out.append(args),
            Expr::Case {
                operand,
                whens,
                else_expr,
                ..
            } => {
                if let Some(boxed) = operand {
                    take_box(boxed, out);
                }
                for (condition, value) in whens.drain(..) {
                    out.push(condition);
                    out.push(value);
                }
                if let Some(boxed) = else_expr {
                    take_box(boxed, out);
                }
            }
            Expr::ListLiteral { items, .. } => out.append(items),
            Expr::ListComprehension {
                list,
                where_clause,
                map,
                ..
            } => {
                take_box(list, out);
                if let Some(boxed) = where_clause {
                    take_box(boxed, out);
                }
                if let Some(boxed) = map {
                    take_box(boxed, out);
                }
            }
            Expr::Quantifier {
                list, predicate, ..
            } => {
                take_box(list, out);
                take_box(predicate, out);
            }
            Expr::Reduce {
                init, list, expr, ..
            } => {
                take_box(init, out);
                take_box(list, out);
                take_box(expr, out);
            }
            Expr::MapLiteral { entries, .. } => {
                out.extend(entries.drain(..).map(|(_, v)| v));
            }
            Expr::Index { base, index, .. } => {
                take_box(base, out);
                take_box(index, out);
            }
            Expr::Slice { base, from, to, .. } => {
                take_box(base, out);
                if let Some(boxed) = from {
                    take_box(boxed, out);
                }
                if let Some(boxed) = to {
                    take_box(boxed, out);
                }
            }
            Expr::PatternPredicate { pattern, .. } => {
                out.extend(pattern.start.properties.take());
                for (rel, node) in &mut pattern.steps {
                    out.extend(rel.properties.take());
                    out.extend(node.properties.take());
                }
            }
            Expr::HasLabels { subject, .. } => take_box(subject, out),
            Expr::PatternComprehension {
                pattern,
                where_clause,
                map,
                ..
            } => {
                out.extend(pattern.start.properties.take());
                for (rel, node) in &mut pattern.steps {
                    out.extend(rel.properties.take());
                    out.extend(node.properties.take());
                }
                if let Some(boxed) = where_clause {
                    take_box(boxed, out);
                }
                take_box(map, out);
            }
        }
    }
}

/// `Expr` trees can be arbitrarily deep in the operator-chain dimension
/// during parsing (the post-parse depth check rejects them, but they must
/// still be torn down). The derived recursive drop glue would overflow the
/// stack on such transients, so drop iteratively via a worklist.
impl Drop for Expr {
    fn drop(&mut self) {
        let mut stack = Vec::new();
        self.take_children(&mut stack);
        while let Some(mut expr) = stack.pop() {
            expr.take_children(&mut stack);
            // `expr` now has no children; its own drop at the end of this
            // iteration finds nothing to recurse into.
        }
    }
}

/// Structural size of a path pattern: every node and step, with its labels
/// and relationship types. Counted because the chain
/// desugar clones patterns wholesale (see [`Expr::allocated_size`]).
fn pattern_size(pattern: &PathPattern) -> usize {
    // Labels and types weigh their byte lengths, not 1 each: a cloned
    // pattern carries its name strings, and unit-counting them leaves the
    // same payload gap allocated_size had for literals (acetone-7qw.8).
    let name_bytes = |names: &[String]| names.iter().map(|s| 1 + s.len()).sum::<usize>();
    // Pattern variables are unbounded identifiers cloned with the pattern
    // (PR #242 review blocker 1).
    let var_bytes = |v: &Option<String>| v.as_ref().map_or(0, String::len);
    // As in `allocated_size`, every field is named, so that a new one has to
    // be weighed.
    let node_size = |node: &NodePattern| {
        let NodePattern {
            variable,
            labels,
            properties,
            span: _,
        } = node;
        1 + var_bytes(variable) + name_bytes(labels) + properties.iter().count()
    };
    let rel_size = |rel: &RelPattern| {
        let RelPattern {
            variable,
            types,
            direction: _,
            var_length: _,
            properties,
            span: _,
        } = rel;
        1 + var_bytes(variable) + name_bytes(types) + properties.iter().count()
    };
    let PathPattern {
        variable,
        start,
        steps,
        span: _,
    } = pattern;
    let mut n = node_size(start).saturating_add(var_bytes(variable));
    for (rel, node) in steps {
        n = n.saturating_add(rel_size(rel));
        n = n.saturating_add(node_size(node));
    }
    n
}

impl Query {
    /// Maximum expression nesting depth anywhere in the query, computed
    /// iteratively (no recursion, whatever the shape). The parser rejects
    /// queries deeper than its `MAX_AST_DEPTH`, so consumers (binder,
    /// planner, Drop) may rely on the bound.
    pub fn depth(&self) -> usize {
        self.deepest().map_or(0, |(depth, _)| depth)
    }

    /// The depth of the most deeply nested expression, and where the whole
    /// expression it belongs to stands.
    pub(crate) fn deepest(&self) -> Option<(usize, Span)> {
        let mut roots: Vec<&Expr> = Vec::new();
        for clause in &self.clauses {
            match clause {
                Clause::Match(m) => {
                    for pattern in &m.patterns {
                        roots.extend(pattern.start.properties.iter());
                        for (rel, node) in &pattern.steps {
                            roots.extend(rel.properties.iter());
                            roots.extend(node.properties.iter());
                        }
                    }
                    roots.extend(m.where_clause.iter());
                }
                Clause::Create(c) => {
                    for pattern in &c.patterns {
                        roots.extend(pattern.start.properties.iter());
                        for (rel, node) in &pattern.steps {
                            roots.extend(rel.properties.iter());
                            roots.extend(node.properties.iter());
                        }
                    }
                }
                Clause::Set(c) => {
                    for item in &c.items {
                        match item {
                            SetItem::Property { value, .. }
                            | SetItem::Replace { value, .. }
                            | SetItem::Merge { value, .. } => roots.push(value),
                            SetItem::AddLabels { .. } => {}
                        }
                    }
                }
                Clause::Remove(_) => {}
                Clause::Delete(c) => roots.extend(c.targets.iter()),
                Clause::Merge(c) => {
                    roots.extend(c.pattern.start.properties.iter());
                    for (rel, node) in &c.pattern.steps {
                        roots.extend(rel.properties.iter());
                        roots.extend(node.properties.iter());
                    }
                    for item in c.on_create.iter().chain(&c.on_match) {
                        match item {
                            SetItem::Property { value, .. }
                            | SetItem::Replace { value, .. }
                            | SetItem::Merge { value, .. } => roots.push(value),
                            SetItem::AddLabels { .. } => {}
                        }
                    }
                }
                Clause::Unwind(u) => roots.push(&u.expr),
                Clause::With(p) | Clause::Return(p) => {
                    for item in &p.items {
                        if let ProjectionItem::Expr { expr, .. } = item {
                            roots.push(expr);
                        }
                    }
                    roots.extend(p.order_by.iter().map(|s| &s.expr));
                    roots.extend(p.skip.iter());
                    roots.extend(p.limit.iter());
                    roots.extend(p.where_clause.iter());
                }
                Clause::Call(c) => {
                    roots.extend(c.args.iter());
                    roots.extend(c.where_clause.iter());
                }
            }
        }
        let mut max: Option<(usize, Span)> = None;
        let mut stack: Vec<(&Expr, usize)> = Vec::new();
        for root in roots {
            stack.push((root, 1));
            while let Some((expr, depth)) = stack.pop() {
                if max.is_none_or(|(deepest, _)| depth > deepest) {
                    max = Some((depth, root.span()));
                }
                for child in expr.children() {
                    stack.push((child, depth + 1));
                }
            }
        }
        max
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Null,
    Boolean(bool),
    Integer(i64),
    Float(f64),
    String(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuantifierKind {
    All,
    Any,
    None,
    Single,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Not,
    Minus,
    Plus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Or,
    Xor,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    In,
    StartsWith,
    EndsWith,
    Contains,
    RegexMatch,
}
