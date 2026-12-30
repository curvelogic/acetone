//! A save or commit changes the anchors of the version it starts from
//! (ADR-0099). Whatever led to a version, its anchors are the complete chunk
//! set of its manifest and nothing else.

use std::collections::{BTreeMap, BTreeSet};

use acetone_graph::fsck::{self, FindingKind};
use acetone_graph::repo::{InitOptions, Repository, ResolveSide, WORKTREE_WORKSPACE_REF};
use acetone_graph::{Rechunk, rewrite_history};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::manifest::Manifest;
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, RelTypeDef, SchemaEntry};
use acetone_prolly::{ChunkParams, reachable_chunks};
use acetone_store::{
    AnchorCache, CommitStore, Hash, NewCommit, RefStore, WorkspaceAnchors, WorkspaceStart,
};

fn host(id: i64) -> NodeKey {
    NodeKey::new("Host", vec![Value::Int(id)]).expect("node key")
}

/// `a` and `b` are equal, so the two indexes over them differ only in name.
fn record(value: i64) -> NodeRecord {
    let props = ["a", "b"].map(|name| (name.to_owned(), Value::Int(value)));
    NodeRecord::new([], BTreeMap::from(props))
}

fn link(from: i64, to: i64) -> EdgeKey {
    EdgeKey::new(host(from), "LINK", host(to), Value::Null).expect("edge key")
}

fn index(name: &str, property: &str) -> SchemaEntry {
    SchemaEntry::Index {
        name: name.into(),
        def: IndexDef::new("Host", vec![property.into()]).expect("index"),
    }
}

fn init(dir: &std::path::Path) -> Repository {
    let mut options = InitOptions::default();
    options.chunk_params = ChunkParams::new(64, 6, 1024).expect("params");
    let repo = Repository::init(&dir.join("g.git"), options).expect("init");
    let mut tx = repo.begin_write().expect("begin");
    let def = LabelDef::new(vec!["id".into()], BTreeMap::new(), vec![], vec![]).expect("label");
    let name = "Host".into();
    tx.put_schema(&SchemaEntry::Label { name, def })
        .expect("declare label");
    tx.put_schema(&SchemaEntry::RelType {
        name: "LINK".into(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("relationship type"),
    })
    .expect("declare relationship type");
    tx.save().expect("save");
    repo
}

fn chunks(repo: &Repository, manifest: &Manifest) -> BTreeSet<Hash> {
    let maps = [
        &manifest.schema,
        &manifest.nodes,
        &manifest.edges_fwd,
        &manifest.edges_rev,
    ];
    maps.into_iter()
        .chain(manifest.indexes.values())
        .chain(&manifest.conflicts)
        .flat_map(|map| {
            let root = map.to_root(manifest.chunk_params).expect("root");
            reachable_chunks(repo.store(), &root).expect("chunks")
        })
        .collect()
}

fn workspace(repo: &Repository) -> Option<Hash> {
    let store = repo.store();
    store.read_ref(WORKTREE_WORKSPACE_REF).expect("ref")
}

/// The workspace and the branch tip each anchor exactly their own chunks.
#[track_caller]
fn check(repo: &Repository, step: &str) {
    let store = repo.store();
    if let Some(tree) = workspace(repo) {
        let WorkspaceAnchors::Anchored(anchors) = store.workspace_anchors(&tree).expect("read")
        else {
            panic!("{step}: the workspace has no anchors");
        };
        let manifest = repo.workspace_manifest().expect("manifest");
        assert_eq!(anchors, chunks(repo, &manifest), "{step}: workspace");
    }
    if let Some(tip) = store.read_ref("refs/heads/main").expect("ref") {
        let commit = store.read_commit(&tip).expect("read").expect("commit");
        let manifest = Manifest::decode(&commit.manifest).expect("manifest");
        let anchors: BTreeSet<Hash> = store
            .commit_anchors(&tip, &mut AnchorCache::default())
            .expect("read")
            .expect("anchors")
            .iter()
            .collect();
        assert_eq!(anchors, chunks(repo, &manifest), "{step}: commit");
    }
}

#[test]
fn every_step_anchors_exactly_what_it_should() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    check(&repo, "first save");
    type Write<'a> = &'a dyn Fn(&mut acetone_graph::repo::Transaction<'_>);
    let save = |step: &str, write: Write<'_>| {
        let mut tx = repo.begin_write().expect("begin");
        write(&mut tx);
        tx.save().expect(step);
        check(&repo, step);
    };
    let commit = |step: &str, write: Write<'_>| {
        let mut tx = repo.begin_write().expect("begin");
        write(&mut tx);
        tx.commit(step, &[], None).expect(step);
        check(&repo, step);
    };

    save("many nodes", &|tx| {
        for id in 0..240 {
            tx.put_node(&host(id), &record(id % 9)).expect("node");
        }
    });
    commit("commit what is saved", &|_| {});
    save("two equal indexes", &|tx| {
        tx.put_schema(&index("ia", "a")).expect("index");
        tx.put_schema(&index("ib", "b")).expect("index");
    });
    let indexes = repo.workspace_manifest().expect("manifest").indexes;
    assert_eq!(indexes.len(), 2);
    save("edges", &|tx| {
        for id in 0..240 {
            tx.put_edge(&link(id, id * 7 % 240), &EdgeRecord::default())
                .expect("edge");
        }
    });
    commit("one node", &|tx| {
        tx.put_node(&host(17), &record(100)).expect("node");
    });
    save("part the indexes", &|tx| {
        let props = [("a", 3), ("b", 50)].map(|(k, v)| (k.to_owned(), Value::Int(v)));
        let parted = NodeRecord::new([], BTreeMap::from(props));
        tx.put_node(&host(18), &parted).expect("node");
    });
    save("remove edges", &|tx| {
        for id in 0..240 {
            tx.delete_edge(&link(id, id * 7 % 240)).expect("edge");
        }
    });
    save("remove most nodes", &|tx| {
        for id in 3..240 {
            tx.delete_node(&host(id)).expect("node");
        }
    });
    repo.discard_workspace().expect("discard");
    check(&repo, "discard");

    repo.create_branch("side", None).expect("branch");
    commit("ours", &|tx| {
        tx.put_node(&host(5), &record(200)).expect("node");
        tx.put_node(&host(300), &record(201)).expect("node");
    });
    repo.checkout_branch("side").expect("checkout");
    check(&repo, "checkout side");
    commit("theirs", &|tx| {
        tx.put_node(&host(5), &record(300)).expect("node");
        tx.put_node(&host(100), &record(301)).expect("node");
    });
    repo.checkout_branch("main").expect("checkout");
    repo.merge("side", "merge").expect("merge");
    assert!(repo.merge_head().expect("read").is_some(), "a conflict");
    check(&repo, "conflicted merge");
    repo.resolve_all(ResolveSide::Theirs).expect("resolve");
    check(&repo, "resolved");
    commit("finish the merge", &|_| {});

    repo.create_branch("clean", None).expect("branch");
    commit("ours again", &|tx| {
        tx.put_node(&host(1), &record(500)).expect("node");
    });
    repo.checkout_branch("clean").expect("checkout");
    commit("theirs again", &|tx| {
        tx.put_node(&host(239), &record(2)).expect("node");
    });
    repo.checkout_branch("main").expect("checkout");
    repo.merge("clean", "merge").expect("merge");
    assert!(repo.merge_head().expect("read").is_none(), "no conflict");
    check(&repo, "clean merge");
    repo.reindex().expect("reindex");
    check(&repo, "reindex");
    assert!(fsck::check(&repo).expect("fsck").is_clean());
}

/// A save builds the anchors afresh when those it starts from lack a chunk
/// that has to go. It cannot see any other gap, and `reindex` closes those.
#[test]
fn incomplete_anchors_are_replaced() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let mut tx = repo.begin_write().expect("begin");
    for id in 0..240 {
        tx.put_node(&host(id), &record(id)).expect("node");
    }
    let tip = tx.commit("seed", &[], None).expect("commit");
    let store = repo.store();
    let manifest = repo.workspace_manifest().expect("manifest");
    let all: Vec<Hash> = chunks(&repo, &manifest).into_iter().collect();
    let set = |anchors: &[Hash]| {
        let start = WorkspaceStart::Commit(tip);
        let tree = store
            .write_workspace_tree_from(&manifest.encode(), anchors, Some(&start))
            .expect("tree");
        store
            .overwrite_ref(WORKTREE_WORKSPACE_REF, &tree)
            .expect("ref");
    };
    let incomplete = || {
        let report = fsck::check(&repo).expect("fsck");
        let found = |f: &&fsck::Finding| f.kind == FindingKind::AnchorIncomplete;
        report.findings.iter().filter(found).count()
    };
    let save = |id| {
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&host(id), &record(-1)).expect("node");
        tx.save().expect("save");
    };

    // The nodes map's root goes with any change to a node.
    let root = manifest.nodes.to_root(manifest.chunk_params).expect("root");
    let without: Vec<Hash> = all.iter().copied().filter(|c| *c != root.hash()).collect();
    set(&without);
    assert_eq!(incomplete(), 1);
    save(5);
    check(&repo, "save over a gap it meets");

    // The schema stays as it is.
    let schema = manifest.schema.to_root(manifest.chunk_params);
    let schema = schema.expect("root").hash();
    let without: Vec<Hash> = all.iter().copied().filter(|c| *c != schema).collect();
    set(&without);
    save(6);
    assert_eq!(incomplete(), 1);
    repo.reindex().expect("reindex");
    check(&repo, "reindex over a gap");
    let before = workspace(&repo);
    repo.reindex().expect("reindex");
    assert_eq!(workspace(&repo), before);

    // A workspace that anchors nothing.
    set(&[]);
    save(7);
    check(&repo, "save over no anchors");
}

/// A commit on top of one that anchors nothing builds the whole set.
#[test]
fn a_parent_without_anchors_is_no_base() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();
    let bytes = repo.workspace_manifest().expect("manifest").encode();
    let bare = store
        .create_commit(&NewCommit::new(&bytes, "s", "no anchors"))
        .expect("commit");
    store
        .write_ref("refs/heads/main", None, &bare)
        .expect("ref");
    repo.discard_workspace().expect("discard");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&host(1), &record(1)).expect("node");
    tx.commit("on top", &[], None).expect("commit");
    check(&repo, "commit");

    // The bare commit itself is for a history rewrite to repair.
    let gaps = || {
        let report = fsck::check(&repo).expect("fsck");
        let found = |f: &&fsck::Finding| f.kind == FindingKind::AnchorIncomplete;
        report.findings.iter().filter(found).count()
    };
    assert_eq!(gaps(), 1);
    let params = repo.workspace_manifest().expect("manifest").chunk_params;
    rewrite_history(&repo, &Rechunk::new(params)).expect("rewrite");
    assert_eq!(gaps(), 0);
}
