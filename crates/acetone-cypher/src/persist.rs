//! Persist a query's [`WriteChanges`] into the graph store (acetone-mex.2).
//!
//! The read path turns stored nodes into runtime [`NodeValue`]s with an
//! opaque [`EntityId`] (the memcomparable encoding of the node key); the
//! write path produces a net set of final entity states. This module maps
//! those back to storage identities and replays them into a graph
//! [`Transaction`]:
//!
//! - a created/modified node's identity is *derived* from its primary
//!   label's declared key (Load-Bearing Invariant #3): the first label that
//!   declares a key is primary, its key properties form the node key, the
//!   rest are the record. A node with no keyed label cannot be persisted.
//! - a base node referenced by a relationship carries a storage-derived
//!   `EntityId`, which decodes straight back to its `NodeKey`; a created
//!   node carries an overlay id, resolved through a map built from the
//!   upserted nodes.
//!
//! The transaction stages every put/delete and advances the workspace
//! atomically on `save`/`commit`, maintaining `edges_rev` by construction
//! (spec §3.3). Constraints (spec §2, acetone-mex.3/acetone-ryg) are
//! checked here against the workspace before the transaction: mandatory
//! single-keyed identity, key immutability, CREATE-of-an-existing-key,
//! existence and UNIQUE. UNIQUE covers both the stored state (via a
//! declared single-property index probe when one exists, a label scan
//! otherwise) and the statement itself (two new claimants of one value
//! collide). Records the statement supersedes or deletes are subtracted
//! from the stored check, so value moves and the delete-plus-create
//! rekey path are not falsely rejected.

use std::collections::{BTreeMap, HashMap, HashSet};

use acetone_graph::GraphError;
use acetone_graph::index::{LabelKeys, changed_entries};
use acetone_graph::repo::{Snapshot, Transaction};
use acetone_model::Value as ModelValue;
use acetone_model::coerce::equal_number;
use acetone_model::display::{format_key_tuple, format_label, format_labels, format_node_identity};
use acetone_model::graph_keys::{EdgeKey, GraphKeyError, NodeKey};
use acetone_model::keys::equality_key;
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, PropertyType};

use crate::bind::Catalogue;
use crate::exec::value::{EntityId, NodeValue, RelValue, Value};
use crate::exec::written_at::About;
use crate::exec::{ExecError, Governor, QueryLimits, WriteChanges};
use crate::span::Span;

#[derive(Debug, thiserror::Error)]
pub enum PersistError {
    #[error("cannot persist: {0}")]
    Identity(String),
    #[error(
        "a node with labels {labels:?} bears more than one label declaring a key ({first:?}, {second:?}); node identity is ambiguous"
    )]
    AmbiguousIdentity {
        labels: Vec<String>,
        first: String,
        second: String,
    },
    #[error(
        "CREATE of {label:?} {key} conflicts with an existing node; CREATE always makes a new \
         node, so identity collides (a MERGE on a multi-element pattern also CREATEs its nodes \
         when the whole pattern doesn't match). To match-or-create, MERGE each node on its own \
         before MERGEing a relationship between them: \
         `MERGE (a:Label {{…}}) MERGE (b:…) MERGE (a)-[:…]->(b)`"
    )]
    DuplicateKey { label: String, key: String },
    #[error(
        "CREATE creates the node {label:?} {key} twice in the same statement; each CREATE makes a \
         new node and identity must be unique"
    )]
    DuplicateKeyInStatement { label: String, key: String },
    #[error(
        "cannot add the {rtype} relationship {src} -> {dst}: it conflicts with an existing relationship \
         with the same identity (source, type, target, discriminator — spec §2) — modify the \
         existing relationship with SET, delete it first, or give this one a different \
         discriminator value (a type without a declared discriminator property can declare one \
         to permit parallel relationships)"
    )]
    DuplicateEdge {
        /// The relationship type.
        rtype: String,
        /// The source endpoint, rendered.
        src: String,
        /// The destination endpoint, rendered.
        dst: String,
    },
    #[error(
        "SET must not change the key property of {label:?} (node identity is immutable; a key change is a delete-plus-create — see rekey)"
    )]
    KeyImmutable { label: String },
    #[error(
        "this statement would leave a {label:?} node without its key property {property:?}, which must stay as it is (node identity is immutable). If it uses `SET n = {{…}}`, which replaces every property, the map must repeat the key"
    )]
    KeyDropped { label: String, property: String },
    #[error("node {label:?} {key} is missing required property {property:?}")]
    MissingRequired {
        label: String,
        key: String,
        property: String,
    },
    #[error(
        "UNIQUE constraint on {label:?}.{property:?} violated: value already used by another node"
    )]
    UniqueViolation { label: String, property: String },
    #[error(
        "property {property:?} of {label:?} {key} is declared {declared} but the value written is \
         of type {actual}. A declared type is enforced (ADR-0066) because seeks rely on it — index \
         seeks and primary-key lookups alike — and a value contradicting the declaration would \
         make a seek on this property silently return too few rows. Write a value of type \
         {declared}, or redeclare the property's type."
    )]
    WrongType {
        /// The primary label declaring the type.
        label: String,
        /// The node's key tuple, rendered.
        key: String,
        /// The mistyped property.
        property: String,
        /// The declared type name.
        declared: &'static str,
        /// The written value's type name.
        actual: &'static str,
    },
    #[error(
        "property {property:?} of relationship {key} is declared {declared} but the value \
         written is of type {actual}. Declared relationship property types are enforced like \
         node ones (spec §2, acetone-7qw.12); unlike node types no seek relies on them, so \
         this guards the declaration's honesty. Write a value of type {declared}, or \
         redeclare the property's type."
    )]
    RelWrongType {
        /// The edge identity, rendered (self-describing: includes the type).
        key: String,
        /// The mistyped property.
        property: String,
        /// The declared type name.
        declared: &'static str,
        /// The written value's type name.
        actual: &'static str,
    },
    #[error("cannot persist a {0} as a stored property value")]
    Value(&'static str),
    #[error(
        "the key property {property:?} of {label:?} has a {type_name} value, which cannot form \
         a node key: key properties must be boolean, integer, float or string (bytes and \
         temporal values are not identity-round-trippable through queries)"
    )]
    KeyValueType {
        /// The primary label whose key the value was destined for.
        label: String,
        /// The offending key property name.
        property: String,
        /// The rejected value's type, rendered for the message.
        type_name: &'static str,
    },
    #[error(transparent)]
    Key(#[from] GraphKeyError),
    #[error(transparent)]
    Graph(#[from] GraphError),
    /// The statement met a limit on time or memory while its changes were
    /// being worked out.
    #[error(transparent)]
    Limit(#[from] ExecError),
}

/// Why a query's changes were not saved, and where the query wrote what was
/// refused (ADR-0127).
#[derive(Debug)]
pub struct SaveError {
    pub error: Box<PersistError>,
    /// The clause or item at fault, if one written node or relationship is.
    pub span: Option<Span>,
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for SaveError {
    /// The error's own cause: this one shows as the error itself.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
}

impl<E: Into<PersistError>> From<E> for SaveError {
    fn from(error: E) -> Self {
        SaveError {
            error: Box::new(error.into()),
            span: None,
        }
    }
}

/// An error met with one node or relationship, and which part of it that is
/// about. `None` if it is about the stored graph, not what the query wrote.
#[derive(Debug)]
struct Refusal {
    error: Box<PersistError>,
    about: Option<About>,
}

impl Refusal {
    /// The error, with the place that `find` gives for what it is about.
    fn placed(self, find: impl FnOnce(&About) -> Option<Span>) -> SaveError {
        let span = self.about.as_ref().and_then(find);
        SaveError {
            error: self.error,
            span,
        }
    }
}

impl<E: Into<PersistError>> From<E> for Refusal {
    fn from(error: E) -> Self {
        let error = error.into();
        let about = match &error {
            PersistError::AmbiguousIdentity { .. } => Some(About::Labels),
            PersistError::KeyDropped { property, .. }
            | PersistError::MissingRequired { property, .. }
            | PersistError::UniqueViolation { property, .. }
            | PersistError::WrongType { property, .. }
            | PersistError::RelWrongType { property, .. }
            | PersistError::KeyValueType { property, .. }
            | PersistError::Graph(GraphError::InexactFloat { property, .. }) => {
                Some(About::Property(property.clone()))
            }
            PersistError::Graph(
                GraphError::Unindexable { .. }
                | GraphError::RecordEncode(_)
                | GraphError::ValueEncode(_),
            ) => Some(About::Entity),
            // The rest come of reading the stored graph.
            PersistError::Graph(_) => None,
            _ => Some(About::Entity),
        };
        Refusal {
            error: Box::new(error),
            about,
        }
    }
}

/// An error about the property `name`.
fn about_property(name: &str) -> impl FnOnce(PersistError) -> Refusal {
    let about = Some(About::Property(name.to_owned()));
    move |error| Refusal {
        error: Box::new(error),
        about,
    }
}

/// Replay `changes` into `txn`, deriving storage identities against
/// `catalogue` (the workspace schema) and enforcing the constraints of
/// spec §2 against `base` (the workspace before this transaction):
/// mandatory keys, key immutability, CREATE-of-an-existing-key,
/// existence and UNIQUE (acetone-mex.3). The caller commits or saves.
pub fn persist_changes(
    changes: &WriteChanges,
    txn: &mut Transaction<'_>,
    catalogue: &Catalogue,
    base: &Snapshot<'_>,
) -> Result<(), PersistError> {
    let governor = Governor::new(QueryLimits::unbounded());
    persist_changes_within(changes, txn, catalogue, base, &governor).map_err(|e| *e.error)
}

/// As [`persist_changes`], stopping at `governor`'s limits on time and memory. Nothing
/// is saved then: the caller drops the transaction.
pub(crate) fn persist_changes_within(
    changes: &WriteChanges,
    txn: &mut Transaction<'_>,
    catalogue: &Catalogue,
    base: &Snapshot<'_>,
    governor: &Governor,
) -> Result<(), SaveError> {
    // Derive every upserted node's key first (so relationship endpoints
    // that reference a freshly-created node resolve), checking identity
    // constraints as we go.
    let mut entity_to_key: HashMap<EntityId, NodeKey> = HashMap::new();
    let mut node_records: Vec<(NodeKey, NodeRecord)> =
        Vec::with_capacity(changes.upserted_nodes.len());
    // Keys written this query, to catch a duplicate-key CREATE within one
    // statement (`CREATE (:L{k:1}) CREATE (:L{k:1})`).
    let mut written_keys: HashSet<Vec<u8>> = HashSet::new();
    // Keys freed by a DELETE in this same transaction — a base node being
    // deleted must not count as a live collision, so a single-statement
    // delete-plus-create (the sanctioned rekey path) is not falsely
    // rejected. A base node's id is exactly its encoded key.
    for id in &changes.deleted_nodes {
        // Kept in `deleted_keys` and the staged delete.
        governor.hold(key_bytes(id.bytes()).saturating_mul(2))?;
    }
    let deleted_keys: HashSet<Vec<u8>> = changes
        .deleted_nodes
        .iter()
        .map(|id| id.bytes().to_vec())
        .collect();

    let mut index_entries = IndexEntries::new(catalogue);
    let mut records_held = 0u64;
    let places = &changes.written_at;
    let mut prepare = |node: &NodeValue| -> Result<(), Refusal> {
        governor.poll_clock()?;
        // A created node carries an overlay id (its key does not decode); a
        // modified base node carries its storage id (which decodes back to its
        // original, immutable key). Unchanged deferred-typed properties survive
        // write-back because the read adapter carries them as `Value::Stored`
        // (ADR-0038), so no base-record re-read is needed.
        let decoded_id = NodeKey::decode(node.id.bytes());
        check_key_kept(node, decoded_id.as_ref().ok(), changes, catalogue)?;
        // The record, and then its encoding, which replaces it.
        governor.hold(node.held_bytes())?;
        records_held = records_held.saturating_add(node.held_bytes());
        let (key, record) = node_key_and_record(node, decoded_id.as_ref().ok(), catalogue)?;

        match &decoded_id {
            Err(_) => {
                // Created: its key must not already exist (CREATE is not an
                // upsert — that is MERGE), unless that node is being deleted
                // in the same transaction. A MERGE on a multi-element pattern
                // that fails to match as a whole also CREATEs its nodes, so it
                // too can reach a pre-existing key here.
                let def = catalogue.label(key.label()).expect("a primary label");
                for stored in base.stored_node_keys(&key, def)? {
                    if !deleted_keys.contains(&stored.encode()?) {
                        return Err(PersistError::DuplicateKey {
                            label: key.label().to_string(),
                            key: format_key_tuple(stored.key()),
                        }
                        .into());
                    }
                }
            }
            Ok(original) => {
                // Modified base node: SET must not have changed the key
                // (Invariant #3). Catches the cases the bind-time gate
                // cannot (unlabelled node, parameter map, unknown label).
                if original.encode()? != key.encode()? {
                    return Err(Refusal {
                        error: Box::new(PersistError::KeyImmutable {
                            label: key.label().to_string(),
                        }),
                        // Its key properties are as they were (above).
                        about: Some(About::Labels),
                    });
                }
            }
        }
        let encoded = key.encode()?;
        // Kept in `node_records`, `entity_to_key`, `written_keys` and the
        // staged put.
        governor.hold(key_bytes(&encoded).saturating_mul(4))?;
        if !written_keys.insert(encoded) {
            return Err(PersistError::DuplicateKeyInStatement {
                label: key.label().to_string(),
                key: format_key_tuple(key.key()),
            }
            .into());
        }
        entity_to_key.insert(node.id.clone(), key.clone());
        node_records.push((key, record));
        Ok(())
    };
    for node in &changes.upserted_nodes {
        prepare(node).map_err(|e| e.placed(|about| places.node(&node.id, about)))?;
    }

    // Constraint checks run once every upserted key is known, so the
    // stored-state check can skip records this statement supersedes (a
    // unique value freed by a SET is claimable in the same statement)
    // and the in-statement claims can catch two NEW nodes colliding
    // (acetone-ryg).
    let mut checker = UniqueChecker::new(catalogue, base, &written_keys, &deleted_keys, governor);
    for (node, (key, record)) in changes.upserted_nodes.iter().zip(&node_records) {
        checker
            .check(node, key, record)
            .map_err(|e| Refusal::from(e).placed(|about| places.node(&node.id, about)))?;
    }
    checker
        .check_unindexed()
        .map_err(|(node, e)| Refusal::from(e).placed(|about| places.node(node.as_ref()?, about)))?;

    // Stage deletions BEFORE upserts, so a delete-plus-create of the same
    // key (the rekey path) nets to the create rather than the delete
    // clobbering it: staged ops apply in order per map.
    for rel in &changes.deleted_rels {
        governor.poll_clock()?;
        let edge = bound_edge_key(rel, &entity_to_key)?;
        // Kept in both staged deletes and `deleted_edge_keys`.
        governor.hold(key_bytes(&edge.encode_fwd()?).saturating_mul(3))?;
        txn.delete_edge(&edge)?;
    }
    for id in &changes.deleted_nodes {
        governor.poll_clock()?;
        // A deleted base node's id is the memcomparable node-key encoding.
        let key = NodeKey::decode(id.bytes())?;
        index_entries.add(base, &key, None)?;
        txn.delete_node(&key)?;
    }
    let mut stage = |node: &NodeValue, key: NodeKey, record: NodeRecord| -> Result<(), Refusal> {
        governor.poll_clock()?;
        index_entries.add(base, &key, Some(&record))?;
        txn.put_node(&key, &record)?;
        if let Some(named) = changes.named_node_properties.get(&node.id) {
            // Kept by the transaction, and then by the save.
            governor.hold(key_bytes(&key.encode()?).saturating_mul(2))?;
            txn.resolve_node(&key, named.clone())?;
        }
        Ok(())
    };
    for (node, (key, record)) in changes.upserted_nodes.iter().zip(node_records) {
        stage(node, key, record).map_err(|e| e.placed(|about| places.node(&node.id, about)))?;
    }
    // A CREATE cannot make a duplicate/parallel edge: acetone v0.1 has no
    // query-reachable discriminator, so two edges with the same (src, type, dst)
    // share one key. Reject a created edge whose key already exists in the base
    // graph (and is not being deleted this statement) or duplicates another
    // created edge (ADR-0030). MERGE that matched an existing edge never reaches
    // here as a create, and SET on a matched edge is a modification, put below.
    if !changes.created_rels.is_empty() {
        let mut deleted_edge_keys: HashSet<Vec<u8>> = HashSet::new();
        for rel in &changes.deleted_rels {
            deleted_edge_keys.insert(bound_edge_key(rel, &entity_to_key)?.encode_fwd()?);
        }
        let mut created_edge_keys: HashSet<Vec<u8>> = HashSet::new();
        let mut create = |rel: &RelValue| -> Result<(), Refusal> {
            governor.poll_clock()?;
            governor.hold(rel.held_bytes())?;
            let edge = created_edge_key(rel, &entity_to_key, catalogue)?;
            let encoded = edge.encode_fwd()?;
            // Kept in `created_edge_keys` and both staged puts, and then by the
            // save.
            governor.hold(key_bytes(&encoded).saturating_mul(3 + SAVED_KEY_COPIES))?;
            if !created_edge_keys.insert(encoded) {
                return Err(duplicate_edge(&edge).into());
            }
            for stored in stored_edge_keys(&edge, base, catalogue)? {
                if !deleted_edge_keys.contains(&stored.encode_fwd()?) {
                    return Err(duplicate_edge(&stored).into());
                }
            }
            let record = EdgeRecord::new(record_without_disc(
                convert_map(&rel.properties)?,
                edge.rtype(),
                catalogue,
            ));
            check_rel_types(catalogue, &edge, &record)?;
            txn.put_edge(&edge, &record)?;
            Ok(())
        };
        for rel in &changes.created_rels {
            create(rel).map_err(|e| e.placed(|about| places.rel(&rel.id, about)))?;
        }
    }
    let mut modify = |rel: &RelValue| -> Result<(), Refusal> {
        governor.poll_clock()?;
        governor.hold(rel.held_bytes())?;
        let edge = bound_edge_key(rel, &entity_to_key)?;
        // Kept in both staged puts, and then by the save.
        governor.hold(key_bytes(&edge.encode_fwd()?).saturating_mul(2 + SAVED_KEY_COPIES))?;
        let mut properties = convert_map(&rel.properties)?;
        // The discriminator is identity (spec §2): a SET that changes it
        // is refused exactly as a node-key SET is, compared against the
        // BOUND KEY's value — never the record's (acetone-z093.5; the
        // PR #251 F4 window). An unchanged value is fine (the read side
        // re-exposes it, so it rides along in the property map) and is
        // stripped back out: the discriminator is key-only storage.
        if let Some(def) = catalogue.rel_type(edge.rtype())
            && let Some(name) = def.discriminator()
        {
            // Absence is a refusal too (PR #252 review major 4): the read
            // side always re-exposes the key's value, so a missing entry
            // means REMOVE or a whole-map SET dropped it — the node-key
            // rule refuses both, and reporting success for a write that
            // cannot happen is worse than refusing it.
            match properties.remove(name) {
                Some(value) if same_key_value(def.types().get(name), &value, edge.disc()) => {}
                Some(_) | None => {
                    return Err(about_property(name)(PersistError::Identity(format!(
                        "cannot modify or remove discriminator property \
                         {name:?} of a {rtype:?} relationship \
                         (relationship identity is immutable — delete and \
                         re-create it instead)",
                        rtype = edge.rtype(),
                    ))));
                }
            }
        }
        let record = EdgeRecord::new(properties);
        check_rel_types(catalogue, &edge, &record)?;
        txn.put_edge(&edge, &record)?;
        if let Some(named) = changes.named_rel_properties.get(&rel.id) {
            governor.hold(key_bytes(&edge.encode_fwd()?).saturating_mul(2))?;
            txn.resolve_edge(&edge, named.clone())?;
        }
        Ok(())
    };
    for rel in &changes.modified_rels {
        modify(rel).map_err(|e| e.placed(|about| places.rel(&rel.id, about)))?;
    }
    // The save makes index entries last, once the staged node records are gone.
    if let Some(entries) = index_entries.held_bytes() {
        governor.recount(records_held, entries)?;
    }
    Ok(())
}

/// The size of the entries a save adds to and removes from the indexes. They
/// hold a copy of each indexed value, however long, and of the node's key.
struct IndexEntries<'a> {
    label_keys: LabelKeys,
    /// Each index, with the bytes of the entries it loses and gains.
    indexes: Vec<(&'a IndexDef, u64, u64)>,
}

impl<'a> IndexEntries<'a> {
    fn new(catalogue: &'a Catalogue) -> Self {
        let indexes: Vec<_> = catalogue.indexes().map(|def| (def, 0, 0)).collect();
        IndexEntries {
            label_keys: if indexes.is_empty() {
                LabelKeys::new()
            } else {
                catalogue.label_keys()
            },
            indexes,
        }
    }

    /// Count the entries that change when the node at `key` becomes `after`. A
    /// node deleted and made again in one statement is counted for both, which
    /// is more than the save holds.
    fn add(
        &mut self,
        base: &Snapshot<'_>,
        key: &NodeKey,
        after: Option<&NodeRecord>,
    ) -> Result<(), PersistError> {
        if self.indexes.is_empty() {
            return Ok(());
        }
        let before = base.get_node(key)?;
        for (def, removed, added) in &mut self.indexes {
            let change = changed_entries(key, before.as_ref(), after, def, &self.label_keys)?;
            let size = |entry: Option<Vec<u8>>| entry.map_or(0, |entry| key_bytes(&entry));
            *removed = removed.saturating_add(size(change.removed));
            *added = added.saturating_add(size(change.added));
        }
        Ok(())
    }

    /// The most the save holds of them at one moment: every index's changes
    /// are worked out first, then applied one index at a time, which reads
    /// back what is removed and copies what is added. `None` when no index is
    /// declared.
    fn held_bytes(&self) -> Option<u64> {
        let changed = self
            .indexes
            .iter()
            .map(|(_, removed, added)| removed.saturating_add(*added))
            .fold(0, u64::saturating_add);
        let applying = self.indexes.iter().map(|(_, removed, added)| {
            removed.saturating_add(added.saturating_mul(SAVED_KEY_COPIES))
        });
        Some(changed.saturating_add(applying.max()?))
    }
}

/// How many more copies of a relationship's key, or of an index entry, the save
/// makes, at most, while it holds the staged ones: the entry it writes to a
/// leaf, and where keys are long enough to fill a chunk each, one at every
/// level above. A node's key needs none of its own, as the copies this module
/// makes of it are gone by then.
const SAVED_KEY_COPIES: u64 = 3;

/// Estimated bytes of one copy of a key, encoded or not (ADR-0087): its
/// encoding, which is at least as long as the text in it, and what holds it.
fn key_bytes(encoded: &[u8]) -> u64 {
    128u64.saturating_add(encoded.len() as u64)
}

fn duplicate_edge(edge: &EdgeKey) -> PersistError {
    PersistError::DuplicateEdge {
        rtype: edge.rtype().to_string(),
        src: format_node_identity(edge.src().label(), edge.src().key()),
        dst: format_node_identity(edge.dst().label(), edge.dst().key()),
    }
}

/// The relationship counterpart of the node declared-type check above
/// (acetone-7qw.12): judged against the CONVERTED record — what will
/// actually be stored — with the friendlier Cypher-path message; the
/// `Transaction` chokepoint re-checks the same rule for every other
/// writer. The discriminator's value lives in the edge key.
fn check_rel_types(
    catalogue: &Catalogue,
    edge: &EdgeKey,
    record: &EdgeRecord,
) -> Result<(), PersistError> {
    let Some(def) = catalogue.rel_type(edge.rtype()) else {
        return Ok(());
    };
    if def.types().is_empty() {
        return Ok(());
    }
    for (property, declared) in def.types() {
        // Both positions for a discriminator-named property — the record
        // value is what a reader sees (PR #243 review blocker 1).
        let mut candidates: [Option<&acetone_model::Value>; 2] =
            [record.properties().get(property), None];
        if def.discriminator() == Some(property.as_str()) {
            candidates[1] = Some(edge.disc());
        }
        for value in candidates.into_iter().flatten() {
            if declared.matches(value) {
                // The key of a new relationship was checked as it was made, and
                // a stored one stays as it is.
                if def.discriminator() != Some(property.as_str()) {
                    check_exact(def.types(), property, value, ("relationship", edge.rtype()))?;
                }
                continue;
            }
            // `None` is Null, which conforms to every declaration.
            let Some(actual) = acetone_model::schema::PropertyType::of(value) else {
                continue;
            };
            return Err(PersistError::RelWrongType {
                key: acetone_model::display::format_edge_key(edge),
                property: property.clone(),
                declared: declared.as_str(),
                actual: actual.as_str(),
            });
        }
    }
    Ok(())
}

/// Refuse a statement that changed or dropped `node`'s key (Invariant #3). A
/// stored node's key is in its id, and a created node's is what it was created
/// with: a property it was created without is still free. A stored node that
/// changed label is left to the comparison of whole keys.
fn check_key_kept(
    node: &NodeValue,
    stored: Option<&NodeKey>,
    changes: &WriteChanges,
    catalogue: &Catalogue,
) -> Result<(), Refusal> {
    let check = |label: &str, name: &String, before: &ModelValue| {
        let declared = catalogue.label(label).and_then(|def| def.types().get(name));
        let Some(now) = node.properties.get(name) else {
            return Err(PersistError::KeyDropped {
                label: label.to_string(),
                property: name.clone(),
            }
            .into());
        };
        let now = convert_value(now).map_err(about_property(name))?;
        // NaN differs from itself. It is no key either, and the key says so.
        let nan = |value: &ModelValue| matches!(value, ModelValue::Float(f) if f.is_nan());
        if same_key_value(declared, &now, before) || (nan(&now) && nan(before)) {
            Ok(())
        } else {
            Err(about_property(name)(PersistError::KeyImmutable {
                label: label.to_string(),
            }))
        }
    };
    if let Some(key) = stored {
        if let Some(def) = catalogue.label(key.label())
            && node.labels.iter().any(|label| label == key.label())
        {
            for (name, before) in def.key().iter().zip(key.key()) {
                check(key.label(), name, before)?;
            }
        }
    } else if let Some(created) = changes.created_as.get(&node.id) {
        for label in &created.labels {
            let Some(def) = catalogue.label(label) else {
                continue;
            };
            if !node.labels.contains(label) {
                continue;
            }
            for name in def.key() {
                if let Some(before) = created.properties.get(name) {
                    check(label, name, &convert_value(before)?)?;
                }
            }
        }
    }
    Ok(())
}

/// Whether two values are the same in a key column declared as `declared`: an
/// integer and the equal float are, where the declaration is `float`.
fn same_key_value(declared: Option<&PropertyType>, a: &ModelValue, b: &ModelValue) -> bool {
    a == b || (declared == Some(&PropertyType::Float) && equal_number(a).as_ref() == Some(b))
}

/// `value` as it is stored for `property` of the `what` named `name`
/// (ADR-0116).
fn stored_form(
    types: &BTreeMap<String, PropertyType>,
    property: &str,
    value: ModelValue,
    (what, name): (&str, &str),
) -> Result<ModelValue, PersistError> {
    let Some(declared) = types.get(property) else {
        return Ok(value);
    };
    declared.stored_form(value).map_err(|reason| {
        PersistError::Graph(GraphError::InexactFloat {
            place: format!("a {} {what}", format_label(name)),
            property: property.to_owned(),
            reason,
        })
    })
}

/// Refuse an integer that the declared `float` cannot hold. The save would
/// too, but could not say where the query wrote it.
fn check_exact(
    types: &BTreeMap<String, PropertyType>,
    property: &str,
    value: &ModelValue,
    what: (&str, &str),
) -> Result<(), PersistError> {
    if matches!(value, ModelValue::Int(_)) {
        stored_form(types, property, value.clone(), what)?;
    }
    Ok(())
}

/// The relationships stored under the identity of `edge`: one whose
/// discriminator is the equal integer is the same relationship (ADR-0116).
fn stored_edge_keys(
    edge: &EdgeKey,
    base: &Snapshot<'_>,
    catalogue: &Catalogue,
) -> Result<Vec<EdgeKey>, GraphError> {
    match catalogue.rel_type(edge.rtype()) {
        Some(def) => base.stored_edge_keys(edge, def),
        None => Ok(base
            .get_edge(edge)?
            .map(|_| edge.clone())
            .into_iter()
            .collect()),
    }
}

/// Derive `(NodeKey, NodeRecord)` from a runtime node, using the schema to
/// find the primary label and its key properties. Exactly one label must
/// declare a key: none is unidentifiable, two is ambiguous (Invariant #3).
/// Numbers take the form they are stored in, but the key of a node that is
/// `stored` stays as it is.
fn node_key_and_record(
    node: &NodeValue,
    stored: Option<&NodeKey>,
    catalogue: &Catalogue,
) -> Result<(NodeKey, NodeRecord), Refusal> {
    // Primary label: the one that declares a (non-empty) key.
    let mut keyed = node.labels.iter().filter(|label| {
        catalogue
            .label(label)
            .is_some_and(|def| !def.key().is_empty())
    });
    let primary = keyed.next().ok_or_else(|| Refusal {
        about: Some(About::Labels),
        error: Box::new(if node.labels.is_empty() {
            // A bare `(Topic {…})` parses `Topic` as a variable, not a label,
            // so the node reaches here with zero labels — almost always the
            // missing-colon mistake.
            PersistError::Identity(
                "this node has no labels — in Cypher a label is written with a colon, \
                 e.g. `(:Topic {…})`; a bare name like `(Topic {…})` is a variable, \
                 not a label"
                    .to_string(),
            )
        } else {
            // Labels are present but none of them declares a key, so identity
            // is undefined (Invariant #3): declare a key on one of them.
            PersistError::Identity(format!(
                "none of the labels {} declares a key, so this node has no identity \
                 (Invariant #3) — declare one first, e.g. \
                 `acetone declare-label {} --key <property>`",
                format_labels(&node.labels),
                format_label(&node.labels[0]),
            ))
        }),
    })?;
    if let Some(second) = keyed.next() {
        return Err(PersistError::AmbiguousIdentity {
            labels: node.labels.clone(),
            first: primary.clone(),
            second: second.clone(),
        }
        .into());
    }
    let def = catalogue
        .label(primary)
        .expect("primary label was just found in the catalogue");
    let key_names = def.key();
    let stored = stored.filter(|key| key.label() == primary);

    let mut key_values = Vec::with_capacity(key_names.len());
    for (at, name) in key_names.iter().enumerate() {
        let value = node.properties.get(name).ok_or_else(|| {
            about_property(name)(PersistError::Identity(format!(
                "node {primary:?} is missing key property {name:?} (null counts as absent)"
            )))
        })?;
        let converted = convert_value(value).map_err(about_property(name))?;
        // Defensive guard (acetone-7vw): the deferred types (Bytes and the
        // temporals) must not form node identity. They have no native runtime
        // representation — they travel as `Value::Stored` carriers whose
        // query semantics are string renderings (ADR-0038) — so an identity
        // comparison on such a key (e.g. a MERGE match-or-create) would
        // compare renderings while the persisted key stays typed: a mismatch
        // mints a duplicate node and orphans its edges. Unreachable from
        // today's Cypher/CLI surface, which cannot produce these values in
        // key position; rejected cleanly rather than trusted.
        if let Some(type_name) = deferred_type_name(&converted) {
            return Err(PersistError::KeyValueType {
                label: primary.clone(),
                property: name.clone(),
                type_name,
            }
            .into());
        }
        let before = stored.and_then(|key| key.key().get(at));
        key_values.push(match before {
            Some(before) if same_key_value(def.types().get(name), &converted, before) => {
                before.clone()
            }
            _ => stored_form(def.types(), name, converted, ("node", primary))?,
        });
    }
    let node_key = NodeKey::new(primary.clone(), key_values)?;

    // Secondary labels: every label but the primary.
    let secondary: Vec<String> = node
        .labels
        .iter()
        .filter(|label| *label != primary)
        .cloned()
        .collect();
    // The record stores only the non-key properties (the key is the key). A
    // deferred-typed property (Bytes/temporal) read and written back unchanged
    // arrives here as a `Value::Stored` carrier and converts straight back to
    // its original `ModelValue` (ADR-0038) — no base-record comparison needed,
    // and a genuine `SET p = '<string>'` correctly stores a string.
    let mut properties = BTreeMap::new();
    for (name, value) in &node.properties {
        if key_names.iter().any(|k| k == name) {
            continue;
        }
        let value = convert_value(value).map_err(about_property(name))?;
        properties.insert(name.clone(), value);
    }
    Ok((node_key, NodeRecord::new(secondary, properties)))
}

/// Existence and UNIQUE enforcement for one statement's upserts
/// (acetone-ryg). Existence is per record. UNIQUE checks two layers:
/// the *statement* claims (two upserts colliding on a value — neither
/// in the base yet) and the *stored* state, where nodes deleted or
/// upserted by this statement are skipped (their old records are
/// superseded). The stored probe is one lookup in a declared
/// single-property index over `(label, property)` when there is one. The
/// values claimed without one wait for [`Self::check_unindexed`], which
/// reads each of their labels once for the whole statement (ADR-0115).
/// Uniqueness is type-exact (`1` and `1.0` do not collide), and both ways
/// compare the value's own key encoding.
struct UniqueChecker<'a> {
    catalogue: &'a Catalogue,
    base: &'a Snapshot<'a>,
    written_keys: &'a HashSet<Vec<u8>>,
    deleted_keys: &'a HashSet<Vec<u8>>,
    governor: &'a Governor,
    /// What the statement has claimed so far, by label and property.
    claims: BTreeMap<String, BTreeMap<String, Claims>>,
}

/// The values one statement gives to one UNIQUE property.
#[derive(Default)]
struct Claims {
    /// The equality key of each, and the node given it.
    values: HashMap<Vec<u8>, EntityId>,
    /// Whether they are still to be compared with the stored nodes, there
    /// being no index to look them up in.
    unindexed: bool,
}

impl<'a> UniqueChecker<'a> {
    fn new(
        catalogue: &'a Catalogue,
        base: &'a Snapshot<'a>,
        written_keys: &'a HashSet<Vec<u8>>,
        deleted_keys: &'a HashSet<Vec<u8>>,
        governor: &'a Governor,
    ) -> Self {
        UniqueChecker {
            catalogue,
            base,
            written_keys,
            deleted_keys,
            governor,
            claims: BTreeMap::new(),
        }
    }

    fn check(
        &mut self,
        node: &NodeValue,
        key: &NodeKey,
        record: &NodeRecord,
    ) -> Result<(), PersistError> {
        let Some(def) = self.catalogue.label(key.label()) else {
            return Ok(());
        };
        for property in def.exists() {
            if node.properties.get(property).is_none_or(Value::is_null) {
                return Err(PersistError::MissingRequired {
                    label: key.label().to_string(),
                    key: format_key_tuple(key.key()),
                    property: property.clone(),
                });
            }
        }
        // Declared types are enforced here, before the workspace ref advances,
        // on the same footing as REQUIRE and UNIQUE (ADR-0066). This is what
        // makes the declaration something `store_source`'s seek guard may
        // rely on: it serves a raw string probe only when the declared type
        // rules out a deferred value, so an unenforced declaration would let a
        // seek UNDER-select — the rows that exist and match but are never
        // visited.
        //
        // Checked against the CONVERTED value, which is what will actually be
        // stored: an ADR-0038 carrier round-trips to its original typed value,
        // so an untouched `Bytes` property re-written by an unrelated `SET`
        // satisfies a `bytes` declaration rather than failing as the string it
        // renders as.
        for (property, declared) in def.types() {
            let Some(value) = node.properties.get(property) else {
                continue;
            };
            let stored = convert_value(value)?;
            if declared.matches(&stored) {
                // As in `check_rel_types`, for the key.
                if !def.key().contains(property) {
                    check_exact(def.types(), property, &stored, ("node", key.label()))?;
                }
                continue;
            }
            // `None` is Null, which conforms to every declaration.
            let Some(actual) = PropertyType::of(&stored) else {
                continue;
            };
            return Err(PersistError::WrongType {
                label: key.label().to_string(),
                key: format_key_tuple(key.key()),
                property: property.clone(),
                declared: declared.as_str(),
                actual: actual.as_str(),
            });
        }
        let wanted: Vec<(&str, &ModelValue)> = def
            .unique()
            .iter()
            .filter_map(|property| Some((property.as_str(), record.properties().get(property)?)))
            .filter(|(_, value)| **value != ModelValue::Null)
            .collect();
        if wanted.is_empty() {
            return Ok(());
        }
        for (property, value) in &wanted {
            // In-statement claims: a value only ever admits one claimant
            // per statement. One without an equality key is NaN, or a list
            // holding one: it collides with nothing, stored or not.
            let Some(encoded) = equality_key(value) else {
                continue;
            };
            self.governor.hold(key_bytes(&encoded))?;
            // Stored state: by index now, or with the rest of the label later.
            let colliding = self.indexed_collisions(key.label(), property, value)?;
            let claims = self
                .claims
                .entry(key.label().to_owned())
                .or_default()
                .entry((*property).to_owned())
                .or_default();
            claims.unindexed |= colliding.is_none();
            if claims.values.insert(encoded, node.id.clone()).is_some() {
                return Err(PersistError::UniqueViolation {
                    label: key.label().to_string(),
                    property: (*property).to_string(),
                });
            }
            // Skipping superseded and deleted records.
            for other in colliding.into_iter().flatten() {
                let other = other.encode()?;
                if self.deleted_keys.contains(&other) || self.written_keys.contains(&other) {
                    continue;
                }
                return Err(PersistError::UniqueViolation {
                    label: key.label().to_string(),
                    property: (*property).to_string(),
                });
            }
        }
        Ok(())
    }

    /// Probe a declared single-property index for stored nodes carrying a
    /// value equal to `value` — `None` when no such index exists, or `value` is
    /// a list, whose equals are too many to probe for (scan instead).
    /// The probe trusts the derived `idx/` map exactly as the query path
    /// does (Invariant #5: reproducible, fsck-verified).
    fn indexed_collisions(
        &self,
        label: &str,
        property: &str,
        value: &ModelValue,
    ) -> Result<Option<Vec<NodeKey>>, PersistError> {
        let Some((name, def)) = self.catalogue.index_on(label, property) else {
            return Ok(None);
        };
        if matches!(value, ModelValue::List(_)) {
            return Ok(None);
        }
        // UNCAPPED deliberately: this is constraint enforcement, not a
        // query optimisation. A capped walk could miss a colliding entry
        // and admit a duplicate, so uniqueness must see every match
        // however many there are (acetone-2ck.2).
        let mut colliding = Vec::new();
        for value in [Some(value.clone()), equal_number(value)]
            .into_iter()
            .flatten()
        {
            let prefix =
                acetone_model::graph_keys::index_value_prefix(label, def.properties(), &[value])?;
            match self.base.index_scan(name, &prefix)? {
                // Declared but missing index map: fall back to the scan.
                None => return Ok(None),
                Some(keys) => colliding.extend(keys),
            }
        }
        Ok(Some(colliding))
    }

    /// Compare the values claimed without an index with those stored: one
    /// scan of each label's nodes, however many the statement writes. An error
    /// comes with the node that took a value, if one did.
    fn check_unindexed(&self) -> Result<(), (Option<EntityId>, PersistError)> {
        fn unplaced(error: impl Into<PersistError>) -> (Option<EntityId>, PersistError) {
            (None, error.into())
        }
        for (label, properties) in &self.claims {
            let wanted: Vec<(&String, &HashMap<Vec<u8>, EntityId>)> = properties
                .iter()
                .filter(|(_, claims)| claims.unindexed)
                .map(|(property, claims)| (property, &claims.values))
                .collect();
            if wanted.is_empty() {
                continue;
            }
            for item in self.base.nodes_of_label(label).map_err(unplaced)? {
                self.governor.poll_clock().map_err(unplaced)?;
                let (other, record) = item.map_err(unplaced)?;
                for (property, values) in &wanted {
                    let Some(value) = record.properties().get(*property) else {
                        continue;
                    };
                    let Some(taker) = equality_key(value).and_then(|same| values.get(&same)) else {
                        continue;
                    };
                    let other = other.encode().map_err(unplaced)?;
                    if !self.deleted_keys.contains(&other) && !self.written_keys.contains(&other) {
                        let error = PersistError::UniqueViolation {
                            label: label.clone(),
                            property: (*property).clone(),
                        };
                        return Err((Some(taker.clone()), error));
                    }
                }
            }
        }
        Ok(())
    }
}

/// The exact identity of a relationship the query BOUND (acetone-z093.4):
/// a base edge's `id` IS its encoded forward key (`adapter::rel_entity_id`)
/// and carries the true discriminator, so `SET`/`DELETE` reuse it verbatim.
/// A created edge (overlay id, `OVERLAY_ID_TAG`) has no stored key yet and
/// is rebuilt from its endpoints. Recomputing a bound edge's key was the
/// o8r wrong-key hazard: `edge_key` defaults the discriminator to `Null`,
/// so item-wise edits on an `import --disc` edge deleted nothing and SET
/// minted a phantom edge at the `Null` key.
fn bound_edge_key(
    rel: &RelValue,
    entity_to_key: &HashMap<EntityId, NodeKey>,
) -> Result<EdgeKey, PersistError> {
    if rel.id.bytes().first() != Some(&crate::exec::write::OVERLAY_ID_TAG)
        && let Ok(key) = EdgeKey::decode_fwd(rel.id.bytes())
    {
        return Ok(key);
    }
    // Overlay ids (and, defensively, an undecodable id from the adapter's
    // Debug fallback) rebuild from the endpoints as before.
    edge_key(rel, entity_to_key)
}

/// Build an edge key from a relationship, resolving its endpoints to node
/// keys — a created node through `entity_to_key`, a base node by decoding
/// its storage-derived id. The discriminator defaults to null (parallel
/// edges need a schema discriminator; the create side is acetone-z093.5).
fn edge_key(
    rel: &RelValue,
    entity_to_key: &HashMap<EntityId, NodeKey>,
) -> Result<EdgeKey, PersistError> {
    let resolve = |id: &EntityId| -> Result<NodeKey, PersistError> {
        if let Some(key) = entity_to_key.get(id) {
            return Ok(key.clone());
        }
        Ok(NodeKey::decode(id.bytes())?)
    };
    let src = resolve(&rel.start)?;
    let dst = resolve(&rel.end)?;
    Ok(EdgeKey::new(
        src,
        rel.rel_type.clone(),
        dst,
        ModelValue::Null,
    )?)
}

/// The key for a CREATED relationship (acetone-z093.5): when the type
/// declares discriminator property `P`, the value of `P` in the property
/// map becomes the key's discriminator — two creates with different values
/// coexist as parallel edges; a declared discriminator absent from the map
/// is refused (explicit identity, the node-key rule). Undeclared types
/// keep the `Null` discriminator as always.
fn created_edge_key(
    rel: &RelValue,
    entity_to_key: &HashMap<EntityId, NodeKey>,
    catalogue: &Catalogue,
) -> Result<EdgeKey, Refusal> {
    let base = edge_key(rel, entity_to_key)?;
    let Some(name) = catalogue
        .rel_type(base.rtype())
        .and_then(|def| def.discriminator())
    else {
        return Ok(base);
    };
    // A null walks the same path as an absent property — the parameterised-ingest
    // case ($disc unset) must hit the explicit refusal, not silently mint the
    // ambiguous Null-keyed edge (PR #252 review major 3; NodeKey::new refuses
    // Null likewise).
    let Some(value) = rel.properties.get(name).filter(|value| !value.is_null()) else {
        return Err(about_property(name)(PersistError::Identity(format!(
            "relationship type {rtype:?} declares discriminator property \
             {name:?}: a created relationship must supply it (null counts as absent: \
             it must supply a non-null value)",
            rtype = base.rtype(),
        ))));
    };
    let types = catalogue
        .rel_type(base.rtype())
        .expect("a type with a discriminator is declared")
        .types();
    let disc = stored_form(
        types,
        name,
        convert_value(value).map_err(about_property(name))?,
        ("relationship", base.rtype()),
    )?;
    // The deferred types must not form identity, exactly as for node keys
    // (acetone-7vw; PR #252 review major 2): a Stored-carrier
    // discriminator would compare renderings while the key stays typed.
    // Relationship-flavoured wording — KeyValueType renders node text
    // (PR #252 re-review N1).
    if let Some(type_name) = deferred_type_name(&disc) {
        return Err(about_property(name)(PersistError::Identity(format!(
            "discriminator property {name:?} of relationship type {rtype:?} \
             has a {type_name} value, which cannot form relationship \
             identity: discriminators must be boolean, integer, float or \
             string",
            rtype = base.rtype(),
        ))));
    }
    Ok(EdgeKey::new(
        base.src().clone(),
        base.rtype().to_string(),
        base.dst().clone(),
        disc,
    )?)
}

/// Strip a declared discriminator property from a record map: the value
/// lives in the key (key-only storage, the node-key rule); the read side
/// re-exposes it (`adapter::rel_value`).
fn record_without_disc(
    mut properties: BTreeMap<String, ModelValue>,
    rtype: &str,
    catalogue: &Catalogue,
) -> BTreeMap<String, ModelValue> {
    if let Some(name) = catalogue
        .rel_type(rtype)
        .and_then(|def| def.discriminator())
    {
        properties.remove(name);
    }
    properties
}

fn convert_map(
    properties: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, ModelValue>, Refusal> {
    let mut out = BTreeMap::new();
    for (name, value) in properties {
        let value = convert_value(value).map_err(about_property(name))?;
        out.insert(name.clone(), value);
    }
    Ok(out)
}

/// The rendered type name of a deferred (non-identity-round-trippable)
/// model value — Bytes and the four temporals — or `None` for the types
/// that may form node keys. Lists and nulls are not key material either,
/// but [`NodeKey::new`] already rejects those with its own typed errors.
fn deferred_type_name(value: &ModelValue) -> Option<&'static str> {
    match value {
        ModelValue::Bytes(_) => Some("bytes"),
        ModelValue::Date(_) => Some("date"),
        ModelValue::Time(_) => Some("time"),
        ModelValue::DateTime(_) => Some("datetime"),
        ModelValue::Duration(_) => Some("duration"),
        ModelValue::Null
        | ModelValue::Bool(_)
        | ModelValue::Int(_)
        | ModelValue::Float(_)
        | ModelValue::String(_)
        | ModelValue::List(_) => None,
    }
}

/// Convert a runtime value to a storable model value. Maps, nodes,
/// relationships and paths are not storable property values, and neither is
/// anything nested past [`crate::exec::value::MAX_VALUE_DEPTH`]
/// (acetone-5xp): a runtime value can nest arbitrarily deep (e.g. a reduce
/// that wraps a list each step), so the walk carries a depth counter and
/// surfaces a clean error instead of recursing without bound. The model's
/// encoder remains the semantic authority for storable depth (it rejects
/// anything past its own, lower cap of 128); this guard only bounds the
/// recursion getting there.
pub(crate) fn convert_value(value: &Value) -> Result<ModelValue, PersistError> {
    convert_value_at(value, 0)
}

fn convert_value_at(value: &Value, depth: usize) -> Result<ModelValue, PersistError> {
    if depth >= crate::exec::value::MAX_VALUE_DEPTH {
        return Err(PersistError::Value("list nested past the depth limit"));
    }
    Ok(match value {
        Value::Null => ModelValue::Null,
        Value::Bool(b) => ModelValue::Bool(*b),
        Value::Int(n) => ModelValue::Int(*n),
        Value::Float(x) => ModelValue::Float(*x),
        Value::String(s) => ModelValue::String(s.clone()),
        // A read carrier round-trips to its original typed value (ADR-0038):
        // an untouched `Bytes`/temporal property is written back as itself, not
        // retyped to a string. This closes the loss for nodes and edges alike.
        Value::Stored(mv) => mv.clone(),
        Value::List(items) => ModelValue::List(
            items
                .iter()
                .map(|item| convert_value_at(item, depth + 1))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Value::Map(_) => return Err(PersistError::Value("map")),
        Value::Node(_) => return Err(PersistError::Value("node")),
        Value::Relationship(_) => return Err(PersistError::Value("relationship")),
        Value::Path(_) => return Err(PersistError::Value("path")),
    })
}

#[cfg(test)]
mod tests {

    proptest! {
        /// The bead's spec'd key-fidelity property (acetone-z093.4): for
        /// ANY stored edge key — any discriminator included — the
        /// RelValue the adapter would bind decodes back to exactly that
        /// key. Reuse, never recompute.
        #[test]
        fn bound_edge_key_reuses_the_exact_bound_identity(
            src_id in 0i64..1000,
            dst_id in 0i64..1000,
            rtype in "[A-Z]{1,12}",
            disc in prop_oneof![
                Just(acetone_model::Value::Null),
                (0i64..1000).prop_map(acetone_model::Value::Int),
                "[a-z0-9 ]{0,24}".prop_map(acetone_model::Value::String),
            ],
        ) {
            use acetone_model::graph_keys::{EdgeKey, NodeKey};
            let src = NodeKey::new("N", vec![acetone_model::Value::Int(src_id)]).unwrap();
            let dst = NodeKey::new("N", vec![acetone_model::Value::Int(dst_id)]).unwrap();
            let key = EdgeKey::new(src, rtype, dst, disc).unwrap();
            let rel = crate::exec::value::RelValue {
                id: crate::exec::value::EntityId::from_bytes(key.encode_fwd().unwrap()),
                rel_type: key.rtype().to_string(),
                start: crate::exec::value::EntityId::from_bytes(vec![0]),
                end: crate::exec::value::EntityId::from_bytes(vec![0]),
                properties: Default::default(),
            };
            let resolved = super::bound_edge_key(&rel, &Default::default()).unwrap();
            prop_assert_eq!(resolved, key);
        }
    }
    use super::*;
    use acetone_model::DateTime;
    use acetone_model::schema::{LabelDef, SchemaEntry};
    use std::collections::BTreeMap;

    fn node_key_and_record(
        node: &NodeValue,
        stored: Option<&NodeKey>,
        catalogue: &Catalogue,
    ) -> Result<(NodeKey, NodeRecord), PersistError> {
        super::node_key_and_record(node, stored, catalogue).map_err(|refusal| *refusal.error)
    }

    /// A catalogue with a single label `L` keyed on `id`.
    fn catalogue() -> Catalogue {
        let def =
            LabelDef::new(vec!["id".to_string()], BTreeMap::new(), [], []).expect("label def");
        crate::exec::catalogue_from_schema(vec![SchemaEntry::Label {
            name: "L".to_string(),
            def,
        }])
    }

    fn runtime(props: &[(&str, Value)]) -> NodeValue {
        NodeValue {
            id: EntityId::from_bytes(b"storage-id".to_vec()),
            labels: vec!["L".to_string()],
            properties: props
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
        }
    }

    #[test]
    fn write_back_preserves_unchanged_deferred_properties() {
        // ADR-0038 (supersedes ADR-0029/U2): the read adapter carries
        // Bytes/temporal as `Value::Stored`, so a read→modify→write cycle writes
        // the untouched ones straight back as their original type — no base-record
        // re-read. `name` is genuinely changed; `data` (Bytes) and `when`
        // (DateTime) arrive exactly as the adapter produced them.
        let data = ModelValue::Bytes(vec![0xAB, 0xCD, 0xEF]);
        let when = ModelValue::DateTime(DateTime {
            epoch_nanos: 1_600_000_000_000_000_000,
            offset_minutes: 60,
        });
        // The adapter carries deferred types as `Value::Stored` (not a string).
        assert!(matches!(
            crate::exec::adapter::convert_value(&data),
            Value::Stored(_)
        ));
        let node = runtime(&[
            ("id", Value::Int(1)),
            ("name", Value::String("new".into())), // changed
            ("data", crate::exec::adapter::convert_value(&data)), // read back unchanged
            ("when", crate::exec::adapter::convert_value(&when)), // read back unchanged
        ]);

        let (key, record) = node_key_and_record(&node, None, &catalogue()).expect("persist");
        assert_eq!(
            key,
            NodeKey::new("L", vec![ModelValue::Int(1)]).expect("key")
        );
        assert_eq!(
            record.properties().get("data"),
            Some(&data),
            "unchanged Bytes must keep its stored type, not become a hex string"
        );
        assert_eq!(
            record.properties().get("when"),
            Some(&when),
            "unchanged DateTime must keep its stored type, not become a debug string"
        );
        assert_eq!(
            record.properties().get("name"),
            Some(&ModelValue::String("new".into())),
            "a genuinely changed property is stored as written"
        );
    }

    #[test]
    fn write_back_of_a_changed_deferred_property_stores_the_new_value() {
        // Setting a deferred property to a genuine string value stores the
        // string, not the old typed value. A user `SET` yields a `Value::String`
        // (never a `Value::Stored`), so this also pins ADR-0038's fix of the
        // ADR-0029 false-positive: assigning a property its own rendered string
        // now correctly stores a string.
        let node = runtime(&[
            ("id", Value::Int(1)),
            ("data", Value::String("changed".into())),
        ]);
        let (_key, record) = node_key_and_record(&node, None, &catalogue()).expect("persist");
        assert_eq!(
            record.properties().get("data"),
            Some(&ModelValue::String("changed".into()))
        );
    }

    #[test]
    fn a_node_with_no_labels_gets_the_missing_colon_hint() {
        // A bare `(Topic {…})` parses `Topic` as a variable, so the node
        // reaches persist with zero labels: point at the missing colon.
        let node = NodeValue {
            id: EntityId::from_bytes(b"overlay".to_vec()),
            labels: vec![],
            properties: [("id".to_string(), Value::Int(1))].into_iter().collect(),
        };
        let err = node_key_and_record(&node, None, &catalogue()).expect_err("no identity");
        let msg = err.to_string();
        assert!(msg.contains("this node has no labels"), "{msg}");
        assert!(msg.contains("`(:Topic {…})`"), "{msg}");
        assert!(
            !msg.contains("[]"),
            "must not leak an empty label list: {msg}"
        );
    }

    #[test]
    fn a_labelled_node_with_no_keyed_label_names_the_labels_and_the_fix() {
        // `Ghost` is not in the catalogue (so declares no key): name the
        // labels via the escaped renderer and give the declare-label fix.
        let node = NodeValue {
            id: EntityId::from_bytes(b"overlay".to_vec()),
            labels: vec!["Ghost".to_string()],
            properties: [("id".to_string(), Value::Int(1))].into_iter().collect(),
        };
        let err = node_key_and_record(&node, None, &catalogue()).expect_err("no identity");
        let msg = err.to_string();
        assert!(
            msg.contains("none of the labels [\"Ghost\"] declares a key"),
            "{msg}"
        );
        assert!(
            msg.contains("acetone declare-label \"Ghost\" --key <property>"),
            "{msg}"
        );
    }

    #[test]
    fn a_created_node_has_no_base_and_converts_directly() {
        let node = runtime(&[("id", Value::Int(1)), ("name", Value::String("x".into()))]);
        let (_key, record) = node_key_and_record(&node, None, &catalogue()).expect("persist");
        assert_eq!(
            record.properties().get("name"),
            Some(&ModelValue::String("x".into()))
        );
    }

    #[test]
    fn deferred_typed_key_values_are_rejected_with_a_typed_error() {
        // acetone-7vw: Bytes and temporal values must not form node identity —
        // their query semantics are string renderings (ADR-0038 carriers), so
        // identity comparison and persisted identity would disagree.
        let cases: Vec<(ModelValue, &str)> = vec![
            (ModelValue::Bytes(vec![0xAB, 0xCD]), "bytes"),
            (ModelValue::Date(Date { days: 20_000 }), "date"),
            (ModelValue::Time(Time { nanos: 1 }), "time"),
            (
                ModelValue::DateTime(DateTime {
                    epoch_nanos: 1_600_000_000_000_000_000,
                    offset_minutes: 60,
                }),
                "datetime",
            ),
            (
                ModelValue::Duration(Duration {
                    months: 1,
                    days: 2,
                    nanos: 3,
                }),
                "duration",
            ),
        ];
        for (value, expected_type) in cases {
            let node = runtime(&[("id", crate::exec::adapter::convert_value(&value))]);
            let err = node_key_and_record(&node, None, &catalogue())
                .expect_err("a deferred-typed key value must be rejected");
            match &err {
                PersistError::KeyValueType {
                    label,
                    property,
                    type_name,
                } => {
                    assert_eq!(label, "L");
                    assert_eq!(property, "id");
                    assert_eq!(*type_name, expected_type);
                }
                other => panic!("expected KeyValueType for {expected_type}, got {other:?}"),
            }
            assert!(
                err.to_string().contains(expected_type),
                "message must name the type: {err}"
            );
        }
    }

    #[test]
    fn deferred_types_stay_storable_as_non_key_properties() {
        // The guard is key-position only: the ADR-0038 carrier round-trip for
        // ordinary properties is untouched.
        let when = ModelValue::DateTime(DateTime {
            epoch_nanos: 1,
            offset_minutes: 0,
        });
        let node = runtime(&[
            ("id", Value::Int(1)),
            ("when", crate::exec::adapter::convert_value(&when)),
        ]);
        let (_key, record) = node_key_and_record(&node, None, &catalogue()).expect("persist");
        assert_eq!(record.properties().get("when"), Some(&when));
    }

    // --- key-type guard properties (acetone-7vw) ---------------------------

    use acetone_model::{Date, Duration, Time};
    use proptest::prelude::*;

    /// Key values every shipped surface can produce: the identity-
    /// round-trippable scalars (spec §2 key material).
    fn round_trippable_key_value() -> impl Strategy<Value = ModelValue> {
        prop_oneof![
            any::<bool>().prop_map(ModelValue::Bool),
            any::<i64>().prop_map(ModelValue::Int),
            any::<f64>().prop_map(|x| ModelValue::Float(if x.is_nan() { 0.5 } else { x })),
            ".{1,12}".prop_map(ModelValue::String),
        ]
    }

    /// The deferred types: valid stored values, but not key material.
    fn deferred_key_value() -> impl Strategy<Value = ModelValue> {
        prop_oneof![
            proptest::collection::vec(any::<u8>(), 0..8).prop_map(ModelValue::Bytes),
            any::<i64>().prop_map(|d| ModelValue::Date(Date { days: d })),
            (0..86_400_000_000_000u64).prop_map(|n| ModelValue::Time(Time { nanos: n })),
            (any::<i64>(), -1080i16..=1080).prop_map(|(n, o)| {
                ModelValue::DateTime(DateTime {
                    epoch_nanos: n,
                    offset_minutes: o,
                })
            }),
            (any::<i64>(), any::<i64>(), any::<i64>()).prop_map(|(m, d, n)| {
                ModelValue::Duration(Duration {
                    months: m,
                    days: d,
                    nanos: n,
                })
            }),
        ]
    }

    proptest! {
        /// Every round-trippable key value persists, and the derived key is
        /// exactly the declared value — identity survives the runtime trip.
        #[test]
        fn round_trippable_key_values_persist_with_identity_intact(
            v in round_trippable_key_value()
        ) {
            let node = runtime(&[("id", crate::exec::adapter::convert_value(&v))]);
            let (key, _record) = node_key_and_record(&node, None, &catalogue())
                .map_err(|e| TestCaseError::fail(format!("must persist: {e}")))?;
            let expected = NodeKey::new("L", vec![v.clone()])
                .map_err(|e| TestCaseError::fail(format!("valid key: {e}")))?;
            prop_assert_eq!(&key, &expected);
            // And the storage encoding round-trips the same identity.
            let bytes = key.encode()
                .map_err(|e| TestCaseError::fail(format!("encodable: {e}")))?;
            prop_assert_eq!(NodeKey::decode(&bytes).expect("decodable"), expected);
        }

        /// Every deferred-typed key value is rejected with the typed error —
        /// never persisted, never a panic, never a silently retyped key.
        #[test]
        fn deferred_typed_key_values_always_error_cleanly(v in deferred_key_value()) {
            let node = runtime(&[("id", crate::exec::adapter::convert_value(&v))]);
            let result = node_key_and_record(&node, None, &catalogue());
            prop_assert!(
                matches!(result, Err(PersistError::KeyValueType { .. })),
                "expected KeyValueType for {:?}, got {:?}", v, result
            );
        }
    }

    #[test]
    fn an_over_deep_runtime_list_fails_persist_with_a_clean_error() {
        // acetone-5xp: a runtime value can nest arbitrarily deep (a reduce
        // wrapping a list each step), so the write-path conversion carries a
        // depth counter and surfaces a typed error instead of recursing the
        // stack away. A modestly nested list still persists untouched.
        let shallow = Value::List(vec![Value::List(vec![Value::Int(1)])]);
        assert!(convert_value(&shallow).is_ok());

        let mut deep = Value::Int(1);
        for _ in 0..50_000 {
            deep = Value::List(vec![deep]);
        }
        let err = convert_value(&deep).expect_err("an over-deep value must not persist");
        assert!(
            err.to_string().contains("depth limit"),
            "unexpected error: {err}"
        );
        // Tear the fixture down iteratively so its drop glue cannot recurse
        // off the stack either.
        let mut stack = vec![deep];
        while let Some(value) = stack.pop() {
            if let Value::List(items) = value {
                stack.extend(items);
            }
        }
    }
}

#[cfg(test)]
mod time_limit_tests {
    use super::*;
    use crate::exec::catalogue_from_schema;
    use acetone_graph::repo::{InitOptions, Repository};
    use acetone_model::schema::{LabelDef, SchemaEntry};

    /// Working out what to save is held to the time limit by itself, not only
    /// by the checks before and after it.
    #[test]
    fn persisting_stops_when_time_runs_out() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo =
            Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
        let schema = [SchemaEntry::Label {
            name: "N".into(),
            def: LabelDef::new(vec!["id".into()], BTreeMap::new(), [], []).expect("label"),
        }];
        let changes = WriteChanges {
            upserted_nodes: vec![NodeValue {
                id: EntityId::from_bytes([crate::exec::write::OVERLAY_ID_TAG, 1]),
                labels: vec!["N".into()],
                properties: BTreeMap::from([("id".to_owned(), Value::Int(1))]),
            }],
            deleted_nodes: Vec::new(),
            created_rels: Vec::new(),
            modified_rels: Vec::new(),
            deleted_rels: Vec::new(),
            named_node_properties: HashMap::new(),
            named_rel_properties: HashMap::new(),
            created_as: HashMap::new(),
            written_at: Default::default(),
        };
        let catalogue = catalogue_from_schema(schema.to_vec());
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        for (clock, in_time) in [
            (std::time::Duration::ZERO, false),
            (std::time::Duration::MAX, true),
        ] {
            let mut txn = repo.begin_write().expect("begin");
            let governor = Governor::new(QueryLimits::default().with_wall_clock(Some(clock)));
            let result =
                persist_changes_within(&changes, &mut txn, &catalogue, &snapshot, &governor);
            assert_eq!(result.is_ok(), in_time, "{result:?}");
            let refused = result.err().map(|refused| *refused.error);
            assert!(in_time || matches!(refused, Some(PersistError::Limit(_))));
        }
    }
}

#[cfg(test)]
mod held_bytes_tests {
    use super::*;
    use crate::exec::catalogue_from_schema;
    use acetone_graph::repo::{InitOptions, Repository};
    use acetone_model::schema::{LabelDef, RelTypeDef, SchemaEntry};

    const LONG: usize = 160_000;

    fn node(id: &str, properties: &[(&str, &str)]) -> (NodeKey, NodeValue) {
        let key = NodeKey::new("N", vec![ModelValue::String(id.into())]).expect("key");
        let value = NodeValue {
            id: EntityId::from_bytes(key.encode().expect("encode")),
            labels: vec!["N".into()],
            properties: [("id", id)]
                .iter()
                .chain(properties)
                .map(|(name, text)| ((*name).to_owned(), Value::String((*text).to_owned())))
                .collect(),
        };
        (key, value)
    }

    /// The bytes counted at the end of working out the save of `changes`,
    /// over a graph that holds node `stored`, with that text, and node `long`,
    /// whose key is that long, with a relationship from it to `stored`.
    fn held_after(indexes: &[&[&str]], change: impl FnOnce(&mut WriteChanges)) -> u64 {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo =
            Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
        let mut schema = vec![
            SchemaEntry::Label {
                name: "N".into(),
                def: LabelDef::new(vec!["id".into()], BTreeMap::new(), [], []).expect("label"),
            },
            SchemaEntry::RelType {
                name: "R".into(),
                def: RelTypeDef::new(None, BTreeMap::new(), []).expect("type"),
            },
        ];
        for (i, properties) in indexes.iter().enumerate() {
            let properties = properties.iter().map(|p| (*p).to_owned()).collect();
            schema.push(SchemaEntry::Index {
                name: format!("i{i}"),
                def: IndexDef::new("N", properties).expect("index"),
            });
        }
        let mut txn = repo.begin_write().expect("begin");
        for entry in &schema {
            txn.put_schema(entry).expect("schema");
        }
        let text = |c: &str| ModelValue::String(c.repeat(LONG));
        let stored = NodeRecord::new(vec![], BTreeMap::from([("text".to_owned(), text("x"))]));
        txn.put_node(&node("stored", &[]).0, &stored).expect("put");
        let long = NodeRecord::new(vec![], BTreeMap::new());
        txn.put_node(&node(&"k".repeat(LONG), &[]).0, &long)
            .expect("put");
        txn.put_edge(&edge(), &EdgeRecord::new(BTreeMap::new()))
            .expect("put");
        txn.save().expect("save");

        let mut changes = WriteChanges {
            upserted_nodes: Vec::new(),
            deleted_nodes: Vec::new(),
            created_rels: Vec::new(),
            modified_rels: Vec::new(),
            deleted_rels: Vec::new(),
            named_node_properties: HashMap::new(),
            named_rel_properties: HashMap::new(),
            created_as: HashMap::new(),
            written_at: Default::default(),
        };
        change(&mut changes);
        let catalogue = catalogue_from_schema(schema);
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let governor = Governor::new(QueryLimits::unbounded());
        let mut txn = repo.begin_write().expect("begin");
        persist_changes_within(&changes, &mut txn, &catalogue, &snapshot, &governor)
            .expect("persist");
        txn.save().expect("save");
        governor.held()
    }

    /// Whether `held` is that many copies of the long text in records and in
    /// encoded keys and entries, which take nine bytes for eight.
    #[track_caller]
    fn assert_copies(held: u64, records: u64, encoded: u64) {
        let expected = LONG as u64 * records + LONG as u64 * 9 / 8 * encoded;
        assert!(
            held.abs_diff(expected) < 5_000,
            "{held} held, {expected} expected"
        );
    }

    fn edge() -> EdgeKey {
        let (long, _) = node(&"k".repeat(LONG), &[]);
        EdgeKey::new(long, "R", node("stored", &[]).0, ModelValue::Null).expect("edge")
    }

    #[test]
    fn index_entries_are_counted_as_the_save_holds_them() {
        let long = "y".repeat(LONG);
        let same = "x".repeat(LONG);
        let one: &[&[&str]] = &[&["text"]];
        let two: &[&[&str]] = &[&["text"], &["text", "id"]];
        let upsert = |indexes: &[&[&str]], id: &str, properties: &[(&str, &str)]| {
            let (_, mut value) = node(id, properties);
            if id == "new" {
                value.id = EntityId::from_bytes([crate::exec::write::OVERLAY_ID_TAG, 1]);
            }
            held_after(indexes, |changes| changes.upserted_nodes.push(value))
        };
        // Without an index on it, only the record.
        assert_copies(upsert(&[], "new", &[("text", &long)]), 1, 0);
        // An index the node gives no entry to: the record is gone by then.
        assert_copies(upsert(&[&["other"]], "new", &[("text", &long)]), 0, 0);
        // An entry added is held once, and three times more while its index is
        // written, which happens to one index at a time.
        assert_copies(upsert(one, "new", &[("text", &long)]), 0, 4);
        assert_copies(upsert(two, "new", &[("text", &long)]), 0, 5);
        // One removed is held, and read back.
        assert_copies(upsert(one, "stored", &[]), 0, 2);
        assert_copies(upsert(two, "stored", &[]), 0, 3);
        assert_copies(upsert(one, "stored", &[("text", &long)]), 0, 6);
        // One that stays as it is is not held.
        assert_copies(upsert(one, "stored", &[("text", &same), ("a", "b")]), 0, 0);
        // A node deleted takes its entries with it.
        let deleted = |indexes| {
            held_after(indexes, |changes| {
                changes.deleted_rels.push(rel());
                changes.deleted_nodes.push(node("stored", &[]).1.id);
            })
        };
        assert_copies(deleted(one) - deleted(&[]), 0, 2);
    }

    fn rel() -> RelValue {
        RelValue {
            id: EntityId::from_bytes(edge().encode_fwd().expect("encode")),
            rel_type: "R".into(),
            start: node(&"k".repeat(LONG), &[]).1.id,
            end: node("stored", &[]).1.id,
            properties: BTreeMap::new(),
        }
    }

    #[test]
    fn long_keys_are_counted_for_each_copy_kept() {
        // Changed: both staged puts, and three copies while saving.
        assert_copies(held_after(&[], |c| c.modified_rels.push(rel())), 0, 5);
        // Deleted: both staged deletes and the set of deleted keys.
        assert_copies(held_after(&[], |c| c.deleted_rels.push(rel())), 0, 3);
        // A deleted node adds its staged delete and its own set.
        let both = held_after(&[], |c| {
            c.deleted_rels.push(rel());
            c.deleted_nodes.push(rel().start);
        });
        assert_copies(both, 0, 5);
    }

    /// A list too deep for an index entry, which nests it one level further.
    fn deep() -> ModelValue {
        (0..acetone_model::keys::MAX_DEPTH).fold(ModelValue::List(Vec::new()), |v, _| {
            ModelValue::List(vec![v])
        })
    }

    /// Earlier versions stored such a value and left its node out of the
    /// index. Counting the entries must not stop the write that corrects it.
    #[test]
    fn a_stored_value_no_index_entry_can_hold_can_be_corrected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo =
            Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
        let label = SchemaEntry::Label {
            name: "N".into(),
            def: LabelDef::new(vec!["id".into()], BTreeMap::new(), [], []).expect("label"),
        };
        let mut txn = repo.begin_write().expect("begin");
        txn.put_schema(&label).expect("schema");
        let (key, corrected) = node("a", &[("text", "short")]);
        let stored = NodeRecord::new(vec![], BTreeMap::from([("text".to_owned(), deep())]));
        txn.put_node(&key, &stored).expect("put");
        txn.save().expect("save");

        // The repository would refuse to declare this index over that value.
        let index = SchemaEntry::Index {
            name: "by_text".into(),
            def: IndexDef::new("N", vec!["text".into()]).expect("index"),
        };
        let catalogue = catalogue_from_schema(vec![label, index]);
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let mut entries = IndexEntries::new(&catalogue);
        let (_, record) = node_key_and_record(&corrected, None, &catalogue).expect("record");
        entries
            .add(&snapshot, &key, Some(&record))
            .expect("corrected");
        entries.add(&snapshot, &key, None).expect("deleted");
        let error = entries.add(&snapshot, &key, Some(&stored));
        assert!(
            matches!(
                error,
                Err(PersistError::Graph(GraphError::Unindexable { .. }))
            ),
            "{error:?}"
        );
    }

    /// Nodes with values for a UNIQUE property that has no index are checked
    /// against the stored ones together, in one scan of their label
    /// (acetone-7qw.15): a value that is taken is not found out before that.
    #[test]
    fn unindexed_unique_values_are_checked_in_one_scan() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo =
            Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
        let unique = LabelDef::new(vec!["id".into()], BTreeMap::new(), [], ["text".into()]);
        let label = SchemaEntry::Label {
            name: "N".into(),
            def: unique.expect("label"),
        };
        let mut txn = repo.begin_write().expect("begin");
        txn.put_schema(&label).expect("schema");
        for id in ["a", "b"] {
            let (key, node) = node(id, &[("text", id)]);
            let catalogue = catalogue_from_schema(vec![label.clone()]);
            let (_, record) = node_key_and_record(&node, None, &catalogue).expect("record");
            txn.put_node(&key, &record).expect("put");
        }
        // UNIQUE is about the nodes of one label, so this is no collision.
        let other = NodeKey::new("O", vec![ModelValue::Int(1)]).expect("key");
        let new = BTreeMap::from([("text".to_owned(), ModelValue::String("new".into()))]);
        txn.put_node(&other, &NodeRecord::new(vec![], new))
            .expect("put");
        txn.save().expect("save");

        let catalogue = catalogue_from_schema(vec![label]);
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        // `b`'s value is free only if the statement writes or deletes `b` too.
        let (free, taken) = (("c", "new"), ("d", "b"));
        for (writes, frees_b, accepted) in [
            (vec![free], false, true),
            (vec![free, taken], false, false),
            (vec![free, taken], true, true),
        ] {
            let nodes: Vec<_> = writes
                .iter()
                .map(|(id, text)| node(id, &[("text", *text)]))
                .collect();
            let written = nodes.iter().map(|(key, _)| key.encode().expect("key"));
            let written: HashSet<Vec<u8>> = written.collect();
            let b = node("b", &[]).0.encode().expect("key");
            for b_is_written in [true, false] {
                let (mut written, mut deleted) = (written.clone(), HashSet::new());
                if frees_b {
                    let to = if b_is_written {
                        &mut written
                    } else {
                        &mut deleted
                    };
                    to.insert(b.clone());
                }
                let governor = Governor::new(QueryLimits::unbounded());
                let mut checker =
                    UniqueChecker::new(&catalogue, &snapshot, &written, &deleted, &governor);
                for (key, node) in &nodes {
                    let (_, record) = node_key_and_record(node, None, &catalogue).expect("record");
                    checker
                        .check(node, key, &record)
                        .expect("nothing stored is read yet");
                }
                let result = checker.check_unindexed();
                assert_eq!(result.is_ok(), accepted, "{writes:?} {frees_b}: {result:?}");
            }
        }
    }
}
