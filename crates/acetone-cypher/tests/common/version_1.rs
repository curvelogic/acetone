//! A workspace as storage format 1 has it.

use acetone_graph::repo::{Repository, WORKTREE_WORKSPACE_REF};
use acetone_model::manifest::LabelMap;
use acetone_prolly::reachable_chunks;

/// Make the workspace what storage format 1 has: no map of secondary labels.
pub fn as_version_1(repo: &Repository) {
    let store = repo.store();
    let mut manifest = repo
        .workspace_snapshot()
        .expect("snapshot")
        .manifest()
        .clone();
    manifest.secondary_labels = LabelMap::Unrecorded;
    let roots = [
        &manifest.schema,
        &manifest.nodes,
        &manifest.edges_fwd,
        &manifest.edges_rev,
    ];
    let anchors: Vec<_> = roots
        .into_iter()
        .chain(manifest.indexes.values())
        .flat_map(|root| {
            let root = root.to_root(manifest.chunk_params).expect("root");
            reachable_chunks(store, &root).expect("chunks")
        })
        .collect();
    let tree = store
        .write_workspace_tree(&manifest.encode(), &anchors)
        .expect("tree");
    store
        .overwrite_ref(WORKTREE_WORKSPACE_REF, &tree)
        .expect("ref");
}
