//! Two worktrees and one branch (acetone-dxhx.2, ADR-0089): `checkout` and
//! `branch -d` keep them apart, and `commit` refuses a workspace whose branch
//! has moved, however that came about.

use acetone_graph::GraphError;
use acetone_graph::repo::{InitOptions, Repository, ResolveSide};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;
use acetone_store::{CommitStore, Hash};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    _dir: tempfile::TempDir,
    main: Repository,
    main_path: PathBuf,
    wt: Repository,
    wt_path: PathBuf,
    /// The commit both worktrees start from.
    base: Hash,
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn put(repo: &Repository, id: i64) {
    let mut tx = repo.begin_write().expect("begin");
    let key = NodeKey::new("N", vec![Value::Int(id)]).expect("key");
    tx.put_node(&key, &NodeRecord::new([], BTreeMap::new()))
        .expect("put");
    tx.save().expect("save");
}

fn commit(repo: &Repository, message: &str) -> Result<Hash, GraphError> {
    repo.begin_write()
        .expect("begin")
        .commit(message, &[], None)
}

fn ids(repo: &Repository, refspec: &str) -> Vec<String> {
    repo.snapshot(refspec)
        .expect("snapshot")
        .nodes()
        .expect("nodes")
        .iter()
        .map(|(key, _)| format!("{:?}", key.key()[0]))
        .collect()
}

fn parents(repo: &Repository, commit: &Hash) -> Vec<Hash> {
    let commit = repo.store().read_commit(commit).expect("read");
    commit.expect("commit exists").parents
}

/// `main` checked out in the first worktree, the second detached at its tip.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let main_path = dir.path().join("g.git");
    let main = Repository::init(&main_path, InitOptions::default()).expect("init");
    put(&main, 1);
    let base = commit(&main, "one").expect("commit");
    let wt_path = dir.path().join("wt");
    git(
        &main_path,
        &["worktree", "add", "--detach", wt_path.to_str().unwrap()],
    );
    let wt = Repository::open(&wt_path).expect("open worktree");
    Fixture {
        _dir: dir,
        main,
        main_path,
        wt,
        wt_path,
        base,
    }
}

/// Put both worktrees on `main` behind acetone's back, as `git worktree add
/// --force` or `git symbolic-ref` can.
fn both_on_main() -> Fixture {
    let f = fixture();
    git(&f.wt_path, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    f
}

fn assert_moved(result: Result<Hash, GraphError>, from: Option<Hash>, to: Option<Hash>) {
    match result {
        Err(GraphError::BranchMoved {
            name,
            started_from,
            tip,
            ..
        }) => assert_eq!((name.as_str(), started_from, tip), ("main", from, to)),
        other => panic!("expected BranchMoved, got {other:?}"),
    }
}

#[test]
fn checkout_refuses_a_branch_another_worktree_holds() {
    let f = fixture();
    let real = |p: &Path| p.canonicalize().expect("path");
    match f.wt.checkout_branch("main") {
        Err(GraphError::BranchHeld { name, worktree }) => {
            assert_eq!(name, "main");
            assert_eq!(real(&worktree), real(&f.main_path));
        }
        other => panic!("expected BranchHeld, got {other:?}"),
    }
    // The other way round, naming the linked worktree.
    f.main.create_branch("side", None).expect("branch");
    f.wt.checkout_branch("side").expect("checkout");
    match f.main.checkout_branch("side") {
        Err(GraphError::BranchHeld { worktree, .. }) => {
            assert_eq!(real(&worktree), real(&f.wt_path));
        }
        other => panic!("expected BranchHeld, got {other:?}"),
    }
    // Staying put is no checkout, and a branch given up is free again.
    f.main.checkout_branch("main").expect("already there");
    f.main.create_branch("other", None).expect("branch");
    f.main.checkout_branch("other").expect("checkout");
    f.wt.checkout_branch("main").expect("main is free now");
}

#[test]
fn a_bare_repository_acetone_never_wrote_in_holds_no_branch() {
    // A bare clone used only as a home for worktrees: its HEAD names a branch,
    // but nobody works there.
    let dir = tempfile::tempdir().expect("tempdir");
    let origin = dir.path().join("origin.git");
    let repo = Repository::init(&origin, InitOptions::default()).expect("init");
    put(&repo, 1);
    commit(&repo, "one").expect("commit");
    git(dir.path(), &["clone", "--bare", "origin.git", "hub.git"]);
    let hub = dir.path().join("hub.git");
    git(&hub, &["worktree", "add", "--detach", "../wt"]);
    let wt = Repository::open(&dir.path().join("wt")).expect("open");
    wt.checkout_branch("main").expect("nothing holds main");
}

#[test]
fn commit_refuses_once_the_branch_has_moved() {
    // The second commit used to be written over the first one's tree, so its
    // diff removed node 2.
    let f = both_on_main();
    put(&f.wt, 3);
    put(&f.main, 2);
    let two = commit(&f.main, "two").expect("commit");
    assert_moved(commit(&f.wt, "three"), Some(f.base), Some(two));
    // A commit that also carries writes leaves the workspace as it was.
    let before = f.wt.workspace_manifest().expect("manifest");
    let mut tx = f.wt.begin_write().expect("begin");
    let key = NodeKey::new("N", vec![Value::Int(4)]).expect("key");
    tx.put_node(&key, &NodeRecord::new([], BTreeMap::new()))
        .expect("put");
    assert_moved(tx.commit("four", &[], None), Some(f.base), Some(two));
    assert_eq!(f.wt.workspace_manifest().expect("manifest"), before);
    assert_eq!(f.main.head_commit().expect("head"), Some(two));
}

#[test]
fn commit_refuses_when_the_change_is_made_after_the_move() {
    // The workspace was clean when the branch moved, and still holds the old
    // tip's content when the change is staged.
    let f = both_on_main();
    put(&f.wt, 3);
    let three = commit(&f.wt, "three").expect("commit");
    f.main.discard_workspace().expect("reload");
    put(&f.main, 2);
    let two = commit(&f.main, "two").expect("commit");
    put(&f.wt, 4);
    assert_moved(commit(&f.wt, "four"), Some(three), Some(two));
}

#[test]
fn stranded_changes_move_to_a_branch_at_their_start_and_merge() {
    let f = both_on_main();
    put(&f.wt, 3);
    put(&f.main, 2);
    commit(&f.main, "two").expect("commit");
    assert!(commit(&f.wt, "three").is_err());

    // Only a branch at the commit they started from takes them.
    f.wt.create_branch("elsewhere", Some("main"))
        .expect("branch");
    assert!(matches!(
        f.wt.checkout_branch("elsewhere"),
        Err(GraphError::DirtyWorkspace)
    ));
    f.wt.create_branch("rescue", Some(&f.base.to_hex()))
        .expect("branch");
    f.wt.checkout_branch("rescue").expect("checkout");
    let three = commit(&f.wt, "three").expect("commit");
    assert_eq!(parents(&f.wt, &three), [f.base]);
    assert_eq!(ids(&f.wt, "rescue"), ["Int(1)", "Int(3)"]);
    f.main.merge("rescue", "merge").expect("merge");
    assert_eq!(ids(&f.main, "main"), ["Int(1)", "Int(2)", "Int(3)"]);
}

#[test]
fn discard_moves_the_workspace_to_the_new_tip() {
    let f = both_on_main();
    put(&f.wt, 3);
    put(&f.main, 2);
    let two = commit(&f.main, "two").expect("commit");
    assert!(f.wt.discard_workspace().expect("discard"));
    put(&f.wt, 3);
    let three = commit(&f.wt, "three").expect("commit");
    assert_eq!(parents(&f.wt, &three), [two]);
    assert_eq!(ids(&f.wt, "main"), ["Int(1)", "Int(2)", "Int(3)"]);
}

#[test]
fn a_head_naming_no_branch_refuses_to_commit_and_gives_its_changes_back() {
    let f = fixture();
    put(&f.main, 2);
    git(&f.main_path, &["symbolic-ref", "HEAD", "refs/heads/mian"]);
    let error = commit(&f.main, "two").expect_err("no such branch");
    assert!(
        matches!(&error, GraphError::BranchMoved { tip: None, started_from, .. }
            if *started_from == Some(f.base)),
        "{error:?}"
    );
    // `discard` would empty the workspace here.
    assert!(!error.to_string().contains("discard"), "{error}");
    f.main.checkout_branch("main").expect("checkout");
    let two = commit(&f.main, "two").expect("commit");
    assert_eq!(parents(&f.main, &two), [f.base]);
    assert_eq!(ids(&f.main, "main"), ["Int(1)", "Int(2)"]);
}

#[test]
fn dirty_changes_are_not_carried_to_a_branch_while_their_own_stands() {
    // The carry is a way out, not a new meaning for checkout.
    let f = fixture();
    f.main.create_branch("other", None).expect("branch");
    put(&f.main, 2);
    assert!(matches!(
        f.main.checkout_branch("other"),
        Err(GraphError::DirtyWorkspace)
    ));
}

#[test]
fn a_merge_in_progress_is_not_carried_and_its_branch_must_stand_still() {
    let f = both_on_main();
    let set = |repo: &Repository, v: i64| {
        let mut tx = repo.begin_write().expect("begin");
        let key = NodeKey::new("N", vec![Value::Int(1)]).expect("key");
        let props = BTreeMap::from([("v".to_string(), Value::Int(v))]);
        tx.put_node(&key, &NodeRecord::new([], props)).expect("put");
        tx.commit("set", &[], None).expect("commit")
    };
    f.main.create_branch("side", None).expect("branch");
    f.main.checkout_branch("side").expect("checkout");
    set(&f.main, 1);
    let ours = set(&f.wt, 2);
    f.wt.merge("side", "merge").expect("merge");
    assert!(f.wt.merge_head().expect("merge head").is_some());
    f.wt.resolve_all(acetone_graph::repo::ResolveSide::Theirs)
        .expect("resolve");
    // `main` moves back underneath the merge.
    git(
        &f.main_path,
        &["update-ref", "refs/heads/main", &f.base.to_hex()],
    );
    f.wt.create_branch("rescue", Some(&ours.to_hex()))
        .expect("branch");
    assert!(matches!(
        f.wt.checkout_branch("rescue"),
        Err(GraphError::MergeInProgress)
    ));
    let refused = commit(&f.wt, "done");
    // `discard` and `checkout` refuse during a merge, so neither is advised.
    let advice = refused.as_ref().expect_err("refused").to_string();
    assert!(advice.contains("merge --abort"), "{advice}");
    assert!(!advice.contains("discard"), "{advice}");
    assert_moved(refused, Some(ours), Some(f.base));
    f.wt.abort_merge().expect("the advice works");
    assert!(!f.wt.is_dirty().expect("dirty"));
}

#[test]
fn a_first_write_records_its_start_even_while_the_branch_moves() {
    // A worktree acetone has not written in reads the branch's own commit. The
    // content and the start must come from one read of it: from two, with a
    // move in between, the start was lost and `commit` checked nothing.
    use acetone_store::RefStore;
    let f = both_on_main();
    put(&f.main, 2);
    let two = commit(&f.main, "two").expect("commit");
    let path = f.wt_path.clone();
    let writer = std::thread::spawn(move || {
        let wt = Repository::open(&path).expect("open");
        let first_write = |_: &u32| {
            put(&wt, 3);
            let start = recorded_start(&wt);
            let ws = wt.namespace().workspace_ref();
            wt.store().delete_ref(ws).expect("forget the workspace");
            start.is_none()
        };
        (0..300).filter(first_write).count()
    });
    // Moved as files, as git does it: through acetone's ref lock, a loop like
    // this would keep the writer out.
    let branch = f.main_path.join("refs/heads/main");
    let next = f.main_path.join("next");
    for tip in [f.base, two].iter().cycle() {
        if writer.is_finished() {
            break;
        }
        std::fs::write(&next, format!("{}\n", tip.to_hex())).expect("write");
        std::fs::rename(&next, &branch).expect("move");
    }
    let unknown = writer.join().expect("writer");
    assert_eq!(unknown, 0, "first writes that recorded no start");
}

#[test]
fn a_main_worktree_holds_its_branch_wherever_its_git_directory_is() {
    // With `--separate-git-dir` nothing in the repository says where the
    // checkout is, but it is still not a bare one.
    let dir = tempfile::tempdir().expect("tempdir");
    let origin = dir.path().join("origin.git");
    let repo = Repository::init(&origin, InitOptions::default()).expect("init");
    put(&repo, 1);
    commit(&repo, "one").expect("commit");
    for (name, args) in [
        ("plain", vec![]),
        ("split", vec!["--separate-git-dir=store"]),
    ] {
        let checkout = dir.path().join(name);
        git(
            dir.path(),
            &[&["clone", "-q"], &args[..], &["origin.git", name]].concat(),
        );
        let linked = format!("../{name}-linked");
        git(&checkout, &["worktree", "add", "-q", "--detach", &linked]);
        let wt = Repository::open(&checkout.join(&linked)).expect("open");
        for refused in [
            wt.checkout_branch("main"),
            wt.delete_branch("main").map(drop),
        ] {
            assert!(
                matches!(refused, Err(GraphError::BranchHeld { .. })),
                "{name}: {refused:?}"
            );
        }
    }
}

#[test]
fn a_damaged_worktree_entry_is_named() {
    let f = fixture();
    f.main.create_branch("side", None).expect("branch");
    let head = f.main_path.join("worktrees/wt/HEAD");
    for damage in [Some("garbage"), None] {
        match damage {
            Some(text) => std::fs::write(&head, text).expect("write"),
            None => std::fs::remove_file(&head).expect("remove"),
        }
        for refused in [
            f.main.checkout_branch("side"),
            f.main.delete_branch("side").map(drop),
        ] {
            let error = refused.expect_err("cannot tell").to_string();
            let shown = f.wt_path.to_str().expect("path");
            assert!(error.contains(shown), "{damage:?}: {error}");
            assert!(error.contains("worktree prune"), "{error}");
        }
    }

    // The main worktree can hold the repository itself, so the advice there
    // must never be to delete it.
    let f = fixture();
    f.main.create_branch("side", None).expect("branch");
    std::fs::write(f.main_path.join("HEAD"), "garbage").expect("write");
    let refused = f.wt.checkout_branch("side");
    let error = refused.expect_err("cannot tell").to_string();
    let main = f.main_path.canonicalize().expect("path");
    assert!(error.contains(main.to_str().expect("path")), "{error}");
    assert!(error.contains("repair its HEAD"), "{error}");
    assert!(!error.contains("delete"), "{error}");
}

#[test]
fn a_first_commit_does_not_land_on_somebody_elses() {
    let dir = tempfile::tempdir().expect("tempdir");
    let one = Repository::init(&dir.path().join("a.git"), InitOptions::default()).expect("init");
    put(&one, 1);
    // Another process gives the unborn branch its first commit.
    let other = Repository::init(&dir.path().join("b.git"), InitOptions::default()).expect("init");
    put(&other, 2);
    let first = commit(&other, "first").expect("commit");
    git(
        &dir.path().join("a.git"),
        &["fetch", "-q", "../b.git", "main:main", "--update-head-ok"],
    );
    assert_moved(commit(&one, "mine"), None, Some(first));
}

#[test]
fn a_workspace_that_does_not_say_where_it_started_still_commits() {
    // Written by a version without the record: nothing to judge by, so the
    // commit goes ahead as it always did, and the next workspace has one.
    let f = fixture();
    put(&f.main, 2);
    let store = f.main.store();
    let ws = f.main.namespace().workspace_ref().to_owned();
    use acetone_store::RefStore;
    let tree = store.read_ref(&ws).expect("read").expect("workspace");
    assert!(store.workspace_start(&tree).expect("start").is_some());
    let manifest = f.main.workspace_manifest().expect("manifest").encode();
    let anchors = match store.workspace_anchors(&tree).expect("anchors") {
        acetone_store::WorkspaceAnchors::Anchored(set) => set.into_iter().collect::<Vec<_>>(),
        other => panic!("unexpected {other:?}"),
    };
    let old = store
        .write_workspace_tree(&manifest, &anchors)
        .expect("write");
    assert_eq!(store.workspace_start(&old).expect("start"), None);
    store.write_ref(&ws, Some(&tree), &old).expect("swing");
    let two = commit(&f.main, "two").expect("commit");
    let tree = store.read_ref(&ws).expect("read").expect("workspace");
    assert_eq!(
        store.workspace_start(&tree).expect("start"),
        Some(acetone_store::WorkspaceStart::Commit(two))
    );
}

#[test]
fn delete_refuses_a_branch_another_worktree_holds() {
    let f = fixture();
    f.main.create_branch("side", None).expect("branch");
    f.wt.checkout_branch("side").expect("checkout");
    put(&f.wt, 3);
    assert!(matches!(
        f.main.delete_branch("side"),
        Err(GraphError::BranchHeld { .. })
    ));
    let three = commit(&f.wt, "three").expect("commit");
    assert_eq!(parents(&f.wt, &three), [f.base]);

    // Deleted by plain git instead: the commit is refused, not orphaned.
    put(&f.wt, 4);
    git(&f.main_path, &["update-ref", "-d", "refs/heads/side"]);
    assert!(matches!(
        commit(&f.wt, "four"),
        Err(GraphError::BranchMoved { tip: None, .. })
    ));
}

#[test]
fn delete_ref_at_deletes_only_the_expected_value() {
    use acetone_store::{RefStore, StoreError};
    let f = fixture();
    put(&f.main, 2);
    let two = commit(&f.main, "two").expect("commit");
    let store = f.main.store();
    f.main.create_branch("side", None).expect("branch");
    for (name, expected) in [("refs/heads/side", f.base), ("refs/heads/absent", two)] {
        assert!(matches!(
            store.delete_ref_at(name, &expected),
            Err(StoreError::CasFailed { .. })
        ));
    }
    assert_eq!(store.read_ref("refs/heads/side").expect("read"), Some(two));
    store
        .delete_ref_at("refs/heads/side", &two)
        .expect("delete");
    assert_eq!(store.read_ref("refs/heads/side").expect("read"), None);
}

#[test]
fn a_co_tenant_graphs_worktrees_share_a_branch_and_cannot_undo_each_other() {
    // One graph `HEAD` serves every worktree, so no checkout is refused and
    // the check in `commit` is all there is.
    let dir = tempfile::tempdir().expect("tempdir");
    let project = dir.path().join("project");
    git(dir.path(), &["init", "-q", "-b", "code", "project"]);
    let id = ["-c", "user.name=T", "-c", "user.email=t@example.invalid"];
    git(
        &project,
        &[&id[..], &["commit", "-q", "--allow-empty", "-m", "code"]].concat(),
    );
    let one = Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init");
    put(&one, 1);
    let base = commit(&one, "one").expect("commit");
    git(&project, &["worktree", "add", "-q", "--detach", "../wt"]);
    let two = Repository::open(&dir.path().join("wt")).expect("open");
    two.checkout_branch("main").expect("not held");
    put(&two, 3);
    put(&one, 2);
    let tip = commit(&one, "two").expect("commit");
    assert_moved(commit(&two, "three"), Some(base), Some(tip));
    assert_eq!(ids(&one, "main"), ["Int(1)", "Int(2)"]);
}

/// Two worktrees of one co-tenant graph, whose `HEAD` they share. `main` and
/// `other` give node 1 the values 1 and 2 for `v`, and `one` has a merge of
/// `other` into `main` stopped on that conflict. Returns the two, and the tips
/// of `main` and `other`.
fn co_tenant_merge(dir: &Path) -> (Repository, Repository, Hash, Hash) {
    let project = dir.join("project");
    git(dir, &["init", "-q", "-b", "code", "project"]);
    let id = ["-c", "user.name=T", "-c", "user.email=t@example.invalid"];
    git(
        &project,
        &[&id[..], &["commit", "-q", "--allow-empty", "-m", "code"]].concat(),
    );
    let one = Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init");
    git(&project, &["worktree", "add", "-q", "--detach", "../wt"]);
    let set = |v: i64| {
        let mut tx = one.begin_write().expect("begin");
        tx.put_node(&key(1), &value(v)).expect("put");
        tx.commit("set", &[], None).expect("commit")
    };
    set(0);
    let two = Repository::open(&dir.join("wt")).expect("open");
    one.create_branch("other", None).expect("branch");
    one.checkout_branch("other").expect("checkout");
    let theirs = set(2);
    one.checkout_branch("main").expect("checkout");
    let ours = set(1);
    one.merge("other", "merge").expect("merge");
    assert_eq!(one.merge_head().expect("merge head"), Some(theirs));
    (one, two, ours, theirs)
}

fn key(id: i64) -> NodeKey {
    NodeKey::new("N", vec![Value::Int(id)]).expect("key")
}

fn value(v: i64) -> NodeRecord {
    NodeRecord::new([], BTreeMap::from([("v".to_owned(), Value::Int(v))]))
}

/// acetone-dxhx.17: the merge is settled for `other`, so its workspace equals
/// that branch, and the other worktree checks it out. A commit there would be
/// an ordinary one on `other`, and would drop the merge.
#[test]
fn a_live_merge_outlives_a_checkout_of_the_merged_branch() {
    for write_first in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let (one, two, ours, theirs) = co_tenant_merge(dir.path());
        one.resolve_all(ResolveSide::Theirs).expect("resolve");
        two.checkout_branch("other").expect("checkout");

        // The write is saved before the commit, or is part of it.
        if write_first {
            put(&one, 2);
        }
        let mut tx = one.begin_write().expect("begin");
        tx.put_node(&key(3), &value(3)).expect("put");
        let refused = tx.commit("on the wrong branch", &[], None);
        let refused = refused.expect_err("refused");
        let advice = refused.to_string();
        assert!(advice.contains("another worktree"), "{advice}");
        match refused {
            GraphError::BranchMoved {
                name,
                started_from,
                tip,
                ..
            } => assert_eq!(
                (name.as_str(), started_from, tip),
                ("other", Some(ours), Some(theirs))
            ),
            other => panic!("expected BranchMoved, got {other:?}"),
        }
        assert_eq!(one.merge_head().expect("merge head"), Some(theirs));
        assert_eq!(two.head_commit().expect("head"), Some(theirs));

        // The advice works, and the merge keeps what was settled.
        two.checkout_branch("main").expect("back");
        let merged = commit(&one, "merged").expect("completes");
        assert_eq!(parents(&one, &merged), [ours, theirs]);
        assert_eq!(one.merge_head().expect("merge head"), None);
        let snapshot = one.snapshot("main").expect("snapshot");
        let settled = snapshot.get_node(&key(1)).expect("read");
        assert_eq!(settled, Some(value(2)));
    }
}

/// `ours` is where the merge began, whatever is checked out meanwhile.
#[test]
fn a_conflict_is_settled_for_the_branch_the_merge_began_on() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (one, two, ours, theirs) = co_tenant_merge(dir.path());
    two.checkout_branch("other").expect("checkout");
    assert_eq!(one.merge_ours().expect("ours"), ours);
    assert_eq!(one.conflicts().expect("conflicts").len(), 1);
    one.resolve_all(ResolveSide::Ours).expect("resolve");
    // Settled for `main`, the workspace equals that branch.
    assert_eq!(one.merge_ours().expect("ours"), ours);
    let settled = one.workspace_snapshot().expect("snapshot");
    let settled = settled.get_node(&key(1)).expect("read");
    assert_eq!(settled, Some(value(1)));
    two.checkout_branch("main").expect("back");
    let merged = commit(&one, "merged").expect("completes");
    assert_eq!(parents(&one, &merged), [ours, theirs]);
}

/// The start the workspace has on record, not the one worked out for it.
fn recorded_start(repo: &Repository) -> Option<acetone_store::WorkspaceStart> {
    use acetone_store::RefStore;
    let store = repo.store();
    let tree = store.read_ref(repo.namespace().workspace_ref());
    let tree = tree.expect("read").expect("workspace");
    store.workspace_start(&tree).expect("start")
}

#[test]
fn a_fast_forward_and_a_migration_record_the_new_tip() {
    use acetone_store::WorkspaceStart;
    let f = fixture();
    f.main.create_branch("side", None).expect("branch");
    f.main.checkout_branch("side").expect("checkout");
    put(&f.main, 2);
    let two = commit(&f.main, "two").expect("commit");
    f.main.checkout_branch("main").expect("checkout");
    assert_eq!(
        recorded_start(&f.main),
        Some(WorkspaceStart::Commit(f.base))
    );
    f.main.merge("side", "merge").expect("fast-forward");
    assert_eq!(recorded_start(&f.main), Some(WorkspaceStart::Commit(two)));

    let params = acetone_prolly::ChunkParams::new(512, 10, 8192).expect("params");
    acetone_graph::rewrite_history(&f.main, &acetone_graph::Rechunk::new(params)).expect("migrate");
    let new = f.main.head_commit().expect("head").expect("commit");
    assert_ne!(new, two);
    assert_eq!(recorded_start(&f.main), Some(WorkspaceStart::Commit(new)));
}
