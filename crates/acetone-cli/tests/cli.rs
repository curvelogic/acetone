//! End-to-end CLI test: drives the built `acetone` binary as a real
//! process through the full Phase 1 surface (bead acetone-63m.6), the
//! same way a user or the sprint-demo script would.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output};

fn acetone(repo: &Path, args: &[&str]) -> Output {
    let bin = env!("CARGO_BIN_EXE_acetone");
    let mut full_args = vec!["--repo", repo.to_str().unwrap()];
    full_args.extend_from_slice(args);
    Command::new(bin)
        .args(&full_args)
        .output()
        .expect("failed to run acetone binary")
}

fn init(repo: &Path) -> Output {
    let bin = env!("CARGO_BIN_EXE_acetone");
    Command::new(bin)
        .args(["init", repo.to_str().unwrap()])
        .output()
        .expect("init")
}

/// Declare `label` with key `id`: `put-node` refuses an undeclared label.
fn declare(repo: &Path, label: &str) {
    let out = acetone(repo, &["declare-label", label, "--key", "id"]);
    assert!(out.status.success(), "declare-label: {}", stderr(&out));
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout is not UTF-8")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("stderr is not UTF-8")
}

#[test]
fn scripted_session_exercises_every_command() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");

    // init (its own positional PATH argument overrides --repo).
    let out = init(&repo);
    assert!(out.status.success(), "init failed: {}", stderr(&out));
    assert!(stdout(&out).contains("Initialized empty acetone repository"));

    // status: fresh, unborn branch, clean, empty.
    let out = acetone(&repo, &["status"]);
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(text.contains("On branch main"));
    assert!(text.contains("HEAD: (no commits yet)"));
    assert!(text.contains("workspace: clean"));
    assert!(text.contains("nodes: 0, edges: 0, schema entries: 0"));

    // commit: refused, nothing staged (also covers the empty-root-commit
    // case — see the `Commit` subcommand's help text).
    let out = acetone(&repo, &["commit", "-m", "empty"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("nothing to commit"));

    // put-node x2.
    declare(&repo, "Person");
    let out = acetone(
        &repo,
        &[
            "put-node",
            "Person",
            "1",
            "--prop",
            "name='Alice'",
            "--prop",
            "age=30",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("put node \"Person\" [1]"));

    let out = acetone(&repo, &["put-node", "Person", "2", "--prop", "name='Bob'"]);
    assert!(out.status.success(), "{}", stderr(&out));

    // put-edge, once its type is declared.
    let out = acetone(&repo, &["declare-rel-type", "KNOWS"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = acetone(&repo, &["put-edge", "Person", "1", "KNOWS", "Person", "2"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("put edge \"Person\" [1] -\"KNOWS\"-> \"Person\" [2]"));

    // status: now dirty, populated.
    let out = acetone(&repo, &["status"]);
    let text = stdout(&out);
    assert!(text.contains("workspace: dirty"));
    assert!(text.contains("nodes: 2, edges: 1, schema entries: 2"));

    // checkout while dirty is refused, not silently discarded.
    let out = acetone(&repo, &["checkout", "main"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("uncommitted changes"));

    // commit.
    let out = acetone(
        &repo,
        &[
            "commit",
            "-m",
            "seed data",
            "--trailer",
            "Acetone-Source=test",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let commit_line = stdout(&out);
    assert!(commit_line.starts_with("committed "));
    let commit_hex = commit_line
        .trim()
        .strip_prefix("committed ")
        .unwrap()
        .to_owned();
    assert!(!commit_hex.is_empty());

    // commit again with nothing new staged: refused, not a pointless
    // repeat commit (the blocker this test locks in).
    let out = acetone(&repo, &["commit", "-m", "again"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("nothing to commit"));

    // status: clean again, head commit set.
    let out = acetone(&repo, &["status"]);
    let text = stdout(&out);
    assert!(text.contains("workspace: clean"));
    assert!(text.contains(&format!("HEAD: {commit_hex}")));

    // log: one entry, our message and trailer.
    let out = acetone(&repo, &["log"]);
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(text.contains(&format!("{commit_hex} seed data")));
    assert!(text.contains("Acetone-Source: test"));

    // branch (list): only main, marked current.
    let out = acetone(&repo, &["branch"]);
    assert_eq!(stdout(&out).trim(), "* main");

    // branch (create).
    let out = acetone(&repo, &["branch", "feature"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("created branch \"feature\""));

    let out = acetone(&repo, &["branch"]);
    let text = stdout(&out);
    assert!(text.contains("* main"));
    assert!(text.contains("  feature"));

    // checkout.
    let out = acetone(&repo, &["checkout", "feature"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("switched to branch \"feature\""));

    let out = acetone(&repo, &["branch"]);
    assert!(stdout(&out).contains("* feature"));

    // get-node: found, with properties in a stable order.
    let out = acetone(&repo, &["get-node", "Person", "1"]);
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(text.contains("node: \"Person\" [1]"));
    assert!(text.contains("\"age\": 30"));
    assert!(text.contains("\"name\": \"Alice\""));

    // get-node: a miss exits non-zero (so scripts can detect absence), with
    // the message on stderr and stdout empty.
    let out = acetone(&repo, &["get-node", "Person", "99"]);
    assert!(!out.status.success());
    assert!(stdout(&out).trim().is_empty());
    assert!(stderr(&out).contains("not found"));

    // list-nodes, unfiltered and filtered.
    let out = acetone(&repo, &["list-nodes"]);
    let text = stdout(&out);
    assert!(text.contains("\"Person\" [1]"));
    assert!(text.contains("\"Person\" [2]"));

    declare(&repo, "Place");
    let out = acetone(&repo, &["put-node", "Place", "1", "--prop", "name='Paris'"]);
    assert!(out.status.success());
    let out = acetone(&repo, &["list-nodes", "--label", "Person"]);
    let text = stdout(&out);
    assert!(text.contains("\"Person\" [1]"));
    assert!(!text.contains("Place"));
}

/// `list-nodes --label` goes by primary label (ADR-0115): a node that bears it
/// as a secondary one, which only the library can write, is not listed.
#[test]
fn list_nodes_filters_by_primary_label() {
    use acetone_core::graph::Repository;
    use acetone_core::model::Value;
    use acetone_core::model::graph_keys::NodeKey;
    use acetone_core::model::records::NodeRecord;

    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("g.git");
    init(&repo);
    let graph = Repository::open(&repo).expect("open");
    let mut tx = graph.begin_write().expect("begin");
    for (label, other) in [("Person", "Place"), ("Place", "Person")] {
        let key = NodeKey::new(label, vec![Value::Int(1)]).expect("key");
        let record = NodeRecord::new([other.to_owned()], BTreeMap::new());
        tx.put_node(&key, &record).expect("put");
    }
    tx.save().expect("save");

    let out = acetone(&repo, &["list-nodes", "--label", "Person"]);
    assert_eq!(stdout(&out).trim(), "\"Person\" [1]");
    let out = acetone(&repo, &["list-nodes", "--label", "Person", "--json"]);
    let listed: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("JSON");
    assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
}

#[test]
fn friendly_errors_not_debug_dumps() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("nope");

    let out = acetone(&repo, &["status"]);
    assert!(!out.status.success());
    let text = stderr(&out);
    assert!(text.starts_with("error: "));
    // A Debug dump of GraphError would show enum/variant syntax like
    // `Store(Backend { .. })`; the Display chain must not.
    assert!(!text.contains("Backend {"));
    assert!(!text.contains("GraphError::"));
}

#[test]
fn malformed_prop_is_rejected_with_a_clear_message() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let out = init(&repo);
    assert!(out.status.success(), "init failed: {}", stderr(&out));

    let out = acetone(&repo, &["put-node", "Person", "1", "--prop", "noequals"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("expected KEY=VALUE"));
}

#[test]
fn control_characters_in_labels_are_escaped_not_raw() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let out = init(&repo);
    assert!(out.status.success(), "init failed: {}", stderr(&out));

    // A label containing an ANSI escape and a bell must never reach the
    // terminal unescaped (repo data is attacker-writable).
    let evil_label = "Evil\u{1b}[31mRed\u{7}Bell";
    declare(&repo, evil_label);
    let out = acetone(&repo, &["put-node", evil_label, "1"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(!text.contains('\u{1b}'));
    assert!(!text.contains('\u{7}'));
    assert!(text.contains("\\u{1b}"));

    let out = acetone(&repo, &["get-node", evil_label, "1"]);
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(!text.contains('\u{1b}'));
    assert!(text.contains("\\u{1b}"));
}

#[test]
fn fsck_reports_clean_and_detects_damage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let out = init(&repo);
    assert!(out.status.success(), "init failed: {}", stderr(&out));

    // Healthy repo, with some committed content: clean, exit 0.
    declare(&repo, "Host");
    let out = acetone(
        &repo,
        &["put-node", "Host", "'web1'", "--prop", "os='linux'"],
    );
    assert!(out.status.success());
    let out = acetone(&repo, &["commit", "-m", "seed"]);
    assert!(out.status.success());
    let out = acetone(&repo, &["fsck"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("fsck: clean"));

    // Surgically destroy the repository's objects, sparing only what `open`
    // needs to read the workspace manifest — the workspace tree, the reserved
    // `.acetone/` subtree, and the manifest blob it contains (huo, ADR-0023) —
    // so `open` still succeeds and fsck itself runs: fsck must then report
    // error findings for the missing chunks, exit non-zero, no Debug dump. (A
    // random victim won't do — a fresh repo also holds unreachable superseded
    // manifests whose loss fsck rightly ignores.)
    let workspace_tree = git_rev_parse(&repo, "refs/worktree/acetone/workspace");
    let acetone_subtree = git_rev_parse(&repo, "refs/worktree/acetone/workspace:.acetone");
    let manifest_blob = git_rev_parse(&repo, "refs/worktree/acetone/workspace:.acetone/manifest");
    let object_path = |oid: &str| repo.join("objects").join(&oid[..2]).join(&oid[2..]);
    let spared = [
        object_path(&workspace_tree),
        object_path(&acetone_subtree),
        object_path(&manifest_blob),
    ];
    for object in loose_objects(&repo.join("objects")) {
        if !spared.contains(&object) {
            std::fs::remove_file(&object).expect("remove object");
        }
    }
    let out = acetone(&repo, &["fsck"]);
    assert!(!out.status.success(), "fsck must fail on a damaged repo");
    let text = stdout(&out);
    assert!(
        text.contains("[error]"),
        "must print an error finding: {text}"
    );
    assert!(stderr(&out).contains("integrity"), "{}", stderr(&out));
}

/// A chunk that 25 commits share is lost: the total counts every version, the
/// list stops at a limit.
#[test]
fn fsck_counts_the_faults_it_does_not_list() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("g");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "P", "--key", "id"])
            .status
            .success()
    );
    for i in 0..25 {
        let node = format!("CREATE (:P {{id: {i}}})");
        assert!(acetone(&repo, &["query", &node]).status.success());
        assert!(acetone(&repo, &["commit", "-m", "c"]).status.success());
    }
    let chunks = |commit: &str| -> std::collections::BTreeSet<String> {
        let args = ["-C", repo.to_str().unwrap(), "ls-tree", "-r", commit];
        let out = Command::new("git").args(args).output().expect("git");
        stdout(&out)
            .lines()
            .filter(|line| line.contains(".acetone/chunks/"))
            .map(|line| line.split_whitespace().nth(2).unwrap().to_owned())
            .collect()
    };
    // The schema: the one map that no commit after the first changes, apart
    // from the empty ones.
    let (first, last) = (chunks("main~24"), chunks("main"));
    let schema = first
        .intersection(&last)
        .find(|hash| {
            let args = ["-C", repo.to_str().unwrap(), "cat-file", "-s", hash];
            let out = Command::new("git").args(args).output().expect("git");
            stdout(&out).trim().parse::<usize>().unwrap() > 16
        })
        .expect("the schema chunk");
    std::fs::remove_file(repo.join("objects").join(&schema[..2]).join(&schema[2..]))
        .expect("remove");

    let out = acetone(&repo, &["fsck"]);
    assert!(!out.status.success());
    let text = stdout(&out);
    assert!(
        text.contains("and 6 more of this kind (missing chunk)"),
        "{text}"
    );
    assert!(
        text.contains("fsck: 26 error(s), 26 advisory(ies)"),
        "{text}"
    );
}

fn git_rev_parse(repo: &Path, refname: &str) -> String {
    let out = Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "rev-parse", refname])
        .output()
        .expect("git rev-parse");
    assert!(out.status.success());
    String::from_utf8(out.stdout)
        .expect("hex")
        .trim()
        .to_owned()
}

/// Every loose-object file under `objects/` (two-hex-char fan-out
/// directories only).
fn loose_objects(objects: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(objects) else {
        return found;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let is_fanout = dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.len() == 2 && n.chars().all(|c| c.is_ascii_hexdigit()));
        if dir.is_dir() && is_fanout {
            for file in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                if file.path().is_file() {
                    found.push(file.path());
                }
            }
        }
    }
    found
}

#[test]
fn log_sanitises_hostile_commit_messages() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let out = init(&repo);
    assert!(out.status.success(), "init failed: {}", stderr(&out));
    declare(&repo, "Host");
    let out = acetone(&repo, &["put-node", "Host", "'web1'"]);
    assert!(out.status.success());
    let out = acetone(&repo, &["commit", "-m", "seed"]);
    assert!(out.status.success());

    // Forge a hostile commit the way a malicious clone would arrive: same
    // tree (still a valid acetone commit), but a message and trailer full
    // of terminal escape sequences, spliced in with raw git plumbing.
    let head = git_rev_parse(&repo, "refs/heads/main");
    let tree = git_rev_parse(&repo, &format!("{head}^{{tree}}"));
    let hostile_message =
        "evil\u{1b}[8m hidden\u{7}\r spoof\n\nEvil-Trailer: \u{1b}]0;pwned\u{7}value";
    let forged = Command::new("git")
        .args([
            "-C",
            repo.to_str().unwrap(),
            "commit-tree",
            &tree,
            "-m",
            hostile_message,
        ])
        // commit-tree needs a committer identity; CI runners have no
        // global git config, so supply one explicitly.
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@acetone.invalid")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@acetone.invalid")
        .output()
        .expect("git commit-tree");
    assert!(
        forged.status.success(),
        "git commit-tree failed: {}",
        String::from_utf8_lossy(&forged.stderr)
    );
    let forged_id = String::from_utf8(forged.stdout)
        .expect("hex")
        .trim()
        .to_owned();
    let out = Command::new("git")
        .args([
            "-C",
            repo.to_str().unwrap(),
            "update-ref",
            "refs/heads/main",
            &forged_id,
        ])
        .output()
        .expect("git update-ref");
    assert!(out.status.success());

    let out = acetone(&repo, &["log"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        !text.contains('\u{1b}'),
        "raw ESC reached the terminal: {text:?}"
    );
    assert!(
        !text.contains('\u{7}'),
        "raw BEL reached the terminal: {text:?}"
    );
    assert!(
        text.contains("\\u{1b}"),
        "escapes must be visible, not stripped"
    );
    assert!(text.contains("Evil-Trailer"), "trailer still listed");
}

#[test]
fn get_node_escapes_hostile_secondary_labels() {
    use acetone_core::graph::{InitOptions, Repository};
    use acetone_core::model::Value;
    use acetone_core::model::graph_keys::NodeKey;
    use acetone_core::model::records::NodeRecord;

    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    // Write a hostile secondary label through the library, the way a
    // malicious clone's data would arrive (the CLI cannot author one).
    let repository = Repository::init(&repo, InitOptions::default()).expect("init");
    let key = NodeKey::new("Host", vec![Value::String("web1".into())]).expect("valid");
    let record = NodeRecord::new(
        ["z\u{1b}]0;PWNED\u{7}\u{1b}[31mred".to_owned()],
        Default::default(),
    );
    let mut tx = repository.begin_write().expect("begin");
    tx.put_node(&key, &record).expect("put");
    tx.save().expect("save");
    drop(repository);

    let out = acetone(&repo, &["get-node", "Host", "'web1'"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        !text.contains('\u{1b}'),
        "raw ESC reached the terminal: {text:?}"
    );
    assert!(
        !text.contains('\u{7}'),
        "raw BEL reached the terminal: {text:?}"
    );
    assert!(text.contains("\\u{1b}"), "escaped form must be visible");
}

/// Regression for acetone-8ng: when the stdout consumer exits early
/// (`acetone log | grep -q`, `| head -1`), the CLI must terminate
/// cleanly instead of panicking with "failed printing to stdout:
/// Broken pipe". We reproduce the pipe close directly: spawn `log` with
/// piped stdout and drop the read end before the child writes.
#[test]
fn closed_stdout_pipe_is_a_clean_exit_not_a_panic() {
    use std::process::Stdio;

    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let out = init(&repo);
    assert!(out.status.success(), "{}", stderr(&out));

    // A commit so `log` has something to print.
    declare(&repo, "Host");
    let out = acetone(
        &repo,
        &["put-node", "Host", "'web1'", "--prop", "os='debian'"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let out = acetone(&repo, &["commit", "-m", "seed commit for pipe test"]);
    assert!(out.status.success(), "{}", stderr(&out));

    let bin = env!("CARGO_BIN_EXE_acetone");
    let mut child = std::process::Command::new(bin)
        .args(["--repo", repo.to_str().unwrap(), "log"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn acetone log");

    // Close the read end immediately: every subsequent write in the
    // child gets EPIPE.
    drop(child.stdout.take());

    let status = child.wait().expect("wait");
    let mut errtext = String::new();
    use std::io::Read;
    child
        .stderr
        .take()
        .expect("stderr piped")
        .read_to_string(&mut errtext)
        .expect("read stderr");

    assert!(
        !errtext.contains("panicked") && !errtext.contains("Broken pipe"),
        "CLI panicked on closed stdout: {errtext}"
    );
    assert!(
        status.success(),
        "expected clean exit, got {status}: {errtext}"
    );
}

/// The one-shot `query --format table` command must never cap its output:
/// a scripted query piped to a file has to receive every row (the row cap is
/// interactive-shell-only).
#[test]
fn query_command_table_is_never_row_capped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());

    let out = acetone(
        &repo,
        &[
            "query",
            "UNWIND range(1, 1500) AS n RETURN n",
            "--format",
            "table",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("1500 rows"), "true total reported: {text}");
    assert!(
        !text.contains("more rows"),
        "one-shot table output must not be capped: {text}"
    );
    // A row beyond the shell cap of 1000 is present.
    assert!(
        text.contains("│ 1200 "),
        "row past shell cap is shown: {text}"
    );
}

/// acetone-7bn.5: in a schema-free repository an undeclared label in a `MATCH`
/// is not an error (openCypher read semantics), so a typo returns 0 rows with
/// no signal — an exploration trap. The query still returns 0 rows and exits 0,
/// but a non-error advisory naming the label lands on stderr.
#[test]
fn allow_empty_opts_in_to_marker_commits() {
    // acetone-k78: plain `commit` refuses a no-change commit (library guard,
    // no longer a CLI-side check); `--allow-empty` deliberately records one —
    // including the empty root commit on a brand-new repository.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());

    // Refused without the flag, on the empty root…
    let out = acetone(&repo, &["commit", "-m", "empty root"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("nothing to commit"));

    // …allowed with it.
    let out = acetone(&repo, &["commit", "-m", "root marker", "--allow-empty"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).starts_with("committed "));

    // And again on a clean workspace with history: refused, then allowed.
    let out = acetone(&repo, &["commit", "-m", "again"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("nothing to commit"));
    let out = acetone(&repo, &["commit", "-m", "marker", "--allow-empty"]);
    assert!(out.status.success(), "{}", stderr(&out));

    // Two commits exist; the workspace stays clean.
    let out = acetone(&repo, &["log"]);
    assert_eq!(stdout(&out).lines().count(), 2, "{}", stdout(&out));
    let out = acetone(&repo, &["status"]);
    assert!(stdout(&out).contains("workspace: clean"));
}

#[test]
fn undeclared_label_match_in_a_schema_free_repo_advises_on_stderr() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());

    let out = acetone(&repo, &["query", "MATCH (n:Nope) RETURN n"]);
    // Result semantics unchanged: 0 rows, exit 0.
    assert!(out.status.success(), "must exit 0: {}", stderr(&out));
    assert!(stdout(&out).contains("0 rows"), "stdout: {}", stdout(&out));
    // The advisory is on stderr, names the label, and does not pollute stdout.
    let err = stderr(&out);
    assert!(err.contains("Nope"), "advisory must name the label: {err}");
    assert!(err.contains("not declared"), "stderr: {err}");
    assert!(
        !stdout(&out).contains("Nope"),
        "advisory must not pollute stdout: {}",
        stdout(&out)
    );

    // A label-free MATCH gets no advisory (nothing undeclared was referenced).
    let plain = acetone(&repo, &["query", "MATCH (n) RETURN n"]);
    assert!(plain.status.success());
    assert!(
        stderr(&plain).trim().is_empty(),
        "no advisory for a label-free match: {}",
        stderr(&plain)
    );

    // stdout is byte-invariant under --format json/csv (the advisory is
    // stderr-only and must never leak into a machine-readable result).
    for fmt in ["json", "csv"] {
        let out = acetone(
            &repo,
            &["query", "MATCH (n:Nope) RETURN n", "--format", fmt],
        );
        assert!(out.status.success());
        assert!(
            !stdout(&out).contains("Nope") && !stdout(&out).contains("note:"),
            "advisory leaked into {fmt} stdout: {}",
            stdout(&out)
        );
        assert!(
            stderr(&out).contains("Nope"),
            "advisory still on stderr for {fmt}"
        );
    }

    // A real, populated label whose WHERE filters the result to empty must NOT
    // advise: the label exists, so "check for a typo" would be misleading.
    declare(&repo, "Person");
    let seed = acetone(
        &repo,
        &["put-node", "Person", "1", "--prop", "name='Alice'"],
    );
    assert!(seed.status.success(), "{}", stderr(&seed));
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    let filtered = acetone(
        &repo,
        &["query", "MATCH (p:Person) WHERE p.name = 'Zzz' RETURN p"],
    );
    assert!(filtered.status.success());
    assert!(stdout(&filtered).contains("0 rows"));
    assert!(
        stderr(&filtered).trim().is_empty(),
        "a populated label filtered to empty must not advise: {}",
        stderr(&filtered)
    );
}

/// The `query` command (acetone-yzc.6): parse → bind → execute an
/// openCypher read query against the repository, in table/JSON/CSV.
#[test]
fn query_command_runs_cypher_over_the_graph() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());

    declare(&repo, "Host");
    declare(&repo, "Software");
    let out = acetone(&repo, &["declare-rel-type", "RUNS"]);
    assert!(out.status.success(), "{}", stderr(&out));
    for (label, key, prop) in [
        ("Host", "'web-01'", "os='debian'"),
        ("Host", "'web-02'", "os='ubuntu'"),
        ("Software", "'nginx'", "vendor='f5'"),
    ] {
        let out = acetone(&repo, &["put-node", label, key, "--prop", prop]);
        assert!(out.status.success(), "{}", stderr(&out));
    }
    let out = acetone(
        &repo,
        &[
            "put-edge", "Host", "'web-01'", "RUNS", "Software", "'nginx'",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());

    // Table output, ordered.
    let out = acetone(
        &repo,
        &["query", "MATCH (h:Host) RETURN h.os AS os ORDER BY os"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("debian"));
    assert!(text.contains("ubuntu"));
    assert!(text.find("debian").unwrap() < text.find("ubuntu").unwrap());
    assert!(text.contains("2 rows"));

    // Expansion + aggregate.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (h:Host)-[:RUNS]->(s:Software) RETURN count(*) AS n",
            "--format",
            "csv",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out).trim(), "n\n1");

    // JSON output shape.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (s:Software) RETURN s.vendor AS vendor",
            "--format",
            "json",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("\"vendor\": \"f5\""));
}

#[test]
fn query_at_ref_is_whole_query_time_travel() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());

    declare(&repo, "Host");
    assert!(
        acetone(&repo, &["put-node", "Host", "'a'", "--prop", "x=1"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["commit", "-m", "one host"])
            .status
            .success()
    );
    let first = {
        let out = acetone(&repo, &["log"]);
        stdout(&out)
            .lines()
            .next()
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .to_string()
    };
    assert!(
        acetone(&repo, &["put-node", "Host", "'b'", "--prop", "x=2"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["commit", "-m", "two hosts"])
            .status
            .success()
    );

    let now = acetone(
        &repo,
        &[
            "query",
            "MATCH (h:Host) RETURN count(*) AS n",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&now).trim(), "n\n2");
    let past = acetone(
        &repo,
        &[
            "query",
            "MATCH (h:Host) RETURN count(*) AS n",
            "--format",
            "csv",
            "--at",
            &first,
        ],
    );
    assert_eq!(stdout(&past).trim(), "n\n1");
}

#[test]
fn query_errors_render_with_line_and_column() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());

    let out = acetone(&repo, &["query", "MATCH (n) RETURN"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.starts_with("error: "));
    assert!(err.contains("line 1, column"), "{err}");
}

/// Query output must neutralise repository-controlled terminal-escape
/// sequences (PR #25's bar; regression guard for PR #35). Labels and
/// string property values are attacker-writable via a hostile clone.
#[test]
fn query_output_sanitises_hostile_strings() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());

    let evil_label = "Host\u{1b}[31mHACK";
    declare(&repo, evil_label);
    let out = acetone(
        &repo,
        &[
            "put-node",
            evil_label,
            "1",
            // ESC (C0), DEL (0x7f) and a C1 control (0x9b, CSI) — all must
            // be neutralised in every output format.
            "--prop",
            "note='ok\u{1b}[31mred\u{7f}\u{9b}m'",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));

    // Table: property value and label must be escaped, not raw.
    let out = acetone(&repo, &["query", "MATCH (n) RETURN n.note AS note, n"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(!text.contains('\u{1b}'), "raw ESC reached table output");
    assert!(!text.contains('\u{7f}'), "raw DEL reached table output");
    assert!(!text.contains('\u{9b}'), "raw C1 CSI reached table output");
    assert!(text.contains("\\u{1b}"), "escaped form must be visible");

    // CSV: same guarantee.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (n) RETURN n.note AS note",
            "--format",
            "csv",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(!text.contains('\u{1b}'), "raw ESC reached CSV output");

    // JSON: control characters must be \u-escaped.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (n) RETURN n.note AS note",
            "--format",
            "json",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(!text.contains('\u{1b}'), "raw ESC reached JSON output");
    assert!(text.contains("\\u001b"), "JSON must \\u-escape the ESC");
    // JSON must also escape DEL (0x7f) and C1 controls (0x80..=0x9f),
    // which C0-only escaping missed (Phase 2 security review MINOR-1:
    // align json_string with sanitise_line's coverage). These bytes are
    // the ones that regress if the fix is reverted.
    assert!(!text.contains('\u{7f}'), "raw DEL reached JSON output");
    assert!(!text.contains('\u{9b}'), "raw C1 CSI reached JSON output");
    assert!(text.contains("\\u007f"), "JSON must \\u-escape DEL");
    assert!(text.contains("\\u009b"), "JSON must \\u-escape the C1 CSI");
}

/// The shell `:log` command must sanitise commit subjects (Phase 2
/// security review MAJOR-3: a hostile clone's escape-bearing commit
/// subject must not reach the terminal raw through the REPL).
#[test]
fn shell_log_sanitises_hostile_commit_subjects() {
    use std::io::Write;
    use std::process::Stdio;

    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    declare(&repo, "Host");
    assert!(
        acetone(&repo, &["put-node", "Host", "'a'", "--prop", "x=1"])
            .status
            .success()
    );
    let out = acetone(&repo, &["commit", "-m", "seed\u{1b}[31mHACK\u{7}"]);
    assert!(out.status.success(), "{}", stderr(&out));

    let bin = env!("CARGO_BIN_EXE_acetone");
    let mut child = Command::new(bin)
        .args(["--repo", repo.to_str().unwrap(), "shell"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn shell");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b":log\n:quit\n")
        .expect("write");
    let out = child.wait_with_output().expect("wait");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        !text.contains('\u{1b}'),
        "raw ESC reached shell :log output"
    );
    assert!(!text.contains('\u{7}'), "raw BEL reached shell :log output");
    assert!(
        text.contains("\\u{1b}"),
        "escaped form must be visible: {text}"
    );
}

/// The shell REPL runs queries and meta-commands from stdin.
#[test]
fn shell_runs_queries_and_meta_commands() {
    use std::io::Write;
    use std::process::Stdio;

    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    declare(&repo, "Host");
    assert!(
        acetone(&repo, &["put-node", "Host", "'a'", "--prop", "x=1"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["put-node", "Host", "'b'", "--prop", "x=2"])
            .status
            .success()
    );

    let bin = env!("CARGO_BIN_EXE_acetone");
    let mut child = Command::new(bin)
        .args(["--repo", repo.to_str().unwrap(), "shell"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn shell");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b":format csv\nMATCH (h:Host) RETURN count(*) AS n;\n:quit\n")
        .expect("write to shell");
    let out = child.wait_with_output().expect("wait");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).expect("utf8");
    // The CSV result of the count query appears in the transcript.
    assert!(
        text.contains("\nn\n2") || text.contains("n\n2"),
        "shell transcript: {text}"
    );
}

/// Clause-group AT (acetone-yzc.7): `MATCH ... AT <ref>` inside a query
/// reads that clause's patterns from the graph at the given commit,
/// while the rest of the query sees the base version.
#[test]
fn query_clause_group_at_reads_a_past_version() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());

    declare(&repo, "Host");
    assert!(
        acetone(&repo, &["put-node", "Host", "'a'", "--prop", "x=1"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["commit", "-m", "one host"])
            .status
            .success()
    );
    let first = {
        let out = acetone(&repo, &["log"]);
        stdout(&out)
            .lines()
            .next()
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .to_string()
    };
    assert!(
        acetone(&repo, &["put-node", "Host", "'b'", "--prop", "x=2"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["commit", "-m", "two hosts"])
            .status
            .success()
    );

    // AT the first commit: one host, in a query whose base is current.
    let out = acetone(
        &repo,
        &[
            "query",
            &format!("MATCH (h:Host) AT '{first}' RETURN count(*) AS n"),
            "--format",
            "csv",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out).trim(), "n\n1");

    // No AT: the base (current) version has two.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (h:Host) RETURN count(*) AS n",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&out).trim(), "n\n2");

    // Unresolvable AT ref: a clean error, not a panic.
    let out = acetone(&repo, &["query", "MATCH (h) AT 'nope' RETURN h"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("cannot resolve"), "{}", stderr(&out));
}

/// Tags as time-travel anchors (acetone-lqq): `--at` and in-language `AT`
/// accept a tag's *short* name — lightweight or annotated — and an annotated
/// tag is peeled to its target commit rather than failing with
/// "object … is a tag, expected a commit".
#[test]
fn query_at_resolves_short_tag_names_and_peels_annotated_tags() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());

    declare(&repo, "Host");
    assert!(
        acetone(&repo, &["put-node", "Host", "'a'", "--prop", "x=1"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["commit", "-m", "one host"])
            .status
            .success()
    );
    let first = git_rev_parse(&repo, "refs/heads/main");
    // A lightweight and an annotated tag on the first commit, made with
    // plain git — exactly how a user would tag an audited state.
    let tag = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-C", repo.to_str().unwrap()])
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("git tag");
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    };
    tag(&["tag", "audit-light", &first]);
    tag(&["tag", "-a", "audit-annot", "-m", "audited", &first]);

    assert!(
        acetone(&repo, &["put-node", "Host", "'b'", "--prop", "x=2"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["commit", "-m", "two hosts"])
            .status
            .success()
    );

    // --at with each tag's short name reads the tagged (one-host) version.
    for name in ["audit-light", "audit-annot"] {
        let out = acetone(
            &repo,
            &[
                "query",
                "MATCH (h:Host) RETURN count(*) AS n",
                "--format",
                "csv",
                "--at",
                name,
            ],
        );
        assert!(out.status.success(), "--at {name}: {}", stderr(&out));
        assert_eq!(stdout(&out).trim(), "n\n1", "--at {name}");
    }

    // The full ref path of the annotated tag peels too (the originally
    // reported failure mode).
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (h:Host) RETURN count(*) AS n",
            "--format",
            "csv",
            "--at",
            "refs/tags/audit-annot",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out).trim(), "n\n1");

    // In-language AT with a short annotated tag name, from a current base.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (h:Host) AT 'audit-annot' RETURN count(*) AS n",
            "--format",
            "csv",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out).trim(), "n\n1");
}

#[test]
fn cypher_write_path_persists_and_stays_consistent() {
    // The Phase 3 loop: declare schema, edit via Cypher, read back in fresh
    // processes (persistence), commit, and fsck (edges_rev/index
    // consistency — the mex.2 acceptance).
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());

    for args in [
        &["declare-label", "Host", "--key", "name"][..],
        &["declare-label", "Software", "--key", "name"][..],
        &["declare-rel-type", "RUNS"][..],
    ] {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{}", stderr(&out));
    }

    // CREATE a node graph.
    let out = acetone(
        &repo,
        &[
            "query",
            "CREATE (a:Host {name: 'web-01', os: 'debian'})-[:RUNS]->(s:Software {name: 'nginx'})",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("2 nodes created, 1 relationship created"));

    // Read it back in a fresh process — proof it persisted.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (h:Host)-[:RUNS]->(x:Software) RETURN h.os AS os, x.name AS sw",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&out).trim(), "os,sw\ndebian,nginx");

    // MERGE is idempotent: the existing node matches, none created.
    let out = acetone(&repo, &["query", "MERGE (h:Host {name: 'web-01'})"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("(no changes)"));
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (h:Host) RETURN count(h) AS n",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&out).trim(), "n\n1");

    // SET then commit; the change survives and the branch advances.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (h:Host {name: 'web-01'}) SET h.os = 'ubuntu'",
        ],
    );
    assert!(stdout(&out).contains("1 property set"));
    assert!(
        acetone(&repo, &["commit", "-m", "seed via cypher"])
            .status
            .success()
    );
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (h:Host) RETURN h.os AS os",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&out).trim(), "os\nubuntu");

    // DETACH DELETE the whole graph (every node and its edges).
    let out = acetone(&repo, &["query", "MATCH (n) DETACH DELETE n"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("2 nodes deleted"));
    assert!(stdout(&out).contains("1 relationship deleted"));
    let out = acetone(
        &repo,
        &["query", "MATCH (n) RETURN count(n) AS n", "--format", "csv"],
    );
    assert_eq!(stdout(&out).trim(), "n\n0");
    // The relationship went too — edges_rev must stay consistent.
    let out = acetone(&repo, &["fsck"]);
    assert!(out.status.success(), "fsck after writes: {}", stderr(&out));
    assert!(stdout(&out).contains("fsck: clean"));
}

#[test]
fn cypher_write_handles_composite_keys_and_value_types() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    // A composite (two-column) key and varied property types.
    let out = acetone(
        &repo,
        &["declare-label", "Reading", "--key", "sensor", "--key", "at"],
    );
    assert!(out.status.success(), "{}", stderr(&out));

    let out = acetone(
        &repo,
        &[
            "query",
            "CREATE (:Reading {sensor: 'temp', at: 1720000000, celsius: 21.5, ok: true, tags: ['a', 'b']})",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("1 node created"));

    // Read back by matching on the composite key, in a fresh process.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (r:Reading {sensor: 'temp', at: 1720000000}) \
             RETURN r.celsius AS c, r.ok AS ok, size(r.tags) AS n",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&out).trim(), "c,ok,n\n21.5,true,2");
    assert!(acetone(&repo, &["fsck"]).status.success());
}

#[test]
fn cypher_writes_enforce_schema_constraints() {
    // mex.3: identity, existence and UNIQUE constraints (spec §2,
    // Invariant #3) are enforced on the write path.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    let out = acetone(
        &repo,
        &[
            "declare-label",
            "Host",
            "--key",
            "name",
            "--require",
            "os",
            "--unique",
            "ip",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));

    // A well-formed node persists.
    let out = acetone(
        &repo,
        &[
            "query",
            "CREATE (:Host {name: 'a', os: 'debian', ip: '10.0.0.1'})",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));

    // CREATE of an existing key is a conflict (Invariant #3); MERGE upserts.
    let out = acetone(
        &repo,
        &[
            "query",
            "CREATE (:Host {name: 'a', os: 'x', ip: '10.0.0.9'})",
        ],
    );
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("conflicts with an existing node"),
        "{}",
        stderr(&out)
    );
    let out = acetone(&repo, &["query", "MERGE (h:Host {name: 'a'})"]);
    assert!(out.status.success(), "{}", stderr(&out));

    // Missing a required property.
    let out = acetone(
        &repo,
        &["query", "CREATE (:Host {name: 'b', ip: '10.0.0.2'})"],
    );
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("missing required property"),
        "{}",
        stderr(&out)
    );

    // UNIQUE violation on a non-key property.
    let out = acetone(
        &repo,
        &[
            "query",
            "CREATE (:Host {name: 'c', os: 'y', ip: '10.0.0.1'})",
        ],
    );
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("shared by 2 nodes: \"Host\" [\"a\"], \"Host\" [\"c\"]"),
        "{}",
        stderr(&out)
    );

    // Key immutability, caught at persist even when the bind-time gate
    // cannot (an unlabelled MATCH target).
    let out = acetone(&repo, &["query", "MATCH (n) SET n.name = 'renamed'"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("must not change the key property"),
        "{}",
        stderr(&out)
    );

    // None of the failed writes touched the graph: still one host.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (h:Host) RETURN count(h) AS n",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&out).trim(), "n\n1");
    assert!(acetone(&repo, &["fsck"]).status.success());

    // Delete-plus-create in one statement (the sanctioned rekey path): the
    // deleted node's key and UNIQUE value are freed within the transaction,
    // so re-using them is not a false conflict.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (n:Host {name:'a'}) DELETE n \
             CREATE (:Host {name:'a', os:'x', ip:'10.0.0.1'})",
        ],
    );
    assert!(
        out.status.success(),
        "delete-plus-create must not false-conflict: {}",
        stderr(&out)
    );
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (h:Host) RETURN h.os AS os",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&out).trim(), "os\nx");
    assert!(acetone(&repo, &["fsck"]).status.success());
}

#[test]
fn diff_command_shows_classified_changes() {
    // acetone-14c.1: the graph-level diff between two versions.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    for args in [
        &["declare-label", "Host", "--key", "name"][..],
        &["declare-rel-type", "RUNS"][..],
    ] {
        assert!(acetone(&repo, args).status.success());
    }
    assert!(
        acetone(
            &repo,
            &[
                "query",
                "CREATE (:Host {name:'a'})-[:RUNS]->(:Host {name:'b'})"
            ],
        )
        .status
        .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "v1"]).status.success());
    let log = acetone(&repo, &["log"]);
    let v1 = stdout(&log)
        .lines()
        .next()
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .to_string();

    assert!(
        acetone(
            &repo,
            &["query", "MATCH (h:Host {name:'a'}) SET h.os = 'linux'"]
        )
        .status
        .success()
    );
    assert!(
        acetone(&repo, &["query", "CREATE (:Host {name:'c'})"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "v2"]).status.success());

    let out = acetone(&repo, &["diff", &v1, "main"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("~ node \"Host\" [\"a\"]"), "modified: {text}");
    assert!(text.contains("+ node \"Host\" [\"c\"]"), "added: {text}");
    // The unchanged edge and node b do not appear.
    assert!(!text.contains("\"b\""), "b unchanged: {text}");

    // A version against itself: no changes.
    let out = acetone(&repo, &["diff", "main", "main"]);
    assert_eq!(stdout(&out).trim(), "(no changes)");
}

#[test]
fn rekey_command_changes_a_nodes_identity() {
    // mex.4: a key change is a delete-plus-create in one commit; SET cannot
    // change a key, rekey is the sanctioned path.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    for args in [
        &["declare-label", "Host", "--key", "name"][..],
        &["declare-label", "Software", "--key", "name"][..],
        &["declare-rel-type", "RUNS"][..],
    ] {
        assert!(acetone(&repo, args).status.success());
    }
    let out = acetone(
        &repo,
        &[
            "query",
            "CREATE (:Host {name:'old-01', os:'debian'})-[:RUNS]->(:Software {name:'nginx'})",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());

    // Rekey.
    let out = acetone(
        &repo,
        &["rekey", "Host", "'old-01'", "'web-01'", "-m", "rename"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("rekeyed"));

    // Old key gone, new key carries the property and the edge.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (h:Host) RETURN h.name AS n, h.os AS os",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&out).trim(), "n,os\nweb-01,debian");
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (:Host {name:'web-01'})-[:RUNS]->(s) RETURN s.name AS s",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&out).trim(), "s\nnginx");
    assert!(acetone(&repo, &["fsck"]).status.success());
}

#[test]
fn a_write_that_cannot_persist_leaves_the_workspace_untouched() {
    // A CREATE whose node identity cannot be derived (no declared key)
    // fails, and the workspace is not partially advanced (atomicity).
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    // Schemaless repo: CREATE cannot derive identity.
    let out = acetone(&repo, &["query", "CREATE (a:Host {name: 'x'})"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("none of the labels") && stderr(&out).contains("declares a key"),
        "{}",
        stderr(&out)
    );
    // Workspace unchanged: still empty and clean.
    let out = acetone(&repo, &["status"]);
    assert!(stdout(&out).contains("workspace: clean"));
    assert!(stdout(&out).contains("nodes: 0, edges: 0"));
}

/// The "committed <hex>" line's hash.
fn commit_hex(output: &Output) -> String {
    stdout(output)
        .lines()
        .next()
        .unwrap()
        .strip_prefix("committed ")
        .expect("commit line")
        .trim()
        .to_string()
}

#[test]
fn call_history_procedures_run_through_the_query_path() {
    // acetone-8c3: CALL acetone.log/diff execute via the shared provider
    // seam, reading the same Repository history the CLI commands do.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["put-node", "N", "1"]).status.success());
    let c1 = commit_hex(&acetone(&repo, &["commit", "-m", "first"]));
    assert!(acetone(&repo, &["put-node", "N", "2"]).status.success());
    let c2 = commit_hex(&acetone(&repo, &["commit", "-m", "second"]));

    // Standalone CALL with no YIELD projects the declared columns.
    let out = acetone(&repo, &["query", "CALL acetone.log()", "--format", "csv"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("commit,subject"), "{text}");
    assert!(text.contains("second") && text.contains("first"), "{text}");

    // CALL acetone.diff reads the same Repository::diff as `acetone diff`:
    // node 2 was added between the two commits.
    let query =
        format!("CALL acetone.diff('{c1}', '{c2}') YIELD kind, key RETURN kind, key ORDER BY key");
    let out = acetone(&repo, &["query", &query, "--format", "csv"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("added"), "{text}");
    assert!(text.contains("[2]"), "{text}");

    // acetone.conflicts() runs cleanly and yields nothing when no merge is
    // in progress.
    let out = acetone(
        &repo,
        &["query", "CALL acetone.conflicts() YIELD key RETURN key"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("0 rows"), "{}", stdout(&out));
}

#[test]
fn call_diff_yields_a_queryable_virtual_graph() {
    // acetone-14c.1: CALL acetone.diff YIELD node returns the changed nodes as
    // virtual values labelled _Added/_Removed/_Modified, queryable in Cypher.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='alice'"])
            .status
            .success()
    );
    let c1 = commit_hex(&acetone(&repo, &["commit", "-m", "first"]));
    assert!(
        acetone(&repo, &["put-node", "N", "2", "--prop", "name='bob'"])
            .status
            .success()
    );
    let c2 = commit_hex(&acetone(&repo, &["commit", "-m", "second"]));

    // The added node is a virtual :_Added node carrying its real label and
    // both key (id) and record (name) properties.
    let query = format!(
        "CALL acetone.diff('{c1}', '{c2}') YIELD node \
         WHERE '_Added' IN labels(node) RETURN node.id AS id, node.name AS name"
    );
    let out = acetone(&repo, &["query", &query, "--format", "csv"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("id,name"), "{text}");
    assert!(text.contains("2,bob"), "{text}");
    // The unchanged/added node 1 is not _Added here (only 2 was added).
    assert!(!text.contains("1,alice"), "{text}");
}

#[test]
fn call_blame_attributes_node_changes_to_commits() {
    // acetone-14c.6: CALL acetone.blame(label, key) lists the commits that
    // changed a node, newest first, skipping unrelated commits.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='alice'"])
            .status
            .success()
    );
    let c1 = commit_hex(&acetone(&repo, &["commit", "-m", "add 1"]));
    assert!(acetone(&repo, &["put-node", "N", "2"]).status.success());
    let _c2 = commit_hex(&acetone(&repo, &["commit", "-m", "add 2"]));
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='alice2'"])
            .status
            .success()
    );
    let c3 = commit_hex(&acetone(&repo, &["commit", "-m", "rename 1"]));

    let out = acetone(
        &repo,
        &[
            "query",
            "CALL acetone.blame('N', 1) YIELD commit RETURN commit",
            "--format",
            "csv",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    // Both the rename (c3) and the add (c1) touched node 1; c2 did not.
    assert!(text.contains(&c3), "{text}");
    assert!(text.contains(&c1), "{text}");
    // c3 (newest) appears before c1.
    let pos3 = text.find(&c3).unwrap();
    let pos1 = text.find(&c1).unwrap();
    assert!(pos3 < pos1, "blame must be newest-first: {text}");
}

#[test]
fn call_blame_errors_on_composite_key_arity_mismatch() {
    // acetone-596: one value for a key of two must fail with an actionable
    // error, not silently return an empty result.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(
            &repo,
            &["declare-label", "Reading", "--key", "sensor", "--key", "at"]
        )
        .status
        .success()
    );
    let out = acetone(
        &repo,
        &[
            "query",
            "CALL acetone.blame('Reading', 1) YIELD commit RETURN commit",
        ],
    );
    assert!(
        !out.status.success(),
        "blame with the wrong key arity must fail loudly, not return empty"
    );
    let err = stderr(&out);
    assert!(
        err.contains("Reading") && err.contains('2') && err.contains("one value per key column"),
        "error must name the label, the declared arity and the fix: {err}"
    );
}

#[test]
fn merge_conflict_resolve_and_complete() {
    // acetone-14c.4a: a conflicted merge enters merge-in-progress; resolve
    // picks a side; commit completes it as a two-parent merge.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='base'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "base"]).status.success());
    assert!(acetone(&repo, &["branch", "other"]).status.success());
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='ours'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "ours"]).status.success());
    assert!(acetone(&repo, &["checkout", "other"]).status.success());
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='theirs'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "theirs"]).status.success());
    assert!(acetone(&repo, &["checkout", "main"]).status.success());

    // The merge conflicts and exits non-zero, entering merge-in-progress.
    let out = acetone(&repo, &["merge", "other", "-m", "merge"]);
    assert!(!out.status.success());
    assert!(stdout(&out).contains("1 conflict"), "{}", stdout(&out));

    // Status reports the in-progress merge; commit refuses.
    assert!(stdout(&acetone(&repo, &["status"])).contains("merge: in progress"));
    let premature = acetone(&repo, &["commit", "-m", "no"]);
    assert!(!premature.status.success());
    assert!(stderr(&premature).contains("unresolved conflict"));

    // Resolve to theirs, then commit completes the merge.
    assert!(
        acetone(&repo, &["resolve", "--all-theirs"])
            .status
            .success()
    );
    let done = acetone(&repo, &["commit", "-m", "merge done"]);
    assert!(done.status.success(), "{}", stderr(&done));

    // The chosen value survived; the workspace is clean and fsck passes.
    let q = acetone(
        &repo,
        &[
            "query",
            "MATCH (n:N) RETURN n.name AS name",
            "--format",
            "csv",
        ],
    );
    assert!(stdout(&q).contains("theirs"), "{}", stdout(&q));
    assert!(stdout(&acetone(&repo, &["status"])).contains("workspace: clean"));
    assert!(acetone(&repo, &["fsck"]).status.success());
}

#[test]
fn call_conflicts_exposes_the_merge_conflicts() {
    // acetone-14c.4b: CALL acetone.conflicts() yields the conflicting entities
    // and the _Conflict virtual subgraph during a merge in progress.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='base'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "base"]).status.success());
    assert!(acetone(&repo, &["branch", "other"]).status.success());
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='ours'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "ours"]).status.success());
    assert!(acetone(&repo, &["checkout", "other"]).status.success());
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='theirs'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "theirs"]).status.success());
    assert!(acetone(&repo, &["checkout", "main"]).status.success());
    let _ = acetone(&repo, &["merge", "other", "-m", "merge"]); // conflicts

    // The conflict is reported with its label and key.
    let rows = acetone(
        &repo,
        &[
            "query",
            "CALL acetone.conflicts() YIELD label, key RETURN label, key",
            "--format",
            "csv",
        ],
    );
    assert!(stdout(&rows).contains("N"), "{}", stdout(&rows));

    // The _Conflict virtual node carries ours' value.
    let node = acetone(
        &repo,
        &[
            "query",
            "CALL acetone.conflicts() YIELD node \
             WHERE '_Conflict' IN labels(node) RETURN node.name AS name",
            "--format",
            "csv",
        ],
    );
    assert!(stdout(&node).contains("ours"), "{}", stdout(&node));

    // After completing the merge, there are no conflicts.
    assert!(acetone(&repo, &["resolve", "--all-ours"]).status.success());
    assert!(acetone(&repo, &["commit", "-m", "done"]).status.success());
    let none = acetone(
        &repo,
        &[
            "query",
            "CALL acetone.conflicts() YIELD label RETURN count(*) AS n",
            "--format",
            "csv",
        ],
    );
    assert!(stdout(&none).contains("\n0"), "{}", stdout(&none));
}

#[test]
fn call_conflicts_surfaces_base_ours_theirs_side_by_side() {
    // acetone-s7d: a per-property conflict yields base/ours/theirs values in one
    // call, so the three-way is visible without three hand-written AT queries.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    // Distinct sentinels (not equal to the column names) so the positional
    // assertion is unambiguous and catches an ours/theirs transposition.
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='basev'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "base"]).status.success());
    assert!(acetone(&repo, &["branch", "other"]).status.success());
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='oursv'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "ours"]).status.success());
    assert!(acetone(&repo, &["checkout", "other"]).status.success());
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='theirsv'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "theirs"]).status.success());
    assert!(acetone(&repo, &["checkout", "main"]).status.success());
    let _ = acetone(&repo, &["merge", "other", "-m", "merge"]); // conflicts

    let rows = acetone(
        &repo,
        &[
            "query",
            "CALL acetone.conflicts() YIELD property, base, ours, theirs \
             RETURN property, base, ours, theirs",
            "--format",
            "csv",
        ],
    );
    let text = stdout(&rows);
    // The conflicted property and all three sides, in the right columns.
    assert!(
        text.contains("name,basev,oursv,theirsv"),
        "three-way values in one row, correctly ordered: {text}"
    );
}

#[test]
fn branches_that_merged_each_other_are_asked_again_about_what_they_disagree_on() {
    // acetone-dxhx.16: each branch merged the other and kept its own `name`,
    // so the two common ancestors disagree on it. On `size` only `main` had
    // changed anything, and that value is the base.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    let run = |args: &[&str]| {
        let output = acetone(&repo, args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        output
    };
    let commit = |branch: &str, props: &[&str]| {
        run(&["checkout", branch]);
        let mut args = vec!["put-node", "N", "1"];
        args.extend(props.iter().flat_map(|prop| ["--prop", prop]));
        run(&args);
        run(&["commit", "-m", "edit"]);
    };
    run(&["declare-label", "N", "--key", "id"]);
    run(&["put-node", "N", "1", "--prop", "name='old'"]);
    run(&["commit", "-m", "base"]);
    run(&["branch", "side"]);
    commit("main", &["name='m'", "size='s'"]);
    commit("side", &["name='t'"]);
    run(&["branch", "main-was", "main"]);
    for (branch, other) in [("main", "side"), ("side", "main-was")] {
        run(&["checkout", branch]);
        assert!(
            !acetone(&repo, &["merge", other, "-m", "x"])
                .status
                .success()
        );
        run(&["resolve", "--all-ours"]);
        run(&["commit", "-m", "x"]);
    }
    commit("main", &["name='m'", "size='m2'"]);
    commit("side", &["name='t'", "size='t2'"]);

    let merge = acetone(&repo, &["merge", "main", "-m", "again"]);
    assert!(!merge.status.success());
    let text = stdout(&merge);
    assert!(text.contains("merge produced 2 conflict(s)"), "{text}");
    let text = stdout(&run(&["status"]));
    assert!(text.contains("2 conflict(s) to resolve"), "{text}");
    let rows = run(&[
        "query",
        "CALL acetone.conflicts() YIELD property, base, ours, theirs \
         RETURN property, base, ours, theirs ORDER BY property",
        "--format",
        "json",
    ]);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&rows)).expect("json");
    assert_eq!(
        rows,
        serde_json::json!([
            {"property": "name", "base": null, "ours": "t", "theirs": "m"},
            {"property": "size", "base": "s", "ours": "t2", "theirs": "m2"},
        ])
    );
}

#[test]
fn conflicts_node_falls_back_to_theirs_when_ours_deleted() {
    // acetone-14c.4b: the _Conflict node shows ours' value, but when ours
    // deleted the node (delete-vs-modify), it falls back to theirs'.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='base'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "base"]).status.success());
    assert!(acetone(&repo, &["branch", "other"]).status.success());
    // theirs modifies the node.
    assert!(acetone(&repo, &["checkout", "other"]).status.success());
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='theirs'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "theirs"]).status.success());
    // ours deletes the node.
    assert!(acetone(&repo, &["checkout", "main"]).status.success());
    assert!(
        acetone(&repo, &["query", "MATCH (n:N {id: 1}) DELETE n"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["commit", "-m", "ours deletes"])
            .status
            .success()
    );
    let _ = acetone(&repo, &["merge", "other", "-m", "merge"]); // conflicts

    // ours has no node, so the _Conflict node carries theirs' value.
    let out = acetone(
        &repo,
        &[
            "query",
            "CALL acetone.conflicts() YIELD node \
             WHERE '_Conflict' IN labels(node) RETURN node.name AS name",
            "--format",
            "csv",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("theirs"), "{}", stdout(&out));
}

#[test]
fn resolution_left_violations_surface_through_resolve_conflicts_and_commit() {
    // acetone-jm8 (the PR #178 gap): a merge carrying a property cell conflict
    // AND a latent dangling edge (theirs DETACH DELETEs the endpoint, ours
    // adds the edge) reports only the cell conflict at merge time — ADR-0016's
    // single-class outcome. Once `resolve --all-theirs` clears the cell
    // conflict, the dangling edge must stop being silent: it surfaces in
    // resolve's output, in `status`, via CALL acetone.conflicts() (the `kind`
    // column, ADR-0058), and the commit refusal names the edge.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["declare-rel-type", "R"]).status.success());
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "v='base'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["put-node", "N", "2"]).status.success());
    assert!(acetone(&repo, &["commit", "-m", "base"]).status.success());
    assert!(acetone(&repo, &["branch", "other"]).status.success());
    // ours: add the edge 1->2 and set v (one side of the cell conflict).
    assert!(
        acetone(&repo, &["put-edge", "N", "1", "R", "N", "2"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "v='ours'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "ours"]).status.success());
    // theirs: DETACH DELETE node 2 and set v (the other side).
    assert!(acetone(&repo, &["checkout", "other"]).status.success());
    assert!(
        acetone(&repo, &["query", "MATCH (n:N {id: 2}) DETACH DELETE n"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "v='theirs'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "theirs"]).status.success());
    assert!(acetone(&repo, &["checkout", "main"]).status.success());

    // Merge: the cell conflict alone is reported (ADR-0016 — cell conflicts
    // short-circuit before the merged graph exists to validate).
    let merge = acetone(&repo, &["merge", "other", "-m", "merge other"]);
    assert!(!merge.status.success());
    let text = stdout(&merge);
    assert!(text.contains("conflict"), "{text}");
    assert!(
        !text.contains("dangling"),
        "merge time reports cell conflicts only (ADR-0016): {text}"
    );

    // Resolving to theirs clears the cell conflict but leaves the dangling
    // edge — resolve must say so instead of "run `acetone commit`".
    let resolve = acetone(&repo, &["resolve", "--all-theirs"]);
    assert!(resolve.status.success(), "{}", stderr(&resolve));
    let text = stdout(&resolve);
    assert!(
        text.contains("graph-level violation") && text.contains("dangling relationship"),
        "resolve must surface the violation it left: {text}"
    );

    // The violation is structured conflict data: acetone.conflicts yields it
    // with kind/label/property naming the class, relationship and absent end.
    let rows = acetone(
        &repo,
        &[
            "query",
            "CALL acetone.conflicts() YIELD kind, label, key, property \
             RETURN kind, label, key, property",
            "--format",
            "csv",
        ],
    );
    assert!(rows.status.success(), "{}", stderr(&rows));
    let text = stdout(&rows);
    assert!(
        text.contains("dangling-edge") && text.contains("dst"),
        "acetone.conflicts must yield the violation row: {text}"
    );

    // status flags the merge as blocked on a graph-level violation.
    let status = acetone(&repo, &["status"]);
    assert!(
        stdout(&status).contains("graph-level violation"),
        "{}",
        stdout(&status)
    );

    // Completion refuses, naming the dangling relationship and its absent
    // endpoint — not an anonymous refusal only fsck can explain.
    let commit = acetone(&repo, &["commit", "-m", "finish"]);
    assert!(!commit.status.success());
    let text = stderr(&commit);
    assert!(
        text.contains("dangling relationship") && text.contains("\"N\" [2]"),
        "the refusal must name the violation: {text}"
    );

    // Repair (restore the endpoint) and complete; the graph is fsck-clean.
    assert!(acetone(&repo, &["put-node", "N", "2"]).status.success());
    let done = acetone(&repo, &["commit", "-m", "merge other"]);
    assert!(done.status.success(), "{}", stderr(&done));
    assert!(acetone(&repo, &["fsck"]).status.success());
}

#[test]
fn merge_conflict_resolved_by_ordinary_write() {
    // acetone-14c.4c: a conflict can be resolved by writing a custom merged
    // value (not just picking a side), then commit completes the merge.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='base'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "base"]).status.success());
    assert!(acetone(&repo, &["branch", "other"]).status.success());
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='ours'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "ours"]).status.success());
    assert!(acetone(&repo, &["checkout", "other"]).status.success());
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='theirs'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "theirs"]).status.success());
    assert!(acetone(&repo, &["checkout", "main"]).status.success());
    let _ = acetone(&repo, &["merge", "other", "-m", "merge"]);

    // Resolve by writing a hand-merged value.
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='merged'"])
            .status
            .success()
    );
    assert!(stdout(&acetone(&repo, &["status"])).contains("all conflicts resolved"));
    assert!(acetone(&repo, &["commit", "-m", "done"]).status.success());
    let q = acetone(
        &repo,
        &[
            "query",
            "MATCH (n:N) RETURN n.name AS name",
            "--format",
            "csv",
        ],
    );
    assert!(stdout(&q).contains("merged"), "{}", stdout(&q));
}

/// Mid-merge, with `a` and `b` conflicted on a node and on a relationship.
fn repo_with_two_property_conflicts(repo: &Path) {
    assert!(init(repo).status.success());
    let run = |args: &[&str]| {
        let out = acetone(repo, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    };
    let set = |side: &str| {
        run(&[
            "query",
            &format!(
                "MATCH (p:P {{id: 1}})-[r:R]->(:P) \
                 SET p.a = '{side}-a', p.b = '{side}-b', r.a = '{side}-a', r.b = '{side}-b'"
            ),
        ]);
        run(&["commit", "-m", side]);
    };
    run(&["declare-label", "P", "--key", "id"]);
    run(&["declare-rel-type", "R"]);
    run(&["query", "CREATE (:P {id: 1})-[:R]->(:P {id: 2})"]);
    set("base");
    run(&["branch", "other"]);
    set("ours");
    run(&["checkout", "other"]);
    set("theirs");
    run(&["checkout", "main"]);
    assert!(!acetone(repo, &["merge", "other"]).status.success());
    assert!(stdout(&acetone(repo, &["status"])).contains("4 conflict(s)"));
}

#[test]
fn set_and_remove_resolve_only_the_properties_they_name() {
    // acetone-dxhx.1: resolving `a` used to drop the conflict on `b`, and the
    // commit then lost both sides' value of `b`.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    repo_with_two_property_conflicts(&repo);
    let q = |cypher: &str| {
        let out = acetone(&repo, &["query", cypher]);
        assert!(out.status.success(), "{cypher}: {}", stderr(&out));
    };
    let status = || stdout(&acetone(&repo, &["status"]));

    // An unrelated property settles nothing.
    q("MATCH (p:P {id: 1}) SET p.c = 1");
    assert!(status().contains("4 conflict(s)"), "{}", status());
    q("MATCH (p:P {id: 1}) SET p.a = 'resolved'");
    assert!(status().contains("3 conflict(s)"), "{}", status());
    // `a` is already absent from the merged relationship: REMOVE still
    // decides it.
    q("MATCH (:P {id: 1})-[r:R]->() REMOVE r.a");
    assert!(status().contains("2 conflict(s)"), "{}", status());

    assert!(!acetone(&repo, &["commit", "-m", "no"]).status.success());
    let left = acetone(
        &repo,
        &[
            "query",
            "--format",
            "csv",
            "CALL acetone.conflicts() YIELD label, property RETURN label, property ORDER BY label",
        ],
    );
    let left = stdout(&left);
    assert!(left.contains("P,b") && left.contains("R,b"), "{left}");
    assert!(!left.contains(",a"), "{left}");

    q("MATCH (p:P {id: 1}) SET p += {b: null}");
    q("MATCH (:P {id: 1})-[r:R]->() SET r.b = 'kept'");
    assert!(status().contains("all conflicts resolved"), "{}", status());
    assert!(acetone(&repo, &["commit", "-m", "done"]).status.success());
    let out = acetone(
        &repo,
        &[
            "query",
            "--format",
            "json",
            "MATCH (p:P {id: 1})-[r:R]->() RETURN p.a, p.b, r.a, r.b",
        ],
    );
    let row = r#"{"p.a": "resolved", "p.b": null, "r.a": null, "r.b": "kept"}"#;
    assert!(stdout(&out).contains(row), "{}", stdout(&out));
}

#[test]
fn replacing_a_whole_map_or_deleting_resolves_every_property() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    repo_with_two_property_conflicts(&repo);
    let q = |cypher: &str| {
        let out = acetone(&repo, &["query", cypher]);
        assert!(out.status.success(), "{cypher}: {}", stderr(&out));
    };
    let status = || stdout(&acetone(&repo, &["status"]));
    q("MATCH (:P {id: 1})-[r:R]->() SET r = {}");
    assert!(status().contains("2 conflict(s)"), "{}", status());
    q("MATCH (p:P {id: 1}) DETACH DELETE p");
    assert!(status().contains("all conflicts resolved"), "{}", status());
}

#[test]
fn merge_renders_edge_and_schema_conflicts() {
    // acetone-5fh: the CLI's conflict rendering for the Edges and Schema maps
    // (`render_conflict`) had no coverage — only node conflicts were ever
    // printed. Build a merge that conflicts on an edge property AND a schema
    // entry, and assert both render as their own line.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["declare-rel-type", "R"]).status.success());
    assert!(acetone(&repo, &["put-node", "N", "1"]).status.success());
    assert!(acetone(&repo, &["put-node", "N", "2"]).status.success());
    assert!(
        acetone(&repo, &["put-edge", "N", "1", "R", "N", "2"])
            .status
            .success()
    );
    let out = acetone(
        &repo,
        &["query", "MATCH (:N {id: 1})-[r:R]->(:N) SET r.w = 0"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(acetone(&repo, &["commit", "-m", "base"]).status.success());
    assert!(acetone(&repo, &["branch", "other"]).status.success());

    // ours: edge w=1 and label X keyed on `a`.
    let out = acetone(
        &repo,
        &["query", "MATCH (:N {id: 1})-[r:R]->(:N) SET r.w = 1"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        acetone(&repo, &["declare-label", "X", "--key", "a"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "ours"]).status.success());

    // theirs: edge w=2 and label X keyed on `b`.
    assert!(acetone(&repo, &["checkout", "other"]).status.success());
    let out = acetone(
        &repo,
        &["query", "MATCH (:N {id: 1})-[r:R]->(:N) SET r.w = 2"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        acetone(&repo, &["declare-label", "X", "--key", "b"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "theirs"]).status.success());
    assert!(acetone(&repo, &["checkout", "main"]).status.success());

    let out = acetone(&repo, &["merge", "other", "-m", "merge"]);
    assert!(!out.status.success(), "the merge must conflict");
    let text = stdout(&out);
    assert!(text.contains("2 conflict(s)"), "{text}");
    // The schema conflict renders as a schema line (hex key — schema keys
    // have no friendly decoding).
    assert!(text.contains("schema "), "{text}");
    // The edge conflict renders as an edge line naming the diverged property.
    assert!(text.contains("edge "), "{text}");
    assert!(text.contains("property \"w\""), "{text}");

    // The escape hatch backs the merge out cleanly.
    let out = acetone(&repo, &["merge", "--abort"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&acetone(&repo, &["status"])).contains("workspace: clean"));
}

/// acetone-c8b: the shell must run write queries through the transactional
/// write path (advancing the workspace), not silently execute only the read
/// side and discard the mutation.
#[test]
fn shell_persists_write_queries() {
    use std::io::Write;
    use std::process::Stdio;

    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    // A keyed label so a Cypher SET can identify the node (Invariant #3).
    let out = acetone(&repo, &["declare-label", "Host", "--key", "name"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = acetone(
        &repo,
        &["put-node", "Host", "'web1'", "--prop", "os='debian'"],
    );
    assert!(out.status.success(), "{}", stderr(&out));

    // Drive the shell over stdin: a SET write, then EOF (stdin closed).
    let bin = env!("CARGO_BIN_EXE_acetone");
    let mut child = std::process::Command::new(bin)
        .args(["--repo", repo.to_str().unwrap(), "shell"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn acetone shell");
    {
        let mut stdin = child.stdin.take().expect("stdin piped");
        stdin
            .write_all(b"MATCH (h:Host {name: 'web1'}) SET h.os = 'ubuntu';\n")
            .expect("write query");
    } // stdin dropped -> EOF -> shell exits
    let shell_out = child.wait_with_output().expect("wait");
    assert!(
        shell_out.status.success(),
        "shell exit: {}",
        String::from_utf8_lossy(&shell_out.stderr)
    );

    // The write must have advanced the workspace: a fresh read sees 'ubuntu'.
    let out = acetone(&repo, &["query", "MATCH (h:Host) RETURN h.os"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("ubuntu"),
        "shell write was discarded; query output: {text}"
    );
    assert!(!text.contains("debian"), "old value still present: {text}");
}

/// acetone-8yn (U11): CREATE must not silently overwrite an existing edge or
/// collapse parallel edges (v0.1 has no query-reachable discriminator, ADR-0030).
/// MERGE (upsert) and SET (modify) on an existing edge still work.
#[test]
fn create_of_a_duplicate_edge_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "Host", "--key", "name"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["declare-rel-type", "RUNS"])
            .status
            .success()
    );

    // Create two nodes and an edge between them.
    let out = acetone(
        &repo,
        &[
            "query",
            "CREATE (a:Host {name:'a'})-[:RUNS]->(b:Host {name:'b'})",
        ],
    );
    assert!(out.status.success(), "initial create: {}", stderr(&out));

    // Re-creating the same edge over the matched nodes is rejected.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (a:Host {name:'a'}), (b:Host {name:'b'}) CREATE (a)-[:RUNS]->(b)",
        ],
    );
    assert!(
        !out.status.success(),
        "duplicate edge CREATE must fail, but it succeeded"
    );
    assert!(
        stderr(&out).contains("existing relationship"),
        "expected a duplicate-edge error, got: {}",
        stderr(&out)
    );

    // Two parallel CREATEs in one statement collapse — also rejected.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (a:Host {name:'a'}), (b:Host {name:'b'}) \
             CREATE (a)-[:RUNS]->(b), (a)-[:RUNS]->(b)",
        ],
    );
    assert!(!out.status.success(), "parallel edge CREATE must fail");

    // MERGE of the existing edge is an upsert (matches) — still works.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (a:Host {name:'a'}), (b:Host {name:'b'}) MERGE (a)-[:RUNS]->(b)",
        ],
    );
    assert!(
        out.status.success(),
        "MERGE of an existing edge must succeed: {}",
        stderr(&out)
    );

    // SET on the matched edge modifies it — still works.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (a:Host {name:'a'})-[r:RUNS]->(b:Host {name:'b'}) SET r.weight = 5",
        ],
    );
    assert!(
        out.status.success(),
        "SET on a matched edge must succeed: {}",
        stderr(&out)
    );

    // DELETE then re-CREATE the same edge in one statement frees the key — allowed.
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (a:Host {name:'a'})-[r:RUNS]->(b:Host {name:'b'}) \
             DELETE r CREATE (a)-[:RUNS]->(b)",
        ],
    );
    assert!(
        out.status.success(),
        "delete-then-recreate must succeed: {}",
        stderr(&out)
    );

    // A self-loop is a distinct edge and creates fine; a duplicate self-loop is
    // rejected like any other duplicate.
    let out = acetone(
        &repo,
        &["query", "MATCH (a:Host {name:'a'}) CREATE (a)-[:RUNS]->(a)"],
    );
    assert!(out.status.success(), "self-loop create: {}", stderr(&out));
    let out = acetone(
        &repo,
        &["query", "MATCH (a:Host {name:'a'}) CREATE (a)-[:RUNS]->(a)"],
    );
    assert!(
        !out.status.success(),
        "duplicate self-loop must be rejected"
    );
}

/// acetone-do1: --version must report the real crate version, not the 0.0.1
/// placeholder (the tagged binary must not claim to be 0.0.1).
#[test]
fn version_flag_reports_the_crate_version() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_acetone"))
        .arg("--version")
        .output()
        .expect("run --version");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(env!("CARGO_PKG_VERSION")),
        "--version output {text:?} should contain the crate version {}",
        env!("CARGO_PKG_VERSION")
    );
    assert!(
        !text.contains("0.0.1"),
        "--version must not report the 0.0.1 placeholder: {text:?}"
    );
}

/// acetone-do1: help text must not contradict the shipped behaviour (merge
/// conflict resolution exists; the shell has no :diff).
#[test]
fn help_text_matches_shipped_behaviour() {
    let bin = env!("CARGO_BIN_EXE_acetone");
    let merge = std::process::Command::new(bin)
        .args(["merge", "--help"])
        .output()
        .expect("merge --help");
    let merge_text = String::from_utf8_lossy(&merge.stdout);
    assert!(
        !merge_text.contains("not yet available"),
        "merge --help still claims conflict resolution is unavailable"
    );
    assert!(
        merge_text.contains("resolve"),
        "merge --help should mention `acetone resolve`"
    );

    let shell = std::process::Command::new(bin)
        .args(["shell", "--help"])
        .output()
        .expect("shell --help");
    assert!(
        !String::from_utf8_lossy(&shell.stdout).contains(":diff"),
        "shell --help still promises a :diff that does not exist"
    );
}

/// A no-flag `migrate` must re-chunk under the repo's *current* parameters, so
/// it leaves every commit hash unchanged (history-independence) rather than
/// silently imposing a different chunk profile. Regression test for the
/// migrate-defaults foot-gun (acetone-7bn.7 review).
#[test]
fn migrate_with_no_flags_preserves_history() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = dir.path();
    assert!(init(repo).status.success(), "init");
    declare(repo, "Host");
    assert!(
        acetone(
            repo,
            &["put-node", "Host", "'web-01'", "--prop", "os='linux'"]
        )
        .status
        .success(),
        "put-node"
    );
    assert!(
        acetone(repo, &["commit", "-m", "seed"]).status.success(),
        "commit"
    );

    let log_before = stdout(&acetone(repo, &["log"]));

    let migrated = acetone(repo, &["migrate"]);
    assert!(migrated.status.success(), "no-flag migrate should succeed");
    assert_eq!(stdout(&migrated), "migrate: nothing to change\n");

    let log_after = stdout(&acetone(repo, &["log"]));
    assert_eq!(
        log_before, log_after,
        "no-flag migrate changed the history/hashes; it must preserve the current chunk profile"
    );
    // And integrity still holds.
    assert!(
        acetone(repo, &["fsck"]).status.success(),
        "fsck after no-flag migrate"
    );
}

/// acetone-dxhx.4 (ADR-0097): `migrate` names the worktree in its way, says
/// where it kept the old history, and the commands the manual gives read it,
/// go back to it and delete it.
#[test]
fn migrate_keeps_the_old_history_until_told_otherwise() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    let ok = |at: &Path, args: &[&str]| {
        let out = acetone(at, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    };
    let shell = |command: &str| {
        let out = Command::new("sh")
            .args(["-c", command])
            .current_dir(&repo)
            .output()
            .expect("sh");
        assert!(out.status.success(), "{command}: {}", stderr(&out));
    };
    ok(&repo, &["declare-label", "Host", "--key", "name"]);
    ok(&repo, &["put-node", "Host", "'web-01'"]);
    ok(&repo, &["commit", "-m", "seed"]);
    ok(&repo, &["tag", "v1", "-m", "first"]);
    ok(&repo, &["branch", "side"]);
    let old = ok(&repo, &["log"]);

    let other = dir.path().join("other");
    shell(&format!("git worktree add -q '{}' side", other.display()));
    ok(&other, &["put-node", "Host", "'web-02'"]);
    let refused = acetone(&repo, &["migrate", "--mask-bits", "13"]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains(other.to_str().expect("utf-8")),
        "{}",
        stderr(&refused)
    );
    assert_eq!(ok(&repo, &["log"]), old, "nothing moved");
    // What the manual says to do.
    ok(&other, &["discard"]);
    shell(&format!(
        "cd '{}' && git update-ref -d refs/worktree/acetone/workspace",
        other.display()
    ));

    assert_eq!(
        ok(&repo, &["migrate", "--mask-bits", "13"]),
        "migrate: rewrote 1 commit(s), updated 3 ref(s), rewrote 1 annotated tag(s)\n\
         the old history is kept under refs/acetone/migrate-backups/1/\n"
    );
    let new = ok(&repo, &["log"]);
    assert_ne!(new, old);
    let backup = "refs/acetone/migrate-backups/1/heads/main";
    let count = "MATCH (h:Host) RETURN count(h)";
    let kept = ok(&repo, &["query", "--format", "csv", "--at", backup, count]);
    assert_eq!(kept.lines().nth(1), Some("1"), "{kept}");

    let restore = "git for-each-ref \
                   --format='update refs/%(refname:lstrip=4) %(objectname)' \
                   refs/acetone/migrate-backups/1 | git update-ref --stdin";
    shell(restore);
    ok(&repo, &["discard"]);
    assert_eq!(ok(&repo, &["log"]), old);
    ok(&repo, &["put-node", "Host", "'web-03'"]);
    ok(&repo, &["commit", "-m", "on the old history again"]);
    ok(&repo, &["fsck"]);

    shell(
        "git for-each-ref --format='delete %(refname)' \
         refs/acetone/migrate-backups/1 | git update-ref --stdin",
    );
    let gone = acetone(&repo, &["query", "--at", backup, count]);
    assert!(!gone.status.success(), "{}", stdout(&gone));
}

/// A `migrate` that finishes an interrupted one says where that one kept the old
/// history (ADR-0097).
#[test]
fn migrate_says_what_it_finished() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    let ok = |args: &[&str]| {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    };
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    };
    let refs = || -> BTreeMap<String, String> {
        git(&["for-each-ref", "--format=%(refname) %(objectname)"])
            .lines()
            .map(|line| line.split_once(' ').expect("two fields"))
            .map(|(name, hash)| (name.to_owned(), hash.to_owned()))
            .collect()
    };
    ok(&["declare-label", "Host", "--key", "name"]);
    ok(&["commit", "-m", "seed"]);
    let before = refs();
    ok(&["migrate", "--mask-bits", "13"]);
    let after = refs();

    // Put everything back, and leave the journal a crash would have left.
    let what = "rechunk mask-bits=13";
    let mut journal = format!("acetone-migrate-journal v2\ntransform {what}\n");
    for (name, new) in &after {
        match before.get(name) {
            Some(old) if old == new => {}
            Some(old) => {
                journal += &format!("{old} {new} {name}\n");
                git(&["update-ref", name, old]);
            }
            None => {
                journal += &format!("- {new} {name}\n");
                git(&["update-ref", "-d", name]);
            }
        }
    }
    let file = dir.path().join("journal");
    std::fs::write(&file, journal).expect("write");
    let blob = git(&["hash-object", "-w", file.to_str().expect("utf-8")]);
    git(&["update-ref", "refs/acetone/migrate-journal", blob.trim()]);

    assert_eq!(
        ok(&["migrate", "--mask-bits", "13"]),
        format!(
            "migrate: finished an interrupted migration ({what})\n\
             the history before it is kept under refs/acetone/migrate-backups/1/\n\
             migrate: nothing more to change\n"
        )
    );
    assert_eq!(refs(), after);
}

/// `acetone schema` dumps the declared schema grouped into labels,
/// relationship types and indexes, and `--at <ref>` reads a past version's
/// schema without checking it out (acetone-7bn.10).
#[test]
fn schema_command_shows_and_time_travels() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = dir.path();
    assert!(init(repo).status.success(), "init");

    // Empty case: a fresh repo has no declared schema.
    let out = acetone(repo, &["schema"]);
    assert!(out.status.success(), "schema (empty): {}", stderr(&out));
    assert!(
        stdout(&out).contains("(no schema declared)"),
        "empty schema should say so, got:\n{}",
        stdout(&out)
    );

    // Declare a label with key/require/unique constraints, a relationship
    // type, and an index; commit them.
    assert!(
        acetone(
            repo,
            &[
                "declare-label",
                "Host",
                "--key",
                "hostname",
                "--require",
                "os",
                "--unique",
                "mac",
            ],
        )
        .status
        .success(),
        "declare-label Host"
    );
    assert!(
        acetone(repo, &["declare-rel-type", "RUNS"])
            .status
            .success(),
        "declare-rel-type RUNS"
    );
    assert!(
        acetone(
            repo,
            &[
                "declare-index",
                "by_host",
                "--label",
                "Host",
                "--property",
                "hostname",
            ],
        )
        .status
        .success(),
        "declare-index by_host"
    );
    assert!(
        acetone(repo, &["commit", "-m", "schema v1"])
            .status
            .success(),
        "commit schema v1"
    );

    // The first commit's hash — the ref we will time-travel back to.
    let first_commit = stdout(&acetone(repo, &["log"]))
        .lines()
        .next()
        .expect("a commit in the log")
        .split_whitespace()
        .next()
        .expect("a hash")
        .to_owned();

    // Populated case: names the label, its key, the constraints, the type
    // and the index.
    let out = acetone(repo, &["schema"]);
    assert!(out.status.success(), "schema (populated): {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("Labels"), "has a Labels heading:\n{text}");
    assert!(text.contains("\"Host\""), "names Host:\n{text}");
    assert!(text.contains("\"hostname\""), "shows the key:\n{text}");
    assert!(
        text.contains("\"os\""),
        "shows the required property:\n{text}"
    );
    assert!(
        text.contains("\"mac\""),
        "shows the unique property:\n{text}"
    );
    assert!(
        text.contains("Relationship types"),
        "has a Relationship types heading:\n{text}"
    );
    assert!(text.contains("\"RUNS\""), "names RUNS:\n{text}");
    assert!(text.contains("Indexes"), "has an Indexes heading:\n{text}");
    assert!(text.contains("\"by_host\""), "names the index:\n{text}");

    // Change the schema and commit again: add a second relationship type.
    assert!(
        acetone(repo, &["declare-rel-type", "DEPENDS_ON"])
            .status
            .success(),
        "declare-rel-type DEPENDS_ON"
    );
    assert!(
        acetone(repo, &["commit", "-m", "schema v2"])
            .status
            .success(),
        "commit schema v2"
    );

    // The current workspace schema now includes the new type.
    let now = stdout(&acetone(repo, &["schema"]));
    assert!(
        now.contains("\"DEPENDS_ON\""),
        "current schema includes the new type:\n{now}"
    );

    // `--at` the first commit reads the EARLIER schema — without a checkout —
    // so the later type is absent there.
    let out = acetone(repo, &["schema", "--at", &first_commit]);
    assert!(out.status.success(), "schema --at: {}", stderr(&out));
    let past = stdout(&out);
    assert!(
        past.contains("\"RUNS\""),
        "past schema still has RUNS:\n{past}"
    );
    assert!(
        !past.contains("\"DEPENDS_ON\""),
        "past schema must not show the later type:\n{past}"
    );
}

// --- `--json` machine output (acetone-7bn.11) --------------------------------
//
// Every case parses stdout with serde_json to prove it is valid JSON, then
// asserts on the parsed value — never on brittle formatting. The JSON *shape*
// is explicitly unstable pre-1.0 (may change at any minor release,
// acetone-lk1); these tests pin current behaviour, not a frozen contract.

use serde_json::Value as Json;

/// Parse a command's stdout as JSON, failing loudly if it is not valid.
fn json_stdout(output: &Output) -> Json {
    let text = stdout(output);
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("stdout is not valid JSON: {e}\n{text}"))
}

/// A seeded repository for the read-command JSON tests: a keyed `Host` label
/// with a required and a unique constraint, an index, one relationship type,
/// and a small committed graph exercising several value kinds.
fn seed_json_repo(repo: &Path) {
    assert!(init(repo).status.success());
    for args in [
        &[
            "declare-label",
            "Host",
            "--key",
            "name",
            "--require",
            "os",
            "--unique",
            "ip",
        ][..],
        &["declare-rel-type", "RUNS"][..],
        &[
            "declare-index",
            "host_by_os",
            "--label",
            "Host",
            "--property",
            "os",
        ][..],
    ] {
        assert!(
            acetone(repo, args).status.success(),
            "{}",
            stderr(&acetone(repo, args))
        );
    }
    let out = acetone(
        repo,
        &[
            "query",
            "CREATE (:Host {name:'web1', os:'linux', ip:'10.0.0.1', up:true, load:0.5, tags:['a','b']})",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(acetone(repo, &["commit", "-m", "seed"]).status.success());
}

#[test]
fn status_json_reports_the_workspace_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    seed_json_repo(&repo);

    let out = acetone(&repo, &["status", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v = json_stdout(&out);
    assert_eq!(v["branch"], "main");
    assert_eq!(v["workspace"], "clean");
    assert_eq!(v["nodes"], 1);
    assert_eq!(v["edges"], 0);
    assert_eq!(v["schema_entries"], 3);
    assert!(v["head"].is_string(), "head is a hash string: {v}");
    assert!(v["merge"].is_null(), "no merge in progress: {v}");
}

#[test]
fn schema_json_lists_labels_types_and_indexes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    seed_json_repo(&repo);

    let out = acetone(&repo, &["schema", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v = json_stdout(&out);

    let label = &v["labels"][0];
    assert_eq!(label["name"], "Host");
    assert_eq!(label["key"], serde_json::json!(["name"]));
    assert_eq!(label["required"], serde_json::json!(["os"]));
    assert_eq!(label["unique"], serde_json::json!(["ip"]));
    assert_eq!(label["surrogate"], false);
    // Objects since acetone-7qw.12 (bare name strings before; the --json
    // shape is explicitly unstable pre-1.0).
    assert_eq!(
        v["relationship_types"],
        serde_json::json!([{
            "name": "RUNS",
            "discriminator": null,
            "types": {},
            "required": [],
        }])
    );
    let index = &v["indexes"][0];
    assert_eq!(index["name"], "host_by_os");
    assert_eq!(index["label"], "Host");
    assert_eq!(index["properties"], serde_json::json!(["os"]));
}

#[test]
fn get_node_json_hit_returns_the_node_object() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    seed_json_repo(&repo);

    let out = acetone(&repo, &["get-node", "Host", "'web1'", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v = json_stdout(&out);
    assert_eq!(v["label"], "Host");
    assert_eq!(v["key"], serde_json::json!(["web1"]));
    assert_eq!(v["secondary_labels"], serde_json::json!([]));
    // Value kinds map to their natural JSON forms.
    assert_eq!(v["properties"]["os"], "linux");
    assert_eq!(v["properties"]["up"], true);
    assert_eq!(v["properties"]["load"], 0.5);
    assert_eq!(v["properties"]["tags"], serde_json::json!(["a", "b"]));
}

#[test]
fn get_node_json_miss_is_null_on_stdout_and_nonzero_exit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    seed_json_repo(&repo);

    let out = acetone(&repo, &["get-node", "Host", "'absent'", "--json"]);
    // Non-zero exit so a script can still detect the miss by status code…
    assert!(!out.status.success(), "a miss must exit non-zero");
    // …while stdout parses as JSON `null`.
    assert_eq!(json_stdout(&out), Json::Null);
    assert!(stderr(&out).contains("not found"));
}

#[test]
fn list_nodes_json_is_an_array_of_node_objects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    seed_json_repo(&repo);
    declare(&repo, "Place");
    assert!(
        acetone(
            &repo,
            &["put-node", "Place", "'paris'", "--prop", "country='fr'"]
        )
        .status
        .success()
    );

    let out = acetone(&repo, &["list-nodes", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v = json_stdout(&out);
    let arr = v.as_array().expect("array");
    assert_eq!(arr.len(), 2, "two nodes: {v}");

    // The `--label` filter narrows the array.
    let out = acetone(&repo, &["list-nodes", "--label", "Host", "--json"]);
    let v = json_stdout(&out);
    let arr = v.as_array().expect("array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["label"], "Host");
    assert_eq!(arr[0]["key"], serde_json::json!(["web1"]));
}

#[test]
fn log_and_branch_and_diff_json_shapes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    seed_json_repo(&repo);
    let v1 = commit_hex_from_log(&repo);

    // A second commit so diff has changes.
    assert!(
        acetone(
            &repo,
            &["query", "MATCH (h:Host {name:'web1'}) SET h.os='ubuntu'"]
        )
        .status
        .success()
    );
    assert!(
        acetone(&repo, &["commit", "-m", "update os"])
            .status
            .success()
    );

    // log: array of commit objects, newest first.
    let out = acetone(&repo, &["log", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v = json_stdout(&out);
    let entries = v.as_array().expect("array");
    assert_eq!(entries.len(), 2, "two commits: {v}");
    assert!(entries[0]["hash"].is_string());
    assert_eq!(entries[0]["subject"], "update os");
    assert!(entries[0]["trailers"].is_array());
    assert!(entries[0]["parents"].is_array());

    // branch (list): current plus the branch names.
    assert!(acetone(&repo, &["branch", "feature"]).status.success());
    let out = acetone(&repo, &["branch", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v = json_stdout(&out);
    assert_eq!(v["current"], "main");
    let names = v["branches"].as_array().expect("array");
    assert!(names.iter().any(|n| n == "main"));
    assert!(names.iter().any(|n| n == "feature"));

    // diff: from/to plus a changes array mirroring the human diff.
    let out = acetone(&repo, &["diff", &v1, "main", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v = json_stdout(&out);
    assert_eq!(v["from"], v1);
    assert_eq!(v["to"], "main");
    let changes = v["changes"].as_array().expect("array");
    assert!(
        changes
            .iter()
            .any(|c| c["kind"] == "node_modified" && c["key"] == serde_json::json!(["web1"])),
        "web1 modified: {v}"
    );
}

/// Hostile property values are escaped by serde_json (never raw ANSI/C1),
/// the same bar the human paths meet with `sanitise_line`.
#[test]
fn json_output_escapes_hostile_property_values() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    // ESC (C0), DEL (0x7f) and a C1 control (0x9b) in a property value.
    declare(&repo, "Host");
    assert!(
        acetone(
            &repo,
            &[
                "put-node",
                "Host",
                "1",
                "--prop",
                "note='ok\u{1b}[31m\u{7f}\u{9b}m'"
            ],
        )
        .status
        .success()
    );

    let out = acetone(&repo, &["get-node", "Host", "1", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        !text.contains('\u{1b}'),
        "raw ESC reached JSON output: {text:?}"
    );
    assert!(!text.contains('\u{7f}'), "raw DEL reached JSON output");
    assert!(!text.contains('\u{9b}'), "raw C1 CSI reached JSON output");
    // Still valid JSON that parses back to the original bytes.
    let v = json_stdout(&out);
    assert_eq!(v["properties"]["note"], "ok\u{1b}[31m\u{7f}\u{9b}m");
}

#[test]
fn retrofit_declare_over_violating_data_is_refused() {
    // acetone-9gw retrofit gap: `declare-label --require/--unique` over
    // existing data the new constraint set would violate must be refused with
    // the violating nodes named — not accepted silently, leaving the
    // violations to fail unrelated writes later.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    let out = acetone(&repo, &["declare-label", "Service", "--key", "name"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = acetone(
        &repo,
        &[
            "query",
            "CREATE (:Service {name: 'a', ip: '10.0.0.1'}), (:Service {name: 'b', ip: '10.0.0.1'})",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));

    // Retrofitting --require tier over nodes without tier is refused,
    // naming the violating nodes and the property.
    let out = acetone(
        &repo,
        &[
            "declare-label",
            "Service",
            "--key",
            "name",
            "--require",
            "tier",
        ],
    );
    assert!(!out.status.success(), "must refuse: {}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("\"tier\""), "{err}");
    assert!(err.contains("\"a\"") && err.contains("\"b\""), "{err}");

    // Retrofitting --unique ip over a duplicated value is refused too.
    let out = acetone(
        &repo,
        &[
            "declare-label",
            "Service",
            "--key",
            "name",
            "--unique",
            "ip",
        ],
    );
    assert!(!out.status.success(), "must refuse: {}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("UNIQUE"), "{err}");
    assert!(err.contains("\"ip\""), "{err}");

    // The refused declarations were not staged: a node violating the
    // attempted constraint still writes cleanly under the old schema.
    let out = acetone(&repo, &["query", "CREATE (:Service {name: 'c'})"]);
    assert!(
        out.status.success(),
        "refused declare must leave the schema unchanged: {}",
        stderr(&out)
    );

    // A retrofit the data satisfies is accepted.
    for (name, ip) in [("a", "10.0.0.1"), ("b", "10.0.0.2"), ("c", "10.0.0.3")] {
        let set =
            format!("MATCH (s:Service {{name: '{name}'}}) SET s.tier = 'gold', s.ip = '{ip}'");
        let out = acetone(&repo, &["query", &set]);
        assert!(out.status.success(), "{}", stderr(&out));
    }
    let out = acetone(
        &repo,
        &[
            "declare-label",
            "Service",
            "--key",
            "name",
            "--require",
            "tier",
            "--unique",
            "ip",
        ],
    );
    assert!(out.status.success(), "clean retrofit: {}", stderr(&out));
}

#[test]
fn put_node_enforces_declared_constraints() {
    // PR #184 review MAJOR: the put-node plumbing bypassed declared
    // constraints exactly as import did. It must refuse what Cypher CREATE
    // refuses, with the same violation rendering.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    let out = acetone(
        &repo,
        &[
            "declare-label",
            "Service",
            "--key",
            "name",
            "--require",
            "tier",
            "--unique",
            "ip",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));

    // Missing the required property: refused, naming node and property.
    let out = acetone(&repo, &["put-node", "Service", "'bad'"]);
    assert!(!out.status.success(), "must refuse: {}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("\"Service\" [\"bad\"]"), "{err}");
    assert!(
        err.contains("missing required property \"tier\""),
        "consistent with the import checker's rendering: {err}"
    );

    // Valid put-node works.
    let out = acetone(
        &repo,
        &[
            "put-node",
            "Service",
            "'a'",
            "--prop",
            "tier='gold'",
            "--prop",
            "ip='10.0.0.1'",
        ],
    );
    assert!(out.status.success(), "valid put-node: {}", stderr(&out));

    // UNIQUE collision with the existing node: refused, naming both nodes.
    let out = acetone(
        &repo,
        &[
            "put-node",
            "Service",
            "'b'",
            "--prop",
            "tier='gold'",
            "--prop",
            "ip='10.0.0.1'",
        ],
    );
    assert!(!out.status.success(), "must refuse: {}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("UNIQUE \"Service\".\"ip\""), "{err}");
    assert!(
        err.contains("\"Service\" [\"a\"]") && err.contains("\"Service\" [\"b\"]"),
        "{err}"
    );
    // The refused node was not staged.
    let out = acetone(&repo, &["get-node", "Service", "'b'"]);
    assert!(!out.status.success(), "b must not exist: {}", stdout(&out));

    // Replacing a node with itself (same key, same unique value) is not a
    // self-collision — put-node stays an upsert.
    let out = acetone(
        &repo,
        &[
            "put-node",
            "Service",
            "'a'",
            "--prop",
            "tier='bronze'",
            "--prop",
            "ip='10.0.0.1'",
        ],
    );
    assert!(out.status.success(), "self-replace: {}", stderr(&out));
}

/// The `commit_hex` helper reads the "committed <hex>" line; this reads the
/// first (newest) commit hash out of `log`.
fn commit_hex_from_log(repo: &Path) -> String {
    let out = acetone(repo, &["log"]);
    stdout(&out)
        .lines()
        .next()
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .to_string()
}

// ---------------------------------------------------------------------------
// log --all and merge-parent display (acetone-b6q)
// ---------------------------------------------------------------------------

/// Build a merged history (the manual's exact scenario): a commit on a side
/// branch, one on main, and a clean merge. Returns
/// `(base, side, main_second, merge)` commit hashes.
fn merged_history(repo: &Path) -> (String, String, String, String) {
    assert!(init(repo).status.success());
    assert!(
        acetone(repo, &["declare-label", "Host", "--key", "name"])
            .status
            .success()
    );
    assert!(
        acetone(repo, &["query", "CREATE (:Host {name:'web1'})"])
            .status
            .success()
    );
    let base = commit_hex(&acetone(repo, &["commit", "-m", "base"]));

    assert!(acetone(repo, &["branch", "side"]).status.success());
    assert!(acetone(repo, &["checkout", "side"]).status.success());
    assert!(
        acetone(repo, &["query", "CREATE (:Host {name:'web2'})"])
            .status
            .success()
    );
    let side = commit_hex(&acetone(repo, &["commit", "-m", "side work"]));

    assert!(acetone(repo, &["checkout", "main"]).status.success());
    assert!(
        acetone(repo, &["query", "CREATE (:Host {name:'web3'})"])
            .status
            .success()
    );
    let main_second = commit_hex(&acetone(repo, &["commit", "-m", "main work"]));

    let out = acetone(repo, &["merge", "side", "-m", "merge side"]);
    assert!(out.status.success(), "clean merge: {}", stderr(&out));
    let merge = commit_hex_from_log(repo);
    (base, side, main_second, merge)
}

#[test]
fn log_all_shows_branch_side_commits_and_merge_parents() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let (base, side, main_second, merge) = merged_history(&repo);

    // Default log is unchanged: the first-parent chain only — the
    // branch-side commit is invisible and no merge line appears.
    let out = acetone(&repo, &["log"]);
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(!text.contains(&side), "first-parent log hides side: {text}");
    assert!(!text.contains("merge:"), "no merge line by default: {text}");
    assert_eq!(
        text.lines().count(),
        3,
        "merge, main work, base only: {text}"
    );

    // --all covers every branch: the side commit appears, exactly once,
    // and the merge commit displays both parent hashes.
    let out = acetone(&repo, &["log", "--all"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains(&format!("{side} side work")),
        "side commit visible: {text}"
    );
    assert_eq!(
        text.matches(&side).count(),
        2,
        "side appears as its own line and as a merge parent: {text}"
    );
    assert!(
        text.contains(&format!(
            "{merge} merge side\nmerge: {main_second} {side}\n"
        )),
        "column-0 merge line under its header, parents in [ours, theirs] order: {text}"
    );
    // Newest-first: the merge commit is the first line; the root the last.
    assert!(text.starts_with(&format!("{merge} merge side")), "{text}");
    assert!(text.trim_end().ends_with(&format!("{base} base")), "{text}");

    // JSON: same entry shape as plain log --json, more rows, parents intact.
    let out = acetone(&repo, &["log", "--all", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v = json_stdout(&out);
    let entries = v.as_array().expect("array");
    assert_eq!(entries.len(), 4, "all four commits: {v}");
    assert_eq!(entries[0]["hash"], merge.as_str());
    assert_eq!(
        entries[0]["parents"],
        serde_json::json!([main_second, side])
    );
    assert!(
        entries.iter().any(|e| e["hash"] == side.as_str()),
        "side commit in JSON: {v}"
    );
}

/// PR #190 review finding: a non-merge commit carrying a trailer KEYED
/// `merge` must not render identically to the structural merge-parents line
/// under `--all` (visual spoofing). The structural line is column-0, directly
/// under the header; trailers are always four-space indented, and neither a
/// subject nor a trailer can reach column 0 — subjects render after the
/// 40-hex hash on the header line, and `sanitise_line` strips the newlines
/// and control characters that could fake a line break. (JSON was never
/// forgeable: `parents` is a top-level array, not message content.)
#[test]
fn hostile_merge_trailer_cannot_forge_the_structural_merge_line() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let (_base, side, main_second, merge) = merged_history(&repo);

    // A single-parent commit whose trailer forges the merge-line payload.
    assert!(
        acetone(&repo, &["query", "CREATE (:Host {name:'web4'})"])
            .status
            .success()
    );
    let forged_payload = format!("{main_second} {side}");
    let out = acetone(
        &repo,
        &[
            "commit",
            "-m",
            "innocent-looking subject",
            "--trailer",
            &format!("merge={forged_payload}"),
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let forged = commit_hex(&out);

    let out = acetone(&repo, &["log", "--all"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);

    // The real merge commit's parents render at column 0 under its header…
    assert!(
        text.contains(&format!(
            "{merge} merge side\nmerge: {main_second} {side}\n"
        )),
        "structural merge line at column 0: {text}"
    );
    // …the hostile trailer stays inside the indented trailer block…
    assert!(
        text.contains(&format!(
            "{forged} innocent-looking subject\n    merge: {forged_payload}\n"
        )),
        "hostile trailer renders as an ordinary indented trailer: {text}"
    );
    // …and exactly one column-0 merge line exists: the true merge commit's.
    let structural: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("merge: "))
        .collect();
    assert_eq!(
        structural,
        vec![format!("merge: {main_second} {side}")],
        "only the real merge commit gets a structural merge line: {text}"
    );
}

// ---------------------------------------------------------------------------
// branch start point and deletion (acetone-7qw.1)
// ---------------------------------------------------------------------------

#[test]
fn branch_takes_a_start_point_and_supports_deletion() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "Host", "--key", "name"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["query", "CREATE (:Host {name:'web1'})"])
            .status
            .success()
    );
    let first = commit_hex(&acetone(&repo, &["commit", "-m", "first"]));
    assert!(
        acetone(&repo, &["query", "CREATE (:Host {name:'web2'})"])
            .status
            .success()
    );
    let second = commit_hex(&acetone(&repo, &["commit", "-m", "second"]));

    // Create at an explicit commit hash, not the current head.
    let out = acetone(&repo, &["branch", "rescue", &first]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains(&format!("created branch \"rescue\" at {first}")));

    // The branch really is at the old commit: time travel sees one host.
    let out = acetone(
        &repo,
        &[
            "query",
            "--at",
            "rescue",
            "MATCH (h:Host) RETURN count(h) AS n",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&out).trim(), "n\n1");

    // A branch short name works as the start point too.
    let out = acetone(&repo, &["branch", "rescue2", "rescue", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v = json_stdout(&out);
    assert_eq!(
        v,
        serde_json::json!({ "created": "rescue2", "hash": first })
    );

    // An unresolvable start point is a clear error, and creates nothing.
    let out = acetone(&repo, &["branch", "ghost", "nonesuch"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("cannot resolve \"nonesuch\""),
        "{}",
        stderr(&out)
    );
    assert!(!stdout(&acetone(&repo, &["branch"])).contains("ghost"));

    // Delete: the ref goes, the commits stay.
    let out = acetone(&repo, &["branch", "--delete", "rescue"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains(&format!("deleted branch \"rescue\" (was {first})")));
    let listing = stdout(&acetone(&repo, &["branch"]));
    assert!(!listing.contains("rescue\n"), "rescue gone: {listing}");
    let out = acetone(
        &repo,
        &[
            "query",
            "--at",
            &first,
            "MATCH (h:Host) RETURN count(h) AS n",
            "--format",
            "csv",
        ],
    );
    assert_eq!(
        stdout(&out).trim(),
        "n\n1",
        "deleted branch's commit still readable by hash"
    );

    // Delete with --json.
    let out = acetone(&repo, &["branch", "--delete", "rescue2", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v = json_stdout(&out);
    assert_eq!(
        v,
        serde_json::json!({ "deleted": "rescue2", "hash": first })
    );

    // The checked-out branch is protected, with a clear refusal.
    let out = acetone(&repo, &["branch", "--delete", "main"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("cannot delete branch \"main\": it is checked out"),
        "{}",
        stderr(&out)
    );
    assert!(stdout(&acetone(&repo, &["branch"])).contains("* main"));

    // Deleting a branch that does not exist is a clear error.
    let out = acetone(&repo, &["branch", "--delete", "nonesuch"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("no such branch \"nonesuch\""),
        "{}",
        stderr(&out)
    );

    // --delete conflicts with the positionals (clap-level grammar).
    let out = acetone(&repo, &["branch", "extra", "--delete", "main"]);
    assert!(!out.status.success());

    // Head unchanged by all of the above.
    let out = acetone(&repo, &["status"]);
    assert!(stdout(&out).contains(&format!("HEAD: {second}")));
}

#[test]
fn tag_creates_lists_and_deletes_through_the_graph_namespace() {
    // acetone-ujsk / ADR-0059: the thin native tag surface, mirroring the
    // branch command — bare lists, NAME [REFSPEC] [-m] creates an annotated
    // tag whose short name --at resolves, -d deletes.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "Host", "--key", "name"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["query", "CREATE (:Host {name:'web1'})"])
            .status
            .success()
    );
    let first = commit_hex(&acetone(&repo, &["commit", "-m", "first"]));
    assert!(
        acetone(&repo, &["query", "CREATE (:Host {name:'web2'})"])
            .status
            .success()
    );
    let second = commit_hex(&acetone(&repo, &["commit", "-m", "second"]));

    // Create at head (default target, default message).
    let out = acetone(&repo, &["tag", "v2"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains(&format!("created tag \"v2\" at {second}")));

    // Create at an explicit commit with a message; --json reports the
    // TAGGED COMMIT (what --at resolves), not the tag object.
    let out = acetone(
        &repo,
        &["tag", "v1", &first, "-m", "the state we audited", "--json"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        json_stdout(&out),
        serde_json::json!({ "created": "v1", "hash": first })
    );

    // Short names time-travel through the annotated tag's peel.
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

    // Bare `tag` lists short names in name order; --json mirrors it.
    let out = acetone(&repo, &["tag"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "v1\nv2\n");
    let out = acetone(&repo, &["tag", "--json"]);
    assert_eq!(
        json_stdout(&out),
        serde_json::json!({ "tags": ["v1", "v2"] })
    );

    // Duplicate creation is refused and creates nothing.
    let out = acetone(&repo, &["tag", "v1"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("tag \"v1\" already exists"),
        "{}",
        stderr(&out)
    );

    // An explicit empty message reads as bad input, not store corruption
    // (PR #197 review finding 2).
    let out = acetone(&repo, &["tag", "v3", "-m", ""]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("tag message must not be empty"),
        "{}",
        stderr(&out)
    );
    assert!(
        !stderr(&out).contains("corrupt"),
        "must not read as corruption: {}",
        stderr(&out)
    );

    // An unresolvable target is a clear error, and creates nothing.
    let out = acetone(&repo, &["tag", "ghost", "nonesuch"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("cannot resolve \"nonesuch\""),
        "{}",
        stderr(&out)
    );
    assert_eq!(stdout(&acetone(&repo, &["tag"])), "v1\nv2\n");

    // Delete: the ref goes, the commit stays reachable by hash.
    let out = acetone(&repo, &["tag", "--delete", "v1"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("deleted tag \"v1\" (was "));
    assert_eq!(stdout(&acetone(&repo, &["tag"])), "v2\n");
    let out = acetone(
        &repo,
        &[
            "query",
            "--at",
            &first,
            "MATCH (h:Host) RETURN count(h) AS n",
            "--format",
            "csv",
        ],
    );
    assert_eq!(
        stdout(&out).trim(),
        "n\n1",
        "deleted tag's commit still readable by hash"
    );

    // Deleting a tag that does not exist is a clear error.
    let out = acetone(&repo, &["tag", "--delete", "nonesuch"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("no such tag \"nonesuch\""),
        "{}",
        stderr(&out)
    );

    // --delete conflicts with the positionals; -m requires a NAME
    // (clap-level grammar).
    assert!(
        !acetone(&repo, &["tag", "extra", "--delete", "v2"])
            .status
            .success()
    );
    assert!(!acetone(&repo, &["tag", "-m", "msg"]).status.success());
}

#[test]
fn call_conflicts_surfaces_a_merged_rel_type_breach() {
    // acetone-7qw.12 (PR #243 review minor 6): a relationship-type breach
    // only the MERGE composes — ours writes a string-weighted edge under an
    // untyped declaration, theirs retypes weight:int on a branch with no
    // edges (so the backfill passes) — surfaces through CALL
    // acetone.conflicts() with its own kind, the relationship type in the
    // label column, and blocks completion until addressed.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    for args in [
        vec!["declare-label", "Host", "--key", "id"],
        vec!["declare-rel-type", "LINKS"],
        vec!["commit", "-m", "schema"],
        vec!["branch", "typed"],
        // ours (main): nodes and the string-weighted edge, legal here.
        vec!["put-node", "Host", "1"],
        vec!["put-node", "Host", "2"],
    ] {
        let args: Vec<&str> = args;
        let out = acetone(&repo, &args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    }
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (a:Host {id: 1}), (b:Host {id: 2}) \
             CREATE (a)-[:LINKS {weight: 'heavy'}]->(b)",
        ],
    );
    assert!(out.status.success(), "edge: {}", stderr(&out));
    assert!(acetone(&repo, &["commit", "-m", "ours"]).status.success());
    // theirs: retype on the edge-free branch — the backfill passes.
    assert!(acetone(&repo, &["checkout", "typed"]).status.success());
    let out = acetone(
        &repo,
        &["declare-rel-type", "LINKS", "--type", "weight:int"],
    );
    assert!(out.status.success(), "retype: {}", stderr(&out));
    assert!(acetone(&repo, &["commit", "-m", "theirs"]).status.success());
    // Merge ours in: both sides individually legal, merged state breaches.
    assert!(acetone(&repo, &["checkout", "main"]).status.success());
    let _ = acetone(&repo, &["merge", "typed", "-m", "merge"]);

    let rows = acetone(
        &repo,
        &[
            "query",
            "CALL acetone.conflicts() YIELD kind, label, key, base, ours \
             WHERE kind = 'rel-wrong-type' RETURN label, key, base, ours",
            "--format",
            "csv",
        ],
    );
    let text = stdout(&rows);
    assert!(
        text.contains("LINKS") && text.contains("int") && text.contains("string"),
        "the rel-wrong-type row names the type and both sides: {text}"
    );

    // fsck sees the same breach (PR #243 review major 3): the mid-merge
    // workspace is a manifest holding a declaration its edges contradict —
    // exactly the outside-a-transaction state fsck exists to surface.
    let fsck = acetone(&repo, &["fsck"]);
    let report = format!("{}{}", stdout(&fsck), stderr(&fsck));
    assert!(
        report.contains("weight") && report.contains("declared int"),
        "fsck names the relationship type violation: {report}"
    );
}

/// `acetone blame LABEL KEY` — the one-line "why is this fact here"
/// (acetone-zavr.6): one line per commit that touched the node, newest
/// first, rendered exactly as `log` renders (hash + sanitised subject,
/// then indented trailers — import provenance trailers ARE the why).
#[test]
fn blame_answers_why_is_this_fact_here() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='alice'"])
            .status
            .success()
    );
    let c1 = commit_hex(&acetone(
        &repo,
        &[
            "commit",
            "-m",
            "add 1",
            "--trailer",
            "source=registry-import",
        ],
    ));
    assert!(acetone(&repo, &["put-node", "N", "2"]).status.success());
    let c2 = commit_hex(&acetone(&repo, &["commit", "-m", "add 2"]));
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='alice2'"])
            .status
            .success()
    );
    let c3 = commit_hex(&acetone(&repo, &["commit", "-m", "rename 1"]));

    let out = acetone(&repo, &["blame", "N", "1"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[0].starts_with(&c3) && lines[0].ends_with("rename 1"),
        "newest first, one line: {text}"
    );
    assert!(
        text.contains(&format!("{c1} add 1")),
        "the introducing commit: {text}"
    );
    assert!(!text.contains(&c2), "unrelated commits are skipped: {text}");
    assert!(
        text.contains("    source: registry-import"),
        "provenance trailers render indented, as log does: {text}"
    );
}

/// `blame --json` mirrors `log --json`'s row shape.
#[test]
fn blame_json_mirrors_log_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["put-node", "N", "1"]).status.success());
    let c1 = commit_hex(&acetone(&repo, &["commit", "-m", "add 1"]));

    let out = acetone(&repo, &["blame", "N", "1", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("json");
    assert_eq!(rows.as_array().expect("array").len(), 1, "{rows}");
    assert_eq!(rows[0]["hash"], serde_json::json!(c1), "{rows}");
    assert_eq!(rows[0]["subject"], "add 1", "{rows}");
    assert!(rows[0]["trailers"].is_array(), "{rows}");
    assert!(rows[0]["parents"].is_array(), "{rows}");
}

/// A node that never existed is "not found" (the get-node precedent); a
/// node that exists only uncommitted says so and exits 0.
#[test]
fn blame_distinguishes_absent_from_uncommitted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["put-node", "N", "1"]).status.success());
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());

    let absent = acetone(&repo, &["blame", "N", "99"]);
    assert!(!absent.status.success(), "absent node is not found");
    assert!(stderr(&absent).contains("not found"), "{}", stderr(&absent));

    assert!(acetone(&repo, &["put-node", "N", "3"]).status.success());
    let uncommitted = acetone(&repo, &["blame", "N", "3"]);
    assert!(uncommitted.status.success(), "{}", stderr(&uncommitted));
    assert!(
        stdout(&uncommitted).contains("uncommitted"),
        "an uncommitted-only node is explained, not 'not found': {}",
        stdout(&uncommitted)
    );
}

/// `acetone report FROM TO` — the PR-style change report (acetone-zavr.7):
/// property-level before/after per change, commit metadata on both ends.
#[test]
fn report_shows_property_level_changes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "name='alice'"])
            .status
            .success()
    );
    let c1 = commit_hex(&acetone(&repo, &["commit", "-m", "base"]));
    assert!(
        acetone(&repo, &["query", "MATCH (n:N {id: 1}) SET n.name = 'bob'"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["put-node", "N", "3", "--prop", "name='carol'"])
            .status
            .success()
    );
    let c2 = commit_hex(&acetone(&repo, &["commit", "-m", "update"]));

    let out = acetone(&repo, &["report", &c1, &c2, "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("json");
    assert_eq!(doc["from"]["commit"], serde_json::json!(c1), "{doc}");
    assert_eq!(doc["from"]["subject"], "base", "{doc}");
    assert_eq!(doc["to"]["subject"], "update", "{doc}");
    let nodes = doc["nodes"].as_array().expect("nodes");
    let modified = nodes
        .iter()
        .find(|n| n["kind"] == "modified")
        .expect("the modified node");
    assert_eq!(modified["label"], "N", "{modified}");
    assert_eq!(
        modified["properties"]["name"]["before"], "alice",
        "{modified}"
    );
    assert_eq!(modified["properties"]["name"]["after"], "bob", "{modified}");
    let added = nodes
        .iter()
        .find(|n| n["kind"] == "added")
        .expect("the added node");
    assert_eq!(added["properties"]["name"]["after"], "carol", "{added}");
    assert!(
        added["properties"]["name"].get("before").is_none(),
        "an added node has no befores: {added}"
    );
    assert_eq!(doc["summary"]["nodes_modified"], 1, "{doc}");
    assert_eq!(doc["summary"]["nodes_added"], 1, "{doc}");
    assert!(doc["conflicts"].is_null(), "no merge in progress: {doc}");

    // The default rendering is the markdown artefact: header carries both
    // subjects, the sign lines carry the property arrow.
    let md = acetone(&repo, &["report", &c1, &c2]);
    assert!(md.status.success(), "{}", stderr(&md));
    let text = stdout(&md);
    assert!(text.contains("base") && text.contains("update"), "{text}");
    assert!(text.contains("~ "), "modified sign line: {text}");
    assert!(text.contains("+ "), "added sign line: {text}");
    assert!(
        text.contains("alice") && text.contains("bob"),
        "the before → after pair renders: {text}"
    );
}

/// During an in-progress merge the report carries the conflicts section —
/// the same rows `CALL acetone.conflicts()` yields (acetone-zavr.7).
#[test]
fn report_includes_conflicts_during_a_merge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["put-node", "N", "1", "--prop", "v=0"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "base"]).status.success());
    assert!(acetone(&repo, &["branch", "feature"]).status.success());
    assert!(
        acetone(&repo, &["query", "MATCH (n:N {id: 1}) SET n.v = 1"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "ours"]).status.success());
    assert!(acetone(&repo, &["checkout", "feature"]).status.success());
    assert!(
        acetone(&repo, &["query", "MATCH (n:N {id: 1}) SET n.v = 2"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "theirs"]).status.success());
    assert!(acetone(&repo, &["checkout", "main"]).status.success());
    let merged = acetone(&repo, &["merge", "feature"]);
    assert!(
        String::from_utf8_lossy(&merged.stdout).contains("conflict")
            || String::from_utf8_lossy(&merged.stderr).contains("conflict"),
        "the merge must conflict: {merged:?}"
    );

    let out = acetone(&repo, &["report", "main", "feature", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("json");
    assert_eq!(doc["conflicts"]["in_progress"], true, "{doc}");
    let items = doc["conflicts"]["items"].as_array().expect("items");
    assert!(!items.is_empty(), "{doc}");
    assert_eq!(items[0]["kind"], "cell", "{doc}");
    assert_eq!(items[0]["property"], "v", "{doc}");
    assert_eq!(items[0]["ours"], 1, "{doc}");
    assert_eq!(items[0]["theirs"], 2, "{doc}");
}

/// A bad refspec is a clean typed error, not a panic.
#[test]
fn report_refuses_a_bad_refspec() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "base"]).status.success());
    let out = acetone(&repo, &["report", "nonesuch", "main", "--json"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("nonesuch"),
        "the error names the refspec: {}",
        stderr(&out)
    );
}

/// Ancestry refspecs reach the shipped interface (acetone-bvq): the spec
/// §5.2 example `diff main~1 main` works, as does HEAD^.
#[test]
fn diff_accepts_ancestry_refspecs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    assert!(
        acetone(&repo, &["declare-label", "N", "--key", "id"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["put-node", "N", "1"]).status.success());
    assert!(acetone(&repo, &["commit", "-m", "one"]).status.success());
    assert!(acetone(&repo, &["put-node", "N", "2"]).status.success());
    assert!(acetone(&repo, &["commit", "-m", "two"]).status.success());

    let out = acetone(&repo, &["diff", "main~1", "main"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("+ node"), "{text}");
    assert!(text.contains("2"), "{text}");

    let same = acetone(&repo, &["diff", "HEAD^", "HEAD"]);
    assert!(same.status.success(), "{}", stderr(&same));
    assert_eq!(stdout(&same), text, "HEAD^..HEAD is main~1..main here");
}

/// `acetone attach` — clone + one command is the whole co-tenant dance
/// (acetone-gufe), and re-running it is a narrated no-op.
#[test]
fn attach_reattaches_a_cloned_co_tenant_graph() {
    let dir = tempfile::tempdir().expect("tempdir");
    let origin = dir.path().join("origin");
    std::fs::create_dir(&origin).expect("mkdir");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {:?}", out);
    };
    git(&[
        "-C",
        origin.to_str().unwrap(),
        "-c",
        "init.defaultBranch=main",
        "init",
    ]);
    std::fs::write(origin.join("c.txt"), "c").expect("write");
    git(&["-C", origin.to_str().unwrap(), "add", "c.txt"]);
    git(&["-C", origin.to_str().unwrap(), "commit", "-m", "code"]);
    assert!(
        acetone(&origin, &["init", "--co-tenant", "g"])
            .status
            .success()
    );
    assert!(
        acetone(
            &origin,
            &["--graph", "g", "declare-label", "N", "--key", "id"]
        )
        .status
        .success()
    );
    assert!(
        acetone(&origin, &["--graph", "g", "put-node", "N", "1"])
            .status
            .success()
    );
    assert!(
        acetone(&origin, &["--graph", "g", "commit", "-m", "seed"])
            .status
            .success()
    );

    let clone = dir.path().join("clone");
    git(&["clone", origin.to_str().unwrap(), clone.to_str().unwrap()]);

    let out = acetone(&clone, &["attach"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("attached graph g"), "{text}");
    assert!(text.contains("created branch main"), "{text}");

    // The graph reads through the shipped interface.
    let q = acetone(
        &clone,
        &["query", "MATCH (n:N) RETURN count(n)", "--format", "csv"],
    );
    assert!(q.status.success(), "{}", stderr(&q));
    assert!(stdout(&q).contains('1'), "{}", stdout(&q));

    // Idempotent re-run narrates the no-op.
    let again = acetone(&clone, &["attach"]);
    assert!(again.status.success(), "{}", stderr(&again));
    assert!(
        stdout(&again).contains("already attached"),
        "{}",
        stdout(&again)
    );
}

/// A repository mid-merge where both sides changed the same property of a
/// composite-keyed node and of a relationship (acetone-y629; the Phase 12
/// demo's step-8b repro, widened to a composite key and an edge).
fn repo_with_node_and_edge_conflicts(repo: &Path) {
    assert!(init(repo).status.success());
    for args in [
        &["declare-label", "Person", "--key", "org", "--key", "n"][..],
        &["declare-rel-type", "KNOWS"][..],
    ] {
        let out = acetone(repo, args);
        assert!(out.status.success(), "{}", stderr(&out));
    }
    let q = |cypher: &str| {
        let out = acetone(repo, &["query", cypher]);
        assert!(out.status.success(), "{cypher}: {}", stderr(&out));
    };
    let commit = |m: &str| assert!(acetone(repo, &["commit", "-m", m]).status.success());
    q(
        "CREATE (:Person {org: 'acme', n: 7, team: 'core'})-[:KNOWS {since: 1}]->\
       (:Person {org: 'acme', n: 8})",
    );
    commit("base");
    assert!(acetone(repo, &["branch", "reorg"]).status.success());
    q("MATCH (p:Person {org: 'acme', n: 7}) SET p.team = 'infra'");
    q("MATCH (:Person {n: 7})-[r:KNOWS]->() SET r.since = 2");
    commit("ours");
    assert!(acetone(repo, &["checkout", "reorg"]).status.success());
    q("MATCH (p:Person {org: 'acme', n: 7}) SET p.team = 'platform'");
    q("MATCH (:Person {n: 7})-[r:KNOWS]->() SET r.since = 3");
    commit("theirs");
    assert!(acetone(repo, &["checkout", "main"]).status.success());
    let merged = acetone(repo, &["merge", "reorg"]);
    assert!(
        String::from_utf8_lossy(&merged.stdout).contains("conflict")
            || String::from_utf8_lossy(&merged.stderr).contains("conflict"),
        "the merge must conflict: {merged:?}"
    );
}

/// Conflict items carry the conflicted entity as typed data in the shape of
/// `nodes[]`/`edges[]`, so a client matches a conflict to its change without
/// parsing a display string; the report says so with report_version 2
/// (acetone-y629).
#[test]
fn report_conflict_items_carry_typed_keys_matching_the_change_list() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    repo_with_node_and_edge_conflicts(&repo);

    let out = acetone(&repo, &["report", "main", "reorg", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("json");
    assert_eq!(doc["report_version"], 2, "{doc}");
    let items = doc["conflicts"]["items"].as_array().expect("items");
    assert_eq!(items.len(), 2, "{doc}");

    let node_item = items
        .iter()
        .find(|i| i["label"] == "Person")
        .expect("node conflict");
    assert_eq!(node_item["key"], serde_json::json!(["acme", 7]), "{doc}");
    assert_eq!(node_item["property"], "team");
    assert_eq!(node_item["ours"], "infra");
    assert_eq!(node_item["theirs"], "platform");
    assert!(node_item.get("rel_type").is_none(), "{node_item}");
    let node_change = doc["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["label"] == node_item["label"] && c["key"] == node_item["key"])
        .expect("the conflict's typed key matches a nodes[] entry");
    assert_eq!(node_change["kind"], "modified");

    let edge_item = items
        .iter()
        .find(|i| i["rel_type"] == "KNOWS")
        .expect("edge conflict");
    assert_eq!(edge_item["property"], "since");
    assert!(edge_item.get("label").is_none(), "{edge_item}");
    let edge_change = doc["edges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| {
            c["rel_type"] == edge_item["rel_type"]
                && c["src"] == edge_item["src"]
                && c["dst"] == edge_item["dst"]
                && c["disc"] == edge_item["disc"]
        })
        .expect("the conflict's typed endpoints match an edges[] entry");
    assert_eq!(edge_change["src"]["key"], serde_json::json!(["acme", 7]));
    assert_eq!(edge_change["dst"]["key"], serde_json::json!(["acme", 8]));

    // The query surface keeps its display `key` column and gains `entity`.
    let out = acetone(
        &repo,
        &[
            "query",
            "CALL acetone.conflicts() YIELD key, entity \
             WHERE entity.label = 'Person' RETURN key, entity.key AS k",
            "--format",
            "json",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("json");
    assert_eq!(rows[0]["k"], serde_json::json!(["acme", 7]), "{rows}");
    assert!(rows[0]["key"].is_string(), "{rows}");

    // The markdown renders from the typed key, without escaped display text.
    let out = acetone(&repo, &["report", "main", "reorg"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let md = stdout(&out);
    assert!(
        md.contains("- cell `Person` `[\"acme\",7]`: `team` base `\"core\"`"),
        "{md}"
    );
    assert!(
        md.contains(
            "- cell `Person` `[\"acme\",7]` `KNOWS` \u{2192} `Person` `[\"acme\",8]`: `since`"
        ),
        "{md}"
    );
    assert!(!md.contains("\\\""), "no escaped quotes: {md}");
}

/// acetone-d5is.7: the two report_version 2 item shapes the node/edge cell
/// test above does not reach. A graph violation (`dangling-edge`) names its
/// relationship by typed endpoints, like an `edges[]` entry; a schema-key
/// conflict has no entity and carries `schema_key`, the encoded key in hex.
#[test]
fn report_conflict_items_cover_graph_violations_and_schema_keys() {
    let run = |repo: &Path, steps: &[&[&str]]| {
        for args in steps {
            let out = acetone(repo, args);
            assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        }
    };
    let report_items = |repo: &Path| -> Vec<serde_json::Value> {
        let out = acetone(repo, &["report", "main", "other", "--json"]);
        assert!(out.status.success(), "{}", stderr(&out));
        let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("json");
        assert_eq!(doc["report_version"], 2, "{doc}");
        assert_eq!(doc["conflicts"]["in_progress"], true, "{doc}");
        doc["conflicts"]["items"].as_array().expect("items").clone()
    };
    let dir = tempfile::tempdir().expect("tempdir");

    // Dangling edge: main relates a -> b while `other` deletes b.
    let repo = dir.path().join("dangling");
    assert!(init(&repo).status.success());
    run(
        &repo,
        &[
            &["declare-label", "P", "--key", "id"],
            &["declare-rel-type", "KNOWS"],
            &["put-node", "P", "'a'"],
            &["put-node", "P", "'b'"],
            &["commit", "-m", "base"],
            &["branch", "other"],
            &["put-edge", "P", "'a'", "KNOWS", "P", "'b'"],
            &["commit", "-m", "relate"],
            &["checkout", "other"],
            &["query", "MATCH (n:P {id: 'b'}) DELETE n"],
            &["commit", "-m", "delete b"],
            &["checkout", "main"],
        ],
    );
    assert!(!acetone(&repo, &["merge", "other"]).status.success());
    let items = report_items(&repo);
    assert_eq!(items.len(), 1, "{items:?}");
    let item = &items[0];
    assert_eq!(item["kind"], "dangling-edge", "{item}");
    assert_eq!(item["rel_type"], "KNOWS", "{item}");
    assert_eq!(item["src"], serde_json::json!({"label": "P", "key": ["a"]}));
    assert_eq!(item["dst"], serde_json::json!({"label": "P", "key": ["b"]}));
    assert!(item["disc"].is_null(), "{item}");
    assert_eq!(item["property"], "dst", "{item}");
    assert!(item.get("label").is_none() && item.get("schema_key").is_none());

    // Schema-key conflict: both sides redeclare P with different types.
    let repo = dir.path().join("schema");
    assert!(init(&repo).status.success());
    run(
        &repo,
        &[
            &["declare-label", "P", "--key", "id"],
            &["commit", "-m", "base"],
            &["branch", "other"],
            &["declare-label", "P", "--key", "id", "--type", "n:int"],
            &["commit", "-m", "ours"],
            &["checkout", "other"],
            &["declare-label", "P", "--key", "id", "--type", "n:string"],
            &["commit", "-m", "theirs"],
            &["checkout", "main"],
        ],
    );
    assert!(!acetone(&repo, &["merge", "other"]).status.success());
    let items = report_items(&repo);
    assert_eq!(items.len(), 1, "{items:?}");
    let item = &items[0];
    assert_eq!(item["kind"], "cell", "{item}");
    let hex = item["schema_key"].as_str().expect("schema_key is a string");
    assert!(
        !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()),
        "{item}"
    );
    for absent in ["label", "key", "rel_type", "src", "dst", "disc"] {
        assert!(item.get(absent).is_none(), "no {absent}: {item}");
    }
}

/// acetone-7ldo: `--oneline` renders exactly one `<full hash> <subject>`
/// line per commit — no trailers, and under `--all` no merge-parents line —
/// for `log` and `blame`, and refuses `--json`.
#[test]
fn log_and_blame_oneline_print_one_line_per_commit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let (base, side, main_second, merge) = merged_history(&repo);
    assert!(
        acetone(&repo, &["query", "CREATE (:Host {name:'web4'})"])
            .status
            .success()
    );
    let out = acetone(
        &repo,
        &[
            "commit",
            "-m",
            "add web4",
            "--trailer",
            "Acetone-Source=inventory",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let web4 = commit_hex(&out);

    let out = acetone(&repo, &["log", "--oneline"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        format!("{web4} add web4\n{merge} merge side\n{main_second} main work\n{base} base\n"),
    );

    let out = acetone(&repo, &["log", "--all", "--oneline"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert_eq!(
        text.lines().count(),
        5,
        "five commits, one line each: {text}"
    );
    assert!(text.contains(&format!("{side} side work\n")), "{text}");
    assert!(!text.contains("merge: "), "no merge-parents line: {text}");
    assert!(!text.contains("Acetone-Source"), "no trailers: {text}");

    let out = acetone(&repo, &["blame", "Host", "'web4'", "--oneline"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), format!("{web4} add web4\n"));
    let out = acetone(&repo, &["blame", "Host", "'web4'"]);
    assert!(
        stdout(&out).contains("    Acetone-Source: inventory"),
        "default blame keeps trailers: {}",
        stdout(&out)
    );

    for args in [
        &["log", "--oneline", "--json"][..],
        &["blame", "Host", "'web4'", "--oneline", "--json"][..],
    ] {
        let out = acetone(&repo, args);
        assert!(!out.status.success(), "{args:?} must refuse");
        assert!(
            stderr(&out).contains("cannot be used with"),
            "{}",
            stderr(&out)
        );
    }
}

/// `acetone discard` (acetone-omk): throws away staged changes, reports a
/// clean workspace as nothing to discard, and is refused mid-merge with
/// advice to use `merge --abort`.
#[test]
fn discard_resets_the_workspace_and_is_refused_mid_merge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    let ok = |args: &[&str]| {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    };
    ok(&["declare-label", "Doc", "--key", "id"]);
    ok(&["put-node", "Doc", "'d1'", "--prop", "v=0"]);
    ok(&["commit", "-m", "base"]);

    // Dirty -> discard -> clean, with the staged node gone.
    ok(&["put-node", "Doc", "'d2'"]);
    assert!(ok(&["status"]).contains("dirty"));
    assert!(ok(&["discard"]).contains("discarded uncommitted changes"));
    let status = ok(&["status", "--json"]);
    assert!(status.contains("\"workspace\": \"clean\""), "{status}");
    let rows = ok(&["query", "MATCH (d:Doc) RETURN d.id AS id ORDER BY id"]);
    assert!(rows.contains("d1") && !rows.contains("d2"), "{rows}");
    assert!(ok(&["discard"]).contains("nothing to discard"));

    // A conflicting merge in progress: discard is refused, nothing moves.
    ok(&["branch", "feature"]);
    ok(&["checkout", "feature"]);
    ok(&["put-node", "Doc", "'d1'", "--prop", "v=2"]);
    ok(&["commit", "-m", "feature edit"]);
    ok(&["checkout", "main"]);
    ok(&["put-node", "Doc", "'d1'", "--prop", "v=1"]);
    ok(&["commit", "-m", "main edit"]);
    let merged = acetone(&repo, &["merge", "feature"]);
    assert!(
        stdout(&merged).contains("conflict") || stderr(&merged).contains("conflict"),
        "expected a conflicted merge: {} / {}",
        stdout(&merged),
        stderr(&merged)
    );
    let refused = acetone(&repo, &["discard"]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("merge --abort"),
        "{}",
        stderr(&refused)
    );
    ok(&["merge", "--abort"]);
    assert!(ok(&["discard"]).contains("nothing to discard"));
}

/// Every command reads `HEAD` as git does: a detached worktree is at a commit,
/// not in an empty repository.
#[test]
fn a_detached_worktree_shows_its_commit_and_history() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (one, two) = (dir.path().join("one"), dir.path().join("two"));
    assert!(init(&one).status.success());
    let run = |repo: &Path, args: &[&str]| {
        let out = acetone(repo, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    };
    run(&one, &["declare-label", "H", "--key", "n"]);
    run(&one, &["query", "CREATE (:H {n: 1})"]);
    run(&one, &["commit", "-m", "first"]);
    let first = run(&one, &["log"]);
    let first = first.split_whitespace().next().expect("a hash").to_owned();
    let out = Command::new("git")
        .arg("-C")
        .arg(&one)
        .args(["worktree", "add", "-q", "--detach", two.to_str().unwrap()])
        .output()
        .expect("run git");
    assert!(out.status.success(), "{}", stderr(&out));
    run(&one, &["query", "CREATE (:H {n: 2})"]);
    run(&one, &["commit", "-m", "second"]);

    let status = run(&two, &["status"]);
    assert!(status.contains("Not on any branch (detached)"), "{status}");
    assert!(status.contains(&format!("HEAD: {first}\n")), "{status}");
    assert!(status.contains("workspace: clean"), "{status}");
    assert_eq!(run(&two, &["log"]), format!("{first} first\n"));
    assert_eq!(run(&two, &["blame", "H", "1"]), format!("{first} first\n"));
    assert!(run(&two, &["diff", "HEAD", "main"]).contains("[2]"));
    run(&two, &["branch", "here"]);
    run(&two, &["tag", "there"]);
    assert_eq!(run(&two, &["diff", "here", "there"]), "(no changes)\n");
    assert!(run(&two, &["log"]).contains(&first));
}

/// Somebody's code is not a damaged graph, and the message says how to start.
#[test]
fn a_repository_with_no_graph_says_so() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    };
    let refused = || {
        for args in [["status"], ["log"], ["fsck"], ["gc"], ["schema"]] {
            let out = acetone(repo, &args);
            assert!(!out.status.success(), "{args:?}");
            let message = stderr(&out);
            assert!(message.contains("no acetone graph"), "{args:?}: {message}");
            assert!(message.contains("init --co-tenant"), "{args:?}: {message}");
            assert!(!message.contains("corrupt"), "{args:?}: {message}");
        }
    };
    git(&["init", "-q", "-b", "main"]);
    refused();
    git(&["commit", "-q", "--allow-empty", "-m", "code"]);
    git(&["tag", "-a", "v1", "-m", "a release"]);
    // Git allows a tag on a tree, and a branch that names another.
    git(&["tag", "a-tree", "HEAD^{tree}"]);
    git(&["symbolic-ref", "refs/heads/master", "refs/heads/main"]);
    refused();
    let named = acetone(repo, &["fsck", "--graph", "g"]);
    assert!(
        stderr(&named).contains("no acetone graph named"),
        "{}",
        stderr(&named)
    );
    assert!(!named.status.success());
    // The first hint works.
    let made = acetone(repo, &["init", "--co-tenant", "g"]);
    assert!(made.status.success(), "{}", stderr(&made));
    assert!(acetone(repo, &["status"]).status.success());
    assert!(acetone(repo, &["fsck"]).status.success());
    assert!(acetone(repo, &["fsck", "--graph", "g"]).status.success());
}

/// A clone may have nothing but a detached `HEAD` that leads to its graph, and
/// `fsck` checks what that leads to.
#[test]
fn fsck_checks_the_commit_of_a_detached_head() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (one, two) = (dir.path().join("one"), dir.path().join("two"));
    assert!(init(&one).status.success());
    for args in [
        &["declare-label", "H", "--key", "n"][..],
        &["query", "CREATE (:H {n: 1})"],
        &["commit", "-m", "one"],
    ] {
        assert!(acetone(&one, args).status.success());
    }
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out).trim().to_string()
    };
    git(&["clone", "-q", "one", "two"]);
    git(&["-C", "two", "checkout", "-q", "--detach"]);
    git(&["-C", "two", "branch", "-q", "-D", "main"]);
    let sound = acetone(&two, &["fsck"]);
    assert!(sound.status.success(), "{}", stderr(&sound));

    let blob = git(&["-C", "two", "rev-parse", "HEAD:.acetone/manifest"]);
    let object = two.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
    std::fs::remove_file(object).expect("the manifest is a loose object");
    let damaged = acetone(&two, &["fsck"]);
    assert!(!damaged.status.success());
    let found = stdout(&damaged);
    assert!(found.contains("(via HEAD)"), "{found}");
}

/// `fsck` is for damaged repositories: a `HEAD` that cannot be read is one
/// finding among others, and keeps nothing else from being checked.
#[test]
fn fsck_checks_everything_else_when_head_cannot_be_read() {
    let dir = tempfile::tempdir().expect("tempdir");
    let git = |repo: &Path, args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out).trim().to_string()
    };
    let fill = |repo: &Path, graph: &[&str]| {
        for args in [
            &["declare-label", "H", "--key", "n"][..],
            &["query", "CREATE (:H {n: 1})"],
            &["commit", "-m", "one"],
        ] {
            let out = acetone(repo, &[args, graph].concat());
            assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        }
    };
    let lose_manifest = |repo: &Path, git_dir: &Path, version: &str| {
        let blob = git(
            repo,
            &["rev-parse", &format!("{version}:.acetone/manifest")],
        );
        let object = git_dir.join("objects").join(&blob[..2]).join(&blob[2..]);
        std::fs::remove_file(object).expect("the manifest is a loose object");
    };

    // A graph of its own: HEAD on a branch that is itself symbolic, then empty.
    let one = dir.path().join("one");
    assert!(init(&one).status.success());
    fill(&one, &[]);
    let git_dir = std::path::PathBuf::from(git(&one, &["rev-parse", "--absolute-git-dir"]));
    lose_manifest(&one, &git_dir, "main");
    git(
        &one,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    for head in ["ref: refs/heads/alias\n", ""] {
        std::fs::write(git_dir.join("HEAD"), head).expect("write HEAD");
        let out = acetone(&one, &["fsck"]);
        assert!(!out.status.success());
        let found = stdout(&out);
        assert!(found.contains("ref HEAD: "), "{head:?}: {found}");
        assert!(found.contains("(via refs/heads/main)"), "{head:?}: {found}");
    }

    // Two graphs side by side: one's bad pointer does not hide the other.
    let two = dir.path().join("two");
    std::fs::create_dir(&two).expect("mkdir");
    git(&two, &["init", "-q", "-b", "main"]);
    for graph in ["g", "h"] {
        assert!(
            acetone(&two, &["init", "--co-tenant", graph])
                .status
                .success()
        );
        fill(&two, &["--graph", graph]);
    }
    lose_manifest(&two, &two.join(".git"), "refs/heads/acetone/h/main");
    let (alias, main) = ("refs/heads/acetone/g/alias", "refs/heads/acetone/g/main");
    git(&two, &["symbolic-ref", alias, main]);
    git(&two, &["symbolic-ref", "refs/acetone/g/HEAD", alias]);
    let out = acetone(&two, &["fsck"]);
    assert!(!out.status.success());
    let found = stdout(&out);
    assert!(found.contains("ref refs/acetone/g/HEAD: "), "{found}");
    assert!(found.contains("(via refs/heads/acetone/h/main)"), "{found}");

    // A graph that has lost its marker and has a symbolic workspace is there.
    git(&two, &["update-ref", "-d", "refs/acetone/graphs/g"]);
    let workspace = "refs/worktree/acetone/g/workspace";
    let tree = git(&two, &["rev-parse", workspace]);
    git(&two, &["update-ref", "refs/acetone/elsewhere", &tree]);
    git(&two, &["symbolic-ref", workspace, "refs/acetone/elsewhere"]);
    let out = acetone(&two, &["fsck", "--graph", "g"]);
    let found = stdout(&out);
    assert!(found.contains("(via refs/heads/acetone/g/main)"), "{found}");
}

/// Mid-merge, a detached `HEAD` need not be at the merge's own side, and what
/// is left to repair must not depend on it.
#[test]
fn a_merge_reports_the_same_conflicts_on_a_detached_head() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("g");
    assert!(init(&repo).status.success());
    let run = |args: &[&str]| {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    };
    run(&["declare-label", "H", "--key", "n"]);
    run(&["declare-rel-type", "R"]);
    run(&["query", "CREATE (:H {n: 2}), (:H {n: 3})"]);
    run(&["commit", "-m", "base"]);
    run(&["branch", "other"]);
    run(&["query", "MATCH (h:H {n: 2}) DELETE h"]);
    run(&["commit", "-m", "ours"]);
    run(&["checkout", "other"]);
    run(&[
        "query",
        "MATCH (a:H {n: 3}), (b:H {n: 2}) CREATE (a)-[:R]->(b)",
    ]);
    run(&["commit", "-m", "theirs"]);
    let log = run(&["log"]);
    let theirs = log.split_whitespace().next().expect("a hash").to_owned();
    run(&["checkout", "main"]);
    acetone(&repo, &["merge", "other", "-m", "m"]);

    let conflicts = || run(&["query", "CALL acetone.conflicts()"]);
    let on_branch = conflicts();
    assert!(on_branch.contains("1 row"), "{on_branch}");
    std::fs::write(repo.join("HEAD"), format!("{theirs}\n")).expect("detach");
    assert_eq!(conflicts(), on_branch);
    let status = run(&["status"]);
    assert!(status.contains(&format!("HEAD: {theirs}")), "{status}");
    assert!(status.contains("1 graph-level violation"), "{status}");

    // Repaired there, it still has to be finished on its branch.
    run(&["query", "CREATE (:H {n: 2})"]);
    let status = run(&["status"]);
    assert!(status.contains("point HEAD back"), "{status}");
    std::fs::write(repo.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
    run(&["commit", "-m", "merged"]);
    assert!(run(&["fsck"]).contains("clean"));
}

/// The conflicted node is shown with the merge's own value, not the detached
/// commit's.
#[test]
fn a_conflicted_node_keeps_its_value_on_a_detached_head() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("g");
    assert!(init(&repo).status.success());
    let run = |args: &[&str]| {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    };
    run(&["declare-label", "H", "--key", "n"]);
    run(&["query", "CREATE (:H {n: 1, v: 'base'})"]);
    run(&["commit", "-m", "base"]);
    run(&["branch", "other"]);
    run(&["query", "MATCH (h:H) SET h.v = 'ours'"]);
    run(&["commit", "-m", "ours"]);
    run(&["checkout", "other"]);
    run(&["query", "MATCH (h:H) SET h.v = 'theirs'"]);
    run(&["commit", "-m", "theirs"]);
    let log = run(&["log"]);
    let theirs = log.split_whitespace().next().expect("a hash").to_owned();
    run(&["checkout", "main"]);
    acetone(&repo, &["merge", "other", "-m", "m"]);

    let conflicts = || run(&["query", "CALL acetone.conflicts()"]);
    let on_branch = conflicts();
    assert!(on_branch.contains("1 row"), "{on_branch}");
    std::fs::write(repo.join("HEAD"), format!("{theirs}\n")).expect("detach");
    assert_eq!(conflicts(), on_branch);
}

/// `fsck` still checks a repository that has anything of a graph in it.
#[test]
fn fsck_does_not_mistake_a_damaged_graph_for_no_graph() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("g");
    assert!(init(&repo).status.success());
    for args in [
        &["declare-label", "H", "--key", "n"][..],
        &["query", "CREATE (:H {n: 1})"],
        &["commit", "-m", "one"],
    ] {
        assert!(acetone(&repo, args).status.success());
    }
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out).trim().to_string()
    };
    // Only the branch is left to say there is a graph, and then its commit's
    // tree goes missing.
    git(&["update-ref", "-d", "refs/worktree/acetone/workspace"]);
    assert!(acetone(&repo, &["fsck"]).status.success());
    let tree = git(&["rev-parse", "main^{tree}"]);
    std::fs::remove_file(repo.join("objects").join(&tree[..2]).join(&tree[2..]))
        .expect("the tree is a loose object");
    let out = acetone(&repo, &["fsck"]);
    assert!(!out.status.success());
    assert!(stdout(&out).contains("1 error(s)"), "{}", stdout(&out));
    let opened = acetone(&repo, &["status"]);
    assert!(
        stderr(&opened).contains("tree object is missing"),
        "{}",
        stderr(&opened)
    );
}

#[test]
fn two_worktrees_cannot_undo_each_others_commits() {
    // acetone-dxhx.2, as the manual's "Several worktrees" tells it.
    let dir = tempfile::tempdir().expect("tempdir");
    let (one, two) = (dir.path().join("one"), dir.path().join("two"));
    assert!(init(&one).status.success());
    let run = |repo: &Path, args: &[&str]| {
        let out = acetone(repo, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    };
    let git = |repo: &Path, args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out).trim().to_string()
    };
    run(&one, &["declare-label", "H", "--key", "n"]);
    run(&one, &["query", "CREATE (:H {n: 1})"]);
    run(&one, &["commit", "-m", "one"]);
    let start = git(&one, &["rev-parse", "main"]);
    let wt = two.to_str().unwrap();
    git(&one, &["worktree", "add", "--detach", wt]);

    let refused = acetone(&two, &["checkout", "main"]);
    assert!(!refused.status.success());
    let held = format!(
        "checked out in the worktree at {}",
        one.canonicalize().expect("path").display()
    );
    assert!(stderr(&refused).contains(&held), "{}", stderr(&refused));

    git(&two, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    run(&two, &["query", "CREATE (:H {n: 3})"]);
    run(&one, &["query", "CREATE (:H {n: 2})"]);
    run(&one, &["commit", "-m", "two"]);
    let refused = acetone(&two, &["commit", "-m", "three"]);
    assert!(!refused.status.success());
    let advice = format!("`acetone branch <new> {start}`");
    assert!(stderr(&refused).contains(&advice), "{}", stderr(&refused));

    run(&two, &["branch", "rescue", &start]);
    run(&two, &["checkout", "rescue"]);
    run(&two, &["commit", "-m", "three"]);
    assert!(!acetone(&one, &["branch", "-d", "rescue"]).status.success());
    run(&one, &["merge", "rescue"]);
    let rows = run(
        &one,
        &[
            "query",
            "--format",
            "csv",
            "MATCH (h:H) RETURN h.n ORDER BY h.n",
        ],
    );
    assert_eq!(
        rows.split_whitespace().collect::<Vec<_>>(),
        ["h.n", "1", "2", "3"]
    );
}

/// `gc` keeps what a save left behind for the grace period, and says so.
#[test]
fn gc_deletes_unreachable_objects_when_told_to() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("graph");
    let run = |args: &[&str]| {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    };
    let bin = env!("CARGO_BIN_EXE_acetone");
    let init = Command::new(bin).arg("init").arg(&repo).output();
    assert!(init.expect("init").status.success());
    run(&["declare-label", "Host", "--key", "name"]);
    run(&["query", "CREATE (:Host {name: 'a'})"]);

    assert!(!run(&["gc", "--keep-unreachable"]).contains("unreachable"));
    let kept = run(&["gc"]);
    assert!(kept.contains("deleted 0 unreachable object(s); "), "{kept}");
    assert!(kept.contains(" kept for now"), "{kept}");
    let gone = run(&["gc", "--grace-days", "0"]);
    assert!(gone.contains("; 0 kept for now"), "{gone}");
    assert!(!gone.contains("deleted 0 "), "{gone}");
    assert!(run(&["fsck"]).contains("clean"));
    assert!(run(&["query", "MATCH (h:Host) RETURN h.name"]).contains('a'));

    let both = acetone(&repo, &["gc", "--grace-days", "3", "--keep-unreachable"]);
    assert!(!both.status.success());
}

/// acetone-dxhx.6: both commands commit only their own rewrite, and a rekey
/// under a key of several properties needs a value for each.
#[test]
fn rekey_and_rename_rel_type_refuse_other_work_and_part_of_a_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());
    let ok = |args: &[&str]| {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    };
    let refused = |args: &[&str], expected: &str| {
        let out = acetone(&repo, args);
        assert!(!out.status.success(), "{args:?} must refuse");
        assert!(
            stderr(&out).contains(expected),
            "{args:?}: {}",
            stderr(&out)
        );
    };
    ok(&["declare-label", "H", "--key", "name"]);
    ok(&["declare-label", "P", "--key", "x", "--key", "y"]);
    ok(&["declare-rel-type", "OLD"]);
    ok(&[
        "query",
        "CREATE (:H {name: 'a'})-[:OLD]->(:H {name: 'b'}), (:P {x: 1, y: 2})",
    ]);

    let rekey = ["rekey", "H", "'a'", "'z'", "-m", "r"];
    let rename = ["rename-rel-type", "OLD", "NEW", "-m", "r"];
    refused(&rekey, "uncommitted changes");
    refused(&rename, "uncommitted changes");
    ok(&["commit", "-m", "seed"]);
    refused(&["rekey", "H", "'a'", "'a'", "-m", "r"], "to the same key");
    refused(
        &["rekey", "P", "1", "3", "-m", "r"],
        "label \"P\" has the key (\"x\", \"y\"), which takes 2 value(s), not 1",
    );
    ok(&["rekey", "P", "[1, 2]", "[1, 3]", "-m", "r"]);
    ok(&rekey);
    ok(&rename);
}

/// ADR-0094: `put-node` takes only declared labels, and every way to declare a
/// key over nodes that contradict it is refused with the nodes listed.
#[test]
fn put_node_and_key_declarations_keep_records_and_keys_in_step() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    assert!(init(&repo).status.success());

    let out = acetone(&repo, &["put-node", "L", "1"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("unknown label \"L\" (not declared in the schema)"),
        "{}",
        stderr(&out)
    );

    // Nodes under an undeclared label, as an earlier version could leave.
    {
        use acetone_core::graph::repo::Repository;
        use acetone_core::model::Value;
        use acetone_core::model::graph_keys::NodeKey;
        use acetone_core::model::records::NodeRecord;
        let graph = Repository::open(&repo).expect("open");
        let mut tx = graph.begin_write().expect("begin");
        let key = NodeKey::new("L", vec![Value::Int(1)]).expect("key");
        let props = [("p".to_owned(), Value::Int(5))].into_iter().collect();
        tx.put_node(&key, &NodeRecord::new([], props)).expect("put");
        tx.save().expect("save");
    }
    let schema = dir.path().join("schema.json");
    std::fs::write(&schema, r#"{"labels": [{"name": "L", "key": ["p"]}]}"#).expect("write");
    for args in [
        &["declare-label", "L", "--key", "p"][..],
        &["schema", "apply", schema.to_str().unwrap()],
    ] {
        let out = acetone(&repo, args);
        assert!(!out.status.success(), "{args:?} must refuse");
        assert!(
            stderr(&out).contains("\"L\" [1] holds \"p\" = 5 beside it"),
            "{args:?}: {}",
            stderr(&out)
        );
    }

    // The way on that the message gives, and a write that repeats the fault.
    let out = acetone(
        &repo,
        &["declare-index", "ix", "--label", "L", "--property", "id"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let out = acetone(&repo, &["declare-label", "L", "--key", "id"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (n:L) WHERE n.id = 1 RETURN n.p",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&out).trim(), "n.p\n5", "{}", stderr(&out));
    let out = acetone(&repo, &["fsck"]);
    assert!(out.status.success(), "{}", stdout(&out));
    let out = acetone(&repo, &["put-node", "L", "2", "--prop", "id=3"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("contradicts its label's key"),
        "{}",
        stderr(&out)
    );

    // A record may repeat its key; a rekey must not leave the old value behind.
    for args in [
        &["put-node", "L", "2", "--prop", "id=2"][..],
        &["commit", "-m", "seed"],
        &["rekey", "L", "2", "3", "-m", "rekey"],
    ] {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    }
    let out = acetone(
        &repo,
        &[
            "query",
            "MATCH (n:L {id: 3}) RETURN n.id",
            "--format",
            "csv",
        ],
    );
    assert_eq!(stdout(&out).trim(), "n.id\n3", "{}", stderr(&out));
}

/// `status` tells an interrupted checkout from uncommitted work, and its advice
/// works (acetone-dxhx.8).
#[test]
fn status_names_an_interrupted_checkout_and_the_way_out() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("g");
    assert!(init(&repo).status.success());
    let run = |args: &[&str]| {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    };
    let head = |branch: &str| {
        std::fs::write(repo.join("HEAD"), format!("ref: refs/heads/{branch}\n")).expect("HEAD");
    };
    let at = || -> serde_json::Value {
        serde_json::from_str(&run(&["status", "--json"])).expect("JSON")
    };
    run(&["declare-label", "H", "--key", "n"]);
    run(&["commit", "-m", "schema"]);
    run(&["branch", "other"]);
    run(&["checkout", "other"]);
    run(&["query", "CREATE (:H {n: 1})"]);
    assert_eq!(at()["workspace_commit"], serde_json::Value::Null);
    assert!(!run(&["status"]).contains("no changes of its own"));
    run(&["commit", "-m", "one"]);
    let tip = at()["head"].as_str().expect("a head").to_owned();
    assert_eq!(at()["workspace_commit"], serde_json::Value::Null);

    // The workspace has moved to `other` and HEAD has not.
    head("main");
    let status = run(&["status"]);
    assert!(status.contains("On branch main"), "{status}");
    assert!(status.contains(&format!("at commit {tip}")), "{status}");
    assert!(status.contains("run it again"), "{status}");
    assert_eq!(at()["workspace_commit"], tip.as_str());
    run(&["checkout", "other"]);
    assert_eq!(at()["workspace"], "clean");
    head("main");
    run(&["discard"]);
    assert_eq!(at()["workspace"], "clean");
    assert_eq!(at()["nodes"], 0);

    // On a branch with no commits `discard` would empty the workspace, so it
    // is not the advice.
    head("mian");
    let status = run(&["status"]);
    assert!(
        status.contains("check out the branch you meant"),
        "{status}"
    );
    assert!(!status.contains("discard"), "{status}");
    assert!(status.contains("merge into it was interrupted"), "{status}");
    run(&["checkout", "main"]);
    assert_eq!(at()["workspace"], "clean");

    // A detached HEAD names no branch, and has a commit to go back to.
    std::fs::write(repo.join("HEAD"), format!("{tip}\n")).expect("detach");
    let status = run(&["status"]);
    assert!(status.contains("Not on any branch"), "{status}");
    assert!(status.contains("no changes of its own"), "{status}");
    assert!(!status.contains("HEAD names a branch"), "{status}");
    run(&["discard"]);
    assert_eq!(at()["workspace"], "clean");
    assert_eq!(at()["nodes"], 1);
}
