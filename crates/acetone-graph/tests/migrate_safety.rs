//! What a migration must not leave behind (acetone-dxhx.4, ADR-0097): another
//! worktree stranded on the old history, no way back to that history, or an
//! interrupted run that cannot be finished.

use acetone_graph::GraphError;
use acetone_graph::fsck::check;
use acetone_graph::merge::MergeOutcome;
use acetone_graph::migrate::{
    FormatTransform, MigrateJournal, Rechunk, pending_migration, rewrite_history,
    rewrite_history_with_hook,
};
use acetone_graph::repo::{InitOptions, Repository, ResolveSide};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::manifest::Manifest;
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, RelTypeDef, SchemaEntry};
use acetone_prolly::ChunkParams;
use acetone_store::{GitStore, Hash, RefStore};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const WORKSPACE: &str = "refs/worktree/acetone/workspace";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf-8")
}

fn node(id: i64) -> NodeKey {
    NodeKey::new("N", vec![Value::Int(id)]).expect("key")
}

/// Commit nodes `from..to`, each with an indexed property and an edge to the
/// node before it.
fn add(repo: &Repository, from: i64, to: i64) -> Hash {
    let mut tx = repo.begin_write().expect("begin");
    for id in from..to {
        let props = BTreeMap::from([("v".to_owned(), Value::Int(id % 7))]);
        tx.put_node(&node(id), &NodeRecord::new([], props))
            .expect("node");
        if id > 0 {
            let edge = EdgeKey::new(node(id), "NEXT", node(id - 1), Value::Null).expect("edge");
            tx.put_edge(&edge, &EdgeRecord::default()).expect("put");
        }
    }
    tx.commit(&format!("to {to}"), &[], None).expect("commit")
}

/// A graph with an index, edges, two branches, a tag on a commit and an
/// annotated tag, with `main` checked out.
fn repository(dir: &Path) -> (Repository, PathBuf) {
    let path = dir.join("g.git");
    let repo = Repository::init(&path, InitOptions::default()).expect("init");
    let mut tx = repo.begin_write().expect("begin");
    for entry in [
        SchemaEntry::Label {
            name: "N".into(),
            def: LabelDef::new(vec!["id".into()], BTreeMap::new(), [], []).expect("label"),
        },
        SchemaEntry::RelType {
            name: "NEXT".into(),
            def: RelTypeDef::new(None, BTreeMap::new(), []).expect("rel type"),
        },
        SchemaEntry::Index {
            name: "by_v".into(),
            def: IndexDef::new("N", vec!["v".into()]).expect("index"),
        },
    ] {
        tx.put_schema(&entry).expect("schema");
    }
    tx.commit("schema", &[], None).expect("commit");
    let first = add(&repo, 0, 150);
    git(&path, &["tag", "light", &first.to_hex()]);
    git(&path, &["tag", "-a", "noted", "-m", "n", &first.to_hex()]);
    repo.create_branch("side/one", None).expect("branch");
    add(&repo, 150, 200);
    (repo, path)
}

fn small_chunks() -> Rechunk {
    Rechunk::new(ChunkParams::new(512, 10, 8192).expect("params"))
}

/// Every ref in the repository, by name, but the journal and the anchors that
/// follow linked worktrees' workspaces.
fn refs(path: &Path) -> BTreeMap<String, String> {
    git(path, &["for-each-ref", "--format=%(refname) %(objectname)"])
        .lines()
        .map(|line| line.split_once(' ').expect("two fields"))
        .filter(|(name, _)| {
            !name.ends_with("migrate-journal") && !name.contains("/worktree-anchors/")
        })
        .map(|(name, hash)| (name.to_owned(), hash.to_owned()))
        .collect()
}

fn assert_sound(repo: &Repository) {
    let report = check(repo).expect("fsck");
    assert!(report.is_clean(), "{report:?}");
    assert!(!repo.is_dirty().expect("dirty"), "the workspace follows");
}

fn add_worktree(path: &Path, name: &str) -> (Repository, PathBuf) {
    let at = path.parent().expect("parent").join(name);
    let shown = at.to_str().expect("utf-8");
    git(path, &["worktree", "add", "--detach", shown]);
    (Repository::open(&at).expect("open worktree"), at)
}

/// The old history stays reachable, whatever collects garbage, until the backup
/// refs are deleted; and they restore it.
#[test]
fn backup_refs_keep_the_old_history_and_restore_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (repo, path) = repository(dir.path());
    let mut before = refs(&path);
    before.remove(WORKSPACE);
    let nodes = repo.snapshot("main").expect("snapshot").nodes().expect("n");

    let report = rewrite_history(&repo, &small_chunks()).expect("migrate");
    assert_eq!((report.commits_rewritten, report.refs_updated), (3, 4));
    assert_eq!(report.tags_rewritten, 1);
    let backups = "refs/acetone/migrate-backups/1/";
    assert_eq!(report.backup_prefix.as_deref(), Some(backups));
    assert_sound(&repo);
    let kept = |n: u32| -> BTreeMap<String, String> {
        let prefix = format!("refs/acetone/migrate-backups/{n}/");
        refs(&path)
            .into_iter()
            .filter_map(|(name, hash)| {
                Some((format!("refs/{}", name.strip_prefix(&prefix)?), hash))
            })
            .collect()
    };
    assert_eq!(kept(1), before, "each branch and tag at its old value");

    // Only what a second migration changes is kept again, under a new number.
    let second = Rechunk::new(ChunkParams::new(1024, 11, 16384).expect("params"));
    let mut middle = refs(&path);
    middle.retain(|name, _| before.contains_key(name));
    let report = rewrite_history(&repo, &second).expect("migrate again");
    assert_eq!(
        report.backup_prefix.as_deref(),
        Some("refs/acetone/migrate-backups/2/")
    );
    assert_eq!(kept(1), before);
    assert_eq!(kept(2), middle);

    git(&path, &["reflog", "expire", "--expire=now", "--all"]);
    repo.gc().expect("gc");
    git(&path, &["gc", "-q", "--prune=now"]);
    let repo = Repository::open(&path).expect("reopen");
    let old = repo
        .snapshot(&format!("{backups}heads/main"))
        .expect("the old history resolves");
    assert_eq!(old.nodes().expect("nodes"), nodes);

    // As the manual says to go back.
    for (name, hash) in kept(1) {
        git(&path, &["update-ref", &name, &hash]);
    }
    repo.discard_workspace().expect("discard");
    let mut after = refs(&path);
    after.retain(|name, _| before.contains_key(name));
    assert_eq!(after, before);
    assert_sound(&repo);
}

/// Stop at every point of the swing, with the journal the code itself wrote, on
/// a graph with an index and edges. Finishing gives exactly the refs an
/// uninterrupted run gives.
#[test]
fn an_interrupted_migration_resumes_from_any_point() {
    // One run to learn the number of refs moved and where they should end.
    let whole = tempfile::tempdir().expect("tempdir");
    let copy = |to: &Path| {
        let from = whole.path().join("g.git");
        let ok = Command::new("cp").arg("-a").arg(from).arg(to).status();
        assert!(ok.expect("cp").success());
    };
    let (repo, path) = repository(whole.path());
    let spare = tempfile::tempdir().expect("tempdir");
    copy(spare.path());
    let mut planned = 0;
    rewrite_history_with_hook(&repo, &small_chunks(), |journal| {
        planned = journal.swings.len();
        Ok(())
    })
    .expect("migrate");
    let expected = refs(&path);
    assert_eq!(planned, 9, "four refs, their backups and the workspace");

    for moved in 0..=planned {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("g.git");
        let from = spare.path().join("g.git");
        let ok = Command::new("cp").arg("-a").arg(from).arg(&path).status();
        assert!(ok.expect("cp").success());
        let repo = Repository::open(&path).expect("open");

        let mut written: Option<MigrateJournal> = None;
        let stopped = rewrite_history_with_hook(&repo, &small_chunks(), |journal| {
            written = Some(journal.clone());
            repo.store().write_refs_atomic(&journal.swings[..moved])?;
            Err(GraphError::Migrate("power cut".into()))
        });
        assert!(matches!(stopped, Err(GraphError::Migrate(why)) if why == "power cut"));
        let pending = pending_migration(&repo).expect("read");
        assert_eq!(pending, written, "{moved}");
        assert_eq!(
            pending.expect("pending").transform.as_deref(),
            Some("rechunk min-bytes=512 mask-bits=10 max-bytes=8192")
        );

        let report = rewrite_history(&repo, &small_chunks()).expect("resume");
        assert_eq!(report.recovered, written, "{moved}");
        assert_eq!(report.commits_rewritten, 0, "{moved}");
        assert_eq!(refs(&path), expected, "{moved}");
        assert_eq!(pending_migration(&repo).expect("read"), None);
        assert_sound(&repo);
    }
}

/// Another worktree's workspace could never be committed on the new history, so
/// migrate refuses, naming each such worktree, and moves nothing. A worktree
/// nothing was written in reads whatever its `HEAD` says, and is no obstacle.
#[test]
fn migrate_refuses_while_another_worktree_has_a_workspace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (repo, path) = repository(dir.path());
    let (used, used_at) = add_worktree(&path, "used");
    let (_idle, idle_at) = add_worktree(&path, "idle");
    let mut tx = used.begin_write().expect("begin");
    tx.put_node(&node(999), &NodeRecord::new([], BTreeMap::new()))
        .expect("put");
    tx.save().expect("save");

    let before = refs(&path);
    let refused = |repo: &Repository| match rewrite_history(repo, &small_chunks()) {
        Err(err @ GraphError::OtherWorkspaces { .. }) => err.to_string(),
        other => panic!("expected a refusal, got {other:?}"),
    };
    let message = refused(&repo);
    assert!(
        message.contains(used_at.to_str().expect("utf-8")),
        "{message}"
    );
    assert!(
        !message.contains(idle_at.to_str().expect("utf-8")),
        "{message}"
    );
    // From the other worktree, once it is clean, the main one is in the way.
    used.discard_workspace().expect("discard");
    let message = refused(&used);
    let main = path.canonicalize().expect("path");
    assert!(message.contains(main.to_str().expect("utf-8")), "{message}");
    assert_eq!(refs(&path), before);
    assert_eq!(pending_migration(&repo).expect("read"), None);

    // The advice given works, in the main worktree and in a linked one, after a
    // commit and after nothing but a discard.
    for hint in ["git update-ref -d", WORKSPACE] {
        assert!(message.contains(hint), "{message}");
    }
    git(&path, &["update-ref", "-d", WORKSPACE]);
    used.checkout_branch("side/one").expect("checkout");
    add(&used, 150, 151);
    refused(&repo);
    git(&used_at, &["update-ref", "-d", WORKSPACE]);
    rewrite_history(&repo, &small_chunks()).expect("migrate");
    for repo in [&repo, &used] {
        assert_sound(repo);
    }
    add(&used, 151, 152);
    add(&repo, 200, 201);
}

/// Each ref that can hold another worktree's work is enough to refuse, also the
/// two a graph beside code had before each graph had its own. All that are
/// there are named, as each must go.
#[test]
fn every_ref_that_holds_another_worktrees_work_counts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (alone, alone_path) = repository(dir.path());
    let code = dir.path().join("code");
    std::fs::create_dir(&code).expect("mkdir");
    git(&code, &["init", "-q"]);
    let commit = [
        "-c",
        "user.name=Dev",
        "-c",
        "user.email=dev@example.invalid",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "code",
    ];
    git(&code, &commit);
    let shared = Repository::init_co_tenant(&code, "g", InitOptions::default()).expect("init");
    add(&shared, 0, 3);

    let own = [WORKSPACE, "refs/worktree/acetone/merge-head"];
    let of_graph = [
        "refs/worktree/acetone/g/workspace",
        "refs/worktree/acetone/g/merge-head",
    ];
    for (repo, path, names) in [
        (&alone, &alone_path, own.to_vec()),
        (&shared, &code, [own, of_graph].concat()),
    ] {
        let (_, other_at) = add_worktree(path, &format!("other-{}", names.len()));
        let head = git(path, &["rev-parse", "HEAD"]);
        let refused = |expected: &[&str]| match rewrite_history(repo, &small_chunks()) {
            Err(GraphError::OtherWorkspaces {
                mut worktrees,
                interrupted: false,
            }) => {
                assert_eq!(worktrees.len(), 1);
                let (at, mut found) = worktrees.remove(0);
                assert_eq!(at.file_name(), other_at.file_name());
                found.sort();
                let mut expected = expected.to_vec();
                expected.sort();
                assert_eq!(found, expected);
            }
            other => panic!("{expected:?}: expected a refusal, got {other:?}"),
        };
        for &name in &names {
            git(&other_at, &["update-ref", name, head.trim()]);
            refused(&[name]);
            git(&other_at, &["update-ref", "-d", name]);
        }
        for name in &names {
            git(&other_at, &["update-ref", name, head.trim()]);
        }
        refused(&names);
    }
}

/// Another worktree may be written in while a migration lies interrupted.
/// Finishing it then would strand that work, so it is refused before any ref
/// moves, until the advice given is followed.
#[test]
fn resuming_does_not_strand_another_worktree() {
    for moved in [0, 5] {
        let dir = tempfile::tempdir().expect("tempdir");
        let (repo, path) = repository(dir.path());
        let (other, other_at) = add_worktree(&path, "other");
        rewrite_history_with_hook(&repo, &small_chunks(), |journal| {
            repo.store().write_refs_atomic(&journal.swings[..moved])?;
            Err(GraphError::Migrate("power cut".into()))
        })
        .expect_err("stopped");
        let mut tx = other.begin_write().expect("begin");
        tx.put_node(&node(999), &NodeRecord::new([], BTreeMap::new()))
            .expect("put");
        tx.save().expect("save");

        let before = refs(&path);
        let pending = pending_migration(&repo).expect("read");
        let message = match rewrite_history(&repo, &small_chunks()) {
            Err(
                err @ GraphError::OtherWorkspaces {
                    interrupted: true, ..
                },
            ) => err.to_string(),
            other => panic!("{moved}: expected a refusal, got {other:?}"),
        };
        for hint in [
            other_at.to_str().expect("utf-8"),
            WORKSPACE,
            "do not commit",
        ] {
            assert!(message.contains(hint), "{message}");
        }
        // The worktree it was interrupted in is the one to finish it.
        match rewrite_history(&other, &small_chunks()) {
            Err(GraphError::OtherWorkspaces {
                worktrees,
                interrupted: true,
            }) => assert_eq!(worktrees[0].0, path.canonicalize().expect("path")),
            other => panic!("{moved}: expected a refusal, got {other:?}"),
        }
        assert_eq!(refs(&path), before, "{moved}: nothing moved");
        assert_eq!(pending_migration(&repo).expect("read"), pending);

        other.discard_workspace().expect("discard");
        git(&other_at, &["update-ref", "-d", WORKSPACE]);
        let report = rewrite_history(&repo, &small_chunks()).expect("resume");
        assert_eq!(report.recovered, pending);
        assert_eq!(
            pending.expect("pending").backup_prefix(repo.namespace()),
            Some("refs/acetone/migrate-backups/1/".to_owned())
        );
        assert_sound(&repo);
        other.checkout_branch("side/one").expect("checkout");
        add(&other, 150, 151);
        assert_sound(&other);
    }
}

/// If only the journal was left to clear, work in another worktree is on the new
/// history already. The old run is finished, and the new one refuses as ever.
#[test]
fn a_finished_swing_does_not_hold_back_other_worktrees() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (repo, path) = repository(dir.path());
    let (other, _) = add_worktree(&path, "other");
    rewrite_history_with_hook(&repo, &small_chunks(), |journal| {
        repo.store().write_refs_atomic(&journal.swings)?;
        Err(GraphError::Migrate("power cut".into()))
    })
    .expect_err("stopped");
    other.checkout_branch("side/one").expect("checkout");
    let mut tx = other.begin_write().expect("begin");
    tx.put_node(&node(999), &NodeRecord::new([], BTreeMap::new()))
        .expect("put");
    tx.save().expect("save");
    let err = rewrite_history(&repo, &small_chunks()).expect_err("another worktree");
    assert!(
        matches!(&err, GraphError::AfterRecovery { source, .. }
            if matches!(**source, GraphError::OtherWorkspaces { interrupted: false, .. })),
        "{err:?}"
    );
    assert_eq!(pending_migration(&repo).expect("read"), None);
    add(&other, 150, 151);
    assert_sound(&other);
}

/// Once an interrupted migration is finished, an error from the new one says so
/// and where the old history is.
#[test]
fn an_error_after_a_resume_tells_of_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (repo, path) = repository(dir.path());
    rewrite_history_with_hook(&repo, &small_chunks(), |_| {
        Err(GraphError::Migrate("power cut".into()))
    })
    .expect_err("stopped");
    let tree = git(&path, &["rev-parse", "main^{tree}"]);
    git(&path, &["update-ref", "refs/tags/odd", tree.trim()]);
    let err = rewrite_history(&repo, &small_chunks()).expect_err("a tag on a tree");
    let backups = "refs/acetone/migrate-backups/1/";
    assert!(err.to_string().contains(backups), "{err}");
    assert!(
        matches!(&err, GraphError::AfterRecovery { source, .. }
            if matches!(**source, GraphError::NotACommit { .. })),
        "{err:?}"
    );
    assert_eq!(pending_migration(&repo).expect("read"), None);
    assert_eq!(
        refs(&path)
            .keys()
            .filter(|r| r.starts_with(backups))
            .count(),
        4
    );
}

/// A repository in the middle of a merge whose conflicts were all resolved to
/// what this branch had, so that the workspace is as the commit is.
fn resolved_merge(dir: &Path) -> (Repository, PathBuf) {
    let (repo, path) = repository(dir);
    let set = |value: i64| {
        let mut tx = repo.begin_write().expect("begin");
        let props = BTreeMap::from([("v".to_owned(), Value::Int(value))]);
        tx.put_node(&node(1), &NodeRecord::new([], props))
            .expect("put");
        tx.commit("set", &[], None).expect("commit");
    };
    set(100);
    repo.checkout_branch("side/one").expect("checkout");
    set(200);
    repo.checkout_branch("main").expect("checkout");
    merge_to_ours(&repo);
    (repo, path)
}

fn merge_to_ours(repo: &Repository) {
    let outcome = repo.merge("side/one", "merge").expect("merge");
    assert!(matches!(outcome, MergeOutcome::Conflicts(_)));
    repo.resolve_all(ResolveSide::Ours).expect("resolve");
    assert_eq!(repo.workspace_manifest().expect("ws").conflicts, None);
}

/// The merge is still unfinished, and the commit it waits to join would be left
/// on the old history.
#[test]
fn migrate_refuses_a_resolved_merge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (repo, path) = resolved_merge(dir.path());
    let before = refs(&path);
    let refused = rewrite_history(&repo, &small_chunks());
    assert!(
        matches!(refused, Err(GraphError::MergeInProgress)),
        "{refused:?}"
    );
    assert_eq!(refs(&path), before);
    let tx = repo.begin_write().expect("begin");
    tx.commit("merged", &[], None).expect("finish the merge");
    rewrite_history(&repo, &small_chunks()).expect("migrate");
    assert_sound(&repo);
}

/// The same merge begun while a migration lies interrupted stops the resume
/// before any ref moves, and aborting it, as advised, lets it go on.
#[test]
fn resuming_refuses_a_resolved_merge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (repo, path) = resolved_merge(dir.path());
    repo.abort_merge().expect("abort");
    rewrite_history_with_hook(&repo, &small_chunks(), |_| {
        Err(GraphError::Migrate("power cut".into()))
    })
    .expect_err("stopped");
    merge_to_ours(&repo);

    let before = refs(&path);
    let pending = pending_migration(&repo).expect("read");
    let refused = rewrite_history(&repo, &small_chunks()).expect_err("mid-merge");
    assert!(refused.to_string().contains("merge --abort"), "{refused}");
    assert_eq!(refs(&path), before);
    assert_eq!(pending_migration(&repo).expect("read"), pending);

    repo.abort_merge().expect("abort");
    let report = rewrite_history(&repo, &small_chunks()).expect("resume");
    assert_eq!(report.recovered, pending);
    assert_sound(&repo);
}

/// `inner`, but it runs `meanwhile` once, during the rewrite.
struct Meanwhile<F: Fn()> {
    inner: Rechunk,
    meanwhile: F,
    ran: std::cell::Cell<bool>,
}

impl<F: Fn()> FormatTransform for Meanwhile<F> {
    fn transform(&self, store: &GitStore, old: &Manifest) -> Result<Manifest, GraphError> {
        if !self.ran.replace(true) {
            (self.meanwhile)();
        }
        self.inner.transform(store, old)
    }

    fn describe(&self) -> String {
        self.inner.describe()
    }
}

/// A rewrite takes time. A workspace that appears in another worktree meanwhile
/// still stops it, and this worktree's own cannot be written.
#[test]
fn writers_during_the_rewrite_do_not_slip_past() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (repo, path) = repository(dir.path());
    let (other, _) = add_worktree(&path, "other");
    let before = refs(&path);
    let transform = Meanwhile {
        inner: small_chunks(),
        meanwhile: || {
            assert!(matches!(repo.begin_write(), Err(GraphError::Locked { .. })));
            let mut tx = other.begin_write().expect("begin");
            tx.put_node(&node(999), &NodeRecord::new([], BTreeMap::new()))
                .expect("put");
            tx.save().expect("save");
        },
        ran: Default::default(),
    };
    let result = rewrite_history(&repo, &transform);
    assert!(
        matches!(result, Err(GraphError::OtherWorkspaces { .. })),
        "{result:?}"
    );
    assert_eq!(refs(&path), before);
    assert_eq!(pending_migration(&repo).expect("read"), None);
}

/// Run from a linked worktree, the anchor that protects its workspace from a
/// `git gc` elsewhere moves with the workspace.
#[test]
fn a_linked_worktrees_anchor_follows_its_workspace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (repo, path) = repository(dir.path());
    let (linked, linked_at) = add_worktree(&path, "linked");
    linked.checkout_branch("side/one").expect("checkout");
    // The main worktree must have no workspace of its own.
    repo.store().delete_ref(WORKSPACE).expect("delete");

    rewrite_history(&linked, &small_chunks()).expect("migrate");
    assert_sound(&linked);
    let workspace = linked.store().read_ref(WORKSPACE).expect("read");
    let anchor = linked
        .store()
        .read_ref("refs/acetone/worktree-anchors/linked")
        .expect("read");
    assert!(workspace.is_some());
    assert_eq!(anchor, workspace);
    git(&path, &["reflog", "expire", "--expire=now", "--all"]);
    git(&path, &["gc", "-q", "--prune=now"]);
    assert_sound(&Repository::open(&linked_at).expect("reopen"));
}

/// A detached `HEAD` stays at its commit through a migration, and so does the
/// workspace, which would otherwise read as changed against it.
#[test]
fn a_detached_head_and_its_workspace_stay_together() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (repo, path) = repository(dir.path());
    let old = repo.head_commit().expect("head").expect("a commit");
    std::fs::write(path.join("HEAD"), format!("{old}\n")).expect("detach");

    rewrite_history(&repo, &small_chunks()).expect("migrate");
    assert_eq!(repo.head_commit().expect("head"), Some(old));
    assert!(!repo.is_dirty().expect("dirty"));
    repo.checkout_branch("main").expect("checkout");
    assert_ne!(repo.head_commit().expect("head"), Some(old));
    assert_sound(&repo);
}
