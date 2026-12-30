//! Applying a `WHERE` while its `MATCH` is still being searched (ADR-0104).
//!
//! Each conjunct is evaluated once, as soon as the match has bound every
//! variable of the clause that it reads, and a match it does not hold for
//! goes no further. So a condition on one node is not repeated for each
//! combination with the others.
//!
//! A conjunct evaluated early may meet an error that the `WHERE` as written
//! would not, because one before it, not yet evaluated, would have been
//! false. Such an error is put aside, and the whole `WHERE` decides at the
//! end. An early conjunct therefore never raises an error of its own, though
//! it may spare the match one that a later conjunct would have raised.

use crate::bind::bound::{BoundExpr, VarId};
use crate::bind::hints::conjuncts;
use crate::exec::eval::{EvalCtx, ExecError, eval, truth};
use crate::exec::run::MatchState;

/// How many conjuncts are looked at before the end of the clause. The rest
/// wait for it, so that a long `WHERE` costs each step no more than this.
const EARLY: usize = 64;

/// How many variables an early conjunct may wait for, for the same reason.
const WAITS: usize = 8;

/// Which of the first [`EARLY`] conjuncts a match has been through.
#[derive(Clone, Copy, Default)]
pub(crate) struct Settled {
    /// Found true.
    holds: u64,
    /// Could not be evaluated.
    failed: u64,
}

/// A point at which conjuncts can be applied.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum When {
    /// A node or relationship has just been bound.
    Bound,
    /// A whole pattern has been matched, and there are more in the clause.
    PatternEnds,
}

/// What an early conjunct waits for.
struct Wait {
    vars: Vec<VarId>,
    /// Whether it walks a pattern or a list, or makes a range, which costs too
    /// much to do for each step of a match that may come to nothing.
    walks: bool,
}

/// The `WHERE` of one `MATCH` or pattern comprehension.
pub(crate) struct Filter<'w> {
    whole: Option<&'w BoundExpr>,
    pub(crate) conjuncts: Vec<&'w BoundExpr>,
    /// For each of the first conjuncts, what it waits for, or `None` where
    /// it is left to the end.
    early: Vec<Option<Wait>>,
}

impl<'w> Filter<'w> {
    /// No condition.
    pub(crate) fn none() -> Filter<'w> {
        Filter::at_the_end(None)
    }

    /// A condition that is applied only to whole matches.
    pub(crate) fn at_the_end(whole: Option<&'w BoundExpr>) -> Filter<'w> {
        Filter {
            whole,
            conjuncts: conjuncts(whole),
            early: Vec::new(),
        }
    }

    /// The `WHERE` of a clause whose patterns name `clause_vars`.
    pub(crate) fn new(whole: Option<&'w BoundExpr>, clause_vars: &[VarId]) -> Filter<'w> {
        let mut filter = Filter::at_the_end(whole);
        if filter.conjuncts.is_empty() {
            return filter;
        }
        let clause_vars = clause_vars.iter().copied().collect();
        filter.early = filter
            .conjuncts
            .iter()
            .take(EARLY)
            .map(|conjunct| wait(conjunct, &clause_vars))
            .collect();
        filter
    }

    /// Apply to `state` the conjuncts that have come due. False if one of
    /// them does not hold.
    pub(crate) fn allows(
        &self,
        state: &mut MatchState,
        when: When,
        ctx: &EvalCtx,
    ) -> Result<bool, ExecError> {
        for (index, wait) in self.early.iter().enumerate() {
            let bit = 1u64 << index;
            let Some(wait) = wait else { continue };
            if (state.settled.holds | state.settled.failed) & bit != 0
                || (wait.walks && !self.may_walk(index, state, when))
                || !wait.vars.iter().all(|var| state.row.contains(*var))
            {
                continue;
            }
            match self.holds(index, state, ctx) {
                Ok(true) => state.settled.holds |= bit,
                Ok(false) => return Ok(false),
                Err(e @ ExecError::ResourceExceeded { .. }) => return Err(e),
                Err(_) => state.settled.failed |= bit,
            }
        }
        Ok(true)
    }

    /// Whether a costly conjunct may be evaluated yet: once a pattern has
    /// ended, and every conjunct written before it holds. One of those may be
    /// there to guard it.
    fn may_walk(&self, index: usize, state: &MatchState, when: When) -> bool {
        let before = (1u64 << index) - 1;
        when == When::PatternEnds && state.settled.holds & before == before
    }

    fn holds(&self, index: usize, state: &MatchState, ctx: &EvalCtx) -> Result<bool, ExecError> {
        let conjunct = self.conjuncts[index];
        let mark = ctx.governor.held();
        let held = eval(conjunct, &state.row, ctx).and_then(|v| truth(&v, conjunct.span()));
        if held.is_err() {
            // An evaluation that fails leaves counted what it had in hand, and
            // the caller may put the error aside and go on.
            ctx.governor.settle(mark, 0)?;
        }
        Ok(held? == Some(true))
    }

    /// Whether the `WHERE` holds for a whole match: what [`Self::allows`] did
    /// not settle, in written order.
    pub(crate) fn passes(&self, state: &MatchState, ctx: &EvalCtx) -> Result<bool, ExecError> {
        let Some(whole) = self.whole else {
            return Ok(true);
        };
        let left = |index: usize| index >= EARLY || state.settled.holds & (1 << index) == 0;
        for index in (0..self.conjuncts.len()).filter(|index| left(*index)) {
            match self.holds(index, state, ctx) {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(e @ ExecError::ResourceExceeded { .. }) => return Err(e),
                // Whatever the WHERE as written makes of it, which may be an
                // error that names a larger part of it.
                Err(_) => {
                    return Ok(truth(&eval(whole, &state.row, ctx)?, whole.span())? == Some(true));
                }
            }
        }
        Ok(true)
    }
}

/// Whether `expr` reads any of `vars`.
pub(crate) fn reads_any(expr: &BoundExpr, vars: &std::collections::HashSet<VarId>) -> bool {
    !vars.is_empty() && wait(expr, vars).is_none_or(|wait| !wait.vars.is_empty())
}

/// What `conjunct` waits for, or `None` if that is too much to check at each
/// step.
fn wait(conjunct: &BoundExpr, clause_vars: &std::collections::HashSet<VarId>) -> Option<Wait> {
    let mut wait = Wait {
        vars: Vec::new(),
        walks: false,
    };
    // Variables the clause does not name are bound before it, or belong to a
    // comprehension.
    let read = |var: VarId, wait: &mut Wait| {
        if clause_vars.contains(&var) && !wait.vars.contains(&var) {
            wait.vars.push(var);
        }
        wait.vars.len() <= WAITS
    };
    let mut stack = vec![conjunct];
    while let Some(expr) = stack.pop() {
        match expr {
            BoundExpr::Literal { .. } | BoundExpr::Parameter { .. } => {}
            BoundExpr::Variable { id, .. } => {
                if !read(*id, &mut wait) {
                    return None;
                }
            }
            BoundExpr::Property { base, .. } => stack.push(base),
            BoundExpr::Unary { operand, .. } | BoundExpr::IsNull { operand, .. } => {
                stack.push(operand);
            }
            BoundExpr::HasLabels { subject, .. } => stack.push(subject),
            BoundExpr::Binary { lhs, rhs, .. } => stack.extend([&**lhs, &**rhs]),
            BoundExpr::Function { def, args, .. } => {
                wait.walks |= def.name == "range";
                stack.extend(args);
            }
            BoundExpr::Aggregate { arg, .. } => stack.extend(arg.as_deref()),
            BoundExpr::ListLiteral { items, .. } => stack.extend(items),
            BoundExpr::MapLiteral { entries, .. } => {
                stack.extend(entries.iter().map(|(_, value)| value));
            }
            BoundExpr::Index { base, index, .. } => stack.extend([&**base, &**index]),
            BoundExpr::Slice { base, from, to, .. } => {
                stack.push(base);
                stack.extend(from.as_deref());
                stack.extend(to.as_deref());
            }
            BoundExpr::Case {
                operand,
                whens,
                else_expr,
                ..
            } => {
                stack.extend(operand.as_deref());
                stack.extend(whens.iter().flat_map(|(when, then)| [when, then]));
                stack.extend(else_expr.as_deref());
            }
            BoundExpr::ListComprehension {
                list,
                where_clause,
                map,
                ..
            } => {
                wait.walks = true;
                stack.push(list);
                stack.extend(where_clause.as_deref());
                stack.extend(map.as_deref());
            }
            BoundExpr::Quantifier {
                list, predicate, ..
            } => {
                wait.walks = true;
                stack.extend([&**list, &**predicate]);
            }
            BoundExpr::Reduce {
                init, list, expr, ..
            } => {
                wait.walks = true;
                stack.extend([&**init, &**list, &**expr]);
            }
            BoundExpr::PatternPredicate { pattern, .. } => {
                wait.walks = true;
                if !pattern_reads(pattern, &mut stack, |var| read(var, &mut wait)) {
                    return None;
                }
            }
            BoundExpr::PatternComprehension {
                pattern,
                where_clause,
                map,
                ..
            } => {
                wait.walks = true;
                if !pattern_reads(pattern, &mut stack, |var| read(var, &mut wait)) {
                    return None;
                }
                stack.extend(where_clause.as_deref());
                stack.push(map);
            }
        }
    }
    Some(wait)
}

/// Put `pattern`'s property maps on `stack` and give `read` its variables,
/// until it returns false.
fn pattern_reads<'e>(
    pattern: &'e crate::bind::bound::BoundPathPattern,
    stack: &mut Vec<&'e BoundExpr>,
    read: impl FnMut(VarId) -> bool,
) -> bool {
    let nodes = std::iter::once(&pattern.start).chain(pattern.steps.iter().map(|(_, node)| node));
    let rels = pattern.steps.iter().map(|(rel, _)| rel);
    stack.extend(nodes.clone().filter_map(|node| node.properties.as_ref()));
    stack.extend(rels.clone().filter_map(|rel| rel.properties.as_ref()));
    nodes
        .filter_map(|node| node.var)
        .chain(rels.filter_map(|rel| rel.var))
        .all(read)
}
