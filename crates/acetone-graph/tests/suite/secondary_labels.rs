//! The map of secondary labels (ADR-0139): a match on a label reads the nodes
//! that bear it and no others, and every way of making a version records it.

use crate::common::{
    assert_derived_maps_match, assert_sound, host, labelled_record, manifest_at, set_workspace,
    temp_repo, v_record, workspace_manifest,
};
use acetone_graph::repo::Repository;
use acetone_graph::{GraphError, Rechunk, rewrite_history};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::manifest::{LabelMap, Manifest, MapRoot};
use acetone_model::schema::{LabelDef, PropertyType, SchemaEntry};
use acetone_prolly::{BatchOp, apply_batch};
use std::time::Instant;

fn bearing(repo: &Repository, label: &str) -> Vec<NodeKey> {
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let labels = [label.to_owned()];
    let nodes = snapshot.nodes_bearing(&labels).expect("scan");
    nodes.map(|n| n.expect("node").0).collect()
}

/// Take the map of secondary labels out of the workspace, which makes it one of
/// storage format 1.
fn as_version_1(repo: &Repository) {
    let manifest = workspace_manifest(repo);
    set_workspace(
        repo,
        &Manifest {
            secondary_labels: LabelMap::Unrecorded,
            ..manifest
        },
    );
}

/// `n` hosts, of which `rare` bear a label that the others do not.
fn graph(n: i64, rare: &[i64]) -> (tempfile::TempDir, Repository) {
    let (dir, repo) = temp_repo();
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::Label {
        name: "Host".into(),
        def: LabelDef::new(
            vec!["id".into()],
            [("id".to_owned(), PropertyType::Int)].into(),
            [],
            [],
        )
        .expect("label"),
    })
    .expect("declare");
    for id in 0..n {
        let labels: &[&str] = if rare.contains(&id) { &["Rare"] } else { &[] };
        let text = Value::String(format!("{id:0100}"));
        tx.put_node(&host(id), &labelled_record(labels, &[("text", text)]))
            .expect("put");
    }
    tx.commit("hosts", &[], None).expect("commit");
    assert_sound(&repo);
    (dir, repo)
}

/// The chunks read are those on the way to the nodes that match.
#[test]
fn a_match_on_a_label_reads_only_what_leads_to_the_nodes_that_bear_it() {
    let rare = [10, 11, 6_000];
    let (dir, repo) = graph(8_000, &rare);
    let height = u64::from(workspace_manifest(&repo).nodes.height);
    let read = |label: &str| {
        // The handle that wrote the chunks may still have them.
        let repo = Repository::open(&dir.path().join("graph.git")).expect("open");
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let labels = [label.to_owned()];
        let before = repo.store().chunks_read();
        let nodes = snapshot.nodes_bearing(&labels).expect("scan");
        let found = nodes.fold(0, |n, node| n + node.map(|_| 1).expect("node"));
        (found, repo.store().chunks_read() - before)
    };
    let (every, all) = read("Host");
    assert_eq!(every, 8_000);
    assert!(all > 100, "the nodes are in many chunks: {all}");
    let (found, some) = read("Rare");
    assert_eq!(found, rare.len());
    // The label's own range, the map (one chunk), and the way to two leaves.
    assert!(some <= height + 1 + 2 * height, "{some} chunks for 3 nodes");
    let (found, none) = read("Missing");
    assert_eq!(found, 0);
    assert!(none <= height + 1, "{none} chunks for no node");
}

/// A label can be the node's own, or empty: the node is found, and once.
#[test]
fn any_text_can_be_a_secondary_label() {
    let (_dir, repo) = graph(3, &[]);
    let mut tx = repo.begin_write().expect("begin");
    for (id, labels) in [(0, vec!["Host", ""]), (1, vec!["Host", "Other"])] {
        tx.put_node(&host(id), &labelled_record(&labels, &[]))
            .expect("put");
    }
    tx.save().expect("save");
    assert_sound(&repo);
    assert_eq!(bearing(&repo, "Host"), [host(0), host(1), host(2)]);
    assert_eq!(bearing(&repo, ""), [host(0)]);
    assert_eq!(bearing(&repo, "Other"), [host(1)]);
}

/// Whatever the first write to a version-1 graph is, the map is there after it.
#[test]
fn the_first_change_to_a_version_1_graph_records_the_map() {
    type Change = fn(&Repository);
    let changes: [(&str, Change); 4] = [
        ("a node", |repo| {
            let mut tx = repo.begin_write().expect("begin");
            tx.put_node(&host(1), &v_record(1)).expect("put");
            tx.save().expect("save");
        }),
        ("the schema alone", |repo| {
            let mut tx = repo.begin_write().expect("begin");
            let def = acetone_model::schema::RelTypeDef::new(None, Default::default(), []);
            tx.put_schema(&SchemaEntry::RelType {
                name: "LINK".into(),
                def: def.expect("type"),
            })
            .expect("declare");
            tx.save().expect("save");
        }),
        ("a node that bore the label", |repo| {
            let mut tx = repo.begin_write().expect("begin");
            tx.delete_node(&host(2)).expect("delete");
            tx.save().expect("save");
        }),
        ("a commit of a changed workspace", |repo| {
            let mut tx = repo.begin_write().expect("begin");
            tx.put_node(&host(3), &labelled_record(&["Rare"], &[]))
                .expect("put");
            tx.commit("change", &[], None).expect("commit");
        }),
    ];
    for (what, change) in changes {
        let (_dir, repo) = graph(6, &[2, 4]);
        as_version_1(&repo);
        assert_eq!(bearing(&repo, "Rare"), [host(2), host(4)], "{what}");
        change(&repo);
        let manifest = workspace_manifest(&repo);
        let stored = matches!(manifest.secondary_labels, LabelMap::Stored(_));
        assert!(stored, "{what}: {:?}", manifest.secondary_labels);
        assert_sound(&repo);
    }
}

/// An empty commit of a version-1 workspace is a new commit, so it has the map.
/// The workspace is of the same graph and stays as it is.
#[test]
fn an_empty_commit_of_a_version_1_workspace_records_the_map() {
    let (_dir, repo) = graph(6, &[2, 4]);
    let map = workspace_manifest(&repo).secondary_labels;
    as_version_1(&repo);
    let tx = repo.begin_write().expect("begin");
    tx.commit_allow_empty("empty", &[], None).expect("commit");
    assert_eq!(manifest_at(&repo, "main").secondary_labels, map);
    let workspace = workspace_manifest(&repo).secondary_labels;
    assert_eq!(workspace, LabelMap::Unrecorded);
    assert!(!repo.is_dirty().expect("dirty"));
    assert_sound(&repo);
}

/// A migration records the map in every version, and changes nothing the second
/// time.
#[test]
fn migrate_records_the_map_in_every_version() {
    let (_dir, repo) = graph(6, &[2, 4]);
    as_version_1(&repo);
    // The commit is of the workspace as it was stored, but in version 2.
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&host(5), &labelled_record(&["Rare"], &[]))
        .expect("put");
    tx.commit("more", &[], None).expect("commit");
    let want = manifest_at(&repo, "main").secondary_labels;
    let params = workspace_manifest(&repo).chunk_params;
    rewrite_history(&repo, &Rechunk::new(params)).expect("migrate");
    assert_eq!(manifest_at(&repo, "main").secondary_labels, want);
    assert_sound(&repo);
}

/// The nodes map of the workspace with `ops` applied and nothing else changed.
fn damage(repo: &Repository, ops: Vec<BatchOp>) {
    let mut manifest = workspace_manifest(repo);
    let root = manifest.nodes.to_root(manifest.chunk_params).expect("root");
    let nodes = apply_batch(repo.store(), &root, ops).expect("apply");
    manifest.nodes = MapRoot::from_root(&nodes);
    set_workspace(repo, &manifest);
}

/// An entry for a node that is not there gives no node, as in an index.
#[test]
fn a_stale_entry_gives_no_node() {
    let (_dir, repo) = graph(6, &[2, 4]);
    let relabelled = labelled_record(&["Common"], &[]).encode().expect("record");
    damage(
        &repo,
        vec![
            BatchOp::Delete(host(2).encode().expect("key")),
            BatchOp::Put(host(4).encode().expect("key"), relabelled),
        ],
    );
    assert_eq!(bearing(&repo, "Rare"), []);
}

/// A record that cannot be read does not stop the write that takes it away, and
/// `reindex` drops the entries it leaves.
#[test]
fn a_damaged_record_can_be_replaced_and_deleted() {
    let (_dir, repo) = graph(6, &[2, 4]);
    let garbage = |id| BatchOp::Put(host(id).encode().expect("key"), b"\xff".to_vec());
    damage(&repo, vec![garbage(2), garbage(4)]);
    let mut tx = repo.begin_write().expect("begin");
    tx.delete_node(&host(2)).expect("delete");
    tx.put_node(&host(4), &v_record(1)).expect("put");
    tx.save().expect("save");
    assert_eq!(bearing(&repo, "Rare"), []);
    repo.reindex().expect("reindex");
    assert_eq!(workspace_manifest(&repo).secondary_labels, LabelMap::Empty);
    assert_sound(&repo);
}

/// Nor does it stop a write to another node, a commit, a `reindex` or a
/// migration, whichever version the graph is in. The map has the labels of the
/// others.
#[test]
fn a_damaged_record_stops_nothing_that_does_not_need_it() {
    type Change = fn(&Repository);
    let changes: [(&str, Change); 6] = [
        ("a write to another node", |repo| {
            let mut tx = repo.begin_write().expect("begin");
            tx.put_node(&host(1), &v_record(1)).expect("put");
            tx.save().expect("save");
        }),
        ("the deletion of one of two", |repo| {
            let mut tx = repo.begin_write().expect("begin");
            tx.delete_node(&host(2)).expect("delete");
            tx.save().expect("save");
        }),
        ("a commit", |repo| {
            let tx = repo.begin_write().expect("begin");
            tx.commit("damaged", &[], None).expect("commit");
        }),
        ("an empty commit", |repo| {
            let tx = repo.begin_write().expect("begin");
            tx.commit_allow_empty("empty", &[], None).expect("commit");
        }),
        ("reindex", |repo| {
            repo.reindex().expect("reindex");
        }),
        ("migrate", |repo| {
            let tx = repo.begin_write().expect("begin");
            tx.commit("damaged", &[], None).expect("commit");
            let params = workspace_manifest(repo).chunk_params;
            rewrite_history(repo, &Rechunk::new(params)).expect("migrate");
        }),
    ];
    for version_1 in [true, false] {
        for (what, change) in changes {
            let what = format!("{what}, version 1: {version_1}");
            let (_dir, repo) = graph(6, &[2, 3, 4]);
            if version_1 {
                as_version_1(&repo);
            }
            let garbage = |id| BatchOp::Put(host(id).encode().expect("key"), b"\xff".to_vec());
            damage(&repo, vec![garbage(2), garbage(4)]);
            change(&repo);
            // With the damage gone, `reindex` has nothing to put right but the
            // entries that version 2 had for it.
            let mut tx = repo.begin_write().expect("begin");
            for id in [2, 4] {
                tx.put_node(&host(id), &v_record(1)).expect("put");
            }
            tx.save().expect("save");
            assert_eq!(bearing(&repo, "Rare"), [host(3)], "{what}");
            if version_1 {
                assert_derived_maps_match(&repo);
            }
            repo.reindex().expect("reindex");
            assert_derived_maps_match(&repo);
        }
    }
}

/// Making the map of a version-1 graph reads every node, so it keeps to the time
/// that a statement has.
#[test]
fn the_first_change_to_a_version_1_graph_keeps_to_its_deadline() {
    let (_dir, repo) = graph(6, &[2]);
    as_version_1(&repo);
    let before = workspace_manifest(&repo);
    let write = |id, deadline| {
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&host(id), &v_record(1)).expect("put");
        tx.set_deadline(deadline);
        tx.save().map(drop)
    };
    let passed = Some(Instant::now());
    assert!(matches!(write(1, passed), Err(GraphError::DeadlinePassed)));
    assert_eq!(workspace_manifest(&repo), before);
    let mut tx = repo.begin_write().expect("begin");
    tx.set_deadline(passed);
    let empty = tx.commit_allow_empty("empty", &[], None);
    assert!(matches!(empty, Err(GraphError::DeadlinePassed)));
    // A graph that has the map has nothing to make, and no nodes to read.
    write(1, None).expect("save");
    write(3, passed).expect("save");
}

/// A graph that 0.7.0 made and never wrote to has nothing to commit.
#[test]
fn an_empty_version_1_graph_has_nothing_to_commit() {
    let (_dir, repo) = temp_repo();
    as_version_1(&repo);
    let tx = repo.begin_write().expect("begin");
    assert!(matches!(
        tx.commit("nothing", &[], None),
        Err(GraphError::NothingToCommit)
    ));
    assert!(!repo.is_dirty().expect("dirty"));
}
