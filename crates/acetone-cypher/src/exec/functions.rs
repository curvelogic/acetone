//! Implementations of the §5.1 function registry. Arity is validated by
//! the binder; null arguments generally yield null per openCypher.

use crate::exec::eval::ExecError;
use crate::exec::governor::Governor;
use crate::exec::source::GraphSource;
use crate::exec::value::{VALUE_BYTES, Value};
use crate::span::Span;

/// Wrap `items` as a list value after charging its length against the query's
/// collection cap (acetone-fab), the same accounting `range()`/`collect()` do.
/// Used by the list-returning builtins whose result is bounded by an
/// already-resident, already-bounded input (`keys`/`labels` by graph data,
/// `nodes`/`relationships` by a hop-governed path, `tail`/`reverse` by an
/// existing list): building the result is an O(input) transient, so charging
/// after the `.collect()` is sufficient. `split`, whose input is a raw string,
/// charges the part count *before* building instead (see its arm).
fn charged_list(governor: &Governor, items: Vec<Value>) -> Result<Value, ExecError> {
    governor.collection(items.len() as u64)?;
    Ok(Value::List(items))
}

pub fn call(
    name: &str,
    args: Vec<Value>,
    span: Span,
    graph: &dyn GraphSource,
    governor: &Governor,
) -> Result<Value, ExecError> {
    let type_error = |message: String| ExecError::Type { message, span };

    // coalesce is the only function that looks past a null argument.
    if name.eq_ignore_ascii_case("coalesce") {
        return Ok(args
            .into_iter()
            .find(|v| !v.is_null())
            .unwrap_or(Value::Null));
    }
    // range has no null-propagation (its arguments must be integers).
    if !name.eq_ignore_ascii_case("range") && args.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }

    // Each argument is taken once, not copied.
    let args = std::cell::RefCell::new(args);
    let arg = |index: usize| -> Value {
        args.borrow_mut()
            .get_mut(index)
            .map_or(Value::Null, |value| std::mem::replace(value, Value::Null))
    };

    match () {
        _ if name.eq_ignore_ascii_case("abs") => match arg(0) {
            Value::Int(n) => n
                .checked_abs()
                .map(Value::Int)
                .ok_or(ExecError::Overflow { span }),
            Value::Float(x) => Ok(Value::Float(x.abs())),
            other => Err(type_error(format!(
                "abs() needs a number, got {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("ceil") => {
            numeric_to_float(arg(0), span).map(|x| Value::Float(x.ceil()))
        }
        _ if name.eq_ignore_ascii_case("floor") => {
            numeric_to_float(arg(0), span).map(|x| Value::Float(x.floor()))
        }
        _ if name.eq_ignore_ascii_case("round") => {
            // Ties go towards positive infinity, as openCypher has them:
            // round(-2.5) is -2.0. Adding 0.5 and flooring would be wrong
            // just below a tie, where the sum rounds up.
            numeric_to_float(arg(0), span).map(|x| {
                let floor = x.floor();
                Value::Float(if x - floor >= 0.5 { floor + 1.0 } else { floor })
            })
        }
        _ if name.eq_ignore_ascii_case("sqrt") => {
            numeric_to_float(arg(0), span).map(|x| Value::Float(x.sqrt()))
        }
        _ if name.eq_ignore_ascii_case("sign") => match arg(0) {
            Value::Int(n) => Ok(Value::Int(n.signum())),
            Value::Float(x) => Ok(Value::Int(if x > 0.0 {
                1
            } else if x < 0.0 {
                -1
            } else {
                0
            })),
            other => Err(type_error(format!(
                "sign() needs a number, got {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("size") => match arg(0) {
            Value::List(items) => Ok(Value::Int(items.len() as i64)),
            Value::String(s) => Ok(Value::Int(s.chars().count() as i64)),
            Value::Map(map) => Ok(Value::Int(map.len() as i64)),
            other => Err(type_error(format!(
                "size() cannot measure {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("length") => match arg(0) {
            Value::Path(path) => Ok(Value::Int(path.rels.len() as i64)),
            Value::String(s) => Ok(Value::Int(s.chars().count() as i64)),
            Value::List(items) => Ok(Value::Int(items.len() as i64)),
            other => Err(type_error(format!(
                "length() cannot measure {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("head") => match arg(0) {
            Value::List(items) => Ok(items.into_iter().next().unwrap_or(Value::Null)),
            other => Err(type_error(format!(
                "head() needs a list, got {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("last") => match arg(0) {
            Value::List(items) => Ok(items.into_iter().next_back().unwrap_or(Value::Null)),
            other => Err(type_error(format!(
                "last() needs a list, got {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("tail") => match arg(0) {
            Value::List(items) => charged_list(governor, items.into_iter().skip(1).collect()),
            other => Err(type_error(format!(
                "tail() needs a list, got {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("reverse") => match arg(0) {
            Value::List(mut items) => {
                items.reverse();
                charged_list(governor, items)
            }
            Value::String(s) => Ok(Value::String(s.chars().rev().collect())),
            other => Err(type_error(format!(
                "reverse() cannot reverse {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("keys") => match arg(0) {
            Value::Map(map) => charged_list(governor, map.into_keys().map(Value::String).collect()),
            Value::Node(node) => charged_list(
                governor,
                node.properties.into_keys().map(Value::String).collect(),
            ),
            Value::Relationship(rel) => charged_list(
                governor,
                rel.properties.into_keys().map(Value::String).collect(),
            ),
            other => Err(type_error(format!(
                "keys() cannot inspect {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("properties") => match arg(0) {
            Value::Map(map) => Ok(Value::Map(map)),
            Value::Node(node) => Ok(Value::Map(node.properties)),
            Value::Relationship(rel) => Ok(Value::Map(rel.properties)),
            other => Err(type_error(format!(
                "properties() cannot inspect {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("labels") => match arg(0) {
            Value::Node(node) => charged_list(
                governor,
                node.labels.into_iter().map(Value::String).collect(),
            ),
            other => Err(type_error(format!(
                "labels() needs a node, got {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("type") => match arg(0) {
            Value::Relationship(rel) => Ok(Value::String(rel.rel_type)),
            other => Err(type_error(format!(
                "type() needs a relationship, got {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("startNode") => match arg(0) {
            Value::Relationship(rel) => Ok(graph
                .node(&rel.start)
                .map(Value::Node)
                .unwrap_or(Value::Null)),
            other => Err(type_error(format!(
                "startNode() needs a relationship, got {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("endNode") => match arg(0) {
            Value::Relationship(rel) => {
                Ok(graph.node(&rel.end).map(Value::Node).unwrap_or(Value::Null))
            }
            other => Err(type_error(format!(
                "endNode() needs a relationship, got {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("nodes") => match arg(0) {
            Value::Path(path) => {
                charged_list(governor, path.nodes.into_iter().map(Value::Node).collect())
            }
            other => Err(type_error(format!(
                "nodes() needs a path, got {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("relationships") => match arg(0) {
            Value::Path(path) => charged_list(
                governor,
                path.rels.into_iter().map(Value::Relationship).collect(),
            ),
            other => Err(type_error(format!(
                "relationships() needs a path, got {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("range") => {
            let bounds: Vec<i64> = {
                let mut out = Vec::new();
                for value in args.borrow().iter() {
                    match value {
                        Value::Int(n) => out.push(*n),
                        other => {
                            return Err(ExecError::InvalidArgument {
                                message: format!(
                                    "range() needs integers, got {}",
                                    other.type_name()
                                ),
                                span,
                            });
                        }
                    }
                }
                out
            };
            let step = bounds.get(2).copied().unwrap_or(1);
            if step == 0 {
                return Err(ExecError::InvalidArgument {
                    message: "range() step cannot be zero".into(),
                    span,
                });
            }
            // The binder validates range()'s arity; guard defensively anyway so
            // untrusted input can never index out of bounds.
            let (Some(&start), Some(&end)) = (bounds.first(), bounds.get(1)) else {
                return Err(ExecError::InvalidArgument {
                    message: "range() needs a start and an end".into(),
                    span,
                });
            };
            // Compute the element count in i128 so neither the count nor the
            // stepping can overflow i64, and cap it so a huge range cannot
            // exhaust memory (previously `at += step` could panic on overflow or
            // grow the list without bound).
            let span_len = i128::from(end) - i128::from(start);
            let count: i128 = if (step > 0 && span_len < 0) || (step < 0 && span_len > 0) {
                0
            } else {
                span_len / i128::from(step) + 1
            };
            // Charge the collection *before* allocating, so a huge range() is
            // rejected up front by the governor rather than exhausting memory
            // (acetone-iq6). `count` is non-negative here; clamp for the u64
            // cast so a value beyond u64::MAX still trips the cap.
            let charged = count.min(i128::from(u64::MAX)) as u64;
            governor.collection(charged)?;
            governor.check_memory(charged.saturating_mul(VALUE_BYTES))?;
            let count = count as usize;
            let mut items = Vec::with_capacity(count);
            let mut at = start;
            for i in 0..count {
                items.push(Value::Int(at));
                // Only advance between elements: every emitted value stays within
                // [start, end], so this never overflows i64.
                if i + 1 < count {
                    at += step;
                }
            }
            Ok(Value::List(items))
        }
        _ if name.eq_ignore_ascii_case("toUpper") => string_fn(arg(0), span, |s| s.to_uppercase()),
        _ if name.eq_ignore_ascii_case("toLower") => string_fn(arg(0), span, |s| s.to_lowercase()),
        _ if name.eq_ignore_ascii_case("trim") => string_fn(arg(0), span, |s| s.trim().to_string()),
        _ if name.eq_ignore_ascii_case("lTrim") => {
            string_fn(arg(0), span, |s| s.trim_start().to_string())
        }
        _ if name.eq_ignore_ascii_case("rTrim") => {
            string_fn(arg(0), span, |s| s.trim_end().to_string())
        }
        _ if name.eq_ignore_ascii_case("split") => match (arg(0), arg(1)) {
            (Value::String(s), Value::String(sep)) => {
                // Charge *before* allocating the parts: a large input string can
                // split into a large list, so count the parts (lazily, no
                // allocation) and charge first — mirroring `range()`.
                let parts = s.split(sep.as_str()).count() as u64;
                governor.collection(parts)?;
                governor.check_memory(parts.saturating_mul(VALUE_BYTES))?;
                Ok(Value::List(
                    s.split(&sep)
                        .map(|part| Value::String(part.to_string()))
                        .collect(),
                ))
            }
            (a, b) => Err(type_error(format!(
                "split() needs strings, got {} and {}",
                a.type_name(),
                b.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("replace") => match (arg(0), arg(1), arg(2)) {
            (Value::String(s), Value::String(from), Value::String(to)) => {
                // replace() can amplify its input (`replace(s, 'a', long)`),
                // so charge the result's byte length against the collection
                // cap *before* building it — the same accounting `s + s` and
                // split() pay (acetone-v3k). The count is exact: `matches` is
                // the non-overlapping occurrence count `str::replace`
                // substitutes, and for the empty pattern that is every char
                // boundary including both ends (char_count + 1), matching
                // Rust's boundary-insertion semantics. The counting scan is
                // O(input) over an already-governed resident string.
                let matches = s.matches(from.as_str()).count() as u64;
                let out_len = (s.len() as u64)
                    .saturating_sub(matches.saturating_mul(from.len() as u64))
                    .saturating_add(matches.saturating_mul(to.len() as u64));
                governor.collection(out_len)?;
                governor.check_memory(out_len)?;
                Ok(Value::String(s.replace(&from, &to)))
            }
            _ => Err(type_error("replace() needs three strings".into())),
        },
        _ if name.eq_ignore_ascii_case("left") => match (arg(0), arg(1)) {
            (Value::String(s), Value::Int(n)) if n >= 0 => {
                Ok(Value::String(s.chars().take(n as usize).collect()))
            }
            (Value::String(_), Value::Int(_)) => Err(ExecError::InvalidArgument {
                message: "left() length cannot be negative".into(),
                span,
            }),
            _ => Err(type_error("left() needs a string and an integer".into())),
        },
        _ if name.eq_ignore_ascii_case("right") => match (arg(0), arg(1)) {
            (Value::String(s), Value::Int(n)) if n >= 0 => {
                let chars: Vec<char> = s.chars().collect();
                let start = chars.len().saturating_sub(n as usize);
                Ok(Value::String(chars[start..].iter().collect()))
            }
            (Value::String(_), Value::Int(_)) => Err(ExecError::InvalidArgument {
                message: "right() length cannot be negative".into(),
                span,
            }),
            _ => Err(type_error("right() needs a string and an integer".into())),
        },
        _ if name.eq_ignore_ascii_case("substring") => match (arg(0), arg(1)) {
            (Value::String(s), Value::Int(start)) if start >= 0 => {
                let chars: Vec<char> = s.chars().collect();
                let start = (start as usize).min(chars.len());
                let taken: String = match args.borrow().get(2) {
                    Some(Value::Int(len)) if *len >= 0 => {
                        chars[start..].iter().take(*len as usize).collect()
                    }
                    Some(Value::Int(_)) => {
                        return Err(ExecError::InvalidArgument {
                            message: "substring() length cannot be negative".into(),
                            span,
                        });
                    }
                    Some(other) => {
                        return Err(type_error(format!(
                            "substring() length must be an integer, got {}",
                            other.type_name()
                        )));
                    }
                    None => chars[start..].iter().collect(),
                };
                Ok(Value::String(taken))
            }
            (Value::String(_), Value::Int(_)) => Err(ExecError::InvalidArgument {
                message: "substring() start cannot be negative".into(),
                span,
            }),
            _ => Err(type_error(
                "substring() needs a string and an integer".into(),
            )),
        },
        _ if name.eq_ignore_ascii_case("toString") => match arg(0) {
            Value::String(s) => Ok(Value::String(s)),
            Value::Int(n) => Ok(Value::String(n.to_string())),
            Value::Float(x) => Ok(Value::String(format_float(x))),
            Value::Bool(b) => Ok(Value::String(b.to_string())),
            other => Err(type_error(format!(
                "toString() cannot convert {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("toInteger") => match arg(0) {
            Value::Int(n) => Ok(Value::Int(n)),
            Value::Float(x) => {
                float_to_integer(x).ok_or_else(|| no_integer_holds(&Value::Float(x).format(), span))
            }
            Value::String(s) => {
                let text = s.trim();
                if let Ok(n) = text.parse::<i64>() {
                    return Ok(Value::Int(n));
                }
                // A whole number that did not fit must not go through a
                // float, which could round it back into range.
                let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
                let whole = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
                match text.parse::<f64>() {
                    // Rust also reads words such as "inf" and "nan" here.
                    Ok(x) if digits.contains(|c: char| c.is_ascii_digit()) => {
                        let n = if whole { None } else { float_to_integer(x) };
                        n.ok_or_else(|| no_integer_holds(&Value::String(s).format(), span))
                    }
                    _ => Ok(Value::Null),
                }
            }
            other => Err(type_error(format!(
                "toInteger() cannot convert {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("toFloat") => match arg(0) {
            Value::Int(n) => Ok(Value::Float(n as f64)),
            Value::Float(x) => Ok(Value::Float(x)),
            Value::String(s) => Ok(s
                .trim()
                .parse::<f64>()
                .map(Value::Float)
                .unwrap_or(Value::Null)),
            other => Err(type_error(format!(
                "toFloat() cannot convert {}",
                other.type_name()
            ))),
        },
        _ if name.eq_ignore_ascii_case("toBoolean") => match arg(0) {
            Value::Bool(b) => Ok(Value::Bool(b)),
            Value::String(s) => Ok(match s.trim().to_ascii_lowercase().as_str() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => Value::Null,
            }),
            other => Err(type_error(format!(
                "toBoolean() cannot convert {}",
                other.type_name()
            ))),
        },
        _ => Err(ExecError::Unsupported {
            feature: "function",
            span,
        }),
    }
}

/// `x` without its fraction, where an integer holds that.
fn float_to_integer(x: f64) -> Option<Value> {
    // -2^63 is a float; the largest integer is not, so the upper bound is
    // the float after it.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    let whole = x.trunc();
    (-LIMIT..LIMIT)
        .contains(&whole)
        .then_some(Value::Int(whole as i64))
}

fn no_integer_holds(value: &str, span: Span) -> ExecError {
    ExecError::InvalidArgument {
        message: format!(
            "toInteger() cannot convert {value}: integers span {} to {}",
            i64::MIN,
            i64::MAX
        ),
        span,
    }
}

fn numeric_to_float(value: Value, span: Span) -> Result<f64, ExecError> {
    match value {
        Value::Int(n) => Ok(n as f64),
        Value::Float(x) => Ok(x),
        other => Err(ExecError::Type {
            message: format!("expected a number, got {}", other.type_name()),
            span,
        }),
    }
}

fn string_fn(value: Value, span: Span, f: impl Fn(&str) -> String) -> Result<Value, ExecError> {
    match value {
        Value::String(s) => Ok(Value::String(f(&s))),
        other => Err(ExecError::Type {
            message: format!("expected a string, got {}", other.type_name()),
            span,
        }),
    }
}

/// Float rendering matching openCypher expectations (`1.0` not `1`).
pub fn format_float(x: f64) -> String {
    if x.is_nan() {
        "NaN".into()
    } else if x.is_infinite() {
        if x > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    } else if x == x.trunc() && x.abs() < 1e15 {
        format!("{x:.1}")
    } else if x == x.trunc() {
        // With an exponent where that is shorter, never as an integer.
        format!("{x:?}")
    } else {
        format!("{x}")
    }
}
