//! Which nodes bear a label as a secondary one (ADR-0139): the
//! `secondary_labels` map, kept so that a match on a label need not pass over
//! every node.
//!
//! The map is **derived** from `nodes` (Invariant #5). It has one key-only entry
//! for each secondary label in each node's record, whatever that label is: also
//! one that no schema declares, and one that is the node's primary label too.
//! What a save adds and removes and what [`rebuild`] finds go through the same
//! [`entries`].
//!
//! A version-1 manifest has no such map ([`LabelMap::Unrecorded`]). Its readers
//! pass over the nodes, and the first write to such a graph makes the map.

use std::collections::BTreeMap;

use acetone_model::graph_keys::label_entry_prefix;
use acetone_model::manifest::{LabelMap, Manifest, MapRoot};
use acetone_model::records::NodeRecord;
use acetone_prolly::{BatchOp, ChunkParams, Cursor, Root};
use acetone_store::ChunkStore;

use crate::error::GraphError;

/// The key of the entry that says that the node stored under `node` bears
/// `label`.
pub(crate) fn entry_key(label: &str, node: &[u8]) -> Vec<u8> {
    let mut key = label_entry_prefix(label);
    key.extend_from_slice(node);
    key
}

/// The keys of the entries of one node, from its encoded key and record.
pub(crate) fn entries(
    node: &[u8],
    record: &[u8],
) -> Result<impl Iterator<Item = Vec<u8>>, GraphError> {
    let labels = NodeRecord::decode_secondary_labels(record)?;
    Ok(labels.into_iter().map(move |label| entry_key(&label, node)))
}

/// The map at `root`, which is not stored if it is empty.
pub(crate) fn of_root<S: ChunkStore>(store: &S, root: &Root) -> Result<LabelMap, GraphError> {
    let empty = acetone_prolly::empty(store, root.params())?;
    Ok(if *root == empty {
        LabelMap::Empty
    } else {
        LabelMap::Stored(MapRoot::from_root(root))
    })
}

/// The map that `nodes` gives.
pub(crate) fn rebuild<S: ChunkStore>(
    store: &S,
    params: ChunkParams,
    nodes: &MapRoot,
) -> Result<LabelMap, GraphError> {
    let mut found = Vec::new();
    for item in acetone_prolly::scan(store, &nodes.to_root(params)?, ..)? {
        let (key, record) = item?;
        found.extend(entries(&key, &record)?.map(|entry| (entry, Vec::new())));
    }
    if found.is_empty() {
        return Ok(LabelMap::Empty);
    }
    let root = acetone_prolly::bulk_load(store, params, found)?;
    Ok(LabelMap::Stored(MapRoot::from_root(&root)))
}

/// `manifest` with its secondary labels recorded, if they were not.
pub(crate) fn recorded<S: ChunkStore>(
    store: &S,
    manifest: Manifest,
) -> Result<Manifest, GraphError> {
    if manifest.secondary_labels != LabelMap::Unrecorded {
        return Ok(manifest);
    }
    Ok(Manifest {
        secondary_labels: rebuild(store, manifest.chunk_params, &manifest.nodes)?,
        ..manifest
    })
}

/// What `staged` writes to the nodes of `base` change in its map. An empty map
/// has nothing to remove, so then nothing is read.
pub(crate) fn changes<S: ChunkStore>(
    store: &S,
    base: &Manifest,
    staged: &[BatchOp],
) -> Result<Vec<BatchOp>, GraphError> {
    // The last write to each node, in key order.
    let last: BTreeMap<&[u8], Option<&[u8]>> = staged
        .iter()
        .map(|op| match op {
            BatchOp::Put(key, record) => (key.as_slice(), Some(record.as_slice())),
            BatchOp::Delete(key) => (key.as_slice(), None),
        })
        .collect();
    let mut before = match base.secondary_labels {
        LabelMap::Stored(_) => Some(Cursor::new(store, &base.nodes.to_root(base.chunk_params)?)),
        LabelMap::Unrecorded | LabelMap::Empty => None,
    };
    let mut ops = Vec::new();
    for (key, record) in last {
        let old = match &mut before {
            Some(nodes) => nodes.get(key)?,
            None => None,
        };
        // A damaged record must not stop the write that replaces it. Entries it
        // had are left for `reindex`, and `fsck` reports them.
        let old = old.and_then(|old| NodeRecord::decode_secondary_labels(&old).ok());
        let old = old.unwrap_or_default();
        let new = match record {
            Some(record) => NodeRecord::decode_secondary_labels(record)?,
            None => Vec::new(),
        };
        let only = |a: &[String], b: &[String]| -> Vec<Vec<u8>> {
            let only = a.iter().filter(|label| !b.contains(label));
            only.map(|label| entry_key(label, key)).collect()
        };
        ops.extend(only(&old, &new).into_iter().map(BatchOp::Delete));
        let added = only(&new, &old).into_iter();
        ops.extend(added.map(|entry| BatchOp::Put(entry, Vec::new())));
    }
    Ok(ops)
}
