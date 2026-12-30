//! Exit codes, the JSON of the commands that write, and a shell that is given
//! a script (acetone-rrbj.7, ADR-0118).

use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value as Json, json};

use crate::common::{Daemon, acetone, command, hello, init, ok, shell, stderr, stdout, verb};

#[track_caller]
fn code(out: &Output) -> i32 {
    out.status.code().expect("an exit code")
}

/// What a command printed, which must be one JSON document.
#[track_caller]
fn document(out: &Output) -> Json {
    let text = stdout(out);
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text:?} {}", stderr(out)))
}

/// The document of a command that must succeed.
#[track_caller]
fn json_of(repo: &Path, args: &[&str]) -> Json {
    let out = acetone(repo, args);
    assert_eq!(code(&out), 0, "{args:?}: {}", stderr(&out));
    document(&out)
}

/// The kind of error a command names on stdout. Its message is the one on
/// stderr.
#[track_caller]
fn error_kind(out: &Output) -> String {
    let document = document(out);
    let message = document["error"]["message"].as_str().expect("a message");
    assert_eq!(stderr(out), format!("error: {message}\n"));
    document["error"]["kind"].as_str().expect("a kind").into()
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git");
    ok(&out).trim().to_owned()
}

/// `main` and `other` give node 1 of label `N` different values of `v`; node 2
/// is on `main` only.
fn diverged(repo: &Path) {
    init(repo);
    for args in [
        &["declare-label", "N", "--key", "id"][..],
        &["put-node", "N", "1", "--prop", "v=0"],
        &["commit", "-m", "base"],
        &["branch", "other"],
        &["checkout", "other"],
        &["put-node", "N", "1", "--prop", "v=1"],
        &["commit", "-m", "theirs"],
        &["checkout", "main"],
        &["put-node", "N", "1", "--prop", "v=2"],
        &["put-node", "N", "2"],
        &["commit", "-m", "ours"],
    ] {
        ok(&acetone(repo, args));
    }
}

/// Hold the writer lock as a live process does: this one.
fn lock(repo: &Path) -> std::path::PathBuf {
    let held = repo.join(git(repo, &["rev-parse", "--git-dir"]));
    let lock = held.join("acetone-writer.lock");
    std::fs::write(&lock, format!("{}\n", std::process::id())).expect("lock");
    lock
}

#[test]
fn a_failure_with_no_code_of_its_own_is_1_and_a_usage_error_is_2() {
    let dir = tempfile::tempdir().expect("tempdir");
    init(dir.path());
    assert_eq!(code(&acetone(dir.path(), &["status"])), 0);
    let out = acetone(dir.path(), &["diff", "nowhere", "main", "--json"]);
    assert_eq!((code(&out), error_kind(&out).as_str()), (1, "graph"));
    let out = acetone(dir.path(), &["checkout", "nowhere", "--json"]);
    assert_eq!(
        (code(&out), error_kind(&out).as_str()),
        (1, "no-such-branch")
    );
    // Without `--json` stdout stays empty.
    let out = acetone(dir.path(), &["checkout", "nowhere"]);
    assert_eq!((code(&out), stdout(&out).as_str()), (1, ""));
    let out = acetone(dir.path(), &["put-node", "N", "bare", "--json"]);
    assert_eq!((code(&out), error_kind(&out).as_str()), (1, "other"));
    let out = acetone(dir.path(), &["merge", "--json"]);
    assert_eq!((code(&out), stdout(&out).as_str()), (2, ""));
}

/// A miss prints `null` and nothing else.
#[test]
fn a_node_that_is_not_there_is_null_and_1() {
    let dir = tempfile::tempdir().expect("tempdir");
    diverged(dir.path());
    for args in [
        &["get-node", "N", "9", "--json"],
        &["blame", "N", "9", "--json"],
    ] {
        let out = acetone(dir.path(), args);
        assert_eq!((code(&out), document(&out)), (1, Json::Null), "{args:?}");
    }
}

#[test]
fn a_merge_that_stops_on_conflicts_is_3_until_they_are_resolved() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    diverged(repo);
    let out = acetone(repo, &["merge", "other"]);
    assert_eq!(code(&out), 3, "{}", stderr(&out));
    assert_eq!(
        json_of(repo, &["merge", "--abort", "--json"]),
        json!({"aborted": true})
    );

    let out = acetone(repo, &["merge", "other", "--json"]);
    assert_eq!(code(&out), 3);
    let merge = document(&out);
    assert_eq!(
        (&merge["outcome"], &merge["count"]),
        (&json!("conflicts"), &json!(1))
    );
    let report = json_of(repo, &["report", "main", "other", "--json"]);
    assert_eq!(merge["conflicts"], report["conflicts"]["items"]);

    let out = acetone(repo, &["commit", "-m", "m", "--json"]);
    assert_eq!((code(&out), error_kind(&out).as_str()), (3, "other"));
    // A merge that cannot start is not one that stopped on conflicts.
    assert_eq!(code(&acetone(repo, &["merge", "other"])), 1);

    assert_eq!(
        json_of(repo, &["resolve", "--all-ours", "--json"]),
        json!({"resolved": 1, "violations": []})
    );
    let head = json_of(repo, &["commit", "-m", "m", "--json"]);
    assert_eq!(head["commit"], json_of(repo, &["status", "--json"])["head"]);
}

/// A resolution can leave a relationship without its node. `resolve` names it
/// and `commit` refuses, with the code for conflicts.
#[test]
fn a_violation_left_by_a_resolution_is_3_when_committed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    diverged(repo);
    for args in [
        &["declare-rel-type", "R"][..],
        &[
            "query",
            "MATCH (a:N {id: 1}), (b:N {id: 2}) CREATE (b)-[:R]->(a)",
        ],
        &["commit", "-m", "an edge to 1"],
        &["checkout", "other"],
        &["query", "MATCH (a:N {id: 1}) DELETE a"],
        &["commit", "-m", "no 1"],
        &["checkout", "main"],
    ] {
        ok(&acetone(repo, args));
    }
    assert_eq!(code(&acetone(repo, &["merge", "other"])), 3);
    let resolved = json_of(repo, &["resolve", "--all-theirs", "--json"]);
    let violations = resolved["violations"].as_array().expect("a list");
    assert_eq!(violations.len(), 1, "{resolved}");
    let out = acetone(repo, &["commit", "-m", "m", "--json"]);
    assert_eq!((code(&out), error_kind(&out).as_str()), (3, "graph"));
}

#[test]
fn fsck_is_4_when_it_finds_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    diverged(repo);
    let clean = json!({"clean": true, "errors": 0, "advisories": 0, "findings": []});
    assert_eq!(json_of(repo, &["fsck", "--json"]), clean);
    git(
        repo,
        &["symbolic-ref", "refs/heads/spare", "refs/heads/gone"],
    );
    let advisory = json_of(repo, &["fsck", "--json"]);
    assert_eq!(
        (&advisory["errors"], &advisory["advisories"]),
        (&json!(0), &json!(1))
    );

    git(
        repo,
        &["symbolic-ref", "refs/heads/loop", "refs/heads/loop"],
    );
    let out = acetone(repo, &["fsck", "--json"]);
    assert_eq!(code(&out), 4);
    let damaged = document(&out);
    assert_eq!(
        (&damaged["clean"], &damaged["errors"]),
        (&json!(false), &json!(1))
    );
    let findings = damaged["findings"].as_array().expect("a list");
    assert_eq!(findings.len(), 2, "{damaged}");
    assert_eq!(code(&acetone(repo, &["fsck"])), 4);
    // One that cannot check has found nothing.
    assert_eq!(code(&acetone(&repo.join("absent"), &["fsck"])), 1);
}

#[test]
fn a_command_that_meets_another_writer_is_5() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    diverged(&repo);
    let source = dir.path().join("n.csv");
    std::fs::write(&source, "id\n7\n").expect("write");
    let import = [
        "import",
        "-f",
        "csv",
        source.to_str().expect("path"),
        "-l",
        "N",
    ];
    let lock = lock(&repo);
    let out = acetone(&repo, &["put-node", "N", "3", "--json"]);
    assert_eq!((code(&out), error_kind(&out).as_str()), (5, "locked"));
    for args in [
        &["query", "CREATE (:N {id: 3})"][..],
        &["commit", "-m", "m", "--allow-empty"],
        &import,
    ] {
        let out = acetone(&repo, args);
        assert_eq!(code(&out), 5, "{args:?}: {}", stderr(&out));
    }
    std::fs::remove_file(lock).expect("unlock");
    ok(&acetone(&repo, &import));
}

/// Nobody reads the document of a command that failed: it failed all the same.
#[test]
fn a_failure_keeps_its_code_when_stdout_is_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    init(dir.path());
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    let out = command(dir.path(), &["checkout", "nowhere", "--json"])
        .stdout(writer)
        .output()
        .expect("run");
    assert_eq!(code(&out), 1);
}

/// The two sides start from the same graph and take the same steps, one with
/// commands and one through a daemon.
#[test]
fn a_write_commands_json_is_the_daemons_answer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (cli, served) = (dir.path().join("cli"), dir.path().join("served"));
    diverged(&cli);
    ok(&Command::new("cp")
        .arg("-r")
        .args([&cli, &served])
        .output()
        .expect("cp"));
    let socket = dir.path().join("s");
    let _daemon = Daemon::start(&served, &socket, &[], &[]);
    let mut stream = hello(&socket);

    let mut steps = 0;
    let mut same = |args: &[&str], name: &str, params: Json, exit: i32, own: &str| {
        let out = acetone(&cli, args);
        assert_eq!(code(&out), exit, "{args:?}: {}", stderr(&out));
        let mut mine = document(&out);
        steps += 1;
        let request = json!({"id": steps, "verb": name, "params": params});
        let theirs = verb(&mut stream, request)["ok"].take();
        // What only the command gives. A commit has the time in it.
        for field in [own, "commit"] {
            if let Some(fields) = mine.as_object_mut().filter(|_| !field.is_empty()) {
                if fields.contains_key(field) && field == "commit" {
                    assert!(theirs["commit"].is_string(), "{theirs}");
                    fields["commit"] = theirs["commit"].clone();
                } else if field == own {
                    fields.remove(field).expect("a field of its own");
                }
            }
        }
        assert_eq!(mine, theirs, "{args:?}");
    };
    same(&["fsck", "--json"], "fsck", json!({}), 0, "findings");
    same(&["discard", "--json"], "discard", json!({}), 0, "");
    same(
        &["merge", "main", "--json"],
        "merge",
        json!({"refspec": "main"}),
        0,
        "",
    );
    let other = json!({"refspec": "other"});
    same(&["merge", "other", "--json"], "merge", other.clone(), 3, "");
    same(
        &["merge", "--abort", "--json"],
        "merge",
        json!({"abort": true}),
        0,
        "",
    );
    same(&["merge", "other", "--json"], "merge", other, 3, "");
    let ours = json!({"all_ours": true});
    same(
        &["resolve", "--all-ours", "--json"],
        "resolve",
        ours,
        0,
        "violations",
    );
    same(
        &["commit", "-m", "m", "--json"],
        "commit",
        json!({"message": "m"}),
        0,
        "",
    );
    let other = json!({"branch": "other"});
    same(&["checkout", "other", "--json"], "checkout", other, 0, "");
}

#[test]
fn a_fast_forward_and_a_merge_commit_say_where_they_went() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    diverged(repo);
    for args in [
        &["branch", "side", "main"][..],
        &["put-node", "N", "3"],
        &["commit", "-m", "3"],
        &["checkout", "side"],
    ] {
        ok(&acetone(repo, args));
    }
    let forward = json_of(repo, &["merge", "main", "--json"]);
    let head = &json_of(repo, &["status", "--json"])["head"];
    assert_eq!(forward, json!({"outcome": "fast-forward", "head": head}));
    for args in [
        &["put-node", "N", "4"][..],
        &["commit", "-m", "4"],
        &["checkout", "main"],
        &["put-node", "N", "5"],
        &["commit", "-m", "5"],
    ] {
        ok(&acetone(repo, args));
    }
    let merged = json_of(repo, &["merge", "side", "--json"]);
    let head = &json_of(repo, &["status", "--json"])["head"];
    assert_eq!(merged, json!({"outcome": "merged", "commit": head}));
}

/// A declaration is printed as `schema --json` lists it, a node as `get-node
/// --json` prints it, and a relationship as `diff --json` names it.
#[test]
fn what_is_put_or_declared_is_printed_as_it_is_read_back() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    init(repo);
    let label = json_of(
        repo,
        &[
            "declare-label",
            "N",
            "--key",
            "id",
            "--type",
            "v:float",
            "--unique",
            "v",
            "--json",
        ],
    );
    let rel_type = json_of(
        repo,
        &["declare-rel-type", "R", "--type", "w:int", "--json"],
    );
    let index = json_of(
        repo,
        &[
            "declare-index",
            "by_v",
            "-l",
            "N",
            "--property",
            "v",
            "--json",
        ],
    );
    let schema = json_of(repo, &["schema", "--json"]);
    assert_eq!(schema["labels"], json!([label]));
    assert_eq!(schema["relationship_types"], json!([rel_type]));
    assert_eq!(schema["indexes"], json!([index]));
    ok(&acetone(repo, &["commit", "-m", "schema"]));

    let node = json_of(repo, &["put-node", "N", "1", "--prop", "v=2", "--json"]);
    assert_eq!(node, json_of(repo, &["get-node", "N", "1", "--json"]));
    let edge = json_of(repo, &["put-edge", "N", "1", "R", "N", "1", "--json"]);
    ok(&acetone(repo, &["commit", "-m", "data"]));
    let diff = json_of(repo, &["diff", "main~1", "main", "--json"]);
    let mut added = diff["changes"][1].clone();
    let kind = added.as_object_mut().expect("an object").remove("kind");
    assert_eq!((kind, &added), (Some(json!("rel_added")), &edge));
}

#[test]
fn the_other_commands_that_write_print_json_too() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    diverged(repo);
    let head = || json_of(repo, &["status", "--json"])["head"].clone();
    assert_eq!(
        json_of(repo, &["reindex", "--json"]),
        json!({"reindexed": true})
    );
    let key = |id: i64| json!({"label": "N", "key": [id]});
    let rekeyed = json_of(repo, &["rekey", "N", "2", "3", "-m", "m", "--json"]);
    assert_eq!(
        rekeyed,
        json!({"commit": head(), "old": key(2), "new": key(3)})
    );

    ok(&acetone(repo, &["declare-rel-type", "R"]));
    ok(&acetone(repo, &["commit", "-m", "R"]));
    let renamed = json_of(repo, &["rename-rel-type", "R", "S", "--json"]);
    assert_eq!(renamed, json!({"commit": head(), "old": "R", "new": "S"}));

    let same = json_of(repo, &["migrate", "--json"]);
    assert_eq!(
        (&same["commits_rewritten"], &same["backup"]),
        (&json!(0), &Json::Null)
    );
    let moved = json_of(repo, &["migrate", "--mask-bits", "9", "--json"]);
    assert_eq!(
        (&moved["refs_updated"], &moved["recovered"]),
        (&json!(2), &Json::Null)
    );
    let backup = moved["backup"].as_str().expect("a prefix");
    assert!(
        backup.starts_with("refs/acetone/migrate-backups/"),
        "{moved}"
    );

    let gc = json_of(repo, &["gc", "--json"]);
    assert!(gc["objects"].as_u64() > Some(0), "{gc}");
    assert_eq!(gc["expiry_skipped"], Json::Null);
}

#[test]
fn a_shell_given_a_script_runs_all_of_it_and_then_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    init(dir.path());
    let out = shell(dir.path(), "RETURN 1 AS one;\n");
    assert_eq!((code(&out), stderr(&out).as_str()), (0, ""));
    // A statement, a command, and a last statement with no end.
    let out = shell(
        dir.path(),
        "RETURN nope;\n:declare-label\nRETURN 7 AS after;\nRETURN nope",
    );
    assert_eq!(code(&out), 1);
    assert!(stdout(&out).contains("after"), "{}", stdout(&out));
    let last = "error: 3 statement(s) or command(s) failed\n";
    assert!(stderr(&out).ends_with(last), "{}", stderr(&out));
    let out = shell(dir.path(), "RETURN nope;\n:quit\n");
    assert_eq!(code(&out), 1, "{}", stderr(&out));
}
