//! The one check of declared constraints, for every place that enforces or
//! reports them: a save ([`Transaction::save`](crate::repo::Transaction::save),
//! which every writer and every declaration goes through), a merge and fsck.
//! Import keeps count of its own claims as the source streams by, and reports
//! what is left at the end as the same violations (ADR-0110).
//!
//! - **existence**: a required property is present iff it is a key property
//!   (always present, by identity) or the node record holds a value for it.
//!   Null is no value, here and for UNIQUE (ADR-0061, ADR-0112);
//! - **declared types**: a property's value matches the type its label or
//!   relationship type declares (ADR-0066), reading a key property's value from
//!   the key tuple and everything else from the record;
//! - **discriminators**: a relationship of a type that declares one holds a
//!   value for it in its key (ADR-0129);
//! - **UNIQUE**: two distinct nodes of the same label holding equal values of
//!   a UNIQUE property collide, where `1` equals `1.0` ([`equality_key`]). Node identity is the
//!   encoded node key, so re-asserting the same node with the same value is
//!   never a self-collision.
//!
//! **Who answers for a breach.** One write is not refused for a breach that
//! was there before it. A breach is charged to a change if the change wrote the
//! node or relationship (for UNIQUE, one node of the group), or if it newly
//! declares what is breached.
//!
//! The violation order is deterministic (nodes in key order, each with its
//! existence breaches first, then relationships in key order, then UNIQUE in
//! label/property/value order), so callers' error output is stable
//! (Invariant #4 discipline applied to error reporting).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Bound;
use std::time::Instant;

use acetone_model::Value;
use acetone_model::coerce::equal_number;
use acetone_model::display::{format_edge_key, format_label, format_node_key, format_value};
use acetone_model::graph_keys::{
    EdgeKey, IndexEntry, NodeKey, index_value_prefix, node_label_prefix,
};
use acetone_model::keys::equality_key;
use acetone_model::manifest::Manifest;
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_store::ChunkStore;

use crate::error::GraphError;

/// How many violations a rendered report shows before summarising the rest, and
/// how many of the nodes that share one `UNIQUE` value.
pub const REPORT_LIMIT: usize = 20;

/// One breach of a declared schema constraint (spec §2).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ConstraintViolation {
    /// A node lacks a property its label declares with `--require`.
    MissingRequired {
        /// The violating node.
        node: NodeKey,
        /// The absent required property.
        property: String,
    },
    /// A node holds a value contradicting the type its label declares for
    /// that property (ADR-0066).
    WrongType {
        /// The violating node.
        node: NodeKey,
        /// The mistyped property.
        property: String,
        /// The type the label declares.
        declared: PropertyType,
        /// The type the stored value actually has.
        actual: PropertyType,
    },
    /// A relationship holds a value contradicting the type its relationship
    /// type declares for that property.
    RelWrongType {
        /// The violating relationship.
        edge: EdgeKey,
        /// The mistyped property.
        property: String,
        /// The type the relationship type declares.
        declared: PropertyType,
        /// The type the stored value actually has.
        actual: PropertyType,
    },
    /// A relationship has no value for the discriminator its type declares.
    MissingDiscriminator {
        /// The violating relationship.
        edge: EdgeKey,
        /// The discriminator property.
        property: String,
    },
    /// Two or more nodes of `label` share a value for a UNIQUE property.
    Unique {
        /// The label declaring the constraint.
        label: String,
        /// The UNIQUE property.
        property: String,
        /// The shared value (of the first colliding node, for display).
        value: Value,
        /// The colliding nodes, in node-key order.
        nodes: Vec<NodeKey>,
    },
}

/// How many characters of one name, key or value a message shows.
const TEXT_LIMIT: usize = 1_000;

/// `text`, or its first [`TEXT_LIMIT`] characters. Each can be of any length, and a message must fit in one of the daemon's replies.
fn cut(mut text: String) -> String {
    if let Some((end, _)) = text.char_indices().nth(TEXT_LIMIT) {
        text.truncate(end);
        text.push('…');
    }
    text
}

impl fmt::Display for ConstraintViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConstraintViolation::MissingRequired { node, property } => write!(
                f,
                "node {} is missing required property {}",
                cut(format_node_key(node)),
                cut(format_label(property))
            ),
            ConstraintViolation::WrongType {
                node,
                property,
                declared,
                actual,
            } => write!(
                f,
                "node {} property {} is declared {} but holds a {} value",
                cut(format_node_key(node)),
                cut(format_label(property)),
                declared.as_str(),
                actual.as_str()
            ),
            ConstraintViolation::RelWrongType {
                edge,
                property,
                declared,
                actual,
            } => write!(
                f,
                "relationship {} property {} is declared {} but holds a {} value",
                cut(format_edge_key(edge)),
                cut(format_label(property)),
                declared.as_str(),
                actual.as_str()
            ),
            ConstraintViolation::MissingDiscriminator { edge, property } => write!(
                f,
                "relationship {} has no value for {}, the discriminator its type declares",
                cut(format_edge_key(edge)),
                cut(format_label(property))
            ),
            ConstraintViolation::Unique {
                label,
                property,
                value,
                nodes,
            } => {
                let shown = nodes.iter().take(REPORT_LIMIT);
                let keys: Vec<String> = shown.map(|n| cut(format_node_key(n))).collect();
                write!(
                    f,
                    "UNIQUE {}.{} value {} shared by {} nodes: {}",
                    cut(format_label(label)),
                    cut(format_label(property)),
                    cut(format_value(value)),
                    nodes.len(),
                    keys.join(", ")
                )?;
                if nodes.len() > REPORT_LIMIT {
                    write!(f, ", … and {} more", nodes.len() - REPORT_LIMIT)?;
                }
                Ok(())
            }
        }
    }
}

/// A deterministic, non-empty-or-not violation list with bounded rendering:
/// the first [`REPORT_LIMIT`] violations followed by a remainder count.
#[derive(Debug, Clone, PartialEq)]
pub struct ConstraintViolations(pub Vec<ConstraintViolation>);

impl ConstraintViolations {
    /// Whether there are no violations.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Display for ConstraintViolations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let total = self.0.len();
        write!(
            f,
            "{total} constraint violation{}:",
            if total == 1 { "" } else { "s" }
        )?;
        for violation in self.0.iter().take(REPORT_LIMIT) {
            write!(f, "\n  {violation}")?;
        }
        if total > REPORT_LIMIT {
            write!(f, "\n  … and {} more", total - REPORT_LIMIT)?;
        }
        Ok(())
    }
}

/// A node set keyed by encoded node key — the caller's would-be final state,
/// in deterministic (memcomparable) order.
pub type NodeSet = BTreeMap<Vec<u8>, (NodeKey, NodeRecord)>;

/// The value `properties` holds for `name`. A stored null is no value: only
/// versions before ADR-0112 wrote them, and they read as absent.
pub(crate) fn held<'a>(properties: &'a BTreeMap<String, Value>, name: &str) -> Option<&'a Value> {
    properties
        .get(name)
        .filter(|value| !matches!(value, Value::Null))
}

/// `properties` without its nulls: writing null to a property removes it
/// (ADR-0112).
pub(crate) fn without_nulls(mut properties: BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    properties.retain(|_, value| !matches!(value, Value::Null));
    properties
}

/// How one node contradicts the key its label declares (ADR-0094), rendered
/// for an error message, or `None` if it does not. The key holds the key
/// properties, so a record may repeat one of them but not say otherwise. A null
/// says otherwise.
pub(crate) fn key_contradiction(
    node: &NodeKey,
    record: &NodeRecord,
    def: &LabelDef,
) -> Option<String> {
    use acetone_model::display::{format_label, format_node_key, format_value};
    let names = def.key();
    let values = node.key();
    if names.len() != values.len() {
        let names: Vec<String> = names.iter().map(|name| format_label(name)).collect();
        return Some(format!(
            "{} has {} key value{}, but the key is ({})",
            format_node_key(node),
            values.len(),
            if values.len() == 1 { "" } else { "s" },
            names.join(", "),
        ));
    }
    names.iter().zip(values).find_map(|(name, value)| {
        let held = record.properties().get(name)?;
        (held != value).then(|| {
            format!(
                "{} holds {} = {} beside it",
                format_node_key(node),
                format_label(name),
                format_value(held),
            )
        })
    })
}

/// Every declared-type breach in one node — `(property, declared, actual)`,
/// in declared-property order (ADR-0066).
///
/// **Key properties are checked too, and they are the subtle half.** A node's
/// key values live in its [`NodeKey`], not in its [`NodeRecord`] — "the record
/// stores only the non-key properties (the key is the key)" — so a check that
/// consults `record.properties()` alone silently exempts exactly the
/// properties whose type matters most: `acetone-2ck.17` extends the seek
/// guard's trust to key properties, where a missed row is a missed identity.
/// The existence check above has the same shape for the same reason.
///
/// A declared type is a constraint on the same footing as `REQUIRE` and
/// `UNIQUE`, not an annotation: `store_source`'s seek guard serves a raw
/// string probe only when the declared type rules out a deferred value, so a
/// false declaration makes a seek UNDER-select — rows that exist and match are
/// never visited.
///
/// Absent and null values conform: presence is existence's business
/// (ADR-0061), not the type system's.
fn type_violations(
    key: &NodeKey,
    record: &NodeRecord,
    def: &LabelDef,
) -> Vec<(String, PropertyType, PropertyType)> {
    if def.types().is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (property, declared) in def.types() {
        // A key property's value comes from the key tuple, by position;
        // anything else from the record.
        let value = match def.key().iter().position(|k| k == property) {
            Some(i) => key.key().get(i),
            None => record.properties().get(property),
        };
        let Some(value) = value else {
            continue;
        };
        if declared.matches(value) {
            continue;
        }
        // `None` is Null, which conforms to every declaration.
        let Some(actual) = PropertyType::of(value) else {
            continue;
        };
        out.push((property.clone(), *declared, actual));
    }
    out
}

/// The relationship counterpart of [`type_violations`] (acetone-7qw.12,
/// implementing ADR-0066's model on the edge surface): same conformance
/// rule — absent and null values conform, a declared type refuses a
/// mismatched value — with the one positional value being the
/// discriminator, whose value lives in the edge key rather than the
/// record. Unlike labels, nothing at read time TRUSTS a relationship's
/// declared type (indexes are node-only, spec §3.3), so this closes a
/// false-promise surface, not a seek-soundness hole.
fn rel_type_violations(
    key: &EdgeKey,
    record: &EdgeRecord,
    def: &RelTypeDef,
) -> Vec<(String, PropertyType, PropertyType)> {
    if def.types().is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (property, declared) in def.types() {
        // A discriminator-named property is judged in BOTH positions: its
        // canonical value lives in the edge key, but nothing stops a writer
        // putting the same name in the record — and the record value is
        // what a reader sees — so checking the key alone made a declared
        // type on the discriminator a false promise (PR #243 review
        // blocker 1). Any position's violation counts.
        let mut candidates: [Option<&Value>; 2] = [record.properties().get(property), None];
        if def.discriminator() == Some(property.as_str()) {
            candidates[1] = Some(key.disc());
        }
        for value in candidates.into_iter().flatten() {
            if declared.matches(value) {
                continue;
            }
            // `None` is Null, which conforms to every declaration.
            let Some(actual) = PropertyType::of(value) else {
                continue;
            };
            out.push((property.clone(), *declared, actual));
            break;
        }
    }
    out
}

/// Check `nodes` (a final node state) against the label definitions in
/// `labels`, returning every violation in the module's order.
///
/// With `focus` set, only violations *involving* a focus key are reported: an
/// existence or type breach on a focus node, or a UNIQUE group containing at
/// least one focus node.
pub fn check_nodes(
    labels: &BTreeMap<String, LabelDef>,
    nodes: &NodeSet,
    focus: Option<&BTreeSet<Vec<u8>>>,
) -> Result<Vec<ConstraintViolation>, GraphError> {
    let defs = Definitions {
        labels: labels.clone(),
        ..Definitions::default()
    };
    let mut checker = Checker::new(&defs, focus.map(|_| &defs));
    for (encoded, (key, record)) in nodes {
        let written = focus.is_none_or(|focus| focus.contains(encoded));
        checker.node(encoded, key, record, written);
    }
    checker.finish()
}

/// What a schema declares, by name.
#[derive(Debug, Clone, Default)]
pub(crate) struct Definitions {
    pub(crate) labels: BTreeMap<String, LabelDef>,
    pub(crate) rel_types: BTreeMap<String, RelTypeDef>,
    indexes: Vec<(String, IndexDef)>,
}

impl Definitions {
    pub(crate) fn of(entries: impl IntoIterator<Item = SchemaEntry>) -> Self {
        let mut defs = Definitions::default();
        for entry in entries {
            match entry {
                SchemaEntry::Label { name, def } => {
                    defs.labels.insert(name, def);
                }
                SchemaEntry::RelType { name, def } => {
                    defs.rel_types.insert(name, def);
                }
                SchemaEntry::Index { name, def } => defs.indexes.push((name, def)),
            }
        }
        defs
    }

    /// The index on `property` of `label` alone, if there is one.
    fn index_on(&self, label: &str, property: &str) -> Option<&str> {
        self.indexes
            .iter()
            .find(|(_, def)| def.label() == label && def.properties() == [property])
            .map(|(name, _)| name.as_str())
    }
}

/// The nodes that hold one value of a UNIQUE property, each with the value as
/// it holds it.
#[derive(Default)]
struct Group {
    written: bool,
    members: Vec<(Vec<u8>, NodeKey, Value)>,
}

/// The check itself. It is shown nodes and relationships one at a time, and
/// keeps the violations and, for UNIQUE, the values it must compare.
pub(crate) struct Checker<'a> {
    defs: &'a Definitions,
    /// What was declared before the change, or `None` to charge every breach,
    /// whoever made it.
    before: Option<&'a Definitions>,
    /// Whether every written node is shown before any other. The others then
    /// matter to UNIQUE only where they hold a value that is already there.
    written_first: bool,
    /// Whether to judge declared types alone.
    types_only: bool,
    nodes: Vec<(Vec<u8>, ConstraintViolation)>,
    edges: Vec<(EdgeKey, ConstraintViolation)>,
    /// By label, property and equality key.
    groups: BTreeMap<String, BTreeMap<String, BTreeMap<Vec<u8>, Group>>>,
}

impl<'a> Checker<'a> {
    pub(crate) fn new(defs: &'a Definitions, before: Option<&'a Definitions>) -> Self {
        Checker {
            defs,
            before,
            written_first: false,
            types_only: false,
            nodes: Vec::new(),
            edges: Vec::new(),
            groups: BTreeMap::new(),
        }
    }

    /// A checker for a save, which is shown what the save writes and then finds
    /// the rest itself, by [`Self::check_stored`].
    pub(crate) fn for_save(
        defs: &'a Definitions,
        before: &'a Definitions,
        types_only: bool,
    ) -> Self {
        Checker {
            written_first: true,
            types_only,
            ..Checker::new(defs, Some(before))
        }
    }

    /// Whether the change declares something of `label` that `had` does not
    /// find in the definition before it.
    fn newly(&self, label: &str, had: impl Fn(&LabelDef) -> bool) -> bool {
        self.before
            .is_none_or(|before| !before.labels.get(label).is_some_and(had))
    }

    fn newly_unique(&self, label: &str, property: &String) -> bool {
        self.newly(label, |def| def.unique().contains(property))
    }

    /// Take account of one node. `written` says whether the change wrote it.
    pub(crate) fn node(
        &mut self,
        encoded: &[u8],
        key: &NodeKey,
        record: &NodeRecord,
        written: bool,
    ) {
        let Some(def) = self.defs.labels.get(key.label()) else {
            return;
        };
        for violation in node_violations(key, record, def) {
            let charged = match &violation {
                ConstraintViolation::MissingRequired { property, .. } => {
                    !self.types_only
                        && (written || self.newly(key.label(), |d| d.exists().contains(property)))
                }
                ConstraintViolation::WrongType {
                    property, declared, ..
                } => {
                    written
                        || self.newly(key.label(), |d| d.types().get(property) == Some(declared))
                }
                _ => true,
            };
            if charged {
                self.nodes.push((encoded.to_vec(), violation));
            }
        }
        if self.types_only {
            return;
        }
        for property in def.unique() {
            let Some(value) = held(record.properties(), property) else {
                continue;
            };
            let Some(same) = equality_key(value) else {
                continue;
            };
            let compared =
                written || !self.written_first || self.newly_unique(key.label(), property);
            let known = self
                .groups
                .get_mut(key.label())
                .and_then(|of_label| of_label.get_mut(property))
                .and_then(|of_property| of_property.get_mut(&same));
            let group = match known {
                Some(group) => group,
                None if compared => self
                    .groups
                    .entry(key.label().to_owned())
                    .or_default()
                    .entry(property.clone())
                    .or_default()
                    .entry(same)
                    .or_default(),
                None => continue,
            };
            group.written |= written;
            group
                .members
                .push((encoded.to_vec(), key.clone(), value.clone()));
        }
    }

    /// Take account of one relationship. `written` says whether the change
    /// wrote it, and `added` whether the change gave it this key.
    pub(crate) fn edge(&mut self, key: &EdgeKey, record: &EdgeRecord, written: bool, added: bool) {
        let Some(def) = self.defs.rel_types.get(key.rtype()) else {
            return;
        };
        for violation in edge_violations(key, record, def) {
            let charged = match &violation {
                ConstraintViolation::RelWrongType {
                    property, declared, ..
                } => {
                    written
                        || self.before.is_none_or(|before| {
                            before
                                .rel_types
                                .get(key.rtype())
                                .is_none_or(|d| d.types().get(property) != Some(declared))
                        })
                }
                ConstraintViolation::MissingDiscriminator { .. } => added && !self.types_only,
                _ => true,
            };
            if charged {
                self.edges.push((key.clone(), violation));
            }
        }
    }

    /// Take account of what `after`, the state being saved, holds beside what
    /// the save wrote (the `written` keys): every node and relationship that a
    /// new declaration is about, and every node that may share a UNIQUE value
    /// with a written one.
    ///
    /// Cost: nothing for a save that declares nothing and writes no UNIQUE
    /// value. A new declaration scans its label's nodes, or for a relationship
    /// type every relationship, since they are not stored by type. A UNIQUE
    /// value is a lookup if the property has an index of its own; otherwise its
    /// label is scanned once for them all (ADR-0115).
    pub(crate) fn check_stored<S: ChunkStore>(
        &mut self,
        store: &S,
        after: &Manifest,
        written_nodes: &BTreeSet<Vec<u8>>,
        written_edges: &BTreeSet<Vec<u8>>,
        deadline: Option<Instant>,
    ) -> Result<(), GraphError> {
        let params = after.chunk_params;
        let mut clock = Clock { deadline, reads: 0 };
        let defs = self.defs;
        for (label, def) in &defs.labels {
            let declares = def
                .types()
                .iter()
                .any(|(p, declared)| self.newly(label, |d| d.types().get(p) == Some(declared)))
                || (!self.types_only
                    && (def
                        .exists()
                        .iter()
                        .any(|p| self.newly(label, |d| d.exists().contains(p)))
                        || def.unique().iter().any(|p| self.newly_unique(label, p))));
            if !declares && self.look_up(store, after, label, written_nodes, &mut clock)? {
                continue;
            }
            let prefix = node_label_prefix(label);
            let from = (Bound::Included(prefix.as_slice()), Bound::Unbounded);
            for item in acetone_prolly::scan(store, &after.nodes.to_root(params)?, from)? {
                let (key, value) = item?;
                if !key.starts_with(&prefix) {
                    break;
                }
                clock.poll()?;
                if !written_nodes.contains(key.as_ref()) {
                    let node = NodeKey::decode(&key)?;
                    self.node(&key, &node, &NodeRecord::decode(&value)?, false);
                }
            }
        }

        let retyped: BTreeSet<&str> = defs
            .rel_types
            .iter()
            .filter(|(name, def)| {
                let before = self.before.and_then(|before| before.rel_types.get(*name));
                def.types()
                    .iter()
                    .any(|(p, declared)| before.and_then(|d| d.types().get(p)) != Some(declared))
            })
            .map(|(name, _)| name.as_str())
            .collect();
        if !retyped.is_empty() {
            for item in acetone_prolly::scan(store, &after.edges_fwd.to_root(params)?, ..)? {
                let (key, value) = item?;
                clock.poll()?;
                if written_edges.contains(key.as_ref()) {
                    continue;
                }
                let edge = EdgeKey::decode_fwd(&key)?;
                if retyped.contains(edge.rtype()) {
                    self.edge(&edge, &EdgeRecord::decode(&value)?, false, false);
                }
            }
        }
        Ok(())
    }

    /// Look up in the indexes the UNIQUE values of `label` that the written
    /// nodes hold, and take account of the other nodes that hold them. `false`
    /// if one cannot be looked up: its property has no index, or it is a list,
    /// which equals more lists than can be tried.
    fn look_up<S: ChunkStore>(
        &mut self,
        store: &S,
        after: &Manifest,
        label: &str,
        written_nodes: &BTreeSet<Vec<u8>>,
        clock: &mut Clock,
    ) -> Result<bool, GraphError> {
        let Some(properties) = self.groups.get_mut(label) else {
            return Ok(true);
        };
        let mut indexes = Vec::with_capacity(properties.len());
        for (property, groups) in properties.iter() {
            let index = self
                .defs
                .index_on(label, property)
                .and_then(|name| after.indexes.get(name));
            let listed =
                |group: &Group| matches!(group.members.first(), Some((_, _, Value::List(_))));
            match index {
                Some(map) if !groups.values().any(listed) => {
                    indexes.push(map.to_root(after.chunk_params)?);
                }
                _ => return Ok(false),
            }
        }
        for ((property, groups), index) in properties.iter_mut().zip(&indexes) {
            for group in groups.values_mut() {
                let Some((_, _, value)) = group.members.first() else {
                    continue;
                };
                // Every match counts, however many there are: a walk that
                // stopped early could miss the node that collides.
                for value in [Some(value.clone()), equal_number(value)]
                    .into_iter()
                    .flatten()
                {
                    let prefix = index_value_prefix(
                        label,
                        std::slice::from_ref(property),
                        std::slice::from_ref(&value),
                    )?;
                    let from = (Bound::Included(prefix.as_slice()), Bound::Unbounded);
                    for item in acetone_prolly::scan(store, index, from)? {
                        let (entry, _) = item?;
                        if !entry.starts_with(&prefix) {
                            break;
                        }
                        clock.poll()?;
                        let entry = IndexEntry::decode(&entry)?;
                        // An index has the nodes that bear its label as a
                        // secondary one too.
                        if entry.node().label() != label {
                            continue;
                        }
                        let encoded = entry.node().encode()?;
                        // Those are in the group already.
                        if !written_nodes.contains(&encoded) {
                            let member = (encoded, entry.node().clone(), value.clone());
                            group.members.push(member);
                        }
                    }
                }
            }
        }
        Ok(true)
    }

    /// Every violation charged to the change.
    pub(crate) fn finish(mut self) -> Result<Vec<ConstraintViolation>, GraphError> {
        self.nodes.sort_by(|(a, _), (b, _)| a.cmp(b));
        let mut violations: Vec<_> = self.nodes.drain(..).map(|(_, found)| found).collect();
        let mut edges = Vec::with_capacity(self.edges.len());
        for (key, found) in self.edges.drain(..) {
            edges.push((key.encode_fwd()?, found));
        }
        edges.sort_by(|(a, _), (b, _)| a.cmp(b));
        violations.extend(edges.into_iter().map(|(_, found)| found));
        for (label, properties) in std::mem::take(&mut self.groups) {
            for (property, groups) in properties {
                let declared = self.newly_unique(&label, &property);
                for mut group in groups.into_values() {
                    if group.members.len() < 2 || !(group.written || declared) {
                        continue;
                    }
                    group.members.sort_by(|(a, ..), (b, ..)| a.cmp(b));
                    violations.push(ConstraintViolation::Unique {
                        label: label.clone(),
                        property: property.clone(),
                        value: group.members[0].2.clone(),
                        nodes: group.members.into_iter().map(|(_, key, _)| key).collect(),
                    });
                }
            }
        }
        Ok(violations)
    }
}

/// Keeps a check of stored data to a deadline.
struct Clock {
    deadline: Option<Instant>,
    reads: u32,
}

impl Clock {
    fn poll(&mut self) -> Result<(), GraphError> {
        self.reads = self.reads.wrapping_add(1);
        match self.deadline {
            Some(deadline) if self.reads % 256 == 1 && Instant::now() >= deadline => {
                Err(GraphError::DeadlinePassed)
            }
            _ => Ok(()),
        }
    }
}

/// Refuse to declare relationship type `name` as `def` if it has a required
/// property: nothing enforces one on a relationship (ADR-0121).
pub fn check_rel_type_def(name: &str, def: &RelTypeDef) -> Result<(), GraphError> {
    if def.exists().is_empty() {
        return Ok(());
    }
    Err(GraphError::RequiredOnRelType {
        name: name.to_owned(),
        properties: def.exists().to_vec(),
    })
}

/// The existence and then the declared-type breaches of one node.
fn node_violations(key: &NodeKey, record: &NodeRecord, def: &LabelDef) -> Vec<ConstraintViolation> {
    let present = |property: &String| {
        def.key().contains(property) || held(record.properties(), property).is_some()
    };
    let missing = def
        .exists()
        .iter()
        .filter(|property| !present(property))
        .map(|property| ConstraintViolation::MissingRequired {
            node: key.clone(),
            property: property.clone(),
        });
    let mistyped =
        type_violations(key, record, def)
            .into_iter()
            .map(
                |(property, declared, actual)| ConstraintViolation::WrongType {
                    node: key.clone(),
                    property,
                    declared,
                    actual,
                },
            );
    missing.chain(mistyped).collect()
}

/// The breaches of one relationship: no value for its type's discriminator,
/// then the declared types.
pub(crate) fn edge_violations(
    key: &EdgeKey,
    record: &EdgeRecord,
    def: &RelTypeDef,
) -> Vec<ConstraintViolation> {
    let missing = def
        .discriminator()
        .filter(|_| matches!(key.disc(), Value::Null))
        .map(|name| ConstraintViolation::MissingDiscriminator {
            edge: key.clone(),
            property: name.to_owned(),
        });
    let mistyped =
        rel_type_violations(key, record, def)
            .into_iter()
            .map(
                |(property, declared, actual)| ConstraintViolation::RelWrongType {
                    edge: key.clone(),
                    property,
                    declared,
                    actual,
                },
            );
    missing.into_iter().chain(mistyped).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(require: &[&str], unique: &[&str]) -> LabelDef {
        LabelDef::new(
            vec!["name".to_owned()],
            BTreeMap::new(),
            require.iter().map(|s| (*s).to_owned()),
            unique.iter().map(|s| (*s).to_owned()),
        )
        .expect("def")
    }

    fn node(name: &str, props: &[(&str, Value)]) -> (Vec<u8>, (NodeKey, NodeRecord)) {
        let key = NodeKey::new("Service", vec![Value::String(name.into())]).expect("key");
        let record = NodeRecord::new(
            std::iter::empty::<String>(),
            props
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect::<BTreeMap<_, _>>(),
        );
        (key.encode().expect("enc"), (key, record))
    }

    fn labels(d: LabelDef) -> BTreeMap<String, LabelDef> {
        BTreeMap::from([("Service".to_owned(), d)])
    }

    #[test]
    fn key_properties_satisfy_existence_by_identity() {
        // `name` is the key: requiring it is vacuously satisfied.
        let nodes: NodeSet = [node("a", &[])].into_iter().collect();
        let violations = check_nodes(&labels(def(&["name"], &[])), &nodes, None).expect("check");
        assert!(violations.is_empty(), "{violations:?}");
    }

    #[test]
    fn missing_required_is_reported_in_key_order() {
        let nodes: NodeSet = [node("b", &[]), node("a", &[])].into_iter().collect();
        let violations = check_nodes(&labels(def(&["tier"], &[])), &nodes, None).expect("check");
        assert_eq!(violations.len(), 2);
        // Sorted by node key regardless of construction order.
        match (&violations[0], &violations[1]) {
            (
                ConstraintViolation::MissingRequired { node: first, .. },
                ConstraintViolation::MissingRequired { node: second, .. },
            ) => {
                assert_eq!(first.key(), &[Value::String("a".into())]);
                assert_eq!(second.key(), &[Value::String("b".into())]);
            }
            other => panic!("expected two MissingRequired, got {other:?}"),
        }
    }

    #[test]
    fn unique_groups_two_or_more() {
        let nodes: NodeSet = [
            node("a", &[("ip", Value::String("x".into()))]),
            node("b", &[("ip", Value::String("x".into()))]),
            node("c", &[("ip", Value::String("y".into()))]),
        ]
        .into_iter()
        .collect();
        let violations = check_nodes(&labels(def(&[], &["ip"])), &nodes, None).expect("check");
        assert_eq!(violations.len(), 1);
        match &violations[0] {
            ConstraintViolation::Unique { nodes, value, .. } => {
                assert_eq!(nodes.len(), 2);
                assert_eq!(value, &Value::String("x".into()));
            }
            other => panic!("expected Unique, got {other:?}"),
        }
    }

    #[test]
    fn focus_filters_to_involved_violations() {
        let (enc_b, _) = node("b", &[]);
        let nodes: NodeSet = [
            // Pre-existing breach, not in focus: not reported.
            node("a", &[]),
            // Focus node with the same breach: reported.
            node("b", &[]),
            // A pair that shares a unique value, neither in focus: not
            // reported.
            node("c", &[("ip", Value::Int(1)), ("tier", Value::Int(1))]),
            node("d", &[("ip", Value::Int(1)), ("tier", Value::Int(1))]),
        ]
        .into_iter()
        .collect();
        let focus: BTreeSet<Vec<u8>> = [enc_b].into_iter().collect();
        let violations =
            check_nodes(&labels(def(&["tier"], &["ip"])), &nodes, Some(&focus)).expect("check");
        assert_eq!(violations.len(), 1);
        assert!(matches!(
            &violations[0],
            ConstraintViolation::MissingRequired { node, .. }
                if node.key() == [Value::String("b".into())]
        ));
    }

    #[test]
    fn absent_unique_property_is_not_a_collision() {
        // UNIQUE constrains values that exist; absence is the existence
        // constraint's business.
        let nodes: NodeSet = [node("a", &[]), node("b", &[])].into_iter().collect();
        let violations = check_nodes(&labels(def(&[], &["ip"])), &nodes, None).expect("check");
        assert!(violations.is_empty(), "{violations:?}");
    }

    #[test]
    fn rendering_is_bounded_and_counts_the_rest() {
        let violations: Vec<ConstraintViolation> = (0..REPORT_LIMIT + 5)
            .map(|i| ConstraintViolation::MissingRequired {
                node: NodeKey::new("Service", vec![Value::Int(i as i64)]).expect("key"),
                property: "tier".to_owned(),
            })
            .collect();
        let rendered = ConstraintViolations(violations).to_string();
        assert!(
            rendered.starts_with("25 constraint violations:"),
            "{rendered}"
        );
        assert!(rendered.contains("… and 5 more"), "{rendered}");
        assert_eq!(rendered.matches("missing required").count(), REPORT_LIMIT);
    }

    #[test]
    fn a_violation_is_bounded_however_many_nodes_and_however_long_its_text() {
        let long = || "é".repeat(5_000);
        let node = |i: usize| {
            NodeKey::new(long(), vec![Value::String(format!("{i}{}", long()))]).expect("key")
        };
        let unique = |n: usize| ConstraintViolation::Unique {
            label: "Host".into(),
            property: "ip".into(),
            value: Value::Int(1),
            nodes: (0..n)
                .map(|i| NodeKey::new("Host", vec![Value::Int(i as i64)]).expect("key"))
                .collect(),
        };
        let some = unique(REPORT_LIMIT).to_string();
        assert!(some.ends_with("\"Host\" [19]"), "{some}");
        let many = unique(500).to_string();
        assert!(many.contains("shared by 500 nodes: "), "{many}");
        assert!(many.ends_with("\"Host\" [19], … and 480 more"), "{many}");

        let edge = || EdgeKey::new(node(1), long(), node(2), Value::Null).expect("edge");
        let (property, declared, actual) = (long(), PropertyType::Int, PropertyType::Bool);
        // Each with how many names, keys and values it shows.
        for (violation, parts) in [
            (
                ConstraintViolation::MissingRequired {
                    node: node(1),
                    property: property.clone(),
                },
                2,
            ),
            (
                ConstraintViolation::WrongType {
                    node: node(1),
                    property: property.clone(),
                    declared,
                    actual,
                },
                2,
            ),
            (
                ConstraintViolation::RelWrongType {
                    edge: edge(),
                    property: property.clone(),
                    declared,
                    actual,
                },
                2,
            ),
            (
                ConstraintViolation::MissingDiscriminator {
                    edge: edge(),
                    property: property.clone(),
                },
                2,
            ),
            (
                ConstraintViolation::Unique {
                    label: long(),
                    property,
                    value: Value::String(long()),
                    nodes: vec![node(1), node(2)],
                },
                5,
            ),
        ] {
            let text = violation.to_string();
            assert_eq!(text.matches('…').count(), parts, "{text}");
            assert!(
                text.chars().count() < parts * (TEXT_LIMIT + 3) + 100,
                "{text}"
            );
        }
    }

    #[test]
    fn rendering_escapes_hostile_names() {
        // Labels, properties and values are attacker-writable; the display
        // path must neutralise control characters (the PR #25 bar).
        let v = ConstraintViolation::Unique {
            label: "evil\x1b[8m".into(),
            property: "p\x1b[31m".into(),
            value: Value::String("x\x1b[0m".into()),
            nodes: vec![NodeKey::new("evil\x1b[8m", vec![Value::String("k".into())]).expect("key")],
        };
        assert!(!v.to_string().contains('\x1b'));
    }
}
