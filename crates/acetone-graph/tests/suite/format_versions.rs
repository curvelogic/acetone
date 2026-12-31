//! Graphs with commits of format version 1, version 2 or both (ADR-0132). A
//! version is how a manifest was written, not part of the graph: whatever
//! acetone does must come out the same for every mixture, and no commit may
//! change its hash but by `migrate`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::common::stored::store_as_0_7_0;
use crate::common::{
    assert_sound, commit_node, diverge, edge, git, labelled_record, manifest_at, map_chunks,
    named_node, node, temp_repo, w_record,
};
use acetone_graph::merge::MergeOutcome;
use acetone_graph::migrate::FormatTransform;
use acetone_graph::repo::{Repository, ResolveSide, WORKTREE_WORKSPACE_REF};
use acetone_graph::{GraphError, Rechunk, rewrite_history};
use acetone_model::Value;
use acetone_model::manifest::{LabelMap, Manifest};
use acetone_model::records::NodeRecord;
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_store::{
    ChunkStore, CommitStore, GitStore, Hash, RefStore, RewriteCommit, WorkspaceStart,
};
use proptest::prelude::*;

/// A node record whose property `v` is `v`. An odd one bears a second label.
fn v_of(v: i64) -> NodeRecord {
    let second: &[&str] = if v % 2 == 1 { &["Odd"] } else { &[] };
    labelled_record(second, &[("v", Value::Int(v))])
}

/// The format version of the manifest `bytes` hold.
fn version_of(bytes: &[u8]) -> u8 {
    assert_eq!(bytes[0], 0x82, "a manifest is an array of two");
    bytes[1]
}

/// `manifest` as 0.7.0 wrote it: without the map of secondary labels.
fn in_version_1(manifest: Manifest) -> Vec<u8> {
    let secondary_labels = LabelMap::Unrecorded;
    let bytes = Manifest {
        secondary_labels,
        ..manifest
    }
    .encode();
    assert_eq!(version_of(&bytes), 1);
    bytes
}

fn commit_version(repo: &Repository, id: &Hash) -> u8 {
    let commit = repo.store().read_commit(id).expect("read");
    version_of(&commit.expect("a commit").manifest)
}

/// Rewrite the history of every branch so that the commits `old` picks are as
/// 0.7.0 wrote them, in version 1, and put the workspace at its head. `old` is
/// asked for each commit in turn, ancestors first. Gives back each commit's new
/// hash.
fn store_as_version_1(
    repo: &Repository,
    mut old: impl FnMut(usize) -> bool,
) -> HashMap<Hash, Hash> {
    let store = repo.store();
    let mut order = repo.log_all().expect("log");
    order.reverse();
    let mut new_ids: HashMap<Hash, Hash> = HashMap::new();
    for (i, entry) in order.iter().enumerate() {
        let commit = store.read_commit(&entry.id).expect("read").expect("commit");
        assert_eq!(version_of(&commit.manifest), 2, "what acetone writes");
        let mut manifest = Manifest::decode(&commit.manifest).expect("manifest");
        let bytes = if old(i) {
            let bytes = in_version_1(manifest);
            manifest = Manifest::decode(&bytes).expect("manifest");
            bytes
        } else {
            commit.manifest.to_vec()
        };
        let anchors: Vec<Hash> = map_chunks(repo, &manifest).into_iter().collect();
        let parents: Vec<Hash> = commit.parents.iter().map(|p| new_ids[p]).collect();
        let summary = "A graph.\n";
        let mut spec = RewriteCommit::new(
            &bytes,
            summary,
            &commit.message,
            &commit.author,
            &commit.committer,
        );
        spec.parents = &parents;
        spec.anchors = &anchors;
        let id = store.rewrite_commit(&spec).expect("rewrite");
        new_ids.insert(entry.id, id);
    }
    for (name, tip) in repo.branches().expect("branches") {
        let full = repo.namespace().branch_ref(&name);
        store
            .write_ref(&full, Some(&tip), &new_ids[&tip])
            .expect("move the branch");
    }
    repo.reset_workspace_to_head().expect("reset");
    new_ids
}

/// The version of the manifest the workspace has.
fn workspace_version(repo: &Repository) -> u8 {
    let store = repo.store();
    let target = workspace_ref(repo).expect("a workspace");
    let hash = store.workspace_manifest_hash(&target).expect("manifest");
    version_of(&store.get(&hash).expect("get").expect("manifest"))
}

fn workspace_ref(repo: &Repository) -> Option<Hash> {
    let store = repo.store();
    store.read_ref(WORKTREE_WORKSPACE_REF).expect("read ref")
}

fn heads(repo: &Repository) -> BTreeMap<String, Hash> {
    repo.branches().expect("branches").into_iter().collect()
}

/// A graph with a declared label, relationship type and index.
fn graph() -> (tempfile::TempDir, Repository) {
    let (dir, repo) = temp_repo();
    let mut tx = repo.begin_write().expect("begin");
    for entry in [
        SchemaEntry::Label {
            name: "N".into(),
            def: LabelDef::new(
                vec!["id".into()],
                [("id".to_owned(), PropertyType::Int)].into(),
                [],
                [],
            )
            .expect("label"),
        },
        SchemaEntry::RelType {
            name: "R".into(),
            def: RelTypeDef::new(None, BTreeMap::new(), []).expect("type"),
        },
        SchemaEntry::Index {
            name: "by_v".into(),
            def: IndexDef::new("N", vec!["v".into()]).expect("index"),
        },
    ] {
        tx.put_schema(&entry).expect("declare");
    }
    for id in 0..4 {
        tx.put_node(&node(id), &v_of(0)).expect("put");
    }
    tx.put_edge(&edge(0, 1), &w_record(0)).expect("put");
    tx.commit("base", &[], None).expect("commit");
    (dir, repo)
}

#[test]
fn a_version_1_graph_opens_clean_and_the_next_commit_is_version_2() {
    let (_dir, repo) = graph();
    store_as_version_1(&repo, |_| true);
    let old = repo.head_commit().expect("head").expect("a commit");
    assert_eq!(
        (commit_version(&repo, &old), workspace_version(&repo)),
        (1, 1)
    );
    assert!(!repo.is_dirty().expect("dirty"));
    assert!(!repo.discard_workspace().expect("discard"), "nothing to do");
    assert_sound(&repo);

    // A worktree with no workspace yet reads the commit itself.
    let store = repo.store();
    store.delete_ref(WORKTREE_WORKSPACE_REF).expect("delete");
    assert!(!repo.is_dirty().expect("dirty"));

    let new = commit_node(&repo, 9, 9, "in version 2");
    assert_eq!(commit_version(&repo, &new), 2);
    let entry = store.read_commit(&new).expect("read").expect("commit");
    assert_eq!(entry.parents, [old], "the old commit is as it was");
    assert_eq!(commit_version(&repo, &old), 1);
    assert_sound(&repo);
    git(store.common_dir(), &["fsck", "--strict"]);
}

#[test]
fn a_save_that_changes_nothing_writes_nothing() {
    let (_dir, repo) = graph();
    store_as_version_1(&repo, |_| true);
    let before = workspace_ref(&repo);
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(0), &v_of(0)).expect("put");
    tx.save().expect("save");
    assert_eq!(workspace_ref(&repo), before);
    assert_eq!(workspace_version(&repo), 1);
    let tx = repo.begin_write().expect("begin");
    assert!(matches!(
        tx.commit("nothing", &[], None),
        Err(GraphError::NothingToCommit)
    ));
}

#[test]
fn a_reindex_that_changes_nothing_keeps_the_version() {
    let (_dir, repo) = graph();
    store_as_version_1(&repo, |_| true);
    let tx = repo.begin_write().expect("begin");
    tx.reindex().expect("reindex");
    assert_eq!(workspace_version(&repo), 1);
    assert_sound(&repo);
}

/// Changed and changed back, the workspace is of the graph it started from, but
/// in version 2.
#[test]
fn a_change_taken_back_leaves_nothing_to_commit() {
    let (_dir, repo) = graph();
    repo.create_branch("other", None).expect("branch");
    store_as_version_1(&repo, |_| true);
    let save = |v| {
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&node(0), &v_of(v)).expect("put");
        tx.save().expect("save");
    };
    save(5);
    assert!(repo.is_dirty().expect("dirty"));
    save(0);
    assert_eq!(workspace_version(&repo), 2);
    assert!(!repo.is_dirty().expect("dirty"));
    let tx = repo.begin_write().expect("begin");
    assert!(matches!(
        tx.commit("nothing", &[], None),
        Err(GraphError::NothingToCommit)
    ));
    let before = workspace_ref(&repo);
    repo.checkout_branch("other").expect("checkout");
    assert_eq!(workspace_ref(&repo), before, "only HEAD had to move");
    // An empty commit is of the workspace.
    let tx = repo.begin_write().expect("begin");
    let empty = tx.commit_allow_empty("empty", &[], None).expect("commit");
    assert_eq!(commit_version(&repo, &empty), 2);
    assert!(!repo.is_dirty().expect("dirty"));
}

#[test]
fn discarding_and_checking_out_bring_back_the_stored_manifest() {
    let (_dir, repo) = graph();
    diverge(
        &repo,
        || commit_node(&repo, 1, 1, "ours"),
        || commit_node(&repo, 2, 2, "theirs"),
    );
    store_as_version_1(&repo, |_| true);
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(0), &v_of(5)).expect("put");
    tx.save().expect("save");
    assert!(repo.discard_workspace().expect("discard"));
    for branch in ["main", "other", "main"] {
        repo.checkout_branch(branch).expect("checkout");
        assert_eq!(workspace_version(&repo), 1);
        assert!(!repo.is_dirty().expect("dirty"));
        assert_sound(&repo);
    }
}

/// A conflicting merge of two version-1 commits is held in version 2, goes away
/// whole when aborted, and can be finished.
#[test]
fn a_merge_of_version_1_commits_aborts_and_completes() {
    let (_dir, repo) = graph();
    diverge(
        &repo,
        || commit_node(&repo, 1, 1, "ours"),
        || commit_node(&repo, 1, 2, "theirs"),
    );
    store_as_version_1(&repo, |_| true);
    let ours = heads(&repo)["main"];
    let theirs = heads(&repo)["other"];
    let conflicted = |outcome| matches!(outcome, MergeOutcome::Conflicts(c) if c.len() == 1);
    assert!(conflicted(repo.merge("other", "merge").expect("merge")));
    repo.abort_merge().expect("abort");
    assert_eq!(workspace_version(&repo), 1);
    assert!(!repo.is_dirty().expect("dirty"));
    assert_eq!(repo.merge_head().expect("merge head"), None);

    assert!(conflicted(repo.merge("other", "merge").expect("merge")));
    // Our side everywhere, so the merge is of the graph of `ours`.
    repo.resolve_all(ResolveSide::Ours).expect("resolve");
    let tx = repo.begin_write().expect("begin");
    let merged = tx.commit("merged", &[], None).expect("commit");
    let commit = repo.store().read_commit(&merged).expect("read");
    let commit = commit.expect("commit");
    assert_eq!(commit.parents, [ours, theirs]);
    assert_eq!(version_of(&commit.manifest), 2);
    assert!(!repo.is_dirty().expect("dirty"));
    assert_sound(&repo);
}

/// The manifest of the version `refspec` names, in version 1.
fn version_1_bytes(repo: &Repository, refspec: &str) -> Vec<u8> {
    in_version_1(manifest_at(repo, refspec))
}

/// 0.7.0 began a merge, this acetone committed it and died before it took the
/// record of the merge away. The merge is over all the same.
#[test]
fn a_merge_begun_in_version_1_and_committed_in_version_2_is_over() {
    let (_dir, repo) = graph();
    let (ours, theirs) = diverge(
        &repo,
        || commit_node(&repo, 1, 1, "ours"),
        || commit_node(&repo, 2, 2, "theirs"),
    );
    let MergeOutcome::Merged(merged) = repo.merge("other", "merge").expect("merge") else {
        panic!("a clean merge");
    };
    let store = repo.store();
    let start = WorkspaceStart::Commit(ours);
    let tree = store
        .write_workspace_tree_over(&version_1_bytes(&repo, "main"), None, Some(&start))
        .expect("write");
    store
        .write_ref(WORKTREE_WORKSPACE_REF, workspace_ref(&repo).as_ref(), &tree)
        .expect("workspace");
    store
        .write_ref(repo.namespace().merge_head_ref(), None, &theirs)
        .expect("merge head");

    let next = commit_node(&repo, 3, 3, "next");
    let commit = store.read_commit(&next).expect("read").expect("commit");
    assert_eq!(commit.parents, [merged]);
}

/// A workspace whose changes were taken back is of the commit it started from,
/// whatever the version, when `HEAD` has gone elsewhere, and of the branch's tip
/// when that has the same graph.
#[test]
fn a_moved_head_does_not_strand_an_unchanged_workspace() {
    for same_graph in [false, true] {
        let (_dir, repo) = graph();
        repo.create_branch("other", None).expect("branch");
        repo.checkout_branch("other").expect("checkout");
        if same_graph {
            let tx = repo.begin_write().expect("begin");
            tx.commit_allow_empty("empty", &[], None).expect("commit");
        } else {
            commit_node(&repo, 2, 2, "theirs");
        }
        repo.checkout_branch("main").expect("checkout");
        store_as_version_1(&repo, |_| true);
        for v in [5, 0] {
            let mut tx = repo.begin_write().expect("begin");
            tx.put_node(&node(0), &v_of(v)).expect("put");
            tx.save().expect("save");
        }
        assert_eq!(workspace_version(&repo), 2);
        let (main, other) = (heads(&repo)["main"], heads(&repo)["other"]);
        let full = repo.namespace().branch_ref("main");
        repo.store()
            .write_ref(&full, Some(&main), &other)
            .expect("move the branch");
        if same_graph {
            let next = commit_node(&repo, 3, 3, "next");
            let commit = repo.store().read_commit(&next).expect("read");
            assert_eq!(commit.expect("commit").parents, [other]);
        } else {
            assert_eq!(repo.workspace_commit().expect("at"), Some(main));
        }
    }
}

#[test]
fn migrate_brings_a_mixed_history_to_version_2_once() {
    let (_dir, repo) = graph();
    diverge(
        &repo,
        || commit_node(&repo, 1, 1, "ours"),
        || commit_node(&repo, 2, 2, "theirs"),
    );
    let other = manifest_at(&repo, "other");
    store_as_version_1(&repo, |_| true);
    // One commit in version 2 on top, on one branch.
    commit_node(&repo, 3, 3, "in version 2");
    let top = manifest_at(&repo, "main");
    let rechunk = Rechunk::new(top.chunk_params);

    let report = rewrite_history(&repo, &rechunk).expect("migrate");
    assert_eq!(report.refs_updated, 2);
    for entry in repo.log_all().expect("log") {
        assert_eq!(commit_version(&repo, &entry.id), 2);
    }
    assert_eq!(manifest_at(&repo, "main"), top);
    assert_eq!(manifest_at(&repo, "other"), other);
    assert_eq!(workspace_version(&repo), 2);
    assert!(!repo.is_dirty().expect("dirty"));
    assert_sound(&repo);

    let migrated = heads(&repo);
    let again = rewrite_history(&repo, &rechunk).expect("migrate");
    assert_eq!(again.refs_updated, 0);
    assert_eq!(heads(&repo), migrated);
}

/// A transform that keeps what each manifest says, as one from outside the crate
/// might, and so knows nothing of the secondary labels of a version-1 one.
struct Keep;

impl FormatTransform for Keep {
    fn transform(&self, _: &GitStore, old: &Manifest) -> Result<Manifest, GraphError> {
        Ok(old.clone())
    }

    fn describe(&self) -> String {
        "keep".to_owned()
    }
}

#[test]
fn any_history_rewrite_brings_every_commit_to_version_2() {
    let (_dir, repo) = graph();
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(2), &v_of(1)).expect("put");
    tx.commit("a second label", &[], None).expect("commit");
    let want = manifest_at(&repo, "main");
    assert!(matches!(want.secondary_labels, LabelMap::Stored(_)));
    store_as_version_1(&repo, |_| true);
    rewrite_history(&repo, &Keep).expect("rewrite");
    for entry in repo.log_all().expect("log") {
        assert_eq!(commit_version(&repo, &entry.id), 2);
    }
    assert_eq!(manifest_at(&repo, "main"), want);
    assert_sound(&repo);
}

/// A write, or the end of a commit.
#[derive(Debug, Clone)]
enum Op {
    Node(u8, i64),
    Delete(u8),
    Edge(u8, u8, i64),
    Commit,
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    let op = prop_oneof![
        4 => (0u8..5, 0i64..3).prop_map(|(id, v)| Op::Node(id, v)),
        1 => (0u8..5).prop_map(Op::Delete),
        2 => (0u8..5, 0u8..5, 0i64..3).prop_map(|(a, b, w)| Op::Edge(a, b, w)),
        2 => Just(Op::Commit),
    ];
    proptest::collection::vec(op, 1..10)
}

/// Write `ops` on the branch that is checked out, leaving out what the graph
/// would refuse. The two branches need messages of their own: the same change
/// made in the same second would be the same commit.
fn apply(repo: &Repository, message: &str, ops: &[Op]) {
    for ops in ops.split(|op| matches!(op, Op::Commit)) {
        let mut tx = repo.begin_write().expect("begin");
        for op in ops {
            match op {
                Op::Node(id, v) => tx.put_node(&node(*id), &v_of(*v)).expect("put"),
                Op::Delete(id) => {
                    for other in 0u8..5 {
                        tx.delete_edge(&edge(*id, other)).expect("delete");
                        tx.delete_edge(&edge(other, *id)).expect("delete");
                    }
                    tx.delete_node(&node(*id)).expect("delete");
                }
                Op::Edge(a, b, w) => {
                    for end in [a, b] {
                        tx.put_node(&node(*end), &v_of(0)).expect("put");
                    }
                    tx.put_edge(&edge(*a, *b), &w_record(*w)).expect("put");
                }
                Op::Commit => unreachable!("split on"),
            }
        }
        tx.commit_allow_empty(message, &[], None).expect("commit");
    }
}

proptest! {
    #![proptest_config(acetone_testkit::cases(48))]

    /// Whichever commits are in version 1, a merge has the outcome and the
    /// graph that it has with all of them in version 2, both ways round.
    #[test]
    fn a_merge_does_not_depend_on_format_versions(
        ours in ops(),
        theirs in ops(),
        old in proptest::collection::vec(any::<bool>(), 32),
        swap in any::<bool>(),
    ) {
        let merged = |old: Option<&[bool]>| {
            let (dir, repo) = graph();
            diverge(&repo, || apply(&repo, "ours", &ours), || apply(&repo, "theirs", &theirs));
            let before: Vec<Manifest> = ["main", "other"]
                .map(|name| manifest_at(&repo, name))
                .into();
            if let Some(old) = old {
                store_as_version_1(&repo, |i| old[i]);
            }
            let after: Vec<Manifest> = ["main", "other"]
                .map(|name| manifest_at(&repo, name))
                .into();
            assert!(before.iter().zip(&after).all(|(a, b)| a.is_same_graph(b)));
            let (into, from) = if swap { ("other", "main") } else { ("main", "other") };
            repo.checkout_branch(into).expect("checkout");
            assert!(!repo.is_dirty().expect("dirty"));
            let history = repo.log_all().expect("log");
            let conflicts = match repo.merge(from, "merge").expect("merge") {
                MergeOutcome::Conflicts(conflicts) => Some(conflicts),
                MergeOutcome::Merged(id) => {
                    assert_eq!(commit_version(&repo, &id), 2);
                    None
                }
                other => panic!("{other:?}"),
            };
            assert_eq!(workspace_version(&repo), 2);
            // Every commit there was is still there, by its hash.
            let now: BTreeSet<Hash> = repo.log_all().expect("log").iter().map(|e| e.id).collect();
            assert!(history.iter().all(|e| now.contains(&e.id)));
            let graph = repo.workspace_manifest().expect("workspace");
            if conflicts.is_none() {
                assert_sound(&repo);
            }
            drop(dir);
            (conflicts, graph)
        };
        let all_new = merged(None);
        prop_assert_eq!(&merged(Some(&old)), &all_new);
        prop_assert_eq!(&merged(Some(&[true; 32])), &all_new);
    }
}

/// Of several common ancestors, the one a merge is judged against is the same
/// graph in every mixture.
#[test]
fn a_criss_cross_has_the_same_merge_base_in_every_version() {
    for value in 0..6 {
        // Half of them have a node that contradicts its label, which only version
        // 2 records.
        let mistyped = usize::from(value % 2 == 1);
        let base = |old: [bool; 2]| {
            let (_dir, repo) = graph();
            if mistyped == 1 {
                let node = (
                    named_node("N", "text"),
                    NodeRecord::new([], BTreeMap::new()),
                );
                store_as_0_7_0(&repo, &[node], &[]);
                assert_eq!(manifest_at(&repo, "main").mistyped_labels.len(), 1);
            }
            diverge(
                &repo,
                || commit_node(&repo, 1, 10 + value, "ours"),
                || commit_node(&repo, 1, 20 + value, "theirs"),
            );
            let tips = heads(&repo);
            for (branch, other) in [("main", tips["other"]), ("other", tips["main"])] {
                repo.checkout_branch(branch).expect("checkout");
                let outcome = repo.merge(&other.to_hex(), "cross").expect("merge");
                assert!(matches!(outcome, MergeOutcome::Conflicts(_)));
                repo.resolve_all(ResolveSide::Ours).expect("resolve");
                let tx = repo.begin_write().expect("begin");
                tx.commit("cross", &[], None).expect("commit");
            }
            let new_ids = store_as_version_1(&repo, |i| {
                i.checked_sub(1 + mistyped)
                    .and_then(|i| old.get(i))
                    .is_some_and(|old| *old)
            });
            let ancestors = [tips["main"], tips["other"]].map(|id| new_ids[&id]);
            let tips = heads(&repo);
            let base = repo.merge_base(&tips["main"], &tips["other"]);
            let base = base.expect("merge base").expect("an ancestor");
            assert!(ancestors.contains(&base));
            manifest_at(&repo, &base.to_hex())
        };
        let all_new = base([false, false]);
        for old in [[false, true], [true, false], [true, true]] {
            assert!(base(old).is_same_graph(&all_new), "{value} {old:?}");
        }
    }
}
