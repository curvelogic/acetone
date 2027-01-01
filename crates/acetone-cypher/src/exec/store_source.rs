//! A lazy, store-backed [`GraphSource`] (ADR-0040, `acetone-cbl.11`).
//!
//! [`GraphSnapshot`](crate::exec::GraphSnapshot) materialises a whole version up
//! front. This source instead reads only what each query touches, straight from
//! the stored prolly maps of an [`acetone_graph::repo::Snapshot`]:
//!
//! - an `IndexSeek` reads only the matching `idx/<name>` entries and fetches
//!   only those node records (the scalability win the secondary index exists
//!   for);
//! - `expand` reads only a node's incident edges (`edges_fwd`/`edges_rev`);
//! - a match on a label reads only the nodes that bear it (ADR-0139), though in
//!   a version of storage format 1 it passes over the stored bytes of the others;
//! - a match on every node still reads the version, but a seek/expand-anchored
//!   query never reaches it.
//!
//! ## Two correctness hazards, handled here
//!
//! **Lazy reads can fail mid-query.** The [`GraphSource`] methods are infallible
//! (they were designed for a pre-materialised snapshot). A store read that fails
//! here is recorded in [`StoreBackedSource::error`] and returned as empty/None;
//! the caller drains it with [`StoreBackedSource::take_error`] after execution
//! and turns it into a query error, so a corrupt read surfaces rather than
//! silently dropping rows.
//!
//! **Raw stored keys vs. rendered scan matches.** The stored index keys the
//! *raw typed* value, but a scan matches a `Bytes`/temporal property by its
//! *string rendering* (the [`Value::Stored`] carrier decays to a string under
//! `eq3`). A raw-keyed probe would miss those,
//! under-selecting. So `nodes_by_index` only serves a pin when a raw
//! probe cannot miss: numeric and boolean pins always (they never cross-type
//! match a rendering), a string pin only when the indexed property's declared
//! type is a non-deferred scalar; otherwise it falls back to a scan (`None`).
//!
//! `nodes_by_key` applies the *same* rule to a primary-key pin, against the
//! key property's declared type (`acetone-2ck.17`) — one shared predicate,
//! [`string_probe_is_exact`]. Until ADR-0066 made a declared type a checked
//! constraint there was nothing for a key pin to trust, so every string key
//! pin declined and a primary-key point lookup cost a full scan. A lookup that
//! finds nothing answers empty (ADR-0120), so the rule guards that too.
//!
//! A node is stored under the key of its primary label. Those that bear the
//! looked-up label as a secondary one are filed by their values of its key the
//! first time the label is looked up, and found there (ADR-0140).
//!
//! **A node that reads as having another key than the one it is stored under**
//! would be missed by a lookup of that key, and by one of an index on it. So a
//! lookup goes by a stored key only where no node contradicts it (ADR-0142).

use std::cell::{Cell, OnceCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;

use acetone_graph::GraphError;
use acetone_graph::repo::Snapshot;
use acetone_model::Value as ModelValue;
use acetone_model::graph_keys::{NodeKey, index_value_prefix, prefix_successor};
use acetone_model::manifest::LabelMap;
use acetone_model::records::NodeRecord;
use acetone_model::schema::{PropertyType, SchemaEntry};
use std::ops::Bound;

use crate::ast::Direction;
use crate::exec::adapter::{cartesian_probes, equal_numbers, node_value, rel_value};
use crate::exec::changed_nodes::{ByValue, file};
use crate::exec::governor::ReadLimits;
use crate::exec::source::{GraphSource, SeekProbe};
use crate::exec::value::{EntityId, NodeValue, RelValue, Value};

/// Whether a raw probe on the *string* encoding can be trusted not to miss a
/// row, given the property's declared type (`None` = undeclared).
///
/// The hazard: a `Bytes` or temporal value is stored raw but compares equal to
/// its string **rendering** at runtime, because an ADR-0038 [`Value::Stored`]
/// carrier decays to that rendering under `eq3`. A probe on the string
/// encoding alone would not visit it — under-selection, which
/// candidate-superset semantics forbid. Only a declaration that rules a
/// deferred value out makes the probe exact.
///
/// One predicate, two callers — the seek over a declared index
/// (`probe_value`) and the seek over a primary key (`nodes_by_key`,
/// `acetone-2ck.17`). They were two copies of this rule; a divergence would be
/// a silent wrong-answer bug on one path only.
///
/// This is trustworthy because ADR-0066 made a declared type a **constraint**,
/// for key properties as much as record properties. Before that it was an
/// assertion nothing checked. Enforcement binds every *writer*: a save judges
/// what it writes, and pre-existing data whenever a type is newly declared or
/// changed (ADR-0129; `save_unchecked` does too), and a merge its changed keys.
/// Data from before that, or from a history rewrite, can still contradict its
/// declaration, and a version says which labels that is so of
/// ([`StoreBackedSource::types_hold`], ADR-0141).
///
/// One readable state sits outside every writer's reach, by design: a
/// conflicted merge persists its merged manifest as the workspace before
/// validation refuses the commit. There, a declaration can be false of the
/// data beside it — so [`StoreBackedSource::new`] records every declared type
/// as absent while conflicts are present, and this predicate is never
/// consulted with anything to trust (`acetone-7qw.14`).
fn string_probe_is_exact(declared: Option<PropertyType>) -> bool {
    matches!(
        declared,
        Some(PropertyType::String | PropertyType::Int | PropertyType::Float | PropertyType::Bool)
    )
}

/// A declared index the store-backed seek can serve (single or
/// composite — ADR-0027, acetone-0c7).
struct IndexInfo {
    label: String,
    /// The indexed properties, in declared order.
    properties: Vec<String>,
    /// Each property's declared type, if the schema types it — the
    /// discriminator for whether a string pin is safe to seek (see the
    /// module docs), per component.
    property_types: Vec<Option<PropertyType>>,
    /// The labels with one of the properties in their key, worked out when a
    /// lookup first asks: most queries use few of the indexes.
    keyed_labels: OnceCell<Vec<String>>,
}

/// A [`GraphSource`] that reads lazily from a stored [`Snapshot`].
pub struct StoreBackedSource<'s> {
    snapshot: &'s Snapshot<'s>,
    /// label → key property names (to re-expose key values as properties).
    key_names: HashMap<String, Vec<String>>,
    /// Relationship type -> its declared discriminator property name, for
    /// re-exposing the key's discriminator on read (acetone-z093.5).
    disc_names: HashMap<String, String>,
    /// label → each key property's declared type, **by key position**, so a
    /// key pin can be guarded exactly as an index pin is (`acetone-2ck.17`).
    /// A missing label, or a position the schema does not cover, reads as
    /// undeclared and therefore declines a string pin.
    key_types: HashMap<String, Vec<Option<PropertyType>>>,
    /// index name → its label, ordered properties and per-component types.
    indexes: HashMap<String, IndexInfo>,
    /// The first store read error hit during a query, surfaced by the caller.
    error: Cell<Option<GraphError>>,
    /// Memoised nodes-map cardinality estimate. The snapshot is immutable
    /// for the source's lifetime, so this is sampled once rather than once
    /// per incoming row — recomputing it charged the estimator's chunk reads
    /// to every re-anchored seek, +43% on the per-row point-seek path
    /// (PR #224 review finding 3).
    node_count: Cell<Option<usize>>,
    /// The declared labels with a node that a key lookup may not see, read
    /// once if a lookup finds nothing.
    unseen: OnceCell<HashSet<String>>,
    /// The labels that a node contradicts, read once if a lookup asks
    /// ([`Self::types_hold`], [`Self::keys_hold`]).
    mistyped: OnceCell<BTreeSet<String>>,
    /// For each declared label, the nodes that bear it only as a secondary one,
    /// by their values of its key: read when the label is first looked up.
    /// `None` within where they cannot be kept, and only a scan can tell.
    borne: HashMap<String, OnceCell<Option<ByValue>>>,
    /// Estimated bytes of `borne`.
    borne_bytes: Cell<u64>,
    limits: ReadLimits,
}

impl<'s> StoreBackedSource<'s> {
    /// Build over `snapshot`, using `schema` for key-property names and
    /// the seekable declared indexes (single and composite).
    pub fn new(snapshot: &'s Snapshot<'s>, schema: &[SchemaEntry]) -> Self {
        // An UNFINISHED MERGE does not get to have its declarations believed
        // (`acetone-7qw.14`). A merge persists its merged manifest as the
        // workspace and rebuilds the indexes over the merged nodes before
        // `validate_merged` runs; commit is refused, but that workspace is
        // live and queryable, and it is exactly where one branch's tightened
        // declaration can sit beside the other branch's contradicting data.
        //
        // The signal is `Snapshot::merge_in_progress`, NOT `conflicts` alone.
        // Graph validation short-circuits when cell conflicts are present, and
        // resolving those clears the map unconditionally — so keying off the
        // map handed trust back the moment a user finished resolving and
        // queried to check the result, which is the worst possible moment
        // (PR #228 review, blocker 1).
        //
        // No write-time check can gate this, by design: conflicts are data
        // rather than errors (ADR-0007), so the state is legitimate. The
        // reader is what has to stop trusting. Recording every type as absent
        // sends both string-pin guards — `probe_value` and `nodes_by_key` —
        // down the scan path, which is correct and merely slower.
        //
        // Scoped deliberately: it costs only string pins, only while a merge
        // is unresolved. Numeric and boolean pins are sound whatever the
        // schema says, and ranges never consult a declared type. The
        // alternative — tracking which properties carry a `WrongType`
        // conflict — is more machinery for a state that should be transient,
        // and it would still have to answer "what if the merge is resolved
        // mid-query". A conflicted workspace is when a user queries to decide
        // how to RESOLVE, and a short answer there is worse than a slow one.
        let trust_declarations = !snapshot.merge_in_progress();
        let mut key_names: HashMap<String, Vec<String>> = HashMap::new();
        let mut disc_names: HashMap<String, String> = HashMap::new();
        let mut key_types: HashMap<String, Vec<Option<PropertyType>>> = HashMap::new();
        let mut label_types: HashMap<String, BTreeMap<String, PropertyType>> = HashMap::new();
        for entry in schema {
            if let SchemaEntry::RelType { name, def } = entry
                && let Some(disc) = def.discriminator()
            {
                disc_names.insert(name.clone(), disc.to_owned());
            }
            if let SchemaEntry::Label { name, def } = entry {
                key_names.insert(name.clone(), def.key().to_vec());
                key_types.insert(
                    name.clone(),
                    def.key()
                        .iter()
                        .map(|property| {
                            trust_declarations
                                .then(|| def.types().get(property).copied())
                                .flatten()
                        })
                        .collect(),
                );
                if trust_declarations {
                    label_types.insert(name.clone(), def.types().clone());
                }
            }
        }
        let mut indexes: HashMap<String, IndexInfo> = HashMap::new();
        for entry in schema {
            if let SchemaEntry::Index { name, def } = entry {
                let property_types = def
                    .properties()
                    .iter()
                    .map(|property| {
                        label_types
                            .get(def.label())
                            .and_then(|types| types.get(property))
                            .copied()
                    })
                    .collect();
                indexes.insert(
                    name.clone(),
                    IndexInfo {
                        label: def.label().to_owned(),
                        properties: def.properties().to_vec(),
                        property_types,
                        keyed_labels: OnceCell::new(),
                    },
                );
            }
        }
        let borne = key_names
            .keys()
            .map(|label| (label.clone(), OnceCell::new()));
        StoreBackedSource {
            snapshot,
            borne: borne.collect(),
            borne_bytes: Cell::new(0),
            key_names,
            disc_names,
            key_types,
            indexes,
            error: Cell::new(None),
            node_count: Cell::new(None),
            unseen: OnceCell::new(),
            mistyped: OnceCell::new(),
            limits: ReadLimits::default(),
        }
    }

    /// Give up a long read, or one that would keep too much, at `limits`.
    pub(crate) fn with_limits(mut self, limits: ReadLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Take the first store read error hit during a query, if any. The caller
    /// runs this after execution: a lazy read cannot return its error through
    /// the infallible [`GraphSource`] trait, so it is recorded and drained here.
    pub fn take_error(&self) -> Option<GraphError> {
        self.error.take()
    }

    /// Record the first error and yield the fallback the trait method returns.
    /// A later error is a downstream symptom of the first, so the first is kept.
    pub(crate) fn fail<T>(&self, error: GraphError, fallback: T) -> T {
        let first = self.error.take().or(Some(error));
        self.error.set(first);
        fallback
    }

    /// How many candidates a seek over this snapshot may materialise before
    /// declining, sampling the nodes map at most once per source.
    ///
    /// `None` means the nodes map could not be sampled, which the callers
    /// treat as "cannot serve" — a scan is always a correct answer.
    fn candidate_budget(&self) -> Option<usize> {
        let rows = match self.node_count.get() {
            Some(cached) => cached,
            None => {
                let sampled = self.snapshot.estimate_nodes()?;
                self.node_count.set(Some(sampled));
                sampled
            }
        };
        Some(candidate_cap(rows))
    }

    /// Whether every node that bears `label` holds what the label declares, so
    /// that [`string_probe_is_exact`] can be asked of its types (ADR-0141).
    /// False if that cannot be told: the scan then answers, and reports a failed
    /// read or a passed deadline itself.
    ///
    /// In storage format 1 this reads every node, so ask it last.
    fn types_hold(&self, label: &str) -> bool {
        if self.mistyped.get().is_none()
            && let Ok(mistyped) = self.snapshot.mistyped_labels(self.limits.deadline)
        {
            let _ = self.mistyped.set(mistyped);
        }
        self.mistyped
            .get()
            .is_some_and(|mistyped| !mistyped.contains(label))
    }

    /// Whether every node that `label` is the primary label of reads as having
    /// the key it is stored under (ADR-0142). A lookup would miss another, which
    /// an earlier version may have stored, or one side of an unfinished merge
    /// (ADR-0096). False if that cannot be told, as for [`Self::types_hold`].
    ///
    /// In storage format 1 this passes over every node, so ask it after
    /// [`Self::types_hold`], whose answer serves for both.
    fn keys_hold(&self, label: &str) -> bool {
        let unrecorded = self.snapshot.manifest().secondary_labels == LabelMap::Unrecorded;
        if unrecorded && self.mistyped.get().is_none() {
            // Most records need no decoding for this.
            self.keys_are_as_declared(label)
        } else {
            self.types_hold(label)
        }
    }

    /// Whether every node reads as having the values that the index files it by.
    /// The index takes a key property from the key, and a query from the record
    /// where that has one, so only a property in some label's key is in doubt.
    fn index_holds(&self, info: &IndexInfo) -> bool {
        let keyed_labels = info.keyed_labels.get_or_init(|| {
            let keyed = |key: &[String]| key.iter().any(|p| info.properties.contains(p));
            let labels = self.key_names.iter().filter(|(_, key)| keyed(key));
            labels.map(|(label, _)| label.clone()).collect()
        });
        keyed_labels.iter().all(|label| self.keys_hold(label))
    }

    /// Whether a lookup sees every node that `label` is the primary label of,
    /// so that a scan finds none it missed. False if that cannot be told: the
    /// scan then answers, and reports a failed read or a passed deadline itself.
    fn keys_are_as_declared(&self, label: &str) -> bool {
        if self.unseen.get().is_none()
            && let Ok(Some(found)) = self.labels_with_unseen_nodes()
        {
            let _ = self.unseen.set(found);
        }
        self.unseen
            .get()
            .is_some_and(|unseen| !unseen.contains(label))
    }

    /// The declared labels with a node that a scan could match and a lookup of
    /// its stored key would not see, or `None` if the deadline passes first.
    ///
    /// The key of such a node is not what the schema says, as during a merge
    /// (ADR-0096) or where an earlier version declared the label over data that
    /// contradicts it (ADR-0066, ADR-0094).
    fn labels_with_unseen_nodes(&self) -> Result<Option<HashSet<String>>, GraphError> {
        const NODES_PER_CLOCK_READ: usize = 1024;
        let mut unseen = HashSet::new();
        for (at, node) in self.snapshot.scan_nodes()?.enumerate() {
            if at % NODES_PER_CLOCK_READ == 0 && self.limits.out_of_time() {
                return Ok(None);
            }
            let (key, record) = node?;
            // What a damaged record holds cannot be told.
            NodeRecord::decode_secondary_labels(&record)?;
            let key = NodeKey::decode(&key)?;
            if !unseen.contains(key.label()) && !self.key_is_as_declared(&key, &record)? {
                unseen.insert(key.label().to_owned());
            }
        }
        Ok(Some(unseen))
    }

    /// Whether a node reads as having the key it is stored under, and that key
    /// is of the declared shape and types. True of an undeclared label.
    fn key_is_as_declared(&self, key: &NodeKey, record: &[u8]) -> Result<bool, GraphError> {
        let (Some(names), Some(types)) = (
            self.key_names.get(key.label()),
            self.key_types.get(key.label()),
        ) else {
            return Ok(true);
        };
        let values = key.key();
        if values.len() != names.len()
            || types
                .iter()
                .zip(values)
                .any(|(declared, value)| declared.is_some_and(|d| !d.matches(value)))
        {
            return Ok(false);
        }
        // A key property in the record is what the node reads as. Its name is
        // in the record's bytes, so most records need no decoding.
        let named = |name: &String| {
            name.is_empty() || record.windows(name.len()).any(|w| w == name.as_bytes())
        };
        if !names.iter().any(named) {
            return Ok(true);
        }
        let record = NodeRecord::decode(record)?;
        Ok(names
            .iter()
            .zip(values)
            .all(|(name, value)| record.properties().get(name).is_none_or(|p| p == value)))
    }

    /// The nodes that bear `label` only as a secondary one and whose values of
    /// its key may equal `values`, in key order. `None` if a scan must tell.
    fn borne_with_key(&self, label: &str, values: &[Value]) -> Option<BTreeSet<EntityId>> {
        let filed = self.borne.get(label)?.get_or_init(|| {
            self.file_borne(label)
                .unwrap_or_else(|e| self.fail(e, None))
        });
        let filed = filed.as_ref()?;
        if filed.is_empty() {
            return Some(BTreeSet::new());
        }
        let probes = cartesian_probes(&values.iter().collect::<Vec<_>>())?;
        let mut found = BTreeSet::new();
        for ids in probes.iter().filter_map(|probe| filed.get(probe)) {
            // Each is read by itself, and any number may share a value.
            if found.len() + ids.len() > CANDIDATE_FLOOR
                && found.len() + ids.len() > self.candidate_budget()?
            {
                return None;
            }
            found.extend(ids.iter().cloned());
        }
        Some(found)
    }

    /// The nodes that bear `label` only as a secondary one, by their values of
    /// its key, or `None` if the query's limits come first. One that lacks a
    /// value is left out, since no lookup can mean it.
    fn file_borne(&self, label: &str) -> Result<Option<ByValue>, GraphError> {
        const NODES_PER_CLOCK_READ: usize = 1024;
        let mut filed = ByValue::new();
        let Some(names) = self.key_names.get(label) else {
            return Ok(Some(filed));
        };
        // A version that lists them gives only those. In one that does not,
        // each node passed over counts towards the next look at the clock.
        type Nodes<'a> =
            Box<dyn Iterator<Item = Result<Option<(NodeKey, NodeRecord)>, GraphError>> + 'a>;
        let nodes: Nodes<'_> = if self.snapshot.manifest().secondary_labels == LabelMap::Unrecorded
        {
            Box::new(self.snapshot.scan_nodes_outside(label).map(move |node| {
                let (key, record) = node?;
                let borne = NodeRecord::decode_secondary_labels(&record)?
                    .iter()
                    .any(|borne| borne == label);
                if !borne {
                    return Ok(None);
                }
                Ok(Some((NodeKey::decode(&key)?, NodeRecord::decode(&record)?)))
            }))
        } else {
            let listed = self.snapshot.nodes_of_secondary_label(label)?;
            Box::new(listed.map(|node| node.map(Some)))
        };
        // Counted for good only once the label is filed.
        let mut held = self.borne_bytes.get();
        for (at, node) in nodes.enumerate() {
            if at % NODES_PER_CLOCK_READ == 0 && self.limits.out_of_time() {
                return Ok(None);
            }
            let Some((key, record)) = node? else {
                continue;
            };
            let node = node_value(&key, &record, &self.key_names);
            held = held.saturating_add(file(&node, names, &mut filed));
            if held > self.limits.kept_bytes {
                return Ok(None);
            }
        }
        self.borne_bytes.set(held);
        Ok(Some(filed))
    }

    /// Fetch and build one node by its stored key, recording any read error.
    fn node_from_key(&self, key: &NodeKey) -> Option<NodeValue> {
        match self.snapshot.get_node(key) {
            Ok(Some(record)) => Some(node_value(key, &record, &self.key_names)),
            Ok(None) => None,
            Err(e) => self.fail(e, None),
        }
    }

    /// Decode an entity id back to its stored node key. The id is exactly the
    /// `nodes`-map key encoding ([`NodeKey::encode`]), so this round-trips.
    fn key_of(&self, id: &EntityId) -> Option<NodeKey> {
        NodeKey::decode(id.bytes()).ok()
    }

    /// Probe alternatives for the `component`-th indexed property: the
    /// candidate raw model values whose stored index key the pin could
    /// equal, or `None` to fall back to a scan (the pin cannot be
    /// served exactly).
    fn probe_value(
        &self,
        info: &IndexInfo,
        component: usize,
        value: &Value,
    ) -> Option<Vec<ModelValue>> {
        match value {
            // A null pin selects nothing, nor does NaN below (indexes are
            // null/NaN-blind).
            Value::Null => Some(Vec::new()),
            // A list pin needs element-wise equality no byte bucket serves.
            Value::List(_) => None,
            // A stored date or byte string read from an earlier row equals
            // both its own encoding and its text: scan.
            Value::Stored(_) => None,
            // A numeric pin is always safe: it can never cross-type match a
            // Bytes/temporal *rendering* (a hex/debug string), so no raw entry
            // is missed. Probe BOTH numeric encodings (3 = 3.0).
            Value::Int(_) | Value::Float(_) => equal_numbers(value),
            Value::Bool(b) => Some(vec![ModelValue::Bool(*b)]),
            // A string pin could equal a Bytes/temporal value's rendering, which
            // is keyed raw — so a raw probe would miss it. Safe only when the
            // property's declared type rules out a deferred value.
            Value::String(s) => {
                let declared = info.property_types.get(component).copied().flatten();
                if string_probe_is_exact(declared) && self.types_hold(&info.label) {
                    Some(vec![ModelValue::String(s.clone())])
                } else {
                    None
                }
            }
            // Non-storable kinds never index.
            Value::Map(_) | Value::Node(_) | Value::Relationship(_) | Value::Path(_) => {
                Some(Vec::new())
            }
        }
    }
}

/// How many candidates a seek may materialise before it should decline and
/// let the scan answer (acetone-2ck.2).
///
/// A seek does one **random** point read per matching row; the scan it
/// replaces reads the nodes map **sequentially**. Firing regardless is what
/// made a declared index able to make a query *slower*: 3.7x at 2.9%
/// selectivity, 18x at 20%, and up to 53x on a small label. So the budget is
/// a **fraction of the scan's own cost**, not a constant.
///
/// `BREAK_EVEN_PERMILLE` is that fraction, measured on this project's
/// loose-object store by timing the two primitives directly — a full
/// sequential read of the nodes map against a batch of random point reads —
/// across node sizes from 29 to 1036 bytes per row and 50k to 200k rows:
///
/// ```text
///   29 bytes/row,   50k rows:  scan  28.4ms, point read 201us -> 0.28%
///   235 bytes/row,  50k rows:  scan  23.5ms, point read 150us -> 0.31%
///   1036 bytes/row, 50k rows:  scan  56.1ms, point read 185us -> 0.61%
///   29 bytes/row,  200k rows:  scan 179.9ms, point read 249us -> 0.36%
/// ```
///
/// An earlier version of this model made the fraction proportional to bytes
/// per row, reasoning that a scan over fat records costs more and so buys
/// the seek more room. **The measurement above refutes that**: 36x the bytes
/// moves break-even by about 2x, because a point read is dominated by
/// per-object overhead rather than by size, and a scan by per-entry decoding.
/// The fraction is near enough constant, so the model is a constant, and the
/// `SizeEstimate`-carrying variant was abandoned rather than shipped.
///
/// End to end, a query costs more than these primitives on both sides, which
/// dilutes the ratio: measured that way break-even is nearer 1%. That is the
/// number to calibrate to, since it is what a user experiences — but 2% ran
/// 1.9x *slower* than the scan on a small-record shape (PR #224 review
/// finding 4), so it is the ceiling of the range and not its middle. Packed
/// stores make random reads cheaper still, so calibrating on loose objects is
/// the conservative direction.
///
/// The floor keeps point-lookup-shaped queries working on tiny graphs, where
/// a scan is cheap anyway so a wrong choice costs little.
///
/// An earlier version tiered on the index's prolly height, which fails
/// structurally: height changes once per fanout (~10x in entries), so one
/// tier spans a 10x range of cardinalities.
/// Dividing rather than multiplying-then-dividing is deliberate: the estimate
/// is an `f64` product cast with `as usize`, which **saturates**, so a
/// pathological tree can present `usize::MAX` here. `rows * 5 / 1000`
/// overflows above `usize::MAX / 5` — a debug-build panic on a crafted
/// repository (PR #224 review finding 1). `rows / 200` is the same 0.5% and
/// cannot overflow.
pub fn candidate_cap(estimated_rows: usize) -> usize {
    const BREAK_EVEN_ONE_IN: usize = 200; // 0.5%
    (estimated_rows / BREAK_EVEN_ONE_IN).max(CANDIDATE_FLOOR)
}

pub use crate::exec::source::CANDIDATE_FLOOR;

impl GraphSource for StoreBackedSource<'_> {
    fn all_nodes(&self) -> Vec<NodeValue> {
        match self.snapshot.nodes() {
            Ok(nodes) => nodes
                .iter()
                .map(|(key, record)| node_value(key, record, &self.key_names))
                .collect(),
            Err(e) => self.fail(e, Vec::new()),
        }
    }

    fn nodes_by_labels(&self, labels: &[String]) -> Vec<NodeValue> {
        let mut nodes = Vec::new();
        self.visit_nodes(labels, &mut |node| {
            nodes.push(node);
            ControlFlow::Continue(())
        });
        nodes
    }

    fn visit_nodes(&self, labels: &[String], f: &mut dyn FnMut(NodeValue) -> ControlFlow<()>) {
        let nodes = match self.snapshot.nodes_bearing(labels) {
            Ok(nodes) => nodes,
            Err(e) => return self.fail(e, ()),
        };
        for item in nodes {
            let (key, record) = match item {
                Ok(node) => node,
                Err(e) => return self.fail(e, ()),
            };
            if f(node_value(&key, &record, &self.key_names)).is_break() {
                return;
            }
        }
    }

    fn nodes_by_key(&self, label: &str, key_values: &[Value]) -> Option<Vec<NodeValue>> {
        let tuples = self.key_probe_tuples(label, key_values)?;
        let borne = self.borne_with_key(label, key_values)?;
        let mut out = Vec::new();
        for tuple in tuples {
            // What cannot be a key is the key of no node.
            let Ok(key) = NodeKey::new(label, tuple) else {
                continue;
            };
            match self.snapshot.get_node(&key) {
                Ok(Some(record)) => out.push(node_value(&key, &record, &self.key_names)),
                Ok(None) => {}
                Err(e) => return self.fail(e, None),
            }
        }
        out.extend(borne.iter().filter_map(|id| self.node(id)));
        // The list of mistyped labels says that no node here reads as having
        // the key, but not of one whose record is damaged. The pass meets one
        // whose labels cannot be read, and the scan then reports it, where this
        // would say that there is none.
        (!out.is_empty() || self.keys_are_as_declared(label)).then_some(out)
    }

    fn has_key(&self, label: &str, key: &[String]) -> bool {
        self.key_names.get(label).is_some_and(|names| names == key)
    }

    fn key_names(&self, label: &str) -> Option<&[String]> {
        self.key_names.get(label).map(Vec::as_slice)
    }

    fn nodes_by_index(
        &self,
        index_name: &str,
        properties: &[String],
        values: &[&Value],
    ) -> Option<Vec<NodeValue>> {
        let candidates = self.index_equality_keys(index_name, properties, values)?;
        // Only now, with the whole candidate set known to be under budget,
        // pay for the point reads.
        let mut out = Vec::with_capacity(candidates.len());
        for key in &candidates {
            if let Some(node) = self.node_from_key(key) {
                out.push(node);
            }
        }
        Some(out)
    }

    fn nodes_by_index_range(
        &self,
        index_name: &str,
        property: &str,
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
    ) -> Option<Vec<NodeValue>> {
        let candidates = self.index_range_keys(index_name, property, lower, upper)?;
        // Point reads only once the whole set is known to be under budget.
        let mut out = Vec::with_capacity(candidates.len());
        for key in &candidates {
            if let Some(node) = self.node_from_key(key) {
                out.push(node);
            }
        }
        Some(out)
    }

    fn seek_budget(&self) -> usize {
        self.candidate_budget().unwrap_or(CANDIDATE_FLOOR)
    }

    fn seek_count(&self, probe: &SeekProbe) -> Option<usize> {
        match probe {
            // A key pin reads one node for each probe tuple (≤16), and those
            // that bear the label as a secondary one, which the seek files too.
            SeekProbe::Key { label, values } => {
                let own = self.key_probe_tuples(label, values)?.len();
                Some(own + self.borne_with_key(label, values)?.len())
            }
            SeekProbe::Index {
                name,
                properties,
                values,
            } => {
                let refs: Vec<&Value> = values.iter().collect();
                self.index_equality_keys(name, properties, &refs)
                    .map(|keys| keys.len())
            }
            SeekProbe::Range {
                name,
                property,
                lower,
                upper,
            } => self
                .index_range_keys(
                    name,
                    property,
                    lower.as_ref().map(|(v, i)| (v, *i)),
                    upper.as_ref().map(|(v, i)| (v, *i)),
                )
                .map(|keys| keys.len()),
        }
    }

    fn expand(
        &self,
        node: &EntityId,
        direction: Direction,
        types: &[String],
    ) -> Vec<(RelValue, NodeValue)> {
        let Some(key) = self.key_of(node) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let type_ok = |rtype: &str| types.is_empty() || types.iter().any(|t| t == rtype);

        // Out-edges first (matching GraphSnapshot's order), then in-edges.
        if matches!(direction, Direction::Out | Direction::Undirected) {
            match self.snapshot.out_edges(&key) {
                Ok(edges) => {
                    for (edge, record) in edges {
                        if !type_ok(edge.rtype()) {
                            continue;
                        }
                        if let Some(neighbour) = self.node_from_key(edge.dst()) {
                            out.push((rel_value(&edge, &record, &self.disc_names), neighbour));
                        }
                    }
                }
                Err(e) => return self.fail(e, Vec::new()),
            }
        }
        if matches!(direction, Direction::In | Direction::Undirected) {
            match self.snapshot.in_edges(&key) {
                Ok(edges) => {
                    for (edge, record) in edges {
                        // A self-loop is already emitted by the out pass; skip
                        // its second sighting under Undirected.
                        if direction == Direction::Undirected && edge.src() == &key {
                            continue;
                        }
                        if !type_ok(edge.rtype()) {
                            continue;
                        }
                        if let Some(neighbour) = self.node_from_key(edge.src()) {
                            out.push((rel_value(&edge, &record, &self.disc_names), neighbour));
                        }
                    }
                }
                Err(e) => return self.fail(e, Vec::new()),
            }
        }
        out
    }

    fn node(&self, id: &EntityId) -> Option<NodeValue> {
        let key = self.key_of(id)?;
        self.node_from_key(&key)
    }
}

/// One half-open byte range over an index map, as
/// [`range_families`](crate::exec::adapter::range_families) emits them: a
/// numeric predicate yields one per numeric family (int, float).
type ByteRange = (Bound<Vec<u8>>, Bound<Vec<u8>>);

/// The outcome of collecting a probe's candidates under a budget.
///
/// Over-budget is its own variant rather than a length the caller compares,
/// because the two are not equivalent: probes are de-duplicated across
/// families and composite tuples, so a walk that stopped early can still
/// yield *fewer* than `cap` distinct keys. Reporting that by length would
/// let the caller mistake a truncated walk for a complete one and return a
/// short answer — under-selection, which is a wrong answer, not a slow one.
enum Candidates {
    /// Every candidate the probe matches.
    Complete(Vec<NodeKey>),
    /// The probe matches more than the budget allows.
    OverBudget,
}

impl StoreBackedSource<'_> {
    /// The candidate keys of a numeric range, stopping once more than `cap`
    /// have been walked. `None` means the index is missing or a read failed.
    fn range_candidates(
        &self,
        index_name: &str,
        head: &[u8],
        families: &[ByteRange],
        cap: usize,
    ) -> Option<Candidates> {
        let mut seen: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
        let mut candidates: Vec<NodeKey> = Vec::new();
        for (start, end) in families {
            let lifted = |bytes: &[u8]| {
                let mut k = head.to_vec();
                k.extend_from_slice(bytes);
                k
            };
            // Inclusivity is expressed against the *value region*: a key
            // for value v continues past v's encoding (list terminator,
            // then the node key), so an inclusive upper bound must run to
            // the successor of that region, and an exclusive lower bound
            // must start there.
            //
            // INVARIANT (PR #221 review finding 5): the two arms that
            // apply `prefix_successor` — exclusive lower, inclusive upper
            // — require a COMPLETE value encoding. `range_families` also
            // emits bare family-tag sentinels (`[0x04]`, `[0x05]`, …),
            // and those only ever appear on the inclusive-lower and
            // exclusive-upper arms, which pass the bytes through
            // untouched. If that ever changed, `prefix_successor` on a
            // lone `[0x04]` would yield `[0x05]` and silently skip the
            // whole int family — under-selection, while the in-memory
            // source stayed correct. The debug assertion below pins it.
            debug_assert!(
                !matches!(&start, Bound::Excluded(v) if v.len() == 1),
                "a bare family sentinel must not reach the exclusive-lower arm"
            );
            debug_assert!(
                !matches!(&end, Bound::Included(v) if v.len() == 1),
                "a bare family sentinel must not reach the inclusive-upper arm"
            );
            let start = match start {
                Bound::Included(v) => Bound::Included(lifted(v)),
                Bound::Excluded(v) => match prefix_successor(&lifted(v)) {
                    Some(next) => Bound::Included(next),
                    None => continue,
                },
                Bound::Unbounded => Bound::Included(head.to_vec()),
            };
            let end = match end {
                Bound::Included(v) => match prefix_successor(&lifted(v)) {
                    Some(next) => Bound::Excluded(next),
                    None => Bound::Unbounded,
                },
                Bound::Excluded(v) => Bound::Excluded(lifted(v)),
                Bound::Unbounded => match prefix_successor(head) {
                    Some(next) => Bound::Excluded(next),
                    None => Bound::Unbounded,
                },
            };
            // Budget across families: the int and float halves of one
            // numeric range share the cap, so their sum decides.
            let remaining = cap.saturating_sub(seen.len());
            match self.snapshot.index_range(index_name, start, end, remaining) {
                Ok(None) => return None,
                Ok(Some(keys)) => {
                    if keys.len() > remaining {
                        return Some(Candidates::OverBudget);
                    }
                    for key in keys {
                        let Ok(encoded) = key.encode() else { continue };
                        if seen.insert(encoded) {
                            candidates.push(key);
                        }
                    }
                }
                Err(e) => return self.fail(e, None),
            }
        }
        Some(Candidates::Complete(candidates))
    }

    /// The probe tuples a primary-key pin expands to (numeric dual
    /// encodings, declared-type string guard, ≤16 combinations) — the
    /// candidate stage of [`GraphSource::nodes_by_key`], separated so
    /// costed anchor choice can size a `KeySeek` without touching the
    /// store (acetone-7qw.10): the tuple count bounds the point reads the
    /// seek would pay.
    fn key_probe_tuples(&self, label: &str, key_values: &[Value]) -> Option<Vec<Vec<ModelValue>>> {
        // A primary-key pin is an exact lookup in the nodes map — the
        // cheapest seek there is, and the one the shipped read path was
        // missing entirely (Phase 9 security review finding 7).
        //
        // Candidate-superset semantics as everywhere else: probe both
        // numeric encodings (3 == 3.0 in openCypher but they encode
        // differently), and a probe set we cannot form means "cannot
        // serve": the caller scans.
        //
        // Values for a key of another shape, as a hint bound against another
        // version's schema may carry, are not a lookup that can miss.
        let key_types = self
            .key_types
            .get(label)
            .filter(|types| types.len() == key_values.len())?;
        let mut per_component: Vec<Vec<ModelValue>> = Vec::with_capacity(key_values.len());
        for (component, value) in key_values.iter().enumerate() {
            let alternatives = match value {
                // Null/NaN can never be a key value (keys are non-null),
                // so nothing matches; the scan says so.
                Value::Null => return None,
                Value::Float(f) if f.is_nan() => return None,
                Value::Int(_) | Value::Float(_) => equal_numbers(value)?,
                // A STRING pin is served only when the key property's
                // DECLARED type rules out a deferred value — the same
                // guard, and the same shared predicate, that `probe_value`
                // applies to an index pin. Without it, a Bytes/temporal key
                // value compares equal to its string *rendering* at runtime
                // (ADR-0038 carriers decay under eq3) while the stored
                // encodings differ, so a probe on the string encoding alone
                // would MISS such a node — under-selection, which
                // candidate-superset semantics forbid (PR #219 review
                // blocker 3, a wrong-answer regression). Keys had no guard
                // until `acetone-2ck.17`, so every string key pin scanned:
                // a primary-key point lookup, the most valuable seek there
                // is, cost a full 110,200-node scan.
                Value::String(s) => {
                    let declared = key_types.get(component).copied().flatten();
                    if !string_probe_is_exact(declared) || !self.types_hold(label) {
                        return None;
                    }
                    vec![ModelValue::String(s.clone())]
                }
                // A carrier pin has the same hazard from the other side.
                Value::Stored(_) => return None,
                other => vec![crate::exec::adapter::model_value_of(other)?],
            };
            per_component.push(alternatives);
        }
        let tuples = probe_tuples(&per_component)?;
        self.keys_hold(label).then_some(tuples)
    }

    /// The candidate keys an equality index seek would materialise —
    /// validation, probe expansion and the budgeted index scan, WITHOUT
    /// the per-candidate point reads. Shared by the seek itself and by
    /// costed anchor sizing (acetone-7qw.10).
    fn index_equality_keys(
        &self,
        index_name: &str,
        properties: &[String],
        values: &[&Value],
    ) -> Option<Vec<NodeKey>> {
        let info = self.indexes.get(index_name)?;
        // The hint may have been bound against another version's catalogue
        // (AT clauses); a same-named index over different properties must
        // not serve it (PR #206 review finding 4), and the value tuple
        // must match the declared arity.
        if info.properties.as_slice() != properties || values.len() != properties.len() {
            return None;
        }
        // Per-component probe alternatives, then their bounded cartesian
        // (mirrors adapter.rs::cartesian_probes over byte encodings —
        // keep caps and bail rules aligned): a composite entry's key is
        // the ordered value tuple (ADR-0027).
        let mut per_component: Vec<Vec<ModelValue>> = Vec::with_capacity(values.len());
        for (component, value) in values.iter().enumerate() {
            let probes = self.probe_value(info, component, value)?;
            if probes.is_empty() {
                // A null/NaN component matches nothing (null-blind index).
                return Some(Vec::new());
            }
            per_component.push(probes);
        }
        let tuples = probe_tuples(&per_component)?;
        if !self.index_holds(info) {
            return None;
        }
        // The equality/composite path had no budget at all: it fired
        // however unselective the probe was, which is what made declaring
        // an index able to make a query slower (acetone-2ck.2).
        self.within_budget(|cap| {
            self.equality_candidates(index_name, &info.label, properties, &tuples, cap)
        })
    }

    /// The candidate keys a range index scan would materialise — the
    /// counterpart of [`Self::index_equality_keys`] for bounds
    /// (acetone-7qw.10).
    fn index_range_keys(
        &self,
        index_name: &str,
        property: &str,
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
    ) -> Option<Vec<NodeKey>> {
        // Ranges serve single-property indexes only, and the hint may have
        // been bound against another version's catalogue (AT clauses), so
        // the registry entry must be exactly [property].
        let info = self.indexes.get(index_name)?;
        if info.properties.len() != 1 || info.properties[0] != property {
            return None;
        }
        // Serve NUMERIC bounds only. The hazard is a deferred-typed
        // (Bytes/temporal) stored value, which the runtime compares as its
        // string *rendering* while the index holds its own encoding — so a
        // byte range could miss it. A numeric bound is immune, exactly as
        // `probe_value` argues for equality pins: a string rendering never
        // compares less/greater than a number in openCypher (the
        // comparison is null), so no row that the predicate would accept
        // is left out. A non-numeric bound has no such guarantee, so it
        // declines and the scan answers.
        //
        // Gating on the *bounds* rather than on a declared property type is
        // still the right call, though no longer for the original reason:
        // that argument was "`declare-label` does not take property types, so
        // a declared-type test declines on ordinary graphs and the seek never
        // fires". `acetone-2ck.18` gave `declare-label` a `--type` flag, so
        // that premise is gone. What remains is the substantive half — the
        // bounds are what the range actually walks, and an untyped property
        // holding numerics is a perfectly ordinary graph a bounds test serves
        // and a declared-type test would not.
        let numeric_bound = |b: &Option<(&Value, bool)>| {
            b.is_none_or(|(v, _)| matches!(v, Value::Int(_) | Value::Float(_)))
        };
        if !numeric_bound(&lower) || !numeric_bound(&upper) {
            return None;
        }
        // The value ranges themselves come from the same reviewed helper
        // the in-memory source uses (dual int/float families, precision
        // hazards, zero-widening), then are lifted into index-key space.
        let families = crate::exec::adapter::range_families(lower, upper)?;
        if families.is_empty() {
            return Some(Vec::new());
        }
        if !self.index_holds(info) {
            return None;
        }
        // An index key is encode_key([label, [property], [value]]) ++ node
        // key. Everything before the value list is constant, and with ONE
        // element in that list the bytes after `TAG_LIST` sort exactly as
        // the value does — which is what makes a byte range sound here.
        // Derived from the encoder rather than by hand: encode the key
        // with an EMPTY value list and drop the list terminator, leaving
        // exactly the bytes every entry for this index shares, up to and
        // including the value list's opening tag. This cannot drift from
        // the encoding the way a hand-written tag byte could.
        let mut head = acetone_model::keys::encode_key(&[
            ModelValue::String(info.label.clone()),
            ModelValue::List(vec![ModelValue::String(property.to_owned())]),
            ModelValue::List(Vec::new()),
        ])
        .ok()?;
        head.pop()?;

        // A range seek does one RANDOM point read per matching entry;
        // the label scan it replaces reads the nodes map sequentially. So
        // the seek wins only while the range is selective, and loses
        // badly when it is not — measured at up to 37x SLOWER than the
        // scan for a range covering the whole label (PR #221 review
        // blocker). Declining past a cap keeps the selective win and
        // removes the cliff: `None` is the trait's "cannot serve, scan
        // instead", and the scan is always correct.
        //
        // Sized from the estimated scan cost (acetone-2ck.2).
        self.within_budget(|cap| self.range_candidates(index_name, &head, &families, cap))
    }

    /// The candidate keys of an equality/composite probe set, stopping once
    /// more than `cap` have been walked. Every probe's keys are gathered
    /// before the total is judged: an earlier version tested per probe, so a
    /// composite whose rows split across probes paid the point reads for the
    /// first probe before declining on the second (PR #224 review finding 5).
    fn equality_candidates(
        &self,
        index_name: &str,
        label: &str,
        properties: &[String],
        tuples: &[Vec<ModelValue>],
        cap: usize,
    ) -> Option<Candidates> {
        let mut seen: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
        let mut candidates: Vec<NodeKey> = Vec::new();
        for tuple in tuples {
            let prefix = match index_value_prefix(label, properties, tuple) {
                Ok(prefix) => prefix,
                // A value that cannot encode (e.g. a NaN nested somewhere)
                // contributes no entries — it indexes nothing.
                Err(_) => continue,
            };
            let remaining = cap.saturating_sub(seen.len());
            match self
                .snapshot
                .index_scan_capped(index_name, &prefix, remaining)
            {
                // Index map absent though the schema declares it: fall back.
                Ok(None) => return None,
                Ok(Some(keys)) => {
                    if keys.len() > remaining {
                        return Some(Candidates::OverBudget);
                    }
                    for key in keys {
                        let Ok(encoded) = key.encode() else { continue };
                        if seen.insert(encoded) {
                            candidates.push(key);
                        }
                    }
                }
                Err(e) => return self.fail(e, None),
            }
        }
        Some(Candidates::Complete(candidates))
    }

    /// Run `collect` under the seek budget, returning its candidates only if
    /// they fit.
    ///
    /// Two phases, so that a selective seek never pays for the estimator.
    /// A result no larger than [`CANDIDATE_FLOOR`] beats a scan on any graph
    /// big enough for the question to matter, so it is served without
    /// sampling the nodes map at all — which keeps ~50 chunk reads off the
    /// point-lookup path, the very case an index exists for. Only a probe
    /// that clears the floor is worth costing properly.
    fn within_budget<F>(&self, collect: F) -> Option<Vec<NodeKey>>
    where
        F: Fn(usize) -> Option<Candidates>,
    {
        if let Candidates::Complete(keys) = collect(CANDIDATE_FLOOR)? {
            return Some(keys);
        }
        let budget = self.candidate_budget()?;
        match collect(budget)? {
            Candidates::Complete(keys) => Some(keys),
            // Unselective: hand the work back to the scan before paying
            // for a single point read.
            Candidates::OverBudget => None,
        }
    }
}

/// Every combination of one alternative per component, or `None` past 16, or
/// where the count would not fit: a component has up to two alternatives, so a
/// wide key or index multiplies out quickly (PR #219 review finding 4).
fn probe_tuples(per_component: &[Vec<ModelValue>]) -> Option<Vec<Vec<ModelValue>>> {
    let mut combinations: usize = 1;
    for alternatives in per_component {
        combinations = combinations.checked_mul(alternatives.len())?;
        if combinations > 16 {
            return None;
        }
    }
    let mut tuples: Vec<Vec<ModelValue>> = vec![Vec::new()];
    for alternatives in per_component {
        let mut next = Vec::with_capacity(tuples.len() * alternatives.len());
        for prefix in &tuples {
            for alt in alternatives {
                let mut tuple = prefix.clone();
                tuple.push(alt.clone());
                next.push(tuple);
            }
        }
        tuples = next;
    }
    Some(tuples)
}

/// A workspace as storage format 1 has it.
#[cfg(test)]
#[path = "../../tests/common/version_1.rs"]
mod version_1;

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::version_1::as_version_1;
    use super::*;
    use acetone_graph::repo::{InitOptions, Repository};
    use acetone_model::schema::LabelDef;

    /// Out of time, a missed lookup leaves the answer to the scan, which
    /// reports the limit.
    #[test]
    fn a_missed_key_is_not_judged_past_the_deadline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo =
            Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
        let schema = [SchemaEntry::Label {
            name: "N".into(),
            def: LabelDef::new(
                vec!["k".into()],
                [("k".to_owned(), PropertyType::Int)].into(),
                [],
                [],
            )
            .expect("label"),
        }];
        let mut txn = repo.begin_write().expect("begin");
        txn.put_schema(&schema[0]).expect("schema");
        let key = NodeKey::new("N", vec![ModelValue::Int(1)]).expect("key");
        let record = NodeRecord::new([], BTreeMap::new());
        txn.put_node(&key, &record).expect("node");
        txn.save().expect("save");
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let source = |deadline| {
            StoreBackedSource::new(&snapshot, &schema).with_limits(ReadLimits {
                deadline,
                ..ReadLimits::default()
            })
        };
        let found = |deadline, k| {
            source(deadline)
                .nodes_by_key("N", &[Value::Int(k)])
                .map(|nodes| nodes.len())
        };
        assert_eq!(found(None, 2), Some(0));
        assert_eq!(found(Some(Instant::now()), 2), None);
        assert_eq!(found(Some(Instant::now()), 1), Some(1));
    }

    /// Sixty nodes `P` with the label `N`: `v` is 0 in all but one, and `w` is
    /// each one's own. `N` is keyed by `v`, and `O` by `w`. One `Q` is alone.
    #[test]
    fn what_cannot_be_kept_or_is_too_much_to_read_is_scanned_for() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo =
            Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
        let schema = [("P", "p"), ("N", "v"), ("O", "w"), ("Q", "q")].map(|(name, key)| {
            let types = [(key.to_owned(), PropertyType::Int)].into();
            let def = LabelDef::new(vec![key.into()], types, [], []).expect("label");
            let name = name.to_owned();
            SchemaEntry::Label { name, def }
        });
        let mut txn = repo.begin_write().expect("begin");
        for entry in &schema {
            txn.put_schema(entry).expect("schema");
        }
        for p in 0..60 {
            let key = NodeKey::new("P", vec![ModelValue::Int(p)]).expect("key");
            let properties = [("v", i64::from(p == 7)), ("w", p)]
                .map(|(name, value)| (name.to_owned(), ModelValue::Int(value)));
            let record = NodeRecord::new(["N".to_owned(), "O".to_owned()], properties.into());
            txn.put_node(&key, &record).expect("node");
        }
        let alone = NodeKey::new("Q", vec![ModelValue::Int(1)]).expect("key");
        let record = NodeRecord::new([], BTreeMap::new());
        txn.put_node(&alone, &record).expect("node");
        txn.save().expect("save");
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let find = |source: &StoreBackedSource, label: &str, value| {
            let values = vec![Value::Int(value)];
            let found = source.nodes_by_key(label, &values).map(|n| n.len());
            let label = label.to_owned();
            let size = source.seek_count(&SeekProbe::Key { label, values });
            // Two more are for the keys the label could have of its own: an
            // integer, and the equal float.
            assert_eq!(size, found.map(|found| found + 2));
            found
        };
        let source = StoreBackedSource::new(&snapshot, &schema);
        assert_eq!(find(&source, "N", 1), Some(1));
        // More share the value than are worth reading one at a time.
        assert_eq!(find(&source, "N", 0), None);
        let one_label = source.borne_bytes.get();
        assert_eq!(find(&source, "O", 0), Some(1));
        let both_labels = source.borne_bytes.get();
        assert!(both_labels > one_label && one_label > 0);

        let keeping = |kept_bytes| {
            StoreBackedSource::new(&snapshot, &schema).with_limits(ReadLimits {
                kept_bytes,
                ..ReadLimits::default()
            })
        };
        let source = keeping(both_labels);
        assert_eq!(find(&source, "N", 1), Some(1));
        assert_eq!(find(&source, "O", 0), Some(1));
        // The limit is for the labels together.
        let source = keeping(both_labels - 1);
        assert_eq!(find(&source, "N", 1), Some(1));
        assert_eq!(find(&source, "O", 0), None);
        assert_eq!(find(&source, "N", 1), Some(1));
        // One that was given up takes nothing from the others.
        let source = keeping(one_label - 1);
        assert_eq!(find(&source, "N", 1), None);
        assert_eq!(source.borne_bytes.get(), 0);

        let late = StoreBackedSource::new(&snapshot, &schema).with_limits(ReadLimits {
            deadline: Some(Instant::now()),
            ..ReadLimits::default()
        });
        assert_eq!(find(&late, "N", 1), None);
        assert!(late.take_error().is_none());
        // Where every node must be passed over, that takes time though none
        // bears the label.
        assert_eq!(
            late.nodes_by_key("Q", &[Value::Int(1)]).map(|n| n.len()),
            Some(1)
        );
        as_version_1(&repo);
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let find_q = |limits| {
            let source = StoreBackedSource::new(&snapshot, &schema).with_limits(limits);
            source.nodes_by_key("Q", &[Value::Int(1)]).map(|n| n.len())
        };
        let late = ReadLimits {
            deadline: Some(Instant::now()),
            ..ReadLimits::default()
        };
        assert_eq!(
            (find_q(late), find_q(ReadLimits::default())),
            (None, Some(1))
        );
    }

    /// The allow-list is what separates a sound string probe from a silent
    /// wrong answer, and it is checked here **by membership** rather than by
    /// behaviour.
    ///
    /// The wrong answer needs a node the string probe cannot see: beside one
    /// it does see, that is a *collision* — a `String`-keyed and a
    /// `Bytes`-keyed node under one label, equal at runtime, distinct in the
    /// map. Write-time enforcement stops a single branch from reaching
    /// that state under a declaration, but a **conflicted merge** still does:
    /// see `a_bytes_declared_key_declines_where_declining_changes_the_answer`
    /// in `tests/store_source.rs`, which builds it from three ordinary
    /// commits and pins this list behaviourally.
    ///
    /// This test remains worth its place beside that one: it covers every
    /// type rather than the one the fixture happens to use, and it fails on
    /// the widening directly rather than through a merge.
    ///
    /// Stated as an explicit list of type names rather than by repeating the
    /// implementation's `matches!`, so the two are independent statements of
    /// the same fact. `PropertyType::names()` completeness is pinned in
    /// `acetone-model`, so a new type cannot slip past this loop.
    #[test]
    fn only_types_that_rule_out_a_deferred_value_admit_a_string_probe() {
        // A deferred value (`bytes`, the temporals) is stored raw but compares
        // equal to its string *rendering* at runtime, so a raw string probe
        // can miss it. `list` never keys an entry a string pin could equal.
        let exact = ["bool", "int", "float", "string"];
        for name in PropertyType::names() {
            let declared = PropertyType::parse(name).expect("names() must parse");
            assert_eq!(
                string_probe_is_exact(Some(declared)),
                exact.contains(name),
                "declared type {name:?}: a string probe is exact only for {exact:?}"
            );
        }
        // An undeclared property rules nothing out, so it is never exact —
        // the case every graph built before ADR-0066 is in.
        assert!(!string_probe_is_exact(None), "undeclared is never exact");
    }
}
