//! `Repository::attach_co_tenant` (acetone-gufe): reattach a cloned
//! co-tenant graph — the three-command git dance every consumer used to
//! embed, done natively, idempotently, sharing the ref shape with
//! init/open through `GraphRefNamespace`.

use std::path::Path;
use std::process::Command;

use acetone_graph::GraphError;
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Code Dev",
            "-c",
            "user.email=dev@example.invalid",
        ])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

fn node(key: i64) -> NodeKey {
    NodeKey::new("N", vec![Value::Int(key)]).expect("key")
}

/// A code repo with one commit, a co-tenant graph `g` with one committed
/// node, cloned to `clone/` — the exact state `attach` exists for.
fn cloned_co_tenant() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tmp");
    let origin = dir.path().join("origin");
    std::fs::create_dir(&origin).expect("mkdir");
    git(&origin, &["-c", "init.defaultBranch=main", "init"]);
    std::fs::write(origin.join("code.txt"), "code").expect("write");
    git(&origin, &["add", "code.txt"]);
    git(&origin, &["commit", "-m", "code"]);

    let repo = Repository::init_co_tenant(&origin, "g", InitOptions::default()).expect("init g");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(1), &NodeRecord::new([], Default::default()))
        .expect("put");
    tx.commit("add 1", &[], None).expect("commit");
    drop(repo);

    let clone = dir.path().join("clone");
    git(
        dir.path(),
        &["clone", origin.to_str().unwrap(), clone.to_str().unwrap()],
    );
    (dir, clone)
}

#[test]
fn attach_makes_a_cloned_graph_readable_and_is_idempotent() {
    let (_dir, clone) = cloned_co_tenant();

    // Before attach: the graph is invisible (no marker in the clone).
    assert!(
        Repository::open_graph(&clone, "g").is_err(),
        "a fresh clone has no local graph state"
    );

    // Discovery: with no name given, the sole candidate attaches.
    let outcome = Repository::attach_co_tenant(&clone, None).expect("attach");
    assert_eq!(outcome.graph, "g");
    assert!(outcome.marker_written);
    assert!(outcome.head_set);
    assert_eq!(outcome.branches_created, vec!["main".to_owned()]);

    // The graph now reads: the committed node is visible.
    let repo = Repository::open_graph(&clone, "g").expect("open attached");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    assert!(
        snapshot.get_node(&node(1)).expect("get").is_some(),
        "the cloned graph's committed state reads after attach"
    );
    drop(repo);

    // Idempotent: a second attach changes nothing and says so.
    let again = Repository::attach_co_tenant(&clone, Some("g")).expect("re-attach");
    assert!(!again.marker_written, "{again:?}");
    assert!(!again.head_set, "{again:?}");
    assert!(again.branches_created.is_empty(), "{again:?}");
}

/// A graph an earlier acetone made under a name `init` now refuses
/// (ADR-0085) still attaches from a clone, once it is named.
#[test]
fn a_graph_with_a_reserved_name_attaches_only_when_named() {
    let (_dir, clone) = cloned_co_tenant();
    let main = git(&clone, &["rev-parse", "refs/remotes/origin/acetone/g/main"]);
    let reserved = "refs/remotes/origin/acetone/workspace/main";
    git(&clone, &["update-ref", reserved, &main]);

    // Beside another graph it is listed, not skipped.
    match Repository::attach_co_tenant(&clone, None) {
        Err(GraphError::AmbiguousAttach { candidates }) => {
            assert_eq!(candidates, ["g", "workspace"]);
        }
        other => panic!("both graphs must be offered: {other:?}"),
    }

    // Alone, the refusal names it and says how to go on.
    git(
        &clone,
        &["update-ref", "-d", "refs/remotes/origin/acetone/g/main"],
    );
    match Repository::attach_co_tenant(&clone, None) {
        Err(GraphError::NoAttachableGraph { reason }) => {
            assert!(reason.contains("\"workspace\""), "{reason}");
            assert!(reason.contains("--graph"), "{reason}");
        }
        other => panic!("a reserved name must be asked for: {other:?}"),
    }

    let outcome = Repository::attach_co_tenant(&clone, Some("workspace")).expect("attach");
    assert!(outcome.marker_written && outcome.head_set);
    let repo = Repository::open_graph(&clone, "workspace").expect("open attached");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    assert!(snapshot.get_node(&node(1)).expect("get").is_some());
    drop(repo);

    // Once attached, running it again needs no name.
    let again = Repository::attach_co_tenant(&clone, None).expect("re-attach");
    assert_eq!(again.graph, "workspace");
    assert!(!again.marker_written, "{again:?}");
}

#[test]
fn attach_refuses_when_nothing_is_attachable() {
    let dir = tempfile::tempdir().expect("tmp");
    let plain = dir.path().join("plain");
    std::fs::create_dir(&plain).expect("mkdir");
    git(&plain, &["-c", "init.defaultBranch=main", "init"]);
    std::fs::write(plain.join("x"), "x").expect("write");
    git(&plain, &["add", "x"]);
    git(&plain, &["commit", "-m", "x"]);
    let clone = dir.path().join("clone");
    git(
        dir.path(),
        &["clone", plain.to_str().unwrap(), clone.to_str().unwrap()],
    );

    match Repository::attach_co_tenant(&clone, None) {
        Err(GraphError::NoAttachableGraph { .. }) => {}
        other => panic!("nothing to attach must refuse typed: {other:?}"),
    }
    // Naming a graph that is not on the remote refuses too.
    match Repository::attach_co_tenant(&clone, Some("g")) {
        Err(GraphError::NoAttachableGraph { .. }) => {}
        other => panic!("an absent graph must refuse typed: {other:?}"),
    }
}

#[test]
fn attach_discovery_refuses_ambiguity_and_never_moves_existing_state() {
    let (_dir, clone) = cloned_co_tenant();
    // A second graph on the origin side, fetched into the clone.
    {
        let origin = clone.parent().unwrap().join("origin");
        let repo =
            Repository::init_co_tenant(&origin, "h", InitOptions::default()).expect("init h");
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&node(2), &NodeRecord::new([], Default::default()))
            .expect("put");
        tx.commit("add 2", &[], None).expect("commit");
    }
    git(&clone, &["fetch", "origin"]);

    // Two candidates: discovery refuses, naming both.
    match Repository::attach_co_tenant(&clone, None) {
        Err(GraphError::AmbiguousAttach { candidates }) => {
            assert_eq!(candidates, vec!["g".to_owned(), "h".to_owned()]);
        }
        other => panic!("two candidates must refuse: {other:?}"),
    }

    // Explicit names attach each; g's re-attach after moving its HEAD to a
    // new branch must not reset it.
    Repository::attach_co_tenant(&clone, Some("g")).expect("attach g");
    let repo = Repository::open_graph(&clone, "g").expect("open g");
    repo.create_branch("feature", None).expect("branch");
    repo.checkout_branch("feature").expect("checkout");
    drop(repo);
    let outcome = Repository::attach_co_tenant(&clone, Some("g")).expect("re-attach g");
    assert!(
        !outcome.head_set,
        "re-attach must not reset HEAD: {outcome:?}"
    );
    let repo = Repository::open_graph(&clone, "g").expect("open g again");
    assert_eq!(
        repo.current_branch().expect("branch").as_deref(),
        Some("refs/heads/acetone/g/feature"),
        "the user's checkout survives re-attach"
    );
    drop(repo);

    let h = Repository::attach_co_tenant(&clone, Some("h")).expect("attach h");
    assert_eq!(h.graph, "h");
    let repo = Repository::open_graph(&clone, "h").expect("open h");
    assert!(
        repo.workspace_snapshot()
            .expect("snapshot")
            .get_node(&node(2))
            .expect("get")
            .is_some()
    );
}

/// PR #285 review F1: attach must refuse to layer a graph onto a
/// STANDALONE acetone repository — the legacy workspace fallback would
/// read the standalone workspace as the attached graph's own,
/// cross-wiring two graphs' data.
#[test]
fn attach_refuses_a_standalone_acetone_repository() {
    let (dir, _clone) = cloned_co_tenant();
    let origin = dir.path().join("origin");

    // A standalone acetone repo with staged (uncommitted) work.
    let standalone = dir.path().join("standalone");
    let repo = Repository::init(&standalone, InitOptions::default()).expect("init standalone");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(9), &NodeRecord::new([], Default::default()))
        .expect("put");
    tx.save().expect("stage without commit");
    drop(repo);

    git(
        &standalone,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&standalone, &["fetch", "origin"]);

    match Repository::attach_co_tenant(&standalone, None) {
        Err(GraphError::ExistingAcetoneWorkspace) => {}
        other => panic!("attach into a standalone repo must refuse: {other:?}"),
    }
}

/// PR #285 review F2: attaching a SECOND graph must first migrate a sole
/// existing graph's workspace off the pre-split shared ref — otherwise
/// its uncommitted work is silently orphaned the moment the repo becomes
/// multi-graph.
#[test]
fn attach_migrates_a_sole_graphs_shared_workspace_first() {
    use acetone_store::RefStore;
    let (dir, clone) = cloned_co_tenant();

    // Attach g, stage a second node (uncommitted), then SIMULATE the
    // pre-split layout: move g's workspace onto the legacy shared ref.
    Repository::attach_co_tenant(&clone, Some("g")).expect("attach g");
    let repo = Repository::open_graph(&clone, "g").expect("open g");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(2), &NodeRecord::new([], Default::default()))
        .expect("put");
    tx.save().expect("stage");
    let store = repo.store();
    let per_graph = "refs/worktree/acetone/g/workspace";
    let shared = "refs/worktree/acetone/workspace";
    let value = store
        .read_ref(per_graph)
        .expect("read")
        .expect("workspace present");
    store.write_ref(shared, None, &value).expect("plant shared");
    store.delete_ref(per_graph).expect("drop per-graph");
    drop(repo);

    // A second graph appears on the origin (with a commit, so it has a
    // branch to fetch) and is fetched.
    let origin = dir.path().join("origin");
    {
        let repo =
            Repository::init_co_tenant(&origin, "h", InitOptions::default()).expect("init h");
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&node(7), &NodeRecord::new([], Default::default()))
            .expect("put");
        tx.commit("seed h", &[], None).expect("commit");
    }
    git(&clone, &["fetch", "origin"]);

    // Attach h: g's shared-ref workspace must be migrated, not orphaned.
    Repository::attach_co_tenant(&clone, Some("h")).expect("attach h");
    let repo = Repository::open_graph(&clone, "g").expect("open g");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    assert!(
        snapshot.get_node(&node(2)).expect("get").is_some(),
        "g's staged work survives the second attach"
    );
    assert!(repo.is_dirty().expect("dirty"), "g is still dirty");
}

/// A graph lacking the default branch on the chosen remote refuses with a
/// reason naming it; and a marker-only partial state (a crash between
/// marker and branches) is healed by a re-run.
#[test]
fn attach_missing_main_refuses_and_partial_state_heals() {
    let (dir, clone) = cloned_co_tenant();
    let origin = dir.path().join("origin");

    // A graph on the remote with only a dev branch (ref plumbing —
    // attach copies refs, so any commit value serves).
    let head = git(&origin, &["rev-parse", "refs/heads/acetone/g/main"]);
    git(&origin, &["update-ref", "refs/heads/acetone/m/dev", &head]);
    git(&clone, &["fetch", "origin"]);
    match Repository::attach_co_tenant(&clone, Some("m")) {
        Err(GraphError::NoAttachableGraph { reason }) => {
            assert!(reason.contains("main"), "the reason names main: {reason}");
        }
        other => panic!("missing main must refuse: {other:?}"),
    }

    // Partial state: marker only (the crash window after the first write).
    let blob = git(&clone, &["hash-object", "-w", "-t", "blob", "/dev/null"]);
    git(&clone, &["update-ref", "refs/acetone/graphs/g", &blob]);
    let outcome = Repository::attach_co_tenant(&clone, Some("g")).expect("heal");
    assert!(
        !outcome.marker_written,
        "marker already present: {outcome:?}"
    );
    assert!(outcome.head_set, "the heal sets HEAD: {outcome:?}");
    assert_eq!(outcome.branches_created, vec!["main".to_owned()]);
}

/// Multi-remote semantics (PR #285 review F3): origin wins even over a
/// disagreeing remote (documented); non-origin remotes attach only in
/// byte-for-byte agreement; disagreement without an origin refuses.
#[test]
fn attach_multi_remote_precedence_and_refusal() {
    let (_dir, clone) = cloned_co_tenant();
    let origin_main = git(&clone, &["rev-parse", "refs/remotes/origin/acetone/g/main"]);
    let other = git(&clone, &["rev-parse", "HEAD"]); // any different hash

    // A disagreeing second remote: origin still wins, silently and
    // documentedly.
    git(
        &clone,
        &["update-ref", "refs/remotes/upstream/acetone/g/main", &other],
    );
    let outcome = Repository::attach_co_tenant(&clone, Some("g")).expect("attach");
    assert_eq!(outcome.remote.as_deref(), Some("origin"));
    let local = git(&clone, &["rev-parse", "refs/heads/acetone/g/main"]);
    assert_eq!(local, origin_main, "origin's value was attached");

    // Without origin: agreeing remotes attach; disagreeing ones refuse.
    git(
        &clone,
        &["update-ref", "-d", "refs/remotes/origin/acetone/g/main"],
    );
    git(
        &clone,
        &["update-ref", "refs/remotes/beta/acetone/g/main", &other],
    );
    // upstream and beta agree (both `other`): attach works (idempotent
    // no-op here since local state exists — outcome reports a remote).
    let outcome = Repository::attach_co_tenant(&clone, Some("g")).expect("agreeing remotes");
    assert!(outcome.remote.is_some());
    // Now they disagree.
    git(
        &clone,
        &[
            "update-ref",
            "refs/remotes/beta/acetone/g/main",
            &origin_main,
        ],
    );
    match Repository::attach_co_tenant(&clone, Some("g")) {
        Err(GraphError::DisagreeingRemotes { graph, remotes }) => {
            assert_eq!(graph, "g");
            assert_eq!(remotes, vec!["beta".to_owned(), "upstream".to_owned()]);
        }
        other => panic!("disagreeing non-origin remotes must refuse: {other:?}"),
    }
}

/// The standalone guard must see the workspace from ANY worktree
/// (acetone-zavr.9, PR #287 review F3): from a linked worktree of a
/// standalone repo, the per-worktree probe alone is blind to the main
/// worktree's workspace — both attach and init --co-tenant must still
/// refuse.
#[test]
fn the_standalone_guard_sees_across_worktrees() {
    let (dir, _clone) = cloned_co_tenant();
    let origin = dir.path().join("origin");

    // A standalone repo with uncommitted work in its MAIN worktree.
    let standalone = dir.path().join("standalone-wt");
    let repo = Repository::init(&standalone, InitOptions::default()).expect("init standalone");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(5), &NodeRecord::new([], Default::default()))
        .expect("put");
    tx.commit("base", &[], None).expect("commit");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(6), &NodeRecord::new([], Default::default()))
        .expect("put");
    tx.save().expect("stage");
    drop(repo);

    // A linked worktree; the co-tenant remote fetched from THERE.
    let wt = dir.path().join("standalone-linked");
    git(
        &standalone,
        &["worktree", "add", "--detach", wt.to_str().unwrap(), "HEAD"],
    );
    git(&wt, &["remote", "add", "origin", origin.to_str().unwrap()]);
    git(&wt, &["fetch", "origin"]);

    match Repository::attach_co_tenant(&wt, None) {
        Err(GraphError::ExistingAcetoneWorkspace) => {}
        other => panic!("attach from a linked worktree must still refuse: {other:?}"),
    }
    match Repository::init_co_tenant(&wt, "layered", InitOptions::default()) {
        Err(GraphError::ExistingAcetoneWorkspace) => {}
        other => panic!("init --co-tenant from a linked worktree must refuse: {other:?}"),
    }
}

/// The origin of [`cloned_co_tenant`], cloned again with `kind` (`--bare` or
/// `--mirror`): the graph's branches arrive as local ones, with no
/// remote-tracking refs.
fn cloned_whole(kind: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let (dir, _clone) = cloned_co_tenant();
    let whole = clone_whole(dir.path(), kind);
    (dir, whole)
}

fn clone_whole(dir: &Path, kind: &str) -> std::path::PathBuf {
    let whole = dir.join("whole.git");
    git(
        dir,
        &[
            "clone",
            kind,
            dir.join("origin").to_str().unwrap(),
            whole.to_str().unwrap(),
        ],
    );
    whole
}

/// Every ref in the repository and what it holds.
fn all_refs(repo: &Path) -> String {
    git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(symref)",
        ],
    )
}

fn commit_node(repo: &Repository, key: i64) {
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(key), &NodeRecord::new([], Default::default()))
        .expect("put");
    tx.commit(&format!("add {key}"), &[], None).expect("commit");
}

fn has_node(repo: &Repository, key: i64) -> bool {
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    snapshot.get_node(&node(key)).expect("get").is_some()
}

/// ADR-0092: `init` over a graph whose branches a clone brought would show an
/// empty graph over the real one. It refuses, names the branch and the
/// command, and writes nothing — for local and remote-tracking branches alike.
#[test]
fn init_refuses_where_the_graphs_branches_already_are() {
    let (_dir, clone) = cloned_co_tenant();
    let (_dir2, bare) = cloned_whole("--bare");
    for (repo, expected) in [
        (&clone, "refs/remotes/origin/acetone/g/main"),
        (&bare, "refs/heads/acetone/g/main"),
    ] {
        let before = all_refs(repo);
        match Repository::init_co_tenant(repo, "g", InitOptions::default()) {
            Err(e @ GraphError::GraphBranchesExist { .. }) => {
                let message = e.to_string();
                assert!(message.contains(expected), "{message}");
                assert!(message.contains("acetone --graph=g attach"), "{message}");
            }
            other => panic!("init over an existing graph must refuse: {other:?}"),
        }
        assert_eq!(all_refs(repo), before, "a refused init writes no ref");

        // The refusal's advice works, and so does another name, even one that
        // starts with this graph's.
        let outcome = Repository::attach_co_tenant(repo, Some("g")).expect("attach");
        assert!(outcome.marker_written);
        Repository::init_co_tenant(repo, "g2", InitOptions::default()).expect("another graph");
        let repo = Repository::open_graph(repo, "g").expect("open g");
        assert!(has_node(&repo, 1));
    }

    // A mirror brings the marker as well, so the graph simply exists.
    let (_dir3, mirror) = cloned_whole("--mirror");
    let before = all_refs(&mirror);
    match Repository::init_co_tenant(&mirror, "g", InitOptions::default()) {
        Err(GraphError::GraphExists { .. }) => {}
        other => panic!("init over a mirrored graph must refuse: {other:?}"),
    }
    assert_eq!(all_refs(&mirror), before);
}

#[test]
fn attach_adopts_the_branches_of_a_bare_clone() {
    let (_dir, bare) = cloned_whole("--bare");
    let branch = git(&bare, &["rev-parse", "refs/heads/acetone/g/main"]);

    let outcome = Repository::attach_co_tenant(&bare, None).expect("attach");
    assert_eq!(outcome.graph, "g");
    assert_eq!(outcome.remote, None);
    assert!(outcome.branches_created.is_empty(), "{outcome:?}");
    assert!(outcome.marker_written && outcome.head_set, "{outcome:?}");
    assert_eq!(
        git(&bare, &["rev-parse", "refs/heads/acetone/g/main"]),
        branch,
        "attach moves no branch"
    );

    let repo = Repository::open(&bare).expect("open");
    assert!(has_node(&repo, 1));
    assert!(!repo.is_dirty().expect("dirty"));
    commit_node(&repo, 2);
    assert!(has_node(&repo, 1), "the commit keeps what was there");
    assert_eq!(repo.log(None).expect("log").len(), 2);
    drop(repo);

    let again = Repository::attach_co_tenant(&bare, None).expect("re-attach");
    assert!(!again.marker_written && !again.head_set, "{again:?}");
}

/// A mirror clone copies the graph's `HEAD` as a commit, not a branch. Attach
/// puts it back on the branch at that commit, `main` or not.
#[test]
fn attach_puts_a_mirror_clone_back_on_its_branch() {
    for branch in ["main", "feature"] {
        let (dir, _clone) = cloned_co_tenant();
        if branch != "main" {
            let origin = Repository::open(&dir.path().join("origin")).expect("open origin");
            origin.create_branch(branch, None).expect("branch");
            origin.checkout_branch(branch).expect("checkout");
            commit_node(&origin, 2);
        }
        let mirror = clone_whole(dir.path(), "--mirror");
        let before = Repository::open(&mirror).expect("open mirror");
        assert_eq!(before.current_branch().expect("branch"), None);
        drop(before);

        let outcome = Repository::attach_co_tenant(&mirror, None).expect("attach");
        assert!(!outcome.marker_written && outcome.head_set, "{outcome:?}");
        let repo = Repository::open(&mirror).expect("open attached");
        assert_eq!(
            repo.current_branch().expect("branch"),
            Some(format!("refs/heads/acetone/g/{branch}"))
        );
        assert_eq!(has_node(&repo, 2), branch == "feature");
        commit_node(&repo, 3);
        assert!(has_node(&repo, 1));
        drop(repo);

        let again = Repository::attach_co_tenant(&mirror, None).expect("re-attach");
        assert!(!again.head_set, "{again:?}");
    }
}

/// With no branch at the detached commit, or several, attach does not guess:
/// it writes nothing and names a command that settles it.
#[test]
fn attach_does_not_guess_a_detached_graphs_branch() {
    let (_dir, mirror) = cloned_whole("--mirror");
    let old = git(&mirror, &["rev-parse", "refs/heads/acetone/g/main"]);
    Repository::attach_co_tenant(&mirror, None).expect("attach");
    commit_node(&Repository::open(&mirror).expect("open"), 2);
    git(
        &mirror,
        &["symbolic-ref", "--delete", "refs/acetone/g/HEAD"],
    );
    git(&mirror, &["update-ref", "refs/acetone/g/HEAD", &old]);

    for (branches, expected) in [
        (&[][..], "no branch is at it"),
        (&["a", "b"][..], "several branches are at it"),
    ] {
        for branch in branches {
            let name = format!("refs/heads/acetone/g/{branch}");
            git(&mirror, &["update-ref", &name, &old]);
        }
        let before = all_refs(&mirror);
        match Repository::attach_co_tenant(&mirror, None) {
            Err(GraphError::NoAttachableGraph { reason }) => {
                assert!(reason.contains(expected), "{reason}");
                assert!(reason.contains("checkout <branch>"), "{reason}");
            }
            other => panic!("attach must not guess: {other:?}"),
        }
        assert_eq!(all_refs(&mirror), before);
    }

    // The command it names works.
    let repo = Repository::open(&mirror).expect("open");
    repo.discard_workspace().expect("discard");
    repo.checkout_branch("main").expect("checkout");
    assert!(has_node(&repo, 2));
}

/// Local graphs follow the rules remote ones do: several are ambiguous, a
/// reserved name is attached only when named, and `main` is needed.
#[test]
fn attach_picks_among_local_graphs_by_the_same_rules() {
    let (_dir, bare) = cloned_whole("--bare");
    let tip = git(&bare, &["rev-parse", "refs/heads/acetone/g/main"]);
    git(&bare, &["update-ref", "refs/heads/acetone/h/dev", &tip]);

    match Repository::attach_co_tenant(&bare, None) {
        Err(GraphError::AmbiguousAttach { candidates }) => assert_eq!(candidates, ["g", "h"]),
        other => panic!("two graphs must refuse: {other:?}"),
    }
    let before = all_refs(&bare);
    match Repository::attach_co_tenant(&bare, Some("h")) {
        Err(GraphError::NoAttachableGraph { reason }) => {
            assert!(reason.contains("\"main\""), "{reason}");
        }
        other => panic!("a graph without main must refuse: {other:?}"),
    }
    assert_eq!(all_refs(&bare), before);

    git(&bare, &["update-ref", "-d", "refs/heads/acetone/g/main"]);
    git(&bare, &["update-ref", "-d", "refs/heads/acetone/h/dev"]);
    git(
        &bare,
        &["update-ref", "refs/heads/acetone/workspace/main", &tip],
    );
    match Repository::attach_co_tenant(&bare, None) {
        Err(GraphError::NoAttachableGraph { reason }) => {
            assert!(reason.contains("--graph"), "{reason}");
        }
        other => panic!("a reserved name must be asked for: {other:?}"),
    }
    Repository::attach_co_tenant(&bare, Some("workspace")).expect("attach by name");
}

/// A remote's name may contain `/`. Its graphs are found all the same, by both
/// commands, even beside a remote whose name is the first part of it.
#[test]
fn a_remote_with_a_slash_in_its_name_still_carries_its_graph() {
    let (dir, _clone) = cloned_co_tenant();
    let clone = dir.path().join("slashed");
    git(
        dir.path(),
        &["clone", "-o", "team/up", "origin", clone.to_str().unwrap()],
    );
    // Written straight to the configuration: newer versions of git refuse to
    // add a remote beside one whose name starts with it.
    git(&clone, &["config", "remote.team.url", "../origin"]);
    // Longer still, but what it leaves of the ref is not a graph's branch.
    git(
        &clone,
        &["config", "remote.team/up/acetone.url", "../origin"],
    );

    let before = all_refs(&clone);
    match Repository::init_co_tenant(&clone, "g", InitOptions::default()) {
        Err(GraphError::GraphBranchesExist { branch, .. }) => {
            assert_eq!(branch, "refs/remotes/team/up/acetone/g/main");
        }
        other => panic!("init over an existing graph must refuse: {other:?}"),
    }
    assert_eq!(all_refs(&clone), before);

    let outcome = Repository::attach_co_tenant(&clone, None).expect("attach");
    assert_eq!(outcome.remote.as_deref(), Some("team/up"));
    assert!(has_node(&Repository::open(&clone).expect("open"), 1));
}

/// ADR-0092: a graph kept only here does not make a plain `attach` ambiguous
/// while a remote carries another.
#[test]
fn a_local_graph_does_not_make_attaching_a_remote_one_ambiguous() {
    let (_dir, clone) = cloned_co_tenant();
    let own = Repository::init_co_tenant(&clone, "own", InitOptions::default()).expect("init");
    commit_node(&own, 5);
    drop(own);

    let outcome = Repository::attach_co_tenant(&clone, None).expect("attach");
    assert_eq!(outcome.graph, "g");
    assert_eq!(outcome.remote.as_deref(), Some("origin"));
}
