//! Where a pattern's match starts, and which way it goes from there
//! (ADR-0100).

use std::collections::HashSet;

use crate::ast::Direction;
use crate::bind::bound::*;
use crate::exec::eval::{EvalCtx, ExecError, Row, eval_held};
use crate::exec::source::{CANDIDATE_FLOOR, SeekProbe};
use crate::exec::value::{NodeValue, Value};

/// The `at`-th node of `pattern`, counted from its left end.
pub(super) fn node_at(pattern: &BoundPathPattern, at: usize) -> &BoundNodePattern {
    match at.checked_sub(1) {
        None => &pattern.start,
        Some(step) => &pattern.steps[step].1,
    }
}

/// The order in which a pattern's steps are walked from its anchor: to the
/// right end first, then from the anchor to the left end.
#[derive(Clone, Copy)]
pub(super) struct Walk<'p> {
    pub(super) pattern: &'p BoundPathPattern,
    /// The anchor's position among the pattern's nodes.
    pub(super) anchor: usize,
}

/// One step of a [`Walk`].
pub(super) struct Step<'p> {
    pub(super) rel: &'p BoundRelPattern,
    pub(super) to: &'p BoundNodePattern,
    /// The direction to expand in, as seen from the node the step leaves.
    pub(super) direction: Direction,
    /// Whether the step goes against the written order.
    pub(super) leftwards: bool,
    /// Whether it leaves from the anchor rather than from the step before.
    pub(super) from_anchor: bool,
}

impl<'p> Walk<'p> {
    pub(super) fn step(&self, at: usize) -> Option<Step<'p>> {
        let steps = &self.pattern.steps;
        let rightwards = steps.len() - self.anchor;
        if at < rightwards {
            let (rel, to) = &steps[self.anchor + at];
            return Some(Step {
                rel,
                to,
                direction: rel.direction,
                leftwards: false,
                from_anchor: at == 0,
            });
        }
        let to = self.anchor.checked_sub(at - rightwards + 1)?;
        let rel = &steps[to].0;
        Some(Step {
            rel,
            to: node_at(self.pattern, to),
            direction: match rel.direction {
                Direction::Out => Direction::In,
                Direction::In => Direction::Out,
                Direction::Undirected => Direction::Undirected,
            },
            leftwards: true,
            from_anchor: at == rightwards,
        })
    }
}

/// How the nodes at the anchor are found.
pub(super) enum Found {
    /// The row already binds the anchor to this node.
    Bound(NodeValue),
    /// The row binds the anchor to something that is not a node.
    Nothing,
    /// A lookup gave these candidates.
    Candidates(Vec<NodeValue>),
    /// No lookup serves: scan the anchor's labels.
    Scan,
}

/// Choose the node `pattern` is matched from, for one incoming row: the
/// leftmost one the row binds, else the one whose lookup is smallest, else
/// the leftmost one with a label. `conjuncts` are those of the `WHERE` that
/// the pattern's hints were made with.
pub(super) fn choose(
    pattern: &BoundPathPattern,
    conjuncts: &[&BoundExpr],
    row: &Row,
    ctx: &EvalCtx,
) -> Result<(usize, Found), ExecError> {
    let bound = |at: usize| -> Option<Found> {
        let var = node_at(pattern, at).var?;
        row.contains(var).then(|| match row.get_ref(var) {
            Value::Node(node) => Found::Bound(node.clone()),
            _ => Found::Nothing,
        })
    };
    // A map that reads a variable of its own pattern needs that variable
    // bound first, and only the written order promises it.
    let any_node = pattern
        .own_reads
        .as_ref()
        .is_some_and(|reads| reads.iter().all(|var| row.contains(*var)));
    let nodes = if any_node { pattern.steps.len() + 1 } else { 1 };
    if let Some((at, found)) = (0..nodes).find_map(|at| Some((at, bound(at)?))) {
        return Ok((at, found));
    }

    // The values being looked up count until a start is chosen.
    let mark = ctx.governor.held();
    let found = look_up(pattern, nodes, conjuncts, row, ctx)?;
    ctx.governor.settle(mark, 0)?;
    if let Some((at, nodes)) = found {
        return Ok((at, Found::Candidates(nodes)));
    }
    let at = (0..nodes)
        .find(|at| !node_at(pattern, *at).labels.is_empty())
        .unwrap_or(0);
    Ok((at, Found::Scan))
}

/// The candidates of the smallest lookup among the first `nodes` nodes, and
/// which node they are for.
fn look_up(
    pattern: &BoundPathPattern,
    nodes: usize,
    conjuncts: &[&BoundExpr],
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Option<(usize, Vec<NodeValue>)>, ExecError> {
    let mut lookups: Vec<(usize, Lookup)> = Vec::new();
    for at in 0..nodes {
        let node = node_at(pattern, at);
        for hint in &node.index_hints {
            let Some(lookup) = resolve(hint, node, conjuncts, row, ctx)? else {
                continue;
            };
            // One whole key is the smallest lookup there is. It declines if
            // the key is not there.
            if lookup.is_one_key() {
                if let Some(nodes) = lookup.run(ctx)? {
                    return Ok(Some((at, nodes)));
                }
                continue;
            }
            lookups.push((at, lookup));
        }
    }
    // Size them all before reading any node, and try them smallest first.
    // Those that cannot be sized come last, in hint order. One lookup that is
    // a single probe needs no sizing: the source declines it if it is large.
    let mut order: Vec<(usize, usize)> = Vec::with_capacity(lookups.len());
    for (index, (_, lookup)) in lookups.iter().enumerate() {
        if lookups.len() == 1 && lookup.probes == 1 {
            order.push((0, index));
            continue;
        }
        match lookup.size(ctx)? {
            Some(size) => order.push((size, index)),
            None if lookup.probes == 1 => order.push((usize::MAX, index)),
            None => {}
        }
    }
    order.sort_unstable();
    for (_, index) in order {
        let (at, lookup) = &lookups[index];
        if let Some(nodes) = lookup.run(ctx)? {
            return Ok(Some((*at, nodes)));
        }
    }
    Ok(None)
}

/// A hint with its values for one row. It is one probe for each combination
/// of the listed values, so none where a list is empty.
struct Lookup<'h> {
    hint: &'h IndexHint,
    values: Values,
    probes: usize,
}

enum Values {
    /// For each property, the values it may have.
    Equal(Vec<Vec<Value>>),
    Range {
        lower: Option<(Value, bool)>,
        upper: Option<(Value, bool)>,
    },
}

impl Lookup<'_> {
    fn is_one_key(&self) -> bool {
        self.probes == 1 && matches!(self.hint, IndexHint::KeySeek { .. })
    }

    /// Hand each probe to `f` in turn until it gives `None`, and say whether
    /// all were taken. Only one probe's copy of the values exists at a time.
    fn each(
        &self,
        ctx: &EvalCtx,
        mut f: impl FnMut(&SeekProbe) -> Option<()>,
    ) -> Result<bool, ExecError> {
        for index in 0..self.probes {
            let mark = ctx.governor.held();
            ctx.governor.poll_clock()?;
            let probe = self.probe(index, ctx)?;
            let taken = f(&probe);
            ctx.governor.settle(mark, 0)?;
            if taken.is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn probe(&self, mut index: usize, ctx: &EvalCtx) -> Result<SeekProbe, ExecError> {
        let mut tuple = Vec::new();
        if let Values::Equal(choices) = &self.values {
            // The last property's values change fastest.
            for values in choices.iter().rev() {
                let value = &values[index % values.len()];
                index /= values.len();
                ctx.governor.hold(value.held_bytes())?;
                tuple.push(value.clone());
            }
            tuple.reverse();
        }
        let (lower, upper) = match &self.values {
            Values::Range { lower, upper } => {
                for (value, _) in lower.iter().chain(upper) {
                    ctx.governor.hold(value.held_bytes())?;
                }
                (lower.clone(), upper.clone())
            }
            Values::Equal(_) => (None, None),
        };
        Ok(match self.hint {
            IndexHint::KeySeek { label, .. } => SeekProbe::Key {
                label: label.clone(),
                values: tuple,
            },
            IndexHint::IndexSeek {
                name, properties, ..
            } => SeekProbe::Index {
                name: name.clone(),
                properties: properties.clone(),
                values: tuple,
            },
            IndexHint::IndexRange { name, property, .. } => SeekProbe::Range {
                name: name.clone(),
                property: property.clone(),
                lower,
                upper,
            },
        })
    }

    /// How many candidates the probes give between them, or `None` if the
    /// source cannot say or they are too many to beat a scan.
    fn size(&self, ctx: &EvalCtx) -> Result<Option<usize>, ExecError> {
        let mut total: usize = 0;
        let mut most = CANDIDATE_FLOOR;
        let all = self.each(ctx, |probe| {
            total = total.saturating_add(ctx.graph.seek_count(probe)?);
            if self.probes > 1 && total > most {
                most = ctx.graph.seek_budget();
                if total > most {
                    return None;
                }
            }
            Some(())
        })?;
        Ok(all.then_some(total))
    }

    /// The nodes the probes give between them, each once, or `None` if any
    /// probe declines.
    fn run(&self, ctx: &EvalCtx) -> Result<Option<Vec<NodeValue>>, ExecError> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let all = self.each(ctx, |probe| {
            let nodes = run_one(probe, ctx)?;
            if self.probes == 1 {
                out = nodes;
                return Some(());
            }
            for node in nodes {
                if seen.insert(node.id.clone()) {
                    out.push(node);
                }
            }
            Some(())
        })?;
        Ok(all.then_some(out))
    }
}

fn run_one(probe: &SeekProbe, ctx: &EvalCtx) -> Option<Vec<NodeValue>> {
    match probe {
        SeekProbe::Key { label, values } => ctx.graph.nodes_by_key(label, values),
        SeekProbe::Index {
            name,
            properties,
            values,
        } => {
            let refs: Vec<&Value> = values.iter().collect();
            ctx.graph.nodes_by_index(name, properties, &refs)
        }
        SeekProbe::Range {
            name,
            property,
            lower,
            upper,
        } => ctx.graph.nodes_by_index_range(
            name,
            property,
            lower.as_ref().map(|(v, i)| (v, *i)),
            upper.as_ref().map(|(v, i)| (v, *i)),
        ),
    }
}

/// `hint` with its values for this row, or `None` if it cannot be used here.
/// The values count as held when this returns.
fn resolve<'h>(
    hint: &'h IndexHint,
    node: &BoundNodePattern,
    conjuncts: &[&BoundExpr],
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Option<Lookup<'h>>, ExecError> {
    if let IndexHint::KeySeek { label, key, .. } = hint
        && !ctx.graph.has_key(label, key)
    {
        return Ok(None);
    }
    let pins = match hint {
        IndexHint::KeySeek { pins, .. } | IndexHint::IndexSeek { pins, .. } => pins,
        IndexHint::IndexRange { lower, upper, .. } => {
            let bound = |bounds: &[(Pin, bool)]| -> Result<Option<Option<(Value, bool)>>, _> {
                let Some((pin, inclusive)) = bounds.iter().find(|(pin, _)| ready(pin, row)) else {
                    return Ok(Some(None));
                };
                Ok::<_, ExecError>(
                    value_of(pin, node, conjuncts, row, ctx)?.map(|v| Some((v, *inclusive))),
                )
            };
            let (Some(lower), Some(upper)) = (bound(lower)?, bound(upper)?) else {
                return Ok(None);
            };
            if lower.is_none() && upper.is_none() {
                return Ok(None);
            }
            return Ok(Some(Lookup {
                hint,
                values: Values::Range { lower, upper },
                probes: 1,
            }));
        }
    };

    let mut choices: Vec<Vec<Value>> = Vec::with_capacity(pins.len());
    let mut probes: usize = 1;
    for pins in pins {
        // One value is a smaller lookup than a list of them.
        let Some(pin) = pins
            .iter()
            .filter(|pin| ready(pin, row))
            .min_by_key(|pin| pin.list)
        else {
            return Ok(None);
        };
        let Some(value) = value_of(pin, node, conjuncts, row, ctx)? else {
            return Ok(None);
        };
        let values = if pin.list {
            let Value::List(items) = value else {
                return Ok(None);
            };
            // Null and NaN equal nothing, so they select nothing.
            items
                .into_iter()
                .filter(|v| {
                    !matches!(v, Value::Null) && !matches!(v, Value::Float(f) if f.is_nan())
                })
                .collect()
        } else {
            vec![value]
        };
        probes = probes.saturating_mul(values.len());
        choices.push(values);
    }
    if probes > 1 {
        if probes > CANDIDATE_FLOOR && probes > ctx.graph.seek_budget() {
            return Ok(None);
        }
        // Each is a lookup of its own, whether or not it finds anything.
        ctx.governor.scan(probes)?;
    }
    Ok(Some(Lookup {
        hint,
        values: Values::Equal(choices),
        probes,
    }))
}

/// Whether the row binds everything the pinned value reads.
fn ready(pin: &Pin, row: &Row) -> bool {
    pin.reads.iter().all(|var| row.contains(*var))
}

/// The pinned value on this row, counted as held. `None` if evaluating it fails: the scan
/// then meets the same error, but only if a candidate gets that far.
fn value_of(
    pin: &Pin,
    node: &BoundNodePattern,
    conjuncts: &[&BoundExpr],
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Option<Value>, ExecError> {
    let expr = match pin.place {
        PinPlace::Inline(index) => match &node.properties {
            Some(BoundExpr::MapLiteral { entries, .. }) => entries.get(index).map(|(_, v)| v),
            _ => None,
        },
        PinPlace::Where { conjunct, on_left } => match conjuncts.get(conjunct) {
            Some(BoundExpr::Binary { lhs, rhs, .. }) => Some(if on_left { &**lhs } else { &**rhs }),
            _ => None,
        },
    };
    let Some(expr) = expr else {
        debug_assert!(false, "a hint names a value its clause does not have");
        return Ok(None);
    };
    let mark = ctx.governor.held();
    match eval_held(expr, row, ctx) {
        Ok(value) => Ok(Some(value)),
        Err(e @ ExecError::ResourceExceeded { .. }) => Err(e),
        Err(_) => {
            ctx.governor.settle(mark, 0)?;
            Ok(None)
        }
    }
}
