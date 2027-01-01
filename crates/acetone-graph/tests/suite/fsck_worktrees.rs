//! `fsck` checks the workspace of every worktree, whichever one it runs in, and
//! that each knows the commit it started from (ADR-0143).

use crate::common::git;
use acetone_graph::GraphError;
use acetone_graph::fsck::{self, FindingKind, FsckReport, Origin, Severity};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;
use acetone_store::{ChunkStore, Hash, RefStore, WorkspaceAnchors, WorkspaceStart};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const WORKSPACE: &str = "refs/worktree/acetone/workspace";

struct Fixture {
    dir: tempfile::TempDir,
    /// The repository's git directory.
    git_dir: PathBuf,
    main: PathBuf,
    linked: PathBuf,
    workspace: String,
}

/// A graph with one commit, checked out in the main worktree and detached at
/// its tip in a linked one, `wt`. With `graph`, beside code.
fn fixture(graph: Option<&str>) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = dir.path().join("main");
    let (repo, workspace) = match graph {
        None => (
            Repository::init(&main, InitOptions::default()).expect("init"),
            WORKSPACE.to_owned(),
        ),
        Some(name) => {
            git(dir.path(), &["init", "-q", "main"]);
            git(&main, &["commit", "-q", "--allow-empty", "-m", "code"]);
            let repo = Repository::init_co_tenant(&main, name, InitOptions::default());
            let workspace = format!("refs/worktree/acetone/{name}/workspace");
            (repo.expect("init"), workspace)
        }
    };
    put(&repo, 1);
    commit(&repo, "one");
    let linked = dir.path().join("wt");
    git(&main, &["worktree", "add", "-q", "--detach", "../wt"]);
    Fixture {
        git_dir: repo.store().common_dir().to_owned(),
        dir,
        main,
        linked,
        workspace,
    }
}

fn put(repo: &Repository, id: i64) {
    let mut tx = repo.begin_write().expect("begin");
    let key = NodeKey::new("N", vec![Value::Int(id)]).expect("key");
    tx.put_node(&key, &NodeRecord::new([], BTreeMap::new()))
        .expect("put");
    tx.save().expect("save");
}

fn commit(repo: &Repository, message: &str) -> Hash {
    let tx = repo.begin_write().expect("begin");
    tx.commit(message, &[], None).expect("commit")
}

fn open(path: &Path) -> Repository {
    Repository::open(path).expect("open")
}

/// Change the workspace of the worktree at `path`, and give the root of its
/// nodes, which nothing else holds.
fn change(path: &Path, id: i64) -> Hash {
    let repo = open(path);
    put(&repo, id);
    repo.workspace_manifest().expect("manifest").nodes.hash
}

/// The blob that records what the workspace of the worktree at `path` started
/// from.
fn base_blob(path: &Path, workspace: &str) -> Hash {
    let out = std::process::Command::new("git")
        .args(["rev-parse", &format!("{workspace}:.acetone/base")])
        .current_dir(path)
        .output()
        .expect("git");
    assert!(out.status.success(), "{out:?}");
    Hash::from_hex(String::from_utf8(out.stdout).expect("text").trim()).expect("hash")
}

fn check(path: &Path) -> FsckReport {
    fsck::check_path(path).expect("fsck")
}

/// The severity, kind and place of each finding.
fn found(report: &FsckReport) -> Vec<(Severity, FindingKind, String)> {
    let place = |origin: &Origin| match origin {
        Origin::Workspace { reference } | Origin::Ref { reference } => reference.clone(),
        Origin::Commit { reference, .. } => reference.clone(),
        Origin::File { path } => path.display().to_string(),
    };
    let row = |f: &fsck::Finding| (f.severity, f.kind.clone(), place(&f.origin));
    report.findings.iter().map(row).collect()
}

/// The places where an error of `kind` was found, which must be all the errors.
fn errors(report: &FsckReport, kind: FindingKind) -> Vec<String> {
    let mut places = Vec::new();
    for (severity, k, place) in found(report) {
        if severity == Severity::Error {
            assert_eq!(k, kind, "{report:?}");
            places.push(place);
        }
    }
    places
}

impl Fixture {
    fn loose(&self, hash: &Hash) -> PathBuf {
        let hex = hash.to_hex();
        self.git_dir.join("objects").join(&hex[..2]).join(&hex[2..])
    }

    fn lose(&self, hash: &Hash) {
        std::fs::remove_file(self.loose(hash)).expect("a loose object");
    }

    fn anchor(&self) -> String {
        match self.workspace.split('/').nth(4) {
            Some(_) => {
                let graph = self.workspace.split('/').nth(3).expect("graph");
                format!("refs/acetone/worktree-graph-anchors/wt/{graph}")
            }
            None => "refs/acetone/worktree-anchors/wt".to_owned(),
        }
    }
}

#[test]
fn every_worktrees_changes_are_checked_from_any_other() {
    for graph in [None, Some("kg")] {
        let f = fixture(graph);
        git(&f.main, &["worktree", "add", "-q", "--detach", "../third"]);
        let third = f.dir.path().join("third");
        let everywhere = [&f.main, &f.linked, &third];
        let lost = change(&f.main, 2);
        for path in everywhere {
            assert!(check(path).is_clean(), "{path:?}: {:?}", check(path));
        }
        f.lose(&lost);
        let main_ref = format!("main-worktree/{}", f.workspace);
        let missing = |path: &Path| errors(&check(path), FindingKind::MissingChunk);
        assert_eq!(missing(&f.main), [f.workspace.as_str()]);
        assert_eq!(missing(&f.linked), [main_ref.as_str()]);
        assert_eq!(missing(&third), [main_ref.as_str()]);

        // The same of a linked one, once each, by the anchor that keeps it.
        let f = fixture(graph);
        git(&f.main, &["worktree", "add", "-q", "--detach", "../third"]);
        let third = f.dir.path().join("third");
        f.lose(&change(&f.linked, 3));
        assert_eq!(missing(&f.main), [f.anchor()]);
        assert_eq!(missing(&third), [f.anchor()]);
        // And without the anchor, or with one left behind by a later save.
        git(&f.main, &["update-ref", "-d", &f.anchor()]);
        let linked_ref = format!("worktrees/wt/{}", f.workspace);
        assert_eq!(missing(&f.main), [linked_ref.as_str()]);
        let sound = open(&f.main).store().read_ref(&f.workspace);
        let sound = sound.expect("read").expect("workspace").to_hex();
        git(&f.main, &["update-ref", &f.anchor(), &sound]);
        assert_eq!(missing(&third), [linked_ref.as_str()]);
        // Its own anchor is checked where it differs from its workspace.
        let lost = open(&f.linked).store().read_ref(&f.workspace);
        let lost = lost.expect("read").expect("workspace").to_hex();
        git(&f.main, &["update-ref", &f.anchor(), &lost]);
        git(&f.linked, &["update-ref", &f.workspace, &sound]);
        assert_eq!(missing(&f.linked), [f.anchor()]);
        // Another worktree's anchor does not stand for it.
        change(&third, 5);
        change(&f.main, 4);
        commit(&open(&f.main), "two");
        let kept = open(&third).store().read_ref(&f.workspace);
        let kept = kept.expect("read").expect("workspace").to_hex();
        let third_anchor = f.anchor().replace("/wt", "/third");
        git(&f.main, &["update-ref", "-d", &f.anchor()]);
        git(&f.linked, &["update-ref", &f.workspace, &kept]);
        f.lose(&base_blob(&third, &f.workspace));
        let bases = errors(&check(&f.main), FindingKind::WorkspaceBase);
        assert_eq!(bases, [linked_ref, third_anchor]);
    }
}

#[test]
fn a_co_tenant_workspace_under_the_old_shared_name_is_checked_too() {
    let f = fixture(Some("kg"));
    let lost = change(&f.main, 2);
    let target = open(&f.main).store().read_ref(&f.workspace);
    let target = target.expect("read").expect("workspace").to_hex();
    git(&f.main, &["update-ref", WORKSPACE, &target]);
    git(&f.main, &["update-ref", "-d", &f.workspace]);
    f.lose(&lost);
    let places = errors(&check(&f.linked), FindingKind::MissingChunk);
    assert_eq!(places, [format!("main-worktree/{WORKSPACE}")]);
}

#[test]
fn the_only_workspace_may_be_another_worktrees() {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = dir.path().join("main");
    let repo = Repository::init(&main, InitOptions::default()).expect("init");
    git(
        &main,
        &["worktree", "add", "-q", "--orphan", "-b", "side", "../wt"],
    );
    let wt = dir.path().join("wt");
    assert!(check(&wt).is_clean(), "{:?}", check(&wt));
    // With no workspace anywhere there is no graph to check.
    git(&main, &["update-ref", "-d", WORKSPACE]);
    drop(repo);
    assert!(matches!(
        fsck::check_path(&wt),
        Err(GraphError::NoWorkspace { .. })
    ));

    // Nothing but the workspace may be left of a named graph.
    let f = fixture(Some("kg"));
    for name in ["refs/acetone/graphs/kg", "refs/heads/acetone/kg/main"] {
        git(&f.main, &["update-ref", "-d", name]);
    }
    git(&f.main, &["symbolic-ref", "-d", "refs/acetone/kg/HEAD"]);
    let named = |name| fsck::check_path_graph(&f.linked, Some(name));
    assert!(named("kg").expect("fsck").is_clean());
    assert!(matches!(named("gk"), Err(GraphError::NoSuchGraph { .. })));
}

#[test]
fn a_worktree_that_cannot_be_read_is_named() {
    // Its workspace ref.
    let f = fixture(None);
    let lost = change(&f.main, 2);
    let target = open(&f.main).store().read_ref(WORKSPACE);
    let target = target.expect("read").expect("workspace").to_hex();
    let workspace = f.git_dir.join(WORKSPACE);
    std::fs::write(&workspace, "garbage").expect("write");
    let main_ref = format!("main-worktree/{WORKSPACE}");
    let report = check(&f.linked);
    assert_eq!(
        errors(&report, FindingKind::Unverified),
        [main_ref.as_str()]
    );
    // So in the worktree itself, and the rest is still checked.
    let here = fixture(None);
    change(&here.main, 2);
    here.lose(&change(&here.linked, 3));
    std::fs::write(here.git_dir.join(WORKSPACE), "garbage").expect("write");
    let error = |kind, place| (Severity::Error, kind, place);
    let rows = found(&check(&here.main));
    assert!(rows.contains(&error(FindingKind::Unverified, WORKSPACE.to_owned())));
    assert!(rows.contains(&error(FindingKind::MissingChunk, here.anchor())));
    // A symbolic one is an error, and is followed where it leads somewhere.
    std::fs::write(&workspace, "ref: refs/acetone/elsewhere\n").expect("write");
    let symbolic = error(FindingKind::Unverified, main_ref.clone());
    assert_eq!(found(&check(&f.linked)), std::slice::from_ref(&symbolic));
    git(&f.main, &["update-ref", "refs/acetone/elsewhere", &target]);
    assert_eq!(found(&check(&f.linked)), std::slice::from_ref(&symbolic));
    f.lose(&lost);
    let missing = error(FindingKind::MissingChunk, main_ref.clone());
    assert_eq!(found(&check(&f.linked))[..2], [symbolic, missing]);

    // Its HEAD, or all of it.
    for damage in [Some("garbage"), None] {
        let f = fixture(None);
        let head = f.git_dir.join("worktrees/wt/HEAD");
        match damage {
            Some(text) => std::fs::write(&head, text).expect("write"),
            None => std::fs::remove_file(&head).expect("remove"),
        }
        let places = errors(&check(&f.main), FindingKind::Unverified);
        assert_eq!(places.len(), 1, "{damage:?}: {places:?}");
        assert!(places[0].starts_with("worktrees/wt/"), "{places:?}");
    }
    // With no HEAD, git does not take the main one for a repository at all.
    let f = fixture(None);
    std::fs::remove_file(f.git_dir.join("HEAD")).expect("remove");
    let places = errors(&check(&f.linked), FindingKind::Unverified);
    assert_eq!(places, [main_ref]);
}

#[test]
fn each_of_acetones_refs_that_cannot_be_read_is_named_once() {
    let garbage = |f: &Fixture, name: &str| {
        let file = f.git_dir.join(name);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("create");
        std::fs::write(file, "garbage").expect("write");
    };
    let unread = |path: &Path| errors(&check(path), FindingKind::Unverified);
    // No other check reads any of these.
    let shared = [
        "refs/acetone/graphs/kg",
        "refs/acetone/migrate-backups/1/heads/main",
        "refs/acetone/migrate-journal",
        "refs/acetone/workspaces/default",
        "refs/acetone/worktree-anchors/wt",
    ];
    let merge_head = "refs/worktree/acetone/merge-head";
    for name in shared.into_iter().chain([merge_head]) {
        let f = fixture(None);
        garbage(&f, name);
        assert_eq!(unread(&f.main), [name]);
    }
    let f = fixture(None);
    for name in shared.into_iter().chain([merge_head]) {
        garbage(&f, name);
    }
    let in_main = format!("main-worktree/{merge_head}");
    assert_eq!(unread(&f.main), [&shared[..], &[merge_head]].concat());
    assert_eq!(unread(&f.linked), [&shared[..], &[&in_main]].concat());

    // Beside code, for each graph its own.
    let f = fixture(Some("kg"));
    let merge_head = "refs/worktree/acetone/kg/merge-head";
    garbage(&f, merge_head);
    garbage(&f, "refs/acetone/other/migrate-journal");
    assert_eq!(unread(&f.main), [merge_head]);
    garbage(&f, "refs/acetone/kg/HEAD");
    assert_eq!(unread(&f.main), [merge_head, "refs/acetone/kg/HEAD"]);
    for name in [
        "refs/acetone/workspaces/default",
        "refs/acetone/worktree-anchors/wt",
        "refs/acetone/worktree-graph-anchors/wt/kg",
    ] {
        let f = fixture(Some("kg"));
        garbage(&f, name);
        assert_eq!(unread(&f.main), [name]);
    }
    // Without its marker the repository does not say that the graph is there.
    let f = fixture(Some("kg"));
    garbage(&f, "refs/acetone/graphs/kg");
    let first = found(&check(&f.main)).remove(0);
    let marker = "refs/acetone/graphs/kg".to_owned();
    assert_eq!(first, (Severity::Error, FindingKind::Unverified, marker));
}

/// The commands read each of these as a direct ref, and stop at a symbolic one
/// wherever it leads (acetone-smvq.17).
#[test]
fn each_of_acetones_refs_that_is_symbolic_is_named_once() {
    let symbolic = |path: &Path, name: &str, target: &str| {
        git(path, &["symbolic-ref", name, target]);
    };
    let unread = |path: &Path| errors(&check(path), FindingKind::Unverified);
    for graph in [None, Some("kg")] {
        let own = |name: &str| match graph {
            None => format!("refs/acetone/{name}"),
            Some(graph) => format!("refs/acetone/{graph}/{name}"),
        };
        let fixed = fixture(graph);
        let merge_head = fixed.workspace.replace("workspace", "merge-head");
        let shared = [
            own("migrate-backups/1/heads/main"),
            own("migrate-journal"),
            "refs/acetone/workspaces/default".to_owned(),
            fixed.anchor(),
        ];
        // Somewhere sound, nowhere, and round in a ring.
        for target in ["refs/keep/sound", "refs/keep/absent", "refs/keep/ring"] {
            let make = || {
                let f = fixture(graph);
                let sound = open(&f.main).store().read_ref(&f.workspace);
                let sound = sound.expect("read").expect("workspace").to_hex();
                git(&f.main, &["update-ref", "refs/keep/sound", &sound]);
                symbolic(&f.main, "refs/keep/ring", "refs/keep/ring");
                f
            };
            for name in &shared {
                let f = make();
                symbolic(&f.main, name, target);
                assert_eq!(unread(&f.main), [name.as_str()], "{target}");
                assert_eq!(unread(&f.linked), [name.as_str()], "{target}");
            }
            for name in [&merge_head, &fixed.workspace] {
                let f = make();
                symbolic(&f.main, name, target);
                assert_eq!(unread(&f.main), [name.as_str()], "{target}");
                let there = format!("main-worktree/{name}");
                assert_eq!(unread(&f.linked), [there.as_str()], "{target}");
                let f = make();
                symbolic(&f.linked, name, target);
                assert_eq!(unread(&f.linked), [name.as_str()], "{target}");
                let there = format!("worktrees/wt/{name}");
                assert_eq!(unread(&f.main), [there.as_str()], "{target}");
            }
        }
    }

    // The refs from before each graph had its own, which are read where the
    // graph has none.
    for name in [WORKSPACE, "refs/worktree/acetone/merge-head"] {
        let f = fixture(Some("kg"));
        symbolic(&f.main, name, "refs/keep/absent");
        assert_eq!(unread(&f.main), [name]);
    }
    // A graph's HEAD is symbolic, and so may a branch or a tag be.
    let f = fixture(Some("kg"));
    let head = "refs/acetone/kg/HEAD";
    git(&f.main, &["symbolic-ref", head]);
    let main = "refs/heads/acetone/kg/main";
    symbolic(&f.main, "refs/heads/acetone/kg/alias", main);
    assert!(check(&f.main).is_clean(), "{:?}", check(&f.main));
    // So it is where the graph has lost its marker, or is not the one checked.
    let f = fixture(None);
    symbolic(&f.main, head, "refs/heads/main");
    assert!(check(&f.main).is_clean(), "{:?}", check(&f.main));
    // The anchor of a worktree called `HEAD` is no graph's HEAD.
    let anchor = "refs/acetone/worktree-anchors/HEAD";
    symbolic(&f.main, anchor, "refs/keep/absent");
    assert_eq!(unread(&f.main), [anchor]);
    // And another graph's refs are left to that graph.
    let f = fixture(Some("kg"));
    Repository::init_co_tenant(&f.main, "other", InitOptions::default()).expect("init");
    let theirs = "refs/worktree/acetone/other/merge-head";
    symbolic(&f.main, theirs, "refs/keep/absent");
    let of = |graph| fsck::check_path_graph(&f.main, Some(graph)).expect("fsck");
    assert!(of("kg").is_clean(), "{:?}", of("kg"));
    assert_eq!(errors(&of("other"), FindingKind::Unverified), [theirs]);
}

#[test]
fn a_graphs_unreadable_refs_are_left_to_that_graph() {
    let f = fixture(Some("kg"));
    Repository::init_co_tenant(&f.main, "other", InitOptions::default()).expect("init");
    let garbage = |name: &str| {
        let file = f.git_dir.join(name);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("create");
        std::fs::write(file, "garbage").expect("write");
    };
    let of = |graph| {
        let report = fsck::check_path_graph(&f.main, graph).expect("fsck");
        let mut places = errors(&report, FindingKind::Unverified);
        places.sort();
        places
    };
    let others = [
        "refs/worktree/acetone/other/merge-head",
        "refs/worktree/acetone/other/workspace",
    ];
    others.iter().for_each(|name| garbage(name));
    assert_eq!(of(Some("kg")), [""; 0]);
    assert_eq!(of(Some("other")), others);
    assert_eq!(of(None), others);
    // Any graph may read these.
    let shared = [
        "refs/acetone/worktree-anchors/wt",
        "refs/worktree/acetone/merge-head",
    ];
    shared.iter().for_each(|name| garbage(name));
    assert_eq!(of(Some("kg")), shared);
    assert_eq!(of(None), [shared[0], shared[1], others[0], others[1]]);
}

#[test]
fn an_unreadable_ref_of_acetones_beside_code_alone_is_named() {
    for name in ["refs/acetone/graphs/x", "refs/worktree/acetone/merge-head"] {
        let dir = tempfile::tempdir().expect("tempdir");
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "code"]);
        let file = dir.path().join(".git").join(name);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("create");
        std::fs::write(file, "garbage").expect("write");
        let first = found(&check(dir.path())).remove(0);
        let expected = (Severity::Error, FindingKind::Unverified, name.to_owned());
        assert_eq!(first, expected);
    }
}

#[test]
fn another_worktrees_detached_head_is_checked() {
    let f = fixture(None);
    // A commit that only the linked worktree's HEAD leads to.
    let repo = open(&f.main);
    let one = repo.head_commit().expect("head").expect("commit").to_hex();
    put(&repo, 2);
    let lost = repo.workspace_manifest().expect("manifest").nodes.hash;
    let two = commit(&repo, "two").to_hex();
    git(&f.linked, &["update-ref", "--no-deref", "HEAD", &two]);
    git(&f.main, &["update-ref", "refs/heads/main", &one]);
    git(&f.main, &["update-ref", "-d", WORKSPACE]);
    assert!(check(&f.main).is_clean());
    f.lose(&lost);
    let places = errors(&check(&f.main), FindingKind::MissingChunk);
    assert_eq!(places, ["worktrees/wt/HEAD"]);
    // The same with no branch, so that it leads to the only commit of all.
    git(&f.linked, &["update-ref", "--no-deref", "HEAD", &one]);
    git(&f.main, &["update-ref", "-d", "refs/heads/main"]);
    assert!(check(&f.main).is_clean());

    // Code beside a graph is nobody's damage.
    assert!(check(&fixture(Some("kg")).main).is_clean());
}

#[test]
fn a_workspace_that_lost_its_base_is_an_error() {
    for graph in [None, Some("kg")] {
        for damage in ["missing", "cut short", "another object"] {
            let f = fixture(graph);
            change(&f.main, 2);
            let blob = base_blob(&f.main, &f.workspace);
            let sound = std::fs::read(f.loose(&blob)).expect("read");
            f.lose(&blob);
            match damage {
                "cut short" => std::fs::write(f.loose(&blob), &sound[..9]).expect("write"),
                "another object" => {
                    let other = open(&f.main).store().put(b"unborn").expect("put");
                    std::fs::copy(f.loose(&other), f.loose(&blob)).expect("copy");
                }
                _ => {}
            }
            let kind = || FindingKind::WorkspaceBase;
            assert_eq!(errors(&check(&f.main), kind()), [f.workspace.as_str()]);
            let main_ref = format!("main-worktree/{}", f.workspace);
            let report = check(&f.linked);
            assert_eq!(errors(&report, kind()), [main_ref], "{damage}");
            // In a linked one, once, though its anchor holds the same tree.
            // The main one moves on first, or both would record one commit.
            let wt = fixture(graph);
            change(&wt.linked, 2);
            change(&wt.main, 3);
            commit(&open(&wt.main), "two");
            wt.lose(&base_blob(&wt.linked, &wt.workspace));
            assert_eq!(errors(&check(&wt.linked), kind()), [wt.workspace.as_str()]);
            assert_eq!(errors(&check(&wt.main), kind()), [wt.anchor()]);
            // Two workspaces that hold one tree are both named.
            let same = fixture(graph);
            let tree = open(&same.main).store().read_ref(&same.workspace);
            let tree = tree.expect("read").expect("workspace").to_hex();
            change(&same.linked, 2);
            git(&same.linked, &["update-ref", &same.workspace, &tree]);
            git(&same.linked, &["update-ref", &same.anchor(), &tree]);
            same.lose(&base_blob(&same.main, &same.workspace));
            let both = [same.workspace.clone(), same.anchor()];
            assert_eq!(errors(&check(&same.main), kind()), both);
            let both = [
                same.workspace.clone(),
                format!("main-worktree/{}", same.workspace),
            ];
            assert_eq!(errors(&check(&same.linked), kind()), both);
            // The message names the blob, by which the manual mends it.
            let line = report.findings[0].to_string();
            let hex = blob.to_hex();
            let file = format!("{}/{}", &hex[..2], &hex[2..]);
            assert!(
                line.contains(&hex) || line.contains(&file),
                "{damage}: {line}"
            );
        }
    }
}

#[test]
fn a_base_that_says_nothing_readable_is_an_error_and_an_old_workspace_is_not() {
    let f = fixture(None);
    let repo = open(&f.main);
    put(&repo, 2);
    let store = repo.store();
    let tree = store.read_ref(WORKSPACE).expect("read").expect("workspace");
    let manifest = repo.workspace_manifest().expect("manifest").encode();
    let anchors: Vec<Hash> = match store.workspace_anchors(&tree).expect("anchors") {
        WorkspaceAnchors::Anchored(set) => set.into_iter().collect(),
        other => panic!("unexpected {other:?}"),
    };
    // Written before the record existed.
    let old = store.write_workspace_tree(&manifest, &anchors);
    store
        .overwrite_ref(WORKSPACE, &old.expect("write"))
        .expect("ref");
    assert!(check(&f.main).is_clean());
    // Started from a commit that git has since deleted: a sound record.
    let gone = Hash::from_hex(&"ab".repeat(20)).expect("hash");
    let start = WorkspaceStart::Commit(gone);
    let orphan = store.write_workspace_tree_from(&manifest, &anchors, Some(&start));
    store
        .overwrite_ref(WORKSPACE, &orphan.expect("write"))
        .expect("ref");
    assert!(check(&f.main).is_clean());
    // Another tool's.
    let script = format!(
        "b=$(printf nonsense | git hash-object -w --stdin)
         a=$( (git ls-tree {tree}:.acetone | grep -v base; printf '100644 blob %s\\tbase\\n' $b) | git mktree)
         git update-ref {WORKSPACE} $(printf '040000 tree %s\\t.acetone\\n' $a | git mktree)"
    );
    let sh = std::process::Command::new("sh")
        .args(["-ec", &script])
        .current_dir(&f.main)
        .status();
    assert!(sh.expect("sh").success());
    let places = errors(&check(&f.main), FindingKind::WorkspaceBase);
    assert_eq!(places, [WORKSPACE]);
}
