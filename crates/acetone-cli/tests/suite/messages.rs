//! Messages that say what is wrong, once, and hide nothing.

use std::path::Path;
use std::process::Command;

use crate::common::{acetone, init, stderr, stdout};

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
