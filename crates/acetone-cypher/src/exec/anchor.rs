//! Where a pattern's match starts, and which way it goes from there
//! (ADR-0100).

use std::collections::HashSet;

use crate::ast::Direction;
use crate::bind::bound::*;
use crate::exec::eval::{EvalCtx, ExecError, Row, eval};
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

    let mut lookups: Vec<(usize, Vec<SeekProbe>)> = Vec::new();
    for at in 0..nodes {
        let node = node_at(pattern, at);
        for hint in &node.index_hints {
            let Some(probes) = resolve(hint, node, conjuncts, row, ctx)? else {
                continue;
            };
            // One whole key is the smallest lookup there is. It declines if
            // the key is not there.
            if let [SeekProbe::Key { .. }] = probes.as_slice() {
                if let Some(nodes) = run(&probes, ctx) {
                    return Ok((at, Found::Candidates(nodes)));
                }
                continue;
            }
            lookups.push((at, probes));
        }
    }
    // Size them all before reading any node, and try them smallest first.
    // Those that cannot be sized come last, in hint order. One lookup that is
    // a single probe needs no sizing: the source declines it if it is large.
    let mut order: Vec<(usize, usize)> = Vec::with_capacity(lookups.len());
    for (index, (_, probes)) in lookups.iter().enumerate() {
        if lookups.len() == 1 && probes.len() == 1 {
            order.push((0, index));
            continue;
        }
        match size(probes, ctx) {
            Some(size) => order.push((size, index)),
            None if probes.len() == 1 => order.push((usize::MAX, index)),
            None => {}
        }
    }
    order.sort_unstable();
    for (_, index) in order {
        let (at, probes) = &lookups[index];
        if let Some(nodes) = run(probes, ctx) {
            return Ok((*at, Found::Candidates(nodes)));
        }
    }
    let at = (0..nodes)
        .find(|at| !node_at(pattern, *at).labels.is_empty())
        .unwrap_or(0);
    Ok((at, Found::Scan))
}

/// How many candidates `probes` give between them, or `None` if the source
/// cannot say or they are too many to beat a scan.
fn size(probes: &[SeekProbe], ctx: &EvalCtx) -> Option<usize> {
    let mut total: usize = 0;
    let mut most = CANDIDATE_FLOOR;
    for probe in probes {
        total = total.saturating_add(ctx.graph.seek_count(probe)?);
        if probes.len() > 1 && total > most {
            most = ctx.graph.seek_budget();
            if total > most {
                return None;
            }
        }
    }
    Some(total)
}

/// The nodes `probes` give between them, each once, or `None` if any probe
/// declines.
fn run(probes: &[SeekProbe], ctx: &EvalCtx) -> Option<Vec<NodeValue>> {
    if let [probe] = probes {
        return run_one(probe, ctx);
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for probe in probes {
        for node in run_one(probe, ctx)? {
            if seen.insert(node.id.clone()) {
                out.push(node);
            }
        }
    }
    Some(out)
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

/// The probes `hint` comes to on this row: one for each combination of the
/// listed values, so none at all where a list is empty. `None` if it cannot
/// be used here.
fn resolve(
    hint: &IndexHint,
    node: &BoundNodePattern,
    conjuncts: &[&BoundExpr],
    row: &Row,
    ctx: &EvalCtx,
) -> Result<Option<Vec<SeekProbe>>, ExecError> {
    let pins = match hint {
        IndexHint::KeySeek { pins, .. } | IndexHint::IndexSeek { pins, .. } => pins,
        IndexHint::IndexRange {
            name,
            property,
            lower,
            upper,
            ..
        } => {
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
            return Ok(Some(vec![SeekProbe::Range {
                name: name.clone(),
                property: property.clone(),
                lower,
                upper,
            }]));
        }
    };

    let mut choices: Vec<Vec<Value>> = Vec::with_capacity(pins.len());
    let mut combinations: usize = 1;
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
        combinations = combinations.saturating_mul(values.len());
        choices.push(values);
    }
    if combinations > 1 {
        if combinations > CANDIDATE_FLOOR && combinations > ctx.graph.seek_budget() {
            return Ok(None);
        }
        // Each is a lookup of its own, whether or not it finds anything.
        ctx.governor.scan(combinations)?;
    }
    let mut tuples: Vec<Vec<Value>> = vec![Vec::new()];
    for values in &choices {
        tuples = tuples
            .iter()
            .flat_map(|tuple| {
                values.iter().map(|value| {
                    let mut next = tuple.clone();
                    next.push(value.clone());
                    next
                })
            })
            .collect();
    }
    let probes = tuples
        .into_iter()
        .filter_map(|values| match hint {
            IndexHint::KeySeek { label, .. } => Some(SeekProbe::Key {
                label: label.clone(),
                values,
            }),
            IndexHint::IndexSeek {
                name, properties, ..
            } => Some(SeekProbe::Index {
                name: name.clone(),
                properties: properties.clone(),
                values,
            }),
            // Returned above.
            IndexHint::IndexRange { .. } => None,
        })
        .collect();
    Ok(Some(probes))
}

/// Whether the row binds everything the pinned value reads.
fn ready(pin: &Pin, row: &Row) -> bool {
    pin.reads.iter().all(|var| row.contains(*var))
}

/// The pinned value on this row. `None` if evaluating it fails: the scan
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
    match eval(expr, row, ctx) {
        Ok(value) => Ok(Some(value)),
        Err(e @ ExecError::ResourceExceeded { .. }) => Err(e),
        Err(_) => {
            ctx.governor.settle(mark, 0)?;
            Ok(None)
        }
    }
}
