//! Which nodes bear a label as a secondary one (ADR-0139): the
//! `secondary_labels` map, kept so that a match on a label need not pass over
//! every node.
//!
//! The map is **derived** from `nodes` (Invariant #5). It has one key-only entry
//! for each secondary label in each node's record, whatever that label is: also
//! one that no schema declares, and one that is the node's primary label too.
//! A record that does not decode has no entries: [`rebuild`] passes over it, and
//! `fsck` reports it.
//!
//! A version-1 manifest has no such map ([`LabelMap::Unrecorded`]). Its readers
//! pass over the nodes, and the first write to such a graph makes the map.

use std::collections::BTreeMap;
use std::time::Instant;

use acetone_model::graph_keys::label_entry_prefix;
use acetone_model::manifest::{LabelMap, Manifest, MapRoot};
use acetone_model::records::NodeRecord;
use acetone_prolly::{BatchOp, ChunkParams, Cursor, Root};
use acetone_store::ChunkStore;

use crate::constraints::Clock;
use crate::error::GraphError;

/// The key of the entry that says that the node stored under `node` bears
/// `label`.
pub(crate) fn entry_key(label: &str, node: &[u8]) -> Vec<u8> {
    let mut key = label_entry_prefix(label);
    key.extend_from_slice(node);
    key
}

/// The labels in a stored record, or none if it is damaged: that must not stop
/// a write to another node, nor the one that replaces or deletes this one.
fn stored_labels(record: &[u8]) -> Vec<String> {
    NodeRecord::decode_secondary_labels(record).unwrap_or_default()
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

/// The map that `nodes` gives, unless `deadline` passes first.
pub(crate) fn rebuild<S: ChunkStore>(
    store: &S,
    params: ChunkParams,
    nodes: &MapRoot,
    deadline: Option<Instant>,
) -> Result<LabelMap, GraphError> {
    let mut clock = Clock::new(deadline);
    let mut found = Vec::new();
    for item in acetone_prolly::scan(store, &nodes.to_root(params)?, ..)? {
        clock.poll()?;
        let (key, record) = item?;
        let labels = stored_labels(&record).into_iter();
        found.extend(labels.map(|label| (entry_key(&label, &key), Vec::new())));
    }
    if found.is_empty() {
        return Ok(LabelMap::Empty);
    }
    let root = acetone_prolly::bulk_load(store, params, found)?;
    Ok(LabelMap::Stored(MapRoot::from_root(&root)))
}

/// `manifest` with what version 2 adds to it, if it was of version 1: its
/// secondary labels, and those that a node contradicts (ADR-0141).
pub(crate) fn recorded<S: ChunkStore>(
    store: &S,
    manifest: Manifest,
    deadline: Option<Instant>,
) -> Result<Manifest, GraphError> {
    if manifest.secondary_labels != LabelMap::Unrecorded {
        return Ok(manifest);
    }
    let manifest = Manifest {
        secondary_labels: rebuild(store, manifest.chunk_params, &manifest.nodes, deadline)?,
        ..manifest
    };
    crate::mistyped::judged(store, manifest, deadline)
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
        // Entries that a damaged record had are left for `reindex`, and `fsck`
        // reports them.
        let old = old.map(|old| stored_labels(&old)).unwrap_or_default();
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
