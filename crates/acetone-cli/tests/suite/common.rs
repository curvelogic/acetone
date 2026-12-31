//! What the CLI tests share: running the shipped binary, reading its output,
//! and driving a daemon over its socket.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread::JoinHandle;

use acetone_graph::repo::Repository;
use acetone_model::schema::{LabelDef, PropertyType, SchemaEntry};
use serde_json::{Value as Json, json};

/// Definitions as an earlier version stored them.
#[path = "../../../acetone-graph/tests/suite/common/stored_schema.rs"]
pub mod stored_schema;

pub const BIN: &str = env!("CARGO_BIN_EXE_acetone");

/// `acetone --repo <repo>` with `args`, not yet run. The author variables are
/// cleared, so a test's commits do not depend on who runs it.
pub fn command(repo: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(BIN);
    command
        .arg("--repo")
        .arg(repo)
        .args(args)
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL");
    command
}

pub fn acetone(repo: &Path, args: &[&str]) -> Output {
    command(repo, args).output().expect("run acetone")
}

/// As [`acetone`], with `input` on standard input.
pub fn acetone_with_stdin(repo: &Path, args: &[&str], input: &str) -> Output {
    let mut child = command(repo, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn acetone");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for acetone")
}

/// Pipe `input` into `acetone shell`.
pub fn shell(repo: &Path, input: &str) -> Output {
    acetone_with_stdin(repo, &["shell"], input)
}

/// Create a repository at `repo`, which must succeed, and return what it said.
#[track_caller]
pub fn init(repo: &Path) -> String {
    let out = Command::new(BIN)
        .arg("init")
        .arg(repo)
        .output()
        .expect("run acetone init");
    ok(&out)
}

/// Declare `label` as 0.7.0 could, which now is refused where a property of
/// `key` has no type (ADR-0136).
pub fn declare_as_0_7_0(repo: &Path, label: &str, key: &[&str], types: &[(&str, PropertyType)]) {
    let key = key.iter().map(|name| (*name).to_owned()).collect();
    let types = types.iter().map(|(n, ty)| ((*n).to_owned(), *ty)).collect();
    let entry = SchemaEntry::Label {
        name: label.to_owned(),
        def: LabelDef::new(key, types, [], []).expect("label"),
    };
    store_schema_as_0_7_0(repo, &[entry]);
}

/// Store `entries` as they are, as 0.7.0 did.
pub fn store_schema_as_0_7_0(repo: &Path, entries: &[SchemaEntry]) {
    let repo = Repository::open(repo).expect("open");
    stored_schema::store_schema_as_0_7_0(&repo, entries);
}

/// Run in `bash`, with the tested binary as `acetone`, the command that
/// `message` gives between backticks from `start` on, with each of `fill`
/// replaced by what stands beside it.
#[track_caller]
pub fn paste(repo: &Path, message: &str, start: &str, fill: &[(&str, &str)]) {
    let bin = tempfile::tempdir().expect("tempdir");
    std::os::unix::fs::symlink(BIN, bin.path().join("acetone")).expect("link");
    let old = std::env::var("PATH").expect("PATH");
    let path = format!("{}:{old}", bin.path().display());
    let from = message.find(&format!("`{start}")).expect("a command") + 1;
    let command = &message[from..];
    // The command ends at the last backtick: a name may hold one.
    let command = &command[..command.rfind('`').expect("its end")];
    let command = fill
        .iter()
        .fold(command.to_owned(), |c, (a, b)| c.replace(a, b));
    let out = Command::new("bash")
        .args(["-c", &command])
        .env("PATH", &path)
        .current_dir(repo)
        .output()
        .expect("bash");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{command}: {said}");
}

/// Commit what `base` does on `main`, then what `ours` does on `main` and
/// `theirs` does on a new branch, `other`. `main` is left checked out. With an
/// empty `base`, the branches part from the commit that is there.
#[track_caller]
pub fn diverge(repo: &Path, base: &[&[&str]], ours: &[&[&str]], theirs: &[&[&str]]) {
    #[track_caller]
    fn commit(repo: &Path, commands: &[&[&str]], message: &str) {
        for args in commands {
            ok(&acetone(repo, args));
        }
        ok(&acetone(repo, &["commit", "-m", message]));
    }
    if !base.is_empty() {
        commit(repo, base, "base");
    }
    ok(&acetone(repo, &["branch", "other"]));
    commit(repo, ours, "ours");
    ok(&acetone(repo, &["checkout", "other"]));
    commit(repo, theirs, "theirs");
    ok(&acetone(repo, &["checkout", "main"]));
}

/// [`diverge`], then merge `other` into `main`, which must stop on conflicts.
/// Returns what the merge printed.
#[track_caller]
pub fn conflicted_merge(
    repo: &Path,
    base: &[&[&str]],
    ours: &[&[&str]],
    theirs: &[&[&str]],
) -> String {
    diverge(repo, base, ours, theirs);
    let out = acetone(repo, &["merge", "other"]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "the merge must stop on conflicts: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    stdout(&out)
}

pub fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).expect("stdout is UTF-8")
}

pub fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).expect("stderr is UTF-8")
}

/// The standard output of a command that must have succeeded.
#[track_caller]
pub fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "acetone failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    stdout(out)
}

/// The standard error of a command that must have failed.
#[track_caller]
pub fn refused(out: &Output) -> String {
    assert!(
        !out.status.success(),
        "expected a refusal, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    stderr(out)
}

/// A running `acetone serve`, killed when dropped. Its standard error is read
/// as it comes, so a full pipe cannot block the daemon, and it is printed when
/// the test is failing.
pub struct Daemon {
    pub child: Child,
    stderr: Option<JoinHandle<String>>,
}

impl Daemon {
    /// Start a daemon with extra arguments and environment variables, and wait
    /// until it is ready.
    pub fn start(repo: &Path, socket: &Path, args: &[&str], env: &[(&str, &str)]) -> Self {
        let mut child = command(repo, &["serve", "--socket"])
            .arg(socket)
            .args(args)
            .envs(env.iter().copied())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn daemon");
        let stdout = child.stdout.take().expect("stdout is piped");
        let mut stderr = child.stderr.take().expect("stderr is piped");
        // Made before anything is checked, so that a daemon which never
        // becomes ready is killed and its standard error printed too.
        let daemon = Daemon {
            child,
            stderr: Some(std::thread::spawn(move || {
                let mut bytes = Vec::new();
                let _ = stderr.read_to_end(&mut bytes);
                String::from_utf8_lossy(&bytes).into_owned()
            })),
        };
        // The readiness line (ADR-0074 §7).
        let ready = BufReader::new(stdout)
            .lines()
            .next()
            .expect("the daemon exited before it was ready")
            .expect("read the readiness line");
        let ready: Json = serde_json::from_str(&ready).expect("the readiness line is JSON");
        assert_eq!(ready["ready"], true, "{ready}");
        assert_eq!(ready["protocol"], 1, "{ready}");
        daemon
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let text = self.stderr.take().and_then(|reader| reader.join().ok());
        if std::thread::panicking() {
            eprintln!("--- daemon stderr ---\n{}", text.unwrap_or_default());
        }
    }
}

pub fn write_frame(s: &mut impl Write, v: &Json) {
    let b = serde_json::to_vec(v).expect("encode");
    s.write_all(&(b.len() as u32).to_be_bytes()).expect("len");
    s.write_all(&b).expect("body");
}

pub fn read_frame(s: &mut impl Read) -> Json {
    let mut len = [0u8; 4];
    s.read_exact(&mut len).expect("len");
    let mut buf = vec![0u8; u32::from_be_bytes(len) as usize];
    s.read_exact(&mut buf).expect("body");
    serde_json::from_slice(&buf).expect("json")
}

/// Connect to a daemon and exchange greetings.
pub fn hello(socket: &Path) -> UnixStream {
    let mut s = UnixStream::connect(socket).expect("connect");
    let server_hello = read_frame(&mut s);
    assert_eq!(server_hello["acetone"]["protocol"], 1, "{server_hello}");
    write_frame(&mut s, &json!({"acetone": {"protocol": 1}}));
    s
}

/// Read on to the frame that ends a reply: `ok` or `error`.
pub fn terminal(s: &mut UnixStream) -> Json {
    let mut frame = read_frame(s);
    while frame.get("ok").is_none() && frame.get("error").is_none() {
        frame = read_frame(s);
    }
    frame
}

/// Send one request and return the frame that ends its reply.
pub fn verb(s: &mut UnixStream, req: Json) -> Json {
    write_frame(s, &req);
    terminal(s)
}
