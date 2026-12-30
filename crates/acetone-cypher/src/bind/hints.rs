//! Which lookups could serve a pattern's nodes (ADR-0100).
//!
//! The binder finds, for each node position, the equalities and ranges that
//! pin its properties, whether they are written in the pattern's own map or
//! in the `WHERE`, and attaches a hint for each key or index they cover. A
//! hint says where a value is written, not what it is: the executor evaluates
//! it for each incoming row, once every variable it reads is bound.
//!
//! A hint only narrows the candidates. The pattern and the `WHERE` still
//! judge every one of them, so a hint that is missed costs time and never an
//! answer.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::ast::BinaryOp;
use crate::bind::bound::{
    BoundExpr, BoundNodePattern, BoundPathPattern, IndexHint, Pin, PinPlace, VarId,
};
use crate::bind::catalogue::Catalogue;

/// How many pins one property keeps. A property is seldom pinned twice, and
/// a limit keeps binding linear in the query's length.
const PINS_PER_PROPERTY: usize = 4;

/// How many range hints one node keeps, for the same reason.
const RANGES_PER_NODE: usize = 4;

/// How many different variables a pinned value may read.
const PIN_READS: usize = 8;

/// How many different variables a property map may read before a pattern is
/// walked in written order without looking further.
const MAP_READS: usize = 64;

/// The parts of a `WHERE` that must each hold, in written order.
pub(crate) fn conjuncts(where_clause: Option<&BoundExpr>) -> Vec<&BoundExpr> {
    let mut out = Vec::new();
    let mut stack: Vec<&BoundExpr> = where_clause.into_iter().collect();
    while let Some(expr) = stack.pop() {
        match expr {
            BoundExpr::Binary {
                op: BinaryOp::And,
                lhs,
                rhs,
                ..
            } => {
                stack.push(rhs);
                stack.push(lhs);
            }
            other => out.push(other),
        }
    }
    out
}

/// The variables `expr` reads, or `None` if it is a kind that is not worth
/// evaluating for a lookup, or reads too many.
fn reads(expr: &BoundExpr, most: usize) -> Option<Vec<VarId>> {
    let mut out: Vec<VarId> = Vec::new();
    let mut stack = vec![expr];
    while let Some(expr) = stack.pop() {
        match expr {
            BoundExpr::Literal { .. } | BoundExpr::Parameter { .. } => {}
            BoundExpr::Variable { id, .. } => {
                if !out.contains(id) {
                    if out.len() == most {
                        return None;
                    }
                    out.push(*id);
                }
            }
            BoundExpr::Property { base, .. } => stack.push(base),
            BoundExpr::Unary { operand, .. } => stack.push(operand),
            BoundExpr::Binary { lhs, rhs, .. } => stack.extend([&**lhs, &**rhs]),
            BoundExpr::Function { args, .. } => stack.extend(args),
            BoundExpr::ListLiteral { items, .. } => stack.extend(items),
            BoundExpr::MapLiteral { entries, .. } => {
                stack.extend(entries.iter().map(|(_, value)| value));
            }
            BoundExpr::Index { base, index, .. } => stack.extend([&**base, &**index]),
            _ => return None,
        }
    }
    Some(out)
}

/// The pins and bounds found for one variable's properties.
#[derive(Default)]
struct Found {
    equal: BTreeMap<String, Vec<Pin>>,
    lower: BTreeMap<String, Vec<(Pin, bool)>>,
    upper: BTreeMap<String, Vec<(Pin, bool)>>,
}

/// Keep `pin`, the ones that read nothing first: they hold for every row.
fn keep(pins: &mut Vec<Pin>, pin: Pin) {
    if !pins.contains(&pin) {
        let at = if pin.reads.is_empty() {
            pins.iter().take_while(|p| p.reads.is_empty()).count()
        } else {
            pins.len()
        };
        pins.insert(at, pin);
        pins.truncate(PINS_PER_PROPERTY);
    }
}

/// `var.property`, if that is what `expr` is.
fn property_of(expr: &BoundExpr) -> Option<(VarId, &str)> {
    match expr {
        BoundExpr::Property { base, key, .. } => match &**base {
            BoundExpr::Variable { id, .. } => Some((*id, key)),
            _ => None,
        },
        _ => None,
    }
}

/// What the `WHERE` pins, by variable.
fn where_pins(where_clause: Option<&BoundExpr>) -> HashMap<VarId, Found> {
    let mut found: HashMap<VarId, Found> = HashMap::new();
    for (index, conjunct) in conjuncts(where_clause).into_iter().enumerate() {
        let BoundExpr::Binary { op, lhs, rhs, .. } = conjunct else {
            continue;
        };
        // Each side in turn as the property, the other as its value.
        for (target, value, on_left) in [(lhs, rhs, false), (rhs, lhs, true)] {
            let Some((var, property)) = property_of(target) else {
                continue;
            };
            let list = *op == BinaryOp::In;
            if list && on_left {
                continue; // `x IN n.list` pins nothing
            }
            let is_lower = match op {
                BinaryOp::Eq | BinaryOp::In => None,
                BinaryOp::Gt | BinaryOp::Ge => Some(!on_left),
                BinaryOp::Lt | BinaryOp::Le => Some(on_left),
                _ => continue,
            };
            let Some(reads) = reads(value, PIN_READS) else {
                continue;
            };
            // The variable's own properties are what is being looked up.
            if reads.contains(&var) {
                continue;
            }
            let pin = Pin {
                place: PinPlace::Where {
                    conjunct: index,
                    on_left,
                },
                list,
                reads,
            };
            let found = found.entry(var).or_default();
            match is_lower {
                None => keep(found.equal.entry(property.to_owned()).or_default(), pin),
                Some(is_lower) => {
                    let side = if is_lower {
                        &mut found.lower
                    } else {
                        &mut found.upper
                    };
                    let bounds = side.entry(property.to_owned()).or_default();
                    if bounds.len() < PINS_PER_PROPERTY {
                        let inclusive = matches!(op, BinaryOp::Ge | BinaryOp::Le);
                        bounds.push((pin, inclusive));
                    }
                }
            }
        }
    }
    found
}

/// Attach to each pattern the hints its nodes' own maps and `where_clause`
/// give, and note what its maps read of the pattern itself.
pub(super) fn attach(
    patterns: &mut [BoundPathPattern],
    where_clause: Option<&BoundExpr>,
    catalogue: &Catalogue,
) {
    let mut found = where_pins(where_clause);
    for pattern in patterns {
        pattern.own_reads = own_reads(pattern);
        let nodes = std::iter::once(&mut pattern.start)
            .chain(pattern.steps.iter_mut().map(|(_, node)| node));
        for node in nodes {
            let [label] = node.labels.as_slice() else {
                continue;
            };
            // Once a variable is bound, later mentions of it need no lookup.
            let found = node.var.and_then(|var| found.remove(&var));
            node.index_hints = hints(node, label, found.unwrap_or_default(), catalogue);
        }
    }
}

fn hints(
    node: &BoundNodePattern,
    label: &str,
    found: Found,
    catalogue: &Catalogue,
) -> Vec<IndexHint> {
    let mut out = Vec::new();
    let mut pins = found.equal;
    if let Some(BoundExpr::MapLiteral { entries, .. }) = &node.properties {
        // A map keeps the last value of a property written twice.
        let last: BTreeMap<&String, usize> = entries
            .iter()
            .enumerate()
            .map(|(index, (property, _))| (property, index))
            .collect();
        for (property, index) in last {
            let value = &entries[index].1;
            if let Some(reads) = reads(value, PIN_READS) {
                let pin = Pin {
                    place: PinPlace::Inline(index),
                    list: false,
                    reads,
                };
                keep(pins.entry(property.clone()).or_default(), pin);
            }
        }
    }
    let gather = |properties: &[String]| -> Option<Vec<Vec<Pin>>> {
        properties.iter().map(|p| pins.get(p).cloned()).collect()
    };
    // Only a whole key can be looked up. A partial one gives no hint, so that
    // it does not displace an index that could serve.
    if let Some(def) = catalogue.label(label)
        && !def.key().is_empty()
        && let Some(pins) = gather(def.key())
    {
        out.push(IndexHint::KeySeek {
            label: label.to_owned(),
            key: def.key().to_vec(),
            pins,
        });
    }
    // The index covering most pins, and the one covering most of those that
    // hold for any row: the first may read a variable not bound yet.
    let all: Vec<&str> = pins.keys().map(String::as_str).collect();
    let constant: Vec<&str> = pins
        .iter()
        .filter(|(_, pins)| pins.iter().any(|pin| pin.reads.is_empty()))
        .map(|(property, _)| property.as_str())
        .collect();
    let mut named: HashSet<&str> = HashSet::new();
    for pinned in [&all, &constant] {
        if let Some((name, def)) = catalogue.seek_index_on(label, pinned)
            && named.insert(name)
            && let Some(pins) = gather(def.properties())
        {
            out.push(IndexHint::IndexSeek {
                name: name.to_owned(),
                label: label.to_owned(),
                properties: def.properties().to_vec(),
                pins,
            });
        }
    }
    let ranged: std::collections::BTreeSet<&String> =
        found.lower.keys().chain(found.upper.keys()).collect();
    let mut ranges = 0;
    for property in ranged {
        if ranges == RANGES_PER_NODE {
            break;
        }
        if let Some((name, _)) = catalogue.index_on(label, property)
            && !named.contains(name)
        {
            ranges += 1;
            out.push(IndexHint::IndexRange {
                name: name.to_owned(),
                label: label.to_owned(),
                property: property.clone(),
                lower: found.lower.get(property).cloned().unwrap_or_default(),
                upper: found.upper.get(property).cloned().unwrap_or_default(),
            });
        }
    }
    out
}

/// The variables the pattern's property maps read that the pattern itself
/// names, or `None` if that cannot be told. Until all of them are bound, the
/// pattern can only be walked in written order.
fn own_reads(pattern: &BoundPathPattern) -> Option<Vec<VarId>> {
    let maps = || {
        std::iter::once(&pattern.start.properties)
            .chain(
                pattern
                    .steps
                    .iter()
                    .flat_map(|(rel, node)| [&rel.properties, &node.properties]),
            )
            .flatten()
    };
    if maps().next().is_none() {
        return Some(Vec::new());
    }
    let named: HashSet<VarId> = pattern
        .path_var
        .into_iter()
        .chain(pattern.start.var)
        .chain(
            pattern
                .steps
                .iter()
                .flat_map(|(rel, node)| [rel.var, node.var])
                .flatten(),
        )
        .collect();
    let mut out = HashSet::new();
    for map in maps() {
        out.extend(
            reads(map, MAP_READS)?
                .into_iter()
                .filter(|var| named.contains(var)),
        );
    }
    let mut out: Vec<VarId> = out.into_iter().collect();
    out.sort_unstable_by_key(|var| var.0);
    Some(out)
}
