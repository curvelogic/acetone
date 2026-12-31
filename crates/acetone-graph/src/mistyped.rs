//! Which labels have a node that contradicts a type they declare (ADR-0141), or
//! their key (ADR-0142): the manifest's `mistyped_labels`.
//!
//! A lookup of a text value trusts the declared type to say that no other value
//! reads as that text (ADR-0066), and every lookup that a node reads as having
//! the key it is stored under (ADR-0094). No save or completed merge lets a node
//! contradict either, but earlier versions of acetone did, and a
//! [`FormatTransform`](crate::migrate::FormatTransform) can. So each version
//! says which of its labels that is true of, and a reader does not trust those.
//!
//! The list is **derived** from `nodes` and `schema` (Invariant #5). A version-1
//! manifest has none: its readers work it out, and the first write to such a
//! graph records it.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use acetone_model::graph_keys::NodeKey;
use acetone_model::manifest::{LabelMap, Manifest};
use acetone_model::records::NodeRecord;
use acetone_model::schema::{LabelDef, SchemaEntry};
use acetone_store::ChunkStore;

use crate::constraints::{Clock, contradicted_labels};
use crate::error::GraphError;

/// The labels of `manifest` that a node of it contradicts, worked out from
/// `nodes` and `schema`, unless `deadline` passes first.
///
/// What is damaged is passed over, as `fsck` reports it and it must not stop a
/// write to something else: a schema entry declares nothing, and a node whose
/// record does not decode is judged by its key.
pub(crate) fn judge<S: ChunkStore>(
    store: &S,
    manifest: &Manifest,
    deadline: Option<Instant>,
) -> Result<BTreeSet<String>, GraphError> {
    let params = manifest.chunk_params;
    let mut labels: BTreeMap<String, LabelDef> = BTreeMap::new();
    for item in acetone_prolly::scan(store, &manifest.schema.to_root(params)?, ..)? {
        let (key, value) = item?;
        if let Ok(SchemaEntry::Label { name, def }) = SchemaEntry::decode(&key, &value) {
            labels.insert(name, def);
        }
    }
    let mut found = BTreeSet::new();
    // The labels still to be judged.
    let mut open: BTreeSet<String> = labels.keys().cloned().collect();
    if open.is_empty() {
        return Ok(found);
    }
    let mut clock = Clock::new(deadline);
    for item in acetone_prolly::scan(store, &manifest.nodes.to_root(params)?, ..)? {
        clock.poll()?;
        let (key, value) = item?;
        let Ok(node) = NodeKey::decode(&key) else {
            continue;
        };
        let bears_open = open.contains(node.label())
            || NodeRecord::decode_secondary_labels(&value)
                .is_ok_and(|labels| labels.iter().any(|label| open.contains(label)));
        if !bears_open {
            continue;
        }
        let record =
            NodeRecord::decode(&value).unwrap_or_else(|_| NodeRecord::new([], BTreeMap::new()));
        for label in contradicted_labels(&labels, &node, &record) {
            if open.remove(label) {
                found.insert(label.to_owned());
            }
        }
        if open.is_empty() {
            break;
        }
    }
    Ok(found)
}

/// `manifest` with its list worked out afresh, if its version has one.
pub(crate) fn judged<S: ChunkStore>(
    store: &S,
    manifest: Manifest,
    deadline: Option<Instant>,
) -> Result<Manifest, GraphError> {
    if manifest.secondary_labels == LabelMap::Unrecorded {
        return Ok(manifest);
    }
    Ok(Manifest {
        mistyped_labels: judge(store, &manifest, deadline)?,
        ..manifest
    })
}
