//! The runtime value model and openCypher's three comparison regimes,
//! which the TCK distinguishes precisely:
//!
//! - **Equality** (`=`, ternary): null propagates; numbers compare across
//!   Int/Float; cross-type equality is false; lists/maps compare
//!   element-wise ternarily.
//! - **Ordering comparison** (`<` etc., ternary): only mutually
//!   comparable values order; cross-type and null yield null; NaN
//!   compares false against everything including itself.
//! - **Global sort order** (ORDER BY/min/max, total): maps < nodes <
//!   relationships < lists < paths < strings < booleans < numbers < null,
//!   NaN after all other numbers; used for DISTINCT/grouping equivalence
//!   too, where null equals itself and NaN equals itself.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;

use acetone_model::Value as ModelValue;

/// Maximum container nesting depth of a runtime [`Value`] the executor will
/// construct (acetone-19x): lists and maps count one level each; scalars and
/// entities count one. Construction seams refuse to nest a value past this
/// cap (see `exec::eval::ensure_nestable`), which makes over-deep values
/// unrepresentable — so every recursive walk over runtime values
/// ([`Value::distinct_key`], [`Value::global_cmp`], [`Value::eq3`],
/// [`Value::format`], clone, and the compiler-generated drop glue) is bounded
/// on a default stack without per-walk guards. A shallow AST can otherwise
/// build an arbitrarily deep value (`reduce(s = [0], y IN range(1, N) | [s])`)
/// and abort the process in any of those walks.
///
/// This is a fixed structural cap, not a [`crate::exec::QueryLimits`] knob:
/// it guards process integrity rather than budgeting work, so it is
/// deliberately not configurable.
pub(crate) const MAX_VALUE_DEPTH: usize = 256;
const _: () = assert!(
    MAX_VALUE_DEPTH > acetone_model::values::MAX_DEPTH,
    "the construction cap must sit above the model's encode/decode cap, or \
     legitimate stored values could not be carried by the runtime"
);

/// Opaque, stable entity identity (in-memory counter bytes or storage key
/// bytes). Equality of entities is identity, not property equality.
///
/// It also says whether the value it names was read from an older version, by
/// a `MATCH … AT`. That value is not the entity as it is now, so a write leaves
/// it alone; but it is the same entity, so comparisons take no notice. The
/// last byte held says so, not a field, which would make every [`Value`]
/// larger.
#[derive(Clone, Eq)]
pub struct EntityId(Arc<[u8]>);

const NOW: u8 = 0;
const OLDER: u8 = 1;

impl std::fmt::Debug for EntityId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("EntityId").field(&self.bytes()).finish()
    }
}

impl PartialOrd for EntityId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for EntityId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.bytes().cmp(other.bytes())
    }
}

#[cfg(not(test))]
impl PartialEq for EntityId {
    fn eq(&self, other: &Self) -> bool {
        self.bytes() == other.bytes()
    }
}

#[cfg(not(test))]
impl std::hash::Hash for EntityId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.bytes().hash(state);
    }
}

/// In this crate's unit tests, comparing two ids counts, so a test can tell a
/// lookup from a search without a clock.
#[cfg(test)]
pub(crate) mod id_comparisons {
    use super::EntityId;
    use std::cell::Cell;
    use std::hash::{Hash, Hasher};

    thread_local! {
        pub(crate) static COUNT: Cell<u64> = const { Cell::new(0) };
    }

    impl PartialEq for EntityId {
        fn eq(&self, other: &Self) -> bool {
            COUNT.with(|count| count.set(count.get() + 1));
            self.bytes() == other.bytes()
        }
    }

    impl Hash for EntityId {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.bytes().hash(state);
        }
    }
}

impl EntityId {
    pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> Self {
        let mut held = bytes.into();
        held.push(NOW);
        EntityId(held.into())
    }

    pub fn bytes(&self) -> &[u8] {
        &self.0[..self.0.len() - 1]
    }

    /// The same identity, naming a value read from an older version.
    pub(crate) fn older(&self) -> Self {
        EntityId(self.bytes().iter().copied().chain([OLDER]).collect())
    }

    pub(crate) fn is_older(&self) -> bool {
        self.0.last() == Some(&OLDER)
    }
}

#[derive(Debug, Clone)]
pub struct NodeValue {
    pub id: EntityId,
    pub labels: Vec<String>,
    pub properties: BTreeMap<String, Value>,
}

#[derive(Debug, Clone)]
pub struct RelValue {
    pub id: EntityId,
    pub rel_type: String,
    pub start: EntityId,
    pub end: EntityId,
    pub properties: BTreeMap<String, Value>,
}

/// A path: alternating nodes and relationships, starting and ending with
/// a node.
#[derive(Debug, Clone)]
pub struct PathValue {
    pub nodes: Vec<NodeValue>,
    pub rels: Vec<RelValue>,
}

#[derive(Debug, Clone)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    List(Vec<Value>),
    Map(BTreeMap<String, Value>),
    Node(NodeValue),
    Relationship(RelValue),
    Path(PathValue),
    /// A read-only carrier for a stored value the runtime does not model
    /// natively (`Bytes` and the four temporals). The read adapter produces it
    /// so an untouched read→write round-trip recovers the original typed
    /// [`ModelValue`] instead of retyping it to a string (ADR-0038); it is
    /// **never** produced by a Cypher expression. In every query semantic it is
    /// behaviourally identical to [`Value::String`] of its rendering
    /// ([`render_stored`]): `format`, `type_name` and the three comparison
    /// regimes all delegate to that string, and it [`decays`](Value::decayed)
    /// to that string the moment an operator or function consumes it.
    Stored(ModelValue),
}

// --- Estimated size (ADR-0087) ---------------------------------------------
//
// The memory limit counts these estimates. They are fixed numbers, not
// `size_of`, so a query meets the limit at the same point on every machine.

/// One value where it is stored, before anything it points to.
pub(crate) const VALUE_BYTES: u64 = 96;
const _: () = assert!(
    std::mem::size_of::<Value>() <= VALUE_BYTES as usize,
    "raise VALUE_BYTES: a value has outgrown the estimate"
);
/// A `String` or `Vec` header.
const HEADER_BYTES: u64 = 24;

/// A string where it is stored, with its text.
fn string_bytes(len: usize) -> u64 {
    HEADER_BYTES.saturating_add(len as u64)
}

/// The nodes of a `BTreeMap` of `len` values under keys of `key_bytes`. A
/// B-tree node has room for 11 entries, and filling a map in key order leaves
/// about six in each.
pub(crate) fn map_bytes(len: usize, key_bytes: u64) -> u64 {
    (len as u64)
        .div_ceil(6)
        .saturating_mul(11 * (key_bytes + VALUE_BYTES))
}

fn properties_bytes(properties: &BTreeMap<String, Value>) -> u64 {
    properties
        .iter()
        .map(|(key, value)| (key.len() as u64).saturating_add(value.heap_bytes()))
        .fold(
            map_bytes(properties.len(), HEADER_BYTES),
            u64::saturating_add,
        )
}

impl NodeValue {
    /// Estimated bytes, the value itself included.
    pub(crate) fn held_bytes(&self) -> u64 {
        self.labels
            .iter()
            .map(|label| string_bytes(label.len()))
            .fold(
                VALUE_BYTES.saturating_add(properties_bytes(&self.properties)),
                u64::saturating_add,
            )
    }
}

impl RelValue {
    /// Estimated bytes, the value itself included.
    pub(crate) fn held_bytes(&self) -> u64 {
        VALUE_BYTES
            .saturating_add(self.rel_type.len() as u64)
            .saturating_add(properties_bytes(&self.properties))
    }
}

impl Value {
    /// Estimated bytes this value holds, itself included.
    pub(crate) fn held_bytes(&self) -> u64 {
        VALUE_BYTES.saturating_add(self.heap_bytes())
    }

    /// Estimated bytes this value points to.
    pub(crate) fn heap_bytes(&self) -> u64 {
        match self {
            Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_) => 0,
            Value::String(s) => s.len() as u64,
            Value::List(items) => items
                .iter()
                .map(Value::held_bytes)
                .fold(0, u64::saturating_add),
            Value::Map(entries) => properties_bytes(entries),
            Value::Node(node) => node.held_bytes().saturating_sub(VALUE_BYTES),
            Value::Relationship(rel) => rel.held_bytes().saturating_sub(VALUE_BYTES),
            Value::Path(path) => {
                let nodes = path.nodes.iter().map(NodeValue::held_bytes);
                let rels = path.rels.iter().map(RelValue::held_bytes);
                nodes.chain(rels).fold(0, u64::saturating_add)
            }
            // Bytes are the only unbounded kind the runtime carries this way.
            Value::Stored(ModelValue::Bytes(bytes)) => bytes.len() as u64,
            Value::Stored(_) => 0,
        }
    }
}

/// Render a stored value as the string the runtime used before the carrier
/// existed: lowercase hex for `Bytes`, a stable `{:?}` debug rendering for the
/// temporals. This is the frozen string form a [`Value::Stored`] presents in
/// every query semantic (ADR-0038).
pub fn render_stored(mv: &ModelValue) -> String {
    match mv {
        ModelValue::Bytes(bytes) => hex(bytes),
        other => format!("{other:?}"),
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Ternary logic result.
pub type Ternary = Option<bool>;

impl Value {
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "Null",
            Value::Bool(_) => "Boolean",
            Value::Int(_) => "Integer",
            Value::Float(_) => "Float",
            Value::String(_) => "String",
            Value::List(_) => "List",
            Value::Map(_) => "Map",
            Value::Node(_) => "Node",
            Value::Relationship(_) => "Relationship",
            Value::Path(_) => "Path",
            // A carrier is indistinguishable from its string rendering.
            Value::Stored(_) => "String",
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// Normalise a read-carrier to its string rendering when an operator or
    /// function is about to consume this value (ADR-0038). Shallow and O(1):
    /// a non-`Stored` value (including a list that merely *contains* a carrier)
    /// is returned untouched, so evaluation never pays a traversal cost and an
    /// untouched pass-through keeps its carrier for the write-back round-trip.
    pub(crate) fn decayed(self) -> Value {
        match self {
            Value::Stored(mv) => Value::String(render_stored(&mv)),
            other => other,
        }
    }

    /// A human-readable rendering for user-facing error messages.
    ///
    /// Mirrors [`acetone_model::display::format_value`]: [`Value::String`] is
    /// escaped with `{:?}` so control characters and ANSI escapes from a
    /// hostile clone are neutralised rather than reaching the terminal raw
    /// (a bare `{other:?}` would leak `String("…")` *and* the raw bytes).
    /// Every variant is handled so a runtime value can never panic the error
    /// path.
    pub fn format(&self) -> String {
        match self {
            Value::Null => "null".to_owned(),
            Value::Bool(b) => b.to_string(),
            Value::Int(n) => n.to_string(),
            Value::Float(x) => acetone_model::display::format_float(*x),
            Value::String(s) => format!("{s:?}"),
            Value::List(items) => {
                let parts: Vec<String> = items.iter().map(Value::format).collect();
                format!("[{}]", parts.join(", "))
            }
            Value::Map(entries) => {
                let parts: Vec<String> = entries
                    .iter()
                    .map(|(key, value)| format!("{key:?}: {}", value.format()))
                    .collect();
                format!("{{{}}}", parts.join(", "))
            }
            Value::Node(node) => {
                let labels: Vec<String> = node
                    .labels
                    .iter()
                    .map(|label| format!("{label:?}"))
                    .collect();
                format!("node({})", labels.join(":"))
            }
            Value::Relationship(rel) => format!("relationship({:?})", rel.rel_type),
            Value::Path(path) => format!("path(length {})", path.rels.len()),
            // Rendered exactly as `Value::String(render_stored(mv))` would be.
            Value::Stored(mv) => format!("{:?}", render_stored(mv)),
        }
    }

    /// How two numbers compare, by their exact values (ADR-0122). `None` if
    /// either is NaN, or is no number. Equality, ordering and [`equivalent`]
    /// all come here, and [`distinct_key`] and the seek probes agree with it.
    ///
    /// [`equivalent`]: Value::equivalent
    /// [`distinct_key`]: Value::distinct_key
    fn cmp_numbers(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
            (Value::Int(n), Value::Float(x)) => cmp_int_float(*n, *x),
            (Value::Float(x), Value::Int(n)) => cmp_int_float(*n, *x).map(Ordering::reverse),
            _ => None,
        }
    }

    /// openCypher equality (`=`): ternary.
    pub fn eq3(&self, other: &Value) -> Ternary {
        use Value::*;
        match (self, other) {
            // A carrier compares as its string rendering (ADR-0038); recursion
            // reaches a carrier nested inside a list or map. Terminates: the
            // rendering is a `String`, never another `Stored`.
            (Stored(mv), _) => String(render_stored(mv)).eq3(other),
            (_, Stored(mv)) => self.eq3(&String(render_stored(mv))),
            (Null, _) | (_, Null) => None,
            (Bool(a), Bool(b)) => Some(a == b),
            // NaN = anything is false.
            (Int(_) | Float(_), Int(_) | Float(_)) => {
                Some(self.cmp_numbers(other) == Some(Ordering::Equal))
            }
            (String(a), String(b)) => Some(a == b),
            (List(a), List(b)) => {
                if a.len() != b.len() {
                    return Some(false);
                }
                let mut saw_null = false;
                for (x, y) in a.iter().zip(b) {
                    match x.eq3(y) {
                        Some(false) => return Some(false),
                        None => saw_null = true,
                        Some(true) => {}
                    }
                }
                if saw_null { None } else { Some(true) }
            }
            (Map(a), Map(b)) => {
                if a.len() != b.len() || !a.keys().eq(b.keys()) {
                    return Some(false);
                }
                let mut saw_null = false;
                for (key, x) in a {
                    match x.eq3(&b[key]) {
                        Some(false) => return Some(false),
                        None => saw_null = true,
                        Some(true) => {}
                    }
                }
                if saw_null { None } else { Some(true) }
            }
            (Node(a), Node(b)) => Some(a.id == b.id),
            (Relationship(a), Relationship(b)) => Some(a.id == b.id),
            (Path(a), Path(b)) => Some(
                a.nodes.len() == b.nodes.len()
                    && a.nodes.iter().zip(&b.nodes).all(|(x, y)| x.id == y.id)
                    && a.rels.iter().zip(&b.rels).all(|(x, y)| x.id == y.id),
            ),
            // Cross-type equality is false, not null.
            _ => Some(false),
        }
    }

    /// openCypher ordering comparison (`<` and friends): ternary. Only
    /// mutually comparable values order: numbers with numbers, strings
    /// with strings, booleans with booleans, lists with lists.
    pub fn cmp3(&self, other: &Value) -> Option<Ordering> {
        use Value::*;
        match (self, other) {
            // A carrier orders as its string rendering (ADR-0038).
            (Stored(mv), _) => String(render_stored(mv)).cmp3(other),
            (_, Stored(mv)) => self.cmp3(&String(render_stored(mv))),
            (Null, _) | (_, Null) => None,
            // NaN: incomparable -> None.
            (Int(_) | Float(_), Int(_) | Float(_)) => self.cmp_numbers(other),
            (String(a), String(b)) => Some(a.cmp(b)),
            (Bool(a), Bool(b)) => Some(a.cmp(b)),
            (List(a), List(b)) => {
                for (x, y) in a.iter().zip(b) {
                    match x.cmp3(y)? {
                        Ordering::Equal => continue,
                        unequal => return Some(unequal),
                    }
                }
                Some(a.len().cmp(&b.len()))
            }
            _ => None,
        }
    }

    /// The global sort order (ORDER BY): total over all values.
    /// openCypher CIP: Map < Node < Relationship < List < Path < String <
    /// Boolean < Number; null greatest; NaN after all other numbers.
    pub fn global_cmp(&self, other: &Value) -> Ordering {
        fn rank(value: &Value) -> u8 {
            match value {
                Value::Map(_) => 0,
                Value::Node(_) => 1,
                Value::Relationship(_) => 2,
                Value::List(_) => 3,
                Value::Path(_) => 4,
                Value::String(_) => 5,
                Value::Bool(_) => 6,
                Value::Int(_) | Value::Float(_) => 7,
                Value::Null => 8,
                // Unreachable: a carrier is normalised to its `String` rendering
                // at the top of `global_cmp` before `rank` is ever called. Ranked
                // as a string for a coherent total order regardless.
                Value::Stored(_) => 5,
            }
        }
        use Value::*;
        match (self, other) {
            // A carrier sorts as its string rendering (ADR-0038): it ranks
            // among strings, and two carriers order by their renderings.
            (Stored(mv), _) => String(render_stored(mv)).global_cmp(other),
            (_, Stored(mv)) => self.global_cmp(&String(render_stored(mv))),
            (Null, Null) => Ordering::Equal,
            (Int(_) | Float(_), Int(_) | Float(_)) => {
                let is_nan = |v: &Value| matches!(v, Float(x) if x.is_nan());
                // NaN after numbers, and equal to itself.
                self.cmp_numbers(other)
                    .unwrap_or_else(|| is_nan(self).cmp(&is_nan(other)))
            }
            (String(a), String(b)) => a.cmp(b),
            // false < true.
            (Bool(a), Bool(b)) => a.cmp(b),
            (List(a), List(b)) => {
                for (x, y) in a.iter().zip(b) {
                    match x.global_cmp(y) {
                        Ordering::Equal => continue,
                        unequal => return unequal,
                    }
                }
                a.len().cmp(&b.len())
            }
            (Map(a), Map(b)) => {
                // Deterministic: by sorted key sequence then values.
                let keys = a.keys().cmp(b.keys());
                if keys != Ordering::Equal {
                    return keys;
                }
                for (key, x) in a {
                    match x.global_cmp(&b[key]) {
                        Ordering::Equal => continue,
                        unequal => return unequal,
                    }
                }
                Ordering::Equal
            }
            (Node(a), Node(b)) => a.id.cmp(&b.id),
            (Relationship(a), Relationship(b)) => a.id.cmp(&b.id),
            (Path(a), Path(b)) => {
                let ids = |p: &PathValue| -> Vec<EntityId> {
                    p.nodes
                        .iter()
                        .map(|n| n.id.clone())
                        .chain(p.rels.iter().map(|r| r.id.clone()))
                        .collect()
                };
                ids(a).cmp(&ids(b))
            }
            _ => rank(self).cmp(&rank(other)),
        }
    }

    /// Equivalence for DISTINCT and grouping: global order equality
    /// (null ≡ null, NaN ≡ NaN).
    pub fn equivalent(&self, other: &Value) -> bool {
        self.global_cmp(other) == Ordering::Equal
    }

    /// A canonical, self-delimiting byte key for hash-based DISTINCT/grouping
    /// dedup. Two values that are [`equivalent`](Value::equivalent) produce the
    /// **same** key, so a `HashSet<Vec<u8>>` dedups in O(n) instead of the
    /// O(n²) linear-scan `equivalent` comparison — the difference between the
    /// governor bounding a `DISTINCT` and a query running away with the CPU
    /// (acetone-8ln). Every variable-length field is length-prefixed, so keys
    /// never collide across shapes.
    pub fn distinct_key(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.push_distinct_key(&mut out);
        out
    }

    /// Does this value's container nesting (lists and maps) exceed `limit`
    /// levels? Entities and scalars count one level and are not descended
    /// into: entity properties are themselves cap-checked containers, so any
    /// walk that does descend them stays within [`MAX_VALUE_DEPTH`] plus a
    /// small constant for the entity wrapper.
    ///
    /// Iterative (explicit stack) with early exit, so the *checker* is safe
    /// even on a value deeper than the cap — e.g. one handed straight to the
    /// library API by an embedder.
    pub(crate) fn nesting_exceeds(&self, limit: usize) -> bool {
        let mut stack: Vec<(&Value, usize)> = vec![(self, 1)];
        while let Some((value, depth)) = stack.pop() {
            if depth > limit {
                return true;
            }
            match value {
                Value::List(items) => stack.extend(items.iter().map(|v| (v, depth + 1))),
                Value::Map(map) => stack.extend(map.values().map(|v| (v, depth + 1))),
                _ => {}
            }
        }
        false
    }

    /// What keeps this value from being a property's: it is a map, a node, a
    /// relationship or a path, or a list that holds one. `None` if nothing
    /// does.
    pub(crate) fn unstorable(&self) -> Option<&'static str> {
        let mut stack = vec![std::slice::from_ref(self).iter()];
        while let Some(items) = stack.last_mut() {
            match items.next() {
                None => {
                    stack.pop();
                }
                Some(Value::List(inner)) => stack.push(inner.iter()),
                Some(Value::Map(_)) => return Some("map"),
                Some(Value::Node(_)) => return Some("node"),
                Some(Value::Relationship(_)) => return Some("relationship"),
                Some(Value::Path(_)) => return Some("path"),
                Some(_) => {}
            }
        }
        None
    }

    fn push_distinct_key(&self, out: &mut Vec<u8>) {
        fn len_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
            out.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
            out.extend_from_slice(bytes);
        }
        // Tags match the `rank` used by `global_cmp` so the key's type ordering
        // is consistent with the sort order; a carrier is keyed as its string.
        match self {
            Value::Stored(mv) => Value::String(render_stored(mv)).push_distinct_key(out),
            Value::Map(m) => {
                out.push(0);
                out.extend_from_slice(&(m.len() as u64).to_be_bytes());
                for (k, v) in m {
                    len_prefixed(out, k.as_bytes());
                    v.push_distinct_key(out);
                }
            }
            Value::Node(n) => {
                out.push(1);
                len_prefixed(out, n.id.bytes());
            }
            Value::Relationship(r) => {
                out.push(2);
                len_prefixed(out, r.id.bytes());
            }
            Value::List(items) => {
                out.push(3);
                out.extend_from_slice(&(items.len() as u64).to_be_bytes());
                for item in items {
                    item.push_distinct_key(out);
                }
            }
            Value::Path(p) => {
                out.push(4);
                // Two separate counts (acetone-19x review nit): a combined
                // count would let a malformed (2 nodes, 1 rel) shape share a
                // key with a (1 node, 2 rels) shape whose concatenated ids
                // coincide. Well-formed paths always satisfy
                // `nodes = rels + 1`, so for them the split count carries the
                // same information as the old combined one and key-equality
                // still agrees with `equivalent`; for malformed values the
                // key becomes strictly finer — the safe direction for dedup.
                // Runtime-only: this key is never persisted or derived into
                // stored bytes.
                out.extend_from_slice(&(p.nodes.len() as u64).to_be_bytes());
                out.extend_from_slice(&(p.rels.len() as u64).to_be_bytes());
                for n in &p.nodes {
                    len_prefixed(out, n.id.bytes());
                }
                for r in &p.rels {
                    len_prefixed(out, r.id.bytes());
                }
            }
            Value::String(s) => {
                out.push(5);
                len_prefixed(out, s.as_bytes());
            }
            Value::Bool(b) => {
                out.push(6);
                out.push(*b as u8);
            }
            Value::Int(_) | Value::Float(_) => {
                out.push(7);
                push_number_key(self, out);
            }
            Value::Null => out.push(8),
        }
    }
}

/// How the integer `n` compares with the float `x`, by their exact values: no
/// rounding of `n`, which past 2^53 can make two integers equal one float.
/// `None` if `x` is NaN.
fn cmp_int_float(n: i64, x: f64) -> Option<Ordering> {
    /// The first float past the largest integer; its negative is the smallest.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if x.is_nan() {
        return None;
    }
    if x >= LIMIT {
        return Some(Ordering::Less);
    }
    if x < -LIMIT {
        return Some(Ordering::Greater);
    }
    // In range, so the whole part is an integer exactly.
    let whole = x.trunc();
    match n.cmp(&(whole as i64)) {
        Ordering::Equal => whole.partial_cmp(&x),
        unequal => Some(unequal),
    }
}

/// Key the numeric sub-domain the way `global_cmp` compares numbers: `NaN` is
/// one bucket; a value equal to an exact `i64` (an `Int`, or an integral
/// `Float` in range) keys by that `i64` so `Int(1) ≡ Float(1.0)`; any other
/// finite/infinite float keys by its bits.
fn push_number_key(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Int(n) => {
            out.push(0);
            out.extend_from_slice(&n.to_be_bytes());
        }
        Value::Float(f) if f.is_nan() => out.push(2),
        Value::Float(f) if f.fract() == 0.0 && *f >= -(2f64.powi(63)) && *f < 2f64.powi(63) => {
            out.push(0);
            out.extend_from_slice(&(*f as i64).to_be_bytes());
        }
        Value::Float(f) => {
            out.push(1);
            out.extend_from_slice(&f.to_bits().to_be_bytes());
        }
        _ => unreachable!("push_number_key called on a non-number"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn int(n: i64) -> Value {
        Value::Int(n)
    }

    #[test]
    fn render_stored_pins_the_frozen_string_for_every_deferred_type() {
        // The carrier's string rendering is a frozen contract: it IS the runtime
        // string a Bytes/temporal property presents in every query semantic, and
        // it is the key an index buckets that property under. An accidental change
        // to a `Debug` derive on `acetone_model::Value` (or a temporal struct)
        // would silently shift both — pin the exact bytes here so it lands red.
        use acetone_model::{Date, DateTime, Duration, Time};
        assert_eq!(
            render_stored(&ModelValue::Bytes(vec![0xde, 0xad, 0xbe, 0xef])),
            "deadbeef"
        );
        assert_eq!(
            render_stored(&ModelValue::Date(Date { days: 20_000 })),
            "Date(Date { days: 20000 })"
        );
        assert_eq!(
            render_stored(&ModelValue::Time(Time {
                nanos: 3_600_000_000_000
            })),
            "Time(Time { nanos: 3600000000000 })"
        );
        assert_eq!(
            render_stored(&ModelValue::DateTime(DateTime {
                epoch_nanos: 1_600_000_000_000_000_000,
                offset_minutes: 60,
            })),
            "DateTime(DateTime { epoch_nanos: 1600000000000000000, offset_minutes: 60 })"
        );
        assert_eq!(
            render_stored(&ModelValue::Duration(Duration {
                months: 1,
                days: 2,
                nanos: 3,
            })),
            "Duration(Duration { months: 1, days: 2, nanos: 3 })"
        );
        // Empty Bytes renders to the empty string (no `0x` prefix, no padding).
        assert_eq!(render_stored(&ModelValue::Bytes(vec![])), "");
    }

    #[test]
    fn a_carrier_behaves_as_its_string_rendering() {
        let carrier = Value::Stored(ModelValue::Bytes(vec![0xde, 0xad]));
        let string = Value::String("dead".into());
        // type_name, format and all three comparison regimes agree with the string.
        assert_eq!(carrier.type_name(), "String");
        assert_eq!(carrier.format(), string.format());
        assert_eq!(carrier.eq3(&string), Some(true));
        assert_eq!(carrier.cmp3(&string), Some(Ordering::Equal));
        assert_eq!(carrier.global_cmp(&string), Ordering::Equal);
        // A carrier nested in a list compares element-wise via the same delegation.
        let cl = Value::List(vec![Value::Stored(ModelValue::Bytes(vec![0xde, 0xad]))]);
        let sl = Value::List(vec![Value::String("dead".into())]);
        assert_eq!(cl.eq3(&sl), Some(true));
        assert!(cl.equivalent(&sl));
    }

    #[test]
    fn distinct_key_agrees_with_equivalent() {
        use acetone_model::Value as MV;
        // Representatives spanning every rank and the tricky within-rank cases.
        let values = vec![
            Value::Null,
            Value::Bool(false),
            Value::Bool(true),
            Value::Int(0),
            Value::Int(1),
            Value::Int(-1),
            Value::Float(1.0), // ≡ Int(1)
            Value::Float(1.5),
            Value::Float(f64::NAN),
            Value::Float(f64::INFINITY),
            Value::String(String::new()),
            Value::String("a".into()),
            Value::String("ab".into()),
            Value::Stored(MV::Bytes(vec![0xab])), // ≡ String("ab")
            Value::List(vec![Value::Int(1), Value::String("a".into())]),
            Value::List(vec![Value::Int(1)]),
            Value::Map(BTreeMap::from([("k".to_string(), Value::Int(1))])),
        ];
        // The key partitions values exactly as `equivalent` does: equal keys iff
        // equivalent, and — critically — NaN≡NaN, Int(1)≡Float(1.0),
        // Stored(0xab)≡String("ab").
        for a in &values {
            for b in &values {
                assert_eq!(
                    a.distinct_key() == b.distinct_key(),
                    a.equivalent(b),
                    "distinct_key/equivalent disagree on {a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn distinct_key_unions_the_number_domain() {
        // Int and an integral Float share a key (they are equivalent)…
        assert_eq!(
            Value::Int(42).distinct_key(),
            Value::Float(42.0).distinct_key()
        );
        // …NaNs collapse to one bucket (NaN ≡ NaN for DISTINCT)…
        assert_eq!(
            Value::Float(f64::NAN).distinct_key(),
            Value::Float(-f64::NAN).distinct_key()
        );
        // …but a non-integral float is its own value.
        assert_ne!(
            Value::Int(42).distinct_key(),
            Value::Float(42.5).distinct_key()
        );
    }

    #[test]
    fn distinct_key_is_collision_free_across_tuple_boundaries() {
        // Self-delimiting keys: the tuple ("a","bc") must not key-collide with
        // ("ab","c"), which a naive concatenation would.
        let concat = |vs: &[Value]| -> Vec<u8> {
            let mut k = Vec::new();
            for v in vs {
                k.extend(v.distinct_key());
            }
            k
        };
        let ab_c = concat(&[Value::String("ab".into()), Value::String("c".into())]);
        let a_bc = concat(&[Value::String("a".into()), Value::String("bc".into())]);
        assert_ne!(ab_c, a_bc);
    }

    fn node(id: &[u8]) -> NodeValue {
        NodeValue {
            id: EntityId::from_bytes(id),
            labels: vec!["N".to_string()],
            properties: BTreeMap::new(),
        }
    }

    fn rel(id: &[u8], start: &[u8], end: &[u8]) -> RelValue {
        RelValue {
            id: EntityId::from_bytes(id),
            rel_type: "R".to_string(),
            start: EntityId::from_bytes(start),
            end: EntityId::from_bytes(end),
            properties: BTreeMap::new(),
        }
    }

    #[test]
    fn path_distinct_key_separates_node_and_rel_counts() {
        // Malformed shapes with identical concatenated id bytes: (2 nodes,
        // 1 rel) vs (1 node, 2 rels). A combined count keyed these the same;
        // the split counts must not. (A (1 node, 2 rels) shape cannot come
        // from a real graph — paths alternate and satisfy nodes = rels + 1 —
        // so this is constructed directly as the defensive case it guards.)
        let two_nodes_one_rel = Value::Path(PathValue {
            nodes: vec![node(b"a"), node(b"b")],
            rels: vec![rel(b"c", b"a", b"b")],
        });
        let one_node_two_rels = Value::Path(PathValue {
            nodes: vec![node(b"a")],
            rels: vec![rel(b"b", b"a", b"a"), rel(b"c", b"a", b"a")],
        });
        assert_ne!(
            two_nodes_one_rel.distinct_key(),
            one_node_two_rels.distinct_key()
        );
    }

    #[test]
    fn well_formed_path_keys_agree_with_equivalent() {
        let path = |rel_id: &[u8]| {
            Value::Path(PathValue {
                nodes: vec![node(b"a"), node(b"b")],
                rels: vec![rel(rel_id, b"a", b"b")],
            })
        };
        // Same entity ids: equivalent, and the keys agree.
        assert!(path(b"r1").equivalent(&path(b"r1")));
        assert_eq!(path(b"r1").distinct_key(), path(b"r1").distinct_key());
        // Different relationship: not equivalent, and the keys differ.
        assert!(!path(b"r1").equivalent(&path(b"r2")));
        assert_ne!(path(b"r1").distinct_key(), path(b"r2").distinct_key());
    }

    #[test]
    fn nesting_exceeds_measures_container_depth_only() {
        // Scalars and entities are one level.
        assert!(!Value::Int(1).nesting_exceeds(1));
        assert!(!Value::Node(node(b"a")).nesting_exceeds(1));
        // [[1]] is three levels; a map counts a level too.
        let nested = Value::List(vec![Value::List(vec![Value::Int(1)])]);
        assert!(nested.nesting_exceeds(2));
        assert!(!nested.nesting_exceeds(3));
        let map = Value::Map(BTreeMap::from([("k".to_string(), nested)]));
        assert!(map.nesting_exceeds(3));
        assert!(!map.nesting_exceeds(4));
        // The checker itself must survive a value far deeper than the cap.
        let mut deep = Value::Int(0);
        for _ in 0..100_000 {
            deep = Value::List(vec![deep]);
        }
        assert!(deep.nesting_exceeds(MAX_VALUE_DEPTH));
        // Dismantle iteratively so dropping the fixture cannot recurse.
        let mut stack = vec![deep];
        while let Some(value) = stack.pop() {
            if let Value::List(items) = value {
                stack.extend(items);
            }
        }
    }

    #[test]
    fn equality_is_ternary() {
        assert_eq!(Value::Null.eq3(&Value::Null), None);
        assert_eq!(int(1).eq3(&Value::Null), None);
        assert_eq!(int(1).eq3(&int(1)), Some(true));
        assert_eq!(int(1).eq3(&Value::Float(1.0)), Some(true));
        // Cross-type equality is false, not null.
        assert_eq!(int(1).eq3(&Value::String("1".into())), Some(false));
        assert_eq!(Value::Bool(true).eq3(&int(1)), Some(false));
    }

    #[test]
    fn list_equality_propagates_null_elementwise() {
        let a = Value::List(vec![int(1), Value::Null]);
        let b = Value::List(vec![int(1), Value::Null]);
        assert_eq!(a.eq3(&b), None);
        let c = Value::List(vec![int(2), Value::Null]);
        assert_eq!(a.eq3(&c), Some(false));
        let short = Value::List(vec![int(1)]);
        assert_eq!(a.eq3(&short), Some(false));
    }

    #[test]
    fn nan_equality_and_comparison() {
        let nan = Value::Float(f64::NAN);
        assert_eq!(nan.eq3(&nan), Some(false));
        assert_eq!(nan.eq3(&Value::Float(1.0)), Some(false));
        assert_eq!(nan.cmp3(&Value::Float(1.0)), None);
        // A seek for it looks for nothing.
        let probes = crate::exec::adapter::equal_numbers(&nan);
        assert_eq!(probes, Some(Vec::new()));
    }

    #[test]
    fn cross_type_comparison_is_null() {
        assert_eq!(int(1).cmp3(&Value::String("a".into())), None);
        assert_eq!(Value::Bool(true).cmp3(&int(1)), None);
        assert_eq!(int(1).cmp3(&Value::Null), None);
    }

    #[test]
    fn global_order_ranks_types_and_places_null_last() {
        let mut values = [
            Value::Null,
            int(5),
            Value::Float(f64::NAN),
            Value::String("a".into()),
            Value::Bool(false),
            Value::List(vec![int(1)]),
            Value::Map(BTreeMap::new()),
        ];
        values.sort_by(|a, b| a.global_cmp(b));
        let names: Vec<&str> = values.iter().map(|v| v.type_name()).collect();
        assert_eq!(
            names,
            vec![
                "Map", "List", "String", "Boolean", "Integer", "Float", "Null"
            ]
        );
        // NaN sorts after ordinary numbers, before null.
        assert!(matches!(values[5], Value::Float(x) if x.is_nan()));
    }

    #[test]
    fn format_escapes_strings_and_renders_scalars() {
        assert_eq!(int(42).format(), "42");
        assert_eq!(Value::Bool(true).format(), "true");
        assert_eq!(Value::Null.format(), "null");
        // A plain string is escaped (quoted), never leaking `String(…)`.
        assert_eq!(Value::String("x".into()).format(), "\"x\"");
        assert_eq!(
            Value::List(vec![int(1), Value::String("a".into())]).format(),
            "[1, \"a\"]"
        );
    }

    #[test]
    fn format_neutralises_control_characters() {
        // A hostile string bound (e.g. `SKIP '…'`) must never reach the
        // terminal raw — the whole reason this formatter exists.
        let rendered = Value::String("a\x1b[31mb\nc".into()).format();
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\n'));
        assert_eq!(rendered, "\"a\\u{1b}[31mb\\nc\"");
    }

    /// Numbers next to one another at `edge`, where rounding an integer to a
    /// float can lie.
    fn near(edge: i64) -> impl Strategy<Value = Value> {
        let int = move || (-3i64..4).prop_map(move |by| edge.saturating_add(by));
        prop_oneof![
            int().prop_map(Value::Int),
            int().prop_map(|n| Value::Float(n as f64)),
            int().prop_map(|n| Value::Float((n as f64).next_up())),
            int().prop_map(|n| Value::Float(n as f64 + 0.5)),
        ]
    }

    fn edge() -> impl Strategy<Value = i64> {
        proptest::sample::select(vec![0, 1 << 53, -(1 << 53), i64::MAX, i64::MIN])
    }

    fn number() -> impl Strategy<Value = Value> {
        prop_oneof![
            edge().prop_flat_map(near),
            any::<i64>().prop_map(Value::Int),
            any::<f64>().prop_map(Value::Float),
            Just(Value::Float(f64::INFINITY)),
            Just(Value::Float(f64::NEG_INFINITY)),
            Just(Value::Float(f64::NAN)),
        ]
    }

    /// Two numbers, mostly close to one another.
    fn two_numbers() -> impl Strategy<Value = (Value, Value)> {
        prop_oneof![
            3 => edge().prop_flat_map(|at| (near(at), near(at))),
            1 => (number(), number()),
        ]
    }

    /// The order of two numbers, worked out in whole numbers wide enough for
    /// both. `None` if either is NaN.
    fn exact_order(a: &Value, b: &Value) -> Option<Ordering> {
        // The whole part rounded down, and whether anything is left over.
        // Floats past the range of integers keep their order as `f64`s.
        fn parts(value: &Value) -> Option<(f64, i128, bool)> {
            const PAST: f64 = 1e30;
            match value {
                Value::Int(n) => Some((0.0, *n as i128, false)),
                Value::Float(x) if x.is_nan() => None,
                Value::Float(x) if x.abs() > PAST => Some((*x, 0, false)),
                Value::Float(x) => Some((0.0, x.floor() as i128, x.fract() != 0.0)),
                _ => unreachable!("a number"),
            }
        }
        let (a_parts, b_parts) = (parts(a)?, parts(b)?);
        if a_parts.2
            && b_parts.2
            && let (Value::Float(x), Value::Float(y)) = (a, b)
        {
            return x.partial_cmp(y);
        }
        a_parts.partial_cmp(&b_parts)
    }

    proptest! {
        /// Equality, ordering, sorting, DISTINCT and the numbers that a seek
        /// probes all follow the exact values (ADR-0122).
        #[test]
        fn numbers_compare_exactly_everywhere((a, b) in two_numbers()) {
            let exact = exact_order(&a, &b);
            let equal = exact == Some(Ordering::Equal);
            prop_assert_eq!(a.cmp3(&b), exact);
            prop_assert_eq!(a.eq3(&b), Some(equal));
            if let Some(exact) = exact {
                prop_assert_eq!(a.global_cmp(&b), exact);
                prop_assert_eq!(a.equivalent(&b), equal);
            }
            prop_assert_eq!(a.distinct_key() == b.distinct_key(), a.equivalent(&b));

            let probes = crate::exec::adapter::equal_numbers(&a).expect("a number");
            let stored = crate::exec::adapter::model_value_of(&b).expect("a number");
            prop_assert_eq!(probes.contains(&stored), equal);
        }

        /// The order that sorting uses is transitive.
        #[test]
        fn sorted_numbers_are_in_order_throughout(mut values in proptest::collection::vec(number(), 3..8)) {
            values.sort_by(|a, b| a.global_cmp(b));
            for (at, low) in values.iter().enumerate() {
                for high in &values[at..] {
                    prop_assert_ne!(low.global_cmp(high), Ordering::Greater);
                }
            }
        }
    }

    #[test]
    fn equivalence_unifies_null_and_nan() {
        assert!(Value::Null.equivalent(&Value::Null));
        assert!(Value::Float(f64::NAN).equivalent(&Value::Float(f64::NAN)));
        assert!(int(1).equivalent(&Value::Float(1.0)));
        assert!(!int(1).equivalent(&Value::String("1".into())));
    }
}
