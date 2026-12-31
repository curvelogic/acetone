//! What `--help` says that no other test here shows to be so.

use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::common::{
    BIN, Daemon, acetone, acetone_with_stdin, diverge, hello, init, ok, refused, stderr, verb,
};

fn git(repo: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .output()
        .expect("run git")
}

const HOST: &[&str] = &["declare-label", "Host", "--key", "id", "--type", "id:int"];

/// "Either works", "Use acetone, not git" and "Git only", at the foot of
/// `acetone --help`.
#[test]
fn git_reads_an_acetone_repository_and_carries_it_but_cannot_merge_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    diverge(
        &repo,
        &[HOST, &["put-node", "Host", "1"]],
        &[&["put-node", "Host", "2"]],
        &[&["put-node", "Host", "3"]],
    );
    ok(&acetone(&repo, &["tag", "v1"]));

    // git reads it.
    let subjects = ok(&git(&repo, &["log", "--format=%s"]));
    assert_eq!(subjects, "ours\nbase\n");
    let branches = ok(&git(&repo, &["branch", "--format=%(refname:short)"]));
    assert_eq!(branches, "main\nother\n");
    assert_eq!(ok(&git(&repo, &["tag"])), "v1\n");
    assert!(ok(&git(&repo, &["diff", "--stat", "main", "other"])).contains(".acetone/manifest"));

    // An uncommitted change is not one that git can see, nor lose.
    ok(&acetone(&repo, &["put-node", "Host", "4"]));
    ok(&git(&repo, &["gc", "-q", "--prune=now"]));
    ok(&acetone(&repo, &["get-node", "Host", "4"]));
    ok(&acetone(&repo, &["commit", "-m", "four"]));

    // It clones and fetches. What it fetched, acetone merges and git cannot.
    let clone = dir.path().join("clone");
    let (from, to) = (repo.to_str().expect("utf8"), clone.to_str().expect("utf8"));
    ok(&git(dir.path(), &["clone", "-q", from, to]));
    ok(&acetone(&clone, &["put-node", "Host", "5"]));
    ok(&acetone(&clone, &["commit", "-m", "in the clone"]));
    ok(&git(&clone, &["fetch", "-q"]));
    let theirs = "refs/remotes/origin/other";
    let conflict = git(&clone, &["merge-tree", "--write-tree", "main", theirs]);
    assert_eq!(conflict.status.code(), Some(1), "{conflict:?}");
    ok(&acetone(&clone, &["merge", theirs]));
    let nodes = ok(&acetone(&clone, &["list-nodes"]));
    assert_eq!(nodes.lines().count(), 5, "{nodes}");

    // And pushes.
    ok(&git(&clone, &["push", "-q", "origin", "main:shared"]));
    ok(&acetone(&repo, &["checkout", "shared"]));
    assert_eq!(ok(&acetone(&repo, &["list-nodes"])), nodes);
}

/// The pull, for a co-tenant graph: the remote's `main` is the code's.
#[test]
fn a_co_tenant_graph_merges_its_own_branch_of_the_remote() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (repo, clone) = (dir.path().join("repo"), dir.path().join("clone"));
    let (from, to) = (repo.to_str().expect("utf8"), clone.to_str().expect("utf8"));
    ok(&git(dir.path(), &["init", "-q", "-b", "main", from]));
    ok(&git(
        &repo,
        &["commit", "-q", "--allow-empty", "-m", "code"],
    ));
    ok(&acetone(&repo, &["init", "--co-tenant", "kg"]));
    ok(&acetone(&repo, HOST));
    ok(&acetone(&repo, &["commit", "-m", "base"]));
    ok(&git(dir.path(), &["clone", "-q", from, to]));
    ok(&acetone(&clone, &["attach"]));

    ok(&acetone(&repo, &["put-node", "Host", "1"]));
    ok(&acetone(&repo, &["commit", "-m", "one"]));
    ok(&git(&clone, &["fetch", "-q"]));
    refused(&acetone(&clone, &["merge", "refs/remotes/origin/main"]));
    let theirs = "refs/remotes/origin/acetone/kg/main";
    ok(&acetone(&clone, &["merge", theirs]));
    assert_eq!(ok(&acetone(&clone, &["list-nodes"])), "\"Host\" [1]\n");
}

/// `init` with a PATH takes no notice of `--repo`.
#[test]
fn init_prefers_its_own_path_to_the_global_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (global, own) = (dir.path().join("global"), dir.path().join("own"));
    ok(&acetone(&global, &["init", own.to_str().expect("utf8")]));
    ok(&acetone(&own, &["status"]));
    assert!(!global.exists());
}

/// A standalone repository has no co-tenant graph to list.
#[test]
fn graph_list_is_empty_in_a_standalone_repository() {
    let dir = tempfile::tempdir().expect("tempdir");
    init(dir.path());
    assert_eq!(ok(&acetone(dir.path(), &["graph", "list"])), "");
    let json = ok(&acetone(dir.path(), &["graph", "list", "--json"]));
    assert_eq!(json.trim(), "[]");
}

/// Takes hours and holds little: it must meet the time limit, never the one on
/// memory, however fast the machine.
const SLOW: &str = "UNWIND range(1, 100000) AS a \
     WITH a WHERE size([b IN range(1, 100000) WHERE b = 0]) > 0";

/// `--timeout`, on each command that has one: a write that runs over fails, and
/// changes nothing.
#[test]
fn a_write_that_runs_out_of_time_changes_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    ok(&acetone(&repo, HOST));
    let slow = format!("CREATE (:Host {{id: 1}}) WITH 1 AS one {SLOW} CREATE (:Host {{id: a}})");
    let slow = slow.as_str();

    let why = refused(&acetone(&repo, &["query", "--timeout", "1", slow]));
    assert!(why.contains("wall-clock"), "{why}");

    let typed = acetone_with_stdin(&repo, &["shell", "--timeout", "1"], &format!("{slow};\n"));
    assert!(stderr(&typed).contains("wall-clock"), "{typed:?}");

    let socket = dir.path().join("socket");
    let _daemon = Daemon::start(&repo, &socket, &["--timeout", "1"], &[]);
    let request = json!({"id": 1, "verb": "query", "params": {"cypher": slow}});
    let reply = verb(&mut hello(&socket), request);
    let why = reply["error"]["message"].as_str().expect("an error");
    assert!(why.contains("wall-clock"), "{reply}");

    assert_eq!(ok(&acetone(&repo, &["list-nodes"])), "");
}

/// `serve --max-concurrent`: a query over the number waits, and its own time
/// starts when it runs.
#[test]
fn a_query_waits_for_its_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    let socket = dir.path().join("socket");
    let args = ["--timeout", "1", "--max-concurrent", "1"];
    let _daemon = Daemon::start(&repo, &socket, &args, &[]);
    let slow = format!("{SLOW} RETURN a");
    let ended = [(); 2].map(|()| {
        let mut connection = hello(&socket);
        let slow = slow.clone();
        std::thread::spawn(move || {
            let request = json!({"id": 1, "verb": "query", "params": {"cypher": slow}});
            let reply = verb(&mut connection, request);
            let why = reply["error"]["message"].as_str().expect("an error");
            assert!(why.contains("wall-clock"), "{reply}");
            Instant::now()
        })
    });
    let [a, b] = ended.map(|thread| thread.join().expect("the query"));
    let apart = a.max(b) - a.min(b);
    assert!(apart > Duration::from_millis(500), "both ran: {apart:?}");
}

/// `merge` writes `Merge <ref>` when it is given no message.
#[test]
fn a_merge_names_its_ref_by_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    init(dir.path());
    diverge(
        dir.path(),
        &[HOST],
        &[&["put-node", "Host", "1"]],
        &[&["put-node", "Host", "2"]],
    );
    ok(&acetone(dir.path(), &["merge", "other"]));
    let log = ok(&acetone(dir.path(), &["log", "--oneline"]));
    let first = log.lines().next().expect("a commit");
    assert!(first.ends_with(" Merge other"), "{log}");
}

/// `put-node` and `put-edge` replace what is there, and `list-nodes` goes by
/// key: 2 before 10.
#[test]
fn the_plumbing_replaces_and_lists_in_key_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    init(repo);
    ok(&acetone(repo, HOST));
    ok(&acetone(repo, &["declare-rel-type", "LINK"]));
    for id in ["10", "2"] {
        ok(&acetone(repo, &["put-node", "Host", id, "--prop", "a=1"]));
    }
    ok(&acetone(repo, &["put-node", "Host", "2", "--prop", "b=2"]));
    let node = ok(&acetone(repo, &["get-node", "Host", "2", "--json"]));
    let node: serde_json::Value = serde_json::from_str(&node).expect("JSON");
    assert_eq!(node["properties"], json!({"b": 2}));
    let listed = ok(&acetone(repo, &["list-nodes"]));
    assert_eq!(listed, "\"Host\" [2]\n\"Host\" [10]\n");

    let link = "MATCH (a:Host {id: 2}), (b:Host {id: 10}) CREATE (a)-[:LINK {w: 1}]->(b)";
    ok(&acetone(repo, &["query", link]));
    let put = ["put-edge", "Host", "2", "LINK", "Host", "10"];
    ok(&acetone(repo, &put));
    let read = "MATCH ()-[r:LINK]->() RETURN count(r) AS n, count(r.w) AS w";
    let rows = ok(&acetone(repo, &["query", "-f", "csv", read]));
    assert_eq!(rows, "n,w\n1,0\n");
}

/// A command may be cut short to any beginning that no other shares, and bare
/// `acetone` prints the help.
#[test]
fn a_unique_prefix_runs_the_command() {
    let dir = tempfile::tempdir().expect("tempdir");
    init(dir.path());
    let (short, long) = (["stat"], ["status"]);
    assert_eq!(
        ok(&acetone(dir.path(), &short)),
        ok(&acetone(dir.path(), &long))
    );
    let bare = Command::new(BIN).output().expect("run acetone");
    assert!(stderr(&bare).contains("Command groups:"), "{bare:?}");
}
