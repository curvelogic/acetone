//! Messages that say what is wrong, once, and hide nothing.

use std::path::Path;
use std::process::Command;

use crate::common::{acetone, conflicted_merge, init, stderr, stdout};

fn refused(repo: &Path, args: &[&str]) -> String {
    let out = acetone(repo, args);
    assert!(!out.status.success(), "{args:?} passed: {}", stdout(&out));
    stderr(&out)
}

/// acetone-6g5.8: nothing is wrong with the branch that is checked out.
#[test]
fn a_repository_with_no_commit_says_so() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    let source = dir.path().join("n.csv");
    std::fs::write(&source, "id\n1\n").expect("write");
    let source = source.to_str().expect("path");
    for args in [
        &["branch", "side"][..],
        &["tag", "v1"],
        &[
            "import", "-f", "csv", source, "--label", "N", "--branch", "side",
        ],
    ] {
        let message = refused(&repo, args);
        assert!(
            message.contains("nothing is committed yet"),
            "{args:?}: {message}"
        );
    }
    assert!(!stdout(&acetone(&repo, &["branch"])).contains("side"));
}

/// acetone-7bn.20: a path that is no repository is named once.
#[test]
fn a_path_that_cannot_be_opened_is_named_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("empty")).expect("directory");
    std::fs::write(dir.path().join("file"), "").expect("file");
    for (name, why) in [
        ("empty", "no acetone repository at"),
        ("file", "not a directory"),
        ("absent", "No such file or directory"),
    ] {
        let path = dir.path().join(name);
        for args in [
            &["status"][..],
            &["fsck"],
            &["--graph", "g", "status"],
            &["graph", "list"],
            &["attach"],
            &["serve", "--stdio"],
        ] {
            let message = refused(&path, args);
            assert!(message.contains(why), "{args:?}: {message}");
            let times = message.matches(path.to_str().expect("path")).count();
            assert_eq!(times, 1, "{args:?}: {message}");
        }
    }
}

/// acetone-becn: a branch name with an invisible character is not taken for
/// the one without it.
#[test]
fn fsck_shows_an_invisible_character_in_a_ref_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out).trim().to_owned()
    };
    let tree = git(&["hash-object", "-t", "tree", "-w", "/dev/null"]);
    let commit = git(&["commit-tree", &tree, "-m", "no graph"]);
    git(&["update-ref", "refs/heads/to\u{200b}pic", &commit]);
    git(&[
        "symbolic-ref",
        "refs/heads/sp\u{200b}are",
        "refs/heads/go\u{200b}ne",
    ]);
    // A tag object that cannot be read.
    let source = dir.path().join("tag");
    std::fs::write(&source, "no tag").expect("write");
    let tag = git(&[
        "hash-object",
        "--literally",
        "-t",
        "tag",
        "-w",
        source.to_str().expect("path"),
    ]);
    // Not with `git update-ref`, which refuses such an object.
    let tags = Path::new(&git(&["rev-parse", "--absolute-git-dir"])).join("refs/tags");
    std::fs::create_dir_all(&tags).expect("directory");
    std::fs::write(tags.join("v\u{200b}1"), format!("{tag}\n")).expect("ref");
    let out = stdout(&acetone(&repo, &["fsck"]));
    assert!(out.contains("refs/heads/to\\u{200b}pic"), "{out}");
    assert!(out.contains("-> \"refs/heads/go\\u{200b}ne\""), "{out}");
    assert!(out.contains("could not be peeled"), "{out}");
    assert!(!out.contains('\u{200b}'), "{out:?}");
}

/// acetone-rrbj.7: `init` says what is in the way, and touches none of it.
#[test]
fn init_says_what_the_directory_holds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let make = |name: &str| {
        let path = dir.path().join(name);
        std::fs::create_dir(&path).expect("directory");
        path
    };
    let git = |path: &Path, args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .arg("-C")
            .arg(path)
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    };
    let files = make("files");
    std::fs::write(files.join("notes.txt"), "x").expect("write");
    let code = make("code");
    git(&code, &["init", "-q"]);
    git(&code, &["commit", "-q", "--allow-empty", "-m", "code"]);
    let graph = make("graph");
    init(&graph);
    let shared = make("shared");
    git(&shared, &["init", "-q"]);
    crate::common::ok(&acetone(&shared, &["init", "--co-tenant", "g"]));

    for (path, says, co_tenant) in [
        (&files, "the directory is not empty", false),
        (&code, "it already holds a git repository", true),
        (&graph, "it already holds an acetone graph", false),
        (&shared, "it already holds an acetone graph", false),
    ] {
        let entries = || std::fs::read_dir(path).expect("read").count();
        let before = entries();
        let message = refused(path, &["init"]);
        assert!(message.contains(says), "{path:?}: {message}");
        assert_eq!(message.contains("--co-tenant"), co_tenant, "{message}");
        assert!(!message.contains("backend"), "{message}");
        assert_eq!(entries(), before);
    }
}

/// acetone-rrbj.7: nothing is corrupt when a message is left empty.
#[test]
fn an_empty_commit_message_is_called_empty() {
    let dir = tempfile::tempdir().expect("tempdir");
    init(dir.path());
    let message = refused(dir.path(), &["commit", "-m", " "]);
    assert_eq!(
        message,
        "error: committing workspace: the commit message is empty\n"
    );
}

/// acetone-rrbj.7: a standalone repository holds no graph with a name.
#[test]
fn fsck_refuses_a_graph_that_is_not_there() {
    let dir = tempfile::tempdir().expect("tempdir");
    init(dir.path());
    let message = refused(dir.path(), &["--graph", "none", "fsck"]);
    assert!(
        message.contains("no acetone graph named \"none\""),
        "{message}"
    );
}

/// acetone-rrbj.7: a merge in progress is not called uncommitted changes, even
/// when it is settled and changes nothing.
#[test]
fn an_import_does_not_start_over_a_merge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    let source = dir.path().join("n.csv");
    std::fs::write(&source, "id\n7\n").expect("write");
    let source = source.to_str().expect("path");
    conflicted_merge(
        &repo,
        &[&["declare-label", "N", "--key", "id", "--type", "id:int"]],
        &[&["put-node", "N", "1", "--prop", "v=1"]],
        &[&["put-node", "N", "1", "--prop", "v=2"]],
    );
    let import = ["import", "-f", "csv", source, "--label", "N"];
    let message = refused(&repo, &import);
    assert!(message.contains("a merge is in progress"), "{message}");
    crate::common::ok(&acetone(&repo, &["resolve", "--all-ours"]));
    let message = refused(&repo, &import);
    assert!(message.contains("a merge is in progress"), "{message}");
    crate::common::ok(&acetone(&repo, &["commit", "-m", "merged"]));
    crate::common::ok(&acetone(&repo, &import));
}

/// acetone-rrbj.7: `branch -d` needs `--force` to leave a commit behind.
#[test]
fn an_unmerged_branch_goes_only_by_force() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    init(repo);
    for args in [
        &["declare-label", "N", "--key", "id", "--type", "id:int"][..],
        &["commit", "-m", "base"],
        &["branch", "side"],
        &["checkout", "side"],
        &["put-node", "N", "1"],
        &["commit", "-m", "side"],
        &["checkout", "main"],
    ] {
        crate::common::ok(&acetone(repo, args));
    }
    let message = refused(repo, &["branch", "-d", "side"]);
    assert!(message.contains("--force"), "{message}");
    let out = acetone(repo, &["branch", "-d", "side", "--json"]);
    let document: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
    assert_eq!(document["error"]["kind"], "branch-not-merged");
    crate::common::ok(&acetone(repo, &["branch", "-d", "side", "--force"]));
    assert_eq!(stdout(&acetone(repo, &["branch"])), "* main\n");
    let out = acetone(repo, &["branch", "new", "--force"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
}

/// acetone-smvq.4: `resolve` has no form for one key, so it names what does.
#[test]
fn resolve_without_a_side_says_how_to_settle_one_conflict() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    let message = refused(&repo, &["resolve"]);
    assert!(
        message.contains("--all-ours or --all-theirs (to settle one conflict, write the value"),
        "{message}"
    );
}
