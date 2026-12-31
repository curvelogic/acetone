//! Records as an earlier version stored them, which a transaction would change.

use super::set_workspace;
use acetone_graph::repo::Repository;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::manifest::{LabelMap, MapRoot};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_prolly::{BatchOp, apply_batch};

/// Store `nodes` and `edges` as they are, with nulls and with integers where a
/// float is declared, as 0.7.0 did in storage format 1, and commit them.
pub fn store_as_0_7_0(
    repo: &Repository,
    nodes: &[(NodeKey, NodeRecord)],
    edges: &[(EdgeKey, EdgeRecord)],
) {
    let store = repo.store();
    let mut manifest = repo
        .workspace_snapshot()
        .expect("snapshot")
        .manifest()
        .clone();
    let params = manifest.chunk_params;
    let put = |root: &MapRoot, entries: Vec<(Vec<u8>, Vec<u8>)>| {
        let ops = entries.into_iter().map(|(k, v)| BatchOp::Put(k, v));
        let root = root.to_root(params).expect("root");
        MapRoot::from_root(&apply_batch(store, &root, ops).expect("apply"))
    };
    manifest.nodes = put(
        &manifest.nodes,
        nodes
            .iter()
            .map(|(k, r)| (k.encode().expect("key"), r.encode().expect("record")))
            .collect(),
    );
    manifest.edges_fwd = put(
        &manifest.edges_fwd,
        edges
            .iter()
            .map(|(k, r)| (k.encode_fwd().expect("key"), r.encode().expect("record")))
            .collect(),
    );
    manifest.edges_rev = put(
        &manifest.edges_rev,
        edges
            .iter()
            .map(|(k, _)| (k.encode_rev().expect("key"), Vec::new()))
            .collect(),
    );
    manifest.secondary_labels = LabelMap::Unrecorded;
    set_workspace(repo, &manifest);
    let tx = repo.begin_write().expect("begin");
    tx.commit("as 0.7.0 stored it", &[], None).expect("commit");
}
