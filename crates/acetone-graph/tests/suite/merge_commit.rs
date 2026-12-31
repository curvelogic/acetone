//! Integration tests for the commit-graph merge wrapper
//! ([`Repository::merge`], acetone-14c.2 part 2): merge-base resolution,
//! fast-forward and up-to-date short-circuits, two-parent merge commits for
//! a clean three-way merge, and conflict reporting that leaves the
//! repository untouched. Determinism (Invariant #4) is checked on the
//! merged manifest *content* — git commit timestamps are wall-clock, so the
//! merge commit's own hash is not reproducible, but its tree is.

use crate::common::{assert_sound, commit_node, init, manifest_bytes, node, v_record};
use acetone_graph::GraphError;
use acetone_graph::merge::{MergeConflict, MergeOutcome};
use acetone_graph::repo::Repository;
use acetone_store::CommitStore;

/// Delete one node and commit; returns the new commit hash.
fn delete_node(repo: &Repository, id: u8, message: &str) -> acetone_store::Hash {
    let mut tx = repo.begin_write().expect("begin");
    tx.delete_node(&node(id)).expect("delete");
    tx.commit(message, &[], None).expect("commit")
}

#[test]
fn merging_an_ancestor_is_up_to_date() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let base = commit_node(&repo, 1, 10, "base");
    repo.create_branch("old", Some(&base.to_hex()))
        .expect("branch");
    let head = commit_node(&repo, 2, 20, "advance main");

    // `old` points at `base`, an ancestor of the current head.
    match repo.merge("old", "merge old").expect("merge") {
        MergeOutcome::AlreadyUpToDate => {}
        other => panic!("expected AlreadyUpToDate, got {other:?}"),
    }
    // The branch did not move and the workspace is not left dirty.
    assert_eq!(repo.head_commit().expect("head"), Some(head));
    assert!(!repo.is_dirty().expect("dirty"));
}

#[test]
fn merging_a_descendant_fast_forwards() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let base = commit_node(&repo, 1, 10, "base");
    // `feature` diverges ahead of main by one commit.
    repo.create_branch("feature", Some(&base.to_hex()))
        .expect("branch");
    repo.checkout_branch("feature").expect("checkout");
    let feature_head = commit_node(&repo, 2, 20, "feature work");
    repo.checkout_branch("main").expect("checkout main");
    assert_eq!(repo.head_commit().expect("head"), Some(base));

    match repo.merge("feature", "merge feature").expect("merge") {
        MergeOutcome::FastForward(h) => assert_eq!(h, feature_head),
        other => panic!("expected FastForward, got {other:?}"),
    }
    // main now points at feature's head, no merge commit created.
    assert_eq!(repo.head_commit().expect("head"), Some(feature_head));
    let commit = repo
        .store()
        .read_commit(&feature_head)
        .expect("read")
        .unwrap();
    assert_eq!(
        commit.parents,
        vec![base],
        "fast-forward adds no merge commit"
    );
    // The workspace matches the fast-forwarded state.
    assert!(!repo.is_dirty().expect("dirty"));
    assert_eq!(
        repo.workspace_manifest().expect("ws").encode(),
        manifest_bytes(&repo, "feature")
    );
}

#[test]
fn clean_three_way_merge_creates_a_two_parent_commit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let base = commit_node(&repo, 1, 10, "base");
    // theirs (branch `other` at base) adds node 3.
    repo.create_branch("other", Some(&base.to_hex()))
        .expect("branch");
    repo.checkout_branch("other").expect("checkout");
    let theirs = commit_node(&repo, 3, 30, "add 3 on other");
    // ours (main) adds node 2.
    repo.checkout_branch("main").expect("checkout");
    let ours = commit_node(&repo, 2, 20, "add 2 on main");

    let merge_commit = match repo.merge("other", "merge other").expect("merge") {
        MergeOutcome::Merged(h) => h,
        other => panic!("expected Merged, got {other:?}"),
    };

    // The branch advanced to the merge commit, which has both tips as parents.
    assert_eq!(repo.head_commit().expect("head"), Some(merge_commit));
    let commit = repo
        .store()
        .read_commit(&merge_commit)
        .expect("read")
        .unwrap();
    assert_eq!(
        commit.parents,
        vec![ours, theirs],
        "merge commit records [ours, theirs] in order"
    );

    // Content: the merged version is the union {1,2,3}, byte-identical to a
    // direct build (Invariant #1). Compare against an oracle repo.
    let odir = tempfile::tempdir().expect("tempdir");
    let orepo = init(odir.path());
    let mut tx = orepo.begin_write().expect("begin");
    for (id, v) in [(1, 10), (2, 20), (3, 30)] {
        tx.put_node(&node(id), &v_record(v)).expect("put");
    }
    let ocommit = tx.commit("oracle", &[], None).expect("commit");
    assert_eq!(
        manifest_bytes(&repo, &merge_commit.to_hex()),
        manifest_bytes(&orepo, &ocommit.to_hex()),
        "merged manifest equals a direct build of the union"
    );

    // The workspace tracks the merge, and the repository verifies clean.
    assert!(!repo.is_dirty().expect("dirty"));
    assert_sound(&repo);
}

#[test]
fn conflicting_merge_reports_conflicts_and_changes_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let base = commit_node(&repo, 1, 10, "base");
    // Both sides change node 1 to different values -> a genuine conflict.
    repo.create_branch("other", Some(&base.to_hex()))
        .expect("branch");
    repo.checkout_branch("other").expect("checkout");
    commit_node(&repo, 1, 12, "other sets 1=12");
    repo.checkout_branch("main").expect("checkout");
    let ours = commit_node(&repo, 1, 11, "main sets 1=11");

    match repo.merge("other", "merge other").expect("merge") {
        MergeOutcome::Conflicts(conflicts) => {
            assert_eq!(conflicts.len(), 1);
            let MergeConflict::Cell(cell) = &conflicts[0] else {
                panic!("expected a cell conflict, got {:?}", conflicts[0]);
            };
            assert_eq!(cell.key, node(1).encode().expect("encode"));
        }
        other => panic!("expected Conflicts, got {other:?}"),
    }
    // A conflicted merge writes no commit — the branch stays on our tip — but
    // it now enters merge-in-progress state (acetone-14c.4): MERGE_HEAD names
    // theirs and the workspace carries the persisted conflict.
    assert_eq!(repo.head_commit().expect("head"), Some(ours));
    assert!(repo.merge_head().expect("merge head").is_some());
    assert_eq!(repo.conflicts().expect("conflicts").len(), 1);
}

#[test]
fn disjoint_deletions_and_additions_merge_cleanly() {
    // theirs deletes a node; ours adds one — disjoint, so a clean merge.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(1), &v_record(10)).expect("put");
    tx.put_node(&node(2), &v_record(20)).expect("put");
    let base = tx.commit("base", &[], None).expect("commit");

    repo.create_branch("other", Some(&base.to_hex()))
        .expect("branch");
    repo.checkout_branch("other").expect("checkout");
    delete_node(&repo, 2, "other deletes 2");
    repo.checkout_branch("main").expect("checkout");
    commit_node(&repo, 3, 30, "main adds 3");

    match repo.merge("other", "merge other").expect("merge") {
        MergeOutcome::Merged(h) => {
            // Merged version holds {1,3}: 2 was deleted, 3 was added.
            let snap = repo.snapshot(&h.to_hex()).expect("snapshot");
            assert!(snap.get_node(&node(1)).expect("get").is_some());
            assert!(snap.get_node(&node(2)).expect("get").is_none());
            assert!(snap.get_node(&node(3)).expect("get").is_some());
        }
        other => panic!("expected Merged, got {other:?}"),
    }
}

#[test]
fn merge_refuses_a_dirty_workspace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let base = commit_node(&repo, 1, 10, "base");
    repo.create_branch("other", Some(&base.to_hex()))
        .expect("branch");
    repo.checkout_branch("other").expect("checkout");
    commit_node(&repo, 2, 20, "other work");
    repo.checkout_branch("main").expect("checkout");

    // Stage an uncommitted change on main.
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(9), &v_record(90)).expect("put");
    tx.save().expect("save");
    assert!(repo.is_dirty().expect("dirty"));

    let err = repo.merge("other", "merge other").expect_err("must refuse");
    assert!(
        matches!(err, GraphError::DirtyWorkspace),
        "expected DirtyWorkspace, got {err:?}"
    );
}

#[test]
fn merge_content_does_not_depend_on_the_history_of_either_side() {
    // Two repositories reach the same base, ours and theirs by different
    // edits: the merged manifest is the same (Invariant #4), though the
    // commits are not.
    fn merged_manifest(roundabout: bool) -> Vec<u8> {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = init(dir.path());
        let base = commit_node(&repo, 1, 10, "base");
        repo.create_branch("other", Some(&base.to_hex()))
            .expect("branch");
        // Each side adds two nodes: at once and in order, or the last one
        // first, with a value and a node that do not stay.
        let add = |ids: [u8; 2]| {
            if roundabout {
                commit_node(&repo, ids[1], 99, "add the last with another value");
                commit_node(&repo, ids[0] + 100, 1, "add a node that goes");
                commit_node(&repo, ids[0], ids[0].into(), "add the first");
                delete_node(&repo, ids[0] + 100, "it goes");
                commit_node(&repo, ids[1], ids[1].into(), "correct the last");
            } else {
                commit_node(&repo, ids[0], ids[0].into(), "add the first");
                commit_node(&repo, ids[1], ids[1].into(), "add the last");
            }
        };
        repo.checkout_branch("other").expect("checkout");
        add([4, 5]);
        repo.checkout_branch("main").expect("checkout");
        add([2, 3]);
        match repo.merge("other", "merge other").expect("merge") {
            MergeOutcome::Merged(h) => manifest_bytes(&repo, &h.to_hex()),
            other => panic!("expected Merged, got {other:?}"),
        }
    }
    assert_eq!(merged_manifest(false), merged_manifest(true));
}
