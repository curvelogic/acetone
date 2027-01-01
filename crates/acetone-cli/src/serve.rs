//! `acetone serve` — the per-repository daemon (ADR-0074, `acetone-pz0k`).
//!
//! A `0600` unix domain socket speaking the length-prefixed JSON frame
//! protocol (ADR-0074) — versioned hello, then the `query` verb (read
//! AND write) with streamed rows, the advisory channel, and typed
//! terminal frames (a write's terminal `ok` carries its summary counts;
//! a write may opt into relationship-type coinage via
//! `params.autodeclare`), a read-only `status` verb, and the first
//! payload verbs `schema-apply` and `import` (the document/source
//! streams in as `chunk` frames — no path over the wire, ADR-0074 §4)
//! — under the CLI's per-query budgets, but with fewer rows (ADR-0074 §6)
//! and less memory (ADR-0108), bounded by `--max-concurrent`. One writer
//! wins the single-writer lock; a concurrent write returns a typed
//! `graph` (locked) error to retry, exactly as two concurrent CLI
//! processes would. On a write that hits a lock left by a SIGKILLed
//! writer, the daemon (only) breaks it if its pid is dead and retries
//! once (ADR-0074 §8). The ref-advancing verbs `commit`/`branch`/
//! `checkout`/`merge`/`resolve` operate on the ONE shared per-worktree
//! workspace — a connection is a view onto it, like concurrent CLI
//! processes (per-connection isolated sessions are anticipated future
//! work).
//!
//! Security model (ADR-0074 §1): the socket IS the authentication — the
//! kernel enforces `0600`; the daemon holds no auth code and trusts every
//! connected peer, treating only their *data* as untrusted.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use serde_json::{Value as Json, json};

use acetone_core::cypher::exec::value::Value as QueryValue;
use acetone_core::cypher::exec::{ExecError, ResourceLimit};
use acetone_core::cypher::session::{Outcome, QueryError, Session};
use acetone_core::graph::GraphError;
use acetone_core::graph::lock::{DaemonLock, StaleLockOutcome, break_stale_lock};
use acetone_core::graph::repo::Repository;
use acetone_core::store::Signature;

use crate::documents;
use crate::failure::graph_error_kind;

/// Serialises stale-writer-lock recovery across this daemon's connection
/// threads (ADR-0074 §8): with at most one recoverer active in the process,
/// the double-recoverer race — two threads each unlinking and recreating the
/// lock — cannot occur, so no thread ever removes another's freshly-acquired
/// lock. This holds **within one daemon process** — and the one-daemon-
/// per-worktree premise it needs is now ENFORCED, not assumed: `serve` and
/// `serve --stdio` each take the kernel-held `DaemonLock` at startup
/// (ADR-0077, acetone-pz0k.7), so a second daemon on the same worktree is
/// refused before it can serve at all. A plain `()` mutex, held only for
/// the brief break decision, never across a write.
static LOCK_RECOVERY: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Break a stale writer lock and report whether the caller should retry
/// (ADR-0074 §8), serialised behind [`LOCK_RECOVERY`]. Returns `true` only
/// when the lock was genuinely stale (dead pid) and removed, or was already
/// gone — never when a live process holds it.
fn recover_stale_writer_lock(repo: &Repository) -> bool {
    let _guard = LOCK_RECOVERY.lock().unwrap_or_else(|e| e.into_inner());
    matches!(
        break_stale_lock(repo.store().git_dir()),
        Ok(StaleLockOutcome::Broken | StaleLockOutcome::Absent)
    )
}

/// Run a write operation and, if it failed on the single-writer lock left by
/// a dead writer, break that lock and retry ONCE (ADR-0074 §8). The `query`
/// write path and the ref-advancing verbs (`commit`/`checkout`/`merge`/
/// `resolve`) go through this, and the `schema-apply`/`import` cores do
/// too via [`is_anyhow_locked`] (their errors arrive through `anyhow`;
/// acetone-pz0k.7 closed that deferred half) — so a SIGKILLed writer's
/// stale lock never crash-loops any write verb (PR #270 review). A
/// *live* lock is NOT retried — `recover_stale_writer_lock` returns false and
/// short-circuits the retry — so genuine contention returns its typed error
/// to the client unchanged, and a live lock is never broken.
fn with_lock_recovery<T, E>(
    repo: &Repository,
    is_locked: impl Fn(&E) -> bool,
    mut op: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    let first = op();
    match &first {
        Err(e) if is_locked(e) && recover_stale_writer_lock(repo) => op(),
        _ => first,
    }
}

/// Whether a `GraphError` is the single-writer-lock conflict.
fn is_graph_locked(e: &GraphError) -> bool {
    matches!(e, GraphError::Locked { .. })
}

/// Whether an `anyhow` error chain carries the single-writer-lock conflict
/// anywhere — the `schema-apply`/`import` cores wrap their `GraphError`s in
/// context layers, so the recovery helper keys on the chain, not the
/// surface (acetone-pz0k.7).
fn is_anyhow_locked(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<GraphError>()
            .is_some_and(is_graph_locked)
    })
}

/// The frame transport: any bidirectional byte stream. The frame protocol
/// is transport-agnostic (ADR-0074); today's transports are the unix
/// socket and the stdio pipe pair (acetone-zavr.2).
trait Transport: Read + Write {
    /// A new message starts here: a frame, a payload or a reply. A transport
    /// that times its peer starts again.
    fn start_message(&mut self) {}

    /// The next message is a request, which the peer need never send. A
    /// transport that is told to close may end here, as if the peer had.
    fn await_request(&mut self) {
        self.start_message();
    }
}

/// A unix socket whose peer must keep up (ADR-0090). No wait is longer than
/// [`io_timeout`], and nor is all the waiting for the peer over one message,
/// but for a second more for each [`SLOWEST_PEER`] bytes moved.
struct PacedSocket {
    socket: UnixStream,
    grace: std::time::Duration,
    waited: std::time::Duration,
    moved: u64,
    /// No byte of the hello or request being waited for has come.
    idle: bool,
    draining: Arc<AtomicBool>,
}

/// How often a connection with no request looks whether the daemon is
/// draining. It then closes at once (ADR-0117).
const IDLE_LOOK: std::time::Duration = std::time::Duration::from_millis(200);

/// Bytes a second below which a peer is too slow, once its grace is spent.
const SLOWEST_PEER: u64 = 64 * 1024;

/// The most that one write hands to the socket. The system starts its timeout
/// again whenever a peer takes part of a write, so the pace holds only between
/// writes. Linux takes this much in one piece, but may let a writer sleep for
/// the whole limit before it takes it: a peer that stops inside a frame can
/// then hold its place for up to twice the limit.
const WRITE_STEP: usize = 16 * 1024;

impl PacedSocket {
    fn new(socket: UnixStream, grace: std::time::Duration, draining: Arc<AtomicBool>) -> Self {
        PacedSocket {
            socket,
            grace,
            waited: std::time::Duration::ZERO,
            moved: 0,
            idle: true,
            draining,
        }
    }

    /// Take one step, which waits for the peer no longer than it has left, nor
    /// than `most`.
    fn paced(
        &mut self,
        most: std::time::Duration,
        limit: impl FnOnce(&UnixStream, Option<std::time::Duration>) -> std::io::Result<()>,
        step: impl FnOnce(&mut UnixStream) -> std::io::Result<usize>,
    ) -> std::io::Result<usize> {
        let allowed = self.grace.saturating_add(std::time::Duration::from_millis(
            self.moved.saturating_mul(1000) / SLOWEST_PEER,
        ));
        let left = allowed.saturating_sub(self.waited);
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the peer is too slow",
            ));
        }
        // Time earned by moving bytes is for moving more: a peer that stops
        // altogether has the grace and no longer. A timeout under a
        // microsecond would round down to none at all.
        let wait = left
            .min(self.grace)
            .min(most)
            .max(std::time::Duration::from_millis(1));
        match limit(&self.socket, Some(wait)) {
            // macOS refuses to set a timeout once the peer has closed; the
            // step then returns at once.
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {}
            set => set?,
        }
        let start = std::time::Instant::now();
        let result = step(&mut self.socket);
        self.waited = self.waited.saturating_add(start.elapsed());
        if let Ok(n) = &result {
            self.moved = self.moved.saturating_add(*n as u64);
        }
        result
    }
}

impl Read for PacedSocket {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.idle {
            // Read before the look, so that what came before the drain is
            // found by it.
            let closing = self.draining.load(Ordering::SeqCst);
            match self.paced(IDLE_LOOK, UnixStream::set_read_timeout, |s| s.read(buf)) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if closing {
                        return Ok(0);
                    }
                }
                // A signal ended the wait, not the peer: still idle.
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                done => {
                    self.idle = false;
                    return done;
                }
            }
        }
        self.paced(self.grace, UnixStream::set_read_timeout, |s| s.read(buf))
    }
}

impl Write for PacedSocket {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let step = &buf[..buf.len().min(WRITE_STEP)];
        self.paced(self.grace, UnixStream::set_write_timeout, |s| s.write(step))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.socket.flush()
    }
}

impl Transport for PacedSocket {
    fn start_message(&mut self) {
        self.waited = std::time::Duration::ZERO;
        self.moved = 0;
    }

    fn await_request(&mut self) {
        self.start_message();
        self.idle = true;
    }
}

/// The stdio transport (acetone-zavr.2, ADR-0076's companion): stdin and
/// stdout combined into one bidirectional frame stream — the LSP
/// child-process pattern. The host spawns the daemon and owns the pipe, so
/// the kernel-ACL question disappears (the pipe is private to the parent
/// by construction). Stdout discipline: nothing but frames is written to
/// it — logs go to stderr, and the readiness line is socket-mode-only (the
/// server-first hello is the readiness signal here).
struct StdioStream {
    input: std::io::Stdin,
    output: std::io::Stdout,
}

impl Read for StdioStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.input.read(buf)
    }
}

impl Write for StdioStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.output.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.output.flush()
    }
}

impl Transport for StdioStream {}

/// Frames above this are refused at the framing layer, before any parse
/// (ADR-0074 §2 — the import-bound precedent applied to the wire).
const MAX_FRAME_BYTES: u32 = 16 * 1024 * 1024;

/// A frame up to this size is read at once. A larger one first takes its size
/// from [`FRAME_BUDGET_BYTES`] (ADR-0090).
const SMALL_FRAME_BYTES: usize = 128 * 1024;

/// A frame that needs up to this much memory once parsed takes nothing from
/// the budget for it.
const SMALL_PARSED_BYTES: usize = 1024 * 1024;

/// The larger frames held at one time as text, over all connections.
const FRAME_BUDGET_BYTES: usize = 4 * MAX_FRAME_BYTES as usize;

/// The memory they may need at one time once parsed ([`parsed_bytes`]).
const PARSED_BUDGET_BYTES: usize = 256 * 1024 * 1024;

/// Payloads (`schema-apply`, `import`) being received or applied at one time.
/// Their own bound, so that a client still sending one does not hold a permit
/// that a query needs.
const MAX_PAYLOADS: usize = 8;

/// `status` and `schema` answered at one time. Apart from `--max-concurrent`,
/// so that they answer while queries run.
const MAX_LOOKUPS: usize = 4;

/// What the connections share: a bound on each thing they use up (ADR-0090).
struct Bounds {
    /// Requests executing: `--max-concurrent`.
    execution: Semaphore,
    lookups: Semaphore,
    payloads: Semaphore,
    /// Bytes of large frames as text, then bytes of what they become. A frame
    /// takes them in that order and only waits for the second while holding
    /// the first, so two frames cannot each hold what the other needs.
    frames: Semaphore,
    parsed: Semaphore,
    /// How long to wait for a place among the payloads or the frames.
    patience: std::time::Duration,
}

impl Bounds {
    fn new(max_concurrent: usize) -> Self {
        Bounds {
            execution: Semaphore::new(max_concurrent),
            lookups: Semaphore::new(MAX_LOOKUPS),
            payloads: Semaphore::new(MAX_PAYLOADS),
            frames: Semaphore::new(FRAME_BUDGET_BYTES),
            parsed: Semaphore::new(PARSED_BUDGET_BYTES),
            patience: io_timeout(),
        }
    }
}

/// The protocol major this build speaks (changes only by ADR).
const PROTOCOL: u64 = 1;

/// Cap on simultaneously-open connections (ADR-0074 §6, PR #259 review
/// major 3): thread-per-connection with no cap let a peer exhaust threads
/// and memory by opening sockets that send nothing. The host owns
/// admission above this.
const MAX_CONNECTIONS: usize = 256;

/// Idle/stall IO timeout, in seconds, for both read and write on a
/// connection: a peer that opens a socket and does not speak (no hello,
/// a truncated frame) or that sends a query and stops READING its result
/// (starving a query permit) must not park a thread forever (PR #259
/// review majors 2/4 + M2). Overridable via `ACETONE_SERVE_IO_TIMEOUT_SECS`
/// so tests can exercise the release deterministically without waiting the
/// production default.
fn io_timeout() -> std::time::Duration {
    let secs = std::env::var("ACETONE_SERVE_IO_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(30);
    std::time::Duration::from_secs(secs)
}

/// How long a SIGTERM drain waits for in-flight connections before exiting
/// anyway (ADR-0074 §7's drain, acetone-zavr.5). Matches the io timeout's
/// default so an idle keep-alive peer cannot hold the drain longer than it
/// could hold a read. Overridable via `ACETONE_SERVE_DRAIN_GRACE_SECS` so
/// tests need not wait the production default.
fn drain_grace() -> std::time::Duration {
    let secs = std::env::var("ACETONE_SERVE_DRAIN_GRACE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(30);
    std::time::Duration::from_secs(secs)
}

/// Per-query result-row ceiling for the daemon — well below the library
/// default (1,000,000) because the daemon materialises the whole result
/// and its peak is summed across `--max-concurrent` (ADR-0074 §6).
const DAEMON_MAX_RESULT_ROWS: u64 = 100_000;

/// The most memory one of the daemon's queries may hold: a quarter of the
/// library default, because `--max-concurrent` of them run at once, four
/// unless the host says otherwise (ADR-0108).
const DAEMON_MAX_QUERY_MEMORY: u64 = 1 << 30;

/// The graph a daemon serves: the repository, and the graph in it that
/// `--graph` names.
pub struct Target {
    pub repo_path: PathBuf,
    pub graph: Option<String>,
}

impl Target {
    fn open(&self) -> Result<Repository> {
        crate::commands::open(&self.repo_path, self.graph.as_deref())
    }
}

pub fn serve(
    target: Target,
    socket: &Path,
    max_concurrent: usize,
    timeout_secs: u64,
) -> Result<()> {
    if max_concurrent == 0 {
        bail!("--max-concurrent must be at least 1");
    }
    // Validate the repository before binding, so a bad --repo fails
    // fast. Each connection then opens its OWN Repository handle —
    // gitoxide's internals are not Send, and per-connection handles are
    // the honest model anyway: concurrent connections behave exactly
    // like concurrent CLI processes (unlimited MVCC readers, one writer
    // via the existing lock).
    let probe = target.open()?;
    // The daemon-exclusivity lock (ADR-0077, acetone-pz0k.7): one daemon
    // per worktree, enforced by a kernel flock held for this process's
    // lifetime — the premise LOCK_RECOVERY's one-recoverer argument needs,
    // now guaranteed rather than assumed. Taken before the socket binds so
    // a refused daemon leaves no socket behind.
    let _daemon_lock =
        DaemonLock::acquire(probe.store().git_dir()).context("starting the daemon")?;
    clear_staged_payloads(probe.store().git_dir());
    drop(probe);
    let target = Arc::new(target);

    reclaim_stale_socket(socket)?;

    // Bind inside a private 0700 staging directory, then atomically
    // rename the socket into place — so the socket is NEVER
    // world-connectable, closing the bind→chmod TOCTOU in which the
    // kernel ACL (the daemon's ONLY authentication, ADR-0074 §1) does not
    // yet hold, INCLUDING on the staging path (PR #259 review major 1 and
    // its residual): the staging dir's 0700 makes the socket unreachable
    // from the instant of bind, whatever the umask, with no FFI.
    // `rename` within a filesystem is atomic, and the daemon has not
    // begun accepting, so no peer can connect to the temp path either.
    let staging_dir = private_staging_dir(socket)?;
    let staging = staging_dir.join("s");
    let listener =
        UnixListener::bind(&staging).with_context(|| format!("binding {}", staging.display()))?;
    // Belt-and-braces on the socket itself, before it leaves the 0700 dir.
    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o600))
        .context("restricting the socket to 0600")?;
    let published = std::fs::rename(&staging, socket);
    let _ = std::fs::remove_dir_all(&staging_dir);
    published.with_context(|| format!("publishing the socket at {}", socket.display()))?;
    let mut socket_guard = SocketGuard(Some(PublishedSocket::at(socket)?));

    // `--max-concurrent` bounds simultaneous query EXECUTION (summed
    // per-query budgets in one address space, ADR-0074 §6);
    // `MAX_CONNECTIONS` separately bounds open connections so an idle
    // peer cannot exhaust threads (PR #259 review majors 2/3).
    let bounds = Arc::new(Bounds::new(max_concurrent));
    let conn_permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));

    // Graceful SIGTERM drain (ADR-0074 §7, acetone-zavr.5): the handler
    // thread sets the flag, then wake-connects once to the published socket
    // so the blocking accept below returns and sees it. Registered only
    // after the socket is published, so the wake-connect always has an
    // endpoint; a SIGTERM in the start-up window before this point, which
    // ends before the daemon says it is ready, keeps the default disposition
    // (die; stale-socket reclaim covers it).
    let draining = Arc::new(AtomicBool::new(false));
    {
        let draining = Arc::clone(&draining);
        let socket = socket.to_path_buf();
        let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM])
            .context("registering the SIGTERM handler")?;
        std::thread::Builder::new()
            .name("signals".into())
            .spawn(move || {
                // The thread loops for the process's lifetime: dropping the
                // Signals iterator would leave SIGTERM registered-but-ignored
                // (signal-hook does not restore the default disposition), so
                // a one-shot thread would make every later SIGTERM a no-op
                // (PR #276 review SF-1). The first signal starts the drain
                // and wakes the accept loop; a repeat means the host is done
                // waiting — exit at once, nonzero. The repeat also covers the
                // two paths that can lose the first wake (the wake-connect
                // failing on an externally removed socket; the wake being
                // consumed by the accept-error arm).
                for _ in signals.forever() {
                    if draining.swap(true, Ordering::SeqCst) {
                        eprintln!("second SIGTERM during the drain; exiting immediately");
                        std::process::exit(1);
                    }
                    let _ = UnixStream::connect(&socket);
                }
            })
            .context("spawning the signal thread")?;
    }

    // Readiness handshake: exactly one line on stdout (ADR-0074 §7). It comes
    // after the SIGTERM handler, so a host that stops the daemon as soon as it
    // is ready still gets the graceful drain (acetone-qw8k).
    println!(
        "{}",
        json!({"ready": true, "pid": std::process::id(), "protocol": PROTOCOL})
    );
    std::io::stdout().flush().ok();

    for stream in listener.incoming() {
        if draining.load(Ordering::SeqCst) {
            break;
        }
        let mut stream = match stream {
            Ok(s) => PacedSocket::new(s, io_timeout(), Arc::clone(&draining)),
            // EMFILE and friends: at the fd limit. Back off rather than
            // spin, and never die on a transient accept error — but honour
            // a drain first: this arm can be what consumed the SIGTERM
            // wake connection (EMFILE is plausible exactly when a host
            // drains an overloaded daemon), and re-blocking in accept here
            // would strand the drain (PR #276 review SF-1).
            Err(e) => {
                if draining.load(Ordering::SeqCst) {
                    break;
                }
                eprintln!("accept error: {e}");
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }
        };
        // Refuse politely at the connection cap rather than spawning an
        // unbounded thread; the permit lives for the whole handler.
        let Some(conn_permit) = conn_permits.try_acquire() else {
            let _ = write_frame(
                &mut stream,
                &json!({"error": {
                    "kind": "busy",
                    "message": "the daemon is at its connection limit; retry",
                }}),
            );
            continue;
        };
        let bounds = Arc::clone(&bounds);
        let draining = Arc::clone(&draining);
        let target = Arc::clone(&target);
        // A spawn failure must not unwind the accept loop: drop the
        // permit (by not moving it in) and keep serving.
        let spawned = std::thread::Builder::new().spawn(move || {
            let _conn_permit = conn_permit; // released when the handler ends
            // A peer that never speaks — or that sends a query and then
            // stops READING its large result — must not park this thread,
            // and with it a query permit, forever (PR #259 review M2 +
            // re-review): symmetric read AND write timeouts. The write
            // timeout is the half that stops the slow-reader permit
            // starvation, since result frames go out under the query
            // permit.
            let timeout = Some(stream.grace);
            let socket = &stream.socket;
            let deadlines = socket
                .set_read_timeout(timeout)
                .and(socket.set_write_timeout(timeout));
            if deadlines.is_err() {
                let _ = write_frame(
                    &mut stream,
                    &json!({"error": {"kind": "internal", "message": "socket setup failed"}}),
                );
                return;
            }
            let repo = match target.open() {
                Ok(r) => r,
                Err(e) => {
                    // Answer with a frame, never a bare EOF.
                    let _ = write_frame(
                        &mut stream,
                        &json!({"error": {
                            "kind": "internal",
                            "message": format!("could not open repository: {e:#}"),
                        }}),
                    );
                    return;
                }
            };
            if let Err(e) = connection(
                &mut stream,
                &repo,
                &target,
                &bounds,
                &draining,
                timeout_secs,
            ) {
                // A broken/idle peer is routine, not a daemon error.
                eprintln!("connection ended: {e:#}");
            }
        });
        if spawned.is_err() {
            eprintln!("could not spawn a connection handler; backing off");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    // Drain (only reachable via the SIGTERM flag): stop accepting, unlink
    // the socket immediately so new connects fail fast, then wait for the
    // in-flight handlers — each finishes its current request and closes —
    // bounded by the grace period. Exit is 0 either way: a clean stop is
    // what the host asked for; abandoned stragglers are noted on stderr.
    // Unlink before dropping the listener so there is no instant in which
    // the path is free while this daemon still exists — a restarting host's
    // reclaim can never race into the gap (PR #276 review, SF-2 residue).
    // Emptying the guard is what unlinks: it must not happen again at process
    // exit, by which time the path may hold a new daemon's socket (SF-2).
    drop(socket_guard.0.take());
    drop(listener);
    eprintln!("draining: stopped accepting; waiting for in-flight connections");
    let deadline = std::time::Instant::now() + drain_grace();
    loop {
        let active = MAX_CONNECTIONS - conn_permits.available();
        if active == 0 {
            break;
        }
        if std::time::Instant::now() >= deadline {
            eprintln!("drain grace expired with {active} connection(s) still open; exiting");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    Ok(())
}

/// Serve the frame protocol over stdin/stdout — `acetone serve --stdio`
/// (acetone-zavr.2, ADR-0076's companion): the LSP child-process pattern.
/// One connection by construction (no accept loop, no connection cap, no
/// socket lifecycle, no readiness line — the server-first hello is the
/// readiness signal). Graceful shutdown is the parent closing stdin: the
/// in-flight request completes, the request loop sees EOF, and the process
/// exits 0. IO timeouts are socket-mode-only — the pipe peer is the parent
/// by construction, and a dead parent yields EOF/EPIPE. SIGTERM keeps its
/// default disposition (die): with no socket there is nothing to reclaim,
/// and the pipe vanishes with the process. A stdio child is still a daemon
/// instance of this repository — the writer-lock story (ADR-0077,
/// acetone-pz0k.7) applies to it identically.
pub fn serve_stdio(target: &Target, max_concurrent: usize, timeout_secs: u64) -> Result<()> {
    if max_concurrent == 0 {
        bail!("--max-concurrent must be at least 1");
    }
    let repo = target.open()?;
    // A stdio child is a daemon instance: the same exclusivity lock
    // applies to it identically (ADR-0077; PR #278 review).
    let _daemon_lock =
        DaemonLock::acquire(repo.store().git_dir()).context("starting the daemon")?;
    clear_staged_payloads(repo.store().git_dir());
    let bounds = Bounds::new(max_concurrent);
    let draining = AtomicBool::new(false);
    let mut stream = StdioStream {
        input: std::io::stdin(),
        output: std::io::stdout(),
    };
    connection(&mut stream, &repo, target, &bounds, &draining, timeout_secs)
}

/// Make way for a new socket at `path`. A crashed daemon's leftover is
/// removed (the ADR-0074 §8 crash-loop, arriving via §7). Anything else is
/// left as it is and refused: a socket something is serving (PR #259 review
/// major 5), one that cannot be tested, and a file that is not a socket.
fn reclaim_stale_socket(path: &Path) -> Result<()> {
    let found = match std::fs::symlink_metadata(path) {
        Ok(found) => found,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).with_context(|| format!("reading the socket path {}", path.display()));
        }
    };
    if !found.file_type().is_socket() {
        bail!(
            "{} exists and is not a socket; move it away or choose another --socket path",
            path.display()
        );
    }
    match UnixStream::connect(path) {
        Ok(_) => bail!(
            "socket path {} is already served by a live daemon",
            path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => std::fs::remove_file(path)
            .with_context(|| format!("removing the stale socket {}", path.display())),
        // Not proof that nobody is there, so it stays.
        Err(e) => Err(e).with_context(|| {
            format!(
                "socket path {} is in use, or cannot be tested",
                path.display()
            )
        }),
    }
}

/// A new `0700` directory beside `socket`. It has that mode from the start,
/// and one that is already there is left alone.
fn private_staging_dir(socket: &Path) -> Result<PathBuf> {
    let mut attempt = 0;
    loop {
        let dir = socket.with_extension(format!("staging.{}.{attempt}", std::process::id()));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1;
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("creating the staging dir {}", dir.display()));
            }
        }
    }
}

/// The socket this daemon published, unlinked on drop if it is still the one
/// at its path.
struct PublishedSocket {
    path: PathBuf,
    identity: (u64, u64),
}

impl PublishedSocket {
    fn at(path: &Path) -> Result<Self> {
        let found = std::fs::symlink_metadata(path)
            .with_context(|| format!("reading the published socket {}", path.display()))?;
        Ok(PublishedSocket {
            path: path.to_path_buf(),
            identity: (found.dev(), found.ino()),
        })
    }
}

impl Drop for PublishedSocket {
    fn drop(&mut self) {
        let ours = std::fs::symlink_metadata(&self.path)
            .is_ok_and(|found| (found.dev(), found.ino()) == self.identity);
        if ours {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Unlinks the socket on shutdown paths that drop the listener. The drain
/// empties it early: between that unlink and process exit (up to the grace
/// period) the host may already have bound a NEW daemon at the path, and an
/// unlink at exit would sever that daemon's live socket (PR #276 review SF-2).
struct SocketGuard(Option<PublishedSocket>);

fn connection(
    stream: &mut dyn Transport,
    repo: &Repository,
    target: &Target,
    bounds: &Bounds,
    draining: &AtomicBool,
    timeout_secs: u64,
) -> Result<()> {
    // Hello, both ways (ADR-0074 §3). The daemon speaks first so a
    // client can fail fast on a protocol mismatch without composing one.
    write_frame(
        stream,
        &json!({"acetone": {"protocol": PROTOCOL, "version": env!("CARGO_PKG_VERSION")}}),
    )?;
    let hello = read_frame(stream, bounds)?
        .context("peer closed before hello")?
        .json;
    let peer_protocol = hello
        .pointer("/acetone/protocol")
        .and_then(Json::as_u64)
        .unwrap_or(0);
    if peer_protocol != PROTOCOL {
        write_frame(
            stream,
            &json!({"error": {
                "kind": "protocol-mismatch",
                "message": format!("this daemon speaks protocol {PROTOCOL}"),
            }}),
        )?;
        return Ok(());
    }

    // Request loop: one request at a time per connection (a client wanting
    // parallelism opens connections; admission is the host's business).
    loop {
        stream.await_request();
        // Its share of the frame budget is given back when it has been served.
        let Some(frame) = read_frame(stream, bounds)? else {
            return Ok(());
        };
        let request = &frame.json;
        stream.start_message(); // the reply
        let id = match request.get("id") {
            Some(id) if id_fits(id) => id.clone(),
            _ => Json::Null,
        };
        if request.get("verb").is_none()
            && (request.get("chunk").is_some() || request.get("chunk_end").is_some())
        {
            // The payload of a verb that was not known to have one. Answering
            // each of its frames would put every later reply out of step.
            bad_request(stream, &id, "a chunk frame came where a request belongs")?;
            bail!("a chunk frame outside a payload");
        }
        match read_request(request) {
            Ok((verb, params)) => {
                let _permit = match verb.bound {
                    Bound::Execution => Some(bounds.execution.acquire()),
                    Bound::Lookup => Some(bounds.lookups.acquire()),
                    Bound::OncePayloadIsIn => None,
                };
                let served = Served {
                    repo,
                    target,
                    bounds,
                    timeout_secs,
                };
                (verb.run)(stream, &served, &params, &id)?;
            }
            Err(refusal) => {
                // The payload is on its way whatever the answer: read it, so
                // that what follows it is read as the next request.
                if let Some(cap) = refusal.payload {
                    let cap = payload_cap(cap);
                    read_payload_to_writer(stream, &id, cap, bounds, &mut std::io::sink())?;
                }
                write_frame(
                    stream,
                    &json!({"id": id, "error": {
                        "kind": refusal.kind,
                        "message": refusal.message,
                    }}),
                )?;
            }
        }
        // Under a drain, the request just read was served in full; close
        // the connection (a plain EOF to the peer) instead of reading
        // another one (acetone-zavr.5).
        if draining.load(Ordering::SeqCst) {
            return Ok(());
        }
    }
}

// --- what a request may say (ADR-0113) --------------------------------------

/// What every verb is served with.
struct Served<'a> {
    repo: &'a Repository,
    target: &'a Target,
    bounds: &'a Bounds,
    timeout_secs: u64,
}

/// The type of a parameter.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Text,
    Flag,
    Count,
    /// `["key=value", ...]`.
    Trailers,
    /// `{name, email}`, or null for the neutral identity.
    Author,
    /// Values for a query's `$name`s.
    Bindings,
}

impl Kind {
    fn admits(self, value: &Json) -> bool {
        match self {
            Kind::Text => value.is_string(),
            Kind::Flag => value.is_boolean(),
            Kind::Count => value.is_u64(),
            Kind::Trailers => value
                .as_array()
                .is_some_and(|items| items.iter().all(Json::is_string)),
            Kind::Author => value.is_null() || value.is_object(),
            Kind::Bindings => value.is_object(),
        }
    }

    fn described(self) -> &'static str {
        match self {
            Kind::Text => "a string",
            Kind::Flag => "true or false",
            Kind::Count => "a whole number, 0 or more",
            Kind::Trailers => "an array of \"key=value\" strings",
            Kind::Author => AUTHOR_SHAPE,
            Kind::Bindings => "a JSON object {name: value}",
        }
    }
}

/// What bounds a verb while it runs (ADR-0090).
#[derive(Clone, Copy)]
enum Bound {
    Execution,
    /// Apart from queries, so that it answers while they run.
    Lookup,
    /// The verb takes its own permit once its payload has arrived.
    OncePayloadIsIn,
}

type Run = fn(&mut dyn Transport, &Served, &Params, &Json) -> Result<()>;

/// A verb and all that a request for it may say.
struct Verb {
    name: &'static str,
    /// Without these it is refused.
    needs: &'static [(&'static str, Kind)],
    takes: &'static [(&'static str, Kind)],
    /// The first cannot be given with any of the others.
    apart: &'static [(&'static str, &'static [&'static str])],
    bound: Bound,
    /// The most its payload may hold, if chunk frames follow the request. No
    /// path ever crosses the wire (ADR-0074 §4).
    payload: Option<usize>,
    run: Run,
}

impl Verb {
    fn params(&self) -> impl Iterator<Item = &'static (&'static str, Kind)> {
        self.needs.iter().chain(self.takes)
    }

    fn kind_of(&self, name: &str) -> Option<Kind> {
        self.params().find(|(n, _)| *n == name).map(|(_, k)| *k)
    }
}

/// Every verb served. The ones that change refs (`commit`, `branch`,
/// `checkout`, `merge`, `resolve`, `discard`) work on the ONE workspace that
/// all connections share, exactly like concurrent CLI processes (the owner's
/// decision).
const VERBS: &[Verb] = &[
    Verb {
        name: "query",
        needs: &[("cypher", Kind::Text)],
        takes: &[
            ("parameters", Kind::Bindings),
            ("autodeclare", Kind::Flag),
            ("at", Kind::Text),
        ],
        apart: &[],
        bound: Bound::Execution,
        payload: None,
        run: run_query,
    },
    Verb {
        name: "status",
        needs: &[],
        takes: &[],
        apart: &[],
        bound: Bound::Lookup,
        payload: None,
        run: run_status,
    },
    Verb {
        name: "schema",
        needs: &[],
        takes: &[("at", Kind::Text)],
        apart: &[],
        bound: Bound::Lookup,
        payload: None,
        run: run_schema,
    },
    Verb {
        name: "schema-apply",
        needs: &[],
        takes: &[("dry_run", Kind::Flag)],
        apart: &[],
        bound: Bound::OncePayloadIsIn,
        payload: Some(SCHEMA_APPLY_MAX_BYTES),
        run: run_schema_apply,
    },
    Verb {
        name: "import",
        needs: &[("format", Kind::Text)],
        takes: &[
            ("label", Kind::Text),
            ("edge", Kind::Text),
            ("from", Kind::Text),
            ("to", Kind::Text),
            ("disc", Kind::Text),
            ("labels", Kind::Text),
            ("branch", Kind::Text),
            ("message", Kind::Text),
            ("author", Kind::Author),
            ("batch_size", Kind::Count),
            ("autodeclare", Kind::Flag),
        ],
        apart: &[
            ("label", &["edge", "from", "to", "disc"]),
            ("edge", &["labels"]),
        ],
        bound: Bound::OncePayloadIsIn,
        payload: Some(IMPORT_MAX_BYTES),
        run: run_import,
    },
    Verb {
        name: "commit",
        needs: &[("message", Kind::Text)],
        takes: &[
            ("trailer", Kind::Trailers),
            ("allow_empty", Kind::Flag),
            ("author", Kind::Author),
        ],
        apart: &[],
        bound: Bound::Execution,
        payload: None,
        run: run_commit,
    },
    Verb {
        name: "branch",
        needs: &[],
        takes: &[
            ("name", Kind::Text),
            ("refspec", Kind::Text),
            ("delete", Kind::Text),
        ],
        apart: &[("delete", &["name", "refspec"])],
        bound: Bound::Execution,
        payload: None,
        run: run_branch,
    },
    Verb {
        name: "checkout",
        needs: &[("branch", Kind::Text)],
        takes: &[],
        apart: &[],
        bound: Bound::Execution,
        payload: None,
        run: run_checkout,
    },
    Verb {
        name: "merge",
        needs: &[],
        takes: &[
            ("refspec", Kind::Text),
            ("message", Kind::Text),
            ("author", Kind::Author),
            ("abort", Kind::Flag),
        ],
        apart: &[("abort", &["refspec", "message", "author"])],
        bound: Bound::Execution,
        payload: None,
        run: run_merge,
    },
    Verb {
        name: "resolve",
        needs: &[],
        takes: &[("all_ours", Kind::Flag), ("all_theirs", Kind::Flag)],
        apart: &[("all_ours", &["all_theirs"])],
        bound: Bound::Execution,
        payload: None,
        run: run_resolve,
    },
    Verb {
        name: "discard",
        needs: &[],
        takes: &[],
        apart: &[],
        bound: Bound::Execution,
        payload: None,
        run: run_discard,
    },
    Verb {
        name: "export",
        needs: &[("format", Kind::Text)],
        takes: &[("label", Kind::Text), ("edge", Kind::Text)],
        apart: &[("label", &["edge"])],
        bound: Bound::Execution,
        payload: None,
        run: run_export,
    },
    Verb {
        name: "fsck",
        needs: &[],
        takes: &[],
        apart: &[],
        bound: Bound::Execution,
        payload: None,
        run: run_fsck,
    },
    Verb {
        name: "report",
        needs: &[("from", Kind::Text), ("to", Kind::Text)],
        takes: &[("json", Kind::Flag)],
        apart: &[],
        bound: Bound::Execution,
        payload: None,
        run: run_report,
    },
];

/// The parameters of one request, already held to its verb's table.
struct Params<'r> {
    verb: &'static Verb,
    given: Option<&'r serde_json::Map<String, Json>>,
    author: Option<Signature>,
}

impl<'r> Params<'r> {
    fn get(&self, name: &str, kind: Kind) -> Option<&'r Json> {
        debug_assert_eq!(self.verb.kind_of(name), Some(kind), "{name}");
        self.given?.get(name)
    }

    fn text(&self, name: &str) -> Option<&'r str> {
        self.get(name, Kind::Text)?.as_str()
    }

    /// One of the verb's `needs`, which every request that gets here has.
    fn needed(&self, name: &str) -> &'r str {
        self.text(name).unwrap_or_default()
    }

    fn flag(&self, name: &str) -> bool {
        self.get(name, Kind::Flag).and_then(Json::as_bool) == Some(true)
    }

    /// Whether the request asks for `name`. A flag that is false, or an author
    /// that is null, asks for nothing.
    fn asks_for(&self, name: &str) -> bool {
        self.given
            .and_then(|given| given.get(name))
            .is_some_and(|value| *value != json!(false) && !value.is_null())
    }
}

/// A request that will not run.
struct Refusal {
    kind: &'static str,
    message: String,
    /// The cap on the payload that follows the request all the same.
    payload: Option<usize>,
}

/// Hold a request to its verb's table. Nothing has run when this refuses.
fn read_request(request: &Json) -> std::result::Result<(&'static Verb, Params<'_>), Refusal> {
    let refuse = |message: String| Refusal {
        kind: "bad-request",
        message,
        payload: None,
    };
    let Some(request) = request.as_object() else {
        return Err(refuse(
            "a request must be a JSON object {id, verb, params}".into(),
        ));
    };
    let name = match request.get("verb") {
        Some(Json::String(name)) => name,
        _ => return Err(refuse("a request needs a verb (a string)".into())),
    };
    let Some(verb) = VERBS.iter().find(|verb| verb.name == name) else {
        let served: Vec<_> = VERBS.iter().map(|verb| verb.name).collect();
        return Err(Refusal {
            kind: "unknown-verb",
            message: format!(
                "verb {} is not served; this build serves {}",
                shown(name),
                served.join(", ")
            ),
            payload: None,
        });
    };
    let refuse = |message: String| Refusal {
        payload: verb.payload,
        ..refuse(message)
    };
    if let Some(key) = request
        .keys()
        .find(|key| !["id", "verb", "params"].contains(&key.as_str()))
    {
        return Err(refuse(format!(
            "a request has no field {}; it is {{id, verb, params}}",
            shown(key)
        )));
    }
    if !request.get("id").is_none_or(id_fits) {
        return Err(refuse(format!(
            "a request's id takes at most {MAX_ID_BYTES} bytes as JSON"
        )));
    }
    let given = match request.get("params") {
        None => None,
        Some(Json::Object(given)) => Some(given),
        Some(_) => return Err(refuse("params must be a JSON object".into())),
    };
    for (key, value) in given.into_iter().flatten() {
        let Some(kind) = verb.kind_of(key) else {
            let known: Vec<_> = verb.params().map(|(name, _)| *name).collect();
            let known = match known.as_slice() {
                [] => "no parameters".to_owned(),
                names => names.join(", "),
            };
            return Err(refuse(format!(
                "{name} has no parameter {}; it takes {known}",
                shown(key)
            )));
        };
        if !kind.admits(value) {
            return Err(refuse(format!("params.{key} must be {}", kind.described())));
        }
    }
    for (key, kind) in verb.needs {
        if given.is_none_or(|given| !given.contains_key(*key)) {
            let what = kind.described();
            return Err(refuse(format!("{name} needs params.{key} ({what})")));
        }
    }
    let author = match given.and_then(|given| given.get("author")) {
        None => None,
        Some(author) => request_author(author).map_err(|e| match e {
            AuthorError::Shape(message) => refuse(message),
            AuthorError::Invalid(message) => Refusal {
                kind: "invalid-author",
                ..refuse(message)
            },
        })?,
    };
    let params = Params {
        verb,
        given,
        author,
    };
    for (one, others) in verb.apart {
        if let Some(other) = others.iter().find(|other| params.asks_for(other))
            && params.asks_for(one)
        {
            return Err(refuse(format!(
                "params.{one} cannot be given with params.{other}"
            )));
        }
    }
    Ok((verb, params))
}

/// The most that a request's `id` may take as JSON. Every reply repeats it, so
/// a long one could push over the frame cap the reply to a write that has been
/// saved.
const MAX_ID_BYTES: usize = 1024;

fn id_fits(id: &Json) -> bool {
    id.to_string().len() <= MAX_ID_BYTES
}

/// A name the peer sent, quoted and cut short.
fn shown(name: &str) -> String {
    let start: String = name.chars().take(64).collect();
    let more = if start.len() < name.len() { "..." } else { "" };
    format!("{start:?}{more}")
}

fn run_query(
    stream: &mut dyn Transport,
    served: &Served,
    params: &Params,
    id: &Json,
) -> Result<()> {
    let repo = served.repo;
    let cypher = params.needed("cypher");
    // Writes are served (acetone-pz0k.2): `run_with` dispatches read vs
    // write. The single-writer lock is fail-fast (O_EXCL, never blocks),
    // so a concurrent write does NOT queue — one wins, the other returns
    // a typed `graph` (locked) error to retry, exactly as two concurrent
    // CLI processes would. The one still-deferred hazard is a SIGKILLed daemon
    // leaving a held lock; that is the pre-existing manual-recovery
    // situation the CLI already has, and its automatic recovery is
    // ADR-0074 §8's own later unit, not a prerequisite for serving
    // writes here.
    // `params.autodeclare` (default false) opts a write into relationship-type
    // coinage (ADR-0060), exactly as the CLI's `query --autodeclare` — so a
    // non-Rust client can coin over the socket. It only affects writes; a read
    // never coins.
    let autodeclare = params.flag("autodeclare");
    // `params.at` (acetone-ghpf): whole-query time travel — a read against
    // a past version via the library's query_at_with, exactly the CLI's
    // `query --at`.
    let at = params.text("at");
    // `params.parameters` (acetone-d5is.1): Cypher parameter binding, the
    // socket's counterpart of the CLI's `--param`, so a client never has to
    // interpolate untrusted text into the query. A JSON object `{name:
    // value}`; a value that cannot be bound is refused before the query runs.
    let bindings = match params.get("parameters", Kind::Bindings) {
        None => BTreeMap::new(),
        Some(v) => match json_params(v) {
            Ok(bindings) => bindings,
            Err(message) => return bad_request(stream, id, &message),
        },
    };
    let session = Session::new(repo).autodeclare(autodeclare);
    // A daemon materialises the whole result before streaming it, and a
    // long-lived process does not hand back the peak the way
    // process-per-command does; at `--max-concurrent` the worst case is
    // that peak SUMMED. So the daemon caps the rows a query returns well
    // below the library default (1,000,000), and what a query holds on the
    // way there (ADR-0074 §6, ADR-0104, ADR-0108).
    let limits = crate::query::cli_limits(served.timeout_secs)
        .with_max_result_rows(DAEMON_MAX_RESULT_ROWS)
        .with_max_memory_bytes(DAEMON_MAX_QUERY_MEMORY);
    // Daemon-only stale-writer-lock recovery (ADR-0074 §8): a write that hit
    // a lock left by a SIGKILLed writer would otherwise crash-loop the daemon
    // — break a dead-pid lock and retry once (the same helper the ref verbs
    // use). The CLI never does this.
    let outcome = match at {
        // A versioned read takes no lock, so no recovery wrap; a write
        // with `at` is refused inside the library (WriteAtVersion).
        Some(refspec) => session
            .query_at_with(cypher, refspec, &bindings, &limits)
            .map(Outcome::Read),
        None => with_lock_recovery(
            repo,
            |e: &QueryError| matches!(e, QueryError::Graph(GraphError::Locked { .. })),
            || {
                // What cannot be sent is refused before it is saved: an error
                // after that would tell the client to try again.
                session.run_checked(cypher, &bindings, &limits, &|result| {
                    for row in &result.rows {
                        encoded(&row_frame(id, &result.columns, row)?)
                            .map_err(|e| format!("{OVERSIZED_ROW}: {e}"))?;
                    }
                    Ok(())
                })
            },
        ),
    };
    match outcome {
        // Both outcomes stream rows the same way (a write may RETURN);
        // the terminal `ok` frame carries the write-summary counts for a
        // write and just the row count for a read.
        Ok(outcome) => {
            let is_write = outcome.is_write();
            let (Outcome::Read(result) | Outcome::Write(result)) = outcome;
            for row in &result.rows {
                // An over-cap RESULT frame must not leave the client on a
                // bare EOF (PR #259 review major 7): convert the framing
                // refusal into a typed terminal error so the contract's
                // "exactly one ok/error" holds. Only a read gets here with
                // one.
                let frame = match row_frame(id, &result.columns, row) {
                    Ok(frame) => frame,
                    Err(message) => {
                        return write_frame(
                            stream,
                            &json!({"id": id, "error": {
                                "kind": "result-too-large",
                                "message": message,
                            }}),
                        );
                    }
                };
                if let Err(e) = write_frame(stream, &frame) {
                    // Nothing can follow a row that the peer took only in part.
                    if e.is::<std::io::Error>() {
                        return Err(e);
                    }
                    return write_frame(
                        stream,
                        &json!({"id": id, "error": {
                            "kind": "result-too-large",
                            "message": format!("{OVERSIZED_ROW}: {e}"),
                        }}),
                    );
                }
            }
            for advisory in &result.advisories {
                write_frame(stream, &advisory_frame(id, advisory))?;
            }
            let mut ok = json!({"rows": result.rows.len()});
            if is_write {
                let s = &result.stats;
                ok["write"] = json!({
                    "nodes_created": s.nodes_created,
                    "relationships_created": s.relationships_created,
                    "properties_set": s.properties_set,
                    "properties_removed": s.properties_removed,
                    "labels_added": s.labels_added,
                    "labels_removed": s.labels_removed,
                    "nodes_deleted": s.nodes_deleted,
                    "relationships_deleted": s.relationships_deleted,
                });
            }
            write_frame(stream, &json!({"id": id, "ok": ok}))
        }
        // Typed error kinds mapped from the QueryError variant, with the
        // CLI's span-aware rendering (PR #259 review major 6) — the daemon
        // is the interface that succeeds `--json`, so a client must be
        // able to distinguish a syntax error from a resource refusal.
        Err(e) => {
            let kind = match &e {
                QueryError::Parse(_) => "parse",
                QueryError::Bind(_) => "bind",
                QueryError::Exec(ExecError::ResourceExceeded {
                    limit: ResourceLimit::ResultRows,
                    ..
                }) => "result-too-large",
                QueryError::Exec(_) => "exec",
                QueryError::Persist(_) => "persist",
                // Surface the writer-lock conflict as `locked` — the same
                // kind the ref verbs use — so a client tells a retriable
                // lock conflict from a permanent graph error consistently
                // across verbs (PR #270 review M-2).
                QueryError::Graph(GraphError::Locked { .. }) => "locked",
                QueryError::Graph(GraphError::AmbiguousRefspec { .. }) => "ambiguous-ref",
                QueryError::Graph(_) => "graph",
                QueryError::WriteAtVersion => "write-at-version",
                QueryError::Refused(_) => "result-too-large",
            };
            write_frame(
                stream,
                &json!({"id": id, "error": {
                    "kind": kind,
                    "message": e.render(cypher),
                }}),
            )
        }
    }
}

/// The most of one advisory that is sent. JSON can take six bytes for one, so
/// its frame always fits.
const MAX_ADVISORY_BYTES: usize = 1024 * 1024;

/// One advisory's frame, its text cut short if it is very long. Advisories go
/// out after a write is saved, and a note is no reason to refuse the write.
fn advisory_frame(id: &Json, text: &str) -> Json {
    if text.len() <= MAX_ADVISORY_BYTES {
        return json!({"id": id, "advisory": text});
    }
    let kept = &text[..text.floor_char_boundary(MAX_ADVISORY_BYTES)];
    json!({"id": id, "advisory": format!("{kept}… (cut short: {} bytes in all)", text.len())})
}

const OVERSIZED_ROW: &str = "a result row exceeds the wire frame cap";

/// One result row's frame. `Err` says why it has no JSON form.
fn row_frame(
    id: &Json,
    columns: &[String],
    row: &[QueryValue],
) -> std::result::Result<Json, String> {
    let values: Vec<Json> = row
        .iter()
        .map(crate::json::query_to_json)
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    Ok(json!({"id": id, "row": {"columns": columns, "values": values}}))
}

/// Map the `query` verb's `params.parameters` object to the parameter map
/// the session binds as `$name` (acetone-d5is.1). The mapping, as
/// protocol.md documents it: `null` → Null, a boolean → Bool, a string →
/// String (never parsed as a temporal), an array → List, an object → Map
/// (recursively), and a number → Int when it is written without a fraction
/// or exponent and fits i64, Float otherwise (so `1.0` is a Float).
///
/// One wrinkle: serde_json reads an integer literal too large for 64 bits
/// as an f64, so `10000000000000000000` and `1e19` arrive identically.
/// Rather than let an out-of-range integer silently become a Float, every
/// integral number at or beyond ±2^63 is refused, whichever way it was
/// written. For the same reason a negative zero (`-0` or `-0.0`) is refused. A name may carry the query's `$` sigil, as with `--param`;
/// binding a name twice that way is refused. Errors name the parameter.
fn json_params(v: &Json) -> std::result::Result<BTreeMap<String, QueryValue>, String> {
    let Some(object) = v.as_object() else {
        return Err("params.parameters must be a JSON object {name: value}".into());
    };
    let mut params = BTreeMap::new();
    for (raw, value) in object {
        let name = raw.strip_prefix('$').unwrap_or(raw);
        if name.is_empty() {
            return Err("params.parameters: a parameter name is empty".into());
        }
        let shown = crate::value::sanitise_identifier(name);
        let value =
            json_param_value(value).map_err(|e| format!("params.parameters.{shown}: {e}"))?;
        if params.insert(name.to_string(), value).is_some() {
            return Err(format!(
                "params.parameters.{shown}: bound twice (with and without the '$' sigil)"
            ));
        }
    }
    Ok(params)
}

/// One JSON value as a query value (see [`json_params`]). Recursion is
/// bounded by serde_json's own nesting limit on the frame it parsed.
fn json_param_value(v: &Json) -> std::result::Result<QueryValue, String> {
    Ok(match v {
        Json::Null => QueryValue::Null,
        Json::Bool(b) => QueryValue::Bool(*b),
        Json::String(s) => QueryValue::String(s.clone()),
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                QueryValue::Int(i)
            } else if n.is_u64() {
                return Err(format!("integer {n} is outside the 64-bit signed range"));
            } else {
                // `as_f64` is always Some for a non-integer Number.
                let f = n.as_f64().unwrap_or(f64::NAN);
                if !f.is_finite() {
                    return Err(format!("number {n} is not finite"));
                }
                // serde_json reads a bare `-0` as the float -0.0, so `-0`
                // and `-0.0` are indistinguishable here; `--param` binds the
                // first as Int 0 and the second as Float -0.0. Refuse rather
                // than guess, so neither spelling diverges from the CLI.
                if f == 0.0 && f.is_sign_negative() {
                    return Err(format!(
                        "number {n} is a negative zero, which JSON parsing cannot type \
                         (write 0 for an integer or 0.0 for a float); refused"
                    ));
                }
                if f.fract() == 0.0 && f.abs() >= 9_223_372_036_854_775_808.0 {
                    return Err(format!(
                        "number {n} is an integer outside the 64-bit signed range \
                         (or a float too large to tell from one); refused"
                    ));
                }
                QueryValue::Float(f)
            }
        }
        Json::Array(items) => QueryValue::List(
            items
                .iter()
                .map(json_param_value)
                .collect::<Result<_, _>>()?,
        ),
        Json::Object(entries) => QueryValue::Map(
            entries
                .iter()
                .map(|(k, v)| json_param_value(v).map(|v| (k.clone(), v)))
                .collect::<Result<_, _>>()?,
        ),
    })
}

/// Serve the `status` verb: a read-only snapshot of the workspace state, as
/// one terminal `ok` frame (acetone-pz0k.4). Read-only — takes no write lock.
/// The body is the same document `status --json` prints — both render from
/// [`StatusFacts`](crate::commands::StatusFacts), so CLI parity is structural (acetone-sye1).
fn run_status(
    stream: &mut dyn Transport,
    served: &Served,
    _params: &Params,
    id: &Json,
) -> Result<()> {
    let status = crate::commands::StatusFacts::gather(served.repo).map(|facts| facts.to_json());
    match status {
        Ok(ok) => write_frame(stream, &json!({"id": id, "ok": ok})),
        // A damaged/absent workspace is reported as a typed error, mirroring
        // how the `query` verb maps engine errors.
        Err(e) => write_frame(
            stream,
            &json!({"id": id, "error": {"kind": "graph", "message": e.to_string()}}),
        ),
    }
}

/// Chunk size for streamed outbound text (the `export` verb): well under
/// the 16 MiB frame cap, large enough that framing overhead is noise.
const EXPORT_CHUNK_BYTES: usize = 64 * 1024;

/// Stream `text` to the peer as `{"id", "chunk"}` frames, split on char
/// boundaries near [`EXPORT_CHUNK_BYTES`].
fn send_chunks(stream: &mut dyn Transport, id: &Json, text: &str) -> Result<()> {
    let mut rest = text;
    while !rest.is_empty() {
        let mut cut = rest.len().min(EXPORT_CHUNK_BYTES);
        while !rest.is_char_boundary(cut) {
            cut += 1;
        }
        let (head, tail) = rest.split_at(cut);
        write_frame(stream, &json!({"id": id, "chunk": head}))?;
        rest = tail;
    }
    Ok(())
}

/// Serve the `schema` verb (acetone-ezyj): the declared schema as the
/// same document `acetone schema --json` prints — the read half of the
/// read-modify-apply loop whose write half is `schema-apply`. Accepts
/// `params.at` for a past version's schema, the query verb's pattern.
fn run_schema(
    stream: &mut dyn Transport,
    served: &Served,
    params: &Params,
    id: &Json,
) -> Result<()> {
    let repo = served.repo;
    let at = params.text("at");
    let entries = (|| -> Result<_, GraphError> {
        let snapshot = match at {
            Some(refspec) => repo.snapshot(refspec)?,
            None => repo.workspace_snapshot()?,
        };
        snapshot.schema_entries()
    })();
    match entries {
        Ok(entries) => write_frame(
            stream,
            &json!({"id": id, "ok": crate::commands::schema_document(&entries)}),
        ),
        Err(e) => graph_error_frame(stream, id, &e),
    }
}

/// Serve the `export` verb (acetone-zavr.4): a read-only projection at CLI
/// parity, streamed as chunk frames — the outbound mirror of the inbound
/// payload verbs, with NO paths over the wire (ADR-0074 §4). With
/// `params.label` or `params.edge`, one table streams and the terminal `ok`
/// carries its row count. With neither, the whole graph streams — each
/// table announced by a `{"table": {name, kind, rows}}` frame before its
/// chunks (the socket equivalent of `--out <dir>`; the peer names its own
/// files) — and the terminal `ok` carries the table count. The same
/// `render_table` the CLI uses produces the text, so the surfaces cannot
/// drift. Tables are built before anything streams, so a refused export
/// (multi-endpoint edge table, reserved column collision) is a clean typed
/// error, never a truncated stream.
///
/// Memory bound (ADR-0074 §6, PR #277 review): unlike `query` — whose
/// result a peer can compose to be arbitrarily larger than the graph
/// (cross products), hence `DAEMON_MAX_RESULT_ROWS` — an export is at most
/// one full projection of the graph as committed on disk, which the peer
/// cannot inflate from the socket. The query permit bounds how many such
/// projections materialise at once, exactly as `--max-concurrent` CLI
/// export processes would; no extra row cap is imposed.
fn run_export(
    stream: &mut dyn Transport,
    served: &Served,
    params: &Params,
    id: &Json,
) -> Result<()> {
    use crate::export::{Format, TableKind, one_label, one_type, render_table, whole_graph};

    let repo = served.repo;
    let format = match Format::parse(params.needed("format")) {
        Ok(format) => format,
        Err(e) => return bad_request(stream, id, &e.to_string()),
    };
    let label = params.text("label");
    let edge = params.text("edge");

    // Build every table first (announcement, text); stream only on success.
    let built = (|| -> anyhow::Result<(Vec<(Json, String)>, Json)> {
        let snapshot = repo.workspace_snapshot()?;
        match (label, edge) {
            (Some(label), None) => {
                let nodes = one_label(&snapshot, label)?;
                let mut ok = json!({"rows": nodes.table.rows.len()});
                if let Some(column) = &nodes.labels {
                    ok["labels"] = json!(column);
                }
                Ok((vec![(Json::Null, render_table(&nodes.table, format))], ok))
            }
            (None, Some(rtype)) => {
                let table = one_type(&snapshot, rtype)?.table;
                let ok = json!({"rows": table.rows.len()});
                Ok((vec![(Json::Null, render_table(&table, format))], ok))
            }
            (None, None) => {
                // The CLI's own plan, refusals included (PR #277 review): a
                // peer that writes a file for each table must not be given
                // names that the CLI would not write.
                let tables: Vec<_> = whole_graph(&snapshot, format)?
                    .tables
                    .iter()
                    .map(|t| {
                        let kind = match t.kind {
                            TableKind::Nodes => "nodes",
                            TableKind::Edges => "edges",
                        };
                        // `from`, `to`, `disc` and `labels`, as in the CLI's
                        // manifest: what `import` has to be told.
                        let mut announce = t
                            .mapping
                            .as_ref()
                            .map(crate::manifest::describe)
                            .unwrap_or_default();
                        announce.remove("label");
                        announce.remove("type");
                        announce.insert("name".to_owned(), json!(t.name));
                        announce.insert("kind".to_owned(), json!(kind));
                        announce.insert("rows".to_owned(), json!(t.table.rows.len()));
                        (Json::Object(announce), render_table(&t.table, format))
                    })
                    .collect();
                let ok = json!({"tables": tables.len()});
                Ok((tables, ok))
            }
            // The table refuses the two together.
            (Some(_), Some(_)) => unreachable!("label with edge is refused"),
        }
    })();

    match built {
        Ok((tables, ok)) => {
            for (announce, text) in &tables {
                if !announce.is_null() {
                    write_frame(stream, &json!({"id": id, "table": announce}))?;
                }
                send_chunks(stream, id, text)?;
            }
            write_frame(stream, &json!({"id": id, "ok": ok}))
        }
        // A refused or failed export (multi-endpoint edge table, damaged
        // workspace) is a typed error, mirroring the CLI's refusal.
        Err(e) => write_frame(
            stream,
            &json!({"id": id, "error": {"kind": "export", "message": format!("{e:#}")}}),
        ),
    }
}

/// Serve the `fsck` verb (acetone-zavr.4): findings stream as
/// `{"id", "finding"}` frames — raw strings; JSON escaping carries any
/// control bytes, and sanitising for a terminal is the *displaying* side's
/// job, exactly as the CLI sanitises at its own boundary — then a terminal
/// `ok` with `{clean, errors, advisories}`. Integrity errors are DATA to
/// the peer (the CLI's nonzero exit is its own presentation choice). Opens
/// the store directly (not the connection's `Repository`) so a damaged
/// workspace manifest — precisely when fsck is needed — can still be
/// checked, mirroring the CLI (acetone-zhp).
fn run_fsck(
    stream: &mut dyn Transport,
    served: &Served,
    _params: &Params,
    id: &Json,
) -> Result<()> {
    let target = served.target;
    match acetone_core::graph::fsck::check_path_graph(&target.repo_path, target.graph.as_deref()) {
        Ok(report) => {
            for finding in &report.findings {
                write_frame(stream, &json!({"id": id, "finding": finding.to_string()}))?;
            }
            write_frame(stream, &json!({"id": id, "ok": documents::fsck(&report)}))
        }
        Err(e) => write_frame(
            stream,
            &json!({"id": id, "error": {"kind": "graph", "message": e.to_string()}}),
        ),
    }
}

/// Serve the `report` verb (acetone-zavr.7): the change report between
/// `params.from` and `params.to`, streamed as chunk frames — the JSON
/// document (`params.json: true`, byte-identical to the CLI's `--json`
/// output) or its markdown rendering (the default). Both come from the one
/// builder the CLI uses, so the surfaces cannot drift; the
/// markdown holds everything from the graph in code spans (ADR-0091). The
/// terminal `ok` carries the summary counts.
fn run_report(
    stream: &mut dyn Transport,
    served: &Served,
    params: &Params,
    id: &Json,
) -> Result<()> {
    let repo = served.repo;
    let (from, to) = (params.needed("from"), params.needed("to"));
    let as_json = params.flag("json");
    match crate::report::build(repo, from, to) {
        Ok(doc) => {
            let text = if as_json {
                // The trailing newline the CLI's outln! appends: the chunk
                // stream is byte-identical to `acetone report --json`
                // stdout (PR #280 review N-1).
                format!("{}\n", crate::report::rendered_json(&doc))
            } else {
                crate::report::render_markdown(&doc)
            };
            send_chunks(stream, id, &text)?;
            let nodes = doc["nodes"].as_array().map_or(0, Vec::len);
            let edges = doc["edges"].as_array().map_or(0, Vec::len);
            let conflicts = doc["conflicts"]["items"].as_array().map_or(0, Vec::len);
            write_frame(
                stream,
                &json!({"id": id, "ok": {
                    "nodes": nodes,
                    "edges": edges,
                    "conflicts": conflicts,
                }}),
            )
        }
        Err(e) => {
            let kind = match e.downcast_ref::<GraphError>() {
                Some(GraphError::AmbiguousRefspec { .. }) => "ambiguous-ref",
                _ => "report",
            };
            write_frame(
                stream,
                &json!({"id": id, "error": {"kind": kind, "message": format!("{e:#}")}}),
            )
        }
    }
}

/// Total-size cap on a streamed schema-apply payload: schema documents are
/// small, so a generous 16 MiB is far above any real document while bounding
/// the memory a peer can make the daemon accumulate (ADR-0074 §6). `import`
/// streams to its own bound in a later unit. Overridable via
/// `ACETONE_SERVE_PAYLOAD_MAX_BYTES` so a test can exercise the cap without a
/// 16 MiB payload (the production default otherwise stands).
const SCHEMA_APPLY_MAX_BYTES: usize = crate::commands::SCHEMA_DOCUMENT_MAX_BYTES;

/// Total-size cap on a streamed `import` source. Imports can be large, so
/// this is generous (1 GiB) — the honest ceiling is the daemon's own disk,
/// and the import path streams record-by-record so daemon *memory* stays
/// bounded regardless (acetone-7qw.3). Bounds a peer's disk use.
const IMPORT_MAX_BYTES: usize = 1024 * 1024 * 1024;

/// The effective payload cap: `default` unless overridden by
/// `ACETONE_SERVE_PAYLOAD_MAX_BYTES` (so a test can trip the cap without a
/// large payload; the production default otherwise stands).
fn payload_cap(default: usize) -> usize {
    std::env::var("ACETONE_SERVE_PAYLOAD_MAX_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

/// Read a streamed text payload into a `String` (for schema-apply, which
/// parses it in memory). Bounded by `cap`; see [`read_payload_to_writer`]
/// for the framing/violation contract.
fn read_payload(
    stream: &mut dyn Transport,
    id: &Json,
    cap: usize,
    bounds: &Bounds,
) -> Result<String> {
    let mut buf: Vec<u8> = Vec::new();
    read_payload_to_writer(stream, id, cap, bounds, &mut buf)?;
    // The chunks are JSON string values, hence already valid UTF-8; the
    // conversion cannot realistically fail, but check rather than assume.
    String::from_utf8(buf).context("streamed payload was not valid UTF-8")
}

/// Read a streamed payload — `{"chunk": "<utf-8 text>"}` frames until a
/// `{"chunk_end": true}` frame (ADR-0074 §4 — the peer streams the bytes; NO
/// path ever crosses the wire) — writing each chunk to `sink` as it arrives,
/// so a large import stays O(1) in daemon memory. The cumulative size is
/// capped at `cap`, and the frames that carry it at sixteen times that and
/// 1 MiB. On a protocol violation (over the cap, a frame that is neither
/// `chunk` nor `chunk_end`, or EOF before `chunk_end`) it sends a typed error
/// frame and returns `Err`, which closes the connection: the chunk stream is
/// then desynced and must not be read as the next request.
fn read_payload_to_writer(
    stream: &mut dyn Transport,
    id: &Json,
    cap: usize,
    bounds: &Bounds,
    sink: &mut impl Write,
) -> Result<()> {
    let wire_cap = cap.saturating_mul(16).saturating_add(1024 * 1024);
    let mut total: usize = 0;
    let mut wire: usize = 0;
    stream.start_message();
    loop {
        let Some(frame) = read_frame(stream, bounds)? else {
            let _ = write_frame(
                stream,
                &json!({"id": id, "error": {
                    "kind": "bad-request",
                    "message": "connection closed before chunk_end",
                }}),
            );
            bail!("payload stream closed before chunk_end");
        };
        wire = wire.saturating_add(frame.bytes);
        let frame = &frame.json;
        let (chunk, end) = (frame.get("chunk"), frame.get("chunk_end"));
        if chunk.is_none() && end.and_then(Json::as_bool) == Some(true) {
            stream.start_message(); // the reply
            return Ok(());
        }
        // A frame with both would lose its text if it were taken as the end.
        match chunk.filter(|_| end.is_none()).and_then(Json::as_str) {
            Some(chunk) => {
                total = total.saturating_add(chunk.len());
                if total > cap || wire > wire_cap {
                    let message = if total > cap {
                        format!("streamed payload exceeds the {cap}-byte cap")
                    } else {
                        "the frames of this payload are far larger than what they carry; \
                         send larger chunks"
                            .to_owned()
                    };
                    let _ = write_frame(
                        stream,
                        &json!({"id": id, "error": {
                            "kind": "payload-too-large",
                            "message": message,
                        }}),
                    );
                    bail!("streamed payload exceeded the cap");
                }
                sink.write_all(chunk.as_bytes())
                    .context("writing the streamed payload")?;
            }
            None => {
                let _ = write_frame(
                    stream,
                    &json!({"id": id, "error": {
                        "kind": "bad-request",
                        "message": "expected a chunk or chunk_end frame",
                    }}),
                );
                bail!("unexpected frame in payload stream");
            }
        }
    }
}

/// A place among the payloads received at one time. If there is none in time
/// the client is told, and the error closes the connection, since the chunks
/// it sends next are not requests.
fn payload_place<'b>(
    stream: &mut dyn Transport,
    id: &Json,
    bounds: &'b Bounds,
) -> Result<Permit<'b>> {
    if let Some(place) = bounds.payloads.acquire_within(1, bounds.patience) {
        return Ok(place);
    }
    write_frame(
        stream,
        &json!({"id": id, "error": {
            "kind": "busy",
            "message": "the daemon is receiving as many payloads as it can; retry",
        }}),
    )?;
    bail!("no place for another payload");
}

/// Serve the `schema-apply` verb: apply a schema document streamed as chunk
/// frames (acetone-pz0k.3). Plan lines stream as advisories; the terminal
/// `ok` reports what was applied. A malformed document is a typed
/// `schema-apply` error, leaving the connection open (the payload was fully
/// read); a payload-protocol violation closes the connection (`read_payload`).
fn run_schema_apply(
    stream: &mut dyn Transport,
    served: &Served,
    params: &Params,
    id: &Json,
) -> Result<()> {
    let Served { repo, bounds, .. } = *served;
    let dry_run = params.flag("dry_run");
    let _place = payload_place(stream, id, bounds)?;
    let cap = payload_cap(SCHEMA_APPLY_MAX_BYTES);
    let text = read_payload(stream, id, cap, bounds)?;
    // Only now, so that a client still sending holds no other request up.
    let _permit = bounds.execution.acquire();
    let mut plan = Vec::new();
    // Stale-lock recovery on the payload write path too (acetone-pz0k.7):
    // a lock failure precedes any write, and a retry re-runs the whole
    // apply over the already-received document. The plan is cleared on
    // retry so advisory lines are not doubled.
    let outcome = with_lock_recovery(repo, is_anyhow_locked, || {
        plan.clear();
        crate::commands::schema_apply_core(repo, &text, dry_run, |line| plan.push(line))
    });
    for line in plan {
        write_frame(stream, &advisory_frame(id, &line))?;
    }
    match outcome {
        Ok(o) => {
            let ok = match o {
                crate::commands::SchemaApplyOutcome::DryRun => {
                    json!({"dry_run": true, "applied": 0})
                }
                crate::commands::SchemaApplyOutcome::NothingToApply => json!({"applied": 0}),
                crate::commands::SchemaApplyOutcome::Applied(n) => json!({"applied": n}),
            };
            write_frame(stream, &json!({"id": id, "ok": ok}))
        }
        Err(e) => write_frame(
            stream,
            &json!({"id": id, "error": {"kind": "schema-apply", "message": e.to_string()}}),
        ),
    }
}

/// Where streamed imports wait on disk, inside the git directory: on the
/// repository's own disk, and where no other user can put anything first.
const STAGED_PAYLOADS_DIR: &str = "acetone-daemon-payloads";

/// Remove what a daemon that crashed left staged. Only for the holder of the
/// `DaemonLock`: no other daemon has payloads here.
fn clear_staged_payloads(git_dir: &Path) {
    let _ = std::fs::remove_dir_all(git_dir.join(STAGED_PAYLOADS_DIR));
}

/// A streamed import's source file, removed on drop, however `run_import`
/// returns.
struct StagedPayload(PathBuf);

impl StagedPayload {
    /// A new file that only this user can read, in a directory only this user
    /// can enter (acetone-pz0k.4).
    fn create(git_dir: &Path) -> Result<(Self, std::fs::File)> {
        use std::sync::atomic::AtomicU64;
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = git_dir.join(STAGED_PAYLOADS_DIR);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("creating the payload dir {}", dir.display()))?;
        let path = dir.join(COUNTER.fetch_add(1, Ordering::Relaxed).to_string());
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("creating the payload file {}", path.display()))?;
        Ok((StagedPayload(path), file))
    }
}

impl Drop for StagedPayload {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Serve the `import` verb: stream the source bytes into a daemon-private
/// staging file, then run the ordinary import path against it (acetone-pz0k.4).
/// The peer never names a path (ADR-0074 §4) — the staging file is the
/// daemon's own, removed when this returns. `params` mirror `acetone import`
/// minus the source: `format` (required), the node/edge mapping, `branch`,
/// `message`, `author` (`{name, email}`; absent = neutral), `batch_size`.
fn run_import(
    stream: &mut dyn Transport,
    served: &Served,
    params: &Params,
    id: &Json,
) -> Result<()> {
    let Served { repo, bounds, .. } = *served;
    let format = params.needed("format");
    let batch_size = params
        .get("batch_size", Kind::Count)
        .and_then(Json::as_u64)
        .map(|n| n as usize);

    // Stage the streamed source to a private file (removed on return).
    let _place = payload_place(stream, id, bounds)?;
    let (staged, mut file) = StagedPayload::create(repo.store().git_dir())?;
    // A protocol violation here closes the connection (`?`); the staged file
    // is still removed on the way out.
    let cap = payload_cap(IMPORT_MAX_BYTES);
    read_payload_to_writer(stream, id, cap, bounds, &mut file)?;
    drop(file);
    // Only now, so that a client still sending holds no other request up.
    let _permit = bounds.execution.acquire();

    // Stale-lock recovery on the streamed import too (acetone-pz0k.7): a
    // lock failure precedes any write, and the staged file persists, so a
    // retry re-reads the same bytes.
    let outcome = with_lock_recovery(repo, is_anyhow_locked, || {
        crate::import::import_core(
            repo,
            format,
            &staged.0,
            "(streamed over the acetone daemon socket)",
            params.text("label"),
            params.text("edge"),
            params.text("from"),
            params.text("to"),
            params.text("disc"),
            params.text("labels"),
            params.text("branch"),
            params.text("message"),
            params.author.clone(),
            batch_size,
            params.flag("autodeclare"),
        )
    });
    drop(staged);
    match outcome {
        Ok(acetone_core::graph::import::ImportOutcome::NoChange { repeated }) => write_frame(
            stream,
            &json!({"id": id, "ok": {"imported": false, "repeated": repeated}}),
        ),
        Ok(acetone_core::graph::import::ImportOutcome::Committed {
            commit,
            nodes,
            edges,
            repeated,
            minted,
            autodeclared,
        }) => write_frame(
            stream,
            &json!({"id": id, "ok": {
                "imported": true, "nodes": nodes, "edges": edges, "repeated": repeated,
                "minted": minted, "autodeclared": autodeclared, "commit": commit.to_hex(),
            }}),
        ),
        // `{e:#}` renders anyhow's whole cause chain, not just the outer
        // `.context("importing")` — so a peer can tell a retriable lock
        // conflict ("...locked by another writer") from a permanent data
        // error, rather than the bare "importing" (PR #268 review M1).
        // Concurrent imports race the shared workspace exactly as two
        // concurrent `acetone import` processes do (a dirty-workspace
        // refusal, not corruption); a client retries.
        Err(e) => write_frame(
            stream,
            &json!({"id": id, "error": {"kind": "import", "message": format!("{e:#}")}}),
        ),
    }
}

// --- ref-advancing verbs (acetone-pz0k.5) -----------------------------------
//
// These operate on the ONE shared per-worktree workspace (the owner's decision):
// a connection is a view onto it, like concurrent CLI processes. They are
// thin wrappers over the same `Repository` methods the CLI uses.

/// A typed `bad-request` frame for a malformed verb request.
fn bad_request(stream: &mut dyn Transport, id: &Json, message: &str) -> Result<()> {
    write_frame(
        stream,
        &json!({"id": id, "error": {"kind": "bad-request", "message": message}}),
    )
}

/// Why a request's `params.author` was refused: the wrong JSON shape (a
/// `bad-request`) or an identity git cannot store (`invalid-author`).
enum AuthorError {
    Shape(String),
    Invalid(String),
}

const AUTHOR_SHAPE: &str = "an object of exactly {\"name\": string, \"email\": string}";

/// Read `params.author` (acetone-gid): absent or `null` is `None`, which the
/// library stamps as its neutral signature. The daemon NEVER falls back to
/// an ambient identity (its environment or any git config): it serves many
/// clients, and its launcher's identity must not be stamped on their commits
/// (ADR-0079). A present author must be exactly `{"name": str, "email": str}`
/// (any other key is a `bad-request`, so a misspelt field is never silently
/// dropped) and pass the store's own identity rule ([`Signature::validate`]).
fn request_author(author: &Json) -> std::result::Result<Option<Signature>, AuthorError> {
    let shape = || AuthorError::Shape(format!("params.author must be {AUTHOR_SHAPE}"));
    let author = match author {
        Json::Null => return Ok(None),
        Json::Object(map) => map,
        _ => return Err(shape()),
    };
    if author.keys().any(|k| k != "name" && k != "email") {
        return Err(shape());
    }
    let field = |k: &str| author.get(k).and_then(Json::as_str).map(str::to_owned);
    let (Some(name), Some(email)) = (field("name"), field("email")) else {
        return Err(shape());
    };
    let sig = Signature { name, email };
    sig.validate()
        .map_err(|e| AuthorError::Invalid(e.to_string()))?;
    Ok(Some(sig))
}

/// A typed error frame for a `GraphError`, mapping the common variants to
/// distinct kinds so a machine client can tell a retriable lock conflict from
/// a permanent one; the message carries the detail.
fn graph_error_frame(stream: &mut dyn Transport, id: &Json, e: &GraphError) -> Result<()> {
    let kind = graph_error_kind(e);
    write_frame(
        stream,
        &json!({"id": id, "error": {"kind": kind, "message": e.to_string()}}),
    )
}

/// Serve `commit`: commit the shared workspace. `params.message` (required),
/// `params.trailer` (optional `["k=v", ...]`), `params.allow_empty`,
/// `params.author` (optional `{name, email}`; absent = neutral).
fn run_commit(
    stream: &mut dyn Transport,
    served: &Served,
    params: &Params,
    id: &Json,
) -> Result<()> {
    let repo = served.repo;
    let message = params.needed("message");
    let allow_empty = params.flag("allow_empty");
    let mut trailers: Vec<(String, String)> = Vec::new();
    let given = params.get("trailer", Kind::Trailers);
    for raw in given.and_then(Json::as_array).into_iter().flatten() {
        match crate::value::parse_kv(raw.as_str().unwrap_or_default(), "params.trailer") {
            Ok((k, v)) => trailers.push((k.to_owned(), v.to_owned())),
            Err(e) => return bad_request(stream, id, &e.to_string()),
        }
    }
    // Take the lock through the stale-lock-recovery wrapper (ADR-0074 §8), so
    // a dead writer's lock doesn't wedge `commit` (PR #270 review MAJOR-1).
    let committed = with_lock_recovery(repo, is_graph_locked, || {
        let txn = repo.begin_write()?;
        if allow_empty {
            txn.commit_allow_empty(message, &trailers, params.author.clone())
        } else {
            txn.commit(message, &trailers, params.author.clone())
        }
    });
    match committed {
        Ok(commit) => write_frame(stream, &json!({"id": id, "ok": documents::commit(&commit)})),
        Err(e) => graph_error_frame(stream, id, &e),
    }
}

/// Serve `branch`: list (no params), create (`params.name`, optional
/// `params.refspec`), or delete (`params.delete`).
fn run_branch(
    stream: &mut dyn Transport,
    served: &Served,
    params: &Params,
    id: &Json,
) -> Result<()> {
    let repo = served.repo;
    if let Some(name) = params.text("delete") {
        return match repo.delete_branch(name) {
            Ok(was) => write_frame(
                stream,
                &json!({"id": id, "ok": {"deleted": name, "was": was.to_hex()}}),
            ),
            Err(e) => graph_error_frame(stream, id, &e),
        };
    }
    if let Some(name) = params.text("name") {
        return match repo.create_branch(name, params.text("refspec")) {
            Ok(at) => write_frame(
                stream,
                &json!({"id": id, "ok": {"created": name, "at": at.to_hex()}}),
            ),
            Err(e) => graph_error_frame(stream, id, &e),
        };
    }
    if params.text("refspec").is_some() {
        return bad_request(stream, id, "params.refspec needs params.name with it");
    }
    match repo.branches() {
        Ok(branches) => {
            let list: Vec<Json> = branches
                .into_iter()
                .map(|(name, head)| json!({"name": name, "head": head.to_hex()}))
                .collect();
            write_frame(stream, &json!({"id": id, "ok": {"branches": list}}))
        }
        Err(e) => graph_error_frame(stream, id, &e),
    }
}

/// Serve `checkout`: switch the shared current-branch pointer. `params.branch`.
fn run_checkout(
    stream: &mut dyn Transport,
    served: &Served,
    params: &Params,
    id: &Json,
) -> Result<()> {
    let repo = served.repo;
    let branch = params.needed("branch");
    match with_lock_recovery(repo, is_graph_locked, || repo.checkout_branch(branch)) {
        Ok(()) => write_frame(
            stream,
            &json!({"id": id, "ok": documents::checkout(branch)}),
        ),
        Err(e) => graph_error_frame(stream, id, &e),
    }
}

/// Serve `merge`: merge `params.refspec` into the current branch (optional
/// `params.message`, `params.author` for a clean-merge commit), or abort a
/// merge in progress (`params.abort`). Conflicts come back as DATA in the
/// terminal frame, mid-merge on the shared workspace — a client resolves via `resolve`/write queries then `commit`.
fn run_merge(
    stream: &mut dyn Transport,
    served: &Served,
    params: &Params,
    id: &Json,
) -> Result<()> {
    let repo = served.repo;
    if params.flag("abort") {
        return match with_lock_recovery(repo, is_graph_locked, || repo.abort_merge()) {
            Ok(()) => write_frame(stream, &json!({"id": id, "ok": documents::merge_aborted()})),
            Err(e) => graph_error_frame(stream, id, &e),
        };
    }
    let Some(refspec) = params.text("refspec") else {
        return bad_request(stream, id, "merge needs params.refspec (or params.abort)");
    };
    let message = params.text("message").unwrap_or("merge");
    match with_lock_recovery(repo, is_graph_locked, || {
        repo.merge_with_author(refspec, message, params.author.clone())
    }) {
        Ok(outcome) => {
            // The list of conflicts may be over the frame cap.
            let reply = documents::merge(repo, &outcome).and_then(|ok| {
                let reply = json!({"id": id, "ok": ok});
                encoded(&reply).context("the list of conflicts")?;
                Ok(reply)
            });
            match reply {
                Ok(reply) => write_frame(stream, &reply),
                // The merge has already entered merge-in-progress, so this
                // error does not mean the merge failed: protocol.md tells the
                // client to read `status` and list the conflicts another way
                // (acetone-d5is.7).
                Err(e) => write_frame(
                    stream,
                    &json!({"id": id, "error": {"kind": "report", "message": format!("{e:#}")}}),
                ),
            }
        }
        Err(e) => graph_error_frame(stream, id, &e),
    }
}

/// Serve `discard`: reset the shared workspace to the checked-out commit,
/// throwing away every connection's staged changes. `ok.discarded` says
/// whether anything was staged. Refused mid-merge (`merge-in-progress`):
/// `merge` with `params.abort` is that state's way out.
fn run_discard(
    stream: &mut dyn Transport,
    served: &Served,
    _params: &Params,
    id: &Json,
) -> Result<()> {
    match with_lock_recovery(served.repo, is_graph_locked, || {
        served.repo.discard_workspace()
    }) {
        Ok(discarded) => write_frame(
            stream,
            &json!({"id": id, "ok": documents::discard(discarded)}),
        ),
        Err(e) => graph_error_frame(stream, id, &e),
    }
}

/// Serve `resolve`: resolve every remaining merge conflict to one side —
/// `params.all_ours` or `params.all_theirs`.
fn run_resolve(
    stream: &mut dyn Transport,
    served: &Served,
    params: &Params,
    id: &Json,
) -> Result<()> {
    let repo = served.repo;
    let (ours, theirs) = (params.flag("all_ours"), params.flag("all_theirs"));
    let side = match (ours, theirs) {
        (true, false) => acetone_core::graph::repo::ResolveSide::Ours,
        (false, true) => acetone_core::graph::repo::ResolveSide::Theirs,
        _ => {
            return bad_request(
                stream,
                id,
                "resolve needs exactly one of params.all_ours or params.all_theirs",
            );
        }
    };
    match with_lock_recovery(repo, is_graph_locked, || repo.resolve_all(side)) {
        Ok(n) => write_frame(stream, &json!({"id": id, "ok": documents::resolve(n)})),
        Err(e) => graph_error_frame(stream, id, &e),
    }
}

// --- framing (ADR-0074 §2) --------------------------------------------------

/// A frame's text, which is within the cap, and its length.
fn encoded(value: &Json) -> Result<(u32, Vec<u8>)> {
    let bytes = serde_json::to_vec(value)?;
    let len = u32::try_from(bytes.len())
        .ok()
        .filter(|l| *l <= MAX_FRAME_BYTES);
    let Some(len) = len else {
        bail!("refusing to send a frame over the {MAX_FRAME_BYTES}-byte cap");
    };
    Ok((len, bytes))
}

fn write_frame(stream: &mut dyn Transport, value: &Json) -> Result<()> {
    let (len, bytes) = encoded(value)?;
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(&bytes)?;
    // Frames must reach the peer as they complete: Rust's Stdout is
    // line-buffered (LineWriter) and compact JSON frames contain no
    // newlines, so on the stdio transport an unflushed frame would sit in
    // the buffer forever. Flush per frame — a no-op on a unix socket.
    stream.flush()?;
    Ok(())
}

/// A frame as it arrived, with its share of the frame budget.
struct Frame<'b> {
    json: Json,
    /// Its size as sent.
    bytes: usize,
    _share: [Option<Permit<'b>>; 2],
}

/// About how much memory `text` needs as a [`Json`] value, from its marks
/// outside strings. Objects weigh most, by far more than their text: one with
/// a single field takes a whole tree node. The weights are above what was
/// measured for 16 MiB of each of eleven shapes; the worst, `{"":0}` over and
/// over, took 1.5 GB.
fn parsed_bytes(text: &[u8]) -> usize {
    let mut bytes = text.len();
    let (mut in_string, mut escaped) = (false, false);
    for &b in text {
        if in_string {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            bytes += match b {
                b'"' => {
                    in_string = true;
                    16
                }
                b'{' => 768,
                b'[' => 160,
                b',' => 128,
                _ => 0,
            };
        }
    }
    bytes
}

/// Tell the peer that its frame cannot be read, and so that the connection
/// ends: what follows may be more of the same. No `id` is known.
fn unreadable(stream: &mut dyn Transport, why: String) -> anyhow::Error {
    let _ = write_frame(
        stream,
        &json!({"error": {"kind": "bad-request", "message": why}}),
    );
    anyhow::anyhow!(why)
}

/// `Ok(None)` is a clean EOF between frames.
fn read_frame<'b>(stream: &mut dyn Transport, bounds: &'b Bounds) -> Result<Option<Frame<'b>>> {
    let mut len_bytes = [0u8; 4];
    match stream.read_exact(&mut len_bytes) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len_bytes);
    if len > MAX_FRAME_BYTES {
        // Refused BEFORE allocating or parsing (ADR-0074 §2): a 4-byte
        // header cannot commit up to 16 MiB (review major 4).
        let why = format!("a frame of {len} bytes is over the {MAX_FRAME_BYTES}-byte cap");
        return Err(unreadable(stream, why));
    }
    let bytes = len as usize;
    let text_share = if bytes <= SMALL_FRAME_BYTES {
        None
    } else {
        Some(frame_share(stream, &bounds.frames, bounds, bytes)?)
    };
    let mut buf = vec![0u8; bytes];
    // A read timeout fires as WouldBlock/TimedOut: a truncated or
    // slow-loris body ends the connection rather than parking the thread
    // (review majors 2/4).
    stream.read_exact(&mut buf)?;
    let parsed = parsed_bytes(&buf);
    let parsed_share = if parsed <= SMALL_PARSED_BYTES {
        None
    } else {
        // The largest of all may need more than there is: it goes alone.
        let most = parsed.min(PARSED_BUDGET_BYTES);
        Some(frame_share(stream, &bounds.parsed, bounds, most)?)
    };
    let json = match serde_json::from_slice(&buf) {
        Ok(json) => json,
        Err(e) => return Err(unreadable(stream, format!("a frame is not JSON: {e}"))),
    };
    Ok(Some(Frame {
        json,
        bytes,
        _share: [text_share, parsed_share],
    }))
}

/// A share of one of the frame budgets. If there is none in time the client is
/// told, and the error closes the connection.
fn frame_share<'b>(
    stream: &mut dyn Transport,
    budget: &'b Semaphore,
    bounds: &Bounds,
    bytes: usize,
) -> Result<Permit<'b>> {
    if let Some(share) = budget.acquire_within(bytes, bounds.patience) {
        return Ok(share);
    }
    write_frame(
        stream,
        &json!({"error": {
            "kind": "busy",
            "message": "the daemon is holding as many large frames as it can; retry",
        }}),
    )?;
    bail!("no room for a frame that needs {bytes} bytes");
}

// --- a minimal counting semaphore over std ----------------------------------
//
// Poison-robust: the guarded state is one integer, so a panic while it is
// held cannot leave it inconsistent; recover the guard rather than
// `.expect()`-ing, which under an unwinding `Drop` would double-panic to an
// abort (PR #259 review minor).

fn lock_count(m: &std::sync::Mutex<usize>) -> std::sync::MutexGuard<'_, usize> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Semaphore {
    count: std::sync::Mutex<usize>,
    cv: std::sync::Condvar,
}

impl Semaphore {
    fn new(permits: usize) -> Self {
        Semaphore {
            count: std::sync::Mutex::new(permits.max(1)),
            cv: std::sync::Condvar::new(),
        }
    }

    /// Block for a permit borrowed for the caller's scope, within one
    /// connection.
    fn acquire(&self) -> Permit<'_> {
        let mut count = lock_count(&self.count);
        while *count == 0 {
            count = self.cv.wait(count).unwrap_or_else(|e| e.into_inner());
        }
        *count -= 1;
        Permit(self, 1)
    }

    /// Block for `n` permits at once, for at most `limit`. `n` must not be
    /// more than there are in all.
    fn acquire_within(&self, n: usize, limit: std::time::Duration) -> Option<Permit<'_>> {
        let (mut count, waited) = self
            .cv
            .wait_timeout_while(lock_count(&self.count), limit, |count| *count < n)
            .unwrap_or_else(|e| e.into_inner());
        if waited.timed_out() && *count < n {
            return None;
        }
        *count -= n;
        Some(Permit(self, n))
    }

    /// Currently-free permits — the drain uses this to see when every
    /// connection handler has ended (acetone-zavr.5).
    fn available(&self) -> usize {
        *lock_count(&self.count)
    }

    /// Non-blocking, `'static`-owned permit (the connection semaphore,
    /// moved into a handler thread). `None` at the cap.
    fn try_acquire(self: &Arc<Self>) -> Option<OwnedPermit> {
        let mut count = lock_count(&self.count);
        if *count == 0 {
            return None;
        }
        *count -= 1;
        Some(OwnedPermit(Arc::clone(self)))
    }

    fn release(&self, n: usize) {
        *lock_count(&self.count) += n;
        // All: the first to wake may need more than there is.
        self.cv.notify_all();
    }
}

struct Permit<'s>(&'s Semaphore, usize);
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.release(self.1);
    }
}

struct OwnedPermit(Arc<Semaphore>);
impl Drop for OwnedPermit {
    fn drop(&mut self) {
        self.0.release(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn bounds() -> Bounds {
        Bounds {
            patience: Duration::from_millis(100),
            ..Bounds::new(1)
        }
    }

    fn pair() -> (PacedSocket, UnixStream) {
        let (ours, theirs) = UnixStream::pair().expect("pair");
        let grace = Duration::from_millis(300);
        ours.set_read_timeout(Some(grace)).expect("timeout");
        ours.set_write_timeout(Some(grace)).expect("timeout");
        // A test whose code is broken fails, and does not hang.
        let patience = Some(Duration::from_secs(10));
        theirs.set_read_timeout(patience).expect("timeout");
        theirs.set_write_timeout(patience).expect("timeout");
        (PacedSocket::new(ours, grace, Arc::default()), theirs)
    }

    fn send(to: &mut UnixStream, body: &[u8]) {
        to.write_all(&(body.len() as u32).to_be_bytes())
            .expect("length");
        to.write_all(body).expect("body");
    }

    fn reply(from: &mut UnixStream) -> Json {
        let mut len = [0; 4];
        from.read_exact(&mut len).expect("length");
        let mut body = vec![0; u32::from_be_bytes(len) as usize];
        from.read_exact(&mut body).expect("body");
        serde_json::from_slice(&body).expect("json")
    }

    #[test]
    fn a_large_frame_waits_for_room_and_is_refused_without_it() {
        let bounds = bounds();
        let large = vec![b' '; SMALL_FRAME_BYTES + 1];
        let held = bounds
            .frames
            .acquire_within(FRAME_BUDGET_BYTES - 1, Duration::ZERO)
            .expect("all but one byte");
        let (mut ours, mut theirs) = pair();
        theirs
            .write_all(&(large.len() as u32).to_be_bytes())
            .expect("length");
        assert!(read_frame(&mut ours, &bounds).is_err());
        assert_eq!(reply(&mut theirs)["error"]["kind"], "busy");
        // A small one needs none, and a large one is read once there is room.
        let (mut ours, mut theirs) = pair();
        send(&mut theirs, b"{}");
        assert!(read_frame(&mut ours, &bounds).expect("small").is_some());
        drop(held);
        let sender = std::thread::spawn(move || {
            let mut large = large;
            large[..2].copy_from_slice(b"{}");
            send(&mut theirs, &large);
        });
        let frame = read_frame(&mut ours, &bounds).expect("large");
        sender.join().expect("sent");
        let room = || lock_count(&bounds.frames.count).to_owned();
        assert_eq!(room(), FRAME_BUDGET_BYTES - SMALL_FRAME_BYTES - 1);
        drop(frame);
        assert_eq!(room(), FRAME_BUDGET_BYTES);
    }

    /// A small frame that needs much memory once parsed takes a share too.
    #[test]
    fn what_a_frame_becomes_is_counted() {
        let bounds = bounds();
        let objects = format!("[{}{{}}]", "{},".repeat(20_000));
        assert!(objects.len() <= SMALL_FRAME_BYTES);
        let (mut ours, mut theirs) = pair();
        send(&mut theirs, objects.as_bytes());
        let frame = read_frame(&mut ours, &bounds).expect("read");
        let left = lock_count(&bounds.parsed.count).to_owned();
        assert_eq!(left, PARSED_BUDGET_BYTES - parsed_bytes(objects.as_bytes()));
        drop(frame);
        // The same marks inside a string are only text.
        let text = json!({"chunk": objects}).to_string();
        assert!(parsed_bytes(text.as_bytes()) < text.len() + 1000);
        let quoted = json!(["\"{[,\\", 1]).to_string();
        assert_eq!(
            parsed_bytes(quoted.as_bytes()),
            quoted.len() + 160 + 128 + 16
        );
    }

    /// Two frames that each need most of the budget are served one after the
    /// other: neither holds what the other waits for.
    #[test]
    fn two_very_large_frames_are_both_served() {
        let bounds = Bounds {
            patience: Duration::from_secs(10),
            ..Bounds::new(1)
        };
        let rows = format!("[{}0]", "{},".repeat(300_000));
        assert!(parsed_bytes(rows.as_bytes()) > PARSED_BUDGET_BYTES / 2);
        let both_read = std::sync::Barrier::new(2);
        let start = Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let (mut ours, mut theirs) = pair();
                    let rows = &rows;
                    both_read.wait();
                    std::thread::scope(|inner| {
                        inner.spawn(move || send(&mut theirs, rows.as_bytes()));
                        assert!(read_frame(&mut ours, &bounds).expect("served").is_some());
                    });
                });
            }
        });
        assert!(start.elapsed() < Duration::from_secs(9));
        // Also when the text of the frames takes up its whole budget.
        let _text = bounds
            .frames
            .acquire_within(FRAME_BUDGET_BYTES, Duration::ZERO);
        assert!(
            bounds
                .parsed
                .acquire_within(PARSED_BUDGET_BYTES, Duration::ZERO)
                .is_some(),
            "text takes nothing from the budget for parsed frames"
        );
    }

    /// The read or write gave up waiting, rather than fail another way.
    #[track_caller]
    fn assert_timed_out<T>(result: Result<T>) {
        use std::io::ErrorKind::{TimedOut, WouldBlock};
        let error = result.err().expect("an error");
        let kind = error.downcast_ref().map(std::io::Error::kind);
        assert!(matches!(kind, Some(TimedOut | WouldBlock)), "{error:?}");
    }

    /// Time earned by moving much is not time to stand still.
    #[test]
    fn a_peer_that_stops_has_only_the_grace() {
        let (mut ours, mut theirs) = pair();
        let bytes = 1024 * 1024;
        let sender = std::thread::spawn(move || {
            theirs.write_all(&vec![0; bytes]).expect("all of it");
            theirs
        });
        ours.read_exact(&mut vec![0; bytes]).expect("all of it");
        let start = Instant::now();
        assert_timed_out(ours.read(&mut [0]).map_err(Into::into));
        assert!(start.elapsed() < ours.grace * 3);
        drop(sender.join());
    }

    /// The waits of one message are counted, not those of a connection.
    #[test]
    fn a_connection_lasts_while_each_message_keeps_up() {
        let (mut ours, mut theirs) = pair();
        let sender = std::thread::spawn(move || {
            for _ in 0..6 {
                std::thread::sleep(Duration::from_millis(100));
                send(&mut theirs, b"{}");
            }
        });
        for n in 0..6 {
            ours.start_message();
            assert!(read_frame(&mut ours, &bounds()).is_ok(), "message {n}");
        }
        sender.join().expect("sender");
    }

    /// Bytes that arrive earn time, so a long transfer may take long.
    #[test]
    fn a_steady_transfer_outlasts_the_grace() {
        let (mut ours, mut theirs) = pair();
        let bytes = 512 * 1024;
        let sender = std::thread::spawn(move || {
            for _ in 0..8 {
                std::thread::sleep(Duration::from_millis(100));
                if theirs.write_all(&vec![0; bytes / 8]).is_err() {
                    break;
                }
            }
        });
        let start = Instant::now();
        ours.read_exact(&mut vec![0; bytes]).expect("all of it");
        assert!(start.elapsed() > ours.grace * 2);
        sender.join().expect("sender");
    }

    /// Fill the socket's buffer, so that what is written next has to wait for
    /// the peer, and start a new message.
    fn fill(ours: &mut PacedSocket) -> usize {
        ours.socket.set_nonblocking(true).expect("nonblocking");
        let mut filled = 0;
        while let Ok(n) = ours.socket.write(&[0; 4096]) {
            filled += n;
        }
        ours.socket.set_nonblocking(false).expect("blocking");
        ours.start_message();
        filled
    }

    /// The pace holds inside one large frame, not only between frames.
    #[test]
    fn a_slow_reader_of_one_large_frame_is_cut() {
        let (mut ours, mut theirs) = pair();
        ours.grace = Duration::from_secs(2);
        fill(&mut ours);
        // Room for the frame to start at once: its length alone, waiting for
        // room, would use up the grace.
        theirs.read_exact(&mut [0; 32 * 1024]).expect("room");
        // About 24 KiB a second, and never still for as long as the grace. It
        // gives up in the end, so that broken code fails and does not hang.
        let done = std::sync::atomic::AtomicBool::new(false);
        let (sent, took) = std::thread::scope(|scope| {
            let done = &done;
            scope.spawn(move || {
                let start = Instant::now();
                while !done.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(12) {
                    theirs.read_exact(&mut [0; 1200]).expect("some of it");
                    std::thread::sleep(Duration::from_millis(50));
                }
                drop(theirs);
            });
            let start = Instant::now();
            let sent = write_frame(&mut ours, &json!("x".repeat(4 * 1024 * 1024)));
            let took = start.elapsed();
            done.store(true, Ordering::Relaxed);
            (sent, took)
        });
        assert_timed_out(sent);
        assert!(took < Duration::from_secs(8), "took {took:?}");
    }

    /// A reader that keeps up gets all of a large frame, however long it takes.
    #[test]
    fn a_steady_reader_of_one_large_frame_is_not_cut() {
        let (mut ours, mut theirs) = pair();
        let filled = fill(&mut ours);
        let text = "x".repeat(512 * 1024);
        // About 320 KiB a second.
        let reader = std::thread::spawn(move || {
            let mut got = vec![0; filled + 4 + 512 * 1024 + 2];
            for part in got.chunks_mut(16 * 1024) {
                theirs.read_exact(part).expect("all of it");
                std::thread::sleep(Duration::from_millis(50));
            }
            got.split_off(filled + 4)
        });
        let start = Instant::now();
        write_frame(&mut ours, &json!(text)).expect("sent");
        assert!(start.elapsed() > ours.grace * 2);
        let got = reader.join().expect("reader");
        assert_eq!(got, json!(text).to_string().into_bytes());
    }

    /// A peer that takes part of a reply and then no more, without a clock.
    struct Stalls {
        room: usize,
        failed: bool,
        written_after: usize,
    }

    impl Read for Stalls {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }

    impl Write for Stalls {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.failed {
                self.written_after += buf.len();
                return Ok(buf.len());
            }
            let n = buf.len().min(self.room);
            self.room -= n;
            if n == 0 {
                self.failed = true;
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Transport for Stalls {}

    /// A row that was cut short is not answered with an error frame: that would
    /// wait for the peer once more, and arrive inside the row.
    #[test]
    fn nothing_follows_a_row_that_was_cut_short() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = Repository::init(dir.path(), Default::default()).expect("init");
        let mut peer = Stalls {
            room: 1000,
            failed: false,
            written_after: 0,
        };
        let request = json!({"verb": "query", "params": {
            "cypher": "RETURN $text AS text",
            "parameters": {"text": "x".repeat(5000)},
        }});
        let served = Served {
            repo: &repo,
            target: &target(dir.path()),
            bounds: &bounds(),
            timeout_secs: 60,
        };
        let (_, params) = read_request(&request).ok().expect("a good request");
        assert!(run_query(&mut peer, &served, &params, &json!(1)).is_err());
        assert!(peer.failed);
        assert_eq!(peer.written_after, 0);
    }

    /// A peer that has sent all it will send, and keeps what it is sent.
    struct Script {
        sends: std::io::Cursor<Vec<u8>>,
        got: Vec<u8>,
    }

    impl Read for Script {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.sends.read(buf)
        }
    }

    impl Write for Script {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.got.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Transport for Script {}

    fn target(repo_path: &Path) -> Target {
        Target {
            repo_path: repo_path.into(),
            graph: None,
        }
    }

    fn framed(text: &[u8]) -> Vec<u8> {
        let mut frame = (text.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(text);
        frame
    }

    /// Serve one connection whose peer says hello, then `sends`. Returns the
    /// replies after the daemon's hello, and whether it ended in an error.
    fn converse(dir: &Path, sends: &[Vec<u8>]) -> (Vec<Json>, bool) {
        let hello = framed(br#"{"acetone": {"protocol": 1}}"#);
        let mut peer = Script {
            sends: std::io::Cursor::new([&[hello], sends].concat().concat()),
            got: Vec::new(),
        };
        let repo = Repository::open(dir).expect("open");
        let draining = AtomicBool::new(false);
        let ended = connection(&mut peer, &repo, &target(dir), &bounds(), &draining, 60);
        let (mut replies, mut rest) = (Vec::<Json>::new(), peer.got.as_slice());
        while let Some((len, tail)) = rest.split_first_chunk() {
            let (body, tail) = tail.split_at(u32::from_be_bytes(*len) as usize);
            replies.push(serde_json::from_slice(body).expect("json"));
            rest = tail;
        }
        assert_eq!(replies.remove(0)["acetone"]["protocol"], PROTOCOL);
        (replies, ended.is_err())
    }

    fn send_json(frames: &[Json]) -> Vec<Vec<u8>> {
        frames
            .iter()
            .map(|frame| framed(frame.to_string().as_bytes()))
            .collect()
    }

    /// A repository where every request in [`good_request`] would change
    /// something, or answer.
    fn busy_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        Repository::init(dir.path(), Default::default()).expect("init");
        let schema = r#"{"labels": [{"name": "Doc", "key": ["id"], "types": {"id": "string"}}]}"#;
        let ask = |verb: &str, params: Json| json!({"id": verb, "verb": verb, "params": params});
        let write = |id: &str| {
            ask(
                "query",
                json!({"cypher": format!("CREATE (:Doc {{id: '{id}'}})")}),
            )
        };
        let (replies, _) = converse(
            dir.path(),
            &send_json(&[
                ask("schema-apply", json!({})),
                json!({"chunk": schema}),
                json!({"chunk_end": true}),
                write("a"),
                ask("commit", json!({"message": "one"})),
                ask("branch", json!({"name": "other"})),
                ask("checkout", json!({"branch": "other"})),
                write("b"),
                ask("commit", json!({"message": "two"})),
                ask("checkout", json!({"branch": "main"})),
            ]),
        );
        for reply in &replies {
            assert!(reply.get("error").is_none(), "{reply}");
        }
        dir
    }

    /// For each verb, parameters that it accepts.
    fn good_params(verb: &str) -> Json {
        match verb {
            "query" => json!({"cypher": "CREATE (:Doc {id: $id})", "parameters": {"id": "q"}}),
            "import" => json!({"format": "ndjson", "label": "Doc"}),
            "commit" => json!({"message": "m", "allow_empty": true}),
            "branch" => json!({"name": "new"}),
            "checkout" => json!({"branch": "other"}),
            "merge" => json!({"refspec": "other"}),
            "resolve" => json!({"all_ours": true}),
            "export" => json!({"format": "csv"}),
            "report" => json!({"from": "main", "to": "other"}),
            "status" | "schema" | "schema-apply" | "discard" | "fsck" => json!({}),
            other => panic!("give {other} some parameters here"),
        }
    }

    /// A request for `verb`, and its payload if it has one.
    fn request_for(verb: &Verb, request: Json) -> Vec<Json> {
        let mut frames = vec![request];
        if verb.payload.is_some() {
            let text = match verb.name {
                "import" => r#"{"id": "imported"}"#,
                _ => r#"{"labels": [{"name": "New", "key": ["id"], "types": {"id": "string"}}]}"#,
            };
            frames.push(json!({"id": 1, "chunk": text}));
            frames.push(json!({"id": 1, "chunk_end": true}));
        }
        frames
    }

    /// Values that are not of `kind`. Listed, not worked out from
    /// [`Kind::admits`], which is under test.
    fn wrong_values(kind: Kind) -> Vec<Json> {
        match kind {
            Kind::Text => vec![json!(null), json!(1), json!(true), json!(["x"]), json!({})],
            Kind::Flag => vec![json!(null), json!("true"), json!(1), json!(0), json!([])],
            Kind::Count => vec![json!(null), json!("5"), json!(-1), json!(1.5), json!(true)],
            Kind::Trailers => vec![
                json!(null),
                json!("k=v"),
                json!(["k=v", 1]),
                json!({"k": "v"}),
            ],
            Kind::Author => vec![
                json!("A <a@b.c>"),
                json!(false),
                json!({"name": "A"}),
                json!({"name": "A", "email": 1}),
                json!({"name": "A", "email": "a@b.c", "date": "now"}),
            ],
            Kind::Bindings => vec![json!(null), json!([]), json!("id=1"), json!(1)],
        }
    }

    /// Every request here is refused with `bad-request`, changes nothing, and
    /// leaves the connection fit for the next, payload or not.
    #[test]
    fn a_request_that_is_not_as_its_verb_says_is_refused() {
        let dir = busy_repo();
        let mut wrong = Vec::new();
        for verb in VERBS {
            let good = good_params(verb.name);
            let with = |key: &str, value: Json| {
                let mut params = good.clone();
                params[key] = value;
                json!({"id": 1, "verb": verb.name, "params": params})
            };
            for (key, kind) in verb.params() {
                for value in wrong_values(*kind) {
                    wrong.push((verb, with(key, value)));
                }
            }
            for value in [json!(true), json!("x"), json!(null)] {
                wrong.push((verb, with("no_such", value)));
            }
            for (key, _) in verb.needs {
                let mut request = with(key, json!("x"));
                let params = request["params"].as_object_mut().expect("params");
                params.remove(*key);
                wrong.push((verb, request));
            }
            for params in [json!(null), json!([]), json!("x")] {
                wrong.push((verb, json!({"id": 1, "verb": verb.name, "params": params})));
            }
            wrong.push((
                verb,
                json!({"id": 1, "verb": verb.name, "params": good, "parms": {}}),
            ));
        }
        let named = |name: &str| VERBS.iter().find(|v| v.name == name).expect("a verb");
        for (name, params) in [
            ("merge", json!({"abort": true, "refspec": "other"})),
            ("merge", json!({"abort": true, "message": "m"})),
            ("merge", json!({"abort": false})),
            ("branch", json!({"delete": "other", "name": "new"})),
            ("branch", json!({"delete": "other", "refspec": "main"})),
            ("branch", json!({"refspec": "main"})),
            ("resolve", json!({"all_ours": true, "all_theirs": true})),
            ("resolve", json!({"all_ours": false})),
            (
                "export",
                json!({"format": "csv", "label": "Doc", "edge": "R"}),
            ),
            (
                "import",
                json!({"format": "ndjson", "label": "Doc", "edge": "R"}),
            ),
            (
                "import",
                json!({"format": "ndjson", "label": "Doc", "disc": "x"}),
            ),
            (
                "import",
                json!({"format": "ndjson", "edge": "R", "from": "Doc=a", "to": "Doc=b", "labels": "x"}),
            ),
        ] {
            wrong.push((
                named(name),
                json!({"id": 1, "verb": name, "params": params}),
            ));
        }

        let look = [
            json!({"id": 2, "verb": "status"}),
            json!({"id": 3, "verb": "branch"}),
            json!({"id": 4, "verb": "schema"}),
        ];
        let (before, _) = converse(dir.path(), &send_json(&look));
        assert_eq!(before.len(), 3);
        for (verb, request) in wrong {
            let mut frames = request_for(verb, request.clone());
            frames.extend(look.clone());
            let (replies, failed) = converse(dir.path(), &send_json(&frames));
            assert!(!failed, "{request}");
            assert_eq!(replies[0]["id"], 1, "{request}: {}", replies[0]);
            assert_eq!(replies[0]["error"]["kind"], "bad-request", "{request}");
            assert_eq!(replies[1..], before, "{request}");
        }
    }

    /// The other half: what the test above spoils is good before it is spoilt.
    #[test]
    fn a_request_as_its_verb_says_is_not_refused() {
        for verb in VERBS {
            let dir = busy_repo();
            for params in [Some(good_params(verb.name)), None] {
                let mut request = json!({"id": 1, "verb": verb.name});
                if let Some(params) = params {
                    request["params"] = params;
                } else if good_params(verb.name) != json!({}) {
                    continue;
                }
                let frames = request_for(verb, request);
                let (replies, failed) = converse(dir.path(), &send_json(&frames));
                assert!(!failed, "{}", verb.name);
                let last = replies.last().expect("a reply");
                // There is no merge to resolve.
                let ok = verb.name == "resolve" || last.get("ok").is_some();
                assert!(ok, "{}: {last}", verb.name);
                assert_ne!(last["error"]["kind"], "bad-request", "{last}");
            }
        }
        // False, and an author of null, ask for nothing.
        let dir = busy_repo();
        let quiet = json!({"refspec": "other", "abort": false, "author": null});
        let sends = send_json(&[json!({"id": 1, "verb": "merge", "params": quiet})]);
        let (replies, _) = converse(dir.path(), &sends);
        assert_eq!(replies[0]["ok"]["outcome"], "fast-forward");
    }

    /// An identity git cannot store has its own kind, and the payload after it
    /// is read too.
    #[test]
    fn a_refused_author_does_not_leave_its_payload_behind() {
        let dir = busy_repo();
        let import = VERBS.iter().find(|v| v.name == "import").expect("import");
        let mut params = good_params("import");
        params["author"] = json!({"name": "a\nb", "email": "a@b.c"});
        let mut frames = request_for(import, json!({"id": 1, "verb": "import", "params": params}));
        frames.push(json!({"id": 2, "verb": "status"}));
        let (replies, _) = converse(dir.path(), &send_json(&frames));
        assert_eq!(replies[0]["error"]["kind"], "invalid-author");
        assert_eq!(replies[1]["ok"]["workspace"], "clean", "{replies:?}");
    }

    /// Neither a verb nor its absence can be mistaken for another.
    #[test]
    fn a_request_without_a_known_verb_is_refused() {
        let dir = busy_repo();
        let frames = send_json(&[
            json!({"id": 1}),
            json!({"id": 2, "verb": 7}),
            json!({"id": 3, "verb": "schema_apply"}),
            json!([4]),
            json!({"id": 5, "verb": "x".repeat(1000)}),
            json!({"id": 6, "verb": "status"}),
        ]);
        let (replies, failed) = converse(dir.path(), &frames);
        assert!(!failed);
        let kinds: Vec<_> = replies.iter().map(|r| r["error"]["kind"].clone()).collect();
        let (bad, unknown) = (json!("bad-request"), json!("unknown-verb"));
        let want = [&bad, &bad, &unknown, &bad, &unknown, &Json::Null].map(Json::clone);
        assert_eq!(kinds, want);
        let message = replies[2]["error"]["message"].as_str().expect("message");
        for verb in VERBS {
            assert!(message.contains(verb.name), "{message}");
        }
        assert!(replies[4].to_string().len() < 500, "{}", replies[4]);
    }

    #[test]
    fn the_help_names_every_verb_and_no_other() {
        use clap::CommandFactory;
        let cli = crate::cli::Cli::command();
        let serve = cli.find_subcommand("serve").expect("serve");
        let help = serve.get_long_about().expect("help").to_string();
        let (_, verbs) = help.split_once("Verbs: ").expect("the verbs");
        let (verbs, _) = verbs.split_once('.').expect("their end");
        let verbs = verbs.replace(" (read and write, streamed rows)", "");
        let mut listed: Vec<_> = verbs.split(", ").flat_map(|v| v.split(" and ")).collect();
        let mut served: Vec<_> = VERBS.iter().map(|v| v.name).collect();
        listed.sort_unstable();
        served.sort_unstable();
        assert_eq!(listed, served);
    }

    /// The daemon says why before it ends a connection that it cannot follow.
    #[test]
    fn a_frame_that_cannot_be_read_is_answered_before_the_close() {
        let dir = busy_repo();
        let status = framed(br#"{"id": 9, "verb": "status"}"#);
        let apply = framed(br#"{"id": 1, "verb": "schema-apply"}"#);
        let chunk = framed(br#"{"id": 1, "chunk": "{}"}"#);
        let both = framed(br#"{"id": 1, "chunk": "{}", "chunk_end": true}"#);
        let over = (MAX_FRAME_BYTES + 1).to_be_bytes().to_vec();
        for (sends, id) in [
            (vec![framed(b"{\"verb\": ")], json!(null)),
            (vec![framed(b"\"\xff\"")], json!(null)),
            (vec![framed(b"")], json!(null)),
            (vec![over], json!(null)),
            (vec![apply.clone(), framed(b"nonsense")], json!(null)),
            (vec![apply, both], json!(1)),
            (vec![chunk], json!(1)),
        ] {
            let sends = [sends, vec![status.clone()]].concat();
            let (replies, failed) = converse(dir.path(), &sends);
            assert!(failed, "{replies:?}");
            assert_eq!(replies.len(), 1, "{replies:?}");
            assert_eq!(replies[0]["error"]["kind"], "bad-request", "{replies:?}");
            assert_eq!(replies[0]["id"], id, "{replies:?}");
        }
    }

    /// The last wait is cut to the time that is left.
    #[test]
    fn a_wait_ends_when_the_time_is_spent() {
        let (mut ours, mut theirs) = pair();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            theirs.write_all(b"x").expect("a byte");
            theirs
        });
        ours.read_exact(&mut [0]).expect("in time");
        let start = Instant::now();
        assert_timed_out(ours.read(&mut [0]).map_err(Into::into));
        assert!(start.elapsed() < Duration::from_millis(200));
        drop(sender.join());
    }

    #[test]
    fn a_payload_past_the_last_place_is_refused() {
        let bounds = bounds();
        let places: Vec<_> = (0..MAX_PAYLOADS)
            .map(|_| bounds.payloads.acquire())
            .collect();
        let (mut ours, mut theirs) = pair();
        assert!(payload_place(&mut ours, &json!(7), &bounds).is_err());
        let refusal = reply(&mut theirs);
        assert_eq!(refusal["error"]["kind"], "busy");
        assert_eq!(refusal["id"], 7);
        drop(places);
        assert!(payload_place(&mut ours, &json!(7), &bounds).is_ok());
    }

    /// The whole payload is timed, not each read of it.
    #[test]
    fn a_payload_that_trickles_in_is_ended() {
        let (mut ours, mut theirs) = pair();
        let sender = std::thread::spawn(move || {
            for _ in 0..100 {
                let sent = theirs
                    .write_all(&12u32.to_be_bytes())
                    .and_then(|()| theirs.write_all(br#"{"chunk":""}"#));
                if sent.is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let start = Instant::now();
        let read = read_payload(&mut ours, &json!(1), 1000, &bounds());
        assert_timed_out(read);
        assert!(start.elapsed() < Duration::from_secs(3));
        drop(ours);
        sender.join().expect("sender");
    }

    /// Chunks with nothing in them still count for what they take to send.
    #[test]
    fn a_payload_of_empty_chunks_is_refused() {
        let (mut ours, mut theirs) = pair();
        let sender = std::thread::spawn(move || {
            let mut empty = br#"{"chunk":""}"#.to_vec();
            empty.resize(SMALL_FRAME_BYTES, b' ');
            for _ in 0..200 {
                let sent = theirs
                    .write_all(&(empty.len() as u32).to_be_bytes())
                    .and_then(|()| theirs.write_all(&empty));
                if sent.is_err() {
                    return true;
                }
            }
            false
        });
        let refused = read_payload(&mut ours, &json!(1), 1000, &bounds());
        let why = refused.expect_err("refused").to_string();
        assert!(why.contains("streamed payload exceeded the cap"), "{why}");
        drop(ours);
        assert!(sender.join().expect("sender"), "all of them were read");
    }

    /// The same for a reply: a little read at a time does not keep it going.
    #[test]
    fn a_reply_read_a_little_at_a_time_is_ended() {
        let (mut ours, mut theirs) = pair();
        let reader = std::thread::spawn(move || {
            let mut some = [0; 512];
            while theirs.read(&mut some).is_ok_and(|n| n > 0) {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let row = json!({"row": "x".repeat(4096)});
        let late = Duration::from_secs(20);
        let start = Instant::now();
        let ended = (0..10_000)
            .take_while(|_| start.elapsed() < late)
            .any(|_| write_frame(&mut ours, &row).is_err());
        assert!(ended);
        ours.socket
            .shutdown(std::net::Shutdown::Both)
            .expect("shutdown");
        reader.join().expect("reader");
    }

    #[test]
    fn only_a_dead_socket_is_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("s");
        reclaim_stale_socket(&path).expect("nothing there");
        let refused = |path: &Path, why: &str| {
            let error = reclaim_stale_socket(path).expect_err("refused");
            assert!(error.to_string().contains(why), "{error}");
        };
        std::fs::write(&path, "notes").expect("write");
        refused(&path, "is not a socket");
        assert_eq!(std::fs::read(&path).expect("kept"), b"notes");
        std::fs::remove_file(&path).expect("remove");
        // A link, even to a dead socket, is not a socket.
        let dead = dir.path().join("dead");
        drop(UnixListener::bind(&dead).expect("bind"));
        std::os::unix::fs::symlink(&dead, &path).expect("link");
        refused(&path, "is not a socket");
        assert!(std::fs::symlink_metadata(&path).is_ok());
        let live = UnixListener::bind(dir.path().join("live")).expect("bind");
        refused(&dir.path().join("live"), "already served by a live daemon");
        assert!(dir.path().join("live").exists());
        drop(live);
        // A socket of another type cannot be connected to, which does not
        // show that nobody uses it.
        let other = dir.path().join("other");
        let _datagram = std::os::unix::net::UnixDatagram::bind(&other).expect("bind");
        refused(&other, "is in use, or cannot be tested");
        assert!(other.exists());
        reclaim_stale_socket(&dead).expect("a dead one");
        assert!(!dead.exists());
    }

    #[test]
    fn a_daemon_unlinks_only_its_own_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("s");
        let _listener = UnixListener::bind(&path).expect("bind");
        drop(PublishedSocket::at(&path).expect("published"));
        assert!(!path.exists());
        let _listener = UnixListener::bind(&path).expect("bind");
        let published = PublishedSocket::at(&path).expect("published");
        std::fs::rename(&path, dir.path().join("moved")).expect("move");
        std::fs::write(&path, "another's").expect("write");
        drop(published);
        assert!(path.exists());
    }

    /// A write whose reply cannot be sent changes nothing, so the error means
    /// what it says; one whose reply can be sent is saved.
    #[test]
    fn a_write_is_saved_only_if_its_rows_can_be_sent() {
        let dir = busy_repo();
        let ask = |cypher: &str| {
            json!({"id": 1, "verb": "query", "params": {
                "cypher": cypher,
                "parameters": {"mib": "x".repeat(1024 * 1024)},
            }})
        };
        let count = ask("MATCH (d:Doc) WHERE d.id = 'w' RETURN count(d)");
        let mut told = Vec::new();
        for returned in ["[n IN range(1, 17) | $mib]", "[n IN range(1, 15) | $mib]"] {
            let write = ask(&format!("CREATE (:Doc {{id: 'w'}}) RETURN {returned} AS r"));
            let (replies, _) = converse(dir.path(), &send_json(&[write, count.clone()]));
            let [reply, .., found, _] = replies.as_slice() else {
                panic!("{}", replies.len());
            };
            told.push((
                reply["error"]["kind"].as_str().unwrap_or("none").to_owned(),
                found["row"]["values"][0].clone(),
            ));
        }
        let refused = ("result-too-large".to_owned(), json!(0));
        assert_eq!(told, [refused, ("none".to_owned(), json!(1))]);
    }

    /// A note about a query can be longer than a frame. It is cut short, and
    /// the query answered: a write is saved, and a read ends as it should.
    #[test]
    fn an_advisory_longer_than_a_frame_is_cut_short() {
        let dir = busy_repo();
        let label = "L".repeat(200);
        let schema = json!({"labels": [
            {"name": label, "key": ["id"], "types": {"id": "string", "typed": "string"}},
        ]});
        // The note repeats the label with each property.
        let properties: String = (0..90_000).map(|n| format!(", p{n}: 1")).collect();
        let ask = |cypher: String| json!({"id": 1, "verb": "query", "params": {"cypher": cypher}});
        let (replies, failed) = converse(
            dir.path(),
            &send_json(&[
                json!({"id": 0, "verb": "schema-apply"}),
                json!({"chunk": schema.to_string()}),
                json!({"chunk_end": true}),
                ask(format!("CREATE (:{label} {{id: 'w'{properties}}})")),
                ask(format!(
                    "MATCH (n:{label} {{id: 'x'{properties}}}) RETURN n.id"
                )),
                ask(format!("MATCH (n:{label}) RETURN count(n)")),
            ]),
        );
        assert!(!failed);
        let [.., note, wrote, read_note, read, row, _] = replies.as_slice() else {
            let short = |r: &Json| r.to_string().chars().take(200).collect::<String>();
            panic!("{:?}", replies.iter().map(short).collect::<Vec<_>>());
        };
        for note in [note, read_note] {
            let text = note["advisory"].as_str().expect("an advisory");
            assert!(text.starts_with("note: properties are not among"));
            assert!(text.contains("… (cut short: "), "{}", text.len());
        }
        assert_eq!(wrote["ok"]["write"]["nodes_created"], 1, "{wrote}");
        assert_eq!(read["ok"]["rows"], 0, "{read}");
        assert_eq!(row["row"]["values"][0], 1, "{row}");
    }

    /// The longest advisory fits in a frame whatever its characters, with the
    /// longest `id`, and is never cut inside a character.
    #[test]
    fn the_longest_advisory_fits_in_a_frame() {
        let id = json!("i".repeat(MAX_ID_BYTES - 2));
        for c in ["\u{1}", "\u{2020}", "x"] {
            encoded(&advisory_frame(&id, &c.repeat(MAX_FRAME_BYTES as usize))).expect("fits");
        }
        let exact = "x".repeat(MAX_ADVISORY_BYTES);
        assert_eq!(advisory_frame(&id, &exact)["advisory"], exact);
    }

    /// Every reply repeats the `id`, so its length is limited before anything
    /// runs, and a payload that follows is still read.
    #[test]
    fn a_long_id_is_refused_before_anything_runs() {
        let dir = busy_repo();
        let long = "i".repeat(MAX_ID_BYTES - 1);
        let longest = &long[1..];
        let ask =
            |id: &str, verb: &str, params: Json| json!({"id": id, "verb": verb, "params": params});
        let write = json!({"cypher": "CREATE (:Doc {id: 'w'})"});
        let (replies, failed) = converse(
            dir.path(),
            &send_json(&[
                ask(&long, "query", write.clone()),
                ask(&long, "schema-apply", json!({})),
                json!({"chunk": r#"{"labels": [{"name": "New", "key": ["id"], "types": {"id": "string"}}]}"#}),
                json!({"chunk_end": true}),
                ask(longest, "query", write),
            ]),
        );
        assert!(!failed);
        assert_eq!(replies.len(), 3, "{replies:?}");
        for refused in &replies[..2] {
            assert_eq!(refused["error"]["kind"], "bad-request", "{refused}");
            assert_eq!(refused["id"], json!(null));
        }
        assert_eq!(replies[2]["id"], longest);
        assert_eq!(replies[2]["ok"]["write"]["nodes_created"], 1);
    }

    /// A merge that stops on more conflicts than one frame can list says so,
    /// where the connection used to end without a word.
    #[test]
    fn a_merge_with_too_many_conflicts_to_list_is_answered() {
        let dir = busy_repo();
        let ask = |verb: &str, params: Json| json!({"id": verb, "verb": verb, "params": params});
        let write = |text: &str| {
            ask(
                "query",
                json!({
                    "cypher": "UNWIND range(1, 160) AS n MERGE (d:Doc {id: 'c' + toString(n)}) SET d.text = $text",
                    "parameters": {"text": text.repeat(60_000)},
                }),
            )
        };
        let commit = || ask("commit", json!({"message": "m"}));
        let (replies, failed) = converse(
            dir.path(),
            &send_json(&[
                write("a"),
                commit(),
                ask("checkout", json!({"branch": "other"})),
                write("b"),
                commit(),
                ask("merge", json!({"refspec": "main"})),
                ask("status", json!({})),
            ]),
        );
        assert!(!failed);
        let [.., merge, status] = replies.as_slice() else {
            panic!("{}", replies.len());
        };
        assert_eq!(merge["error"]["kind"], "report", "{}", merge["error"]);
        assert_eq!(status["ok"]["merge"]["conflicts_remaining"], 160);
    }

    /// A drain ends the wait for a request, but nothing that has begun.
    #[test]
    fn a_drain_closes_only_a_connection_with_no_request() {
        let (mut ours, mut theirs) = pair();
        ours.grace = Duration::from_secs(20);
        let start = Instant::now();
        ours.draining.store(true, Ordering::SeqCst);
        // What was sent already is read, and the rest of it waited for.
        theirs.write_all(&[0, 0]).expect("half a length");
        let rest = std::thread::spawn(move || {
            std::thread::sleep(IDLE_LOOK * 3);
            theirs.write_all(&[0, 2]).expect("the other half");
            theirs.write_all(b"{}").expect("a body");
            theirs
        });
        assert!(read_frame(&mut ours, &bounds()).expect("a frame").is_some());
        let theirs = rest.join().expect("sender");
        // Between a payload's frames it waits too: only a request may end.
        ours.start_message();
        ours.grace = IDLE_LOOK * 3;
        assert_timed_out(read_frame(&mut ours, &bounds()));
        ours.grace = Duration::from_secs(20);
        ours.await_request();
        assert!(read_frame(&mut ours, &bounds()).expect("closed").is_none());
        assert!(start.elapsed() < Duration::from_secs(15));
        drop(theirs);
    }

    /// Looking for a drain does not shorten or stretch an idle peer's time.
    #[test]
    fn an_idle_connection_still_has_its_grace() {
        let (mut ours, theirs) = pair();
        ours.grace = IDLE_LOOK * 3;
        let start = Instant::now();
        assert_timed_out(read_frame(&mut ours, &bounds()));
        assert!(start.elapsed() >= ours.grace, "{:?}", start.elapsed());
        drop(theirs);
    }
}
