//! Co-tenant mode (ADR-0050, acetone-mgf): an acetone graph living inside an
//! ordinary code repository, on its own ref namespace. This is Phase 8 exit
//! criterion 1 — a graph on its own ref inside a repo that also holds code,
//! with code branches and graph branches coexisting untouched.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use acetone_graph::repo::{InitOptions, Repository};
use acetone_graph::{MigrateJournal, Rechunk, pending_migration, rewrite_history};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;
use acetone_model::schema::{LabelDef, SchemaEntry};
use acetone_prolly::ChunkParams;
use acetone_store::{ChunkStore, ConsolidateOptions, Hash, RefStore, RefSwing};

/// Run `git -C <dir> <args>`, asserting success, returning trimmed stdout.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        // A deterministic identity so committing needs no ambient git config.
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

/// Create a code repo with one commit on `main`, and return (project dir,
/// tempdir guard, code commit hash, code blob hash).
fn code_repo() -> (std::path::PathBuf, tempfile::TempDir, String, String) {
    let dir = tempfile::tempdir().expect("tmp");
    let project = dir.path().join("project");
    std::fs::create_dir(&project).expect("mkdir");
    git(&project, &["-c", "init.defaultBranch=main", "init"]);
    std::fs::write(project.join("code.txt"), "unique source content").expect("write");
    git(&project, &["add", "code.txt"]);
    git(&project, &["commit", "-m", "code: initial"]);
    let commit = git(&project, &["rev-parse", "refs/heads/main"]);
    let blob = git(&project, &["rev-parse", "HEAD:code.txt"]);
    (project, dir, commit, blob)
}

/// Seed a co-tenant graph with a schema and `n` committed nodes.
fn seed_graph(graph: &Repository, n: i64) {
    let mut tx = graph.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::Label {
        name: "N".into(),
        def: LabelDef::new(vec!["id".into()], BTreeMap::new(), [], []).expect("label"),
    })
    .expect("schema");
    for i in 0..n {
        tx.put_node(
            &node(i),
            &NodeRecord::new([], BTreeMap::from([("v".to_owned(), Value::Int(i))])),
        )
        .expect("node");
    }
    tx.commit("graph: seed", &[], None).expect("commit");
}

/// Whether object `hash` exists as a *loose* file in `project/.git/objects`.
fn loose_object_exists(project: &Path, hash: &str) -> bool {
    project
        .join(".git/objects")
        .join(&hash[..2])
        .join(&hash[2..])
        .exists()
}

/// Whether object `hash` is retrievable at all (loose or packed).
fn object_retrievable(project: &Path, hash: &str) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(project)
        .args(["cat-file", "-e", hash])
        .status()
        .expect("cat-file")
        .success()
}

/// Create a loose blob + tree + commit reachable *only* from `refname` (using
/// a throwaway index so the real index and `main` are untouched), and return
/// the blob's hash. Models a code object a cloned repo carries under
/// `refs/remotes/*` — reachable from a non-graph ref, not from any branch.
fn loose_commit_only_on_ref(project: &Path, refname: &str) -> String {
    let index = project.join(".git/acetone-test-index");
    let run = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(project)
            .env("GIT_INDEX_FILE", &index)
            // A deterministic identity so commit-tree needs no ambient git
            // config (CI runners have none).
            .args([
                "-c",
                "user.name=Code Dev",
                "-c",
                "user.email=dev@example.invalid",
            ])
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    };
    std::fs::write(project.join("remote-only.txt"), "remote-only content").expect("write");
    let blob = run(&["hash-object", "-w", "remote-only.txt"]);
    run(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("100644,{blob},remote-only.txt"),
    ]);
    let tree = run(&["write-tree"]);
    let commit = run(&["commit-tree", &tree, "-m", "remote-only commit"]);
    run(&["update-ref", refname, &commit]);
    std::fs::remove_file(project.join("remote-only.txt")).ok();
    std::fs::remove_file(&index).ok();
    blob
}

/// The stem (`pack-<hash>`) of acetone's current consolidation pack, read from
/// its sidecar list under the shared `.git`.
fn acetone_pack_stem(project: &Path) -> String {
    let text = std::fs::read_to_string(project.join(".git/acetone-consolidation-packs"))
        .expect("consolidation-packs sidecar");
    text.lines()
        .rfind(|l| !l.is_empty())
        .expect("at least one consolidation pack")
        .to_owned()
}

/// Count loose object files under `project/.git/objects` (the two-hex shards).
fn loose_object_count(project: &Path) -> usize {
    let objects = project.join(".git/objects");
    let Ok(shards) = std::fs::read_dir(&objects) else {
        return 0;
    };
    let mut count = 0;
    for shard in shards.flatten() {
        let name = shard.file_name();
        let name = name.to_string_lossy();
        if name.len() == 2
            && name.chars().all(|c| c.is_ascii_hexdigit())
            && let Ok(files) = std::fs::read_dir(shard.path())
        {
            count += files.flatten().count();
        }
    }
    count
}

/// Whether object `hash` appears in any pack index under `project`.
fn packed_object_exists(project: &Path, hash: &str) -> bool {
    let pack_dir = project.join(".git/objects/pack");
    let Ok(entries) = std::fs::read_dir(&pack_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("idx") {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(project)
                .args(["verify-pack", "-v"])
                .arg(&path)
                .output()
                .expect("verify-pack");
            if String::from_utf8_lossy(&out.stdout).contains(hash) {
                return true;
            }
        }
    }
    false
}

#[test]
fn gc_scopes_to_the_graph_and_leaves_code_storage_untouched() {
    // Phase 8 exit criterion 2 (gc half), reading (B) — ADR-0051, ruled by the owner.
    // acetone gc packs only objects reachable from the *graph's* refs; a
    // co-tenant's code objects form a prune guard, so their storage is left
    // exactly as git had it. The discriminator: after gc the code blob is STILL
    // LOOSE (acetone neither packed nor pruned it) and still retrievable, while
    // the graph's own loose objects have been consolidated away. Reading (A) —
    // the repo-global repack that shipped in acetone-iva — would instead have
    // drawn the code blob into acetone's pack and deleted its loose file; that
    // is precisely what (B) must not do, so this test fails under a regression
    // to (A).
    let (project, _dir, code_commit, code_blob) = code_repo();
    // Precondition: the freshly-committed code blob is loose, not yet packed.
    assert!(
        loose_object_exists(&project, &code_blob),
        "precondition: code blob is loose before gc"
    );

    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    seed_graph(&graph, 50);
    // Churn the graph so gc has loose objects to consolidate.
    for round in 0..20i64 {
        let mut tx = graph.begin_write().expect("begin");
        tx.put_node(
            &node(round % 50),
            &NodeRecord::new(
                [],
                BTreeMap::from([("v".to_owned(), Value::Int(1000 + round))]),
            ),
        )
        .expect("node");
        tx.commit(&format!("graph: churn {round}"), &[], None)
            .expect("commit");
    }

    let loose_before = loose_object_count(&project);
    graph.gc().expect("gc");
    let loose_after = loose_object_count(&project);

    // (B): the code blob's storage is untouched — still loose, still retrievable,
    // and NOT drawn into any acetone pack.
    assert!(
        loose_object_exists(&project, &code_blob),
        "reading B: gc must leave the code blob's loose file in place (not pack/prune it)"
    );
    assert!(
        !packed_object_exists(&project, &code_blob),
        "reading B: the code blob must not appear in an acetone pack"
    );
    assert!(
        object_retrievable(&project, &code_blob),
        "the code blob must remain retrievable"
    );
    assert!(
        object_retrievable(&project, &code_commit),
        "the code commit must remain retrievable"
    );

    // gc really did consolidate the graph — not a no-op that would trivially
    // leave the code blob loose: the graph's loose objects were packed away.
    assert!(
        loose_after < loose_before,
        "gc must consolidate the graph's loose objects ({loose_before} -> {loose_after})"
    );

    // And the code branch itself is untouched.
    assert_eq!(
        git(&project, &["rev-parse", "refs/heads/main"]),
        code_commit
    );
}

/// `gc` does not compare the project's own files with their hashes. That is
/// for git to do.
#[test]
fn a_damaged_project_file_does_not_stop_gc() {
    let (project, _dir, _commit, code_blob) = code_repo();
    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    seed_graph(&graph, 50);
    // The stored file of another object under this one's name.
    let objects = project.join(".git/objects");
    let file = |hash: &str| objects.join(&hash[..2]).join(&hash[2..]);
    let path = file(&code_blob);
    std::fs::write(project.join("other"), "other contents").expect("write");
    let other = git(&project, &["hash-object", "-w", "other"]);
    let bytes = std::fs::read(file(other.trim())).expect("read");
    std::fs::remove_file(&path).expect("remove");
    std::fs::write(&path, &bytes).expect("write");

    let stats = graph.gc().expect("gc");
    assert!(stats.objects > 0);
    assert_eq!(std::fs::read(&path).expect("read"), bytes);
}

/// ADR-0095: with no grace period, `gc` deletes the graph's old workspaces and
/// leaves the user's own unreachable objects.
#[test]
fn gc_deletes_the_graphs_garbage_and_not_the_users() {
    let (project, _dir, _, _) = code_repo();
    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    seed_graph(&graph, 50);
    std::fs::write(project.join("draft"), "never committed\n").expect("write");
    let draft = git(&project, &["hash-object", "-w", "draft"]);
    for round in 0..5i64 {
        let mut tx = graph.begin_write().expect("begin");
        let v = BTreeMap::from([("v".to_owned(), Value::Int(round))]);
        tx.put_node(&node(round), &NodeRecord::new([], v))
            .expect("node");
        tx.save().expect("save");
    }
    let mut options = ConsolidateOptions::default();
    options.expire_unreachable = Some(std::time::Duration::ZERO);
    let stats = graph.gc_with(options).expect("gc");
    assert!(stats.expired > 0, "{stats:?}");
    assert!(loose_object_exists(&project, &draft));
    git(&project, &["fsck", "--strict"]);
    assert!(!acetone_graph::fsck(&graph).expect("fsck").has_errors());
    assert_eq!(
        graph
            .workspace_snapshot()
            .and_then(|s| s.nodes())
            .expect("nodes")
            .len(),
        50
    );
}

#[test]
fn a_kept_pack_survives_a_foreign_git_gc_and_falls_when_the_keep_is_removed() {
    // ADR-0053: acetone marks its consolidation pack `.keep` so a foreign
    // `git gc`/`git repack` — which a co-tenant repo's owner runs routinely,
    // including git's automatic `gc.auto` — leaves acetone's content-aware
    // REF_DELTAs (ADR-0011) intact instead of re-deltifying them to a poor
    // baseline. This proves the `.keep` is present and *load-bearing*: with it
    // the pack survives a full `git repack -a -d`; without it the same repack
    // folds it away.
    let (project, _dir, _c, _b) = code_repo();
    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    seed_graph(&graph, 60);
    for round in 0..30i64 {
        let mut tx = graph.begin_write().expect("begin");
        tx.put_node(
            &node(round % 60),
            &NodeRecord::new(
                [],
                BTreeMap::from([("v".to_owned(), Value::Int(3000 + round))]),
            ),
        )
        .expect("node");
        tx.commit(&format!("graph: churn {round}"), &[], None)
            .expect("commit");
    }
    let stats = graph.gc().expect("gc");
    assert!(
        stats.deltas > 0,
        "churn should produce REF_DELTAs worth protecting (got {})",
        stats.deltas
    );

    let stem = acetone_pack_stem(&project);
    let pack = project.join(format!(".git/objects/pack/{stem}.pack"));
    let keep = project.join(format!(".git/objects/pack/{stem}.keep"));
    assert!(pack.exists(), "acetone pack {stem}.pack present after gc");
    assert!(keep.exists(), "acetone pack must be marked .keep after gc");
    let pack_size = std::fs::metadata(&pack).expect("meta").len();

    // A foreign, aggressive repack of the whole repository.
    git(&project, &["repack", "-a", "-d"]);

    // With the `.keep`, git left acetone's pack (and its deltas) exactly in place.
    assert!(pack.exists(), "kept pack must survive `git repack -a -d`");
    assert_eq!(
        std::fs::metadata(&pack).expect("meta").len(),
        pack_size,
        "kept pack must be byte-unchanged by the foreign repack"
    );
    assert!(
        keep.exists(),
        "the .keep marker survives the foreign repack too"
    );
    git(&project, &["fsck", "--strict"]);
    // Reopen (a fresh handle sees the new pack layout) and confirm the graph reads.
    let reopened = Repository::open(&project).expect("reopen");
    assert!(
        reopened
            .workspace_snapshot()
            .expect("snapshot")
            .get_node(&node(0))
            .expect("get")
            .is_some(),
        "graph still readable after a foreign repack"
    );

    // The `.keep` is load-bearing: remove it and the same repack folds the pack
    // away — proving it was what protected acetone's deltas.
    std::fs::remove_file(&keep).expect("rm keep");
    git(&project, &["repack", "-a", "-d"]);
    assert!(
        !pack.exists(),
        "without .keep, `git repack -a -d` must fold acetone's pack into git's"
    );
    // No object was lost — git repacked them into its own pack.
    git(&project, &["fsck", "--strict"]);
    let reopened = Repository::open(&project).expect("reopen");
    assert!(
        reopened
            .workspace_snapshot()
            .expect("snapshot")
            .get_node(&node(0))
            .expect("get")
            .is_some(),
        "graph still readable after its pack was folded into git's"
    );
}

#[test]
fn gc_guards_code_reachable_only_from_remote_tracking_refs() {
    // Reading B, the realistic co-tenant shape: a graph added to a *cloned* code
    // repo, which carries the code under `refs/remotes/origin/*` (and may carry
    // notes/stash). Those are the user's code, not the graph's — gc must guard
    // them exactly like `refs/heads/*` code branches. A code object reachable
    // ONLY from a remote-tracking ref must stay loose and out of acetone's pack;
    // owning it (the fallthrough bug) would draw a clone's code into acetone's
    // pack — reading A in disguise.
    let (project, _dir, _code_commit, _code_blob) = code_repo();
    let remote_blob = loose_commit_only_on_ref(&project, "refs/remotes/origin/main");
    assert!(
        loose_object_exists(&project, &remote_blob),
        "precondition: remote-only code blob is loose"
    );

    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    seed_graph(&graph, 30);
    for round in 0..10i64 {
        let mut tx = graph.begin_write().expect("begin");
        tx.put_node(
            &node(round % 30),
            &NodeRecord::new(
                [],
                BTreeMap::from([("v".to_owned(), Value::Int(2000 + round))]),
            ),
        )
        .expect("node");
        tx.commit(&format!("graph: churn {round}"), &[], None)
            .expect("commit");
    }

    graph.gc().expect("gc");

    // The remote-tracking code object is guarded: still loose, never packed by
    // acetone, still retrievable.
    assert!(
        loose_object_exists(&project, &remote_blob),
        "reading B: gc must not pack/prune a code object reachable only from refs/remotes/*"
    );
    assert!(
        object_retrievable(&project, &remote_blob),
        "the remote-only code blob must remain retrievable"
    );
    // The remote-tracking ref itself is untouched.
    assert!(
        object_retrievable(
            &project,
            &git(&project, &["rev-parse", "refs/remotes/origin/main"])
        ),
        "the remote-tracking ref's commit must remain retrievable"
    );
}

#[test]
fn migrate_rewrites_only_graph_refs_leaving_code_untouched() {
    // Phase 8 exit criterion 2 (migrate half): a history-rewriting migrate of
    // the graph must rewrite only the graph's refs; the code's refs and git
    // HEAD are untouched.
    let (project, _dir, code_commit, _blob) = code_repo();
    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    seed_graph(&graph, 50);

    let graph_branch_before = graph
        .store()
        .read_ref("refs/heads/acetone/g/main")
        .expect("read")
        .expect("graph branch exists");
    // The exact set of branch NAMES before migrate — nothing under refs/heads/
    // should appear or disappear (only the graph branch's target may change).
    let branch_names_before = git(
        &project,
        &["for-each-ref", "--format=%(refname)", "refs/heads/"],
    );

    // Re-chunk migrate: version-preserving but rewrites every graph commit hash.
    let new_params = ChunkParams::new(2048, 13, 131072).expect("params");
    let report = rewrite_history(&graph, &Rechunk::new(new_params)).expect("migrate");
    assert_eq!(
        report.backup_prefix.as_deref(),
        Some("refs/acetone/g/migrate-backups/1/")
    );
    assert_eq!(
        graph
            .store()
            .read_ref("refs/acetone/g/migrate-backups/1/heads/main")
            .expect("read"),
        Some(graph_branch_before)
    );
    // The graph's own workspace followed: it can be written and committed.
    assert!(!graph.is_dirty().expect("dirty"), "the workspace moved too");
    seed_graph(&graph, 51);

    // The graph's branch was rewritten...
    let graph_branch_after = graph
        .store()
        .read_ref("refs/heads/acetone/g/main")
        .expect("read")
        .expect("graph branch still exists");
    assert_ne!(
        graph_branch_before, graph_branch_after,
        "migrate must rewrite the graph branch"
    );
    // ...while the code branch and git HEAD are completely untouched.
    assert_eq!(
        git(&project, &["rev-parse", "refs/heads/main"]),
        code_commit,
        "migrate must not touch the code branch"
    );
    assert_eq!(
        git(&project, &["symbolic-ref", "HEAD"]),
        "refs/heads/main",
        "migrate must not touch git HEAD"
    );
    assert_eq!(
        git(
            &project,
            &["for-each-ref", "--format=%(refname)", "refs/heads/"]
        ),
        branch_names_before,
        "migrate must not create or delete any branch"
    );
    // The graph data survives the rewrite.
    let reopened = Repository::open(&project).expect("reopen");
    assert!(
        reopened
            .workspace_snapshot()
            .expect("snapshot")
            .get_node(&node(0))
            .expect("get")
            .is_some(),
        "graph data preserved across migrate"
    );
}

#[test]
fn a_graph_co_tenants_a_code_repo_without_touching_it() {
    let dir = tempfile::tempdir().expect("tmp");
    let project = dir.path().join("project");
    std::fs::create_dir(&project).expect("mkdir");

    // 1. An ordinary code repository with one commit on `main`.
    git(&project, &["-c", "init.defaultBranch=main", "init"]);
    std::fs::write(project.join("README.md"), "the source code").expect("write");
    git(&project, &["add", "README.md"]);
    git(&project, &["commit", "-m", "code: initial commit"]);
    let code_commit = git(&project, &["rev-parse", "refs/heads/main"]);
    let code_head = git(&project, &["symbolic-ref", "HEAD"]);
    assert_eq!(code_head, "refs/heads/main", "sanity: code is on main");

    // 2. Add an acetone graph as a co-tenant of that repository.
    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    {
        let mut tx = graph.begin_write().expect("begin");
        tx.put_schema(&SchemaEntry::Label {
            name: "N".into(),
            def: LabelDef::new(vec!["id".into()], BTreeMap::new(), [], []).expect("label"),
        })
        .expect("schema");
        tx.put_node(
            &node(1),
            &NodeRecord::new([], BTreeMap::from([("v".to_owned(), Value::Int(42))])),
        )
        .expect("node");
        tx.commit("graph: first commit", &[], None).expect("commit");
    }

    // 3. The code is completely untouched.
    assert_eq!(
        git(&project, &["rev-parse", "refs/heads/main"]),
        code_commit,
        "the code branch must not move"
    );
    assert_eq!(
        git(&project, &["symbolic-ref", "HEAD"]),
        "refs/heads/main",
        "the user's git HEAD must stay on their code"
    );

    // 4. The graph lives on its own ref namespace, with its own head pointer.
    let graph_branch = git(&project, &["rev-parse", "refs/heads/acetone/g/main"]);
    assert!(!graph_branch.is_empty(), "the graph branch has a commit");
    assert_ne!(graph_branch, code_commit, "graph and code are distinct");
    assert_eq!(
        git(&project, &["symbolic-ref", "refs/acetone/g/HEAD"]),
        "refs/heads/acetone/g/main",
        "the graph's current-branch pointer is its private symref, not HEAD"
    );
    // Both branches are listed by git — they coexist.
    let branches = git(
        &project,
        &["for-each-ref", "--format=%(refname)", "refs/heads/"],
    );
    assert!(branches.contains("refs/heads/main"), "code branch present");
    assert!(
        branches.contains("refs/heads/acetone/g/main"),
        "graph branch present alongside it"
    );

    // 5. Reopen: the layout is detected as co-tenant, and the graph reads back.
    drop(graph);
    let reopened = Repository::open(&project).expect("reopen");
    assert_eq!(
        reopened.namespace().branch_prefix(),
        "refs/heads/acetone/g/",
        "open detects co-tenant mode from the graph marker"
    );
    assert_eq!(
        reopened.current_branch().expect("branch").as_deref(),
        Some("refs/heads/acetone/g/main"),
        "the graph is on its namespaced branch"
    );
    assert!(
        reopened
            .workspace_snapshot()
            .expect("snapshot")
            .get_node(&node(1))
            .expect("get")
            .is_some(),
        "the graph's data survives the round trip"
    );
    // The code working tree is still intact.
    assert_eq!(
        std::fs::read_to_string(project.join("README.md")).expect("read"),
        "the source code"
    );
}

#[test]
fn an_interrupted_co_tenant_init_never_lets_a_write_reach_code() {
    // Marker-first ordering (ADR-0050): if init is interrupted after the graph
    // marker is written but before the workspace exists, `open` must still see
    // co-tenant mode and refuse (NoWorkspace) — never fall back to standalone,
    // which would let a later write land on the user's `refs/heads/main`.
    let dir = tempfile::tempdir().expect("tmp");
    let project = dir.path().join("project");
    std::fs::create_dir(&project).expect("mkdir");
    git(&project, &["-c", "init.defaultBranch=main", "init"]);
    std::fs::write(project.join("README.md"), "code").expect("write");
    git(&project, &["add", "README.md"]);
    git(&project, &["commit", "-m", "code"]);
    let code_commit = git(&project, &["rev-parse", "refs/heads/main"]);

    // Simulate a crash mid-init: only the graph marker exists (a direct ref at
    // the empty blob); no workspace ref, no head symref.
    let empty_blob = git(&project, &["hash-object", "-w", "/dev/null"]);
    git(
        &project,
        &["update-ref", "refs/acetone/graphs/g", &empty_blob],
    );

    // `open` must detect co-tenant mode and refuse — not present a usable
    // standalone repo whose writes would move the code branch.
    assert!(
        Repository::open(&project).is_err(),
        "an interrupted co-tenant init must not open as a usable standalone repo"
    );
    // The code is untouched regardless.
    assert_eq!(
        git(&project, &["rev-parse", "refs/heads/main"]),
        code_commit
    );
    assert_eq!(git(&project, &["symbolic-ref", "HEAD"]), "refs/heads/main");
}

#[test]
fn open_revalidates_a_hand_crafted_graph_marker_name() {
    // acetone-c2a finding 2: `open` derives the graph name from the marker ref
    // and must re-validate it, not trust it. `refs/acetone/graphs/a/b` is a
    // perfectly valid *git* ref, but its stripped graph name "a/b" would split
    // the ref namespace (`refs/heads/acetone/a/b/*`) — a shape only a
    // hand-crafted marker can produce, since `init_co_tenant` validates the
    // name before writing the marker. Open must fail loudly with
    // InvalidGraphName rather than construct an odd namespace, and must leave
    // the code untouched. (Misclassification was already deletion-safe —
    // pruning is gated on durable-pack membership — this closes the
    // classification hole itself.)
    let dir = tempfile::tempdir().expect("tmp");
    let project = dir.path().join("project");
    std::fs::create_dir(&project).expect("mkdir");
    git(&project, &["-c", "init.defaultBranch=main", "init"]);
    std::fs::write(project.join("f"), "x").expect("write");
    git(&project, &["add", "f"]);
    git(&project, &["commit", "-m", "code"]);
    let code_commit = git(&project, &["rev-parse", "refs/heads/main"]);

    // Hand-craft the marker the way an attacker (or a corrupted tool) with
    // direct .git access would.
    let empty_blob = git(&project, &["hash-object", "-w", "/dev/null"]);
    git(
        &project,
        &["update-ref", "refs/acetone/graphs/a/b", &empty_blob],
    );

    match Repository::open(&project) {
        Err(acetone_graph::GraphError::InvalidGraphName { name, .. }) => {
            assert_eq!(name, "a/b", "the offending marker-derived name is named");
        }
        other => panic!("expected InvalidGraphName for a crafted marker, got {other:?}"),
    }
    // The code branch and HEAD are untouched by the refused open.
    assert_eq!(
        git(&project, &["rev-parse", "refs/heads/main"]),
        code_commit
    );
    assert_eq!(git(&project, &["symbolic-ref", "HEAD"]), "refs/heads/main");
}

#[test]
fn init_co_tenant_rejects_bad_graph_names_and_duplicates() {
    let dir = tempfile::tempdir().expect("tmp");
    let project = dir.path().join("project");
    std::fs::create_dir(&project).expect("mkdir");
    git(&project, &["-c", "init.defaultBranch=main", "init"]);
    std::fs::write(project.join("f"), "x").expect("write");
    git(&project, &["add", "f"]);
    git(&project, &["commit", "-m", "code"]);

    for bad in ["", "a/b", "..", "a..b", ".hidden", "a b", "a~b"] {
        assert!(
            Repository::init_co_tenant(&project, bad, InitOptions::default()).is_err(),
            "graph name {bad:?} must be rejected"
        );
    }

    // A valid graph initialises once; a second attempt for the same name fails.
    Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("first init");
    assert!(
        Repository::init_co_tenant(&project, "g", InitOptions::default()).is_err(),
        "re-initialising the same graph must fail"
    );
}

#[test]
fn migrate_recovery_refuses_a_journal_naming_the_code_branch() {
    // Co-tenant isolation (acetone-w9uu): a migrate journal is local-only,
    // transient state carried on disk (`refs/acetone/<graph>/migrate-journal`).
    // Because a routine `acetone migrate` completes any pending journal BEFORE
    // its guards, a journal crafted to name a FOREIGN ref — the user's code
    // branch `refs/heads/main` — with `expected` = its current value would let
    // a migrate silently repoint the victim's code branch. Recovery must
    // refuse such a journal, leaving the foreign ref untouched and the journal
    // in place (the same refuse-and-keep semantics as a ref moved externally).
    let (project, _dir, code_commit, _blob) = code_repo();
    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    seed_graph(&graph, 20);

    // A real, existing object to use as the crafted swing's target: the
    // graph's own branch head. The point is the NAME (a foreign ref), not a
    // bogus target — so the ownership check, not the existence check, is what
    // refuses it.
    let graph_head = graph
        .store()
        .read_ref("refs/heads/acetone/g/main")
        .expect("read")
        .expect("graph branch exists");
    let code_main = Hash::from_hex(&code_commit).expect("code main hash");

    // Forge a journal that would repoint the user's code branch to the graph
    // head, and hang it off the graph's private journal ref exactly as a real
    // interrupted migration would.
    let journal = MigrateJournal {
        transform: None,
        swings: vec![RefSwing {
            name: "refs/heads/main".into(),
            expected: Some(code_main),
            new: graph_head,
        }],
    };
    let blob = graph.store().put(&journal.encode()).expect("journal blob");
    graph
        .store()
        .write_ref(graph.namespace().migrate_journal_ref(), None, &blob)
        .expect("journal ref");

    // A routine migrate must refuse: recovery runs first and rejects the
    // foreign ref.
    match rewrite_history(&graph, &Rechunk::new(ChunkParams::default())) {
        Err(acetone_graph::GraphError::Migrate(msg)) => {
            assert!(
                msg.contains("refs/heads/main"),
                "names the offending ref: {msg}"
            );
            assert!(
                msg.contains("owned") || msg.contains("foreign"),
                "explains it is not the graph's ref: {msg}"
            );
        }
        other => panic!("expected a foreign-ref recovery refusal, got {other:?}"),
    }

    // The victim's code branch never moved, and the journal is kept for the
    // operator to inspect and delete by hand.
    assert_eq!(
        git(&project, &["rev-parse", "refs/heads/main"]),
        code_commit,
        "the code branch must not be repointed"
    );
    assert!(
        pending_migration(&graph).expect("pending").is_some(),
        "the refused journal is kept, not silently cleared"
    );
}

#[test]
fn gc_guards_a_code_worktrees_private_refs_and_packs_the_graphs() {
    // acetone-6g5.10 + PR #212 review Major 1: gc enumerates every linked
    // worktree's private refs, classified by OWNERSHIP. A code worktree's
    // `refs/worktree/*` state is foreign — its objects must stay loose
    // (guarded in place, never drawn into the graph's pack, per ADR-0051
    // reading B) — while the graph's own linked-worktree workspace
    // (`refs/worktree/acetone/*`) is graph state and must be packed.
    let (project, dir, _code_commit, _code_blob) = code_repo();
    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    seed_graph(&graph, 30);
    for round in 0..10i64 {
        let mut tx = graph.begin_write().expect("begin");
        tx.put_node(
            &node(round % 30),
            &NodeRecord::new(
                [],
                BTreeMap::from([("v".to_owned(), Value::Int(9000 + round))]),
            ),
        )
        .expect("node");
        tx.commit(&format!("churn {round}"), &[], None)
            .expect("commit");
    }

    // A code worktree with a private ref at a blob referenced by nothing else.
    let wt = dir.path().join("code-wt");
    git(
        &project,
        &["worktree", "add", "--detach", wt.to_str().unwrap()],
    );
    let foreign_blob = {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(["hash-object", "-w", "--stdin"])
            .env("GIT_WORK_TREE", &wt)
            .arg("--")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                use std::io::Write;
                c.stdin
                    .as_mut()
                    .unwrap()
                    .write_all(b"private tool state, not the graph's")?;
                c.wait_with_output()
            })
            .expect("hash-object");
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let wt_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(args)
            .output()
            .expect("git in worktree");
        assert!(out.status.success(), "git {args:?}: {:?}", out);
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    wt_git(&["update-ref", "refs/worktree/mytool/state", &foreign_blob]);

    graph.gc().expect("gc");

    // Foreign private ref: guarded in place — loose, retrievable, unpacked.
    assert!(
        loose_object_exists(&project, &foreign_blob),
        "reading B: the code worktree's private blob must stay loose"
    );
    assert!(
        !packed_object_exists(&project, &foreign_blob),
        "reading B: the code worktree's private blob must not enter the graph's pack"
    );
    assert_eq!(
        wt_git(&["rev-parse", "refs/worktree/mytool/state"]),
        foreign_blob,
        "the foreign private ref survives"
    );
}

#[test]
fn migrate_recovery_refuses_a_journal_naming_worktree_merge_state() {
    // PR #212 review: gc ownership classification (acetone-6g5.10) made
    // `refs/worktree/acetone/*` graph-owned, but the migrate-journal swing
    // surface must not widen with it (acetone-w9uu). Within refs/worktree/
    // the workspace pointer stays the ONLY legitimate swing target; a
    // journal naming per-worktree merge state is refused and kept.
    let (project, _dir, _code_commit, _blob) = code_repo();
    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    seed_graph(&graph, 10);
    let graph_head = graph
        .store()
        .read_ref("refs/heads/acetone/g/main")
        .expect("read")
        .expect("graph branch exists");

    let journal = MigrateJournal {
        transform: None,
        swings: vec![RefSwing {
            name: "refs/worktree/acetone/merge-head".into(),
            expected: None,
            new: graph_head,
        }],
    };
    let blob = graph.store().put(&journal.encode()).expect("journal blob");
    graph
        .store()
        .write_ref(graph.namespace().migrate_journal_ref(), None, &blob)
        .expect("journal ref");

    match rewrite_history(&graph, &Rechunk::new(ChunkParams::default())) {
        Err(acetone_graph::GraphError::Migrate(msg)) => {
            assert!(
                msg.contains("refs/worktree/acetone/merge-head"),
                "names the offending ref: {msg}"
            );
        }
        other => panic!("expected a refusal for worktree merge state, got {other:?}"),
    }
    assert!(
        pending_migration(&graph).expect("pending").is_some(),
        "the refused journal is kept"
    );
}

/// fsck of a co-tenant graph scopes to that graph's namespace: the user's
/// own code branches sharing the repository must NOT be walked, so a
/// non-acetone commit on `main` is never reported as a Commit finding
/// (acetone-j6ui). Before the scoping, `check_store` walked
/// `refs/heads/*` unconditionally and flagged the user's `main`.
#[test]
fn fsck_of_a_co_tenant_graph_ignores_the_users_own_branches() {
    let (project, _dir, _code_commit, _code_blob) = code_repo();
    // The project's `main` carries a plain git commit — not an acetone
    // commit. A namespace-blind fsck reads it as a branch tip and reports
    // it; a scoped fsck under refs/heads/acetone/g/ never sees it.
    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    seed_graph(&graph, 10);

    let report = acetone_graph::fsck::check(&graph).expect("fsck");
    // The user's main is a non-acetone commit; if it were walked it would
    // surface as a Commit finding. Scoped, the report is clean of it.
    assert!(
        report
            .findings
            .iter()
            .all(|f| { !matches!(f.kind, acetone_graph::fsck::FindingKind::Commit) }),
        "co-tenant fsck must not walk the user's code branches: {:?}",
        report.findings
    );

    // And check_path (the damaged-workspace entry) scopes the same way.
    let report = acetone_graph::fsck::check_path(&project).expect("fsck_path");
    assert!(
        report
            .findings
            .iter()
            .all(|f| { !matches!(f.kind, acetone_graph::fsck::FindingKind::Commit) }),
        "check_path must scope too: {:?}",
        report.findings
    );
}

/// Read the raw value of a ref via git plumbing, or `None` if it is absent.
fn ref_value(project: &Path, refname: &str) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(project)
        .args(["rev-parse", "--verify", "--quiet", refname])
        .output()
        .expect("rev-parse");
    if out.status.success() {
        Some(
            String::from_utf8(out.stdout)
                .expect("utf8")
                .trim()
                .to_owned(),
        )
    } else {
        None
    }
}

/// acetone-j6ui — the load-bearing upgrade guard. A co-tenant graph written
/// before the per-graph workspace-ref split keeps its uncommitted workspace
/// under the shared global `refs/worktree/acetone/workspace`. After upgrade,
/// that workspace must NOT be lost: reads find it via the legacy fallback,
/// and the first write migrates it to the per-graph ref (no CAS desync,
/// because `begin_write` sources the CAS `expected` from the per-graph ref —
/// absent, so a create — while reading the base content via the fallback).
#[test]
fn a_pre_split_co_tenant_workspace_survives_the_upgrade_and_migrates_on_write() {
    let (project, _dir, _code_commit, _code_blob) = code_repo();
    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    seed_graph(&graph, 3);

    // Stage an UNCOMMITTED write, so the workspace ref diverges from the
    // branch tip — this is the state that would be lost if the fallback or
    // migration were wrong (a committed state would survive via the branch
    // regardless).
    let mut tx = graph.begin_write().expect("begin");
    tx.put_node(
        &node(99),
        &NodeRecord::new([], BTreeMap::from([("v".to_owned(), Value::Int(99))])),
    )
    .expect("node");
    tx.save().expect("save uncommitted");
    drop(graph);

    // Simulate the pre-split on-disk state: move the workspace from the
    // per-graph ref to the shared global name an old binary wrote it under.
    let per_graph = "refs/worktree/acetone/g/workspace";
    let shared = "refs/worktree/acetone/workspace";
    let workspace_value = ref_value(&project, per_graph).expect("per-graph workspace present");
    git(&project, &["update-ref", shared, &workspace_value]);
    git(&project, &["update-ref", "-d", per_graph]);
    assert!(
        ref_value(&project, per_graph).is_none(),
        "precondition: per-graph ref is absent (pre-split state)"
    );

    // (1) Reads find the uncommitted workspace via the legacy fallback.
    let reopened = Repository::open(&project).expect("reopen after pre-split rewrite");
    assert!(
        reopened
            .workspace_snapshot()
            .expect("snapshot")
            .get_node(&node(99))
            .expect("get")
            .is_some(),
        "the uncommitted node must be readable via the legacy shared ref"
    );

    // (2) The first write migrates the workspace to the per-graph ref
    //     without losing the pre-existing uncommitted node.
    let mut tx = reopened.begin_write().expect("begin after upgrade");
    tx.put_node(
        &node(100),
        &NodeRecord::new([], BTreeMap::from([("v".to_owned(), Value::Int(100))])),
    )
    .expect("node");
    tx.save().expect("save migrates to per-graph");

    assert!(
        ref_value(&project, per_graph).is_some(),
        "the first write must materialise the per-graph workspace ref"
    );

    // (3) A completely fresh handle now reads BOTH the pre-split uncommitted
    //     node and the post-upgrade one from the per-graph ref (the shared
    //     ref is gone — the migrating write cleaned it up, acetone-j6ui.3).
    let fresh = Repository::open(&project).expect("fresh open");
    let snap = fresh.workspace_snapshot().expect("snapshot");
    assert!(
        snap.get_node(&node(99)).expect("get").is_some(),
        "the pre-split uncommitted node must survive the migration"
    );
    assert!(
        snap.get_node(&node(100)).expect("get").is_some(),
        "the post-upgrade node must be present"
    );

    // (4) Unit 3 (acetone-j6ui.3) landed: the write that materialised the
    //     per-graph ref also cleans the stale shared one up — the
    //     crash-window invariant (per-graph wins while both exist) still
    //     holds in the instant between the CAS and the cleanup.
    assert!(
        ref_value(&project, shared).is_none(),
        "the migrating write cleans the stale shared ref up (acetone-j6ui.3)"
    );
    assert_eq!(
        ref_value(&project, per_graph).expect("per-graph present"),
        ref_value(&project, "refs/worktree/acetone/g/workspace").expect("same"),
        "the per-graph ref is authoritative"
    );
}

/// acetone-j6ui / PR #262 review Blocker 1. `merge_in_progress()` must see a
/// merge-head left on the pre-split SHARED ref by a co-tenant merge begun
/// before the per-graph split — `manifest.conflicts` alone is not a
/// sufficient signal, because resolving the last conflict clears the map to
/// `None` while the merge stays in progress until the completion commit
/// (PR #228 blocker 1). Missing this silently re-trusts a declaration index
/// mid-merge and can return short results.
#[test]
fn merge_in_progress_sees_a_legacy_shared_merge_head() {
    let (project, _dir, _c, _b) = code_repo();
    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    seed_graph(&graph, 2);
    drop(graph);

    // A merge begun before the split leaves MERGE_HEAD on the shared global
    // ref; the workspace carries no conflicts map (all resolved, not yet
    // committed — the exact window the bug hides in).
    let head = git(&project, &["rev-parse", "refs/heads/acetone/g/main"]);
    git(
        &project,
        &["update-ref", "refs/worktree/acetone/merge-head", &head],
    );
    // The per-graph merge-head is absent — so a namespace-only read misses it.
    assert!(
        ref_value(&project, "refs/worktree/acetone/g/merge-head").is_none(),
        "precondition: no per-graph merge-head"
    );

    let reopened = Repository::open(&project).expect("reopen");
    assert!(
        reopened
            .workspace_snapshot()
            .expect("snapshot")
            .merge_in_progress(),
        "merge_in_progress must see the legacy shared merge-head"
    );
    // And the Repository-level reader agrees (it already had the fallback).
    assert!(
        reopened.merge_head().expect("merge_head").is_some(),
        "merge_head must also find the legacy shared ref"
    );
}

/// acetone-j6ui / PR #262 review Major 2. fsck must VERIFY a co-tenant
/// graph's per-graph workspace ref — this PR moves the uncommitted
/// workspace there, and the main-worktree case writes no durability anchor,
/// so the per-graph ref is the workspace's only record. A corrupt
/// uncommitted workspace must be reported, not skipped.
#[test]
fn fsck_verifies_the_per_graph_workspace_ref() {
    use acetone_graph::fsck::{self, FindingKind};
    let (project, _dir, _c, code_blob) = code_repo();
    let graph =
        Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init_co_tenant");
    seed_graph(&graph, 2);
    // Stage an UNCOMMITTED write so the per-graph workspace ref holds live
    // uncommitted state.
    let mut tx = graph.begin_write().expect("begin");
    tx.put_node(
        &node(42),
        &NodeRecord::new([], BTreeMap::from([("v".to_owned(), Value::Int(42))])),
    )
    .expect("node");
    tx.save().expect("save uncommitted");

    // Sanity: a healthy per-graph workspace fscks clean of Manifest findings.
    let clean = fsck::check(&graph).expect("fsck");
    assert!(
        !clean
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::Manifest),
        "healthy per-graph workspace: no Manifest finding, got {:?}",
        clean.findings
    );

    // Corrupt the per-graph workspace ref: point it at a blob that is not a
    // workspace tree (the code blob). fsck must now report it.
    git(
        &project,
        &[
            "update-ref",
            "refs/worktree/acetone/g/workspace",
            &code_blob,
        ],
    );
    let reopened = Repository::open(&project);
    // `open` may itself fail to decode the corrupt workspace; fsck::check_path
    // is the damaged-workspace entry, so drive fsck the way the runbook does.
    let report = match &reopened {
        Ok(repo) => fsck::check(repo).expect("fsck"),
        Err(_) => fsck::check_path(&project).expect("fsck_path"),
    };
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::Manifest),
        "fsck must report the corrupt per-graph workspace ref, got {:?}",
        report.findings
    );
}

/// acetone-j6ui: a repository hosts more than one co-tenant graph. init no
/// longer refuses a second graph; each has its own namespace and per-graph
/// workspace ref, so writes are isolated; plain open can't choose; open_graph
/// selects; list_graphs enumerates; a bad name is NoSuchGraph.
#[test]
fn two_co_tenant_graphs_coexist_and_are_selectable_and_isolated() {
    let (project, _dir, _c, _b) = code_repo();

    let a =
        Repository::init_co_tenant(&project, "alpha", InitOptions::default()).expect("init alpha");
    seed_graph(&a, 2); // nodes 0,1 in alpha

    // A SECOND graph now succeeds (was GraphExists before acetone-j6ui).
    let b =
        Repository::init_co_tenant(&project, "beta", InitOptions::default()).expect("init beta");
    // Give beta a distinct node so cross-reads are detectable.
    let mut tx = b.begin_write().expect("begin beta");
    tx.put_schema(&SchemaEntry::Label {
        name: "N".into(),
        def: LabelDef::new(vec!["id".into()], BTreeMap::new(), [], []).expect("label"),
    })
    .expect("schema");
    tx.put_node(
        &node(77),
        &NodeRecord::new([], BTreeMap::from([("v".to_owned(), Value::Int(77))])),
    )
    .expect("node");
    tx.commit("beta: seed", &[], None).expect("commit beta");

    // A same-name re-init is still refused.
    assert!(
        matches!(
            Repository::init_co_tenant(&project, "alpha", InitOptions::default()),
            Err(acetone_graph::GraphError::GraphExists { .. })
        ),
        "re-initialising an existing graph must fail"
    );

    // list_graphs enumerates both, sorted.
    assert_eq!(
        Repository::list_graphs(&project).expect("list"),
        vec!["alpha".to_owned(), "beta".to_owned()]
    );

    // Plain open cannot choose.
    assert!(
        matches!(
            Repository::open(&project),
            Err(acetone_graph::GraphError::MultipleGraphs { .. })
        ),
        "plain open must refuse to choose among multiple graphs"
    );

    // open_graph selects; each graph sees ONLY its own nodes.
    let a = Repository::open_graph(&project, "alpha").expect("open alpha");
    let sa = a.workspace_snapshot().expect("snap alpha");
    assert!(
        sa.get_node(&node(0)).expect("get").is_some(),
        "alpha has node 0"
    );
    assert!(
        sa.get_node(&node(77)).expect("get").is_none(),
        "alpha must NOT see beta's node 77 (isolation)"
    );
    let b = Repository::open_graph(&project, "beta").expect("open beta");
    let sb = b.workspace_snapshot().expect("snap beta");
    assert!(
        sb.get_node(&node(77)).expect("get").is_some(),
        "beta has node 77"
    );
    assert!(
        sb.get_node(&node(0)).expect("get").is_none(),
        "beta must NOT see alpha's node 0 (isolation)"
    );

    // A missing graph names the available ones.
    match Repository::open_graph(&project, "gamma") {
        Err(acetone_graph::GraphError::NoSuchGraph { name, available }) => {
            assert_eq!(name, "gamma");
            assert_eq!(available, vec!["alpha".to_owned(), "beta".to_owned()]);
        }
        other => panic!("expected NoSuchGraph, got {other:?}"),
    }

    // The graph branches are on disjoint namespaces; code's main is untouched.
    assert_eq!(git(&project, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert!(ref_value(&project, "refs/heads/acetone/alpha/main").is_some());
    assert!(ref_value(&project, "refs/heads/acetone/beta/main").is_some());
}

/// acetone-j6ui / PR #263 review Blocker 1. A half-initialised SECOND graph
/// (marker written, per-graph workspace not yet provisioned) on a repo where
/// the FIRST graph's workspace lingers on the pre-split shared ref must NOT
/// read the first graph's workspace via the shared-ref fallback. Two
/// defences: init migrates the sole graph's shared workspace to its
/// per-graph ref before the second marker exists, and the shared-ref
/// fallback fires only for a sole graph.
#[test]
fn a_torn_second_init_does_not_read_the_first_graphs_workspace() {
    let (project, _dir, _c, _b) = code_repo();
    let alpha =
        Repository::init_co_tenant(&project, "alpha", InitOptions::default()).expect("init alpha");
    seed_graph(&alpha, 2);
    // Stage uncommitted work in alpha, then put its workspace on the OLD
    // shared ref (a pre-split repo) and drop alpha's per-graph ref.
    let mut tx = alpha.begin_write().expect("begin");
    tx.put_node(
        &node(42),
        &NodeRecord::new([], BTreeMap::from([("v".to_owned(), Value::Int(42))])),
    )
    .expect("node");
    tx.save().expect("save");
    drop(alpha);
    let a_ws = "refs/worktree/acetone/alpha/workspace";
    let shared = "refs/worktree/acetone/workspace";
    let val = ref_value(&project, a_ws).expect("alpha ws present");
    git(&project, &["update-ref", shared, &val]);
    git(&project, &["update-ref", "-d", a_ws]);

    // Simulate a TORN second init: write beta's marker but do NOT provision
    // its per-graph workspace ref (the crash window this PR must survive).
    // The marker points at a throwaway empty blob, as init_co_tenant's does.
    let empty_blob = {
        use std::io::Write;
        let mut c = std::process::Command::new("git")
            .arg("-C")
            .arg(&project)
            .args(["hash-object", "-w", "-t", "blob", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn");
        c.stdin.take().unwrap().write_all(b"").unwrap();
        let o = c.wait_with_output().unwrap();
        String::from_utf8(o.stdout).unwrap().trim().to_owned()
    };
    git(
        &project,
        &["update-ref", "refs/acetone/graphs/beta", &empty_blob],
    );
    assert!(
        ref_value(&project, "refs/worktree/acetone/beta/workspace").is_none(),
        "precondition: beta's per-graph workspace is absent (torn init)"
    );

    // Opening beta must NOT return alpha's node 42. With two markers now
    // present, the shared-ref fallback is disabled, so beta reads as a
    // virtual/absent workspace — a `NoWorkspace` error is the expected
    // outcome (there is no committed beta workspace and no valid fallback).
    // If it DOES open, it must not expose alpha's data. Asserting the error
    // shape (rather than `if let Ok`) keeps the test from passing silently.
    match Repository::open_graph(&project, "beta") {
        Err(acetone_graph::GraphError::NoWorkspace { .. }) => {}
        Ok(beta) => {
            let snap = beta.workspace_snapshot().expect("snap");
            assert!(
                snap.get_node(&node(42)).expect("get").is_none(),
                "ISOLATION: torn beta must not see alpha's uncommitted node 42"
            );
        }
        other => panic!("torn beta must be NoWorkspace or isolated, got {other:?}"),
    }
}

/// The data-preservation half of the fix: adding a SECOND graph migrates the
/// FIRST graph's shared-ref workspace to its per-graph ref, so the first
/// graph keeps its uncommitted work (the sole-graph fallback would otherwise
/// stop seeing it once a second graph exists).
#[test]
fn adding_a_second_graph_preserves_the_first_graphs_shared_workspace() {
    let (project, _dir, _c, _b) = code_repo();
    let alpha =
        Repository::init_co_tenant(&project, "alpha", InitOptions::default()).expect("init alpha");
    seed_graph(&alpha, 2);
    let mut tx = alpha.begin_write().expect("begin");
    tx.put_node(
        &node(55),
        &NodeRecord::new([], BTreeMap::from([("v".to_owned(), Value::Int(55))])),
    )
    .expect("node");
    tx.save().expect("save");
    drop(alpha);
    // Put alpha on the pre-split shared ref.
    let a_ws = "refs/worktree/acetone/alpha/workspace";
    let shared = "refs/worktree/acetone/workspace";
    let val = ref_value(&project, a_ws).expect("alpha ws");
    git(&project, &["update-ref", shared, &val]);
    git(&project, &["update-ref", "-d", a_ws]);

    // Add a second graph through the real init path.
    Repository::init_co_tenant(&project, "beta", InitOptions::default()).expect("init beta");

    // Alpha's workspace was migrated to its per-graph ref, and its
    // uncommitted node survives; the shared ref is gone.
    assert!(
        ref_value(&project, a_ws).is_some(),
        "alpha's workspace must be migrated to its per-graph ref"
    );
    assert!(
        ref_value(&project, shared).is_none(),
        "the shared ref must be removed by the migration"
    );
    let alpha = Repository::open_graph(&project, "alpha").expect("reopen alpha");
    assert!(
        alpha
            .workspace_snapshot()
            .expect("snap")
            .get_node(&node(55))
            .expect("get")
            .is_some(),
        "alpha's uncommitted node must survive adding a second graph"
    );
}

/// The pre-split shared workspace ref is litter once a sole graph's first
/// write materialises the per-graph ref — the next write cleans it up
/// (acetone-j6ui.3; the correctness hazard was closed in PR #263, this is
/// the lingering dead ref).
#[test]
fn a_write_cleans_up_the_pre_split_shared_refs() {
    let (project, _guard, _commit, _blob) = code_repo();
    let repo = Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init g");
    // Committed base + a staged (uncommitted) node.
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::Label {
        name: "N".into(),
        def: LabelDef::new(vec!["id".into()], BTreeMap::new(), [], []).expect("label"),
    })
    .expect("schema");
    tx.commit("schema", &[], None).expect("commit");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(1), &NodeRecord::new([], BTreeMap::new()))
        .expect("put");
    tx.save().expect("stage");

    // SIMULATE the pre-split layout: move the workspace onto the shared
    // ref and plant a shared merge-head value too.
    let store = repo.store();
    let per_graph = "refs/worktree/acetone/g/workspace";
    let shared = "refs/worktree/acetone/workspace";
    let value = store
        .read_ref(per_graph)
        .expect("read")
        .expect("workspace present");
    store.write_ref(shared, None, &value).expect("plant shared");
    store.delete_ref(per_graph).expect("drop per-graph");
    store
        .write_ref("refs/worktree/acetone/merge-head", None, &value)
        .expect("plant shared merge-head");
    drop(repo);

    // Reopen (reads via the sole-graph fallback), then WRITE: the write
    // must migrate the value and delete both shared refs.
    let repo = Repository::open_graph(&project, "g").expect("reopen");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    assert!(
        snapshot.get_node(&node(1)).expect("get").is_some(),
        "the fallback still reads the staged node"
    );
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(2), &NodeRecord::new([], BTreeMap::new()))
        .expect("put");
    tx.save().expect("write");

    let store = repo.store();
    assert!(
        store.read_ref(shared).expect("read").is_none(),
        "the stale shared workspace ref is cleaned up"
    );
    assert!(
        store
            .read_ref("refs/worktree/acetone/merge-head")
            .expect("read")
            .is_none(),
        "the stale shared merge-head is cleaned up"
    );
    assert!(
        store.read_ref(per_graph).expect("read").is_some(),
        "the per-graph ref carries the workspace"
    );
    // Content preserved: both nodes read.
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    assert!(snapshot.get_node(&node(1)).expect("get").is_some());
    assert!(snapshot.get_node(&node(2)).expect("get").is_some());
}

/// The crash-window invariant the cleanup relies on (PR #287 review F1):
/// while BOTH workspace refs exist with DIFFERING values — the instant
/// between the CAS and the cleanup, or a crash there — the per-graph ref
/// wins every read, and the next write deletes the stale shared ref
/// without touching the per-graph value.
#[test]
fn per_graph_wins_while_a_stale_shared_ref_coexists() {
    let (project, _guard, _commit, _blob) = code_repo();
    let repo = Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init g");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::Label {
        name: "N".into(),
        def: LabelDef::new(vec!["id".into()], BTreeMap::new(), [], []).expect("label"),
    })
    .expect("schema");
    tx.commit("schema", &[], None).expect("commit");

    // A first state (node 1) — capture its workspace value as the STALE one.
    let per_graph = "refs/worktree/acetone/g/workspace";
    let shared = "refs/worktree/acetone/workspace";
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(1), &NodeRecord::new([], BTreeMap::new()))
        .expect("put");
    tx.save().expect("stage state 1");
    let stale_value = repo
        .store()
        .read_ref(per_graph)
        .expect("read")
        .expect("present");

    // Advance to a second state (node 2) on the per-graph ref, then plant
    // the OLD value on the shared name — both refs now exist, differing:
    // exactly the crash window.
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(2), &NodeRecord::new([], BTreeMap::new()))
        .expect("put");
    tx.save().expect("stage state 2");
    let cas_value = repo
        .store()
        .read_ref(per_graph)
        .expect("read")
        .expect("present");
    assert_ne!(stale_value, cas_value, "the two states differ");
    repo.store()
        .write_ref(shared, None, &stale_value)
        .expect("plant stale shared");
    drop(repo);

    // Reads take the per-graph value: node 2 visible, from a fresh handle.
    let repo = Repository::open_graph(&project, "g").expect("fresh open");
    let snap = repo.workspace_snapshot().expect("snapshot");
    assert!(
        snap.get_node(&node(2)).expect("get").is_some(),
        "the per-graph ref wins while the stale shared ref coexists"
    );

    // The next write (the crash-resume path) deletes the stale shared ref
    // and the per-graph ref carries the new write — never the stale value.
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(3), &NodeRecord::new([], BTreeMap::new()))
        .expect("put");
    tx.save().expect("resume write");
    assert!(
        repo.store().read_ref(shared).expect("read").is_none(),
        "the crash-resume write cleans the stale shared ref"
    );
    let snap = repo.workspace_snapshot().expect("snapshot");
    for k in [1, 2, 3] {
        assert!(
            snap.get_node(&node(k)).expect("get").is_some(),
            "node {k} present — the per-graph lineage was never clobbered"
        );
    }
}

/// A MULTI-graph repository's auto-detecting `check_path` scopes to the
/// UNION of the graph namespaces (acetone-j6ui.1) — every graph's refs
/// are verified, the user's code branches are excluded by construction —
/// with a POSITIVE assertion (planted damage IS flagged) so a
/// walk-nothing regression cannot pass vacuously.
#[test]
fn multi_graph_check_path_walks_the_union_not_the_users_branches() {
    let (project, _dir, code_commit, _code_blob) = code_repo();
    for graph in ["g", "h"] {
        let repo = Repository::init_co_tenant(&project, graph, InitOptions::default())
            .expect("init_co_tenant");
        seed_graph(&repo, 3);
    }

    // Plant damage in g's namespace: a branch tip that is a PLAIN GIT
    // commit (no acetone manifest in its tree) — inside a graph namespace
    // that is genuine damage the tip walk must flag.
    let out = Command::new("git")
        .arg("-C")
        .arg(&project)
        .args(["update-ref", "refs/heads/acetone/g/broken", &code_commit])
        .status()
        .expect("git update-ref");
    assert!(out.success());
    // Advance the user's main past the planted commit, so the two plain
    // git tips are DISTINCT — otherwise the tip walk's commit-id dedup
    // masks whether the user's branch was walked at all.
    std::fs::write(project.join("more.txt"), "more").expect("write");
    git(&project, &["add", "more.txt"]);
    git(&project, &["commit", "-m", "code: more"]);
    // And plant distinct damage in h — which sorts LAST — so a
    // first-graph-only union cannot pass (PR #288 review F3).
    let h_damage = ref_value(&project, "refs/heads/main").expect("main tip");
    let out = Command::new("git")
        .arg("-C")
        .arg(&project)
        .args(["update-ref", "refs/heads/acetone/h/broken", &h_damage])
        .status()
        .expect("git update-ref");
    assert!(out.success());

    // The auto-detecting entry (no --graph) on a MULTI-graph repo.
    let report = acetone_graph::fsck::check_path(&project).expect("fsck runs");

    // POSITIVE: BOTH graphs' planted damage is flagged (no vacuous pass,
    // and no first-graph-only union — h sorts last).
    for graph in ["g", "h"] {
        assert!(
            report.findings.iter().any(|f| match &f.origin {
                acetone_graph::fsck::Origin::Commit { reference, .. } =>
                    reference.contains(&format!("acetone/{graph}/")),
                _ => false,
            }),
            "the union scope must flag {graph}'s planted damage: {:?}",
            report.findings
        );
    }
    // … and NO finding walks the user's code branches: every commit-origin
    // finding names an acetone namespace.
    assert!(
        report.findings.iter().all(|f| match &f.origin {
            acetone_graph::fsck::Origin::Commit { reference, .. } =>
                reference.contains("refs/heads/acetone/")
                    || reference.contains("refs/tags/acetone/"),
            _ => true,
        }),
        "the union scope must exclude the user's branches: {:?}",
        report.findings
    );

    // Scoping away still works: h's view is clean of g's damage.
    let scoped = acetone_graph::fsck::check_path_graph(&project, Some("h")).expect("scoped");
    assert!(
        scoped.findings.iter().all(|f| match &f.origin {
            acetone_graph::fsck::Origin::Commit { reference, .. } =>
                !reference.contains("acetone/g/"),
            _ => true,
        }),
        "--graph h must not report g's damage: {:?}",
        scoped.findings
    );
}

/// The refs that graphs share are walked once for each graph. Their faults are
/// counted once, and each graph's own are counted too, past the limit on how
/// many are listed.
#[test]
fn faults_in_shared_refs_are_counted_once_beyond_the_limit() {
    use acetone_graph::fsck::check_path;

    let (project, _dir, _commit, _blob) = code_repo();
    for graph in ["g", "h"] {
        let repo = Repository::init_co_tenant(&project, graph, InitOptions::default())
            .expect("init_co_tenant");
        seed_graph(&repo, 3);
    }
    // A tree of the project's, which holds no manifest.
    let tree = git(&project, &["rev-parse", "refs/heads/main^{tree}"]);
    let point = |name: &str| git(&project, &["update-ref", name, tree.trim()]);
    let before = check_path(&project).expect("fsck");
    assert_eq!(before.error_count(), 0, "{:?}", before.findings);
    for n in 0..25 {
        point(&format!("refs/acetone/workspaces/w{n:02}"));
    }
    assert_eq!(check_path(&project).expect("fsck").error_count(), 25);
    for (own, total) in [("h", 26), ("g", 27)] {
        point(&format!("refs/worktree/acetone/{own}/workspace"));
        let report = check_path(&project).expect("fsck");
        assert_eq!(report.error_count(), total, "{:?}", report.findings);
        // Twenty named, and one line for the rest.
        assert_eq!(report.errors().count(), 21);
    }
}

/// An invalid graph marker must not abort the union diagnostic (PR #288
/// review F1 — the acetone-zhp discipline): the valid graphs are still
/// checked and the unverifiable namespace is NAMED as a finding.
#[test]
fn an_invalid_marker_does_not_abort_the_union_fsck() {
    let (project, _dir, code_commit, _blob) = code_repo();
    for graph in ["g", "h"] {
        let repo = Repository::init_co_tenant(&project, graph, InitOptions::default())
            .expect("init_co_tenant");
        seed_graph(&repo, 3);
    }
    // Real damage in g, and a hand-crafted INVALID marker (a legal git
    // ref whose stripped graph name "x/y" fails validation).
    let out = Command::new("git")
        .arg("-C")
        .arg(&project)
        .args(["update-ref", "refs/heads/acetone/g/broken", &code_commit])
        .status()
        .expect("git update-ref");
    assert!(out.success());
    let out = Command::new("git")
        .arg("-C")
        .arg(&project)
        .args(["update-ref", "refs/acetone/graphs/x/y", &code_commit])
        .status()
        .expect("git update-ref");
    assert!(out.success());

    let report = acetone_graph::fsck::check_path(&project)
        .expect("the diagnostic must RUN despite the invalid marker");
    assert!(
        report.findings.iter().any(|f| match &f.origin {
            acetone_graph::fsck::Origin::Commit { reference, .. } =>
                reference.contains("acetone/g/"),
            _ => false,
        }),
        "the valid graphs are still checked: {:?}",
        report.findings
    );
    assert!(
        report.findings.iter().any(|f| match &f.origin {
            acetone_graph::fsck::Origin::Ref { reference } =>
                reference.contains("x/y")
                    && matches!(f.kind, acetone_graph::fsck::FindingKind::Unverified),
            _ => false,
        }),
        "the unverifiable marker is named, not silently skipped: {:?}",
        report.findings
    );
}

/// acetone-rrbj.7: every worktree of a co-tenant graph shares its `HEAD`, so
/// another can check out the very branch this one is merging. The merge is
/// unfinished all the same, however it was settled.
#[test]
fn a_merge_survives_another_worktrees_checkout() {
    use acetone_graph::GraphError;
    use acetone_graph::repo::ResolveSide;
    let put = |repo: &Repository, id: i64, v: i64| {
        let mut tx = repo.begin_write().expect("begin");
        let props = BTreeMap::from([("v".to_owned(), Value::Int(v))]);
        tx.put_node(&node(id), &NodeRecord::new([], props))
            .expect("put");
        tx.commit("put", &[], None).expect("commit")
    };
    // With a node that only `main` has, a merge settled for `other` differs
    // from both sides. Without it, it equals `other`.
    for (side, own_node) in [
        (ResolveSide::Theirs, true),
        (ResolveSide::Theirs, false),
        (ResolveSide::Ours, true),
    ] {
        let case = format!("{side:?}, {own_node}");
        let (project, dir, _c, _b) = code_repo();
        let a = Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init");
        seed_graph(&a, 1);
        a.create_branch("other", None).expect("branch");
        a.checkout_branch("other").expect("checkout");
        let theirs = put(&a, 0, 1);
        a.checkout_branch("main").expect("checkout");
        let mut ours = put(&a, 0, 2);
        if own_node {
            ours = put(&a, 7, 7);
        }
        let second = dir.path().join("second");
        let second = second.to_str().expect("path");
        git(&project, &["worktree", "add", "-q", "--detach", second]);
        let b = Repository::open_graph(Path::new(second), "g").expect("open");

        a.merge("other", "merge").expect("merge");
        a.resolve_all(side).expect("resolve");
        b.checkout_branch("other")
            .expect("the other worktree moves");
        for (what, result) in [
            ("checkout", a.checkout_branch("main")),
            ("merge", a.merge("main", "m").map(|_| ())),
        ] {
            assert!(
                matches!(result, Err(GraphError::MergeInProgress)),
                "{case}, {what}: {result:?}"
            );
        }
        assert_eq!(a.merge_head().expect("head"), Some(theirs), "{case}");

        // Back on `main`, the merge completes as one.
        b.checkout_branch("main").expect("back");
        let tx = a.begin_write().expect("begin");
        let merged = tx.commit("merged", &[], None).expect("commit");
        let commit = acetone_store::CommitStore::read_commit(a.store(), &merged);
        let commit = commit.expect("read").expect("a commit");
        assert_eq!(commit.parents, [ours, theirs], "{case}");
    }
}

/// Nor is a merge finished here when another worktree commits the same merge
/// settled the other way.
#[test]
fn a_merge_committed_elsewhere_with_another_outcome_is_still_in_progress() {
    use acetone_graph::GraphError;
    use acetone_graph::repo::ResolveSide;
    let (project, dir, _c, _b) = code_repo();
    let a = Repository::init_co_tenant(&project, "g", InitOptions::default()).expect("init");
    seed_graph(&a, 1);
    let set = |v: i64| {
        let mut tx = a.begin_write().expect("begin");
        let props = BTreeMap::from([("v".to_owned(), Value::Int(v))]);
        tx.put_node(&node(0), &NodeRecord::new([], props))
            .expect("put");
        tx.commit("set", &[], None).expect("commit")
    };
    a.create_branch("other", None).expect("branch");
    a.checkout_branch("other").expect("checkout");
    set(1);
    a.checkout_branch("main").expect("checkout");
    set(2);
    let second = dir.path().join("second");
    let second = second.to_str().expect("path");
    git(&project, &["worktree", "add", "-q", "--detach", second]);
    let b = Repository::open_graph(Path::new(second), "g").expect("open");
    for (repo, side) in [(&a, ResolveSide::Theirs), (&b, ResolveSide::Ours)] {
        repo.merge("other", "merge").expect("merge");
        repo.resolve_all(side).expect("resolve");
    }
    let tx = b.begin_write().expect("begin");
    tx.commit("merged", &[], None).expect("commit");
    let refused = a.checkout_branch("other");
    assert!(
        matches!(refused, Err(GraphError::MergeInProgress)),
        "{refused:?}"
    );
}
