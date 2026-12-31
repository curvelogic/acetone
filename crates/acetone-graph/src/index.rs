//! Declared property index maintenance (spec §3.3, Invariant #5).
//!
//! The `idx/<name>` maps are **derived** from `nodes`: they MUST be consistent
//! with `nodes` in every committed manifest and MUST be reproducible by
//! `reindex` to identical roots. Both the transactional maintenance in the
//! write path and the from-scratch rebuild go through the single
//! [`index_entry_key`] function, so they cannot diverge — and because the
//! prolly root is a pure function of the final key set (Invariant #1),
//! incremental maintenance and a full rebuild yield identical roots whenever
//! the index is consistent. `fsck` uses the same function to check that.
//!
//! Indexes are **null-blind and NaN-blind**: a node whose indexed property is
//! absent, null, or NaN (which a key cannot hold, ADR-0004) contributes no entry.
//! This loses nothing for the predicates an index serves — openCypher equality
//! and range comparisons are never true for null or NaN. Any other value a key
//! cannot hold (a list nested almost as deep as a record allows, since the
//! entry nests it once more) is an error: leaving the node out would make the
//! index answer wrongly.
//!
//! Incremental maintenance only revisits the nodes a transaction touched, so it
//! assumes a label's declared key tuple is stable across the index's lifetime
//! (redeclaring a key changes identity, an unsupported mutation). Should it ever
//! drift, `fsck` recomputes with the current schema and flags the divergence,
//! and `reindex` repairs it.

use std::collections::{BTreeMap, BTreeSet};

use acetone_model::Value;
use acetone_model::graph_keys::{GraphKeyError, IndexEntry, NodeKey};
use acetone_model::keys::KeyEncodeError;
use acetone_model::manifest::{Manifest, MapRoot};
use acetone_model::records::NodeRecord;
use acetone_model::schema::{IndexDef, SchemaEntry};
use acetone_prolly::{BatchOp, ChunkParams};
use acetone_store::ChunkStore;

use crate::error::GraphError;

/// A label → its declared key-property tuple. Used to source an indexed value
/// that happens to be a key property (which lives in the node key, not the
/// record, since records exclude key properties — Invariant #3).
pub type LabelKeys = BTreeMap<String, Vec<String>>;

/// The declared indexes and label key tuples of a schema-entry set.
pub(crate) fn schema_index_info(entries: &[SchemaEntry]) -> (Vec<(String, IndexDef)>, LabelKeys) {
    let mut indexes = Vec::new();
    let mut label_keys = LabelKeys::new();
    for entry in entries {
        match entry {
            SchemaEntry::Index { name, def } => indexes.push((name.clone(), def.clone())),
            SchemaEntry::Label { name, def } => {
                label_keys.insert(name.clone(), def.key().to_vec());
            }
            SchemaEntry::RelType { .. } => {}
        }
    }
    (indexes, label_keys)
}

/// The `idx/<name>` map key a node contributes for one index in a given state,
/// or `None` when it contributes nothing (absent node, does not bear the
/// indexed label, property absent, or a null/NaN value). A value that no key can
/// hold is [`GraphError::Unindexable`].
pub(crate) fn index_entry_key(
    node_key: &NodeKey,
    record: Option<&NodeRecord>,
    def: &IndexDef,
    label_keys: &LabelKeys,
) -> Result<Option<Vec<u8>>, GraphError> {
    let Some(record) = record else {
        return Ok(None);
    };
    // Does the node bear the indexed label (as primary or secondary)?
    let bears = node_key.label() == def.label()
        || record.secondary_labels().iter().any(|l| l == def.label());
    if !bears {
        return Ok(None);
    }
    // Gather every indexed property's value, in declaration order: a key
    // property lives in the node key (by position in the node's *primary* label
    // key tuple); everything else in the record. **Composite null-blind**: if
    // any component is absent or null, the node contributes no entry (an
    // equality that pins all components is never true when one is null).
    let mut values = Vec::with_capacity(def.properties().len());
    for property in def.properties() {
        let value = match label_keys
            .get(node_key.label())
            .and_then(|keys| keys.iter().position(|k| k == property))
        {
            Some(pos) => node_key.key().get(pos).cloned(),
            None => record.properties().get(property).cloned(),
        };
        match value {
            None | Some(Value::Null) => return Ok(None),
            Some(value) => values.push(value),
        }
    }
    let entry = IndexEntry::new(
        def.label(),
        def.properties().to_vec(),
        values,
        node_key.clone(),
    )
    .expect("index label and properties are non-empty (validated at declaration)");
    match entry.encode() {
        Ok(bytes) => Ok(Some(bytes)),
        // NaN-blind: NaN anywhere in the value — top-level or nested in a list —
        // is unencodable (ADR-0004) and intentionally skipped (NaN comparisons
        // are never true in openCypher).
        Err(GraphKeyError::Encode(KeyEncodeError::NanNotPermitted)) => Ok(None),
        Err(source) => Err(GraphError::Unindexable {
            node: acetone_model::display::format_node_key(node_key),
            properties: def.properties().to_vec(),
            source,
        }),
    }
}

/// What one node's change does to one index: both `None` when its entry stays
/// as it is.
#[derive(Debug, Default)]
pub struct EntryChange {
    /// The key of the entry it loses.
    pub removed: Option<Vec<u8>>,
    /// The key of the entry it gains.
    pub added: Option<Vec<u8>>,
}

/// The change to one index when a node's record goes from `before` to `after`.
/// The save writes it, and a query's memory limit counts it (ADR-0087).
pub fn changed_entries(
    node_key: &NodeKey,
    before: Option<&NodeRecord>,
    after: Option<&NodeRecord>,
    def: &IndexDef,
    label_keys: &LabelKeys,
) -> Result<EntryChange, GraphError> {
    // A stored value no key can hold has no entry to delete. Failing on it
    // would block the write that corrects it.
    let removed = index_entry_key(node_key, before, def, label_keys).unwrap_or(None);
    let added = index_entry_key(node_key, after, def, label_keys)?;
    Ok(if removed == added {
        EntryChange::default()
    } else {
        EntryChange { removed, added }
    })
}

/// A node record read from a map root by its encoded key.
fn record_at<S: ChunkStore>(
    store: &S,
    params: ChunkParams,
    nodes: &MapRoot,
    encoded_key: &[u8],
) -> Result<Option<NodeRecord>, GraphError> {
    let root = nodes.to_root(params)?;
    match acetone_prolly::get(store, &root, encoded_key)? {
        None => Ok(None),
        Some(bytes) => Ok(Some(NodeRecord::decode(&bytes)?)),
    }
}

/// Whether the index of this name already has an entry with this key. A new one
/// over the size limit is refused (ADR-0137).
pub(crate) type HasEntry<'a> = &'a dyn Fn(&str, &[u8]) -> Result<bool, GraphError>;

/// Refuse an entry over the size limit, unless it is there already.
fn check_size(
    name: &str,
    def: &IndexDef,
    label_keys: &LabelKeys,
    node: &NodeKey,
    entry: &[u8],
    stored: HasEntry<'_>,
) -> Result<(), GraphError> {
    match crate::sizes::large_index_entry(name, def, node, label_keys, entry)? {
        Some(refusal) if !stored(name, entry)? => Err(refusal.into()),
        _ => Ok(()),
    }
}

/// Build one index map from scratch over every node in `nodes` (used for a
/// newly-declared index and by `reindex`). With `stored`, an entry over the size
/// limit is refused.
pub(crate) fn build_full<S: ChunkStore>(
    store: &S,
    params: ChunkParams,
    nodes: &MapRoot,
    (name, def): (&str, &IndexDef),
    label_keys: &LabelKeys,
    stored: Option<HasEntry<'_>>,
) -> Result<MapRoot, GraphError> {
    let root = nodes.to_root(params)?;
    let mut ops = Vec::new();
    for item in acetone_prolly::scan(store, &root, ..)? {
        let (key, value) = item?;
        let node_key = NodeKey::decode(&key)?;
        let record = NodeRecord::decode(&value)?;
        if let Some(entry) = index_entry_key(&node_key, Some(&record), def, label_keys)? {
            if let Some(stored) = stored {
                check_size(name, def, label_keys, &node_key, &entry, stored)?;
            }
            ops.push(BatchOp::Put(entry, Vec::new()));
        }
    }
    let empty = acetone_prolly::empty(store, params)?;
    Ok(MapRoot::from_root(&acetone_prolly::apply_batch(
        store, &empty, ops,
    )?))
}

/// `manifest` with every derived map rebuilt from its source: each declared
/// index and the map of secondary labels from `nodes`, and `edges_rev` from
/// `edges_fwd` (Invariant #5). So is the list of mistyped labels, from `nodes`
/// and `schema`. The incoming derived data is not read.
pub(crate) fn rebuild_derived<S: ChunkStore>(
    store: &S,
    manifest: Manifest,
) -> Result<Manifest, GraphError> {
    let params = manifest.chunk_params;
    let entries = crate::merge::schema_entries(store, &manifest.schema.to_root(params)?)?;
    let edges_rev =
        crate::merge::rebuild_reverse(store, &manifest.edges_fwd.to_root(params)?, params)?;
    let rebuilt = Manifest {
        indexes: rebuild_all(store, &manifest, &entries, None)?,
        edges_rev: MapRoot::from_root(&edges_rev),
        secondary_labels: crate::secondary::rebuild(store, params, &manifest.nodes, None)?,
        ..manifest
    };
    crate::mistyped::judged(store, rebuilt, None)
}

/// Rebuild every declared index map for `manifest` from its `nodes` map.
/// Deterministic and history-independent, so it reproduces exactly the roots
/// incremental maintenance would (Invariant #5). `stored` is as in
/// [`build_full`].
pub(crate) fn rebuild_all<S: ChunkStore>(
    store: &S,
    manifest: &Manifest,
    entries: &[SchemaEntry],
    stored: Option<HasEntry<'_>>,
) -> Result<BTreeMap<String, MapRoot>, GraphError> {
    let (index_defs, label_keys) = schema_index_info(entries);
    let params = manifest.chunk_params;
    let mut out = BTreeMap::new();
    for (name, def) in index_defs {
        let nodes = &manifest.nodes;
        let root = build_full(store, params, nodes, (&name, &def), &label_keys, stored)?;
        out.insert(name, root);
    }
    Ok(out)
}

/// Compute the new index map roots after a transaction's node changes.
///
/// `touched` are the encoded node keys written this transaction; `base_nodes`
/// is the pre-transaction `nodes` root and `new_nodes` the post-transaction
/// one. An index already present in `base_indexes` is updated by delta over the
/// touched keys; an index newly declared this transaction (no base root) is
/// built in full from `new_nodes`. An entry over the size limit is refused
/// unless it is `stored` already.
#[allow(clippy::too_many_arguments)]
pub(crate) fn maintain<S: ChunkStore>(
    store: &S,
    params: ChunkParams,
    base_nodes: &MapRoot,
    new_nodes: &MapRoot,
    touched: &[Vec<u8>],
    base_indexes: &BTreeMap<String, MapRoot>,
    index_defs: &[(String, IndexDef)],
    label_keys: &LabelKeys,
    stored: HasEntry<'_>,
) -> Result<BTreeMap<String, MapRoot>, GraphError> {
    // One pass over the touched nodes, reading each one's records once and
    // keeping only the entries they give: the records together can be far
    // larger, and a query's memory limit counts the entries (ADR-0087).
    let mut ops: Vec<Vec<BatchOp>> = index_defs.iter().map(|_| Vec::new()).collect();
    if index_defs
        .iter()
        .any(|(name, _)| base_indexes.contains_key(name))
    {
        let keys: BTreeSet<&[u8]> = touched.iter().map(Vec::as_slice).collect();
        for encoded in keys {
            let node_key = NodeKey::decode(encoded)?;
            let before = record_at(store, params, base_nodes, encoded)?;
            let after = record_at(store, params, new_nodes, encoded)?;
            for ((name, def), ops) in index_defs.iter().zip(&mut ops) {
                if !base_indexes.contains_key(name) {
                    continue;
                }
                let change =
                    changed_entries(&node_key, before.as_ref(), after.as_ref(), def, label_keys)?;
                if let Some(added) = &change.added {
                    check_size(name, def, label_keys, &node_key, added, stored)?;
                }
                ops.extend(change.removed.map(BatchOp::Delete));
                ops.extend(change.added.map(|key| BatchOp::Put(key, Vec::new())));
            }
        }
    }

    let mut out = BTreeMap::new();
    for ((name, def), ops) in index_defs.iter().zip(ops) {
        let root = match base_indexes.get(name) {
            Some(base_root) if ops.is_empty() => *base_root,
            Some(base_root) => MapRoot::from_root(&acetone_prolly::apply_batch(
                store,
                &base_root.to_root(params)?,
                ops,
            )?),
            None => build_full(
                store,
                params,
                new_nodes,
                (name, def),
                label_keys,
                Some(stored),
            )?,
        };
        out.insert(name.clone(), root);
    }
    Ok(out)
}
