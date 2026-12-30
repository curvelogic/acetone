//! The write-execution model (spec §5.1 Level W, Phase 3).
//!
//! Read clauses run over a read-only [`GraphSource`]. Write clauses need a
//! graph they can mutate *and* whose effects later clauses in the same
//! query observe (openCypher: writes are visible downstream). [`MutableGraph`]
//! provides both: it wraps an immutable base graph with an overlay of
//! pending changes and itself implements [`GraphSource`], so a `MATCH`
//! after a `CREATE` sees the created elements.
//!
//! For persistence, [`MutableGraph::into_changes`]
//! summarises the query's *net effect* as final entity states — the shape
//! `crate::persist` replays into acetone-graph `put_node`/`put_edge`/
//! `delete_*` (mex.2); persisting final states, not each granular op,
//! sidesteps read-modify-write for `SET`. History independence itself
//! (Load-Bearing Invariant #1 — identical final contents yield identical
//! roots regardless of order) is provided by the prolly-tree layer.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;

use acetone_graph::conflicts::NamedProperties;

use crate::ast::Direction;
use crate::exec::changed_nodes::ChangedNodes;
use crate::exec::source::{GraphSource, SeekProbe};
use crate::exec::value::{EntityId, NodeValue, RelValue, Value};
use crate::exec::written_at::WrittenAt;
use crate::span::Span;

/// Reserved first byte for synthesised overlay identities. Chosen to sit
/// above the memcomparable key encoder's whole type-tag space (0x00..=0x0c),
/// so an overlay id can never equal a storage-derived key (acetone-j5m).
pub(crate) const OVERLAY_ID_TAG: u8 = 0xFF;

/// Estimated bytes of one entity id in a map or set, with its text.
const ENTRY_BYTES: u64 = 96;

/// The cumulative side effects of a write query — the openCypher
/// "side effects" the TCK verifies, and what the CLI reports after a write
/// (`Created 2 nodes, 1 relationship`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteSummary {
    pub nodes_created: u64,
    pub relationships_created: u64,
    /// Properties given a value, one for each assignment.
    pub properties_set: u64,
    /// Properties that a node or relationship had and lost: by `REMOVE`, by a
    /// null, or by a `SET n = {…}` whose map leaves them out.
    pub properties_removed: u64,
    pub labels_added: u64,
    pub labels_removed: u64,
    pub nodes_deleted: u64,
    pub relationships_deleted: u64,
}

impl WriteSummary {
    /// Whether any change was recorded (drives "nothing to commit").
    pub fn is_empty(&self) -> bool {
        *self == WriteSummary::default()
    }

    /// Write the map of a `SET n = {…}` or `SET n += {…}` over `held`, and
    /// count what that sets and removes.
    fn write_properties(
        &mut self,
        held: &mut BTreeMap<String, Value>,
        written: &BTreeMap<String, Value>,
        merge: bool,
    ) {
        if !merge {
            let before = held.len();
            held.retain(|key, _| written.contains_key(key));
            self.properties_removed += (before - held.len()) as u64;
        }
        for (key, value) in written {
            if !value.is_null() {
                held.insert(key.clone(), value.clone());
                self.properties_set += 1;
            } else if held.remove(key).is_some() {
                self.properties_removed += 1;
            }
        }
    }
}

/// The net effect of a write query on the base graph, as final entity
/// states rather than a granular operation log — the shape a persistence
/// layer (acetone-mex.2) replays into `put_node`/`put_edge`/`delete_*`.
/// Persisting final states sidesteps read-modify-write for `SET` (the
/// upserted node already carries its final properties).
#[derive(Debug, Default)]
pub struct WriteChanges {
    /// Created or modified nodes, in their final state (deletions excluded).
    pub upserted_nodes: Vec<NodeValue>,
    /// Base nodes to delete. Created-then-deleted nodes are a net no-op and
    /// are omitted (their overlay id encodes no persistent identity).
    pub deleted_nodes: Vec<EntityId>,
    /// Relationships created this statement (CREATE, or MERGE that did not
    /// match), in their final state. A persistence layer must reject one whose
    /// edge key already exists — a CREATE cannot make a duplicate/parallel edge
    /// (ADR-0030) — whereas [`Self::modified_rels`] target already-matched edges.
    pub created_rels: Vec<RelValue>,
    /// Base relationships modified this statement (SET on a matched edge), in
    /// their final state. Their edge keys already exist; they are updates.
    pub modified_rels: Vec<RelValue>,
    /// Relationships to delete, carrying endpoints and type so the edge key
    /// can be rebuilt.
    pub deleted_rels: Vec<RelValue>,
    /// The properties `SET` and `REMOVE` named on each node, so that during a
    /// merge a write resolves the conflicts it decided and no others
    /// (ADR-0088). A final state cannot carry this: a removed property and an
    /// untouched conflicted one are both absent from it.
    pub named_node_properties: HashMap<EntityId, NamedProperties>,
    /// The relationship counterpart of [`Self::named_node_properties`].
    pub named_rel_properties: HashMap<EntityId, NamedProperties>,
    /// Each created node that a later clause changed, as it was created. Its
    /// key is fixed from then on, as a stored node's is.
    pub(crate) created_as: HashMap<EntityId, NodeValue>,
    /// Where the query wrote each of these.
    pub(crate) written_at: WrittenAt,
}

/// Record that a statement named `properties` on `id`, or every property when
/// it replaced the whole map. Returns the estimated bytes this adds, for every
/// copy: here, in [`WriteChanges`], in the transaction and in its save.
fn name_properties<'k>(
    named: &mut HashMap<EntityId, NamedProperties>,
    id: &EntityId,
    properties: impl IntoIterator<Item = &'k String>,
    replaced: bool,
) -> u64 {
    let mut bytes = 0u64;
    let entry = named.entry(id.clone()).or_insert_with(|| {
        bytes = ENTRY_BYTES.saturating_add(id.bytes().len() as u64);
        NamedProperties::none()
    });
    if replaced {
        *entry = NamedProperties::All;
    } else {
        for property in properties {
            if let NamedProperties::Only(names) = &*entry
                && !names.contains(property)
            {
                bytes = bytes
                    .saturating_add(ENTRY_BYTES)
                    .saturating_add(property.len() as u64);
                entry.name(property);
            }
        }
    }
    bytes.saturating_mul(4)
}

/// Relationships of the base, by start node and type and then by id.
#[derive(Default)]
struct PresentRels {
    rels: HashMap<(EntityId, String), HashMap<EntityId, RelValue>>,
    /// Estimated bytes of the above.
    bytes: u64,
}

/// A read-only base graph plus an overlay of pending creates. Reads merge
/// the two; writes go to the overlay.
///
/// Created relationships may connect base nodes, created nodes, or a mix;
/// `expand` therefore scans both the base's edges and the overlay's.
pub struct MutableGraph<'a> {
    base: &'a dyn GraphSource,
    created_nodes: Vec<NodeValue>,
    created_rels: Vec<RelValue>,
    /// Where each created entity sits in its vector above.
    created_index: HashMap<EntityId, usize>,
    /// Where in the query each entity was written.
    written_at: WrittenAt,
    /// The created relationships at each node, by place in `created_rels`.
    created_incident: HashMap<EntityId, Vec<usize>>,
    /// The nodes of `created_nodes` and `node_overrides` that are not deleted,
    /// by value, for lookups.
    changed: RefCell<ChangedNodes>,
    /// Current state of any mutated node/relationship, keyed by identity —
    /// covers base *and* created entities (a created entity mutated later
    /// gets an override entry that shadows its `created_*` value). Reads
    /// consult these first.
    node_overrides: HashMap<EntityId, NodeValue>,
    rel_overrides: HashMap<EntityId, RelValue>,
    /// See [`Self::base_rel`].
    present_rels: RefCell<PresentRels>,
    /// Entities deleted this query. All reads exclude them, so a deleted
    /// node/relationship is invisible to later clauses. Deleted
    /// relationships keep their value so persistence can rebuild the edge
    /// key (the id alone does not encode the endpoints).
    deleted_nodes: HashSet<EntityId>,
    deleted_rels: HashMap<EntityId, RelValue>,
    /// Estimated bytes of all of the above, against the memory limit.
    bytes: u64,
    /// See [`WriteChanges::named_node_properties`].
    named_nodes: HashMap<EntityId, NamedProperties>,
    /// See [`WriteChanges::named_rel_properties`].
    named_rels: HashMap<EntityId, NamedProperties>,
    summary: WriteSummary,
    /// Monotonic counter for synthesising overlay identities. Shared
    /// across nodes and relationships so no two overlay elements collide.
    next_id: u64,
}

impl<'a> MutableGraph<'a> {
    pub fn new(base: &'a dyn GraphSource) -> Self {
        MutableGraph {
            base,
            created_nodes: Vec::new(),
            created_rels: Vec::new(),
            created_index: HashMap::new(),
            written_at: WrittenAt::default(),
            created_incident: HashMap::new(),
            changed: RefCell::default(),
            node_overrides: HashMap::new(),
            rel_overrides: HashMap::new(),
            present_rels: RefCell::default(),
            deleted_nodes: HashSet::new(),
            deleted_rels: HashMap::new(),
            bytes: 0,
            named_nodes: HashMap::new(),
            named_rels: HashMap::new(),
            summary: WriteSummary::default(),
            next_id: 0,
        }
    }

    /// Say which part of the query the changes that follow come from.
    pub(crate) fn writing(&mut self, span: Span) {
        self.written_at.now = Some(span);
    }

    fn fresh_id(&mut self) -> EntityId {
        // A reserved sentinel first byte makes overlay identities
        // structurally disjoint from any storage-derived node key: the
        // memcomparable key encoder (acetone-model `keys.rs`) begins every
        // key with a type tag in 0x01..=0x0c, so nothing it produces can
        // start with `OVERLAY_ID_TAG`. This holds whatever base graph backs
        // the overlay — an in-memory `MemoryGraph` or a storage snapshot —
        // so a created node can never alias an existing one (acetone-j5m).
        let mut bytes = Vec::with_capacity(1 + std::mem::size_of::<u64>());
        bytes.push(OVERLAY_ID_TAG);
        bytes.extend_from_slice(&self.next_id.to_be_bytes());
        self.next_id += 1;
        EntityId::from_bytes(bytes)
    }

    /// Create a node with `labels` and `properties`; returns the new node
    /// value (its identity is freshly synthesised for this query). A null
    /// leaves its property out, as `SET` does (ADR-0112).
    pub fn create_node(
        &mut self,
        labels: Vec<String>,
        mut properties: BTreeMap<String, Value>,
    ) -> NodeValue {
        properties.retain(|_, value| !value.is_null());
        let node = NodeValue {
            id: self.fresh_id(),
            labels,
            properties,
        };
        self.bytes = self
            .bytes
            .saturating_add(node.held_bytes())
            .saturating_add(ENTRY_BYTES);
        self.created_index
            .insert(node.id.clone(), self.created_nodes.len());
        self.changed.get_mut().add(&node);
        self.written_at.node_created();
        self.created_nodes.push(node.clone());
        self.summary.nodes_created += 1;
        node
    }

    /// Create a relationship of `rel_type` from `start` to `end`. A null leaves
    /// its property out.
    pub fn create_rel(
        &mut self,
        start: EntityId,
        rel_type: String,
        end: EntityId,
        mut properties: BTreeMap<String, Value>,
    ) -> RelValue {
        properties.retain(|_, value| !value.is_null());
        let rel = RelValue {
            id: self.fresh_id(),
            rel_type,
            start,
            end,
            properties,
        };
        self.bytes = self
            .bytes
            .saturating_add(rel.held_bytes())
            .saturating_add(3 * ENTRY_BYTES);
        let at = self.created_rels.len();
        self.created_incident
            .entry(rel.start.clone())
            .or_default()
            .push(at);
        if rel.end != rel.start {
            self.created_incident
                .entry(rel.end.clone())
                .or_default()
                .push(at);
        }
        self.created_index.insert(rel.id.clone(), at);
        self.written_at.rel_created();
        self.created_rels.push(rel.clone());
        self.summary.relationships_created += 1;
        rel
    }

    // --- SET / REMOVE (acetone-eah) -------------------------------------

    /// Current value of node `id`, overlay-aware: an override wins, then a
    /// created node, then the base graph. A deleted node is gone.
    pub fn current_node(&self, id: &EntityId) -> Option<NodeValue> {
        if self.deleted_nodes.contains(id) {
            return None;
        }
        self.node_overrides
            .get(id)
            .cloned()
            .or_else(|| self.created_node(id).cloned())
            .or_else(|| self.base.node(id))
    }

    /// The current value of a relationship the caller already holds
    /// (relationships have no by-id base lookup; the executor carries the
    /// row's `RelValue`), overlay-aware. One from an older version is looked
    /// up in the base, so that a write through it keeps what changed since;
    /// `None` if the base no longer has it.
    pub fn current_rel(&self, rel: &RelValue) -> Option<RelValue> {
        if let Some(changed) = self.rel_overrides.get(&rel.id) {
            return Some(changed.clone());
        }
        let created = self.created_index.get(&rel.id);
        if let Some(created) = created.and_then(|at| self.created_rels.get(*at)) {
            return Some(created.clone());
        }
        if rel.id.is_older() {
            return self.base_rel(rel);
        }
        Some(rel.clone())
    }

    /// Whether the graph being written to has the node `id` names, if the
    /// query has not deleted it. One that was not read from another version
    /// was read from this graph.
    pub(crate) fn has_node(&self, id: &EntityId) -> bool {
        !id.is_older() || self.base.node(id).is_some()
    }

    fn has_rel(&self, rel: &RelValue) -> bool {
        !rel.id.is_older() || self.base_rel(rel).is_some()
    }

    /// The base's present value of a relationship read from an older version.
    /// All those of its type from its start are read at once and kept, so that
    /// writing through every relationship of a hub reads the hub once.
    fn base_rel(&self, rel: &RelValue) -> Option<RelValue> {
        let from = (rel.start.clone(), rel.rel_type.clone());
        let present = &mut *self.present_rels.borrow_mut();
        let rels = present.rels.entry(from).or_insert_with(|| {
            let types = std::slice::from_ref(&rel.rel_type);
            let rels: HashMap<_, _> = self
                .base
                .expand(&rel.start, Direction::Out, types)
                .into_iter()
                .map(|(rel, _)| (rel.id.clone(), rel))
                .collect();
            let held = |rel: &RelValue| rel.held_bytes().saturating_add(ENTRY_BYTES);
            present.bytes = rels.values().map(held).fold(
                present.bytes.saturating_add(ENTRY_BYTES),
                u64::saturating_add,
            );
            rels
        });
        rels.get(&rel.id).cloned()
    }

    /// Whether `value` is a node or relationship the query has deleted.
    pub(crate) fn is_deleted(&self, value: &Value) -> bool {
        match value {
            Value::Node(node) => self.is_deleted_node(&node.id),
            Value::Relationship(rel) => self.deleted_rels.contains_key(&rel.id),
            _ => false,
        }
    }

    pub(crate) fn is_deleted_node(&self, id: &EntityId) -> bool {
        self.deleted_nodes.contains(id)
    }

    /// The node created as `id`, before any later change to it.
    fn created_node(&self, id: &EntityId) -> Option<&NodeValue> {
        self.created_index
            .get(id)
            .and_then(|at| self.created_nodes.get(*at))
    }

    /// Estimated bytes of the pending changes (ADR-0087).
    pub(crate) fn held_bytes(&self) -> u64 {
        self.bytes
            .saturating_add(self.changed.borrow().held_bytes())
            .saturating_add(self.present_rels.borrow().bytes)
    }

    fn store_node(&mut self, node: NodeValue) {
        self.bytes = self.bytes.saturating_add(node.held_bytes());
        self.unfile(&node.id);
        self.changed.get_mut().add(&node);
        if let Some(old) = self.node_overrides.insert(node.id.clone(), node) {
            self.bytes = self.bytes.saturating_sub(old.held_bytes());
        }
    }

    /// Take a node's present state out of the lookups, if it was changed.
    fn unfile(&mut self, id: &EntityId) {
        let created = || self.created_nodes.get(*self.created_index.get(id)?);
        if let Some(node) = self.node_overrides.get(id).or_else(created) {
            self.changed.get_mut().remove(node);
        }
    }

    /// Set (or, with `None`, remove) a node property. Returns the updated
    /// node, or `None` if `id` names no live node.
    pub fn set_node_property(
        &mut self,
        id: &EntityId,
        key: String,
        value: Option<Value>,
    ) -> Option<NodeValue> {
        let mut node = self.current_node(id)?;
        match &value {
            Some(v) => {
                node.properties.insert(key.clone(), v.clone());
                self.summary.properties_set += 1;
            }
            None => {
                if node.properties.remove(&key).is_some() {
                    self.summary.properties_removed += 1;
                }
            }
        }
        self.bytes =
            self.bytes
                .saturating_add(name_properties(&mut self.named_nodes, id, [&key], false));
        self.bytes = self
            .bytes
            .saturating_add(self.written_at.node_properties(id, [&key], false));
        self.store_node(node.clone());
        Some(node)
    }

    /// Replace (`SET n = {..}`) or merge (`SET n += {..}`) a node's whole
    /// property map. Merge keeps unlisted properties; replace drops them.
    /// A `null` value in the map removes that key.
    pub fn set_node_properties(
        &mut self,
        id: &EntityId,
        properties: BTreeMap<String, Value>,
        merge: bool,
    ) -> Option<NodeValue> {
        let mut node = self.current_node(id)?;
        self.summary
            .write_properties(&mut node.properties, &properties, merge);
        self.bytes = self.bytes.saturating_add(name_properties(
            &mut self.named_nodes,
            id,
            properties.keys(),
            !merge,
        ));
        self.bytes = self.bytes.saturating_add(self.written_at.node_properties(
            id,
            properties.keys(),
            !merge,
        ));
        self.store_node(node.clone());
        Some(node)
    }

    /// Add a label to a node (idempotent). Returns the updated node.
    pub fn add_node_label(&mut self, id: &EntityId, label: String) -> Option<NodeValue> {
        let mut node = self.current_node(id)?;
        if !node.labels.contains(&label) {
            node.labels.push(label.clone());
            self.summary.labels_added += 1;
            self.bytes = self.bytes.saturating_add(self.written_at.node_label(id));
            self.store_node(node.clone());
        }
        Some(node)
    }

    /// Remove a label from a node (idempotent). Returns the updated node.
    pub fn remove_node_label(&mut self, id: &EntityId, label: &str) -> Option<NodeValue> {
        let mut node = self.current_node(id)?;
        if let Some(pos) = node.labels.iter().position(|l| l == label) {
            node.labels.remove(pos);
            self.summary.labels_removed += 1;
            self.bytes = self.bytes.saturating_add(self.written_at.node_label(id));
            self.store_node(node.clone());
        }
        Some(node)
    }

    fn store_rel(&mut self, rel: RelValue) {
        self.bytes = self.bytes.saturating_add(rel.held_bytes());
        if let Some(old) = self.rel_overrides.insert(rel.id.clone(), rel) {
            self.bytes = self.bytes.saturating_sub(old.held_bytes());
        }
    }

    /// Set (or remove) a relationship property. `current` is the caller's
    /// held value; the graph reconciles it with any prior override. `None`
    /// if the graph does not have the relationship.
    pub fn set_rel_property(
        &mut self,
        current: &RelValue,
        key: String,
        value: Option<Value>,
    ) -> Option<RelValue> {
        let mut rel = self.current_rel(current)?;
        match &value {
            Some(v) => {
                rel.properties.insert(key.clone(), v.clone());
                self.summary.properties_set += 1;
            }
            None => {
                if rel.properties.remove(&key).is_some() {
                    self.summary.properties_removed += 1;
                }
            }
        }
        self.bytes = self.bytes.saturating_add(name_properties(
            &mut self.named_rels,
            &rel.id,
            [&key],
            false,
        ));
        self.bytes =
            self.bytes
                .saturating_add(self.written_at.rel_properties(&rel.id, [&key], false));
        self.store_rel(rel.clone());
        Some(rel)
    }

    /// Replace or merge a relationship's whole property map.
    pub fn set_rel_properties(
        &mut self,
        current: &RelValue,
        properties: BTreeMap<String, Value>,
        merge: bool,
    ) -> Option<RelValue> {
        let mut rel = self.current_rel(current)?;
        self.summary
            .write_properties(&mut rel.properties, &properties, merge);
        self.bytes = self.bytes.saturating_add(name_properties(
            &mut self.named_rels,
            &rel.id,
            properties.keys(),
            !merge,
        ));
        self.bytes = self.bytes.saturating_add(self.written_at.rel_properties(
            &rel.id,
            properties.keys(),
            !merge,
        ));
        self.store_rel(rel.clone());
        Some(rel)
    }

    /// A node's overriding value *only if it was mutated this query* — no
    /// fallback to the created set or base. Used to refresh row bindings
    /// after a write without disturbing values that were never mutated,
    /// notably `AT <ref>` snapshots that share a base node's identity but
    /// carry a different version's properties (Invariant #3).
    pub fn node_override(&self, id: &EntityId) -> Option<NodeValue> {
        self.node_overrides.get(id).cloned()
    }

    /// A relationship's current value if it has been mutated this query.
    pub fn rel_override(&self, id: &EntityId) -> Option<RelValue> {
        self.rel_overrides.get(id).cloned()
    }

    // --- DELETE / DETACH DELETE (acetone-921) ---------------------------

    /// Whether `id` currently has any incident relationship (either
    /// direction, any type), overlay- and deletion-aware. Drives the
    /// "cannot delete a connected node without DETACH" rule.
    pub fn has_incident_rels(&self, id: &EntityId) -> bool {
        !self.expand(id, Direction::Undirected, &[]).is_empty()
    }

    /// Delete a relationship (idempotent). Excluded from all later reads;
    /// its value is retained so persistence can rebuild the edge key. One that
    /// only another version has is not deleted, nor counted.
    pub fn delete_rel(&mut self, rel: &RelValue) {
        if !self.deleted_rels.contains_key(&rel.id) && self.has_rel(rel) {
            self.bytes = self.bytes.saturating_add(rel.held_bytes());
            self.deleted_rels.insert(rel.id.clone(), rel.clone());
            self.summary.relationships_deleted += 1;
        }
    }

    /// Delete a node (idempotent). The caller guarantees it has no incident
    /// relationships (plain DELETE) or has already detached them. One that only
    /// another version has is not deleted, nor counted.
    pub fn delete_node(&mut self, id: &EntityId) {
        if self.has_node(id) && self.deleted_nodes.insert(id.clone()) {
            self.unfile(id);
            self.bytes = self.bytes.saturating_add(ENTRY_BYTES);
            self.summary.nodes_deleted += 1;
        }
    }

    /// Remove every relationship incident to `id`, then the node itself
    /// (DETACH DELETE).
    pub fn detach_delete_node(&mut self, id: &EntityId) {
        let incident: Vec<RelValue> = self
            .expand(id, Direction::Undirected, &[])
            .into_iter()
            .map(|(rel, _)| rel)
            .collect();
        for rel in &incident {
            self.delete_rel(rel);
        }
        self.delete_node(id);
    }

    pub fn summary(&self) -> &WriteSummary {
        &self.summary
    }

    /// The net effect of this query as final entity states (acetone-mex.2),
    /// each list in id order. A created node that was also deleted, or a base
    /// node/relationship only read, contributes nothing.
    ///
    /// Takes the graph, so that each entity is moved and not copied.
    pub fn into_changes(self) -> WriteChanges {
        let MutableGraph {
            created_nodes,
            created_rels,
            created_index,
            mut node_overrides,
            mut rel_overrides,
            deleted_nodes,
            deleted_rels,
            mut written_at,
            ..
        } = self;

        // Created nodes in their final state (via any later override), then
        // modified base nodes: the overrides that are left.
        let mut created_as = HashMap::new();
        let mut upserted_nodes: Vec<NodeValue> = created_nodes
            .into_iter()
            .map(|node| match node_overrides.remove(&node.id) {
                Some(changed) => {
                    created_as.insert(node.id.clone(), node);
                    changed
                }
                None => node,
            })
            .collect();
        upserted_nodes.extend(node_overrides.into_values());
        upserted_nodes.retain(|node| !deleted_nodes.contains(&node.id));
        upserted_nodes.sort_unstable_by(|a, b| a.id.cmp(&b.id));

        // Overrides not covered by a create are SET on base-matched edges
        // (updates), not new edges.
        let mut created_rels: Vec<RelValue> = created_rels
            .into_iter()
            .map(|rel| rel_overrides.remove(&rel.id).unwrap_or(rel))
            .filter(|rel| !deleted_rels.contains_key(&rel.id))
            .collect();
        created_rels.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        let mut modified_rels: Vec<RelValue> = rel_overrides
            .into_values()
            .filter(|rel| !deleted_rels.contains_key(&rel.id))
            .collect();
        modified_rels.sort_unstable_by(|a, b| a.id.cmp(&b.id));

        // A deleted base entity has a decodable storage identity; a deleted
        // created one never persisted, so omit it.
        let mut deleted_nodes: Vec<EntityId> = deleted_nodes
            .into_iter()
            .filter(|id| !created_index.contains_key(id))
            .collect();
        deleted_nodes.sort_unstable();
        let mut deleted_rels: Vec<RelValue> = deleted_rels
            .into_values()
            .filter(|rel| !created_index.contains_key(&rel.id))
            .collect();
        deleted_rels.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        written_at.created_index = created_index;

        WriteChanges {
            upserted_nodes,
            deleted_nodes,
            created_rels,
            modified_rels,
            deleted_rels,
            named_node_properties: self.named_nodes.clone(),
            named_rel_properties: self.named_rels.clone(),
            created_as,
            written_at,
        }
    }
}

impl MutableGraph<'_> {
    /// Apply any recorded property/label override to a node value read from
    /// the base or created set.
    /// Whether any node has been changed, so that the base alone cannot answer
    /// for nodes.
    fn overlay_dirty(&self) -> bool {
        !self.created_nodes.is_empty()
            || !self.node_overrides.is_empty()
            || !self.deleted_nodes.is_empty()
    }

    fn overlay_node(&self, node: NodeValue) -> NodeValue {
        self.node_overrides.get(&node.id).cloned().unwrap_or(node)
    }

    /// Every changed node that is not deleted, in its present state.
    fn changed_nodes(&self) -> impl Iterator<Item = &NodeValue> {
        let created = self
            .created_nodes
            .iter()
            .filter(|node| !self.node_overrides.contains_key(&node.id));
        created
            .chain(self.node_overrides.values())
            .filter(|node| !self.deleted_nodes.contains(&node.id))
    }

    /// The answer to a lookup (ADR-0123): what the base found, less the nodes
    /// changed since, and the changed nodes that match now. In id order, which
    /// is a scan's.
    fn with_changed(&self, in_base: Vec<NodeValue>, changed: BTreeSet<EntityId>) -> Vec<NodeValue> {
        let mut nodes = in_base;
        nodes.retain(|node| {
            !self.node_overrides.contains_key(&node.id) && !self.deleted_nodes.contains(&node.id)
        });
        nodes.extend(changed.iter().filter_map(|id| self.current_node(id)));
        nodes.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        nodes
    }

    fn changed_equal(
        &self,
        properties: &[String],
        values: &[&Value],
    ) -> Option<BTreeSet<EntityId>> {
        self.changed
            .borrow_mut()
            .equal(properties, values, self.changed_nodes())
    }

    fn changed_between(
        &self,
        property: &str,
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
    ) -> Option<BTreeSet<EntityId>> {
        self.changed
            .borrow_mut()
            .between(property, lower, upper, self.changed_nodes())
    }

    /// Apply any recorded property override to a relationship value.
    fn overlay_rel(&self, rel: RelValue) -> RelValue {
        self.rel_overrides.get(&rel.id).cloned().unwrap_or(rel)
    }
}

impl GraphSource for MutableGraph<'_> {
    fn all_nodes(&self) -> Vec<NodeValue> {
        let mut nodes: Vec<NodeValue> = self
            .base
            .all_nodes()
            .into_iter()
            .filter(|n| !self.deleted_nodes.contains(&n.id))
            .map(|n| self.overlay_node(n))
            .collect();
        nodes.extend(
            self.created_nodes
                .iter()
                .filter(|n| !self.deleted_nodes.contains(&n.id))
                .map(|n| self.overlay_node(n.clone())),
        );
        nodes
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
        let has_labels = |node: &NodeValue| labels.iter().all(|l| node.labels.contains(l));
        // Changed nodes of the base come from the overlay, as one may have
        // gained or lost a label, but in their place in the base's order.
        let mut changed: Vec<&NodeValue> = self
            .node_overrides
            .values()
            .filter(|node| !self.created_index.contains_key(&node.id))
            .filter(|node| !self.deleted_nodes.contains(&node.id) && has_labels(node))
            .collect();
        changed.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        let mut changed = changed.into_iter().peekable();
        let mut flow = ControlFlow::Continue(());
        self.base.visit_nodes(labels, &mut |node| {
            while flow.is_continue()
                && let Some(before) = changed.next_if(|c| c.id < node.id)
            {
                flow = f(before.clone());
            }
            if flow.is_continue()
                && !self.deleted_nodes.contains(&node.id)
                && !self.node_overrides.contains_key(&node.id)
            {
                flow = f(node);
            }
            flow
        });
        let created = self
            .created_nodes
            .iter()
            .filter(|node| !self.deleted_nodes.contains(&node.id))
            .map(|node| self.node_overrides.get(&node.id).unwrap_or(node))
            .filter(|node| has_labels(node));
        for node in changed.chain(created) {
            if flow.is_break() {
                return;
            }
            flow = f(node.clone());
        }
    }

    fn expand(
        &self,
        node: &EntityId,
        direction: Direction,
        types: &[String],
    ) -> Vec<(RelValue, NodeValue)> {
        // A deleted anchor has no edges.
        if self.deleted_nodes.contains(node) {
            return Vec::new();
        }
        // Base edges, with any property/label overrides applied to both the
        // relationship and its neighbour; deleted edges and edges to deleted
        // neighbours are excluded.
        let mut out: Vec<(RelValue, NodeValue)> = self
            .base
            .expand(node, direction, types)
            .into_iter()
            .filter(|(rel, neighbour)| {
                !self.deleted_rels.contains_key(&rel.id)
                    && !self.deleted_nodes.contains(&neighbour.id)
            })
            .map(|(rel, neighbour)| (self.overlay_rel(rel), self.overlay_node(neighbour)))
            .collect();
        let created = self.created_incident.get(node).into_iter().flatten();
        for rel in created.filter_map(|at| self.created_rels.get(*at)) {
            if self.deleted_rels.contains_key(&rel.id) {
                continue;
            }
            let rel = self.overlay_rel(rel.clone());
            if !types.is_empty() && !types.contains(&rel.rel_type) {
                continue;
            }
            let neighbour = match direction {
                Direction::Out if rel.start == *node => &rel.end,
                Direction::In if rel.end == *node => &rel.start,
                Direction::Undirected if rel.start == *node => &rel.end,
                Direction::Undirected if rel.end == *node => &rel.start,
                _ => continue,
            };
            // `node()` already excludes deleted neighbours.
            if let Some(neighbour) = self.node(neighbour) {
                out.push((rel.clone(), neighbour));
            }
        }
        out
    }

    fn node(&self, id: &EntityId) -> Option<NodeValue> {
        self.current_node(id)
    }

    fn seek_count(&self, probe: &SeekProbe) -> Option<usize> {
        let in_base = self.base.seek_count(probe)?;
        if !self.overlay_dirty() {
            return Some(in_base);
        }
        let changed = match probe {
            SeekProbe::Key { label, values } => self.changed_equal(
                self.base.key_names(label)?,
                &values.iter().collect::<Vec<_>>(),
            ),
            SeekProbe::Index {
                properties, values, ..
            } => self.changed_equal(properties, &values.iter().collect::<Vec<_>>()),
            SeekProbe::Range {
                property,
                lower,
                upper,
                ..
            } => self.changed_between(
                property,
                lower.as_ref().map(|(v, i)| (v, *i)),
                upper.as_ref().map(|(v, i)| (v, *i)),
            ),
        }?;
        Some(in_base.saturating_add(changed.len()))
    }

    fn seek_budget(&self) -> usize {
        self.base.seek_budget()
    }

    fn nodes_by_index(
        &self,
        name: &str,
        properties: &[String],
        values: &[&Value],
    ) -> Option<Vec<NodeValue>> {
        let in_base = self.base.nodes_by_index(name, properties, values)?;
        if !self.overlay_dirty() {
            return Some(in_base);
        }
        let changed = self.changed_equal(properties, values)?;
        Some(self.with_changed(in_base, changed))
    }

    fn nodes_by_index_range(
        &self,
        name: &str,
        property: &str,
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
    ) -> Option<Vec<NodeValue>> {
        let in_base = self
            .base
            .nodes_by_index_range(name, property, lower, upper)?;
        if !self.overlay_dirty() {
            return Some(in_base);
        }
        let changed = self.changed_between(property, lower, upper)?;
        Some(self.with_changed(in_base, changed))
    }

    fn nodes_by_key(&self, label: &str, key_values: &[Value]) -> Option<Vec<NodeValue>> {
        if !self.overlay_dirty() {
            return self.base.nodes_by_key(label, key_values);
        }
        let names = self.base.key_names(label)?;
        let in_base = self.base.nodes_by_key(label, key_values)?;
        let changed = self.changed_equal(names, &key_values.iter().collect::<Vec<_>>())?;
        Some(self.with_changed(in_base, changed))
    }

    fn has_key(&self, label: &str, key: &[String]) -> bool {
        self.base.has_key(label, key)
    }

    fn key_names(&self, label: &str) -> Option<&[String]> {
        self.base.key_names(label)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::source::{EmptyGraph, MemoryGraph};

    /// Counts the expansions it is asked for.
    struct CountsExpands(MemoryGraph, std::cell::Cell<usize>);

    impl GraphSource for CountsExpands {
        fn all_nodes(&self) -> Vec<NodeValue> {
            self.0.all_nodes()
        }

        fn expand(
            &self,
            node: &EntityId,
            direction: Direction,
            types: &[String],
        ) -> Vec<(RelValue, NodeValue)> {
            self.1.set(self.1.get() + 1);
            self.0.expand(node, direction, types)
        }

        fn node(&self, id: &EntityId) -> Option<NodeValue> {
            self.0.node(id)
        }
    }

    #[test]
    fn writing_through_the_older_relationships_of_a_hub_reads_it_once() {
        let mut base = MemoryGraph::new();
        let hub = base.add_node(["A"], BTreeMap::new());
        for _ in 0..20 {
            let end = base.add_node(["A"], BTreeMap::new());
            let now = BTreeMap::from([("v".to_owned(), Value::Int(2))]);
            base.add_rel(&hub, "R", &end, now);
        }
        let older: Vec<RelValue> = base
            .expand(&hub, Direction::Out, &[])
            .into_iter()
            .map(|(rel, _)| RelValue {
                id: rel.id.older(),
                properties: BTreeMap::from([("v".to_owned(), Value::Int(1))]),
                ..rel
            })
            .collect();
        let base = CountsExpands(base, 0.into());
        let mut graph = MutableGraph::new(&base);
        let before = graph.held_bytes();
        for rel in &older {
            let now = graph.current_rel(rel).expect("the hub still has it");
            assert!(matches!(now.properties["v"], Value::Int(2)));
        }
        assert_eq!(base.1.get(), 1);
        // What is kept counts against the memory limit.
        let held: u64 = older.iter().map(RelValue::held_bytes).sum();
        assert!(graph.held_bytes() - before >= held);
        for rel in &older {
            graph.set_rel_property(rel, "x".into(), Some(Value::Int(1)));
        }
        assert_eq!(base.1.get(), 1);
    }

    #[test]
    fn overlay_ids_cannot_collide_with_storage_keys() {
        // Overlay ids start with the reserved sentinel...
        let empty = EmptyGraph;
        let mut graph = MutableGraph::new(&empty);
        let a = graph.create_node(vec!["A".into()], BTreeMap::new());
        let b = graph.create_node(vec!["A".into()], BTreeMap::new());
        assert_eq!(a.id.bytes()[0], OVERLAY_ID_TAG);
        assert_ne!(a.id, b.id, "overlay ids must be unique");

        // ...and the memcomparable key encoder never emits that first byte,
        // so no storage-derived node key can equal an overlay id. Exercise
        // a spread of key shapes a real node identity might take.
        use acetone_model::Value as MValue;
        for tuple in [
            vec![
                MValue::String("Host".into()),
                MValue::String("web-01".into()),
            ],
            vec![MValue::String("N".into()), MValue::Int(0)],
            vec![MValue::Int(i64::MAX)],
            vec![MValue::List(vec![MValue::String("x".into())])],
        ] {
            let encoded = acetone_model::keys::encode_key(&tuple).unwrap();
            assert_ne!(
                encoded[0], OVERLAY_ID_TAG,
                "encoder must never start a key with the overlay sentinel"
            );
        }
    }

    /// Counts comparisons of ids, not time: 2,000 nodes searched one after
    /// another would need two million.
    #[test]
    fn a_created_node_is_looked_up_and_not_searched_for() {
        use crate::exec::value::id_comparisons::COUNT;
        let empty = EmptyGraph;
        let mut graph = MutableGraph::new(&empty);
        let n = 2_000;
        let before = COUNT.with(|count| count.get());
        let nodes: Vec<_> = (0..n)
            .map(|_| graph.create_node(vec!["A".into()], BTreeMap::new()))
            .collect();
        for node in &nodes {
            let set = graph.set_node_property(&node.id, "a".into(), Some(Value::Int(1)));
            assert!(set.is_some());
        }
        let changes = graph.into_changes();
        assert_eq!(changes.upserted_nodes.len(), n as usize);
        let comparisons = COUNT.with(|count| count.get()) - before;
        assert!(comparisons <= 20 * n, "{comparisons} comparisons");
    }

    #[test]
    fn changes_come_out_in_id_order() {
        let mut base = MemoryGraph::new();
        let nodes: Vec<_> = (0..20)
            .map(|_| base.add_node(["N"], BTreeMap::new()))
            .collect();
        let mut graph = MutableGraph::new(&base);
        let created = graph.create_node(vec!["N".into()], BTreeMap::new());
        for id in nodes.iter().rev().take(10) {
            graph.set_node_property(id, "a".into(), Some(Value::Int(1)));
        }
        for id in nodes.iter().take(10) {
            graph.delete_node(id);
        }
        let changes = graph.into_changes();
        let upserted: Vec<_> = changes.upserted_nodes.iter().map(|n| &n.id).collect();
        assert_eq!(upserted.len(), 11);
        assert!(upserted.contains(&&created.id));
        assert!(upserted.is_sorted());
        assert_eq!(changes.deleted_nodes.len(), 10);
        assert!(changes.deleted_nodes.is_sorted());
    }

    #[test]
    fn a_changed_node_is_found_by_its_present_value_alone() {
        let empty = EmptyGraph;
        let mut graph = MutableGraph::new(&empty);
        let v = ["v".to_owned()];
        let found = |graph: &MutableGraph, n: i64| {
            let found = graph.changed_equal(&v, &[&Value::Int(n)]);
            found.expect("an integer can be looked up").len()
        };
        let one = BTreeMap::from([("v".to_owned(), Value::Int(1))]);
        let node = graph.create_node(vec!["A".into()], one);
        assert_eq!(found(&graph, 1), 1);
        for n in [2, 3] {
            graph.set_node_property(&node.id, "v".into(), Some(Value::Int(n)));
            assert_eq!((found(&graph, n - 1), found(&graph, n)), (0, 1));
        }
        assert_eq!(graph.changed.borrow().held_bytes(), {
            let mut filed = ChangedNodes::default();
            let node = graph.node(&node.id).expect("node");
            filed.equal(&v, &[&Value::Int(3)], [&node].into_iter());
            filed.held_bytes()
        });
        graph.delete_node(&node.id);
        assert_eq!(found(&graph, 3), 0);
        assert_eq!(graph.changed.borrow().held_bytes(), 0);
    }

    /// A base that must be asked for the labels it is searched for.
    struct ByLabelOnly(MemoryGraph);

    impl GraphSource for ByLabelOnly {
        fn all_nodes(&self) -> Vec<NodeValue> {
            panic!("read every node")
        }
        fn visit_nodes(&self, labels: &[String], f: &mut dyn FnMut(NodeValue) -> ControlFlow<()>) {
            assert_eq!(labels, ["A"]);
            self.0.visit_nodes(labels, f);
        }
        fn expand(&self, n: &EntityId, d: Direction, t: &[String]) -> Vec<(RelValue, NodeValue)> {
            self.0.expand(n, d, t)
        }
        fn node(&self, id: &EntityId) -> Option<NodeValue> {
            self.0.node(id)
        }
    }

    #[test]
    fn a_label_is_read_from_the_base_as_one() {
        let mut base = MemoryGraph::new();
        base.add_node(["A"], BTreeMap::new());
        base.add_node(["B"], BTreeMap::new());
        let base = ByLabelOnly(base);
        let mut graph = MutableGraph::new(&base);
        let a = ["A".to_owned()];
        assert_eq!(graph.nodes_by_labels(&a).len(), 1);
        graph.create_node(a.to_vec(), BTreeMap::new());
        graph.create_node(vec!["B".into()], BTreeMap::new());
        assert_eq!(graph.nodes_by_labels(&a).len(), 2);
    }

    #[test]
    fn overlay_merges_reads_over_the_base() {
        let mut base = MemoryGraph::new();
        base.add_node(["Host"], BTreeMap::new());

        let mut graph = MutableGraph::new(&base);
        assert_eq!(graph.all_nodes().len(), 1);

        let created = graph.create_node(vec!["Host".into()], BTreeMap::new());
        // Both base and overlay nodes are visible; the new one resolves.
        assert_eq!(graph.all_nodes().len(), 2);
        assert!(graph.node(&created.id).is_some());
        assert_eq!(graph.summary().nodes_created, 1);
    }

    #[test]
    fn created_relationships_expand_from_created_nodes() {
        let empty = EmptyGraph;
        let mut graph = MutableGraph::new(&empty);
        let a = graph.create_node(vec!["A".into()], BTreeMap::new());
        let b = graph.create_node(vec!["B".into()], BTreeMap::new());
        graph.create_rel(a.id.clone(), "R".into(), b.id.clone(), BTreeMap::new());

        let out = graph.expand(&a.id, Direction::Out, &["R".to_string()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1.id, b.id);
        // No incoming R from a's perspective.
        assert!(graph.expand(&a.id, Direction::In, &[]).is_empty());
        let back = graph.expand(&b.id, Direction::In, &[]);
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].1.id, a.id);

        let summary = graph.summary();
        assert_eq!(summary.nodes_created, 2);
        assert_eq!(summary.relationships_created, 1);
        // One to itself is found once.
        graph.create_rel(b.id.clone(), "R".into(), b.id.clone(), BTreeMap::new());
        assert_eq!(graph.expand(&b.id, Direction::Undirected, &[]).len(), 2);
    }
}
