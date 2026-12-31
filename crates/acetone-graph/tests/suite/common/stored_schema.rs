//! Definitions as an earlier version stored them, which a transaction refuses.

use acetone_graph::repo::{Repository, WORKTREE_WORKSPACE_REF};
use acetone_model::manifest::MapRoot;
use acetone_model::schema::SchemaEntry;
use acetone_prolly::{BatchOp, apply_batch, reachable_chunks};

/// Store `entries` in the workspace's schema as they are, as 0.7.0 did.
pub fn store_schema_as_0_7_0(repo: &Repository, entries: &[SchemaEntry]) {
    let store = repo.store();
    let mut manifest = repo
        .workspace_snapshot()
        .expect("snapshot")
        .manifest()
        .clone();
    let params = manifest.chunk_params;
    let ops = entries
        .iter()
        .map(|entry| BatchOp::Put(entry.map_key(), entry.encode_value()));
    let root = manifest.schema.to_root(params).expect("root");
    manifest.schema = MapRoot::from_root(&apply_batch(store, &root, ops).expect("apply"));
    let mut anchors = Vec::new();
    for root in [
        &manifest.schema,
        &manifest.nodes,
        &manifest.edges_fwd,
        &manifest.edges_rev,
    ]
    .into_iter()
    .chain(manifest.indexes.values())
    .chain(manifest.secondary_labels.root())
    {
        let root = root.to_root(params).expect("root");
        anchors.extend(reachable_chunks(store, &root).expect("reachable"));
    }
    let tree = store
        .write_workspace_tree(&manifest.encode(), &anchors)
        .expect("tree");
    store
        .overwrite_ref(WORKTREE_WORKSPACE_REF, &tree)
        .expect("ref");
}
