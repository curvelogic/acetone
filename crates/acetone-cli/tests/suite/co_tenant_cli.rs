//! End-to-end CLI tests for `acetone init --co-tenant <graph>` (acetone-xg6):
//! the graph is created inside an existing git repository, on its own ref
//! namespace, alongside the code — and is then usable through the shipped CLI.
//! Also covers the init preconditions (acetone-eo7 edge cases).

use std::path::Path;
use std::process::{Command, Output};

use crate::common::{acetone, ok, refused, stderr, stdout};

fn git(repo: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=Code Dev",
            "-c",
            "user.email=dev@example.invalid",
        ])
        .args(args)
        .output()
        .expect("run git")
}

/// A git repository with one code commit on `main`.
fn code_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("project");
    std::fs::create_dir(&repo).expect("mkdir");
    assert!(
        git(&repo, &["-c", "init.defaultBranch=main", "init"])
            .status
            .success()
    );
    std::fs::write(repo.join("code.txt"), "source").expect("write");
    assert!(git(&repo, &["add", "code.txt"]).status.success());
    assert!(
        git(&repo, &["commit", "-m", "code: initial"])
            .status
            .success()
    );
    (dir, repo)
}

#[test]
fn init_co_tenant_creates_the_graph_beside_code_and_is_cli_usable() {
    let (_dir, repo) = code_repo();
    let head_before = stdout(&git(&repo, &["symbolic-ref", "HEAD"]));
    let main_before = stdout(&git(&repo, &["rev-parse", "refs/heads/main"]));

    let out = acetone(&repo, &["init", "--co-tenant", "assets"]);
    assert!(
        out.status.success(),
        "init --co-tenant failed: {}",
        stderr(&out)
    );
    let msg = stdout(&out);
    assert!(
        msg.contains("co-tenant") && msg.contains("assets"),
        "unexpected init message: {msg}"
    );

    // The graph's marker exists; the code refs and git HEAD are untouched.
    let refs = stdout(&git(&repo, &["for-each-ref", "--format=%(refname)"]));
    assert!(
        refs.contains("refs/acetone/graphs/assets"),
        "co-tenant marker missing; refs:\n{refs}"
    );
    assert_eq!(
        stdout(&git(&repo, &["symbolic-ref", "HEAD"])),
        head_before,
        "git HEAD must be untouched"
    );
    assert_eq!(
        stdout(&git(&repo, &["rev-parse", "refs/heads/main"])),
        main_before,
        "the code branch must be untouched"
    );

    // The shipped CLI opens the co-tenant graph.
    let status = acetone(&repo, &["status"]);
    assert!(
        status.status.success(),
        "status failed: {}",
        stderr(&status)
    );
    assert!(
        stdout(&status).contains("On branch main"),
        "status did not open the co-tenant graph: {}",
        stdout(&status)
    );
}

#[test]
fn init_co_tenant_rejects_a_bad_graph_name() {
    let (_dir, repo) = code_repo();
    let out = acetone(&repo, &["init", "--co-tenant", "a/b"]);
    assert!(
        refused(&out).contains("invalid graph name \"a/b\""),
        "a graph name with a slash must be rejected: {}",
        stderr(&out)
    );
}

/// Nothing a co-tenant graph writes, or is refused, touches the code
/// repository's refs, `HEAD`, index or files.
#[test]
fn a_co_tenant_graph_writes_only_under_its_own_refs() {
    let (_dir, repo) = code_repo();
    assert!(git(&repo, &["tag", "v0"]).status.success());
    let code = || {
        let refs = ok(&git(&repo, &["for-each-ref"]));
        let theirs = |line: &&str| !line.contains("/acetone/");
        let refs: Vec<String> = refs.lines().filter(theirs).map(str::to_owned).collect();
        let head = ok(&git(&repo, &["symbolic-ref", "HEAD"]));
        (refs, head, ok(&git(&repo, &["status", "--porcelain"])))
    };
    let before = code();
    assert_eq!(before.0.len(), 2, "{before:?}");

    let run = |args: &[&str]| ok(&acetone(&repo, args));
    run(&["init", "--co-tenant", "g"]);
    run(&["declare-label", "N", "--key", "id", "--type", "id:int"]);
    run(&["put-node", "N", "1"]);
    run(&["commit", "-m", "one"]);
    run(&["branch", "side"]);
    run(&["checkout", "side"]);
    run(&["put-node", "N", "2"]);
    run(&["commit", "-m", "two"]);
    run(&["checkout", "main"]);
    run(&["put-node", "N", "3"]);
    run(&["commit", "-m", "three"]);
    run(&["merge", "side"]);
    // Names the code repository already uses.
    run(&["tag", "v0"]);
    run(&["branch", "-d", "side"]);
    run(&["gc", "--grace-days", "0"]);
    let bad = "../../../heads/evil";
    let why = refused(&acetone(&repo, &["branch", bad]));
    assert!(why.contains(bad), "{why}");
    assert_eq!(code(), before);
}

#[test]
fn init_co_tenant_on_a_non_git_directory_errors_clearly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let plain = dir.path().join("not-a-repo");
    std::fs::create_dir(&plain).expect("mkdir");
    let out = acetone(&plain, &["init", "--co-tenant", "assets"]);
    assert!(
        refused(&out).contains("no acetone repository at"),
        "co-tenant init needs an existing git repository: {}",
        stderr(&out)
    );
}

#[test]
fn init_co_tenant_refuses_a_same_name_reinit_but_allows_a_distinct_graph() {
    // acetone-j6ui: a repository may host several graphs, so a second
    // DISTINCT graph is allowed; only re-initialising an EXISTING name is
    // refused (naming that graph).
    let (_dir, repo) = code_repo();
    assert!(
        acetone(&repo, &["init", "--co-tenant", "assets"])
            .status
            .success()
    );
    // A distinct second graph now succeeds.
    assert!(
        acetone(&repo, &["init", "--co-tenant", "other"])
            .status
            .success(),
        "a second distinct graph must be allowed (acetone-j6ui)"
    );
    // Re-initialising an existing name is refused, naming it.
    let dup = acetone(&repo, &["init", "--co-tenant", "assets"]);
    assert!(!dup.status.success(), "a same-name re-init must be refused");
    assert!(
        stderr(&dup).contains("assets") || stdout(&dup).contains("assets"),
        "the error should name the existing graph: {}",
        stderr(&dup)
    );
}

#[test]
fn init_co_tenant_rejects_a_legacy_standalone_workspace() {
    // A pre-ADR-0014 standalone acetone repository has the legacy shared
    // workspace ref (`refs/acetone/workspaces/default`) but not the modern
    // per-worktree one. Co-tenant init must refuse it too (acetone-eo7).
    let (_dir, repo) = code_repo();
    // Fabricate the legacy workspace ref pointing at a real object. An empty
    // tree is a well-known object git can write without stdin plumbing.
    let empty_tree = stdout(&git(
        &repo,
        &["hash-object", "-w", "-t", "tree", "/dev/null"],
    ));
    let empty_tree = empty_tree.trim();
    assert!(
        git(
            &repo,
            &["update-ref", "refs/acetone/workspaces/default", empty_tree]
        )
        .status
        .success(),
        "failed to fabricate the legacy workspace ref"
    );
    let out = acetone(&repo, &["init", "--co-tenant", "assets"]);
    let why = refused(&out);
    assert!(
        why.contains("already contains a standalone acetone workspace"),
        "{why}"
    );
}

#[test]
fn tag_in_co_tenant_mode_lands_in_the_graph_namespace_and_resolves_by_short_name() {
    // The scenario acetone-ujsk exists for: in co-tenant mode a plain
    // `git tag v1` would land in the CODE repo's namespace, invisible to
    // `--at v1`; `acetone tag v1` writes the namespaced path instead.
    let (_dir, repo) = code_repo();
    assert!(
        acetone(&repo, &["init", "--co-tenant", "assets"])
            .status
            .success()
    );
    assert!(
        acetone(
            &repo,
            &[
                "declare-label",
                "Host",
                "--key",
                "name",
                "--type",
                "name:string"
            ]
        )
        .status
        .success()
    );
    assert!(
        acetone(&repo, &["query", "CREATE (:Host {name:'web1'})"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "first"]).status.success());

    let out = acetone(&repo, &["tag", "v1"]);
    assert!(out.status.success(), "{}", stderr(&out));

    // Physically namespaced; the code repo's own refs/tags is untouched.
    let refs = stdout(&git(
        &repo,
        &["for-each-ref", "--format=%(refname)", "refs/tags"],
    ));
    assert!(
        refs.contains("refs/tags/acetone/assets/v1"),
        "tag not namespaced; refs:\n{refs}"
    );
    assert!(
        !refs.contains("refs/tags/v1"),
        "plain refs/tags/v1 must not exist; refs:\n{refs}"
    );

    // The short name time-travels; listing shows the short name only.
    let out = acetone(
        &repo,
        &[
            "query",
            "--at",
            "v1",
            "MATCH (h:Host) RETURN count(h) AS n",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&out).trim(), "n\n1", "{}", stderr(&out));
    assert_eq!(stdout(&acetone(&repo, &["tag"])), "v1\n");
}

/// acetone-j6ui: the multi-graph CLI surface — two graphs in one repo, the
/// `--graph` selector, and `graph list`, all through the shipped binary.
#[test]
fn multi_graph_cli_selection_and_listing() {
    let (_dir, repo) = code_repo();

    // Two co-tenant graphs now coexist.
    assert!(
        acetone(&repo, &["init", "--co-tenant", "alpha"])
            .status
            .success(),
        "init alpha"
    );
    assert!(
        acetone(&repo, &["init", "--co-tenant", "beta"])
            .status
            .success(),
        "init beta (a second graph must be allowed)"
    );

    // `graph list` enumerates them, sorted; --json too.
    let list = acetone(&repo, &["graph", "list"]);
    assert!(list.status.success());
    assert_eq!(stdout(&list), "alpha\nbeta\n");
    let list_json = acetone(&repo, &["graph", "list", "--json"]);
    assert_eq!(
        stdout(&list_json).split_whitespace().collect::<String>(),
        "[\"alpha\",\"beta\"]"
    );

    // Plain `status` cannot choose; the error names the flag.
    let ambiguous = acetone(&repo, &["status"]);
    assert!(!ambiguous.status.success());
    assert!(
        stderr(&ambiguous).contains("multiple acetone graphs")
            && stderr(&ambiguous).contains("--graph"),
        "ambiguous status must point at --graph: {}",
        stderr(&ambiguous)
    );

    // Declare a key and write into ALPHA only.
    assert!(
        acetone(
            &repo,
            &[
                "--graph",
                "alpha",
                "declare-label",
                "Doc",
                "--key",
                "id",
                "--type",
                "id:string"
            ]
        )
        .status
        .success(),
        "declare-label in alpha"
    );
    let w = acetone(
        &repo,
        &["--graph", "alpha", "query", "CREATE (:Doc {id:'a1'})"],
    );
    assert!(w.status.success(), "write to alpha: {}", stderr(&w));

    // ALPHA sees the node; BETA (its own namespace + workspace) does not —
    // isolation through the CLI.
    let a = acetone(
        &repo,
        &[
            "--graph",
            "alpha",
            "query",
            "--format",
            "json",
            "MATCH (d:Doc) RETURN count(d) AS n",
        ],
    );
    assert!(
        stdout(&a).contains("\"n\":1") || stdout(&a).contains("\"n\": 1"),
        "alpha n=1: {}",
        stdout(&a)
    );
    // Beta has no Doc label declared, so a MATCH returns zero rows/nothing;
    // the key check: beta must not see alpha's node. Declare + count on beta.
    assert!(
        acetone(
            &repo,
            &[
                "--graph",
                "beta",
                "declare-label",
                "Doc",
                "--key",
                "id",
                "--type",
                "id:string"
            ]
        )
        .status
        .success()
    );
    let b = acetone(
        &repo,
        &[
            "--graph",
            "beta",
            "query",
            "--format",
            "json",
            "MATCH (d:Doc) RETURN count(d) AS n",
        ],
    );
    assert!(
        stdout(&b).contains("\"n\":0") || stdout(&b).contains("\"n\": 0"),
        "beta n=0 (isolated): {}",
        stdout(&b)
    );

    // A missing graph names the available ones.
    let bad = acetone(&repo, &["--graph", "gamma", "status"]);
    assert!(!bad.status.success());
    assert!(
        stderr(&bad).contains("no acetone graph named \"gamma\"") && stderr(&bad).contains("alpha"),
        "NoSuchGraph must list available graphs: {}",
        stderr(&bad)
    );

    // fsck scopes to the named graph (does not error on the multi-graph repo).
    let f = acetone(&repo, &["--graph", "alpha", "fsck"]);
    assert!(f.status.success(), "fsck --graph alpha: {}", stderr(&f));

    // The code branch is untouched throughout.
    assert_eq!(
        stdout(&git(&repo, &["symbolic-ref", "HEAD"])).trim(),
        "refs/heads/main"
    );
}

#[test]
fn init_refuses_graph_names_acetone_uses_for_its_own_refs() {
    let (_dir, repo) = code_repo();
    for name in [
        "graphs",
        "Graphs",
        "workspace",
        "workspaces",
        "worktree-anchors",
        "worktree-graph-anchors",
        "merge-head",
        "migrate-journal",
        "migrate-backups",
        "HEAD",
        "@",
        "0123456789abcdef0123456789abcdef01234567",
    ] {
        let out = acetone(&repo, &["init", "--co-tenant", name]);
        assert!(!out.status.success(), "{name} must be refused");
        assert!(
            stderr(&out).contains("invalid graph name"),
            "{name}: {}",
            stderr(&out)
        );
    }
    let refs = stdout(&git(&repo, &["for-each-ref", "refs/acetone"]));
    assert_eq!(refs, "", "a refused init writes nothing");
}

/// The manual's steps for renaming a graph (maintenance chapter), run on a
/// graph whose name `init` no longer accepts, made as an earlier acetone
/// would have made it.
#[test]
fn a_graph_with_a_reserved_name_still_opens_and_can_be_renamed() {
    let (_dir, repo) = code_repo();
    let ok = |out: std::process::Output| {
        assert!(out.status.success(), "{}", stderr(&out));
        stdout(&out)
    };
    ok(acetone(&repo, &["init", "--co-tenant", "seed"]));
    ok(acetone(
        &repo,
        &[
            "declare-label",
            "Host",
            "--key",
            "name",
            "--type",
            "name:string",
        ],
    ));
    ok(acetone(&repo, &["query", "CREATE (:Host {name:'web1'})"]));
    ok(acetone(&repo, &["commit", "-m", "first"]));
    ok(acetone(&repo, &["tag", "v1"]));

    // The rename steps, `old` to `new`.
    let rename = |old: &str, new: &str| {
        for (from, to) in [
            (
                format!("refs/heads/acetone/{old}/*"),
                format!("refs/remotes/rename/acetone/{new}/*"),
            ),
            (
                format!("refs/tags/acetone/{old}/*"),
                format!("refs/tags/acetone/{new}/*"),
            ),
        ] {
            ok(git(
                &repo,
                &["fetch", "--no-tags", ".", &format!("{from}:{to}")],
            ));
        }
    };
    let remove = |old: &str| {
        ok(git(
            &repo,
            &[
                "symbolic-ref",
                "--delete",
                &format!("refs/acetone/{old}/HEAD"),
            ],
        ));
        let mut doomed = stdout(&git(
            &repo,
            &[
                "for-each-ref",
                "--format=%(refname)",
                &format!("refs/heads/acetone/{old}/"),
                &format!("refs/tags/acetone/{old}/"),
                &format!("refs/worktree/acetone/{old}/"),
                "refs/remotes/rename/",
            ],
        ));
        doomed.push_str(&format!("refs/acetone/graphs/{old}\n"));
        for name in doomed.lines() {
            ok(git(&repo, &["update-ref", "-d", name]));
        }
    };

    // Build the reserved-name graph with git alone: `init` refuses it.
    rename("seed", "graphs");
    let branch = "refs/remotes/rename/acetone/graphs/main";
    ok(git(
        &repo,
        &["update-ref", "refs/heads/acetone/graphs/main", branch],
    ));
    let marker = ok(git(&repo, &["rev-parse", "refs/acetone/graphs/seed"]));
    ok(git(
        &repo,
        &["update-ref", "refs/acetone/graphs/graphs", marker.trim()],
    ));
    ok(git(
        &repo,
        &[
            "symbolic-ref",
            "refs/acetone/graphs/HEAD",
            "refs/heads/acetone/graphs/main",
        ],
    ));
    remove("seed");

    let count = [
        "query",
        "--at",
        "v1",
        "MATCH (h:Host) RETURN count(h) AS n",
        "--format",
        "csv",
    ];
    assert_eq!(ok(acetone(&repo, &count)).trim(), "n\n1", "still opens");

    rename("graphs", "assets");
    ok(acetone(&repo, &["--graph", "assets", "attach"]));
    remove("graphs");
    assert_eq!(ok(acetone(&repo, &["graph", "list"])), "assets\n");
    assert_eq!(ok(acetone(&repo, &count)).trim(), "n\n1");
    assert!(ok(acetone(&repo, &["status"])).contains("clean"));
    ok(acetone(&repo, &["fsck"]));
}

/// ADR-0092: in a bare clone, `init` refuses and names `attach`, which then
/// shows the graph that is there.
#[test]
fn a_bare_clone_refuses_init_and_attaches_its_own_branches() {
    let (dir, repo) = code_repo();
    assert!(
        acetone(&repo, &["init", "--co-tenant", "g"])
            .status
            .success()
    );
    for args in [
        &["declare-label", "N", "--key", "id", "--type", "id:int"][..],
        &["put-node", "N", "1"],
        &["commit", "-m", "one node"],
    ] {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    }
    assert!(
        git(dir.path(), &["clone", "--bare", "project", "whole.git"])
            .status
            .success()
    );
    let bare = dir.path().join("whole.git");

    let out = acetone(&bare, &["init", "--co-tenant", "g"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("run `acetone --graph=g attach`"),
        "{}",
        stderr(&out)
    );

    let out = acetone(&bare, &["--graph=g", "attach"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "wrote the graph marker\nset the graph HEAD\nattached graph g\n"
    );
    let out = acetone(&bare, &["status"]);
    assert!(stdout(&out).contains("clean"), "{}", stdout(&out));
    let out = acetone(
        &bare,
        &["query", "MATCH (n:N) RETURN n.id", "--format", "csv"],
    );
    assert_eq!(stdout(&out), "n.id\n1\n", "{}", stderr(&out));
}
