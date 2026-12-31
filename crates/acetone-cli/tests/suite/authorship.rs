//! Caller-supplied authorship end to end (acetone-gid, ADR-0079): the CLI's
//! `--author` on `commit`, `import`, `merge` and `tag`, its
//! `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL` fallback, and the daemon's
//! `params.author` on `commit`, `import` and `merge`. Every surface is read
//! back twice — through `acetone log --json` and through git itself — and
//! refuses a header-injection attempt with a typed error. The daemon never
//! reads an ambient identity: a commit without `params.author` is neutral
//! even when the daemon's own environment carries `GIT_AUTHOR_*`.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value as Json, json};

use crate::common::{
    Daemon, acetone, command, conflicted_merge, hello, init, ok, refused, terminal, verb,
    write_frame,
};

const NEUTRAL_NAME: &str = "acetone";
const NEUTRAL_EMAIL: &str = "acetone@acetone.invalid";
const INJECTED: &str = "Eve <eve@example.com>\ncommitter Mallory <m@example.com>";

/// Run the CLI with `env` set. No other `GIT_AUTHOR_*` reaches it.
fn acetone_env(repo: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    command(repo, args)
        .envs(env.iter().copied())
        .output()
        .expect("run acetone")
}

/// A repository with a committed `Doc` label and one committed node.
fn seeded(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let repo = dir.path().join("repo");
    init(&repo);
    ok(&acetone(
        &repo,
        &["declare-label", "Doc", "--key", "id", "--type", "id:string"],
    ));
    ok(&acetone(&repo, &["put-node", "Doc", "'d1'"]));
    ok(&acetone(&repo, &["commit", "-m", "base"]));
    repo
}

/// The newest commit's `{author, committer}` per `acetone log --json`.
fn log_head(repo: &Path) -> Json {
    let log: Json = serde_json::from_str(&ok(&acetone(repo, &["log", "--json"]))).expect("json");
    log[0].clone()
}

/// `git log -1 --format=...` on `rev`: git's own reading of the object.
fn git_format(repo: &Path, rev: &str, format: &str) -> String {
    let out = Command::new("git")
        .args([
            "-C",
            repo.to_str().unwrap(),
            "log",
            "-1",
            &format!("--format={format}"),
            rev,
        ])
        .output()
        .expect("git log");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

fn head_hash(repo: &Path) -> String {
    log_head(repo)["hash"].as_str().expect("hash").to_owned()
}

/// Author and committer of `hash`, both via `log --json` (when it is the
/// head) and via git, asserting the two readings agree.
fn assert_identity(repo: &Path, name: &str, email: &str) {
    let head = log_head(repo);
    assert_eq!(
        head["author"],
        json!({"name": name, "email": email}),
        "{head}"
    );
    assert_eq!(
        head["committer"],
        json!({"name": NEUTRAL_NAME, "email": NEUTRAL_EMAIL}),
        "the committer stays acetone's own: {head}"
    );
    let hash = head["hash"].as_str().unwrap();
    assert_eq!(
        git_format(repo, hash, "%an <%ae>"),
        format!("{name} <{email}>")
    );
    assert_eq!(
        git_format(repo, hash, "%cn <%ce>"),
        format!("{NEUTRAL_NAME} <{NEUTRAL_EMAIL}>")
    );
}

// --- CLI ---------------------------------------------------------------------

#[test]
fn cli_commit_author_round_trips() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(&dir);
    // The seed commit had no author and no environment: neutral.
    assert_identity(&repo, NEUTRAL_NAME, NEUTRAL_EMAIL);
    ok(&acetone(&repo, &["put-node", "Doc", "'d2'"]));
    ok(&acetone(
        &repo,
        &[
            "commit",
            "-m",
            "two",
            "--author",
            "Ada Lovelace <ada@example.com>",
        ],
    ));
    assert_identity(&repo, "Ada Lovelace", "ada@example.com");
}

#[test]
fn cli_falls_back_to_git_author_env_and_the_flag_wins() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(&dir);
    let env = [
        ("GIT_AUTHOR_NAME", "Env Person"),
        ("GIT_AUTHOR_EMAIL", "env@example.com"),
    ];
    ok(&acetone(&repo, &["put-node", "Doc", "'d2'"]));
    ok(&acetone_env(&repo, &["commit", "-m", "env"], &env));
    assert_identity(&repo, "Env Person", "env@example.com");

    ok(&acetone(&repo, &["put-node", "Doc", "'d3'"]));
    ok(&acetone_env(
        &repo,
        &[
            "commit",
            "-m",
            "flag",
            "--author",
            "Flag <flag@example.com>",
        ],
        &env,
    ));
    assert_identity(&repo, "Flag", "flag@example.com");
}

#[test]
fn cli_refuses_half_an_env_identity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(&dir);
    let before = head_hash(&repo);
    ok(&acetone(&repo, &["put-node", "Doc", "'d2'"]));
    let err = refused(&acetone_env(
        &repo,
        &["commit", "-m", "half"],
        &[("GIT_AUTHOR_NAME", "Only Name")],
    ));
    assert!(err.contains("GIT_AUTHOR_EMAIL"), "{err}");
    assert_eq!(head_hash(&repo), before);
}

#[test]
fn cli_refuses_injected_authors_on_every_surface() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(&dir);
    let before = head_hash(&repo);
    ok(&acetone(&repo, &["put-node", "Doc", "'d2'"]));

    let err = refused(&acetone(
        &repo,
        &["commit", "-m", "x", "--author", INJECTED],
    ));
    assert!(err.contains("invalid signature"), "commit: {err}");
    // The env path is checked by the same rule.
    let err = refused(&acetone_env(
        &repo,
        &["commit", "-m", "x"],
        &[
            ("GIT_AUTHOR_NAME", "Eve"),
            ("GIT_AUTHOR_EMAIL", "e@x>\ncommitter M <m@x"),
        ],
    ));
    assert!(err.contains("invalid signature"), "env: {err}");
    assert_eq!(head_hash(&repo), before, "nothing committed");

    let err = refused(&acetone(&repo, &["tag", "v1", "--author", INJECTED]));
    assert!(err.contains("invalid signature"), "tag: {err}");
    let tags = ok(&acetone(&repo, &["tag"]));
    assert!(!tags.contains("v1"), "no tag written: {tags}");

    let err = refused(&acetone(&repo, &["merge", "main", "--author", INJECTED]));
    assert!(err.contains("invalid signature"), "merge: {err}");

    let csv = dir.path().join("hosts.csv");
    std::fs::write(&csv, "id\nd9\n").expect("write csv");
    let err = refused(&acetone(
        &repo,
        &[
            "import",
            "--format",
            "csv",
            csv.to_str().unwrap(),
            "--label",
            "Doc",
            "--author",
            INJECTED,
        ],
    ));
    assert!(err.contains("invalid signature"), "import: {err}");
    assert_eq!(head_hash(&repo), before, "nothing committed");
}

#[test]
fn cli_import_author_round_trips() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(&dir);
    let csv = dir.path().join("docs.csv");
    std::fs::write(&csv, "id\nd7\nd8\n").expect("write csv");
    ok(&acetone(
        &repo,
        &[
            "import",
            "--format",
            "csv",
            csv.to_str().unwrap(),
            "--label",
            "Doc",
            "--author",
            "Importer <imp@example.com>",
        ],
    ));
    assert_identity(&repo, "Importer", "imp@example.com");
}

#[test]
fn cli_clean_merge_commit_author_round_trips() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(&dir);
    ok(&acetone(&repo, &["branch", "feature"]));
    ok(&acetone(&repo, &["checkout", "feature"]));
    ok(&acetone(&repo, &["put-node", "Doc", "'f1'"]));
    ok(&acetone(&repo, &["commit", "-m", "feature"]));
    ok(&acetone(&repo, &["checkout", "main"]));
    ok(&acetone(&repo, &["put-node", "Doc", "'m1'"]));
    ok(&acetone(&repo, &["commit", "-m", "main"]));
    let out = ok(&acetone(
        &repo,
        &["merge", "feature", "--author", "Merger <merge@example.com>"],
    ));
    assert!(out.contains("merge commit"), "{out}");
    assert_identity(&repo, "Merger", "merge@example.com");
    assert_eq!(
        git_format(&repo, &head_hash(&repo), "%p")
            .split(' ')
            .count(),
        2
    );
}

/// A merge that stopped on a conflict takes its author from the commit that
/// finishes it.
#[test]
fn cli_commit_that_finishes_a_merge_records_its_author() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    conflicted_merge(
        &repo,
        &[&["declare-label", "Doc", "--key", "id", "--type", "id:string"]],
        &[&["put-node", "Doc", "'d1'", "--prop", "v=1"]],
        &[&["put-node", "Doc", "'d1'", "--prop", "v=2"]],
    );
    ok(&acetone(&repo, &["resolve", "--all-ours"]));
    let author = "Merger <merge@example.com>";
    ok(&acetone(
        &repo,
        &["commit", "-m", "merged", "--author", author],
    ));
    assert_identity(&repo, "Merger", "merge@example.com");
    let parents = git_format(&repo, &head_hash(&repo), "%p");
    assert_eq!(parents.split(' ').count(), 2);
}

#[test]
fn cli_tag_author_round_trips() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(&dir);
    ok(&acetone(
        &repo,
        &["tag", "v1", "--author", "Tagger <tag@example.com>"],
    ));
    let out = Command::new("git")
        .args([
            "-C",
            repo.to_str().unwrap(),
            "cat-file",
            "tag",
            "refs/tags/v1",
        ])
        .output()
        .expect("git cat-file");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tag = String::from_utf8(out.stdout).expect("utf-8");
    assert!(
        tag.lines()
            .any(|l| l.starts_with("tagger Tagger <tag@example.com> ")),
        "{tag}"
    );
    // The env fallback reaches tags too.
    ok(&acetone_env(
        &repo,
        &["tag", "v2"],
        &[
            ("GIT_AUTHOR_NAME", "Env Tagger"),
            ("GIT_AUTHOR_EMAIL", "envtag@example.com"),
        ],
    ));
    let out = Command::new("git")
        .args([
            "-C",
            repo.to_str().unwrap(),
            "cat-file",
            "tag",
            "refs/tags/v2",
        ])
        .output()
        .expect("git cat-file");
    let tag = String::from_utf8(out.stdout).expect("utf-8");
    assert!(
        tag.lines()
            .any(|l| l.starts_with("tagger Env Tagger <envtag@example.com> ")),
        "{tag}"
    );
}

// --- daemon ------------------------------------------------------------------

/// Start `acetone serve` with `GIT_AUTHOR_*` set in ITS environment: the
/// daemon must never stamp its launcher's identity on a client's commit.
fn start_daemon(repo: &Path, socket: &Path) -> Daemon {
    Daemon::start(
        repo,
        socket,
        &[],
        &[
            ("GIT_AUTHOR_NAME", "Daemon Launcher"),
            ("GIT_AUTHOR_EMAIL", "launcher@example.com"),
        ],
    )
}

fn stage(s: &mut UnixStream, id: u64, key: &str) {
    let r = verb(
        s,
        json!({"id": id, "verb": "query",
               "params": {"cypher": format!("CREATE (:Doc {{id: '{key}'}})")}}),
    );
    assert!(r.get("ok").is_some(), "{r}");
}

#[test]
fn daemon_commit_without_author_is_neutral_despite_its_environment() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    stage(&mut s, 1, "d2");
    let c = verb(
        &mut s,
        json!({"id": 2, "verb": "commit", "params": {"message": "anon"}}),
    );
    assert!(c["ok"]["commit"].is_string(), "{c}");
    assert_identity(&repo, NEUTRAL_NAME, NEUTRAL_EMAIL);
}

#[test]
fn daemon_commit_author_round_trips() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    stage(&mut s, 1, "d2");
    let c = verb(
        &mut s,
        json!({"id": 2, "verb": "commit", "params": {
            "message": "authored",
            "author": {"name": "Ada Lovelace", "email": "ada@example.com"},
        }}),
    );
    assert!(c["ok"]["commit"].is_string(), "{c}");
    assert_identity(&repo, "Ada Lovelace", "ada@example.com");
}

#[test]
fn daemon_refuses_bad_authors_with_typed_errors_and_survives() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(&dir);
    let before = head_hash(&repo);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    stage(&mut s, 1, "d2");

    let injected = json!({"name": "Eve", "email": "eve@example.com>\ncommitter M <m@x"});
    let e = verb(
        &mut s,
        json!({"id": 2, "verb": "commit",
               "params": {"message": "x", "author": injected}}),
    );
    assert_eq!(e["error"]["kind"], "invalid-author", "{e}");
    let e = verb(
        &mut s,
        json!({"id": 3, "verb": "merge",
               "params": {"refspec": "main", "author": injected}}),
    );
    assert_eq!(e["error"]["kind"], "invalid-author", "{e}");
    // The wrong shape is a bad request, not a silently dropped author.
    for bad in [
        json!("Ada <ada@example.com>"),
        json!({"name": "Ada"}),
        // An unknown key is refused, never silently dropped.
        json!({"name": "Ada", "email": "ada@example.com", "emial": "typo"}),
    ] {
        let e = verb(
            &mut s,
            json!({"id": 4, "verb": "commit",
                   "params": {"message": "x", "author": bad}}),
        );
        assert_eq!(e["error"]["kind"], "bad-request", "{e}");
    }
    // Import drains its payload before refusing, so the connection stays
    // in sync.
    write_frame(
        &mut s,
        &json!({"id": 5, "verb": "import",
                "params": {"format": "ndjson", "label": "Doc", "author": injected}}),
    );
    write_frame(&mut s, &json!({"id": 5, "chunk": "{\"id\":\"d9\"}\n"}));
    write_frame(&mut s, &json!({"id": 5, "chunk_end": true}));
    let e = terminal(&mut s);
    assert_eq!(e["error"]["kind"], "invalid-author", "{e}");

    // Security review (acetone-d5is.12): surrounding whitespace would not
    // read back as written, and one frame must not write megabytes of
    // identity into history.
    for (id, author) in [
        (10, json!({"name": "  Eve  ", "email": "eve@example.com"})),
        (11, json!({"name": "Eve", "email": " eve@example.com "})),
        (
            12,
            json!({"name": "E".repeat(1025), "email": "eve@example.com"}),
        ),
        (13, json!({"name": "Eve", "email": "e".repeat(1025)})),
    ] {
        let e = verb(
            &mut s,
            json!({"id": id, "verb": "commit",
                   "params": {"message": "x", "author": author}}),
        );
        assert_eq!(e["error"]["kind"], "invalid-author", "{e}");
    }
    assert_eq!(head_hash(&repo), before, "nothing committed");

    // The connection survives: a good commit still lands.
    let c = verb(
        &mut s,
        json!({"id": 6, "verb": "commit", "params": {"message": "fine"}}),
    );
    assert!(c["ok"]["commit"].is_string(), "{c}");
}

#[test]
fn daemon_merge_and_import_author_round_trip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);

    // Import with an author.
    write_frame(
        &mut s,
        &json!({"id": 1, "verb": "import", "params": {
            "format": "ndjson", "label": "Doc",
            "author": {"name": "Importer", "email": "imp@example.com"},
        }}),
    );
    write_frame(&mut s, &json!({"id": 1, "chunk": "{\"id\":\"d5\"}\n"}));
    write_frame(&mut s, &json!({"id": 1, "chunk_end": true}));
    let r = terminal(&mut s);
    assert_eq!(r["ok"]["imported"], true, "{r}");
    assert_identity(&repo, "Importer", "imp@example.com");

    // Diverge main and feature, then a clean merge with an author.
    let b = verb(
        &mut s,
        json!({"id": 2, "verb": "branch", "params": {"name": "feature"}}),
    );
    assert!(b.get("ok").is_some(), "{b}");
    verb(
        &mut s,
        json!({"id": 3, "verb": "checkout", "params": {"branch": "feature"}}),
    );
    stage(&mut s, 4, "f1");
    verb(
        &mut s,
        json!({"id": 5, "verb": "commit", "params": {"message": "feature"}}),
    );
    verb(
        &mut s,
        json!({"id": 6, "verb": "checkout", "params": {"branch": "main"}}),
    );
    stage(&mut s, 7, "m1");
    verb(
        &mut s,
        json!({"id": 8, "verb": "commit", "params": {"message": "main"}}),
    );
    let m = verb(
        &mut s,
        json!({"id": 9, "verb": "merge", "params": {
            "refspec": "feature",
            "author": {"name": "Merger", "email": "merge@example.com"},
        }}),
    );
    assert_eq!(m["ok"]["outcome"], "merged", "{m}");
    assert_identity(&repo, "Merger", "merge@example.com");
}
