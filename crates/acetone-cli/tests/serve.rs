//! `acetone serve` integration: a raw-socket client (no acetone client
//! library — deliberately, per the phase criterion's non-Rust-client
//! spirit) drives the daemon over a live socket — hello, read and write
//! `query` (with autodeclare coinage), and the `status` verb — plus the
//! shipped Python example as a genuine non-Rust client.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};

fn acetone(repo: &Path, args: &[&str]) -> std::process::Output {
    let bin = env!("CARGO_BIN_EXE_acetone");
    let mut full = vec!["--repo", repo.to_str().unwrap()];
    full.extend_from_slice(args);
    Command::new(bin).args(&full).output().expect("run acetone")
}

fn write_frame(s: &mut impl Write, v: &serde_json::Value) {
    let b = serde_json::to_vec(v).expect("encode");
    s.write_all(&(b.len() as u32).to_be_bytes()).expect("len");
    s.write_all(&b).expect("body");
}

fn read_frame(s: &mut impl Read) -> serde_json::Value {
    let mut len = [0u8; 4];
    s.read_exact(&mut len).expect("len");
    let mut buf = vec![0u8; u32::from_be_bytes(len) as usize];
    s.read_exact(&mut buf).expect("body");
    serde_json::from_slice(&buf).expect("json")
}

struct Daemon {
    child: Child,
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_daemon(repo: &Path, socket: &Path) -> Daemon {
    start_daemon_args(repo, socket, &[])
}

fn start_daemon_args(repo: &Path, socket: &Path, extra: &[&str]) -> Daemon {
    start_daemon_env(repo, socket, extra, &[])
}

fn start_daemon_env(repo: &Path, socket: &Path, extra: &[&str], env: &[(&str, &str)]) -> Daemon {
    let bin = env!("CARGO_BIN_EXE_acetone");
    let mut args = vec![
        "--repo",
        repo.to_str().unwrap(),
        "serve",
        "--socket",
        socket.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    let mut cmd = Command::new(bin);
    cmd.args(&args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn daemon");
    // Wait for the readiness line (ADR-0074 §7).
    let stdout = child.stdout.take().expect("stdout");
    let mut lines = BufReader::new(stdout).lines();
    let ready = lines.next().expect("readiness line").expect("read");
    let ready: serde_json::Value = serde_json::from_str(&ready).expect("readiness json");
    assert_eq!(ready["ready"], true, "{ready}");
    assert_eq!(ready["protocol"], 1);
    Daemon { child }
}

fn seeded_repo(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let repo = dir.path().join("repo");
    let bin = env!("CARGO_BIN_EXE_acetone");
    assert!(
        Command::new(bin)
            .args(["init", repo.to_str().unwrap()])
            .output()
            .expect("init")
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["declare-label", "Doc", "--key", "id"])
            .status
            .success()
    );
    assert!(
        acetone(
            &repo,
            &["put-node", "Doc", "'d1'", "--prop", "title=\"one\""]
        )
        .status
        .success()
    );
    assert!(
        acetone(&repo, &["put-node", "Doc", "'d2'"])
            .status
            .success()
    );
    repo
}

fn hello(socket: &Path) -> UnixStream {
    let mut s = UnixStream::connect(socket).expect("connect");
    let server_hello = read_frame(&mut s);
    assert_eq!(server_hello["acetone"]["protocol"], 1, "{server_hello}");
    write_frame(&mut s, &serde_json::json!({"acetone": {"protocol": 1}}));
    s
}

#[test]
fn hello_then_streamed_read_query() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    // The socket is 0600 (the kernel ACL IS the auth — ADR-0074 §1).
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&socket)
        .expect("socket meta")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "socket must be 0600");

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query", "params": {
            "cypher": "MATCH (d:Doc) RETURN d.id ORDER BY d.id"
        }}),
    );
    let mut rows = Vec::new();
    loop {
        let frame = read_frame(&mut s);
        assert_eq!(frame["id"], 1);
        if frame.get("row").is_some() {
            rows.push(frame["row"]["values"][0].clone());
        } else {
            assert_eq!(frame["ok"]["rows"], 2, "terminal frame: {frame}");
            break;
        }
    }
    assert_eq!(rows, vec![serde_json::json!("d1"), serde_json::json!("d2")]);
}

#[test]
fn concurrent_connections_and_unknown_verb_and_over_cap_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    // A write is served (no longer refused) — a second connection then
    // sees it, proving the workspace advanced.
    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 7, "verb": "query", "params": {
            "cypher": "CREATE (:Doc {id: 'w7'})"
        }}),
    );
    let frame = read_frame(&mut s);
    assert_eq!(frame["ok"]["write"]["nodes_created"], 1, "{frame}");

    // A second connection works while the first stays open.
    let mut s2 = hello(&socket);
    write_frame(
        &mut s2,
        &serde_json::json!({"id": 8, "verb": "query", "params": {
            "cypher": "MATCH (d:Doc) RETURN count(d)"
        }}),
    );
    let row = read_frame(&mut s2);
    // 2 seeded + the w7 node just created above.
    assert_eq!(row["row"]["values"][0], 3, "{row}");
    let done = read_frame(&mut s2);
    assert_eq!(done["ok"]["rows"], 1);

    // Unknown verbs refuse typed; the connection survives.
    write_frame(&mut s, &serde_json::json!({"id": 9, "verb": "frobnicate"}));
    let frame = read_frame(&mut s);
    assert_eq!(frame["error"]["kind"], "unknown-verb", "{frame}");

    // An over-cap frame is refused at the framing layer: the daemon says so
    // and drops the connection rather than allocating.
    let mut s3 = UnixStream::connect(&socket).expect("connect");
    let _ = read_frame(&mut s3);
    s3.write_all(&(20 * 1024 * 1024u32).to_be_bytes())
        .expect("len");
    let frame = read_frame(&mut s3);
    assert_eq!(frame["error"]["kind"], "bad-request", "{frame}");
    let mut probe = [0u8; 1];
    // The daemon closes on us; reading eventually errors or EOFs.
    let closed = matches!(s3.read(&mut probe), Ok(0) | Err(_));
    assert!(closed, "over-cap frame must close the connection");

    // A second daemon on the same worktree refuses — since ADR-0077 the
    // exclusivity lock fires before the socket is even examined (the
    // live-socket refusal remains for a cross-worktree path collision).
    let out = acetone(&repo, &["serve", "--socket", socket.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("already serving this worktree"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// acetone-6g5.8: nothing is wrong with the branch that is checked out.
#[test]
fn a_branch_in_a_repository_with_no_commit_is_refused_as_no_commits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    let frame = verb(
        &mut s,
        serde_json::json!({"id": 1, "verb": "branch", "params": {"name": "side"}}),
    );
    assert_eq!(frame["error"]["kind"], "no-commits", "{frame}");
}

#[test]
fn typed_errors_carry_kind_and_span() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);

    // A syntax error is kind "parse" with a rendered span, distinct from
    // other failures (PR #259 review major 6).
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query", "params": {"cypher": "MATCH ("}}),
    );
    let frame = read_frame(&mut s);
    assert_eq!(frame["error"]["kind"], "parse", "{frame}");
    let msg = frame["error"]["message"].as_str().expect("message");
    assert!(msg.contains("line 1"), "span rendered: {msg}");

    // An unknown label binds as an error of a different kind — the client
    // can tell them apart.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "query",
            "params": {"cypher": "MATCH (n:Nope) RETURN n"}}),
    );
    let frame = read_frame(&mut s);
    assert_eq!(frame["error"]["kind"], "bind", "{frame}");
}

#[test]
fn an_over_cap_result_frame_terminates_typed_not_with_a_bare_eof() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    // A single row far over the 16 MiB frame cap.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query",
            "params": {"cypher": "RETURN range(0, 5000000) AS r"}}),
    );
    let frame = read_frame(&mut s);
    assert_eq!(
        frame["error"]["kind"], "result-too-large",
        "must terminate typed, not EOF: {frame}"
    );
}

/// The daemon's cap is on the rows a query returns, not on those it goes
/// through (ADR-0104).
#[test]
fn the_row_cap_counts_what_a_query_returns() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    let mut last_frame = |cypher: &str| {
        write_frame(
            &mut s,
            &serde_json::json!({"id": 1, "verb": "query", "params": {"cypher": cypher}}),
        );
        loop {
            let frame = read_frame(&mut s);
            if frame.get("row").is_none() {
                return frame;
            }
        }
    };
    let frame = last_frame("UNWIND range(1, 100001) AS x RETURN count(x)");
    assert_eq!(frame["ok"]["rows"], 1, "{frame}");
    let frame = last_frame("UNWIND range(1, 100000) AS x RETURN x");
    assert_eq!(frame["ok"]["rows"], 100_000, "{frame}");
    let frame = last_frame("UNWIND range(1, 100001) AS x RETURN x");
    assert_eq!(frame["error"]["kind"], "result-too-large", "{frame}");
}

/// The daemon's limit on what a query holds is lower than the command line's
/// (ADR-0108). The second list is refused before it is made, so neither query
/// takes a gigabyte.
#[test]
fn a_query_may_hold_less_than_from_the_command_line() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    let mut last_frame = |cypher: &str| {
        write_frame(
            &mut s,
            &serde_json::json!({"id": 1, "verb": "query", "params": {"cypher": cypher}}),
        );
        loop {
            let frame = read_frame(&mut s);
            if frame.get("row").is_none() {
                return frame;
            }
        }
    };
    let frame = last_frame("WITH range(1, 1000000) AS a RETURN size(a), size(range(1, 1000000))");
    assert_eq!(frame["ok"]["rows"], 1, "{frame}");
    let frame = last_frame("WITH range(1, 1500000) AS a RETURN size(a), size(range(1, 10000000))");
    assert_eq!(frame["error"]["kind"], "exec", "{frame}");
    let message = frame["error"]["message"].as_str().expect("a message");
    assert!(message.contains("memory resource limit"), "{message}");
    // The daemon goes on.
    let frame = last_frame("RETURN 1");
    assert_eq!(frame["ok"]["rows"], 1, "{frame}");
}

#[test]
fn a_stale_socket_from_a_dead_daemon_is_reclaimed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    {
        let _daemon = start_daemon(&repo, &socket);
        // daemon killed on drop here, leaving the socket file behind
    }
    assert!(socket.exists(), "the killed daemon left its socket");
    // A fresh daemon reclaims it rather than refusing.
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query", "params": {"cypher": "RETURN 1 AS n"}}),
    );
    let row = read_frame(&mut s);
    assert_eq!(row["row"]["values"][0], 1, "{row}");
}

#[test]
fn a_truncated_frame_does_not_wedge_the_daemon() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    // One connection declares a body it never sends: the read timeout
    // ends it rather than parking a thread forever. We don't wait the
    // full timeout here — we assert a SECOND connection still works
    // immediately, i.e. the stall didn't take the daemon down.
    let mut stalled = UnixStream::connect(&socket).expect("connect");
    let _ = read_frame(&mut stalled); // server hello
    stalled.write_all(&100u32.to_be_bytes()).expect("len only");
    // never send the 100 bytes

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query", "params": {"cypher": "RETURN 1 AS n"}}),
    );
    let row = read_frame(&mut s);
    assert_eq!(row["row"]["values"][0], 1, "daemon stays responsive: {row}");
}

/// A slow-READER peer (sends a valid query, never reads the large result)
/// must not starve query permits: the write timeout ends its stalled
/// send so a second client still executes (PR #259 re-review M2).
#[test]
fn a_slow_reader_does_not_starve_the_query_permits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    // One query permit makes the starvation deterministic: if the stalled
    // reader held it indefinitely, the second client could never run.
    // A 2s IO timeout (not the 30s production default) so the release is
    // provable fast; one query permit makes the starvation deterministic.
    let _daemon = start_daemon_env(
        &repo,
        &socket,
        &["--max-concurrent", "1"],
        &[("ACETONE_SERVE_IO_TIMEOUT_SECS", "2")],
    );

    // A big result the peer never reads — its send blocks in write_all
    // under the query permit, until the write timeout fires.
    let mut stalled = hello(&socket);
    write_frame(
        &mut stalled,
        &serde_json::json!({"id": 1, "verb": "query",
            "params": {"cypher": "UNWIND range(0, 90000) AS i RETURN i, 'xxxxxxxxxxxxxxxxxxxx' AS p"}}),
    );
    // Do NOT read from `stalled`.

    // A second client must complete well within the 30s write timeout
    // window — proving the permit is not held forever.
    let start = std::time::Instant::now();
    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "query", "params": {"cypher": "RETURN 1 AS n"}}),
    );
    let row = read_frame(&mut s);
    assert_eq!(row["row"]["values"][0], 1, "second client served: {row}");
    // The stalled reader's write blocks under the one permit until the 2s
    // timeout releases it; the second client then runs. Well under 10s
    // proves the permit is not held forever (pre-M2-fix it was).
    assert!(
        start.elapsed() < std::time::Duration::from_secs(10),
        "the permit must release on the write timeout, not be held forever: {:?}",
        start.elapsed()
    );
}

#[test]
fn a_write_query_advances_the_workspace_and_reports_its_summary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    // A write over the socket: create a node, RETURN nothing.
    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query",
            "params": {"cypher": "CREATE (:Doc {id: 'new1'})"}}),
    );
    let ok = read_frame(&mut s);
    assert_eq!(ok["ok"]["write"]["nodes_created"], 1, "write summary: {ok}");

    // A fresh connection sees the committed workspace advance (MVCC +
    // the write path advanced the workspace ref).
    let mut s2 = hello(&socket);
    write_frame(
        &mut s2,
        &serde_json::json!({"id": 2, "verb": "query",
            "params": {"cypher": "MATCH (d:Doc {id: 'new1'}) RETURN d.id"}}),
    );
    let row = read_frame(&mut s2);
    assert_eq!(
        row["row"]["values"][0], "new1",
        "the write is visible: {row}"
    );
    let done = read_frame(&mut s2);
    assert_eq!(done["ok"]["rows"], 1);
}

#[test]
fn a_write_that_returns_rows_streams_them_then_the_write_summary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query",
            "params": {"cypher": "CREATE (d:Doc {id: 'r1'}) RETURN d.id"}}),
    );
    let row = read_frame(&mut s);
    assert_eq!(row["row"]["values"][0], "r1", "the RETURN row: {row}");
    let ok = read_frame(&mut s);
    assert_eq!(
        ok["ok"]["write"]["nodes_created"], 1,
        "then the summary: {ok}"
    );
}

/// Concurrent writes do not deadlock and do not both win (PR #261 review):
/// the query permit is always acquired before the fail-fast writer lock,
/// so no hold-and-wait cycle forms — one write commits, the other returns
/// a typed `graph` (locked) error, both terminate.
#[test]
fn concurrent_writes_do_not_deadlock() {
    use std::sync::mpsc;
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    // Two permits so both handlers run at once and genuinely contend the
    // lock (with one permit they'd serialise at the permit instead).
    let _daemon = start_daemon_args(&repo, &socket, &["--max-concurrent", "2"]);

    let (tx, rx) = mpsc::channel();
    let mut handles = Vec::new();
    for i in 0..2 {
        let socket = socket.clone();
        let tx = tx.clone();
        handles.push(std::thread::spawn(move || {
            let mut s = hello(&socket);
            write_frame(
                &mut s,
                &serde_json::json!({"id": i, "verb": "query",
                    "params": {"cypher": format!("CREATE (:Doc {{id: 'c{i}'}})")}}),
            );
            tx.send(read_frame(&mut s)).expect("send");
        }));
    }
    drop(tx);
    let frames: Vec<serde_json::Value> = rx.iter().collect();
    for h in handles {
        h.join().expect("join");
    }
    // Both terminated (no hang). Exactly the losers, if any, are typed
    // `graph` (locked) errors; at least one succeeded.
    assert_eq!(frames.len(), 2, "both writes must terminate");
    let wins = frames.iter().filter(|f| f.get("ok").is_some()).count();
    let locked = frames
        .iter()
        .filter(|f| f["error"]["kind"] == "locked")
        .count();
    assert!(wins >= 1, "at least one write commits: {frames:?}");
    assert_eq!(
        wins + locked,
        2,
        "losers are typed graph errors: {frames:?}"
    );
}

/// A stale writer lock (a SIGKILLed writer's leftover) is a typed `graph`
/// error with a manual-recovery hint, not a hang — and the daemon keeps
/// serving reads (PR #261 review: this became load-bearing when writes
/// shipped without the ADR-0074 §8 recovery).
#[test]
fn a_live_writer_lock_is_a_typed_error_not_a_hang() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    // Plant a LIVE lock — naming this test process's own pid — in the repo's
    // git dir. (A *stale* lock is now recovered, ADR-0074 §8, covered by
    // `the_daemon_recovers_a_stale_writer_lock_but_not_a_live_one`; a live
    // lock must still surface a typed error without wedging the daemon.)
    let lock = repo.join("acetone-writer.lock");
    std::fs::write(&lock, format!("pid={} unix-time=1\n", std::process::id())).expect("plant lock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query",
            "params": {"cypher": "CREATE (:Doc {id: 'x'})"}}),
    );
    let frame = read_frame(&mut s);
    assert_eq!(
        frame["error"]["kind"], "locked",
        "typed locked error: {frame}"
    );

    // The daemon survives — a read on the same connection still works.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "query", "params": {"cypher": "RETURN 1 AS n"}}),
    );
    let row = read_frame(&mut s);
    assert_eq!(
        row["row"]["values"][0], 1,
        "daemon still serves reads: {row}"
    );
}

/// acetone-pz0k / Phase 11 gate criterion 1: a NON-Rust client drives a full
/// session (hello → write → read) against a live `acetone serve`, using only
/// the documented JSON frame protocol and no acetone library. The worked
/// example under `examples/acetone_daemon_client.py` IS that client; this
/// test runs it. Skipped where python3 is unavailable.
#[test]
fn a_non_rust_python_client_drives_a_full_session() {
    let has_python = Command::new("python3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !has_python {
        eprintln!("skipping a_non_rust_python_client_drives_a_full_session: python3 not found");
        return;
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let bin = env!("CARGO_BIN_EXE_acetone");
    assert!(
        Command::new(bin)
            .args(["init", repo.to_str().unwrap()])
            .output()
            .expect("init")
            .status
            .success()
    );
    // The example imports/writes `Demo {id}` nodes; import needs a clean
    // workspace, so declare the label and commit before serving.
    assert!(
        acetone(&repo, &["declare-label", "Demo", "--key", "id"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "setup"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/acetone_daemon_client.py"
    );
    // More than one frame can hold, so the client has to send it in pieces.
    // Most characters here take three bytes, and the lines do not divide a
    // piece evenly, so some pieces would end inside a character.
    let line = |n: usize| {
        let text = "\u{2020}".repeat(20_000);
        format!("{{\"id\": \"big-{n}\", \"text\": \"{text}\"}}\n")
    };
    let large: String = (0..300).map(line).collect();
    assert!(large.len() > 16 * 1024 * 1024);
    let file = dir.path().join("large.ndjson");
    std::fs::write(&file, large).expect("write the source");
    let out = Command::new("python3")
        .arg(script)
        .arg(&socket)
        .arg(&file)
        .output()
        .expect("run python client");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "the non-Rust client failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
    // Every verb answered as it should.
    for expected in [
        "not sent: UnicodeEncodeError",
        "'nodes': 2, 'repeated': 0",
        "'nodes': 300",
        "read: ['d.id'] -> [['from-python']]",
        r#"parameterised: [["x' }) DETACH DELETE (d) //"]]"#,
        "schema-applied: {'applied': 1} ['label \"Note\": add'",
        "'relationships_created': 1",
        "status: {'branch': 'main'",
        "'outcome': 'fast-forward'",
        "conflict: text ours theirs",
        "aborted: {'aborted': True}",
        "resolved: {'resolved': 1}",
        "after resolve: [['theirs']]",
        "report: {'conflicts': 0, 'edges': 0, 'nodes': 1} [['n2']]",
        "report begins: # ",
        "exported Note: 2 rows",
        "exported: ['Demo', 'Note', 'relates to']",
        "discarded: {'discarded': True}",
        "after discard: []",
        "refused: no-such-branch",
        "fsck: ({'advisories': 0, 'clean': True, 'errors': 0}, [])",
    ] {
        assert!(stdout.contains(expected), "no {expected:?} in {stdout}");
    }
    // The large import arrived whole.
    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query", "params": {"cypher":
            "MATCH (d:Demo) WHERE d.text = $text RETURN count(d)",
            "parameters": {"text": "\u{2020}".repeat(20_000)}}}),
    );
    assert_eq!(read_frame(&mut s)["row"]["values"][0], 300);
    // The client's author (acetone-gid) and trailer reach the commits.
    let log = acetone(&repo, &["log", "--json"]);
    let log = String::from_utf8(log.stdout).expect("utf8");
    for expected in ["Python Client", "py@example.com", "Demo-Step"] {
        assert!(log.contains(expected), "no {expected:?} in {log}");
    }
}

#[test]
fn the_status_verb_reports_workspace_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir); // 2 Doc nodes committed
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(&mut s, &serde_json::json!({"id": 1, "verb": "status"}));
    let ok = read_frame(&mut s);
    assert_eq!(ok["ok"]["nodes"], 2, "status reports node count: {ok}");
    assert_eq!(ok["ok"]["edges"], 0, "{ok}");
    assert!(ok["ok"]["branch"].is_string(), "branch present: {ok}");
    // seeded_repo stages the nodes without committing, so the workspace is
    // dirty and there is no head yet — status reports that faithfully. The
    // frame carries the same fields as `status --json` (acetone-sye1): the
    // workspace state as clean/dirty, the schema-entry count, and the merge
    // block (null outside a merge).
    assert_eq!(
        ok["ok"]["workspace"], "dirty",
        "uncommitted workspace is dirty: {ok}"
    );
    assert!(
        ok["ok"]["schema_entries"].as_u64().unwrap() >= 1,
        "the declared label counts as a schema entry: {ok}"
    );
    assert!(ok["ok"]["merge"].is_null(), "no merge in progress: {ok}");
    assert!(ok["ok"]["head"].is_null(), "no commit yet: {ok}");

    // After a write over the socket, a fresh status reflects the new count.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "query", "params": {
            "cypher": "CREATE (:Doc {id: 'd3'})"
        }}),
    );
    let _ = read_frame(&mut s); // the write's terminal ok
    write_frame(&mut s, &serde_json::json!({"id": 3, "verb": "status"}));
    let ok = read_frame(&mut s);
    assert_eq!(ok["ok"]["nodes"], 3, "status sees the socket write: {ok}");
}

/// The status frame reports an in-progress merge exactly as `status --json`
/// does: `merge: {in_progress, conflicts_remaining}` while conflicts stand,
/// `merge: null` once the merge is committed (acetone-sye1). Before this, a
/// daemon embedding had to peek the merge-head git ref and re-run
/// `CALL acetone.conflicts()` to reconstruct merge state.
#[test]
fn the_status_frame_reports_merge_in_progress() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let bin = env!("CARGO_BIN_EXE_acetone");
    assert!(
        Command::new(bin)
            .args(["init", repo.to_str().unwrap()])
            .output()
            .expect("init")
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["declare-label", "Doc", "--key", "id"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "schema"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);

    // Base commit on main, a conflicting edit on each side of a branch.
    verb(
        &mut s,
        serde_json::json!({"id": 1, "verb": "query",
        "params": {"cypher": "CREATE (:Doc {id: 'a1', v: 0})"}}),
    );
    verb(
        &mut s,
        serde_json::json!({"id": 2, "verb": "commit", "params": {"message": "base"}}),
    );
    verb(
        &mut s,
        serde_json::json!({"id": 3, "verb": "branch", "params": {"name": "feature"}}),
    );
    verb(
        &mut s,
        serde_json::json!({"id": 4, "verb": "checkout", "params": {"branch": "feature"}}),
    );
    verb(
        &mut s,
        serde_json::json!({"id": 5, "verb": "query",
        "params": {"cypher": "MATCH (d:Doc {id:'a1'}) SET d.v = 2"}}),
    );
    verb(
        &mut s,
        serde_json::json!({"id": 6, "verb": "commit", "params": {"message": "feature edit"}}),
    );
    verb(
        &mut s,
        serde_json::json!({"id": 7, "verb": "checkout", "params": {"branch": "main"}}),
    );
    verb(
        &mut s,
        serde_json::json!({"id": 8, "verb": "query",
        "params": {"cypher": "MATCH (d:Doc {id:'a1'}) SET d.v = 1"}}),
    );
    verb(
        &mut s,
        serde_json::json!({"id": 9, "verb": "commit", "params": {"message": "main edit"}}),
    );
    let m = verb(
        &mut s,
        serde_json::json!({"id": 10, "verb": "merge", "params": {"refspec": "feature"}}),
    );
    assert_eq!(m["ok"]["outcome"], "conflicts", "a conflicting merge: {m}");

    // Mid-merge: status reports the merge block with the remaining count.
    write_frame(&mut s, &serde_json::json!({"id": 11, "verb": "status"}));
    let st = read_frame(&mut s);
    assert_eq!(st["ok"]["merge"]["in_progress"], true, "{st}");
    assert!(
        st["ok"]["merge"]["conflicts_remaining"].as_u64().unwrap() >= 1,
        "{st}"
    );

    // Resolve and commit; the merge block returns to null.
    verb(
        &mut s,
        serde_json::json!({"id": 12, "verb": "resolve", "params": {"all_ours": true}}),
    );
    verb(
        &mut s,
        serde_json::json!({"id": 13, "verb": "commit", "params": {"message": "merge"}}),
    );
    write_frame(&mut s, &serde_json::json!({"id": 14, "verb": "status"}));
    let st = read_frame(&mut s);
    assert!(st["ok"]["merge"].is_null(), "merge completed: {st}");
}

/// Structural parity: the status frame body is the same JSON document
/// (compared as parsed values) `acetone status --json` prints for the same repository
/// (acetone-sye1) — both render from one gathered set of facts, so parity
/// cannot silently drift.
#[test]
fn the_status_frame_matches_the_cli_json_document() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(&mut s, &serde_json::json!({"id": 1, "verb": "status"}));
    let frame = read_frame(&mut s);

    let cli = acetone(&repo, &["status", "--json"]);
    assert!(cli.status.success(), "{cli:?}");
    let cli: serde_json::Value =
        serde_json::from_slice(&cli.stdout).expect("cli status --json parses");

    assert_eq!(
        frame["ok"], cli,
        "the daemon status frame and the CLI JSON document must be identical"
    );
}

#[test]
fn a_write_coins_a_rel_type_only_with_autodeclare() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    // Without autodeclare, a CREATE naming an undeclared rel-type is refused.
    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query", "params": {
            "cypher": "MATCH (a:Doc {id:'d1'}),(b:Doc {id:'d2'}) CREATE (a)-[:`relates to`]->(b)"
        }}),
    );
    let refused = read_frame(&mut s);
    assert!(
        refused.get("error").is_some(),
        "undeclared rel-type must refuse: {refused}"
    );

    // With autodeclare, the same write coins the type and succeeds.
    let mut s2 = hello(&socket);
    write_frame(
        &mut s2,
        &serde_json::json!({"id": 2, "verb": "query", "params": {
            "cypher": "MATCH (a:Doc {id:'d1'}),(b:Doc {id:'d2'}) CREATE (a)-[:`relates to`]->(b)",
            "autodeclare": true
        }}),
    );
    // Drain rows/advisories to the terminal frame.
    let mut terminal = read_frame(&mut s2);
    while terminal.get("ok").is_none() && terminal.get("error").is_none() {
        terminal = read_frame(&mut s2);
    }
    assert_eq!(
        terminal["ok"]["write"]["relationships_created"], 1,
        "autodeclare coins and creates the edge: {terminal}"
    );
}

#[test]
fn the_schema_apply_verb_applies_a_streamed_document() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    // Request, then stream the document as two chunk frames + chunk_end —
    // no path crosses the wire.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "schema-apply", "params": {}}),
    );
    let doc = r#"{"labels": [{"name": "Widget", "key": ["id"]}]}"#;
    let (a, b) = doc.split_at(20);
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk": a}));
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk": b}));
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk_end": true}));

    // Drain plan advisories to the terminal ok.
    let mut frame = read_frame(&mut s);
    while frame.get("ok").is_none() && frame.get("error").is_none() {
        frame = read_frame(&mut s);
    }
    assert_eq!(frame["ok"]["applied"], 1, "schema applied: {frame}");

    // The label + key are now declared: a Widget create succeeds on the
    // same live workspace.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "query", "params": {
            "cypher": "CREATE (:Widget {id: 'x'})"
        }}),
    );
    let ok = read_frame(&mut s);
    assert_eq!(ok["ok"]["write"]["nodes_created"], 1, "declared: {ok}");
}

/// A relationship type with a required property is refused here as by the CLI
/// (ADR-0121).
#[test]
fn the_schema_apply_verb_refuses_a_required_property_on_a_relationship() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "schema-apply", "params": {}}),
    );
    let doc = r#"{"relationship_types": [{"name": "SEEN", "required": ["at"]}]}"#;
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk": doc}));
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk_end": true}));
    let frame = read_frame(&mut s);
    assert_eq!(frame["error"]["kind"], "schema-apply", "{frame}");
    let message = frame["error"]["message"].as_str().expect("message");
    assert!(
        message.contains(r#""SEEN" with required properties ["at"]"#),
        "{message}"
    );
}

#[test]
fn schema_apply_dry_run_streams_the_plan_without_applying() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "schema-apply", "params": {"dry_run": true}}),
    );
    let doc = r#"{"labels": [{"name": "Widget", "key": ["id"]}]}"#;
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk": doc}));
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk_end": true}));

    let mut saw_plan = false;
    let mut frame = read_frame(&mut s);
    while frame.get("ok").is_none() && frame.get("error").is_none() {
        if frame.get("advisory").is_some() {
            saw_plan = true;
        }
        frame = read_frame(&mut s);
    }
    assert!(saw_plan, "dry run must stream the plan as advisories");
    assert_eq!(frame["ok"]["dry_run"], true, "{frame}");
    assert_eq!(
        frame["ok"]["applied"], 0,
        "dry run applies nothing: {frame}"
    );
}

#[test]
fn an_over_cap_schema_apply_payload_is_refused_and_closes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    // A tiny payload cap so a small doc trips it.
    let _daemon = start_daemon_env(
        &repo,
        &socket,
        &[],
        &[("ACETONE_SERVE_PAYLOAD_MAX_BYTES", "8")],
    );

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "schema-apply", "params": {}}),
    );
    // A chunk larger than 8 bytes.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "chunk": "0123456789abcdef"}),
    );
    let frame = read_frame(&mut s);
    assert_eq!(frame["error"]["kind"], "payload-too-large", "{frame}");
    // The connection is closed after the typed refusal (stream desynced).
    use std::io::Read;
    let mut probe = [0u8; 1];
    let closed = matches!(s.read(&mut probe), Ok(0) | Err(_));
    assert!(closed, "over-cap payload must close the connection");
}

#[test]
fn schema_apply_rejects_a_malformed_chunk_frame_and_closes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "schema-apply", "params": {}}),
    );
    // A chunk frame whose `chunk` is a number, not a string — a protocol
    // violation, not a panic.
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk": 123}));
    let frame = read_frame(&mut s);
    assert_eq!(frame["error"]["kind"], "bad-request", "{frame}");
    assert_eq!(
        frame["id"], 1,
        "the error carries the request id, not a smuggled one"
    );
    use std::io::Read;
    let mut probe = [0u8; 1];
    assert!(
        matches!(s.read(&mut probe), Ok(0) | Err(_)),
        "a malformed chunk stream closes the connection"
    );
}

/// Over a real socket: a misspelt or ill-typed parameter runs nothing, the
/// payload behind it is not read as requests, and a frame that is not JSON is
/// answered before the close (ADR-0113). Every verb and parameter is covered
/// in `serve.rs`'s own tests.
#[test]
fn a_request_the_daemon_cannot_honour_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    for (id, params) in [
        serde_json::json!({"dry_run": "true"}),
        serde_json::json!({"dryrun": true}),
    ]
    .into_iter()
    .enumerate()
    {
        let document = r#"{"labels": [{"name": "New", "key": ["id"]}]}"#;
        write_frame(
            &mut s,
            &serde_json::json!({"id": id, "verb": "schema-apply", "params": params}),
        );
        write_frame(&mut s, &serde_json::json!({"id": id, "chunk": document}));
        write_frame(&mut s, &serde_json::json!({"id": id, "chunk_end": true}));
        let frame = read_frame(&mut s);
        assert_eq!(frame["error"]["kind"], "bad-request", "{frame}");
        assert_eq!(frame["id"], id, "{frame}");
    }
    let schema = verb(&mut s, serde_json::json!({"id": 9, "verb": "schema"}));
    assert_eq!(schema["id"], 9, "{schema}");
    assert_eq!(schema["ok"]["labels"].as_array().map(Vec::len), Some(1));

    s.write_all(b"\0\0\0\x03{]}").expect("write");
    let frame = read_frame(&mut s);
    assert_eq!(frame["error"]["kind"], "bad-request", "{frame}");
    assert!(matches!(s.read(&mut [0]), Ok(0) | Err(_)), "closed");
}

#[test]
fn a_bad_schema_document_is_typed_and_the_connection_survives() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    // A well-formed chunk stream (so the payload is synced) carrying a
    // document with an unknown field — a LOGIC error, not a protocol one.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "schema-apply", "params": {}}),
    );
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "chunk": r#"{"labels": [{"name": "X", "key": ["id"], "bogus": 1}]}"#}),
    );
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk_end": true}));
    let frame = read_frame(&mut s);
    assert_eq!(
        frame["error"]["kind"], "schema-apply",
        "typed doc error: {frame}"
    );

    // The connection survives (payload was fully read, stream synced): a
    // follow-up status works.
    write_frame(&mut s, &serde_json::json!({"id": 2, "verb": "status"}));
    let ok = read_frame(&mut s);
    assert!(
        ok["ok"]["nodes"].is_number(),
        "connection survives a doc error: {ok}"
    );
}

#[test]
fn the_import_verb_streams_a_source_and_commits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let bin = env!("CARGO_BIN_EXE_acetone");
    assert!(
        Command::new(bin)
            .args(["init", repo.to_str().unwrap()])
            .output()
            .expect("init")
            .status
            .success()
    );
    // A declared + committed label, so the workspace is clean before import.
    assert!(
        acetone(&repo, &["declare-label", "Host", "--key", "name"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "schema"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "import", "params": {"format": "ndjson", "label": "Host"}}),
    );
    // Stream the source as chunk frames — no path crosses the wire.
    let src = "{\"name\":\"web1\"}\n{\"name\":\"db1\"}\n{\"name\":\"web1\"}\n";
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk": src}));
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk_end": true}));

    let mut frame = read_frame(&mut s);
    while frame.get("ok").is_none() && frame.get("error").is_none() {
        frame = read_frame(&mut s);
    }
    assert_eq!(frame["ok"]["imported"], true, "imported: {frame}");
    assert_eq!(frame["ok"]["nodes"], 2, "two nodes: {frame}");
    assert_eq!(frame["ok"]["repeated"], 1, "one repeat: {frame}");
    assert_eq!(frame["ok"]["minted"], 0, "each had its key: {frame}");

    // A fresh connection sees the committed import (the workspace advanced).
    let mut s2 = hello(&socket);
    write_frame(
        &mut s2,
        &serde_json::json!({"id": 2, "verb": "query", "params": {
            "cypher": "MATCH (h:Host) RETURN count(h)"
        }}),
    );
    let row = read_frame(&mut s2);
    assert_eq!(
        row["row"]["values"][0], 2,
        "import is committed and visible: {row}"
    );
}

/// The reply counts the rows that were given an `_id` (ADR-0124), apart from
/// the nodes and the repeats.
#[test]
fn the_import_verb_says_how_many_ids_it_made() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let schema = dir.path().join("schema.json");
    std::fs::write(
        &schema,
        r#"{"labels": [{"name": "Note", "surrogate": true}]}"#,
    )
    .expect("write");
    let init = Command::new(env!("CARGO_BIN_EXE_acetone"))
        .args(["init", repo.to_str().unwrap()])
        .output();
    assert!(init.expect("init").status.success());
    let schema = schema.to_str().unwrap();
    assert!(
        acetone(&repo, &["schema", "apply", schema])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "schema"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    let params = serde_json::json!({"format": "ndjson", "label": "Note"});
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "import", "params": params}),
    );
    let src = "{\"t\":1}\n{\"_id\":\"n1\"}\n{\"_id\":null}\n{\"_id\":\"n1\"}\n{\"t\":2}\n";
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk": src}));
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk_end": true}));
    let mut frame = read_frame(&mut s);
    while frame.get("ok").is_none() && frame.get("error").is_none() {
        frame = read_frame(&mut s);
    }
    let ok = &frame["ok"];
    assert_eq!(
        [&ok["nodes"], &ok["repeated"], &ok["minted"]],
        [4, 1, 3],
        "{frame}"
    );
}

/// acetone-3r0z.3 (ADR-0126): as `query` does, `import` declares a relationship
/// type only when asked, and says which.
#[test]
fn the_import_verb_declares_a_type_only_when_asked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let status = acetone(&repo, &["commit", "-m", "seed"]).status;
    assert!(status.success());
    let nodes = acetone(&repo, &["list-nodes", "--json"]);
    let nodes: serde_json::Value = serde_json::from_slice(&nodes.stdout).expect("JSON");
    let label = nodes[0]["label"].as_str().expect("label").to_owned();
    let key = nodes[0]["key"][0].clone();
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    let mut import = |autodeclare: bool| {
        let end = |field: &str| format!("{label}={field}");
        let params = serde_json::json!({
            "format": "ndjson", "edge": "COINED", "from": end("a"), "to": end("b"),
            "autodeclare": autodeclare,
        });
        write_frame(
            &mut s,
            &serde_json::json!({"id": 1, "verb": "import", "params": params}),
        );
        let row = format!("{}\n", serde_json::json!({"a": key, "b": key}));
        write_frame(&mut s, &serde_json::json!({"id": 1, "chunk": row}));
        write_frame(&mut s, &serde_json::json!({"id": 1, "chunk_end": true}));
        let mut frame = read_frame(&mut s);
        while frame.get("ok").is_none() && frame.get("error").is_none() {
            frame = read_frame(&mut s);
        }
        frame
    };
    let frame = import(false);
    let message = frame["error"]["message"].as_str().expect("refused");
    assert!(
        message.contains("unknown relationship type \"COINED\""),
        "{frame}"
    );
    let frame = import(true);
    assert_eq!(frame["ok"]["edges"], 1, "{frame}");
    assert_eq!(
        frame["ok"]["autodeclared"],
        serde_json::json!(["COINED"]),
        "{frame}"
    );
}

#[test]
fn an_over_cap_import_payload_is_refused_and_closes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon_env(
        &repo,
        &socket,
        &[],
        &[("ACETONE_SERVE_PAYLOAD_MAX_BYTES", "8")],
    );

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "import", "params": {"format": "ndjson", "label": "Doc"}}),
    );
    // A source larger than the 8-byte cap, streamed across two chunks to
    // prove the cap is cumulative, not per-frame.
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk": "12345"}));
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk": "67890"}));
    let frame = read_frame(&mut s);
    assert_eq!(frame["error"]["kind"], "payload-too-large", "{frame}");
    use std::io::Read;
    let mut probe = [0u8; 1];
    assert!(
        matches!(s.read(&mut probe), Ok(0) | Err(_)),
        "over-cap import payload must close the connection"
    );
}

#[test]
fn an_import_error_surfaces_its_cause_not_a_bare_importing() {
    let dir = tempfile::tempdir().expect("tempdir");
    // seeded_repo leaves the workspace dirty (uncommitted nodes), so an
    // import refuses — and the frame must name WHY (PR #268 review M1),
    // not the bare outer "importing" context.
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "import", "params": {"format": "ndjson", "label": "Doc"}}),
    );
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "chunk": "{\"id\":\"x\"}\n"}),
    );
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk_end": true}));
    let frame = read_frame(&mut s);
    assert_eq!(frame["error"]["kind"], "import", "{frame}");
    let msg = frame["error"]["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("uncommitted"),
        "the error must name its cause, not a bare 'importing': {msg:?}"
    );
    // The connection survives a logic error (payload was fully read).
    write_frame(&mut s, &serde_json::json!({"id": 2, "verb": "status"}));
    assert!(
        read_frame(&mut s)["ok"]["nodes"].is_number(),
        "connection survives"
    );
}

#[test]
fn the_daemon_recovers_a_stale_writer_lock_but_not_a_live_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let lock = repo.join("acetone-writer.lock");

    // A dead pid: spawn a child and reap it, so its pid names no process.
    let dead_pid = {
        let mut child = Command::new("true").spawn().expect("spawn");
        let pid = child.id();
        child.wait().expect("reap");
        pid
    };

    // A stale lock (dead pid) is recovered: the write goes through.
    std::fs::write(&lock, format!("pid={dead_pid} unix-time=1\n")).expect("plant stale");
    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query", "params": {
            "cypher": "CREATE (:Doc {id: 'recovered'})"
        }}),
    );
    let ok = read_frame(&mut s);
    assert_eq!(
        ok["ok"]["write"]["nodes_created"], 1,
        "the daemon must recover a stale lock and complete the write: {ok}"
    );
    assert!(!lock.exists(), "the stale lock was removed");

    // A LIVE lock (this test process's own pid) is NOT broken: the write
    // is refused, the lock left in place.
    std::fs::write(&lock, format!("pid={} unix-time=1\n", std::process::id())).expect("plant live");
    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "query", "params": {
            "cypher": "CREATE (:Doc {id: 'blocked'})"
        }}),
    );
    let err = read_frame(&mut s);
    assert_eq!(
        err["error"]["kind"], "locked",
        "a live lock must refuse: {err}"
    );
    assert!(lock.exists(), "the live lock must be left in place");
}

fn sigterm(d: &Daemon) {
    signal(d, "-TERM");
}

fn signal(d: &Daemon, name: &str) {
    assert!(
        Command::new("kill")
            .args([name, &d.child.id().to_string()])
            .status()
            .expect("send a signal")
            .success()
    );
}

/// Wait for the daemon to exit on its own, bounded — a drain must not need
/// the test harness's kill-on-drop to terminate it.
fn wait_exit(d: &mut Daemon, secs: u64) -> std::process::ExitStatus {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        if let Some(status) = d.child.try_wait().expect("try_wait") {
            return status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "daemon did not exit within {secs}s of SIGTERM"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// A graceful SIGTERM on an idle daemon: exits 0 promptly of its own accord
/// and unlinks the socket (ADR-0074 §7's anticipated drain, acetone-zavr.5).
#[test]
fn sigterm_on_an_idle_daemon_exits_cleanly_and_unlinks_the_socket() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let mut daemon = start_daemon(&repo, &socket);

    sigterm(&daemon);
    let status = wait_exit(&mut daemon, 10);
    assert!(status.success(), "clean drain exits 0: {status:?}");
    assert!(!socket.exists(), "the drain unlinks the socket");
}

/// Wait until the drain has begun: it unlinks the socket.
fn wait_for_the_drain(socket: &Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while socket.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the drain must unlink the socket promptly"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// Send all of a request but the end of its payload, so that it is in progress
/// until [`finish_the_import`].
fn begin_an_import(s: &mut UnixStream) {
    write_frame(
        s,
        &serde_json::json!({"id": 1, "verb": "import",
            "params": {"format": "ndjson", "label": "Doc"}}),
    );
    write_frame(s, &serde_json::json!({"chunk": "{\"id\": \"late\"}"}));
}

fn finish_the_import(s: &mut UnixStream) -> serde_json::Value {
    write_frame(s, &serde_json::json!({"chunk_end": true}));
    read_frame(s)
}

/// Connections with no request in progress do not hold up the drain, whether
/// or not they have said hello. The limit here is loose, for a busy machine,
/// but far under the 30 seconds that they used to take.
#[test]
fn sigterm_does_not_wait_for_idle_connections() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let mut daemon = start_daemon(&repo, &socket);
    let mut used = hello(&socket);
    write_frame(&mut used, &serde_json::json!({"id": 1, "verb": "status"}));
    assert!(read_frame(&mut used)["ok"].is_object());
    let _fresh = hello(&socket);
    let _silent = UnixStream::connect(&socket).expect("connect");
    // On Linux, stopping and continuing a process interrupts its reads. The
    // connections are no less idle for it.
    for name in ["-STOP", "-CONT"] {
        signal(&daemon, name);
        std::thread::sleep(std::time::Duration::from_millis(300));
    }

    let start = std::time::Instant::now();
    sigterm(&daemon);
    let status = wait_exit(&mut daemon, 10);
    assert!(status.success(), "the drain exits 0: {status:?}");
    let took = start.elapsed();
    assert!(took < std::time::Duration::from_secs(5), "took {took:?}");
    // The peer sees a plain close.
    assert_eq!(used.read(&mut [0]).expect("closed"), 0);
}

/// A request in progress when the drain begins is served in full, however long
/// after the idle connections have gone. Its connection then closes, no new one
/// is taken, and the daemon exits 0 (acetone-zavr.5).
#[test]
fn sigterm_drains_a_live_connection_after_its_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let mut daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    begin_an_import(&mut s);
    sigterm(&daemon);
    wait_for_the_drain(&socket);
    assert!(
        UnixStream::connect(&socket).is_err(),
        "new connections are refused during the drain"
    );
    std::thread::sleep(std::time::Duration::from_secs(1));

    let ok = finish_the_import(&mut s);
    assert_eq!(ok["ok"]["nodes"], 1, "the request is served: {ok}");
    assert_eq!(s.read(&mut [0]).expect("closed"), 0);

    let status = wait_exit(&mut daemon, 10);
    assert!(status.success(), "the drain exits 0: {status:?}");
    assert!(!socket.exists(), "the socket stays unlinked");
}

/// The readiness line promises the graceful drain: a SIGTERM sent the moment
/// it is read is never met by the default disposition (acetone-qw8k). Many
/// daemons start at once, each on its own repository, because the gap this
/// guards against is microseconds wide on an idle machine.
#[test]
fn sigterm_straight_after_readiness_always_drains() {
    std::thread::scope(|scope| {
        for i in 0..32 {
            scope.spawn(move || {
                let dir = tempfile::tempdir().expect("tempdir");
                let repo = dir.path().join("repo");
                let init = acetone(dir.path(), &["init", repo.to_str().unwrap()]);
                assert!(init.status.success(), "{init:?}");
                let socket = dir.path().join("acetone.sock");
                for _ in 0..4 {
                    let mut daemon = start_daemon(&repo, &socket);
                    sigterm(&daemon);
                    let status = wait_exit(&mut daemon, 30);
                    assert!(status.success(), "daemon {i} drained: {status:?}");
                }
            });
        }
    });
}

/// A second SIGTERM during the drain means the host is done waiting: the
/// daemon exits at once, nonzero, rather than sitting out the grace period
/// behind an unfinished request (PR #276 review SF-1 — SIGTERM must never become a
/// silently ignored signal).
#[test]
fn a_second_sigterm_during_the_drain_exits_immediately() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    let socket = dir.path().join("acetone.sock");
    // Both timeouts far above the test's own deadline: without the second
    // SIGTERM the unfinished request below would hold the drain for minutes.
    let mut daemon = start_daemon_env(
        &repo,
        &socket,
        &[],
        &[
            ("ACETONE_SERVE_DRAIN_GRACE_SECS", "600"),
            ("ACETONE_SERVE_IO_TIMEOUT_SECS", "600"),
        ],
    );
    let mut busy = hello(&socket);
    begin_an_import(&mut busy);

    sigterm(&daemon);
    // The flag is set strictly before the socket goes, so the second signal
    // below always lands as the escalation.
    wait_for_the_drain(&socket);
    sigterm(&daemon);

    let status = wait_exit(&mut daemon, 10);
    assert!(
        !status.success(),
        "a forced exit is nonzero (the drain was cut short): {status:?}"
    );
}

/// Read frames until the terminal one (`ok` or `error`), returning
/// (streamed frames, terminal frame).
fn collect_stream(s: &mut UnixStream) -> (Vec<serde_json::Value>, serde_json::Value) {
    let mut streamed = Vec::new();
    loop {
        let frame = read_frame(s);
        if frame.get("ok").is_some() || frame.get("error").is_some() {
            return (streamed, frame);
        }
        streamed.push(frame);
    }
}

/// The `export` verb streams a single table as chunk frames whose
/// concatenation is exactly the table text the CLI prints for the same
/// export — parity over the socket, no paths over the wire (acetone-zavr.4).
#[test]
fn the_export_verb_streams_a_table_matching_the_cli() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "export",
            "params": {"format": "ndjson", "label": "Doc"}}),
    );
    let (streamed, terminal) = collect_stream(&mut s);
    assert_eq!(
        terminal["ok"]["rows"], 2,
        "both Doc nodes exported: {terminal}"
    );
    let text: String = streamed
        .iter()
        .map(|f| f["chunk"].as_str().expect("chunk frames carry text"))
        .collect();

    let cli = acetone(&repo, &["export", "--format", "ndjson", "--label", "Doc"]);
    assert!(cli.status.success(), "{cli:?}");
    let cli_stdout = String::from_utf8(cli.stdout).expect("utf-8");
    // The CLI ends the last line, as the format alone need not.
    assert_eq!(
        format!("{text}\n"),
        cli_stdout,
        "the socket table must match the CLI's"
    );
}

/// A whole-graph export (no label, no edge) announces each table with a
/// `table` frame before its chunks — the socket equivalent of `--out <dir>`,
/// with the peer naming its own files (acetone-zavr.4).
#[test]
fn the_export_verb_streams_the_whole_graph_as_announced_tables() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "export", "params": {"format": "json"}}),
    );
    let (streamed, terminal) = collect_stream(&mut s);
    assert_eq!(terminal["ok"]["tables"], 1, "one Doc table: {terminal}");
    let announcements: Vec<&serde_json::Value> = streamed
        .iter()
        .filter(|f| f.get("table").is_some())
        .collect();
    assert_eq!(announcements.len(), 1, "{streamed:?}");
    assert_eq!(announcements[0]["table"]["name"], "Doc");
    assert_eq!(announcements[0]["table"]["kind"], "nodes");
    assert_eq!(announcements[0]["table"]["rows"], 2);
    assert!(
        streamed.iter().any(|f| f.get("chunk").is_some()),
        "the table's content follows as chunks: {streamed:?}"
    );
}

/// A whole-graph export over the socket refuses a hostile label name with
/// the same typed error the CLI's `--out <dir>` path refuses it — parity
/// includes the refusals (PR #277 review finding 1): a peer that mirrors
/// `--out <dir>` semantics by writing `<name>.<ext>` must never receive a
/// name that would traverse out of its directory. Per-table export remains
/// the escape hatch, exactly as the CLI suggests.
#[test]
fn a_whole_graph_export_refuses_a_hostile_label_like_the_cli() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    assert!(
        acetone(&repo, &["declare-label", "../evil", "--key", "id"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "export", "params": {"format": "ndjson"}}),
    );
    let (streamed, terminal) = collect_stream(&mut s);
    assert!(
        streamed.is_empty(),
        "refused before any stream: {streamed:?}"
    );
    assert_eq!(terminal["error"]["kind"], "export", "{terminal}");
    assert!(
        terminal["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cannot derive a safe file name"),
        "the CLI's refusal, on the wire: {terminal}"
    );

    // The explicit per-table path still works — the same escape hatch the
    // CLI's refusal message points at.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "export",
            "params": {"format": "ndjson", "label": "../evil"}}),
    );
    let (_, terminal) = collect_stream(&mut s);
    assert!(terminal.get("ok").is_some(), "{terminal}");
}

/// Two labels that differ only in case are refused as the CLI refuses them,
/// for a peer that writes each table to a file (ADR-0102).
#[test]
fn a_whole_graph_export_refuses_labels_that_differ_only_in_case() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let out = acetone(&repo, &["declare-label", "DOC", "--key", "id"]);
    assert!(out.status.success(), "{out:?}");
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "export", "params": {"format": "csv"}}),
    );
    let (streamed, terminal) = collect_stream(&mut s);
    assert!(streamed.is_empty(), "{streamed:?}");
    assert_eq!(terminal["error"]["kind"], "export", "{terminal}");
    let message = terminal["error"]["message"].as_str().expect("message");
    assert!(message.contains("ignore case"), "{message}");
}

/// Bad export requests get a typed refusal, not a stream.
#[test]
fn the_export_verb_refuses_bad_params() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "export", "params": {"format": "xml"}}),
    );
    let e = read_frame(&mut s);
    assert_eq!(e["error"]["kind"], "bad-request", "{e}");

    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "export",
            "params": {"format": "csv", "label": "Doc", "edge": "KNOWS"}}),
    );
    let e = read_frame(&mut s);
    assert_eq!(e["error"]["kind"], "bad-request", "{e}");
}

/// The `fsck` verb reports a clean repository as clean, with no finding
/// frames (acetone-zavr.4).
#[test]
fn the_fsck_verb_reports_a_clean_repository() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(&mut s, &serde_json::json!({"id": 1, "verb": "fsck"}));
    let (streamed, terminal) = collect_stream(&mut s);
    assert_eq!(terminal["ok"]["clean"], true, "{terminal}");
    assert_eq!(terminal["ok"]["errors"], 0, "{terminal}");
    assert!(
        streamed.is_empty(),
        "a clean repository streams no findings: {streamed:?}"
    );
}

/// A helper: drive a verb request and drain to the terminal ok/error frame.
fn verb(s: &mut UnixStream, req: serde_json::Value) -> serde_json::Value {
    write_frame(s, &req);
    let mut frame = read_frame(s);
    while frame.get("ok").is_none() && frame.get("error").is_none() {
        frame = read_frame(s);
    }
    frame
}

#[test]
fn the_ref_advancing_verbs_drive_a_full_branch_and_merge_cycle() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let bin = env!("CARGO_BIN_EXE_acetone");
    assert!(
        Command::new(bin)
            .args(["init", repo.to_str().unwrap()])
            .output()
            .expect("init")
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["declare-label", "Doc", "--key", "id"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "schema"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);

    // Base: create a1, commit on main.
    verb(
        &mut s,
        serde_json::json!({"id": 1, "verb": "query",
        "params": {"cypher": "CREATE (:Doc {id: 'a1', v: 0})"}}),
    );
    let c = verb(
        &mut s,
        serde_json::json!({"id": 2, "verb": "commit", "params": {"message": "base"}}),
    );
    assert!(c["ok"]["commit"].is_string(), "commit returns a hash: {c}");

    // Branch `feature` off HEAD, list shows both, checkout it.
    let b = verb(
        &mut s,
        serde_json::json!({"id": 3, "verb": "branch", "params": {"name": "feature"}}),
    );
    assert_eq!(b["ok"]["created"], "feature", "{b}");
    let list = verb(&mut s, serde_json::json!({"id": 4, "verb": "branch"}));
    let names: Vec<&str> = list["ok"]["branches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"main") && names.contains(&"feature"),
        "{list}"
    );
    let co = verb(
        &mut s,
        serde_json::json!({"id": 5, "verb": "checkout", "params": {"branch": "feature"}}),
    );
    assert_eq!(co["ok"]["checked_out"], "feature", "{co}");

    // On feature: set a1.v = 2, commit.
    verb(
        &mut s,
        serde_json::json!({"id": 6, "verb": "query",
        "params": {"cypher": "MATCH (d:Doc {id:'a1'}) SET d.v = 2"}}),
    );
    verb(
        &mut s,
        serde_json::json!({"id": 7, "verb": "commit", "params": {"message": "feature edit"}}),
    );

    // Back on main: set a1.v = 1, commit — a conflicting edit to the same cell.
    verb(
        &mut s,
        serde_json::json!({"id": 8, "verb": "checkout", "params": {"branch": "main"}}),
    );
    verb(
        &mut s,
        serde_json::json!({"id": 9, "verb": "query",
        "params": {"cypher": "MATCH (d:Doc {id:'a1'}) SET d.v = 1"}}),
    );
    verb(
        &mut s,
        serde_json::json!({"id": 10, "verb": "commit", "params": {"message": "main edit"}}),
    );

    // Merge feature into main → a cell conflict, returned as DATA.
    let m = verb(
        &mut s,
        serde_json::json!({"id": 11, "verb": "merge", "params": {"refspec": "feature"}}),
    );
    assert_eq!(m["ok"]["outcome"], "conflicts", "a conflicting merge: {m}");
    assert!(m["ok"]["count"].as_u64().unwrap() >= 1, "{m}");

    // Resolve to ours, then commit completes the merge.
    let r = verb(
        &mut s,
        serde_json::json!({"id": 12, "verb": "resolve", "params": {"all_ours": true}}),
    );
    assert!(r["ok"]["resolved"].as_u64().unwrap() >= 1, "{r}");
    let done = verb(
        &mut s,
        serde_json::json!({"id": 13, "verb": "commit", "params": {"message": "merge"}}),
    );
    assert!(done["ok"]["commit"].is_string(), "merge commit: {done}");

    // a1.v resolved to ours (1); the merge is committed and visible.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 14, "verb": "query",
        "params": {"cypher": "MATCH (d:Doc {id:'a1'}) RETURN d.v"}}),
    );
    let row = read_frame(&mut s);
    assert_eq!(row["row"]["values"][0], 1, "resolved to ours: {row}");
}

#[test]
fn a_ref_verb_recovers_a_stale_writer_lock() {
    // PR #270 review MAJOR-1: commit/checkout/merge/resolve must also break
    // a stale lock, not just query/import.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let lock = repo.join("acetone-writer.lock");
    let dead_pid = {
        let mut child = Command::new("true").spawn().expect("spawn");
        let pid = child.id();
        child.wait().expect("reap");
        pid
    };
    std::fs::write(&lock, format!("pid={dead_pid} unix-time=1\n")).expect("plant");

    // The FIRST write on this connection is a `commit` — it must recover the
    // stale lock rather than wedge.
    let mut s = hello(&socket);
    let c = verb(
        &mut s,
        serde_json::json!({"id": 1, "verb": "commit",
        "params": {"message": "x", "allow_empty": true}}),
    );
    assert!(
        c["ok"]["commit"].is_string(),
        "commit recovered the stale lock: {c}"
    );
    assert!(!lock.exists(), "the stale lock was removed");
}

#[test]
fn ref_verbs_reject_bad_input_typed_not_panicking() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);

    // An adversarial branch name is rejected (not injected, not a panic).
    let b = verb(
        &mut s,
        serde_json::json!({"id": 1, "verb": "branch",
        "params": {"name": "../../../evil"}}),
    );
    assert!(
        b.get("error").is_some(),
        "adversarial branch name rejected: {b}"
    );
    // A non-array trailer is a typed bad-request (not silently dropped).
    let t = verb(
        &mut s,
        serde_json::json!({"id": 2, "verb": "commit",
        "params": {"message": "m", "trailer": "k=v"}}),
    );
    assert_eq!(t["error"]["kind"], "bad-request", "non-array trailer: {t}");
    // checkout with no branch param → bad-request.
    let co = verb(
        &mut s,
        serde_json::json!({"id": 3, "verb": "checkout", "params": {}}),
    );
    assert_eq!(co["error"]["kind"], "bad-request", "{co}");
    // resolve needing exactly one side.
    let r = verb(
        &mut s,
        serde_json::json!({"id": 4, "verb": "resolve",
        "params": {"all_ours": true, "all_theirs": true}}),
    );
    assert_eq!(r["error"]["kind"], "bad-request", "{r}");
    // The connection survives every typed refusal.
    let ok = verb(&mut s, serde_json::json!({"id": 5, "verb": "status"}));
    assert!(ok["ok"]["nodes"].is_number(), "connection survives: {ok}");
}

/// The stdio transport (acetone-zavr.2, ADR-0076's companion): the same
/// frame protocol over the child's stdin/stdout — the LSP pattern. Stdout
/// carries nothing but frames (the server-first hello IS the readiness
/// signal; no readiness line), and closing stdin is the graceful shutdown.
#[test]
fn stdio_transport_serves_the_same_protocol() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let bin = env!("CARGO_BIN_EXE_acetone");
    let mut child = Command::new(bin)
        .args(["--repo", repo.to_str().unwrap(), "serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stdio daemon");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = child.stdout.take().expect("stdout");

    // The FIRST bytes on stdout are a frame length prefix (the server
    // hello) — not a readiness line, not a log. read_frame would fail on
    // anything else.
    let server_hello = read_frame(&mut stdout);
    assert_eq!(server_hello["acetone"]["protocol"], 1, "{server_hello}");
    write_frame(&mut stdin, &serde_json::json!({"acetone": {"protocol": 1}}));

    // The same verbs work unchanged over the pipe.
    write_frame(&mut stdin, &serde_json::json!({"id": 1, "verb": "status"}));
    let ok = read_frame(&mut stdout);
    assert_eq!(ok["ok"]["nodes"], 2, "status over stdio: {ok}");
    assert_eq!(ok["ok"]["workspace"], "dirty", "{ok}");

    write_frame(
        &mut stdin,
        &serde_json::json!({"id": 2, "verb": "query", "params": {
            "cypher": "MATCH (d:Doc) RETURN d.id ORDER BY d.id"
        }}),
    );
    let mut rows = Vec::new();
    loop {
        let frame = read_frame(&mut stdout);
        if frame.get("row").is_some() {
            rows.push(frame["row"]["values"][0].clone());
        } else {
            assert_eq!(frame["ok"]["rows"], 2, "terminal frame: {frame}");
            break;
        }
    }
    assert_eq!(rows, vec![serde_json::json!("d1"), serde_json::json!("d2")]);

    // Closing stdin is the graceful shutdown (the LSP pattern): the child
    // exits 0 of its own accord.
    drop(stdin);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "stdio daemon must exit when stdin closes"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    };
    assert!(status.success(), "clean exit on stdin EOF: {status:?}");
}

/// `--graph` names the graph that is served, over either transport and to
/// `fsck` too. Without it, or with a graph that is not there, nothing is served
/// where there are several (acetone-6dzw.4).
#[test]
fn serve_opens_the_graph_it_is_told_to() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).expect("mkdir");
    let git = |args: &[&str]| {
        let out = Command::new("git").arg("-C").arg(&repo).args(args).output();
        let out = out.expect("run git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).expect("utf8")
    };
    git(&["init"]);
    let cli = |args: &[&str]| {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
    };
    for graph in ["alpha", "beta"] {
        cli(&["init", "--co-tenant", graph]);
        cli(&["--graph", graph, "declare-label", "Doc", "--key", "id"]);
        cli(&["--graph", graph, "put-node", "Doc", &format!("'{graph}'")]);
        cli(&["--graph", graph, "commit", "-m", graph]);
    }
    let query = serde_json::json!({"id": 1, "verb": "query",
        "params": {"cypher": "MATCH (d:Doc) RETURN collect(d.id)"}});

    let socket = dir.path().join("acetone.sock");
    for graph in ["alpha", "beta"] {
        let _daemon = start_daemon_args(&repo, &socket, &["--graph", graph]);
        let mut s = hello(&socket);
        write_frame(&mut s, &query);
        let row = read_frame(&mut s);
        let expected = serde_json::json!([[graph]]);
        assert_eq!(row["row"]["values"], expected, "{row}");
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_acetone"))
        .args(["--repo", repo.to_str().unwrap(), "--graph", "beta"])
        .args(["serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn");
    let mut to = child.stdin.take().expect("stdin");
    let mut from = child.stdout.take().expect("stdout");
    read_frame(&mut from);
    write_frame(&mut to, &serde_json::json!({"acetone": {"protocol": 1}}));
    write_frame(&mut to, &query);
    let row = read_frame(&mut from);
    assert_eq!(row["row"]["values"], serde_json::json!([["beta"]]), "{row}");
    drop(to);
    assert!(child.wait().expect("exit").success());

    // Damage beta: alpha's daemon says that alpha is sound.
    let refs = git(&["for-each-ref", "--format=%(refname)"]);
    let head = refs
        .lines()
        .find(|name| name.contains("/beta/") && name.ends_with("/main"))
        .unwrap_or_else(|| panic!("beta's branch, among {refs}"));
    std::fs::write(repo.join("junk"), "junk").expect("write");
    let blob = git(&["hash-object", "-w", "junk"]);
    std::fs::write(repo.join(".git").join(head), blob).expect("damage");
    for (graph, clean) in [("alpha", true), ("beta", false)] {
        let _daemon = start_daemon_args(&repo, &socket, &["--graph", graph]);
        let mut s = hello(&socket);
        let reply = verb(&mut s, serde_json::json!({"id": 1, "verb": "fsck"}));
        assert_eq!(reply["ok"]["clean"], clean, "{graph}: {reply}");
    }

    let _ = std::fs::remove_file(&socket);
    for (args, says) in [
        (&["--graph", "gamma"][..], "gamma"),
        (&[][..], "multiple acetone graphs"),
    ] {
        for transport in [&["--socket", socket.to_str().unwrap()][..], &["--stdio"]] {
            let out = acetone(&repo, &[args, &["serve"], transport].concat());
            assert!(!out.status.success(), "{args:?} {transport:?}");
            assert!(out.stdout.is_empty(), "{args:?} {transport:?}: {out:?}");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains(says), "{args:?} {transport:?}: {err}");
            assert!(!socket.exists());
        }
    }
}

/// `--stdio` and `--socket` are mutually exclusive, and one is required.
#[test]
fn serve_requires_exactly_one_transport() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);

    let both = acetone(&repo, &["serve", "--stdio", "--socket", "/tmp/x.sock"]);
    assert!(!both.status.success(), "--stdio + --socket must refuse");

    let neither = acetone(&repo, &["serve"]);
    assert!(!neither.status.success(), "a transport must be chosen");
    let err = String::from_utf8_lossy(&neither.stderr);
    assert!(
        err.contains("--socket") && err.contains("--stdio"),
        "the error names both transports: {err}"
    );
}

/// The one-line blame answer is buildable entirely over the socket
/// (acetone-zavr.6, gate criterion 2): `CALL acetone.blame` now yields the
/// commit subject alongside the hash.
#[test]
fn blame_subject_reaches_the_socket() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query", "params": {
            "cypher": "CALL acetone.blame('Doc', 'd1') YIELD commit, subject RETURN commit, subject"
        }}),
    );
    let row = read_frame(&mut s);
    assert!(row["row"]["values"][0].is_string(), "{row}");
    assert_eq!(
        row["row"]["values"][1], "seed",
        "the subject arrives over the socket: {row}"
    );
    let done = read_frame(&mut s);
    assert_eq!(done["ok"]["rows"], 1, "{done}");
}

/// The `report` verb streams the same JSON document the CLI prints —
/// the change report is buildable entirely over the socket
/// (acetone-zavr.7, gate criterion 2).
#[test]
fn the_report_verb_streams_the_cli_document() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let c1 = {
        let out = acetone(&repo, &["commit", "-m", "seed"]);
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        text.split_whitespace()
            .find(|w| w.len() == 40 && w.chars().all(|c| c.is_ascii_hexdigit()))
            .expect("commit hash in output")
            .to_string()
    };
    assert!(
        acetone(
            &repo,
            &["put-node", "Doc", "'d3'", "--prop", "title=\"three\""]
        )
        .status
        .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "add d3"]).status.success());

    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "report",
            "params": {"from": c1, "to": "main", "json": true}}),
    );
    let (streamed, terminal) = collect_stream(&mut s);
    assert_eq!(terminal["ok"]["nodes"], 1, "one added node: {terminal}");
    let text: String = streamed
        .iter()
        .map(|f| f["chunk"].as_str().expect("chunk frames carry text"))
        .collect();

    let cli = acetone(&repo, &["report", &c1, "main", "--json"]);
    assert!(cli.status.success(), "{cli:?}");
    assert_eq!(
        text,
        String::from_utf8_lossy(&cli.stdout),
        "the socket document is byte-identical to the CLI's stdout"
    );

    // The markdown artefact streams the same way when json is omitted.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "report",
            "params": {"from": c1, "to": "main"}}),
    );
    let (streamed, terminal) = collect_stream(&mut s);
    assert!(terminal.get("ok").is_some(), "{terminal}");
    let md: String = streamed
        .iter()
        .filter_map(|f| f["chunk"].as_str())
        .collect();
    assert!(md.contains("+ "), "the markdown artefact streams: {md}");
}

/// The ADR-0077 exclusivity lock: a second daemon on the same worktree —
/// even on a DIFFERENT socket — is refused at startup, naming the running
/// holder. Before this, two daemons on one repo could race stale-lock
/// recovery into a double-writer window (acetone-pz0k.7).
#[test]
fn a_second_daemon_on_one_worktree_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket1 = dir.path().join("one.sock");
    let _daemon = start_daemon(&repo, &socket1);

    let socket2 = dir.path().join("two.sock");
    let out = acetone(&repo, &["serve", "--socket", socket2.to_str().unwrap()]);
    assert!(!out.status.success(), "a second daemon must be refused");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("daemon") || err.contains("lock"),
        "the refusal names the conflict: {err}"
    );
}

/// A stdio child is a daemon instance: it holds the same exclusivity lock
/// (PR #278 review), and releases it on exit so a successor can start.
#[test]
fn a_stdio_child_excludes_a_socket_daemon_and_releases_on_exit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let bin = env!("CARGO_BIN_EXE_acetone");
    let mut child = Command::new(bin)
        .args(["--repo", repo.to_str().unwrap(), "serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stdio daemon");
    let mut stdout = child.stdout.take().expect("stdout");
    // Wait until it is up (the server hello proves the lock is held).
    let hello_frame = read_frame(&mut stdout);
    assert_eq!(hello_frame["acetone"]["protocol"], 1);

    let socket = dir.path().join("acetone.sock");
    let out = acetone(&repo, &["serve", "--socket", socket.to_str().unwrap()]);
    assert!(
        !out.status.success(),
        "a stdio child excludes a socket daemon"
    );

    // Close stdin: the child exits and the kernel releases the lock.
    drop(child.stdin.take());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while child.try_wait().expect("try_wait").is_none() {
        assert!(std::time::Instant::now() < deadline, "child must exit");
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let daemon = start_daemon(&repo, &socket);
    drop(daemon);
}

/// The exclusivity lock dies with its daemon: after SIGKILL — no drop
/// handlers, no drain — a successor starts immediately (the lock lives in
/// the kernel, not in a file's existence; acetone-pz0k.7).
#[test]
fn the_exclusivity_lock_dies_with_its_daemon() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket1 = dir.path().join("one.sock");
    let mut daemon = start_daemon(&repo, &socket1);
    daemon.child.kill().expect("SIGKILL");
    daemon.child.wait().expect("reap");

    let socket2 = dir.path().join("two.sock");
    let successor = start_daemon(&repo, &socket2);
    drop(successor);
}

/// The payload verbs recover a stale writer lock exactly as query and the
/// ref verbs do — the deferred half of ADR-0074 §8 (acetone-pz0k.7).
#[test]
fn the_schema_apply_verb_recovers_a_stale_writer_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let lock = repo.join("acetone-writer.lock");
    let dead_pid = {
        let mut child = Command::new("true").spawn().expect("spawn");
        let pid = child.id();
        child.wait().expect("reap");
        pid
    };
    std::fs::write(&lock, format!("pid={dead_pid} unix-time=1\n")).expect("plant");

    let mut s = hello(&socket);
    let document =
        r#"{"labels": [{"name": "Doc", "key": ["id"]}, {"name": "Extra", "key": ["id"]}]}"#;
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "schema-apply"}),
    );
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk": document}));
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk_end": true}));
    let (_, ok) = collect_stream(&mut s);
    assert!(
        ok.get("ok").is_some(),
        "schema-apply recovered the stale lock: {ok}"
    );
    assert!(!lock.exists(), "the stale lock was removed");
}

/// As above, for the streamed import path.
#[test]
fn the_import_verb_recovers_a_stale_writer_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    // Import requires a clean workspace; commit the seed first.
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let lock = repo.join("acetone-writer.lock");
    let dead_pid = {
        let mut child = Command::new("true").spawn().expect("spawn");
        let pid = child.id();
        child.wait().expect("reap");
        pid
    };
    std::fs::write(&lock, format!("pid={dead_pid} unix-time=1\n")).expect("plant");

    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "import",
            "params": {"format": "ndjson", "label": "Doc"}}),
    );
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "chunk": "{\"id\": \"d9\"}\n"}),
    );
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk_end": true}));
    let (_, terminal) = collect_stream(&mut s);
    assert!(
        terminal.get("ok").is_some(),
        "import recovered the stale lock: {terminal}"
    );
    assert!(!lock.exists(), "the stale lock was removed");
}

/// `params.at` on the query verb — whole-query time travel over the
/// socket (acetone-ghpf), forwarding to the library's query_at_with
/// exactly as the CLI's `query --at` does.
#[test]
fn the_query_verb_accepts_params_at() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let c1 = {
        let out = acetone(&repo, &["commit", "-m", "two docs"]);
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .find(|w| w.len() == 40 && w.chars().all(|c| c.is_ascii_hexdigit()))
            .expect("commit hash")
            .to_string()
    };
    assert!(
        acetone(&repo, &["put-node", "Doc", "'d3'"])
            .status
            .success()
    );
    assert!(
        acetone(&repo, &["commit", "-m", "three docs"])
            .status
            .success()
    );

    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);

    // At the old version: two docs. The workspace: three.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query", "params": {
            "cypher": "MATCH (d:Doc) RETURN count(d)", "at": c1,
        }}),
    );
    let then = read_frame(&mut s);
    assert_eq!(then["row"]["values"][0], 2, "the past version: {then}");
    let _ = read_frame(&mut s); // terminal ok
    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "query", "params": {
            "cypher": "MATCH (d:Doc) RETURN count(d)",
        }}),
    );
    let now = read_frame(&mut s);
    assert_eq!(now["row"]["values"][0], 3, "the workspace: {now}");
    let _ = read_frame(&mut s); // terminal ok

    // A write at a version is refused typed, exactly as the CLI refuses —
    // and even with autodeclare set, the refusal is structurally prior to
    // any coinage (PR #282 review): the schema is untouched afterwards.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 3, "verb": "query", "params": {
            "cypher": "CREATE (:Doc)-[:NEVER_COINED]->(:Doc)",
            "at": c1, "autodeclare": true,
        }}),
    );
    let e = read_frame(&mut s);
    assert_eq!(e["error"]["kind"], "write-at-version", "{e}");
    write_frame(&mut s, &serde_json::json!({"id": 30, "verb": "status"}));
    let st = read_frame(&mut s);
    assert_eq!(
        st["ok"]["schema_entries"], 1,
        "no rel-type was coined by the refused write: {st}"
    );

    // A non-string at is a bad request, and the connection survives.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 4, "verb": "query", "params": {
            "cypher": "MATCH (d:Doc) RETURN count(d)", "at": 7,
        }}),
    );
    let e = read_frame(&mut s);
    assert_eq!(e["error"]["kind"], "bad-request", "{e}");

    // A bad refspec is a typed graph error naming it.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 5, "verb": "query", "params": {
            "cypher": "MATCH (d:Doc) RETURN count(d)", "at": "nonesuch",
        }}),
    );
    let e = read_frame(&mut s);
    assert_eq!(e["error"]["kind"], "graph", "{e}");
    assert!(
        e["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("nonesuch"),
        "the refusal names the refspec: {e}"
    );

    // A name that is both a tag and a branch has its own kind, on every
    // verb that takes a refspec.
    for verb in ["branch", "tag"] {
        assert!(acetone(&repo, &[verb, "both"]).status.success());
    }
    let count = "MATCH (d:Doc) RETURN count(d)";
    for (id, verb, params) in [
        (
            6,
            "query",
            serde_json::json!({"cypher": count, "at": "both"}),
        ),
        (7, "schema", serde_json::json!({"at": "both"})),
        (
            8,
            "report",
            serde_json::json!({"from": "both", "to": "HEAD"}),
        ),
    ] {
        write_frame(
            &mut s,
            &serde_json::json!({"id": id, "verb": verb, "params": params}),
        );
        let e = read_frame(&mut s);
        assert_eq!(e["error"]["kind"], "ambiguous-ref", "{verb}: {e}");
    }
}

/// The `schema` verb (acetone-ezyj): the same document `acetone schema
/// --json` prints, as the ok body — the read half of the socket's
/// read-modify-apply schema loop.
#[test]
fn the_schema_verb_matches_the_cli_document_and_round_trips() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let c1 = {
        let out = acetone(&repo, &["commit", "-m", "one label"]);
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .find(|w| w.len() == 40 && w.chars().all(|c| c.is_ascii_hexdigit()))
            .expect("commit hash")
            .to_string()
    };
    // A rich schema so the round trip guards every facet the document
    // carries (PR #283 review F1): a typed/required/unique label, a typed
    // rel type, and an index — plus a DISCRIMINATED rel type seeded over
    // the socket below (F2), since declare-rel-type cannot declare one.
    assert!(
        acetone(
            &repo,
            &[
                "declare-label",
                "Extra",
                "--key",
                "id",
                "--type",
                "name:string",
                "--require",
                "name",
                "--unique",
                "name",
            ]
        )
        .status
        .success()
    );
    assert!(
        acetone(
            &repo,
            &["declare-rel-type", "LINKS", "--type", "weight:int"]
        )
        .status
        .success()
    );
    assert!(
        acetone(
            &repo,
            &[
                "declare-index",
                "extra_name",
                "--label",
                "Extra",
                "--property",
                "name",
            ]
        )
        .status
        .success()
    );
    assert!(
        acetone(&repo, &["commit", "-m", "rich schema"])
            .status
            .success()
    );

    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);

    // Seed a DISCRIMINATED rel type through the read-modify-apply loop
    // itself (PR #283 review F2): declare-rel-type deliberately cannot
    // declare a discriminator, so read the document, add one, apply it —
    // exactly the workflow the manual advertises — and the later round
    // trip then pins the Some(discriminator) path too.
    write_frame(&mut s, &serde_json::json!({"id": 10, "verb": "schema"}));
    let mut base = read_frame(&mut s)["ok"].clone();
    base["relationship_types"]
        .as_array_mut()
        .expect("relationship_types array")
        .push(serde_json::json!({"name": "TAGGED", "discriminator": "port"}));
    let modified = serde_json::to_string(&base).expect("serialise");
    write_frame(
        &mut s,
        &serde_json::json!({"id": 11, "verb": "schema-apply"}),
    );
    write_frame(&mut s, &serde_json::json!({"id": 11, "chunk": modified}));
    write_frame(&mut s, &serde_json::json!({"id": 11, "chunk_end": true}));
    let (_, applied) = collect_stream(&mut s);
    assert_eq!(
        applied["ok"]["applied"], 1,
        "the modification lands: {applied}"
    );

    // The document equals the CLI's, parsed.
    write_frame(&mut s, &serde_json::json!({"id": 1, "verb": "schema"}));
    let ok = read_frame(&mut s);
    let cli = acetone(&repo, &["schema", "--json"]);
    assert!(cli.status.success(), "{cli:?}");
    let cli_doc: serde_json::Value = serde_json::from_slice(&cli.stdout).expect("json");
    assert_eq!(
        ok["ok"], cli_doc,
        "the socket document must match the CLI's"
    );
    assert_eq!(ok["ok"]["labels"].as_array().unwrap().len(), 2, "{ok}");

    // params.at reads the past schema (one label).
    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "schema", "params": {"at": c1}}),
    );
    let then = read_frame(&mut s);
    assert_eq!(
        then["ok"]["labels"].as_array().unwrap().len(),
        1,
        "the past schema: {then}"
    );

    // Round trip: the verb's own document schema-applies cleanly — the
    // read-modify-write loop closes over the socket alone.
    let document = serde_json::to_string(&ok["ok"]).expect("serialise");
    write_frame(
        &mut s,
        &serde_json::json!({"id": 3, "verb": "schema-apply"}),
    );
    write_frame(&mut s, &serde_json::json!({"id": 3, "chunk": document}));
    write_frame(&mut s, &serde_json::json!({"id": 3, "chunk_end": true}));
    let (_, terminal) = collect_stream(&mut s);
    // applied == 0 is the load-bearing assertion (PR #283 review F1): a
    // lossy document would make diff-and-apply REWRITE entries — applied
    // > 0 — and silently corrupt the schema through the very loop the
    // manual advertises as safe.
    assert_eq!(
        terminal["ok"]["applied"], 0,
        "the round trip must be a no-op: {terminal}"
    );

    // A non-string at is refused, the connection survives.
    write_frame(
        &mut s,
        &serde_json::json!({"id": 4, "verb": "schema", "params": {"at": 7}}),
    );
    let e = read_frame(&mut s);
    assert_eq!(e["error"]["kind"], "bad-request", "{e}");
    write_frame(&mut s, &serde_json::json!({"id": 5, "verb": "status"}));
    let st = read_frame(&mut s);
    assert!(st["ok"]["nodes"].is_number(), "connection survives: {st}");
}

/// Ancestry refspecs compose with `params.at` over the socket
/// (acetone-bvq × acetone-ghpf), and a hostile suffix is a typed error
/// the connection survives — never a panic (PR #284 review F4).
#[test]
fn params_at_accepts_ancestry_and_survives_hostile_suffixes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    assert!(acetone(&repo, &["commit", "-m", "two"]).status.success());
    assert!(
        acetone(&repo, &["put-node", "Doc", "'d3'"])
            .status
            .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "three"]).status.success());

    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);

    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "query", "params": {
            "cypher": "MATCH (d:Doc) RETURN count(d)", "at": "main~1",
        }}),
    );
    let row = read_frame(&mut s);
    assert_eq!(row["row"]["values"][0], 2, "the parent version: {row}");
    let _ = read_frame(&mut s); // terminal ok

    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "query", "params": {
            "cypher": "MATCH (d:Doc) RETURN count(d)", "at": "main~٣x",
        }}),
    );
    let e = read_frame(&mut s);
    assert_eq!(e["error"]["kind"], "graph", "typed, not a panic: {e}");
    write_frame(&mut s, &serde_json::json!({"id": 3, "verb": "status"}));
    let st = read_frame(&mut s);
    assert!(st["ok"]["nodes"].is_number(), "connection survives: {st}");
}

/// Run one `query` request carrying `params.parameters` and return the row
/// values (one Vec per row) and the terminal frame.
fn param_query(
    s: &mut UnixStream,
    cypher: &str,
    parameters: serde_json::Value,
) -> (Vec<Vec<serde_json::Value>>, serde_json::Value) {
    write_frame(
        s,
        &serde_json::json!({"id": 7, "verb": "query", "params": {
            "cypher": cypher, "parameters": parameters,
        }}),
    );
    let (streamed, terminal) = collect_stream(s);
    let rows = streamed
        .iter()
        .filter_map(|f| f.get("row"))
        .map(|r| r["values"].as_array().expect("values").clone())
        .collect();
    (rows, terminal)
}

/// The CLI's `--format json` rows for a query, parsed.
fn cli_json_rows(repo: &Path, cypher: &str, params: &[&str]) -> Vec<serde_json::Value> {
    let mut args = vec!["query", cypher, "--format", "json"];
    for p in params {
        args.push("--param");
        args.push(p);
    }
    let out = acetone(repo, &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice::<Vec<serde_json::Value>>(&out.stdout).expect("cli json")
}

/// Socket parameters bind exactly as the CLI's `--param` does, over every
/// type both channels can express (acetone-d5is.1): the same parameterised
/// read through both channels returns the same value, and the socket's
/// JSON mapping types each value as protocol.md documents.
#[test]
fn socket_parameters_match_the_cli_param_on_every_shared_type() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    // (CLI literal, JSON value). The round trip compares serde_json values,
    // whose numbers keep integer and float apart (`1` != `1.0`), so it
    // checks the typing as well as the value.
    let cases: &[(&str, serde_json::Value)] = &[
        ("null", serde_json::json!(null)),
        ("true", serde_json::json!(true)),
        ("false", serde_json::json!(false)),
        ("42", serde_json::json!(42)),
        ("-9223372036854775808", serde_json::json!(i64::MIN)),
        ("9223372036854775807", serde_json::json!(i64::MAX)),
        ("1.0", serde_json::json!(1.0)),
        ("-2.5e-3", serde_json::json!(-2.5e-3)),
        ("'billing'", serde_json::json!("billing")),
        // A temporal-looking string stays a string.
        ("'2024-01-01'", serde_json::json!("2024-01-01")),
        ("''", serde_json::json!("")),
        (
            "[1, 'x', null, [true]]",
            serde_json::json!([1, "x", null, [true]]),
        ),
        (
            "{a: 1, b: {c: 'd'}, e: [2.5]}",
            serde_json::json!({"a": 1, "b": {"c": "d"}, "e": [2.5]}),
        ),
    ];
    let cypher = "RETURN $p AS p";
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    for (literal, value) in cases {
        let binding = format!("p={literal}");
        let cli = cli_json_rows(&repo, cypher, &[&binding]);
        let (rows, terminal) = param_query(&mut s, cypher, serde_json::json!({"p": value}));
        assert_eq!(terminal["ok"]["rows"], 1, "{literal}: {terminal}");
        assert_eq!(rows[0][0], cli[0]["p"], "{literal}: socket vs CLI");
        assert_eq!(&rows[0][0], value, "{literal}: round trip");
    }
    // Typing reaches the engine, not just the output: an Int and a Float
    // with the same value differ in Cypher's integer arithmetic.
    let (rows, _) = param_query(
        &mut s,
        "RETURN $i / 2 AS i, $f / 2 AS f",
        serde_json::json!({"i": 3, "f": 3.0}),
    );
    let cli = cli_json_rows(&repo, "RETURN $i / 2 AS i, $f / 2 AS f", &["i=3", "f=3.0"]);
    assert_eq!(rows[0][0], cli[0]["i"]);
    assert_eq!(rows[0][1], cli[0]["f"]);
    assert_eq!(rows[0][0], 1);
    assert_eq!(rows[0][1], 1.5);
}

/// A parameterised write over the socket lands the same graph as the CLI's
/// `--param`, and injection-shaped strings bind literally — as data, never
/// as Cypher (acetone-d5is.1).
#[test]
fn socket_parameters_bind_injection_shaped_input_literally_in_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let hostile = [
        "x' OR 1=1",
        "d1'}) DETACH DELETE (n) //",
        "\") MATCH (n) DETACH DELETE n //",
        "$id",
    ];
    let write = "CREATE (:Doc {id: $id, title: $title})";

    // The CLI writes one copy under an `cli-` prefix...
    for (i, h) in hostile.iter().enumerate() {
        let id = format!("id=\"cli-{i}\"");
        let title = format!("title={}", serde_json::to_string(h).unwrap());
        let out = acetone(&repo, &["query", write, "--param", &id, "--param", &title]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // ...and the socket the same under `sock-`.
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    for (i, h) in hostile.iter().enumerate() {
        let (_, terminal) = param_query(
            &mut s,
            write,
            serde_json::json!({"id": format!("sock-{i}"), "$title": h}),
        );
        assert_eq!(terminal["ok"]["write"]["nodes_created"], 1, "{terminal}");
    }
    // Nothing was deleted, and each hostile string is stored verbatim,
    // identically through both channels.
    let (rows, terminal) = param_query(
        &mut s,
        "MATCH (d:Doc) RETURN count(d) AS n",
        serde_json::json!({}),
    );
    assert_eq!(terminal["ok"]["rows"], 1);
    assert_eq!(rows[0][0], 2 + 2 * hostile.len() as i64);
    for (i, h) in hostile.iter().enumerate() {
        let (rows, _) = param_query(
            &mut s,
            "MATCH (a:Doc {id: $a}), (b:Doc {id: $b}) RETURN a.title, b.title",
            serde_json::json!({"a": format!("cli-{i}"), "b": format!("sock-{i}")}),
        );
        assert_eq!(rows.len(), 1, "{h}");
        assert_eq!(rows[0][0], serde_json::json!(h));
        assert_eq!(rows[0][1], serde_json::json!(h));
    }
    // A hostile string used to look a node up matches nothing rather than
    // everything.
    let (rows, terminal) = param_query(
        &mut s,
        "MATCH (d:Doc) WHERE d.id = $id RETURN d.id",
        serde_json::json!({"id": "x' OR 1=1"}),
    );
    assert!(rows.is_empty(), "{rows:?}");
    assert_eq!(terminal["ok"]["rows"], 0);
}

/// Ill-typed and unbound parameters give the documented errors, and the
/// connection survives each (acetone-d5is.1).
#[test]
fn ill_typed_and_unbound_socket_parameters_are_typed_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);

    // An unbound $name: the same kind and message as the CLI's.
    let cli = acetone(&repo, &["query", "RETURN $zz"]);
    assert!(!cli.status.success());
    let cli_err = String::from_utf8_lossy(&cli.stderr).into_owned();
    let (_, terminal) = param_query(&mut s, "RETURN $zz", serde_json::json!({"a": 1}));
    assert_eq!(terminal["error"]["kind"], "exec", "{terminal}");
    let message = terminal["error"]["message"].as_str().expect("message");
    assert!(message.contains("missing parameter 'zz'"), "{message}");
    assert!(
        cli_err.contains(message),
        "CLI {cli_err:?} vs socket {message:?}"
    );

    // Refused before the query runs, naming the parameter.
    let refusals = [
        (
            serde_json::json!(["not", "an", "object"]),
            "must be a JSON object",
        ),
        (serde_json::json!(5), "must be a JSON object"),
        (serde_json::json!({"big": 9223372036854775808u64}), "big"),
        (serde_json::json!({"big": 1e19}), "big"),
        (serde_json::json!({"deep": [{"x": u64::MAX}]}), "deep"),
        (serde_json::json!({"": 1}), "empty"),
        (serde_json::json!({"z": -0.0}), "negative zero"),
        (serde_json::json!({"p": 1, "$p": 2}), "bound twice"),
    ];
    for (parameters, needle) in refusals {
        let (rows, terminal) = param_query(&mut s, "RETURN 1", parameters.clone());
        assert!(rows.is_empty(), "{parameters}: nothing runs");
        assert_eq!(
            terminal["error"]["kind"], "bad-request",
            "{parameters}: {terminal}"
        );
        let message = terminal["error"]["message"].as_str().unwrap();
        assert!(message.contains(needle), "{parameters}: {message}");
    }

    // A float below 2^63 in magnitude binds as a Float even when integral;
    // at or beyond it every float is integral and so refused (documented).
    let (rows, _) = param_query(&mut s, "RETURN $f", serde_json::json!({"f": 1.5e18}));
    assert_eq!(rows[0][0].as_f64(), Some(1.5e18), "{rows:?}");
    let (_, terminal) = param_query(&mut s, "RETURN $f", serde_json::json!({"f": -1.5e300}));
    assert_eq!(terminal["error"]["kind"], "bad-request", "{terminal}");
    // The connection is still usable after every refusal.
    let (rows, terminal) = param_query(&mut s, "RETURN $n + 1", serde_json::json!({"n": 1}));
    assert_eq!(terminal["ok"]["rows"], 1);
    assert_eq!(rows[0][0], 2);
}

/// Parameters compose with `params.at` (a past version) and travel over
/// the stdio transport unchanged (acetone-d5is.1).
#[test]
fn socket_parameters_compose_with_at_and_work_over_stdio() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    assert!(
        acetone(
            &repo,
            &["query", "MATCH (d:Doc {id: 'd1'}) SET d.title = 'one'"]
        )
        .status
        .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    assert!(
        acetone(
            &repo,
            &["query", "MATCH (d:Doc {id: 'd1'}) SET d.title = 'two'"]
        )
        .status
        .success()
    );
    let bin = env!("CARGO_BIN_EXE_acetone");
    let mut child = Command::new(bin)
        .args(["--repo", repo.to_str().unwrap(), "serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stdio daemon");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = child.stdout.take().expect("stdout");
    let _ = read_frame(&mut stdout);
    write_frame(&mut stdin, &serde_json::json!({"acetone": {"protocol": 1}}));

    let cypher = "MATCH (d:Doc {id: $id}) RETURN d.title";
    for (at, expected) in [(Some("main"), "one"), (None, "two")] {
        let mut params = serde_json::json!({"cypher": cypher, "parameters": {"id": "d1"}});
        if let Some(at) = at {
            params["at"] = serde_json::json!(at);
        }
        write_frame(
            &mut stdin,
            &serde_json::json!({"id": 1, "verb": "query", "params": params}),
        );
        let row = read_frame(&mut stdout);
        assert_eq!(row["row"]["values"][0], expected, "at {at:?}: {row}");
        let ok = read_frame(&mut stdout);
        assert_eq!(ok["ok"]["rows"], 1, "{ok}");
    }
    drop(stdin);
    let _ = child.wait();
}

/// The `merge` verb lists its conflicts as the change report's typed items
/// (acetone-y629), identical to the report's `conflicts.items[]`, and the
/// daemon's report stays byte-identical to the CLI's.
#[test]
fn the_merge_verb_lists_typed_conflict_items_matching_the_report() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let bin = env!("CARGO_BIN_EXE_acetone");
    assert!(
        Command::new(bin)
            .args(["init", repo.to_str().unwrap()])
            .output()
            .expect("init")
            .status
            .success()
    );
    let run = |args: &[&str]| {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
    };
    run(&["declare-label", "Person", "--key", "org", "--key", "n"]);
    run(&["declare-rel-type", "KNOWS"]);
    run(&[
        "query",
        "CREATE (p:Person {org: 'acme', n: 7, team: 'core'})-[:KNOWS {since: 1}]->(p)",
    ]);
    run(&["commit", "-m", "base"]);
    run(&["branch", "reorg"]);
    run(&[
        "query",
        "MATCH (p:Person)-[r]->() SET p.team = 'infra', r.since = 2",
    ]);
    run(&["commit", "-m", "ours"]);
    run(&["checkout", "reorg"]);
    run(&[
        "query",
        "MATCH (p:Person)-[r]->() SET p.team = 'platform', r.since = 3",
    ]);
    run(&["commit", "-m", "theirs"]);
    run(&["checkout", "main"]);

    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    let merged = verb(
        &mut s,
        serde_json::json!({"id": 1, "verb": "merge", "params": {"refspec": "reorg"}}),
    );
    assert_eq!(merged["ok"]["outcome"], "conflicts", "{merged}");
    assert_eq!(merged["ok"]["count"], 2, "{merged}");
    let item = &merged["ok"]["conflicts"][0];
    assert_eq!(item["kind"], "cell", "{merged}");
    assert_eq!(item["label"], "Person");
    assert_eq!(item["key"], serde_json::json!(["acme", 7]));
    assert_eq!(item["property"], "team");
    let knows = &merged["ok"]["conflicts"][1];
    assert_eq!(knows["rel_type"], "KNOWS", "{merged}");
    let sides = ["property", "base", "ours", "theirs"].map(|name| knows[name].clone());
    assert_eq!(
        serde_json::json!(sides),
        serde_json::json!(["since", 1, 2, 3])
    );

    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "report",
            "params": {"from": "main", "to": "reorg", "json": true}}),
    );
    let (streamed, terminal) = collect_stream(&mut s);
    assert_eq!(terminal["ok"]["conflicts"], 2, "{terminal}");
    let text: String = streamed
        .iter()
        .map(|f| f["chunk"].as_str().expect("chunk"))
        .collect();
    let cli = acetone(&repo, &["report", "main", "reorg", "--json"]);
    assert!(cli.status.success(), "{cli:?}");
    assert_eq!(
        text.as_bytes(),
        &cli.stdout[..],
        "byte-identical to the CLI"
    );
    let doc: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(doc["report_version"], 2);
    assert_eq!(
        doc["conflicts"]["items"], merged["ok"]["conflicts"],
        "the merge verb's items are the report's"
    );
}

/// ADR-0096 through the shipped surfaces: a node written under a key that the
/// other branch changed is a `stale-key` item in the `merge` reply and the
/// report, a row of `acetone.conflicts()`, and a refusal at commit, until it is
/// deleted.
#[test]
fn a_merged_key_change_over_the_other_branchs_nodes_is_a_conflict() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    let bin = env!("CARGO_BIN_EXE_acetone");
    assert!(
        Command::new(bin)
            .args(["init", repo.to_str().unwrap()])
            .output()
            .expect("init")
            .status
            .success()
    );
    let run = |args: &[&str]| {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).expect("utf-8")
    };
    run(&["declare-label", "S", "--key", "id"]);
    run(&["commit", "-m", "base"]);
    run(&["branch", "work"]);
    run(&["declare-label", "S", "--key", "name"]);
    run(&["commit", "-m", "redeclare"]);
    run(&["checkout", "work"]);
    run(&["query", "CREATE (:S {id: 7, name: 'x'})"]);
    run(&["commit", "-m", "work"]);
    run(&["checkout", "main"]);

    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);
    let merged = verb(
        &mut s,
        serde_json::json!({"id": 1, "verb": "merge", "params": {"refspec": "work"}}),
    );
    assert_eq!(merged["ok"]["outcome"], "conflicts", "{merged}");
    let expected = serde_json::json!([{
        "kind": "stale-key",
        "label": "S",
        "key": [7],
        "property": null,
        "base": ["name"],
        "ours": ["id"],
        "theirs": null,
    }]);
    assert_eq!(merged["ok"]["conflicts"], expected, "{merged}");
    let report: serde_json::Value =
        serde_json::from_str(&run(&["report", "main", "work", "--json"])).expect("json");
    assert_eq!(report["conflicts"]["items"], expected, "{report}");
    let rows = run(&[
        "query",
        "CALL acetone.conflicts() YIELD kind, label, key, property, base, ours, node \
         RETURN kind, label, key, property IS NULL AS p, base[0] AS b, ours[0] AS o, \
         '_Conflict' IN labels(node) AS n",
        "--format",
        "csv",
    ]);
    assert_eq!(
        rows.lines().nth(1),
        Some("stale-key,S,\"\"\"S\"\" [7]\",true,name,id,true"),
        "{rows}"
    );

    let refused = acetone(&repo, &["commit", "-m", "merge"]);
    assert!(!refused.status.success(), "completion must refuse");
    let message = String::from_utf8(refused.stderr).expect("utf-8");
    assert!(
        message.contains("was written under key (\"id\")"),
        "{message}"
    );
    run(&["query", "MATCH (s:S) DETACH DELETE s"]);
    run(&["query", "CREATE (:S {id: 7, name: 'x'})"]);
    run(&["commit", "-m", "merge"]);
    let rows = run(&[
        "query",
        "MATCH (s:S {name: 'x'}) RETURN s.id",
        "--format",
        "csv",
    ]);
    assert_eq!(rows.trim(), "s.id\n7");
    assert!(run(&["fsck"]).contains("clean"));
}

/// The ids a read query's rows carry, in row order (acetone-d5is.2).
fn read_ids(s: &mut UnixStream, id: u64, params: serde_json::Value) -> Vec<String> {
    write_frame(
        s,
        &serde_json::json!({"id": id, "verb": "query", "params": params}),
    );
    let mut ids = Vec::new();
    loop {
        let frame = read_frame(s);
        if let Some(row) = frame.get("row") {
            ids.push(row["values"][0].as_str().expect("id").to_owned());
        } else {
            assert!(frame.get("ok").is_some(), "the read must succeed: {frame}");
            return ids;
        }
    }
}

/// Readers never take the writer lock (docs/protocol.md, "Concurrency and
/// isolation"; acetone-d5is.2): while another process holds it, a
/// workspace read, a read `at` a ref and `status` all proceed, and see the
/// state the holder has not yet changed.
#[test]
fn reads_proceed_while_another_writer_holds_the_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    // A LIVE lock (this test process's pid): a writer mid-operation.
    let lock = repo.join("acetone-writer.lock");
    std::fs::write(&lock, format!("pid={} unix-time=1\n", std::process::id())).expect("plant lock");
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut s = hello(&socket);

    let cypher = "MATCH (d:Doc) RETURN d.id ORDER BY d.id";
    assert_eq!(
        read_ids(&mut s, 1, serde_json::json!({"cypher": cypher})),
        ["d1", "d2"]
    );
    assert_eq!(
        read_ids(
            &mut s,
            2,
            serde_json::json!({"cypher": cypher, "at": "main"})
        ),
        ["d1", "d2"]
    );
    let st = verb(&mut s, serde_json::json!({"id": 3, "verb": "status"}));
    assert_eq!(st["ok"]["workspace"], "clean", "{st}");
    assert_eq!(st["ok"]["nodes"], 2, "{st}");
    // Only a writer is refused.
    let w = verb(
        &mut s,
        serde_json::json!({"id": 4, "verb": "query",
            "params": {"cypher": "CREATE (:Doc {id: 'x'})"}}),
    );
    assert_eq!(w["error"]["kind"], "locked", "{w}");
}

/// One connection's reads proceed while another connection's merge runs,
/// and each read sees the graph wholly before or wholly after the merge —
/// never a mixture (acetone-d5is.2).
#[test]
fn a_connections_reads_proceed_while_another_connections_merge_runs() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    for args in [
        &["commit", "-m", "base"][..],
        &["branch", "feature"],
        &["checkout", "feature"],
        &["put-node", "Doc", "'d3'"],
        &["commit", "-m", "feature adds d3"],
        &["checkout", "main"],
        &["put-node", "Doc", "'d4'"],
        &["commit", "-m", "main adds d4"],
    ] {
        let out = acetone(&repo, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
    }
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon_args(&repo, &socket, &["--max-concurrent", "2"]);

    let cypher = "MATCH (d:Doc) RETURN d.id ORDER BY d.id";
    let pre = ["d1", "d2", "d4"];
    let post = ["d1", "d2", "d3", "d4"];
    let done = Arc::new(AtomicBool::new(false));
    // The reader confirms its first reads before the merge starts, so its
    // reads provably overlap the merge rather than possibly all following it.
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let reader = {
        let socket = socket.clone();
        let done = Arc::clone(&done);
        std::thread::spawn(move || {
            let mut s = hello(&socket);
            let mut seen = Vec::new();
            let mut id = 0;
            let mut started = Some(started_tx);
            loop {
                id += 1;
                seen.push(read_ids(&mut s, id, serde_json::json!({"cypher": cypher})));
                id += 1;
                seen.push(read_ids(
                    &mut s,
                    id,
                    serde_json::json!({"cypher": cypher, "at": "main"}),
                ));
                if let Some(tx) = started.take() {
                    tx.send(()).expect("signal first reads");
                }
                if done.load(Ordering::SeqCst) {
                    return seen;
                }
            }
        })
    };
    let mut s = hello(&socket);
    started_rx.recv().expect("reader made its first reads");
    let m = verb(
        &mut s,
        serde_json::json!({"id": 1, "verb": "merge", "params": {"refspec": "feature"}}),
    );
    assert_eq!(m["ok"]["outcome"], "merged", "{m}");
    done.store(true, Ordering::SeqCst);
    let seen = reader.join().expect("reader thread");
    // The first reads, confirmed before the merge began, saw the pre-merge
    // graph.
    assert_eq!(seen[0], pre, "{seen:?}");
    assert_eq!(seen[1], pre, "{seen:?}");
    for ids in &seen {
        assert!(
            ids.as_slice() == pre || ids.as_slice() == post,
            "a read saw neither the pre- nor the post-merge graph: {ids:?}"
        );
    }
    // After the merge, both reads see the merged graph.
    assert_eq!(
        read_ids(&mut s, 2, serde_json::json!({"cypher": cypher})),
        post
    );
    assert_eq!(
        read_ids(
            &mut s,
            3,
            serde_json::json!({"cypher": cypher, "at": "main"})
        ),
        post
    );
}

/// The `discard` verb (acetone-omk): it resets the ONE shared workspace, so
/// one connection's discard throws away another connection's staged
/// writes; mid-merge it is refused as `merge-in-progress`.
#[test]
fn the_discard_verb_resets_the_shared_workspace_and_is_refused_mid_merge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon(&repo, &socket);
    let mut a = hello(&socket);
    let mut b = hello(&socket);

    // Connection A stages a write; connection B discards it.
    let w = verb(
        &mut a,
        serde_json::json!({"id": 1, "verb": "query",
        "params": {"cypher": "CREATE (:Doc {id: 'd9'})"}}),
    );
    assert!(w.get("ok").is_some(), "{w}");
    let d = verb(&mut b, serde_json::json!({"id": 2, "verb": "discard"}));
    assert_eq!(d["ok"]["discarded"], true, "{d}");
    let st = verb(&mut a, serde_json::json!({"id": 3, "verb": "status"}));
    assert_eq!(st["ok"]["workspace"], "clean", "A sees B's discard: {st}");
    let d = verb(&mut a, serde_json::json!({"id": 4, "verb": "discard"}));
    assert_eq!(d["ok"]["discarded"], false, "{d}");

    // Build a conflicting merge over the socket.
    let steps = [
        serde_json::json!({"verb": "branch", "params": {"name": "feature"}}),
        serde_json::json!({"verb": "checkout", "params": {"branch": "feature"}}),
        serde_json::json!({"verb": "query",
            "params": {"cypher": "MATCH (d:Doc {id:'d1'}) SET d.v = 2"}}),
        serde_json::json!({"verb": "commit", "params": {"message": "feature edit"}}),
        serde_json::json!({"verb": "checkout", "params": {"branch": "main"}}),
        serde_json::json!({"verb": "query",
            "params": {"cypher": "MATCH (d:Doc {id:'d1'}) SET d.v = 1"}}),
        serde_json::json!({"verb": "commit", "params": {"message": "main edit"}}),
    ];
    for (i, mut step) in steps.into_iter().enumerate() {
        step["id"] = serde_json::json!(10 + i);
        let r = verb(&mut a, step);
        assert!(r.get("ok").is_some(), "{r}");
    }
    let m = verb(
        &mut a,
        serde_json::json!({"id": 20, "verb": "merge", "params": {"refspec": "feature"}}),
    );
    assert_eq!(m["ok"]["outcome"], "conflicts", "{m}");

    let d = verb(&mut b, serde_json::json!({"id": 21, "verb": "discard"}));
    assert_eq!(d["error"]["kind"], "merge-in-progress", "{d}");
    assert!(
        d["error"]["message"]
            .as_str()
            .unwrap()
            .contains("merge --abort"),
        "{d}"
    );
    let st = verb(&mut b, serde_json::json!({"id": 22, "verb": "status"}));
    assert_eq!(
        st["ok"]["merge"]["in_progress"], true,
        "merge untouched: {st}"
    );

    let ab = verb(
        &mut b,
        serde_json::json!({"id": 23, "verb": "merge", "params": {"abort": true}}),
    );
    assert_eq!(ab["ok"]["aborted"], true, "{ab}");
    let d = verb(&mut b, serde_json::json!({"id": 24, "verb": "discard"}));
    assert_eq!(d["ok"]["discarded"], false, "{d}");
}

/// A client that has not finished sending its payload holds up nobody else,
/// and `status` answers even while the last execution permit is taken.
#[test]
fn a_client_that_is_still_sending_holds_no_one_up() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let socket = dir.path().join("acetone.sock");
    let _daemon = start_daemon_args(&repo, &socket, &["--max-concurrent", "1"]);
    let mut sending: Vec<UnixStream> = Vec::new();
    for (verb, params) in [
        ("schema-apply", serde_json::json!({})),
        ("import", serde_json::json!({"format": "ndjson"})),
    ] {
        let mut s = hello(&socket);
        write_frame(
            &mut s,
            &serde_json::json!({"id": 1, "verb": verb, "params": params}),
        );
        write_frame(&mut s, &serde_json::json!({"id": 1, "chunk": ""}));
        sending.push(s);
    }
    let patience = Some(std::time::Duration::from_secs(10));
    let mut s = hello(&socket);
    s.set_read_timeout(patience).expect("timeout");
    write_frame(
        &mut s,
        &serde_json::json!({"id": 2, "verb": "query", "params": {"cypher": "RETURN 1 AS n"}}),
    );
    assert_eq!(read_frame(&mut s)["row"]["values"][0], 1);
    assert_eq!(read_frame(&mut s)["ok"]["rows"], 1);

    // This one takes the only execution permit, and does not read its rows.
    let mut unread = hello(&socket);
    write_frame(
        &mut unread,
        &serde_json::json!({"id": 3, "verb": "query",
            "params": {"cypher": "UNWIND range(0, 90000) AS i RETURN i, 'xxxxxxxxxxxxxxxxxxxx' AS p"}}),
    );
    // Its first row has come, so it is running.
    assert!(read_frame(&mut unread)["row"].is_object());
    for verb in ["status", "schema"] {
        write_frame(&mut s, &serde_json::json!({"id": 4, "verb": verb}));
        assert!(read_frame(&mut s)["ok"].is_object(), "{verb}");
    }
}

/// The payload waits inside the repository, not in the shared temporary
/// directory, and leaves nothing behind.
#[test]
fn a_streamed_import_is_staged_in_the_repository() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let left = |repo: &Path| {
        let git_dir = [repo.join(".git"), repo.to_path_buf()]
            .into_iter()
            .find(|dir| dir.join("HEAD").exists())
            .expect("git dir");
        git_dir.join("acetone-daemon-payloads")
    };
    // What a crashed daemon left is cleared at the next start.
    std::fs::create_dir(left(&repo)).expect("dir");
    std::fs::write(left(&repo).join("0"), "old").expect("write");
    let socket = dir.path().join("acetone.sock");
    let nowhere = dir.path().join("nowhere");
    let _daemon = start_daemon_env(
        &repo,
        &socket,
        &[],
        &[("TMPDIR", nowhere.to_str().unwrap())],
    );
    assert!(!left(&repo).exists());
    assert!(acetone(&repo, &["commit", "-m", "seed"]).status.success());
    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "verb": "import",
            "params": {"format": "ndjson", "label": "Doc"}}),
    );
    write_frame(
        &mut s,
        &serde_json::json!({"id": 1, "chunk": "{\"id\": \"d9\"}\n"}),
    );
    write_frame(&mut s, &serde_json::json!({"id": 1, "chunk_end": true}));
    let ok = read_frame(&mut s);
    assert_eq!(ok["ok"]["nodes"], 1, "{ok}");
    assert_eq!(std::fs::read_dir(left(&repo)).expect("dir").count(), 0);
}
