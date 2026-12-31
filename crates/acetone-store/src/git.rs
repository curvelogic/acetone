//! [`GitStore`]: the reference [`ChunkStore`]/[`RefStore`]/[`CommitStore`]
//! implementation over a real git object database (spec §3.1, ADR-0002).
//!
//! # Trust model
//!
//! Repositories are opened **reduced-trust**, suitable for clones of hostile
//! origin:
//!
//! - [`gix::open::Options::isolated`] loads *no* configuration from the
//!   environment, no system/global/user config files, no git-binary config,
//!   and follows no `include`/`includeIf` directives. Only the repository's
//!   own config file is parsed (gix requires it for correctness, e.g. the
//!   object format).
//! - The trust level is pinned to [`gix::sec::Trust::Reduced`] rather than
//!   derived from filesystem ownership, so even a repository we own is
//!   treated as untrusted: gix then refuses to honour trust-sensitive
//!   repo-local config values (anything naming programs or paths).
//! - The crate compiles gix with a minimal feature set: the `command`
//!   feature (spawning the git binary or config-named programs), network
//!   clients, credential helpers and attribute/filter pipelines are all
//!   disabled, so none of the code paths that execute programs named in
//!   repository config are enabled in this build. (The low-level
//!   `gix-command` crate is still compiled transitively via
//!   `gix-transport`, but no enabled feature invokes it.)
//!
//! What reduced trust does *not* do: it cannot stop gix parsing the
//! repo-local config file itself, and object/ref decoding still runs on
//! untrusted bytes — which is why every decode path here returns `Result`
//! and object sizes are checked against a hard cap: from the header, before
//! materialisation, except for a chunk (`GitStore::read_blob`). A chunk is
//! first read under gix's own limit for reduced trust, and under a higher one
//! (`GitStore::read_limit`) only once its header says it is within the cap.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;

use crate::error::{StoreError, reason};
use crate::hash::Hash;
use crate::read_cache::ReadCache;
use crate::store::{
    ChunkStore, Commit, CommitStore, NewCommit, RefStore, RefSwing, RewriteCommit, TagObject,
};

/// Upper bound on the annotated-tag indirection [`GitStore::peel_tag`] will
/// follow. Content addressing makes a true tag cycle impossible (a tag
/// object cannot reference itself), but a hostile repository can still nest
/// tags arbitrarily deep; bounding the walk keeps peeling O(1) on such
/// input. Any legitimate chain is one or two levels.
pub const MAX_TAG_PEEL_DEPTH: usize = 32;

/// Upper bound on the symbolic-ref indirection
/// [`GitStore::resolve_symref`] will follow before declaring the chain
/// corrupt. Symbolic refs are name-addressed, so — unlike tags — a cycle
/// *is* representable on disk; git's own resolver stops at 5 levels.
pub const MAX_SYMREF_DEPTH: usize = 10;

/// Default hard cap on the size of any single object this store will
/// materialise: 64 MiB.
///
/// Prolly chunks target ~4 KiB (spec §3.2) and manifests are small, so any
/// legitimate acetone object is orders of magnitude below this; a hostile
/// multi-GiB blob is refused before it is allocated. Override
/// via [`GitStoreOptions::max_chunk_size`] if a deployment needs more.
pub const DEFAULT_MAX_CHUNK_SIZE: u64 = 64 * 1024 * 1024;

/// How many times the size cap may be allocated to read one object within it;
/// see [`GitStore::read_limit`].
const LARGE_READ_FACTOR: u64 = 8;

/// How many bytes gix allocates at most to read an object of a repository
/// opened with reduced trust.
const REDUCED_TRUST_LIMIT: u64 = 16 * 1024 * 1024;

/// How many bytes of chunks a [`GitStore`] keeps in memory once read, unless
/// [`GitStore::remembering_reads`] says otherwise: room for the upper levels of
/// every map of a large graph, and for the leaves in use.
const READ_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// The object format (hash function) of a repository (spec §3.1: SHA-1
/// default, SHA-256 supported).
///
/// Only consulted when *creating* a repository; opening reads the format
/// from the repository itself, and [`Hash`] is opaque either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ObjectFormat {
    /// Git's legacy 160-bit format — the default, maximally interoperable.
    #[default]
    Sha1,
    /// The 256-bit format (`extensions.objectFormat = sha256`).
    Sha256,
}

/// Construction parameters for a [`GitStore`].
///
/// `#[non_exhaustive]`: construct with [`GitStoreOptions::default`] and
/// assign the fields to override, so new options never break callers.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct GitStoreOptions {
    /// Hard cap in bytes on any single object read or written; see
    /// [`DEFAULT_MAX_CHUNK_SIZE`]. Enforced by [`ChunkStore::put`] and on
    /// every read path: against the object header before a commit, tree or tag
    /// is read, and on the bytes of a chunk. A chunk over the cap is refused
    /// before more than 16 MiB is allocated for it, whatever the cap is.
    pub max_chunk_size: u64,
    /// Object format for newly created repositories (ignored on open).
    pub object_format: ObjectFormat,
}

impl Default for GitStoreOptions {
    fn default() -> Self {
        GitStoreOptions {
            max_chunk_size: DEFAULT_MAX_CHUNK_SIZE,
            object_format: ObjectFormat::default(),
        }
    }
}

/// A chunk store backed by the object database of one git repository.
///
/// Chunks are git blobs addressed by their object ID; refs are git refs;
/// version snapshots are git commits. See the module docs for the trust
/// model applied when opening repositories.
///
/// Not `Sync`: gix repositories carry per-instance caches. Open one
/// `GitStore` per thread (they may all point at the same repository on
/// disk; ref updates are atomic across instances and processes).
///
/// # Locking and crash recovery
///
/// Every acetone **ref update** on a repository — [`RefStore::write_ref`],
/// [`RefStore::delete_ref`], [`GitStore::overwrite_ref`] and
/// [`GitStore::write_refs_atomic`], which between them carry every branch,
/// tag, workspace and anchor advance — is serialised through one lock
/// file, `<common_dir>/acetone-refs.lock`, held only for the duration of
/// one update and removed when the guard drops. If a process is killed
/// while holding it (SIGKILL, power loss), the stale file makes every
/// subsequent ref update back off for ~5 seconds and then fail with
/// [`StoreError::Backend`] rather than hang or corrupt anything. Recovery
/// is manual and safe once no acetone process is running against the
/// repository: delete `<git-dir>/acetone-refs.lock` (for worktrees, in
/// the common/main git dir).
///
/// The lock's scope is ref *updates*, not operations (acetone-3gy):
///
/// - Reads are never blocked, and neither are object writes
///   ([`ChunkStore::put`] is content-addressed and idempotent).
/// - A higher-level write that nets to **no change** performs no ref
///   update at all — e.g. a graph transaction re-applying already-present
///   values reproduces the identical content-addressed manifest, so the
///   workspace ref is left alone. Such an operation succeeds even under a
///   stale lock, because it writes nothing; this is the no-op fast path,
///   not a lock bypass.
/// - [`RefStore::set_head`] is the one ref write deliberately outside the
///   lock: an unconditional symref swing with no compare-and-swap
///   precondition, so it has no read-check-write window for the lock to
///   protect — gix's own per-ref lock file already makes the swing itself
///   atomic.
pub struct GitStore {
    repo: gix::Repository,
    max_chunk_size: u64,
    /// Whether every object body read is hashed and compared with its
    /// address; see [`GitStore::verifying_reads`].
    verify_reads: bool,
    /// Chunks already read; see [`GitStore::remembering_reads`].
    read_cache: Option<RefCell<ReadCache>>,
    /// The handle `is_packed_now` asks, and the time the pack directory had
    /// changed last when it was opened.
    packs: std::cell::RefCell<Option<(Option<std::time::SystemTime>, gix::odb::Handle)>>,
    /// When the pack directory had changed last, the last time a missed lookup
    /// was repeated and missed again; see [`GitStore::look_up`].
    settled: std::cell::Cell<Option<std::time::SystemTime>>,
    /// The handle that reads objects too large for `repo`, once there is one;
    /// see [`GitStore::large_objects`].
    large: std::cell::OnceCell<gix::Repository>,
    /// See [`GitStore::chunks_read`] and [`GitStore::chunks_written`].
    chunks_read: std::cell::Cell<u64>,
    chunks_written: std::cell::Cell<u64>,
}

impl std::fmt::Debug for GitStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitStore")
            .field("git_dir", &self.repo.path())
            .field("max_chunk_size", &self.max_chunk_size)
            .finish()
    }
}

/// The chunks an anchor tree lists. Its parts are shared with the
/// [`AnchorCache`] it was read through.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnchorSet {
    /// One set for each shard tree, in tree order.
    shards: Vec<Arc<BTreeSet<Hash>>>,
}

impl AnchorSet {
    /// Every chunk listed.
    pub fn iter(&self) -> impl Iterator<Item = Hash> + '_ {
        self.shards.iter().flat_map(|shard| shard.iter().copied())
    }
}

/// Shard trees read so far, by address, for [`GitStore::commit_anchors`]. Only
/// sound ones are kept, so a faulty one is reported each time it is met.
#[derive(Debug, Default)]
pub struct AnchorCache {
    shards: HashMap<Hash, Arc<BTreeSet<Hash>>>,
}

/// The refs under a prefix ([`GitStore::list_every_ref`]).
#[derive(Debug, Default)]
pub struct ListedRefs {
    /// The full name of each direct ref and what it points at, in name order.
    pub direct: Vec<(String, Hash)>,
    /// The full name of each symbolic ref and the ref it names, in name order.
    pub symbolic: Vec<(String, String)>,
    /// Each ref that cannot be read, with the reason. The name is the prefix
    /// where the reason does not tell which ref it is.
    pub unreadable: Vec<(String, StoreError)>,
}

/// Another worktree of a repository ([`GitStore::other_worktrees`]).
pub struct OtherWorktree {
    /// What git puts before the name of a private ref to mean the one in this
    /// worktree: `main-worktree` or `worktrees/<id>`.
    pub name: String,
    /// A handle on the worktree, or why it could not be opened.
    pub store: Result<GitStore, StoreError>,
}

/// What a workspace ref's object offers as gc anchors (acetone-2ck.11).
#[derive(Debug)]
pub enum WorkspaceAnchors {
    /// Pre-huo: the ref names the manifest blob directly — nothing
    /// anchors its chunks.
    PreHuoBlob,
    /// A workspace tree whose `.acetone` has no `chunks/` entry —
    /// nonconforming (real writers always anchor), anchoring nothing.
    TreeUnanchored,
    /// A conforming workspace tree and the chunk set it anchors.
    Anchored(std::collections::BTreeSet<Hash>),
}

impl GitStore {
    /// Initialise a new bare git repository at `path` and open it as a
    /// store with default options.
    pub fn create(path: &Path) -> Result<Self, StoreError> {
        Self::create_with(path, GitStoreOptions::default())
    }

    /// Initialise a new bare git repository at `path` and open it as a
    /// store.
    ///
    /// [`GitStoreOptions::object_format`] selects the repository's hash
    /// function; SHA-1 repositories carry no `objectFormat` extension for
    /// maximum interoperability, SHA-256 ones declare it as git does.
    ///
    /// A directory that holds anything is refused with
    /// [`StoreError::DirectoryNotEmpty`].
    pub fn create_with(path: &Path, options: GitStoreOptions) -> Result<Self, StoreError> {
        // An unreadable or absent directory is left for `init` to report or
        // create.
        if std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some()) {
            return Err(StoreError::DirectoryNotEmpty {
                path: path.to_owned(),
            });
        }
        let create_options = gix::create::Options {
            destination_must_be_empty: None,
            fs_capabilities: None,
            // `None` means legacy SHA-1 with no extensions.objectFormat
            // entry, exactly like `git init`.
            object_hash: match options.object_format {
                ObjectFormat::Sha1 => None,
                ObjectFormat::Sha256 => Some(gix::hash::Kind::Sha256),
            },
        };
        gix::ThreadSafeRepository::init(path, gix::create::Kind::Bare, create_options)
            .map_err(|e| StoreError::backend("initialising repository", e))?;
        // Reopen through the one reduced-trust code path so a freshly
        // created store behaves identically to an opened one.
        Self::open_with(path, options)
    }

    /// Open an existing git repository (bare or not) as a store with
    /// default options.
    ///
    /// The repository is opened reduced-trust (see the module docs): safe
    /// on clones of hostile origin.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        Self::open_with(path, GitStoreOptions::default())
    }

    /// Open an existing git repository as a store.
    ///
    /// `path` is opened **exactly** — no upward discovery. This is the door
    /// every internal open goes through (worktree opens, reopening a known
    /// git dir, `create_with`'s reopen), so it must not wander to a parent.
    /// User-facing opens that want `git -C` ergonomics use
    /// [`Self::open_discovering`] instead.
    pub fn open_with(path: &Path, options: GitStoreOptions) -> Result<Self, StoreError> {
        let repo = gix::open_opts(path, Self::isolated_open_options())
            .map_err(|e| StoreError::backend("opening repository", e))?;
        Ok(GitStore {
            repo,
            max_chunk_size: options.max_chunk_size,
            verify_reads: false,
            read_cache: Some(RefCell::new(ReadCache::new(READ_CACHE_BYTES))),
            packs: Default::default(),
            settled: Default::default(),
            large: Default::default(),
            chunks_read: Default::default(),
            chunks_written: Default::default(),
        })
    }

    /// Another handle on this repository that hashes every object body it
    /// reads and fails with [`StoreError::HashMismatch`] when the result is
    /// not the address asked for.
    ///
    /// Git's own checks on read cover decompression and the object header,
    /// not the address, so an ordinary handle returns whatever well-formed
    /// object is stored under the name. `fsck` and `migrate` read through this
    /// one. Ordinary handles do not verify, because of the cost of hashing on
    /// every read.
    pub fn verifying_reads(&self) -> Self {
        GitStore {
            verify_reads: true,
            ..self.handle_on(self.repo.clone())
        }
    }

    /// A handle on `repo` with this one's size cap, which remembers nothing.
    fn handle_on(&self, repo: gix::Repository) -> Self {
        GitStore {
            repo,
            max_chunk_size: self.max_chunk_size,
            verify_reads: false,
            read_cache: None,
            packs: Default::default(),
            settled: Default::default(),
            large: Default::default(),
            chunks_read: Default::default(),
            chunks_written: Default::default(),
        }
    }

    /// This handle, keeping up to `bytes` of the chunks it reads in memory, so
    /// that one read again soon costs nothing. An ordinary handle keeps 32 MiB;
    /// one from [`GitStore::verifying_reads`] keeps none unless told to here,
    /// since its caller may need to notice damage done after the first read. A
    /// chunk kept is one that passed every check this handle makes, and its
    /// file is not looked at again.
    pub fn remembering_reads(mut self, bytes: usize) -> Self {
        self.read_cache = Some(RefCell::new(ReadCache::new(bytes)));
        self
    }

    /// How many chunks this handle has fetched from the repository. A chunk it
    /// still remembered is not counted (see [`GitStore::remembering_reads`]),
    /// and nor are commits and trees. A manifest read through
    /// [`ChunkStore::get`] is.
    ///
    /// With [`GitStore::chunks_written`], a measure of an operation's cost that
    /// is the same on every machine.
    pub fn chunks_read(&self) -> u64 {
        self.chunks_read.get()
    }

    /// How many chunks this handle has been given to store, one that the
    /// repository already had included.
    pub fn chunks_written(&self) -> u64 {
        self.chunks_written.get()
    }

    /// Open the git repository that **encloses** `path`, discovering it by
    /// walking up parent directories (git's `git -C <path>` ergonomics), with
    /// default options. See [`Self::open_discovering_with`].
    pub fn open_discovering(path: &Path) -> Result<Self, StoreError> {
        Self::open_discovering_with(path, GitStoreOptions::default())
    }

    /// Open the git repository that encloses `path`, discovering it by walking
    /// up parent directories, then opening it with the **same** reduced-trust
    /// isolated options as every other open (ADR-0034).
    ///
    /// If `path` is itself a repository it opens immediately (no walking);
    /// otherwise the walk climbs parents until one is a repository, stopping
    /// at the filesystem root and honouring `GIT_CEILING_DIRECTORIES`. When no
    /// repository is found up to that boundary the error is
    /// [`StoreError::NotARepository`], naming the starting path and pointing at
    /// `acetone init`.
    ///
    /// Discovery changes only *which* directory is opened, never the trust or
    /// config posture: the located directory is opened through
    /// [`Self::open_with`], so a repository reached by walking up is treated
    /// exactly as one named explicitly — its config, hooks and external
    /// commands are still never loaded or run.
    pub fn open_discovering_with(
        path: &Path,
        options: GitStoreOptions,
    ) -> Result<Self, StoreError> {
        let discovered = Self::discover_repository(path)?;
        Self::open_with(&discovered, options)
    }

    /// The reduced-trust open options applied to **every** repository this
    /// store opens (see the module docs). Isolated config, trust pinned to
    /// [`gix::sec::Trust::Reduced`]; discovery never relaxes this posture.
    pub(crate) fn isolated_open_options() -> gix::open::Options {
        // Isolated (no ambient config) means gix has no committer identity for
        // reflog entries. Bare acetone repositories never log ref updates, but a
        // co-tenant graph lives in the user's *non-bare* repository where
        // `core.logAllRefUpdates` is on, so every acetone ref move writes a
        // reflog — which needs a committer or fails `MissingCommitter`
        // (ADR-0050). Inject acetone's own fixed identity so those reflog
        // entries are stamped consistently and independently of the user's git
        // config. These are identity *strings* only — no programs or paths — so
        // they do not weaken the reduced-trust posture. Overrides win over the
        // repository's own config.
        gix::open::Options::isolated()
            .with(gix::sec::Trust::Reduced)
            .config_overrides(Self::CONFIG_OVERRIDES)
    }

    const CONFIG_OVERRIDES: [&'static str; 3] = [
        "committer.name=acetone",
        "committer.email=acetone@acetone.invalid",
        // Never follow `refs/replace/*`, whatever the repository's own
        // config says: a read of an object must return that object.
        // gix does not re-hash what it reads, so `gc` would otherwise
        // pack the replacement's bytes under the original's id and
        // then prune the original.
        "core.useReplaceRefs=false",
    ];

    /// How many bytes may be allocated to read one object. For a delta, gix
    /// counts the largest object on its chain twice, and every delta on it.
    /// Consolidation writes no chain that needs more. One that another tool
    /// wrote may, and is refused: without a bound, a crafted pack could ask for
    /// any amount.
    pub(crate) fn read_limit(&self) -> u64 {
        self.max_chunk_size
            .saturating_mul(LARGE_READ_FACTOR)
            .clamp(REDUCED_TRUST_LIMIT, 1 << 40)
    }

    /// This repository opened with room for the largest object it may hold,
    /// which for [`DEFAULT_MAX_CHUNK_SIZE`] is more than gix allows a repository
    /// opened with reduced trust. Only for an object whose header says it is
    /// within the cap.
    fn large_objects(&self) -> Result<&gix::Repository, StoreError> {
        if let Some(repo) = self.large.get() {
            return Ok(repo);
        }
        let limit = format!("gitoxide.objects.allocLimit={}", self.read_limit());
        let options = Self::isolated_open_options()
            .config_overrides(Self::CONFIG_OVERRIDES.into_iter().chain([limit.as_str()]));
        let repo = gix::open_opts(self.repo.path(), options)
            .map_err(|e| StoreError::backend("opening repository", e))?;
        Ok(self.large.get_or_init(|| repo))
    }

    /// Walk up from `path` to the nearest enclosing git repository and return
    /// the directory the caller should open (the worktree root when there is
    /// one, otherwise the git dir — so a bare acetone repository resolves to
    /// itself and a linked worktree to its work tree, matching what a user
    /// passing that path directly would open).
    ///
    /// Uses `gix::discover::upwards`, which performs the upward walk — bounded
    /// by the filesystem root and by `GIT_CEILING_DIRECTORIES` — but crucially
    /// does **not** open the repository; the caller opens the returned path
    /// through the one reduced-trust [`Self::open_with`] path, so the isolated
    /// posture is preserved verbatim (ADR-0034). Trust computation is skipped
    /// (`TrustPolicy::Assume(Reduced)`) because the store pins reduced trust
    /// regardless of ownership, and non-matching ceiling directories are
    /// ignored rather than treated as an error, matching git.
    fn discover_repository(path: &Path) -> Result<PathBuf, StoreError> {
        use gix::discover::upwards::{Error as DiscoverError, Options, TrustPolicy};

        let options = Options {
            // We open with our own isolated Reduced options regardless of the
            // discovered directory's ownership, so skip the ownership syscalls
            // and just assume Reduced; the returned trust value is ignored.
            trust: TrustPolicy::Assume(gix::sec::Trust::Reduced),
            // Git treats ceiling dirs that don't prefix the search path as
            // ineffective, not an error; match that for compatibility.
            match_ceiling_dir_or_error: false,
            ..Default::default()
        }
        // Reads GIT_CEILING_DIRECTORIES (colon/`;`-separated absolute paths).
        .apply_environment();

        // Discover from an absolute start path. Given a relative start (e.g.
        // the `--repo .` default), gix 0.90 shortens any repository it reaches
        // by an absolute path, and that code has a debug-build assertion that
        // the repository is named `.git` — which acetone's bare repositories
        // are not — so it panics. An absolute start never reaches it; gix
        // still normalises the path internally, so semantics are unchanged.
        let start = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        };

        let error = match gix::discover::upwards_opts(&start, options) {
            Ok((repo_path, _trust)) => {
                let (git_dir, worktree) = repo_path.into_repository_and_work_tree_directories();
                return Ok(worktree.unwrap_or(git_dir));
            }
            Err(error) => error,
        };
        match error.downcast_any_ref::<DiscoverError>() {
            // "Nothing found up to the boundary" is the clear, actionable
            // failure; other discovery errors (a path that does not exist or
            // is unreadable, or the cwd being unobtainable) are genuine
            // environmental faults reported as-is.
            Some(
                DiscoverError::NoGitRepository { .. }
                | DiscoverError::NoGitRepositoryWithinCeiling { .. }
                | DiscoverError::NoGitRepositoryWithinFs { .. },
            ) => Err(StoreError::NotARepository {
                start: path.to_path_buf(),
            }),
            _ => Err(StoreError::backend("discovering repository", error)),
        }
    }

    /// The repository's common git directory (shared by all worktrees,
    /// like refs). Repository-wide coordination — e.g. the store's
    /// millisecond-scale `acetone-refs.lock` — belongs here.
    pub fn common_dir(&self) -> &Path {
        self.repo.common_dir()
    }

    /// This worktree's own git directory. For a linked worktree this is
    /// `<common>/worktrees/<id>`; for a repository with no linked
    /// worktrees it coincides with [`common_dir`](Self::common_dir).
    /// Per-worktree coordination — the single-writer lock (ADR-0014) —
    /// belongs here so writers in different worktrees are independent.
    pub fn git_dir(&self) -> &Path {
        self.repo.path()
    }

    /// The names of the remotes the repository's configuration holds. A name
    /// may contain `/`, so a remote-tracking ref does not say by itself where
    /// its remote's name ends.
    ///
    /// Read past the trust filter, which hides a repository's own remotes at
    /// the reduced trust acetone opens with. Compare the names with ref names
    /// and do nothing else with them: the configuration is untrusted.
    pub fn remote_names(&self) -> Vec<String> {
        self.repo
            .config_snapshot()
            .plumbing()
            .sections_by_name("remote")
            .into_iter()
            .flatten()
            .filter_map(|section| section.header().subsection_name())
            .map(|name| name.to_string())
            .collect()
    }

    /// The commit the current-branch `pointer` resolves to, whether it is on a
    /// branch (its tip) or **detached** (the commit directly). `None` only when
    /// there is no such commit — an unborn branch, or an absent pointer. Unlike
    /// [`read_head`], which reports the symbolic *ref name* (and so yields
    /// `None` for a detached pointer), this peels the pointer to an object, so a
    /// worktree checked out at a detached commit still resolves to its commit
    /// (acetone-cm9). `pointer` is git `HEAD` (standalone) or a
    /// `refs/acetone/<graph>/HEAD` symref (co-tenant, ADR-0050).
    ///
    /// [`read_head`]: RefStore::read_head
    pub fn head_commit_id(&self, pointer: &str) -> Result<Option<Hash>, StoreError> {
        // git HEAD is not under refs/, so gix reads it. Its branch is then read
        // as the generic pointer's is, so that a branch `read_ref` refuses,
        // such as one that is itself symbolic, is an error here too and not an
        // unborn branch.
        if pointer == "HEAD" {
            let head = self
                .repo
                .head()
                .map_err(|e| StoreError::backend("reading HEAD", e))?;
            return match head.kind {
                gix::head::Kind::Detached { target, .. } => Ok(Some(Hash::from_oid(target))),
                gix::head::Kind::Symbolic(reference) => {
                    self.read_ref(&reference.name.as_bstr().to_string())
                }
                gix::head::Kind::Unborn(_) => Ok(None),
            };
        }
        // Generic named pointer. Resolve it to the commit its current branch
        // points at, distinguishing "no commit" from store damage — unlike a
        // blanket `follow_to_object()` error swallow, which would report a
        // corrupt or cyclic pointer as an empty graph and let `ensure_workspace`
        // bootstrap over real history.
        let full_name = validated_ref_name(pointer)?;
        let reference = self
            .repo
            .try_find_reference(full_name.as_bstr())
            .map_err(|e| StoreError::backend("reading head pointer", e))?;
        match reference {
            // An absent pointer has no current branch.
            None => Ok(None),
            Some(reference) => match reference.target() {
                // Detached: the pointer holds a commit directly.
                gix::refs::TargetRef::Object(oid) => Ok(Some(Hash::from_oid(oid.to_owned()))),
                // Symbolic: resolve the branch tip via `read_ref`, which reports
                // an unborn branch as `Ok(None)` and genuine damage as `Err`.
                gix::refs::TargetRef::Symbolic(name) => self.read_ref(&name.as_bstr().to_string()),
            },
        }
    }

    /// The manifest blob's id inside commit `id`'s tree, resolved **read-only**
    /// — unlike re-`put`ting the manifest bytes (the historical route to this
    /// value), this writes nothing, so read paths (`open`, snapshots, diff,
    /// dirtiness) can resolve a commit's manifest on a read-only filesystem
    /// (acetone-ayq). Content addressing makes the two routes return the same
    /// hash. Unlike the old route this does not fetch the manifest blob, so
    /// its presence is not verified here — a corrupt repository whose tree
    /// names a missing blob surfaces the error at first decode instead.
    ///
    /// `None` when no object `id` exists; a non-commit object errors with
    /// [`StoreError::WrongObjectKind`], as [`CommitStore::read_commit`] does.
    pub fn commit_manifest_id(&self, id: &Hash) -> Result<Option<Hash>, StoreError> {
        let Some(tree_data) = self.commit_root_tree(id)? else {
            return Ok(None);
        };
        let tree = gix::objs::TreeRef::from_bytes(&tree_data, self.repo.object_hash())
            .map_err(|e| StoreError::corrupt("commit tree", reason(&e)))?;
        self.root_manifest_hash(&tree, "commit tree").map(Some)
    }

    /// Whether `id` is a sound commit that holds no graph: its root tree
    /// reads, and has no `.acetone` entry. Such a commit is somebody's code,
    /// not a damaged version of a graph. `false` for anything else, an absent
    /// or unreadable object included, whose own error says what is wrong.
    pub fn is_commit_without_graph(&self, id: &Hash) -> bool {
        let Ok(Some(tree_data)) = self.commit_root_tree(id) else {
            return false;
        };
        gix::objs::TreeRef::from_bytes(&tree_data, self.repo.object_hash())
            .is_ok_and(|tree| tree.entries.iter().all(|e| e.filename != ACETONE_DIR))
    }

    /// The body of commit `id`'s root tree; `None` when no object `id` exists.
    fn commit_root_tree(&self, id: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(header) = self.find_header(id)? else {
            return Ok(None);
        };
        let data = self.read_object_checked(id, &header, gix::object::Kind::Commit, "commit")?;
        let commit = gix::objs::CommitRef::from_bytes(&data, self.repo.object_hash())
            .map_err(|e| StoreError::corrupt("commit object", reason(&e)))?;
        let tree_hash = Hash::from_oid(commit.tree());
        let tree_header = self
            .find_header(&tree_hash)?
            .ok_or_else(|| StoreError::corrupt("commit tree", "tree object is missing"))?;
        self.read_object_checked(&tree_hash, &tree_header, gix::object::Kind::Tree, "tree")
            .map(Some)
    }

    /// Build a workspace tree `{.acetone/: {chunks/: <anchor tree>, manifest:
    /// <blob>}}` — the commit-tree shape minus the root README — and return
    /// its object id (ADR-0023). The `.acetone/chunks/` anchor tree makes
    /// git's reachability walk keep every chunk the manifest references, so
    /// uncommitted working state survives a foreign `git gc` (acetone-huo,
    /// amends ADR-0010). The workspace ref then points at this tree instead of
    /// the bare manifest blob.
    pub fn write_workspace_tree(
        &self,
        manifest: &[u8],
        anchors: &[Hash],
    ) -> Result<Hash, StoreError> {
        self.write_workspace_tree_from(manifest, anchors, None)
    }

    /// [`write_workspace_tree`](Self::write_workspace_tree), also recording
    /// the commit the workspace started from as `.acetone/base` (ADR-0089).
    /// `None` records nothing, which reads back as "not known".
    pub fn write_workspace_tree_from(
        &self,
        manifest: &[u8],
        anchors: &[Hash],
        start: Option<&WorkspaceStart>,
    ) -> Result<Hash, StoreError> {
        let manifest_id = self.write_blob_capped(manifest, "writing workspace manifest")?;
        let mut entries = acetone_entries(manifest_id.oid(), self.write_anchor_tree(anchors)?);
        if let Some(start) = start {
            entries.insert(0, self.write_start_entry(start)?);
        }
        self.write_workspace_root(entries)
    }

    /// [`write_workspace_tree_from`](Self::write_workspace_tree_from) with an
    /// anchor tree that is already in the store.
    pub fn write_workspace_tree_over(
        &self,
        manifest: &[u8],
        anchors: Option<AnchorTree>,
        start: Option<&WorkspaceStart>,
    ) -> Result<Hash, StoreError> {
        let manifest_id = self.write_blob_capped(manifest, "writing workspace manifest")?;
        let mut entries = acetone_entries(manifest_id.oid(), anchors);
        if let Some(start) = start {
            entries.insert(0, self.write_start_entry(start)?);
        }
        self.write_workspace_root(entries)
    }

    /// The manifest and the anchor tree of a commit, or of a workspace tree.
    /// `None` if there is no anchor tree: `version` is a bare manifest blob, or
    /// anchors nothing. Neither is read, so a damaged one is not noticed here.
    pub fn version_anchors(
        &self,
        version: &Hash,
    ) -> Result<Option<(Hash, AnchorTree)>, StoreError> {
        const WHAT: &str = "anchor tree";
        let header = self
            .find_header(version)?
            .ok_or_else(|| StoreError::corrupt(WHAT, "the version is not in the store"))?;
        let root = if header.kind() == gix::object::Kind::Commit {
            let data = self.read_object_checked(version, &header, header.kind(), WHAT)?;
            let commit = gix::objs::CommitRef::from_bytes(&data, self.repo.object_hash())
                .map_err(|e| StoreError::corrupt(WHAT, reason(&e)))?;
            Hash::from_oid(commit.tree())
        } else {
            *version
        };
        let Some(entries) = self.workspace_entries(&root)? else {
            return Ok(None);
        };
        let find = |name: &str| entries.iter().find(|entry| entry.filename == name);
        Ok(match (find(MANIFEST_ENTRY), find(ANCHORS_ENTRY)) {
            (Some(manifest), Some(anchors)) if anchors.mode.is_tree() => {
                Some((Hash::from_oid(manifest.oid), AnchorTree(anchors.oid)))
            }
            _ => None,
        })
    }

    /// `tree` without the chunks in `removed` and with those in `added`,
    /// writing only the shards that change. `None` if `tree` does not hold all
    /// of `removed`, or is not laid out as an anchor tree: it does not anchor
    /// what the caller thinks, and must be built afresh.
    ///
    /// The result is the same tree that building it from the whole list gives.
    /// Each chunk in `added` must be in the store; the others are not looked
    /// at.
    pub fn change_anchor_tree(
        &self,
        tree: AnchorTree,
        removed: &[Hash],
        added: &[Hash],
    ) -> Result<Option<AnchorTree>, StoreError> {
        use gix::objs::tree::{Entry, EntryKind};

        const WHAT: &str = "anchor tree";
        let read = |oid: gix::ObjectId| -> Result<Vec<Entry>, StoreError> {
            let hash = Hash::from_oid(oid);
            let header = self
                .find_header(&hash)?
                .ok_or_else(|| StoreError::corrupt(WHAT, "tree object is missing"))?;
            let data = self.read_object_checked(&hash, &header, gix::object::Kind::Tree, WHAT)?;
            let tree = gix::objs::TreeRef::from_bytes(&data, self.repo.object_hash())
                .map_err(|e| StoreError::corrupt(WHAT, reason(&e)))?;
            Ok(tree.entries.iter().map(|e| (*e).into()).collect())
        };
        // Every name in a well laid out tree is lower-case hexadecimal of one
        // length, so git's order is the order of the names.
        let mut shards: BTreeMap<Vec<u8>, gix::ObjectId> = BTreeMap::new();
        for entry in read(tree.0)? {
            if !entry.mode.is_tree() || entry.filename.len() != 2 {
                return Ok(None);
            }
            shards.insert(entry.filename.into(), entry.oid);
        }

        let mut changes: BTreeMap<String, Vec<(Hash, bool)>> = BTreeMap::new();
        for (hashes, wanted) in [(removed, false), (added, true)] {
            for hash in hashes {
                if wanted {
                    self.check_anchor(hash)?;
                }
                let shard = hash.to_hex()[..2].to_owned();
                changes.entry(shard).or_default().push((*hash, wanted));
            }
        }
        for (shard, changes) in changes {
            let mut entries: BTreeMap<Vec<u8>, gix::ObjectId> = BTreeMap::new();
            if let Some(oid) = shards.get(shard.as_bytes()) {
                for entry in read(*oid)? {
                    if !entry.mode.is_blob() {
                        return Ok(None);
                    }
                    entries.insert(entry.filename.into(), entry.oid);
                }
            }
            for (hash, wanted) in changes {
                let name = hash.to_hex().as_bytes()[2..].to_vec();
                if wanted {
                    entries.insert(name, hash.oid());
                } else if entries.remove(&name).is_none() {
                    return Ok(None);
                }
            }
            if entries.is_empty() {
                shards.remove(shard.as_bytes());
                continue;
            }
            let entries = entries.into_iter().map(|(name, oid)| Entry {
                mode: EntryKind::Blob.into(),
                filename: name.into(),
                oid,
            });
            let shard_id = self.write_anchor_shard(entries.collect())?;
            shards.insert(shard.into_bytes(), shard_id);
        }
        if shards.is_empty() {
            return Ok(None);
        }
        let top = shards.into_iter().map(|(name, oid)| Entry {
            mode: EntryKind::Tree.into(),
            filename: name.into(),
            oid,
        });
        self.write_anchor_top(top.collect()).map(Some)
    }

    /// The commit the workspace at `ref_value` started from: `None` when the
    /// workspace does not say, as one written before ADR-0089 does not.
    pub fn workspace_start(&self, ref_value: &Hash) -> Result<Option<WorkspaceStart>, StoreError> {
        let Some(entries) = self.workspace_entries(ref_value)? else {
            return Ok(None);
        };
        let Some(entry) = entries.iter().find(|entry| entry.filename == START_ENTRY) else {
            return Ok(None);
        };
        let hash = Hash::from_oid(entry.oid);
        let bytes = self.get(&hash)?.ok_or_else(|| {
            StoreError::corrupt("workspace base", format!("the blob {hash} is missing"))
        })?;
        WorkspaceStart::parse(&bytes).map(Some).ok_or_else(|| {
            StoreError::corrupt(
                "workspace base",
                format!("the blob {hash} does not hold a commit hash"),
            )
        })
    }

    /// The workspace tree at `ref_value` with its recorded start replaced and
    /// everything else, the anchors included, reused as it is. `None` when
    /// `ref_value` is a bare manifest blob, which has nowhere to record one.
    pub fn restart_workspace_tree(
        &self,
        ref_value: &Hash,
        start: &WorkspaceStart,
    ) -> Result<Option<Hash>, StoreError> {
        let Some(mut entries) = self.workspace_entries(ref_value)? else {
            return Ok(None);
        };
        entries.retain(|entry| entry.filename != START_ENTRY);
        entries.insert(0, self.write_start_entry(start)?);
        self.write_workspace_root(entries).map(Some)
    }

    fn write_start_entry(
        &self,
        start: &WorkspaceStart,
    ) -> Result<gix::objs::tree::Entry, StoreError> {
        let blob = self.write_blob_capped(start.render().as_bytes(), "writing workspace base")?;
        Ok(gix::objs::tree::Entry {
            mode: gix::objs::tree::EntryKind::Blob.into(),
            filename: START_ENTRY.into(),
            oid: blob.oid(),
        })
    }

    /// The entries of a workspace tree's `.acetone/` directory, or `None` when
    /// `ref_value` is a bare manifest blob (a pre-ADR-0023 workspace).
    fn workspace_entries(
        &self,
        ref_value: &Hash,
    ) -> Result<Option<Vec<gix::objs::tree::Entry>>, StoreError> {
        const WHAT: &str = "workspace tree";
        let read = |hash: &Hash| -> Result<Option<Vec<gix::objs::tree::Entry>>, StoreError> {
            let header = self
                .find_header(hash)?
                .ok_or_else(|| StoreError::corrupt(WHAT, "tree object is missing"))?;
            if header.kind() == gix::object::Kind::Blob {
                return Ok(None);
            }
            let data = self.read_object_checked(hash, &header, gix::object::Kind::Tree, WHAT)?;
            let tree = gix::objs::TreeRef::from_bytes(&data, self.repo.object_hash())
                .map_err(|e| StoreError::corrupt(WHAT, reason(&e)))?;
            Ok(Some(tree.entries.iter().map(|e| (*e).into()).collect()))
        };
        let Some(root) = read(ref_value)? else {
            return Ok(None);
        };
        let acetone = root
            .iter()
            .find(|entry| entry.filename == ACETONE_DIR)
            .ok_or_else(|| StoreError::corrupt(WHAT, "no `.acetone` directory in tree"))?;
        read(&Hash::from_oid(acetone.oid))?
            .map(Some)
            .ok_or_else(|| StoreError::corrupt(WHAT, "`.acetone` entry is not a directory"))
    }

    /// Write the root of a workspace tree over its `.acetone/` entries.
    fn write_workspace_root(
        &self,
        acetone_entries: Vec<gix::objs::tree::Entry>,
    ) -> Result<Hash, StoreError> {
        use gix::objs::tree::{Entry, EntryKind};

        let acetone_oid = self.write_git_object(
            &gix::objs::Tree {
                entries: acetone_entries,
            },
            "writing .acetone subtree",
        )?;
        let entries = vec![Entry {
            mode: EntryKind::Tree.into(),
            filename: ACETONE_DIR.into(),
            oid: acetone_oid,
        }];
        let tree_id =
            self.write_git_object(&gix::objs::Tree { entries }, "writing workspace tree")?;
        Ok(Hash::from_oid(tree_id))
    }

    /// Force `name` to point at `new`, whatever it holds now (creating it if
    /// absent). Unlike [`RefStore::write_ref`], this is an unconditional
    /// overwrite — the `RefStore` trait deliberately offers no such operation
    /// (its contract is compare-and-swap only). It exists for the
    /// linked-worktree durability anchor (ADR-0044), a ref that merely follows
    /// the workspace tree and whose sole writer already holds the per-worktree
    /// single-writer lock, so there is no value to compare against.
    ///
    /// Serialised with the other acetone ref writers through the same
    /// common-dir marker lock as [`RefStore::write_ref`].
    pub fn overwrite_ref(&self, name: &str, new: &Hash) -> Result<(), StoreError> {
        use gix::refs::Target;
        use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

        let full_name = validated_ref_name(name)?;
        let _writer_guard = gix::lock::Marker::acquire_to_hold_resource(
            self.repo.common_dir().join("acetone-refs"),
            gix::lock::acquire::Fail::AfterDurationWithBackoff(std::time::Duration::from_secs(5)),
            None,
            0,
        )
        .map_err(|e| StoreError::backend("locking refs for overwrite", e))?;
        let edit = RefEdit {
            change: Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: false,
                    message: "acetone: overwrite_ref".into(),
                },
                expected: PreviousValue::Any,
                new: Target::Object(new.oid()),
            },
            name: full_name,
            deref: false,
        };
        self.repo
            .edit_reference(edit)
            .map_err(|e| map_ref_edit_error(name, e))?;
        Ok(())
    }

    /// Peel annotated-tag indirection: follow tag objects from `id` until
    /// the current id no longer names a tag object present in the store, and
    /// return that id (git's `<rev>^{}`). Identity for anything that is
    /// *not* a present tag object — a commit, tree, blob or absent id peels
    /// to itself — so the caller reads the result and gets ordinary
    /// absence/kind handling from that read. Errors only when a tag object
    /// exists but does not decode (or exceeds the size cap), or the chain
    /// reaches [`MAX_TAG_PEEL_DEPTH`] levels (the deepest resolvable chain
    /// is one less). Read-only; used by `fsck` to
    /// verify the commit behind an annotated tag (acetone-8t3).
    pub fn peel_tag(&self, id: &Hash) -> Result<Hash, StoreError> {
        let mut current = *id;
        for _ in 0..MAX_TAG_PEEL_DEPTH {
            let Some(header) = self.find_header(&current)? else {
                return Ok(current);
            };
            if header.kind() != gix::object::Kind::Tag {
                return Ok(current);
            }
            let data =
                self.read_object_checked(&current, &header, gix::object::Kind::Tag, "tag")?;
            let tag = gix::objs::TagRef::from_bytes(&data, self.repo.object_hash())
                .map_err(|e| StoreError::corrupt("tag object", reason(&e)))?;
            current = Hash::from_oid(tag.target());
        }
        Err(StoreError::corrupt(
            "tag object",
            format!("annotated tag chain exceeds {MAX_TAG_PEEL_DEPTH} levels"),
        ))
    }

    /// The commits whose hash starts with the hex digits `prefix`, in either
    /// case, in hash order. An annotated tag's hash stands for the commit
    /// underneath. Other objects are passed over.
    ///
    /// Git's rule for a short hash: at least four digits. Anything else that
    /// cannot begin a hash here (fewer digits, as many as a whole hash or more,
    /// another character) begins none.
    pub fn commits_with_prefix(&self, prefix: &str) -> Result<Vec<Hash>, StoreError> {
        let digits = self.repo.object_hash().len_in_hex();
        if !(gix::hash::Prefix::MIN_HEX_LEN..digits).contains(&prefix.len()) {
            return Ok(Vec::new());
        }
        // Not `Prefix::from_hex`, which guesses the kind of hash from the
        // length: in a SHA-256 repository it would miss every loose object.
        let Ok(start) = gix::ObjectId::from_hex(format!("{prefix:0<digits$}").as_bytes()) else {
            return Ok(Vec::new());
        };
        let prefix = gix::hash::Prefix::new(&start, prefix.len())
            .map_err(|e| StoreError::backend("reading a short hash", e))?;
        let mut objects = std::collections::HashSet::new();
        self.repo
            .objects
            .lookup_prefix(prefix, Some(&mut objects))
            .map_err(|e| StoreError::backend("looking up a short hash", e))?;
        let mut commits = BTreeSet::new();
        for object in objects {
            let peeled = self.peel_tag(&Hash::from_oid(object))?;
            if self
                .find_header(&peeled)?
                .is_some_and(|header| header.kind() == gix::object::Kind::Commit)
            {
                commits.insert(peeled);
            }
        }
        Ok(commits.into_iter().collect())
    }

    /// Read the annotated-tag object at `id`, or `None` when no object with
    /// that address exists **or** the object is not a tag (a commit, tree or
    /// blob) — so callers can probe "is this a tag?" and fall through to
    /// ordinary handling of whatever it actually is. Errors only when a tag
    /// object exists but does not decode (or exceeds the size cap), or its
    /// tagger signature is unparsable. The complement of [`Self::peel_tag`]:
    /// this returns one link of the chain with its metadata, `peel_tag`
    /// returns the chain's end without any.
    ///
    /// `signed` covers every signature format git produces: PGP
    /// (`gpg.format=openpgp`), **SSH** (`gpg.format=ssh`) and
    /// **X.509/S-MIME** (`gpg.format=x509`). gix splits the last such block
    /// off the message; [`message_has_signature_block`] detects any it
    /// leaves there.
    pub fn read_tag(&self, id: &Hash) -> Result<Option<TagObject>, StoreError> {
        let Some(header) = self.find_header(id)? else {
            return Ok(None);
        };
        if header.kind() != gix::object::Kind::Tag {
            return Ok(None);
        }
        let data = self.read_object_checked(id, &header, gix::object::Kind::Tag, "tag")?;
        let tag = gix::objs::TagRef::from_bytes(&data, self.repo.object_hash())
            .map_err(|e| StoreError::corrupt("tag object", reason(&e)))?;
        let tagger = tag
            .tagger()
            .map_err(|e| StoreError::corrupt("tag tagger", reason(&e)))?
            .map(|sig| identity_from_ref(sig, "tag tagger"))
            .transpose()?;
        let message = String::from_utf8_lossy(tag.message).into_owned();
        let signed = tag.signature.is_some() || message_has_signature_block(&message);
        Ok(Some(TagObject {
            target: Hash::from_oid(tag.target()),
            name: String::from_utf8_lossy(tag.name).into_owned(),
            tagger,
            message,
            signed,
        }))
    }

    /// Write a fresh **annotated tag object**: `name` and `message` as
    /// given, tagger stamped *now* with the supplied identity (the same
    /// validation and clock as commit signatures), pointing at `target`,
    /// whose kind is read from the store — so `target` must already exist
    /// ([`StoreError::Corrupt`] otherwise, mirroring [`Self::rewrite_tag`]).
    /// Object creation only: the caller writes the ref that makes the tag
    /// reachable, so a failed ref step leaves nothing but a harmless
    /// unreachable object. Acetone never *creates* signed tags (ADR-0059 —
    /// `migrate` could not rewrite them; git is the escape hatch), so a
    /// message carrying a signature block is refused
    /// ([`StoreError::SignedTagCreation`]) rather than written as a lie.
    pub fn create_tag(
        &self,
        name: &str,
        target: &Hash,
        message: &str,
        tagger: &crate::store::Signature,
    ) -> Result<Hash, StoreError> {
        if message_has_signature_block(message) {
            return Err(StoreError::SignedTagCreation {
                name: name.to_owned(),
            });
        }
        let target_header = self.find_header(target)?.ok_or_else(|| {
            StoreError::corrupt("tag target", "target object is absent from the store")
        })?;
        let body = message.trim_end();
        if body.is_empty() {
            return Err(StoreError::Corrupt {
                context: "tag message",
                reason: "tag message must not be empty".into(),
            });
        }
        let tag_object = gix::objs::Tag {
            target: target.oid(),
            target_kind: target_header.kind(),
            name: name.into(),
            tagger: Some(git_signature(tagger)?),
            message: format!("{body}\n").into(),
            signature: None,
        };
        let tag_id = self.write_git_object(&tag_object, "writing tag")?;
        Ok(Hash::from_oid(tag_id))
    }

    /// Rewrite one annotated tag for a history migration (`acetone
    /// migrate`): write a **new** tag object that preserves `tag`'s name,
    /// tagger (identity **and** timestamp) and message verbatim but points
    /// at `new_target` — the already-rewritten commit (or, for a nested
    /// tag, the already-rewritten inner tag). The target's kind is read
    /// from the store, so `new_target` must already exist. A signed tag is
    /// refused ([`StoreError::SignedTag`]): the rewritten bytes could never
    /// carry the original signature, and dropping it silently is forbidden.
    /// The check mirrors [`Self::read_tag`]'s detection — the `signed` flag
    /// *and* an independent scan of the message for signature blocks — so
    /// even a hand-built [`TagObject`] cannot smuggle a signed message past
    /// the door.
    pub fn rewrite_tag(&self, tag: &TagObject, new_target: &Hash) -> Result<Hash, StoreError> {
        if tag.signed || message_has_signature_block(&tag.message) {
            return Err(StoreError::SignedTag {
                name: tag.name.clone(),
            });
        }
        let target_header = self.find_header(new_target)?.ok_or_else(|| {
            StoreError::corrupt(
                "rewritten tag target",
                "target object is absent from the store",
            )
        })?;
        let tagger = tag.tagger.as_ref().map(git_identity).transpose()?;
        let tag_object = gix::objs::Tag {
            target: new_target.oid(),
            target_kind: target_header.kind(),
            name: tag.name.as_str().into(),
            tagger,
            message: tag.message.as_str().into(),
            signature: None,
        };
        let tag_id = self.write_git_object(&tag_object, "writing rewritten tag")?;
        Ok(Hash::from_oid(tag_id))
    }

    /// Apply a batch of compare-and-swap ref updates as **one** ref
    /// transaction. Every swing's precondition is checked (under the same
    /// store-level writer lock as [`RefStore::write_ref`], and gix then
    /// prepares every per-ref lock) before any ref moves, so a failed
    /// precondition — or any prepare failure — moves **nothing**: against
    /// concurrent writers the batch is all-or-nothing. What this cannot
    /// promise is crash-atomicity of the final commit step: git's file
    /// backend applies the prepared edits one ref-file at a time, so a
    /// process death in that window can leave a strict subset applied.
    /// Callers needing crash recovery must journal the batch first — see
    /// `acetone migrate`'s journalled swing.
    ///
    /// An empty batch is a no-op.
    pub fn write_refs_atomic(&self, swings: &[RefSwing]) -> Result<(), StoreError> {
        use gix::refs::Target;
        use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

        if swings.is_empty() {
            return Ok(());
        }
        // Validate every name before taking any lock.
        let names: Vec<gix::refs::FullName> = swings
            .iter()
            .map(|s| validated_ref_name(&s.name))
            .collect::<Result<_, _>>()?;
        // Serialise with the other acetone ref writers (see `write_ref` for
        // why gix's own preconditions are not enough on their own).
        let _writer_guard = gix::lock::Marker::acquire_to_hold_resource(
            self.repo.common_dir().join("acetone-refs"),
            gix::lock::acquire::Fail::AfterDurationWithBackoff(std::time::Duration::from_secs(5)),
            None,
            0,
        )
        .map_err(|e| StoreError::backend("locking refs for batched update", e))?;
        let mut edits = Vec::with_capacity(swings.len());
        for (swing, full_name) in swings.iter().zip(names) {
            // Enforce the create-CAS contract here, like `write_ref`: gix's
            // `MustNotExist` treats a value-equal edit as a no-op success.
            if swing.expected.is_none() && self.read_ref(&swing.name)?.is_some() {
                return Err(StoreError::CasFailed {
                    name: swing.name.clone(),
                });
            }
            let precondition = match &swing.expected {
                None => PreviousValue::MustNotExist,
                Some(hash) => PreviousValue::MustExistAndMatch(Target::Object(hash.oid())),
            };
            edits.push(RefEdit {
                change: Change::Update {
                    log: LogChange {
                        mode: RefLog::AndReference,
                        force_create_reflog: false,
                        message: "acetone: write_refs_atomic".into(),
                    },
                    expected: precondition,
                    new: Target::Object(swing.new.oid()),
                },
                name: full_name,
                deref: false,
            });
        }
        self.repo
            .edit_references(edits)
            .map_err(map_batch_ref_edit_error)?;
        Ok(())
    }

    /// All **symbolic** refs whose full name starts with `prefix` (itself
    /// under `refs/`), as `(full name, immediate target name)` pairs in name
    /// order — the complement of [`RefStore::list_refs`], which lists only
    /// direct refs. `fsck` enumerates these so a symbolic workspace, branch
    /// or tag ref is resolved and verified (or named as unverifiable)
    /// rather than silently skipped (acetone-5lo).
    pub fn list_symbolic_refs(&self, prefix: &str) -> Result<Vec<(String, String)>, StoreError> {
        if !prefix.starts_with("refs/") {
            return Err(StoreError::InvalidRefName {
                name: prefix.to_owned(),
                reason: "ref prefixes must be full names under refs/".into(),
            });
        }
        let platform = self
            .repo
            .references()
            .map_err(|e| StoreError::backend("listing symbolic refs", e))?;
        let iter = platform
            .prefixed(prefix)
            .map_err(|e| StoreError::backend("listing symbolic refs", e))?;
        let mut out = Vec::new();
        for reference in iter {
            let reference = reference.map_err(|e| {
                StoreError::backend("listing symbolic refs", std::io::Error::other(e))
            })?;
            if let gix::refs::TargetRef::Symbolic(target) = reference.target() {
                out.push((
                    reference.name().as_bstr().to_string(),
                    target.as_bstr().to_string(),
                ));
            }
        }
        out.sort();
        Ok(out)
    }

    /// Every ref whose full name starts with `prefix`, those that cannot be read
    /// included. [`RefStore::list_refs`] fails at the first of them.
    pub fn list_every_ref(&self, prefix: &str) -> Result<ListedRefs, StoreError> {
        const WHAT: &str = "listing refs";
        let platform = self
            .repo
            .references()
            .map_err(|e| StoreError::backend(WHAT, e))?;
        let refs = platform
            .prefixed(prefix)
            .map_err(|e| StoreError::backend(WHAT, e))?;
        let mut listed = ListedRefs::default();
        for reference in refs {
            let reference = match reference {
                Ok(reference) => reference,
                Err(e) => {
                    let at = e.downcast_any_ref::<gix::refs::file::find::ReferenceDecode>();
                    // Relative to this worktree's git directory, so a shared one
                    // can start with `../..`.
                    let path = at.map(|at| at.relative_path.to_string_lossy().replace('\\', "/"));
                    let name = path
                        .as_deref()
                        .and_then(|path| path.find(prefix).map(|start| &path[start..]))
                        .unwrap_or(prefix)
                        .to_owned();
                    let why = StoreError::backend(WHAT, std::io::Error::other(e));
                    listed.unreadable.push((name, why));
                    continue;
                }
            };
            let name = reference.name().as_bstr().to_string();
            match reference.target() {
                gix::refs::TargetRef::Object(oid) => {
                    listed.direct.push((name, Hash::from_oid(oid.to_owned())));
                }
                gix::refs::TargetRef::Symbolic(target) => {
                    listed.symbolic.push((name, target.as_bstr().to_string()));
                }
            }
        }
        listed.direct.sort();
        listed.symbolic.sort();
        Ok(listed)
    }

    /// Resolve `name` through any chain of symbolic refs to the object id it
    /// ultimately names. A direct ref resolves to its own target (identity);
    /// `Ok(None)` when `name` — or the ref a symbolic chain ends at — does
    /// not exist (an absent ref, or a dangling/unborn symref). A chain that
    /// reaches [`MAX_SYMREF_DEPTH`] hops (which includes every on-disk
    /// cycle; the deepest resolvable chain is one less) is a
    /// [`StoreError::Corrupt`].
    pub fn resolve_symref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        let mut current = validated_ref_name(name)?;
        for _ in 0..MAX_SYMREF_DEPTH {
            let reference = self
                .repo
                .try_find_reference(current.as_bstr())
                .map_err(|e| StoreError::backend("resolving symbolic ref", e))?;
            match reference {
                None => return Ok(None),
                Some(reference) => match reference.target() {
                    gix::refs::TargetRef::Object(oid) => {
                        return Ok(Some(Hash::from_oid(oid.to_owned())));
                    }
                    gix::refs::TargetRef::Symbolic(target) => current = target.to_owned(),
                },
            }
        }
        Err(StoreError::corrupt(
            "symbolic ref",
            format!(
                "chain from {name:?} exceeds {MAX_SYMREF_DEPTH} levels (a cycle, or hostile nesting)"
            ),
        ))
    }

    /// Resolve the manifest blob a workspace ref points at. The ref value is
    /// either a workspace tree (huo) whose `.acetone/manifest` entry is the
    /// blob (ADR-0023), or — for a pre-huo workspace — the manifest blob
    /// directly. Lets the graph layer read a workspace uniformly across the
    /// migration.
    pub fn workspace_manifest_hash(&self, ref_value: &Hash) -> Result<Hash, StoreError> {
        let header = self.find_header(ref_value)?.ok_or_else(|| {
            StoreError::corrupt(
                "workspace ref",
                "referenced object is absent from the store",
            )
        })?;
        match header.kind() {
            gix::object::Kind::Blob => Ok(*ref_value),
            gix::object::Kind::Tree => {
                let data = self.read_object_checked(
                    ref_value,
                    &header,
                    gix::object::Kind::Tree,
                    "workspace tree",
                )?;
                let tree = gix::objs::TreeRef::from_bytes(&data, self.repo.object_hash())
                    .map_err(|e| StoreError::corrupt("workspace tree", reason(&e)))?;
                self.root_manifest_hash(&tree, "workspace tree")
            }
            other => Err(StoreError::corrupt(
                "workspace ref",
                format!("unexpected object kind {other:?}"),
            )),
        }
    }

    /// Write one blob, enforcing the size cap; `what` names the blob's
    /// role in error context.
    fn write_blob_capped(&self, data: &[u8], what: &'static str) -> Result<Hash, StoreError> {
        let size = data.len() as u64;
        if size > self.max_chunk_size {
            return Err(StoreError::ObjectTooLarge {
                size,
                limit: self.max_chunk_size,
            });
        }
        let blob = gix::objs::BlobRef { data };
        self.write_git_object(&blob, what).map(Hash::from_oid)
    }

    /// Write one object of any kind, unless it is stored already.
    ///
    /// A stored loose object is touched, so that a concurrent `gc` sees it is
    /// wanted again (ADR-0095); if it is already gone, it is written anew.
    fn write_git_object(
        &self,
        object: &dyn gix::objs::WriteTo,
        what: &'static str,
    ) -> Result<gix::ObjectId, StoreError> {
        use gix::objs::{Exists as _, Write as _};

        let kind = object.kind();
        let mut data = Vec::new();
        object
            .write_to(&mut data)
            .map_err(|e| StoreError::backend(what, e))?;
        let oid = gix::objs::compute_hash(self.object_hash(), kind, &data)
            .map_err(|e| StoreError::backend(what, e))?;
        let refused = match crate::expire::touch(&self.loose_path(&oid), || {}) {
            Ok(()) => return Ok(oid),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.is_packed_now(&oid)? {
                    return Ok(oid);
                }
                false
            }
            // Another user's object, say, or a read-only disk.
            Err(_) => true,
        };
        // A new copy replaces one that could not be touched. Where that is
        // refused too, no `gc` run by this user can delete the old one.
        match self.repo.objects.write_buf_with_known_id(kind, &data, oid) {
            Err(_) if refused && self.repo.objects.exists(&oid) => Ok(oid),
            written => written.map_err(|e| StoreError::backend(what, e)),
        }
    }

    /// Whether some pack, or an alternate object store, holds `oid` now.
    ///
    /// A handle keeps using a pack index it has loaded after the pack is
    /// deleted, which is fine for reading but not for deciding not to write.
    /// So this asks a handle of its own, opened anew when the pack directory
    /// has changed.
    fn is_packed_now(&self, oid: &gix::oid) -> Result<bool, StoreError> {
        use gix::objs::Exists as _;

        let objects = self.objects_dir();
        let changed = std::fs::metadata(objects.join("pack"))
            .and_then(|meta| meta.modified())
            .ok();
        let mut packs = self.packs.borrow_mut();
        if !matches!(&*packs, Some((at, _)) if *at == changed) {
            let odb =
                gix::odb::at_opts(objects, self.object_hash(), Vec::new(), Default::default())
                    .map_err(|e| StoreError::backend("opening the object store", e))?;
            *packs = Some((changed, odb));
        }
        Ok(packs.as_ref().is_some_and(|(_, odb)| odb.exists(oid)))
    }

    /// Whether ANY worktree of this repository — the current one, every
    /// linked one, and (when running from a linked worktree) the main one —
    /// carries a ref of one of the given names (acetone-zavr.9). Per-worktree
    /// refs (`refs/worktree/*`) are invisible across worktree boundaries
    /// through a single ref store, so guards that must detect another
    /// worktree's state scan them all — the consolidation enumeration's
    /// pattern, at the same reduced-trust posture (ADR-0034). Read errors
    /// propagate (a guard must not fail open on a damaged ref); a worktree
    /// whose checkout was deleted still scans (its admin dir holds the
    /// refs).
    pub fn any_worktree_has_ref(&self, names: &[&str]) -> Result<bool, StoreError> {
        let check = |wt_repo: &gix::Repository| -> Result<bool, StoreError> {
            for name in names {
                if wt_repo
                    .try_find_reference(*name)
                    .map_err(|e| StoreError::backend("probing worktree ref", e))?
                    .is_some()
                {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        if check(&self.repo)? {
            return Ok(true);
        }
        for proxy in self
            .repo
            .worktrees()
            .map_err(|e| StoreError::backend("listing worktrees", e))?
        {
            let wt_repo = proxy
                .into_repo_with_possibly_inaccessible_worktree()
                .map_err(|e| StoreError::backend("opening worktree", e))?;
            if check(&wt_repo)? {
                return Ok(true);
            }
        }
        if self.repo.common_dir() != self.repo.git_dir() {
            let main = gix::open_opts(self.repo.common_dir(), Self::isolated_open_options())
                .map_err(|e| StoreError::backend("opening main worktree", e))?;
            if check(&main)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The other worktrees of this repository whose `HEAD` names the branch
    /// `full_name`, as paths to show a user. A linked worktree counts whether
    /// or not its directory still exists, as it does for git, until
    /// `git worktree prune` forgets it.
    ///
    /// A bare repository's `HEAD` always names some branch, so it counts only
    /// if `bare_workspace_ref` exists there: acetone has then written a
    /// workspace in it, and it is a working copy like any other.
    pub fn other_worktrees_on(
        &self,
        full_name: &str,
        bare_workspace_ref: &str,
    ) -> Result<Vec<PathBuf>, StoreError> {
        // A guard must not fail open, so a damaged entry is an error. It is
        // somebody else's, so the error says which, and how to mend it. Only a
        // linked worktree may be deleted: the main one can hold the repository.
        let damaged = |shown: &Path, linked: bool, e: &dyn std::fmt::Display| {
            let or_delete = if linked {
                ", or if it is not needed delete its directory and run `git worktree prune`"
            } else {
                ""
            };
            StoreError::corrupt(
                "another worktree",
                format!(
                    "cannot tell which branch the worktree at {} has checked out: {} (repair \
                     its HEAD{or_delete})",
                    shown.display(),
                    reason(&e)
                ),
            )
        };
        let on_branch =
            |repo: &gix::Repository, shown: &Path, linked: bool| -> Result<bool, StoreError> {
                let head = repo.head().map_err(|e| damaged(shown, linked, &e))?;
                Ok(head
                    .referent_name()
                    .is_some_and(|name| name.as_bstr() == full_name))
            };
        let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let same = |a: &Path, b: &Path| real(a) == real(b);
        let mut found = Vec::new();
        if !same(self.repo.common_dir(), self.repo.git_dir()) {
            let main = gix::open_opts(self.repo.common_dir(), Self::isolated_open_options())
                .map_err(|e| StoreError::backend("opening main worktree", e))?;
            // Not `workdir()`: that is `None` too for a checkout whose git
            // directory is not called `.git` (`--separate-git-dir`).
            let in_use = !main.is_bare()
                || main
                    .try_find_reference(bare_workspace_ref)
                    .map_err(|e| StoreError::backend("probing worktree ref", e))?
                    .is_some();
            let shown = real(main.workdir().unwrap_or(main.git_dir()));
            if in_use && on_branch(&main, &shown, false)? {
                found.push(shown);
            }
        }
        for proxy in self
            .repo
            .worktrees()
            .map_err(|e| StoreError::backend("listing worktrees", e))?
        {
            if same(proxy.git_dir(), self.repo.git_dir()) {
                continue;
            }
            let shown = proxy
                .base()
                .unwrap_or_else(|_| proxy.git_dir().to_path_buf());
            let worktree = proxy
                .into_repo_with_possibly_inaccessible_worktree()
                .map_err(|e| damaged(&shown, true, &e))?;
            if on_branch(&worktree, &shown, true)? {
                found.push(shown);
            }
        }
        Ok(found)
    }

    /// The other worktrees of this repository, the main one first, each with a
    /// handle that reads its private refs and `HEAD`. A linked worktree counts
    /// whether or not its directory still exists, until `git worktree prune`
    /// forgets it.
    pub fn other_worktrees(&self) -> Result<Vec<OtherWorktree>, StoreError> {
        let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let same = |a: &Path, b: &Path| real(a) == real(b);
        let mut found = Vec::new();
        if !same(self.repo.common_dir(), self.repo.git_dir()) {
            let main = gix::open_opts(self.repo.common_dir(), Self::isolated_open_options())
                .map_err(|e| StoreError::backend("opening main worktree", e));
            found.push(OtherWorktree {
                name: "main-worktree".to_owned(),
                store: main.map(|repo| self.handle_on(repo)),
            });
        }
        for proxy in self
            .repo
            .worktrees()
            .map_err(|e| StoreError::backend("listing worktrees", e))?
        {
            if same(proxy.git_dir(), self.repo.git_dir()) {
                continue;
            }
            let id = proxy.git_dir().file_name().unwrap_or_default();
            let name = format!("worktrees/{}", id.to_string_lossy());
            let linked = proxy
                .into_repo_with_possibly_inaccessible_worktree()
                .map_err(|e| StoreError::backend("opening worktree", e));
            found.push(OtherWorktree {
                name,
                store: linked.map(|repo| self.handle_on(repo)),
            });
        }
        Ok(found)
    }

    /// The other worktrees of this repository that hold any ref in `names`, as
    /// paths to show a user, each with the names it holds, the main one first.
    /// A linked worktree counts whether or not its directory still exists,
    /// until `git worktree prune` forgets it. One that cannot be read is an
    /// error, so that a guard built on this does not fail open.
    pub fn other_worktrees_with_ref(
        &self,
        names: &[&str],
    ) -> Result<Vec<(PathBuf, Vec<String>)>, StoreError> {
        let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let same = |a: &Path, b: &Path| real(a) == real(b);
        let unreadable = |shown: &Path, e: &dyn std::fmt::Display| {
            StoreError::corrupt(
                "another worktree",
                format!(
                    "cannot read the worktree at {}: {}",
                    shown.display(),
                    reason(&e)
                ),
            )
        };
        let mut found = Vec::new();
        let mut check = |repo: &gix::Repository, shown: PathBuf| -> Result<(), StoreError> {
            let mut held = Vec::new();
            for name in names {
                if repo
                    .try_find_reference(*name)
                    .map_err(|e| unreadable(&shown, &e))?
                    .is_some()
                {
                    held.push((*name).to_owned());
                }
            }
            if !held.is_empty() {
                found.push((shown, held));
            }
            Ok(())
        };
        if !same(self.repo.common_dir(), self.repo.git_dir()) {
            let common = self.repo.common_dir();
            let main = gix::open_opts(common, Self::isolated_open_options())
                .map_err(|e| unreadable(common, &e))?;
            let shown = real(main.workdir().unwrap_or(main.git_dir()));
            check(&main, shown)?;
        }
        for proxy in self
            .repo
            .worktrees()
            .map_err(|e| StoreError::backend("listing worktrees", e))?
        {
            if same(proxy.git_dir(), self.repo.git_dir()) {
                continue;
            }
            let shown = proxy
                .base()
                .unwrap_or_else(|_| proxy.git_dir().to_path_buf());
            let worktree = proxy
                .into_repo_with_possibly_inaccessible_worktree()
                .map_err(|e| unreadable(&shown, &e))?;
            check(&worktree, shown)?;
        }
        Ok(found)
    }

    /// Delete `name` only while it still holds `expected`; otherwise fail with
    /// [`StoreError::CasFailed`]. An absent ref also fails.
    pub fn delete_ref_at(&self, name: &str, expected: &Hash) -> Result<(), StoreError> {
        use gix::refs::Target;
        use gix::refs::transaction::{Change, PreviousValue, RefEdit, RefLog};

        let full_name = validated_ref_name(name)?;
        // Serialise with other ref writers (see `write_ref` for why).
        let _writer_guard = gix::lock::Marker::acquire_to_hold_resource(
            self.repo.common_dir().join("acetone-refs"),
            gix::lock::acquire::Fail::AfterDurationWithBackoff(std::time::Duration::from_secs(5)),
            None,
            0,
        )
        .map_err(|e| StoreError::backend("locking refs for delete", e))?;
        if self.read_ref(name)?.as_ref() != Some(expected) {
            return Err(StoreError::CasFailed {
                name: name.to_string(),
            });
        }
        let edit = RefEdit {
            change: Change::Delete {
                expected: PreviousValue::MustExistAndMatch(Target::Object(expected.oid())),
                log: RefLog::AndReference,
            },
            name: full_name,
            deref: false,
        };
        self.repo
            .edit_reference(edit)
            .map_err(|e| map_ref_edit_error(name, e))?;
        Ok(())
    }

    /// The underlying repository — crate-internal, for the consolidation
    /// module (ADR-0011), which walks objects and installs packs directly.
    pub(crate) fn repo(&self) -> &gix::Repository {
        &self.repo
    }

    /// The repository's object format, sizing pack OIDs and checksums.
    pub(crate) fn object_hash(&self) -> gix::hash::Kind {
        self.repo.object_hash()
    }

    /// Read any object (of any git kind) after checking its announced size
    /// against the cap — the consolidation read path, which handles commits,
    /// trees, tags and blobs uniformly. `Ok(None)` if absent. Always checks
    /// the bytes against the address, whatever kind of handle this is:
    /// consolidation deletes the copy it read from.
    pub(crate) fn read_any_capped(
        &self,
        hash: &Hash,
    ) -> Result<Option<(gix::object::Kind, Vec<u8>)>, StoreError> {
        let Some(header) = self.find_header(hash)? else {
            return Ok(None);
        };
        if header.size() > self.max_chunk_size {
            return Err(StoreError::ObjectTooLarge {
                size: header.size(),
                limit: self.max_chunk_size,
            });
        }
        #[cfg(test)]
        crate::consolidate::BODIES_READ.with_borrow_mut(|read| read.push(*hash));
        let object = self.find_object_settled(hash, "reading object for consolidation", true)?;
        let mut object = object.detach();
        // The buffer a delta was resolved in has room for all it took, and
        // consolidation keeps an object for as long as it is a base.
        object.data.shrink_to_fit();
        Ok(Some((object.kind, object.data)))
    }

    /// Whether an object with `hash` is present in the store, of any git kind
    /// (blob, tree, commit or tag). A cheap header probe — it does not read the
    /// object body. `migrate` recovery uses it to refuse a journalled ref swing
    /// whose target names no object (`Hash::from_hex` accepts any 40-hex
    /// string), so a crafted journal cannot dangle a ref at a bogus hash.
    pub fn contains_object(&self, hash: &Hash) -> Result<bool, StoreError> {
        Ok(self.find_header(hash)?.is_some())
    }

    /// Look up an object header, translating "not found" to `None`.
    ///
    /// A miss is looked up again before it is believed (see
    /// [`LOOKUP_ATTEMPTS`]): a concurrent `gc` may have pruned the loose
    /// copy this handle was about to open, and only a fresh lookup
    /// refreshes the pack list that now holds the object.
    ///
    /// A hash of the other object format names nothing here, and gix
    /// asserts that it is never asked for one.
    pub(crate) fn find_header(
        &self,
        hash: &Hash,
    ) -> Result<Option<gix::odb::find::Header>, StoreError> {
        if hash.oid().kind() != self.repo.object_hash() {
            return Ok(None);
        }
        self.look_up(|| {
            self.repo
                .try_find_header(hash.oid())
                .map_err(|e| StoreError::backend("reading object header", e))
        })
    }

    /// Run `lookup`, repeating a miss before it is believed (see
    /// [`LOOKUP_ATTEMPTS`]), unless the pack directory is as it was when a miss
    /// was last repeated in vain. A lookup goes wrong when a pack is installed
    /// that the handle has not loaded, and that changes the directory; a miss
    /// loads every pack there is.
    fn look_up<T>(
        &self,
        lookup: impl Fn() -> Result<Option<T>, StoreError>,
    ) -> Result<Option<T>, StoreError> {
        for _ in 1..LOOKUP_ATTEMPTS {
            if let Some(found) = lookup()? {
                return Ok(Some(found));
            }
            if self
                .packs_settled_at()
                .is_some_and(|at| self.settled.get() == Some(at))
            {
                return Ok(None);
            }
            std::thread::sleep(LOOKUP_RETRY_PAUSE);
        }
        // Asked before the lookup: a pack installed during it may be missed.
        let at = self.packs_settled_at();
        let found = lookup()?;
        if found.is_none() {
            self.settled.set(at);
        }
        Ok(found)
    }

    /// When the pack directory last changed, or `None` where that would not
    /// show a later change: it changed so recently that another could bear the
    /// same time, or there are packs in other directories too.
    fn packs_settled_at(&self) -> Option<std::time::SystemTime> {
        let objects = self.objects_dir();
        if objects.join("info/alternates").exists() {
            return None;
        }
        let at = std::fs::metadata(objects.join("pack"))
            .and_then(|meta| meta.modified())
            .ok()?;
        // A time in the future is no elapsed time at all.
        (at.elapsed().ok()? >= PACKS_SETTLE).then_some(at)
    }

    /// Read a whole object the caller has already found a header for,
    /// retrying a miss as [`find_header`](Self::find_header) does: between
    /// the header probe and this read, a concurrent `gc` may prune the
    /// loose copy into its freshly installed pack (acetone-d5is.2).
    fn find_object_settled(
        &self,
        hash: &Hash,
        context: &'static str,
        verify: bool,
    ) -> Result<gix::Object<'_>, StoreError> {
        match self.find_object(hash, context, verify)? {
            Some(object) => Ok(object),
            // Found a moment ago and gone now: gix words the error.
            None => self
                .repo
                .find_object(hash.oid())
                .map_err(|e| StoreError::backend(context, e)),
        }
    }

    /// Read a whole object, or `None` if it is absent. A hash of the other
    /// object format names nothing here.
    ///
    /// Every object body this store returns comes through here, so `verify`
    /// (compare the bytes with the address) covers all of them.
    fn find_object(
        &self,
        hash: &Hash,
        context: &'static str,
        verify: bool,
    ) -> Result<Option<gix::Object<'_>>, StoreError> {
        if hash.oid().kind() != self.repo.object_hash() {
            return Ok(None);
        }
        let read = self.read_body(&self.repo, hash, context);
        let found = match read {
            Err(refused) => match self.find_header(hash) {
                // Too large for an ordinary read, perhaps, but within the cap.
                Ok(Some(header)) if header.size() <= self.max_chunk_size => {
                    self.read_body(self.large_objects()?, hash, context)
                }
                _ => Err(refused),
            },
            read => read,
        }?;
        let Some(object) = found else {
            return Ok(None);
        };
        if verify {
            let actual = gix::objs::compute_hash(hash.oid().kind(), object.kind, &object.data)
                .map_err(|e| StoreError::backend("hashing object", e))?;
            if actual != hash.oid() {
                return Err(StoreError::HashMismatch {
                    expected: *hash,
                    actual: Hash::from_oid(actual),
                });
            }
        }
        Ok(Some(object))
    }

    fn read_body<'r>(
        &self,
        repo: &'r gix::Repository,
        hash: &Hash,
        context: &'static str,
    ) -> Result<Option<gix::Object<'r>>, StoreError> {
        self.look_up(|| {
            repo.try_find_object(hash.oid())
                .map_err(|e| StoreError::backend(context, e))
        })
    }

    /// Check an object header against the size cap and expected kind, then
    /// return the object's bytes. Callers have already established the
    /// object exists.
    fn read_object_checked(
        &self,
        hash: &Hash,
        header: &gix::odb::find::Header,
        expected: gix::object::Kind,
        expected_name: &'static str,
    ) -> Result<Vec<u8>, StoreError> {
        self.check_kind_and_size(hash, header.kind(), header.size(), expected, expected_name)?;
        let object = self.find_object_settled(hash, "reading object", self.verify_reads)?;
        Ok(object.detach().data)
    }

    fn check_kind_and_size(
        &self,
        hash: &Hash,
        kind: gix::object::Kind,
        size: u64,
        expected: gix::object::Kind,
        expected_name: &'static str,
    ) -> Result<(), StoreError> {
        if kind != expected {
            return Err(StoreError::WrongObjectKind {
                hash: *hash,
                expected: expected_name,
                actual: kind.to_string(),
            });
        }
        if size > self.max_chunk_size {
            return Err(StoreError::ObjectTooLarge {
                size,
                limit: self.max_chunk_size,
            });
        }
        Ok(())
    }

    /// Read a blob with one lookup: its kind and size are checked once it is in
    /// memory. A blob of any size is safe to ask for, because gix refuses to
    /// allocate more than 16 MiB for an object of a repository opened with
    /// reduced trust, and [`GitStore::find_object`] asks for more only once the
    /// header says the object is within the cap. What was refused is judged by
    /// its header.
    fn read_blob(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let check = |kind, size| {
            self.check_kind_and_size(hash, kind, size, gix::object::Kind::Blob, "blob")
        };
        match self.find_object(hash, "reading object", self.verify_reads) {
            Ok(None) => Ok(None),
            Ok(Some(object)) => {
                check(object.kind, object.data.len() as u64)?;
                Ok(Some(object.detach().data))
            }
            Err(error) => {
                if let Ok(Some(header)) = self.find_header(hash) {
                    check(header.kind(), header.size())?;
                }
                Err(error)
            }
        }
    }

    /// The chunk hashes a commit's `.acetone/chunks/` anchor tree lists —
    /// the exact set a foreign `git gc` is guaranteed to retain for this
    /// commit (fsck anchor-completeness, acetone-5a8). `Ok(None)` when
    /// the commit tree has no `chunks/` entry (a commit anchoring
    /// nothing — an empty graph — writes none).
    ///
    /// `cache` holds the parts of anchor trees read so far. Consecutive
    /// commits share most of theirs, so a walk over history passes the same
    /// one each time.
    pub fn commit_anchors(
        &self,
        id: &Hash,
        cache: &mut AnchorCache,
    ) -> Result<Option<AnchorSet>, StoreError> {
        let what = "commit anchor tree";
        let header = self
            .find_header(id)?
            .ok_or_else(|| StoreError::corrupt(what, "commit is absent from the store"))?;
        let data = self.read_object_checked(id, &header, gix::object::Kind::Commit, what)?;
        let commit = gix::objs::CommitRef::from_bytes(&data, self.repo.object_hash())
            .map_err(|e| StoreError::corrupt(what, reason(&e)))?;
        self.anchors_under_root_tree(&Hash::from_oid(commit.tree()), what, cache)
    }

    /// The anchor shape behind a WORKSPACE ref (ADR-0044/huo — the
    /// workspace-side mirror of [`Self::commit_anchors`], acetone-2ck.11).
    /// The shape is reported, not collapsed: a pre-huo bare blob and a
    /// (nonconforming) tree without a `chunks/` entry are different
    /// failure classes with different remedies.
    pub fn workspace_anchors(&self, ref_value: &Hash) -> Result<WorkspaceAnchors, StoreError> {
        let what = "workspace anchor tree";
        let header = self.find_header(ref_value)?.ok_or_else(|| {
            StoreError::corrupt(what, "workspace object is absent from the store")
        })?;
        match header.kind() {
            gix::object::Kind::Blob => Ok(WorkspaceAnchors::PreHuoBlob),
            gix::object::Kind::Tree => {
                match self.anchors_under_root_tree(ref_value, what, &mut AnchorCache::default())? {
                    Some(anchors) => Ok(WorkspaceAnchors::Anchored(anchors.iter().collect())),
                    None => Ok(WorkspaceAnchors::TreeUnanchored),
                }
            }
            other => Err(StoreError::corrupt(
                what,
                format!("unexpected object kind {other:?}"),
            )),
        }
    }

    /// Read the `.acetone/chunks/` anchor set beneath a root tree — the
    /// layout commits and (huo) workspace trees share. `Ok(None)` when the
    /// `.acetone` directory has no `chunks/` entry.
    fn anchors_under_root_tree(
        &self,
        tree_hash: &Hash,
        what: &'static str,
        cache: &mut AnchorCache,
    ) -> Result<Option<AnchorSet>, StoreError> {
        let read_tree = |hash: &Hash| -> Result<Vec<u8>, StoreError> {
            let header = self
                .find_header(hash)?
                .ok_or_else(|| StoreError::corrupt(what, "tree object is missing"))?;
            self.read_object_checked(hash, &header, gix::object::Kind::Tree, what)
        };
        let root_data = read_tree(tree_hash)?;
        let root = gix::objs::TreeRef::from_bytes(&root_data, self.repo.object_hash())
            .map_err(|e| StoreError::corrupt(what, reason(&e)))?;
        let Some(acetone) = root
            .entries
            .iter()
            .find(|entry| entry.filename == ACETONE_DIR)
        else {
            return Err(StoreError::corrupt(what, "no `.acetone` directory in tree"));
        };
        let acetone_hash = Hash::from_oid(acetone.oid.to_owned());
        let acetone_data = read_tree(&acetone_hash)?;
        let acetone_tree = gix::objs::TreeRef::from_bytes(&acetone_data, self.repo.object_hash())
            .map_err(|e| StoreError::corrupt(what, reason(&e)))?;
        let Some(chunks) = acetone_tree
            .entries
            .iter()
            .find(|entry| entry.filename == ANCHORS_ENTRY)
        else {
            return Ok(None);
        };
        let chunks_hash = Hash::from_oid(chunks.oid.to_owned());
        let chunks_data = read_tree(&chunks_hash)?;
        let chunks_tree = gix::objs::TreeRef::from_bytes(&chunks_data, self.repo.object_hash())
            .map_err(|e| StoreError::corrupt(what, reason(&e)))?;
        // Two-level sharding: each top entry is a shard tree whose blob
        // entries' object ids ARE the anchored chunk hashes.
        let mut anchors = AnchorSet::default();
        for shard in &chunks_tree.entries {
            let shard_hash = Hash::from_oid(shard.oid.to_owned());
            if let Some(known) = cache.shards.get(&shard_hash) {
                anchors.shards.push(Arc::clone(known));
                continue;
            }
            let mut hashes = BTreeSet::new();
            let shard_data = read_tree(&shard_hash)?;
            let shard_tree = gix::objs::TreeRef::from_bytes(&shard_data, self.repo.object_hash())
                .map_err(|e| StoreError::corrupt(what, reason(&e)))?;
            for entry in &shard_tree.entries {
                // The two-level blobs-only layout the write side enforces
                // is normative on read too: a non-blob leaf (e.g. a chunk
                // nested one level deeper) is a nonconforming tree whose
                // retention set this reader cannot describe — refuse
                // loudly rather than count a tree oid as a chunk.
                if !entry.mode.is_blob() {
                    return Err(StoreError::corrupt(
                        what,
                        "anchor shard contains a non-blob entry (two-level blobs-only layout is normative)",
                    ));
                }
                hashes.insert(Hash::from_oid(entry.oid.to_owned()));
            }
            let hashes = Arc::new(hashes);
            cache.shards.insert(shard_hash, Arc::clone(&hashes));
            anchors.shards.push(hashes);
        }
        Ok(Some(anchors))
    }

    /// Build the `chunks/` anchor tree for a commit: a two-level tree of
    /// `<hh>/<rest-of-hex>` entries referencing every anchored chunk blob
    /// (the pattern proven in the Phase 0 spike). Tree entries reference
    /// the existing blobs, so this costs no chunk storage, and sharding by
    /// the first hex byte lets successive versions share unchanged shard
    /// trees. Every anchor is verified to exist as a blob so the resulting
    /// commit is guaranteed connected under `git fsck`. `None` when there is
    /// nothing to anchor.
    pub fn write_anchor_tree(&self, anchors: &[Hash]) -> Result<Option<AnchorTree>, StoreError> {
        use gix::objs::tree::{Entry, EntryKind};

        if anchors.is_empty() {
            return Ok(None);
        }
        let mut oids: Vec<gix::ObjectId> = Vec::with_capacity(anchors.len());
        for hash in anchors {
            self.check_anchor(hash)?;
            oids.push(hash.oid());
        }
        oids.sort_unstable();
        oids.dedup();

        // Group into shards; `oids` is sorted, so shards come out in git
        // tree order and so do the entries within each shard.
        let mut shards: Vec<(String, Vec<Entry>)> = Vec::new();
        for oid in oids {
            let hex = oid.to_string();
            let (prefix, rest) = hex.split_at(2);
            let entry = Entry {
                mode: EntryKind::Blob.into(),
                filename: rest.into(),
                oid,
            };
            match shards.last_mut() {
                Some((shard_prefix, entries)) if shard_prefix == prefix => entries.push(entry),
                _ => shards.push((prefix.to_owned(), vec![entry])),
            }
        }

        let mut top_entries = Vec::with_capacity(shards.len());
        for (prefix, entries) in shards {
            let shard_id = self.write_anchor_shard(entries)?;
            top_entries.push(Entry {
                mode: EntryKind::Tree.into(),
                filename: prefix.into(),
                oid: shard_id,
            });
        }
        self.write_anchor_top(top_entries).map(Some)
    }

    /// Refuse to anchor what is not a chunk in the store.
    fn check_anchor(&self, hash: &Hash) -> Result<(), StoreError> {
        let reason = match self.find_header(hash)? {
            None => "object is not in the store",
            Some(header) if header.kind() != gix::object::Kind::Blob => {
                "only blobs (chunks) can be anchored"
            }
            Some(_) => return Ok(()),
        };
        Err(StoreError::InvalidAnchor {
            hash: *hash,
            reason,
        })
    }

    fn write_anchor_shard(
        &self,
        entries: Vec<gix::objs::tree::Entry>,
    ) -> Result<gix::ObjectId, StoreError> {
        self.write_git_object(&gix::objs::Tree { entries }, "writing anchor shard tree")
    }

    fn write_anchor_top(
        &self,
        entries: Vec<gix::objs::tree::Entry>,
    ) -> Result<AnchorTree, StoreError> {
        self.write_git_object(&gix::objs::Tree { entries }, "writing anchor tree")
            .map(AnchorTree)
    }

    /// Build the `.acetone/` subtree that holds acetone's machine-readable
    /// state — `{chunks/: <anchor tree> (iff anchors), manifest: <blob>}`
    /// (ADR-0023) — and return its object id.
    fn write_acetone_subtree(
        &self,
        manifest_oid: gix::ObjectId,
        anchors: Option<AnchorTree>,
    ) -> Result<gix::ObjectId, StoreError> {
        let entries = acetone_entries(manifest_oid, anchors);
        self.write_git_object(&gix::objs::Tree { entries }, "writing .acetone subtree")
    }

    /// Write the commit tree `{.acetone/: {chunks/?, manifest}, README.md}`
    /// (ADR-0023) and return its object id. Shared by [`Self::create_commit`]
    /// and [`Self::rewrite_commit`].
    fn write_commit_tree_oid(
        &self,
        manifest: &[u8],
        summary: &str,
        anchors: Option<AnchorTree>,
    ) -> Result<gix::ObjectId, StoreError> {
        use gix::objs::tree::{Entry, EntryKind};

        let manifest_id = self.write_blob_capped(manifest, "writing manifest")?;
        let summary_id = self.write_blob_capped(summary.as_bytes(), "writing summary")?;
        let acetone_oid = self.write_acetone_subtree(manifest_id.oid(), anchors)?;

        // Root entries must be in git tree order; ".acetone" (a directory,
        // compared as ".acetone/") < "README.md" byte-wise (ADR-0023).
        let entries = vec![
            Entry {
                mode: EntryKind::Tree.into(),
                filename: ACETONE_DIR.into(),
                oid: acetone_oid,
            },
            Entry {
                mode: EntryKind::Blob.into(),
                filename: SUMMARY_ENTRY.into(),
                oid: summary_id.oid(),
            },
        ];
        self.write_git_object(&gix::objs::Tree { entries }, "writing commit tree")
    }

    /// The `README.md` of a commit, for a rewrite to carry over. `None` if its
    /// tree has none, or one that is not a file of UTF-8 text, which acetone
    /// never writes.
    pub fn commit_summary(&self, id: &Hash) -> Result<Option<String>, StoreError> {
        const WHAT: &str = "commit summary";
        let read = |hash: &Hash, kind| -> Result<Vec<u8>, StoreError> {
            let header = self
                .find_header(hash)?
                .ok_or_else(|| StoreError::corrupt(WHAT, format!("{hash} is missing")))?;
            self.read_object_checked(hash, &header, kind, WHAT)
        };
        let data = read(id, gix::object::Kind::Commit)?;
        let commit = gix::objs::CommitRef::from_bytes(&data, self.repo.object_hash())
            .map_err(|e| StoreError::corrupt(WHAT, reason(&e)))?;
        let data = read(&Hash::from_oid(commit.tree()), gix::object::Kind::Tree)?;
        let tree = gix::objs::TreeRef::from_bytes(&data, self.repo.object_hash())
            .map_err(|e| StoreError::corrupt(WHAT, reason(&e)))?;
        let entry = tree
            .entries
            .iter()
            .find(|entry| entry.filename == SUMMARY_ENTRY && entry.mode.is_blob());
        let Some(entry) = entry else {
            return Ok(None);
        };
        let text = read(
            &Hash::from_oid(entry.oid.to_owned()),
            gix::object::Kind::Blob,
        )?;
        Ok(String::from_utf8(text).ok())
    }

    /// Rewrite one commit for a history migration (`acetone migrate`),
    /// preserving its message, author and committer (identity **and**
    /// timestamp) verbatim while taking a transformed manifest and
    /// already-rewritten parents. Unlike [`Self::create_commit`] this does not
    /// restamp the time or re-assemble trailers — the message is written as
    /// given — so the rewritten history keeps its dates and authorship. The
    /// tree is still built from the manifest, summary and anchors, and every
    /// anchor is verified present, so the result is `git fsck`-connected.
    ///
    /// **Extra headers are not carried forward**: in particular a `gpgsig`
    /// commit signature — which no rewrite could keep valid, since it signs
    /// bytes the rewrite changes — is dropped, so a signed commit is
    /// rewritten as a well-formed *unsigned* commit. A documented limitation
    /// of the opt-in rewrite path (see the `acetone-graph` migrate module
    /// docs).
    pub fn rewrite_commit(&self, spec: &RewriteCommit<'_>) -> Result<Hash, StoreError> {
        let author = git_identity(spec.author)?;
        let committer = git_identity(spec.committer)?;
        let body = spec.message.trim_end();
        if body.is_empty() {
            return Err(StoreError::Corrupt {
                context: "rewritten commit",
                reason: "commit message must not be empty".into(),
            });
        }
        let message = format!("{body}\n");
        let tree_id = self.write_commit_tree_oid(
            spec.manifest,
            spec.summary,
            self.write_anchor_tree(spec.anchors)?,
        )?;
        let commit_object = gix::objs::Commit {
            tree: tree_id,
            parents: spec.parents.iter().map(Hash::oid).collect(),
            author,
            committer,
            encoding: None,
            message: message.into(),
            extra_headers: Vec::new(),
        };
        let commit_id = self.write_git_object(&commit_object, "writing rewritten commit")?;
        Ok(Hash::from_oid(commit_id))
    }

    /// Resolve the `manifest` blob hash from a commit- or workspace-tree root
    /// by descending into the reserved `.acetone/` directory (ADR-0023).
    /// Unknown sibling entries at the root and within `.acetone/` are ignored
    /// (forward compatibility). `what` names the tree in error context.
    fn root_manifest_hash(
        &self,
        root: &gix::objs::TreeRef<'_>,
        what: &'static str,
    ) -> Result<Hash, StoreError> {
        let acetone = root
            .entries
            .iter()
            .find(|entry| entry.filename == ACETONE_DIR)
            .ok_or_else(|| StoreError::corrupt(what, "no `.acetone` directory in tree"))?;
        if !acetone.mode.is_tree() {
            return Err(StoreError::corrupt(
                what,
                "`.acetone` entry is not a directory",
            ));
        }
        let acetone_hash = Hash::from_oid(acetone.oid.to_owned());
        let header = self
            .find_header(&acetone_hash)?
            .ok_or_else(|| StoreError::corrupt(what, "`.acetone` subtree object is missing"))?;
        let data =
            self.read_object_checked(&acetone_hash, &header, gix::object::Kind::Tree, what)?;
        let sub = gix::objs::TreeRef::from_bytes(&data, self.repo.object_hash())
            .map_err(|e| StoreError::corrupt(what, reason(&e)))?;
        let manifest = sub
            .entries
            .iter()
            .find(|entry| entry.filename == MANIFEST_ENTRY)
            .ok_or_else(|| StoreError::corrupt(what, "no `manifest` entry under `.acetone`"))?;
        if !manifest.mode.is_blob() {
            return Err(StoreError::corrupt(
                what,
                "`.acetone/manifest` entry is not a blob",
            ));
        }
        Ok(Hash::from_oid(manifest.oid.to_owned()))
    }
}

impl ChunkStore for GitStore {
    fn put(&self, data: &[u8]) -> Result<Hash, StoreError> {
        self.chunks_written.set(self.chunks_written.get() + 1);
        self.write_blob_capped(data, "writing chunk")
    }

    fn get(&self, hash: &Hash) -> Result<Option<Bytes>, StoreError> {
        if let Some(cache) = &self.read_cache
            && let Some(data) = cache.borrow_mut().get(hash)
        {
            return Ok(Some(data));
        }
        let Some(data) = self.read_blob(hash)? else {
            return Ok(None);
        };
        self.chunks_read.set(self.chunks_read.get() + 1);
        // A buffer that gix resolved a delta in has room for the base and the
        // deltas too, and `Bytes` would keep all of it.
        let data = Bytes::from(data.into_boxed_slice());
        if let Some(cache) = &self.read_cache {
            cache.borrow_mut().insert(*hash, data.clone());
        }
        Ok(Some(data))
    }

    fn max_chunk_size(&self) -> u64 {
        self.max_chunk_size
    }
}

/// A [`ChunkStore`] that addresses chunks as its [`GitStore`] would and
/// keeps none of them.
///
/// For working out what root some contents *would* have without writing
/// anything: a verifier must not add objects to the repository it checks,
/// and must work on read-only media. `get` finds nothing, so only
/// operations that never read back what they put can use it
/// (`acetone_prolly::build_sorted`).
#[derive(Debug, Clone, Copy)]
pub struct ChunkHasher {
    kind: gix::hash::Kind,
    max_chunk_size: u64,
}

impl GitStore {
    /// A [`ChunkHasher`] with this store's hash function and size cap.
    pub fn chunk_hasher(&self) -> ChunkHasher {
        ChunkHasher {
            kind: self.object_hash(),
            max_chunk_size: self.max_chunk_size,
        }
    }
}

impl ChunkStore for ChunkHasher {
    fn put(&self, data: &[u8]) -> Result<Hash, StoreError> {
        let size = data.len() as u64;
        if size > self.max_chunk_size {
            return Err(StoreError::ObjectTooLarge {
                size,
                limit: self.max_chunk_size,
            });
        }
        gix::objs::compute_hash(self.kind, gix::object::Kind::Blob, data)
            .map(Hash::from_oid)
            .map_err(|e| StoreError::backend("hashing chunk", e))
    }

    fn get(&self, _hash: &Hash) -> Result<Option<Bytes>, StoreError> {
        Ok(None)
    }

    fn max_chunk_size(&self) -> u64 {
        self.max_chunk_size
    }
}

/// Whether a tag message carries a signature block that gix does **not**
/// parse out of the message. gix splits only the last block off a stored
/// tag's message, so an earlier one stays inside `message`, and a message
/// supplied by a caller has had nothing split off.
/// Git's armour headers are `-----BEGIN PGP SIGNATURE-----`, `-----BEGIN PGP
/// MESSAGE-----`, `-----BEGIN SSH SIGNATURE-----` and, for `gpg.format=x509`,
/// `-----BEGIN SIGNED MESSAGE-----`. Like gix, any line that *starts with*
/// one counts, as does any other whole-line `… SIGNATURE-----` header:
/// over-matching merely refuses a rewrite (safe: the operator deletes or
/// replaces the tag), while under-matching would silently invalidate a
/// signature (forbidden).
fn message_has_signature_block(message: &str) -> bool {
    const HEADERS: [&str; 4] = [
        "-----BEGIN PGP SIGNATURE-----",
        "-----BEGIN PGP MESSAGE-----",
        "-----BEGIN SSH SIGNATURE-----",
        "-----BEGIN SIGNED MESSAGE-----",
    ];
    message.lines().any(|line| {
        HEADERS.iter().any(|header| line.starts_with(header))
            || (line.starts_with("-----BEGIN ") && line.trim_end().ends_with("SIGNATURE-----"))
    })
}

/// Validate a ref name against git ref-format rules, additionally requiring
/// the `refs/` namespace. This is the only door through which a ref name —
/// always an untrusted string — enters the store; no filesystem path is
/// ever derived from an unvalidated name.
fn validated_ref_name(name: &str) -> Result<gix::refs::FullName, StoreError> {
    if !name.starts_with("refs/") {
        return Err(StoreError::InvalidRefName {
            name: name.to_owned(),
            reason: "acetone refs must be full names under refs/".into(),
        });
    }
    gix::refs::FullName::try_from(name).map_err(|e| StoreError::InvalidRefName {
        name: name.to_owned(),
        reason: reason(&e),
    })
}

/// The ref whose compare-and-swap precondition failed, if that is what this
/// gix ref-edit failure reports; `None` for any other (backend) trouble.
///
/// gix reports a ref that holds another value with a concrete error type,
/// but a ref that should exist and does not only as a [`Message`] of class
/// `NotFound`, inside a context that names the ref. The message must carry
/// the class itself: `Error::is_not_found` would also accept an I/O error,
/// such as a directory missing under the lock file, which is no lost race.
///
/// [`Message`]: gix::error::Message
fn lost_cas_ref(error: &gix::Error) -> Option<String> {
    use gix::error::{Class, Message, MetadataValue};
    use gix::refs::file::transaction::prepare::{MustNotExist, ReferenceOutOfDate};

    if let Some(e) = error.downcast_any_ref::<ReferenceOutOfDate>() {
        return Some(e.full_name.to_string());
    }
    if let Some(e) = error.downcast_any_ref::<MustNotExist>() {
        return Some(e.full_name.to_string());
    }
    let ref_is_missing = error
        .iter_errors()
        .filter_map(|e| e.downcast_ref::<Message>())
        .any(|message| message.class == Some(Class::NotFound));
    if !ref_is_missing {
        return None;
    }
    error
        .metadata()
        .find_map(|values| match values.get("reference") {
            Some(MetadataValue::Bytes(name)) => Some(String::from_utf8_lossy(name).into_owned()),
            _ => None,
        })
}

/// Map a gix ref-edit failure, distinguishing a lost compare-and-swap from
/// backend trouble.
fn map_ref_edit_error(name: &str, error: gix::Error) -> StoreError {
    match lost_cas_ref(&error) {
        Some(_) => StoreError::CasFailed {
            name: name.to_owned(),
        },
        None => StoreError::backend("updating ref", error),
    }
}

/// Map a gix ref-edit failure from a **batched** transaction, attributing a
/// lost compare-and-swap to the ref gix names in the failure.
fn map_batch_ref_edit_error(error: gix::Error) -> StoreError {
    match lost_cas_ref(&error) {
        Some(name) => StoreError::CasFailed { name },
        None => StoreError::backend("updating refs", error),
    }
}

impl RefStore for GitStore {
    fn read_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        let full_name = validated_ref_name(name)?;
        let reference = self
            .repo
            .try_find_reference(full_name.as_bstr())
            .map_err(|e| StoreError::backend("reading ref", e))?;
        match reference {
            None => Ok(None),
            Some(reference) => match reference.target() {
                gix::refs::TargetRef::Object(oid) => Ok(Some(Hash::from_oid(oid.to_owned()))),
                gix::refs::TargetRef::Symbolic(_) => Err(StoreError::SymbolicRef {
                    name: name.to_owned(),
                }),
            },
        }
    }

    /// Atomic compare-and-swap ref update (see [`RefStore::write_ref`] for
    /// the contract).
    ///
    /// Writers are serialised through `<common_dir>/acetone-refs.lock`,
    /// released when this call returns. If a previous process died while
    /// holding it, this call backs off for ~5 seconds and then fails with
    /// [`StoreError::Backend`]; once no acetone process is running against
    /// the repository, deleting that file recovers (see the
    /// [`GitStore`] docs on locking and crash recovery).
    fn write_ref(&self, name: &str, expected: Option<&Hash>, new: &Hash) -> Result<(), StoreError> {
        use gix::refs::Target;
        use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

        let full_name = validated_ref_name(name)?;

        // Serialise all acetone ref writers on this repository. gix 0.90
        // evaluates transaction preconditions (MustNotExist and friends)
        // while it holds the per-ref lock (0.85 read the ref first), but
        // the create check below is a read of ours, made before gix takes
        // that lock. Holding one store-level lock around the whole edit
        // makes the read-check-write sequence atomic for every writer that
        // goes through this crate. A non-acetone writer (e.g. `git
        // update-ref`) can still slip in between that read and gix's lock,
        // where gix lets a value-equal create through. The lock lives in the
        // common dir (shared by all worktrees, like refs themselves) and is
        // released on drop; a stale lock from a killed process makes
        // writers back off and fail with a Backend error rather than hang.
        let _writer_guard = gix::lock::Marker::acquire_to_hold_resource(
            self.repo.common_dir().join("acetone-refs"),
            gix::lock::acquire::Fail::AfterDurationWithBackoff(std::time::Duration::from_secs(5)),
            None,
            0,
        )
        .map_err(|e| StoreError::backend("locking refs for compare-and-swap", e))?;
        // gix's `MustNotExist` treats a *value-equal* edit as a no-op success
        // rather than a failure, which breaks the create-CAS contract: creating a
        // ref that already exists must fail even when it already holds `new`
        // (callers rely on the error to detect a lost create race). Under the
        // writer guard this read is atomic with the write, so enforce it here.
        if expected.is_none() && self.read_ref(name)?.is_some() {
            return Err(StoreError::CasFailed {
                name: name.to_string(),
            });
        }
        let precondition = match expected {
            None => PreviousValue::MustNotExist,
            Some(hash) => PreviousValue::MustExistAndMatch(Target::Object(hash.oid())),
        };
        let edit = RefEdit {
            change: Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: false,
                    message: "acetone: write_ref".into(),
                },
                expected: precondition,
                new: Target::Object(new.oid()),
            },
            name: full_name,
            deref: false,
        };
        self.repo
            .edit_reference(edit)
            .map_err(|e| map_ref_edit_error(name, e))?;
        Ok(())
    }

    fn delete_ref(&self, name: &str) -> Result<(), StoreError> {
        // Nothing to delete: an absent ref is a no-op success (idempotent).
        let Some(current) = self.read_ref(name)? else {
            return Ok(());
        };
        // Only if it still holds the value just read, so a concurrent update
        // is not silently discarded.
        self.delete_ref_at(name, &current)
    }

    fn read_head(&self, pointer: &str) -> Result<Option<String>, StoreError> {
        // git HEAD fast path: use gix's dedicated HEAD handling so the
        // standalone layout is byte-identical (ADR-0050).
        if pointer == "HEAD" {
            let head = self
                .repo
                .head()
                .map_err(|e| StoreError::backend("reading HEAD", e))?;
            return Ok(match head.kind {
                gix::head::Kind::Symbolic(reference) => Some(reference.name.as_bstr().to_string()),
                gix::head::Kind::Unborn(full_name) => Some(full_name.as_bstr().to_string()),
                gix::head::Kind::Detached { .. } => None,
            });
        }
        // Generic named pointer (a co-tenant `refs/acetone/<graph>/HEAD`
        // symref): its symbolic target is the current branch — including when
        // that branch is unborn. A detached (object-valued) or absent pointer
        // has no current branch.
        let full_name = validated_ref_name(pointer)?;
        let reference = self
            .repo
            .try_find_reference(full_name.as_bstr())
            .map_err(|e| StoreError::backend("reading head pointer", e))?;
        Ok(match reference {
            Some(reference) => match reference.target() {
                gix::refs::TargetRef::Symbolic(name) => Some(name.as_bstr().to_string()),
                gix::refs::TargetRef::Object(_) => None,
            },
            None => None,
        })
    }

    /// Point the current-branch `pointer` at `target` symbolically (see the
    /// trait doc for the contract).
    ///
    /// Deliberately **not** serialised through `acetone-refs.lock`
    /// (acetone-3gy): the swing is unconditional (`PreviousValue::Any`), so
    /// there is no read-check-write window for the store-level lock to
    /// protect — the lock exists because `write_ref` reads the ref itself
    /// before gix takes its per-ref lock, and this edit reads nothing first.
    /// gix's own per-ref lock file keeps the swing
    /// itself atomic against concurrent writers.
    fn set_head(&self, pointer: &str, target: &str) -> Result<(), StoreError> {
        use gix::refs::Target;
        use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

        let target = validated_ref_name(target)?;
        // The pointer is either bare `HEAD` (standalone — not under refs/, so it
        // bypasses the refs/-only validation door) or a validated
        // `refs/acetone/<graph>/HEAD` (co-tenant, ADR-0050).
        let pointer_name = if pointer == "HEAD" {
            gix::refs::FullName::try_from("HEAD").expect("HEAD is a valid ref name")
        } else {
            validated_ref_name(pointer)?
        };
        let edit = RefEdit {
            change: Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: false,
                    message: "acetone: set_head".into(),
                },
                expected: PreviousValue::Any,
                new: Target::Symbolic(target),
            },
            name: pointer_name,
            deref: false,
        };
        // Keep the standalone error context byte-identical to before ADR-0050.
        let context = if pointer == "HEAD" {
            "setting HEAD"
        } else {
            "setting head pointer"
        };
        self.repo
            .edit_reference(edit)
            .map_err(|e| StoreError::backend(context, e))?;
        Ok(())
    }

    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        // The same validation door as every other ref name; a prefix is a
        // ref-namespace name.
        if !prefix.starts_with("refs/") {
            return Err(StoreError::InvalidRefName {
                name: prefix.to_owned(),
                reason: "ref prefixes must be full names under refs/".into(),
            });
        }
        let platform = self
            .repo
            .references()
            .map_err(|e| StoreError::backend("listing refs", e))?;
        let iter = platform
            .prefixed(prefix)
            .map_err(|e| StoreError::backend("listing refs", e))?;
        let mut out = Vec::new();
        for reference in iter {
            // The iteration error is an unsized boxed error; rewrap it so
            // it fits the sized bound of `backend`.
            let reference = reference
                .map_err(|e| StoreError::backend("listing refs", std::io::Error::other(e)))?;
            if let gix::refs::TargetRef::Object(oid) = reference.target() {
                out.push((
                    reference.name().as_bstr().to_string(),
                    Hash::from_oid(oid.to_owned()),
                ));
            }
        }
        out.sort();
        Ok(out)
    }
}

/// How many times an object lookup that misses is tried before the miss is
/// believed (acetone-d5is.2). The object database's lookup is not atomic
/// against a concurrent `gc` in another handle or process: it can see a
/// loose object's file listed, then find it pruned when it opens it, and
/// report a miss without rescanning the packs — though `gc` installs the
/// pack holding that object before pruning its loose copy. A repeated
/// lookup no longer sees the loose file, so it refreshes the pack list and
/// finds the object. A genuine miss costs the extra lookups (and pauses),
/// and only error paths miss genuinely. One retry settles a single race;
/// the third attempt is headroom for a retry that itself lands mid-`gc` —
/// the next run's prune, or a superseded pack being retired (its `.idx` is
/// removed before its `.pack`, so a refreshed lookup drops it cleanly) — and
/// [`LOOKUP_RETRY_PAUSE`] lets that step finish rather than racing it again.
const LOOKUP_ATTEMPTS: usize = 3;

/// The pause after a missed lookup before the next attempt: long enough
/// for a concurrent `gc`'s file step to complete, too short to matter on
/// the error paths that miss genuinely.
const LOOKUP_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(1);

/// How long ago the pack directory must have changed for its time to tell a
/// later change apart. The coarsest file times in use are 2 seconds apart.
const PACKS_SETTLE: std::time::Duration = std::time::Duration::from_secs(3);

/// An anchor tree in the store: the `chunks/` entry that keeps every chunk of
/// a version reachable for git. The same set of chunks always gives the same
/// tree. From [`GitStore::version_anchors`], [`GitStore::change_anchor_tree`] or
/// [`GitStore::write_anchor_tree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnchorTree(gix::ObjectId);

/// The entries of an `.acetone/` directory, in git tree order.
fn acetone_entries(
    manifest_oid: gix::ObjectId,
    anchors: Option<AnchorTree>,
) -> Vec<gix::objs::tree::Entry> {
    use gix::objs::tree::{Entry, EntryKind};

    // Git tree order: "chunks" < "manifest" byte-wise.
    let mut entries = Vec::new();
    if let Some(AnchorTree(oid)) = anchors {
        entries.push(Entry {
            mode: EntryKind::Tree.into(),
            filename: ANCHORS_ENTRY.into(),
            oid,
        });
    }
    entries.push(Entry {
        mode: EntryKind::Blob.into(),
        filename: MANIFEST_ENTRY.into(),
        oid: manifest_oid,
    });
    entries
}

/// What a workspace started from: the state its uncommitted changes are
/// changes *to*, and so the only branch tip they may be committed on
/// (ADR-0089).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceStart {
    /// This commit.
    Commit(Hash),
    /// The empty graph of a branch with no commits yet.
    Unborn,
}

impl WorkspaceStart {
    fn render(&self) -> String {
        match self {
            WorkspaceStart::Commit(hash) => hash.to_hex(),
            WorkspaceStart::Unborn => "unborn".to_owned(),
        }
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        match std::str::from_utf8(bytes).ok()? {
            "unborn" => Some(WorkspaceStart::Unborn),
            hex => Hash::from_hex(hex).ok().map(WorkspaceStart::Commit),
        }
    }
}

/// Reserved directory holding acetone's machine-readable commit- and
/// workspace-tree entries (`manifest`, `chunks/`), keeping the tree root free
/// for co-tenant files such as a user's own `README.md` (ADR-0023). Chosen so
/// it sorts before `README.md` at the root (`'.'` 0x2E < `'R'` 0x52).
pub(crate) const ACETONE_DIR: &str = ".acetone";
/// Name of the manifest blob within the `.acetone/` directory (spec §3.5).
pub(crate) const MANIFEST_ENTRY: &str = "manifest";
/// Name of the blob within a **workspace** tree's `.acetone/` that records the
/// commit the workspace started from (ADR-0089). Sorts before `chunks` and
/// `manifest`. Commit trees never have it; readers that predate it ignore it.
pub(crate) const START_ENTRY: &str = "base";
/// Name of the human-readable summary blob at the commit-tree **root**;
/// `README.md` so hosting UIs render it (kept at the root deliberately —
/// ADR-0023).
pub(crate) const SUMMARY_ENTRY: &str = "README.md";
/// Name of the chunk-anchor tree within `.acetone/`: `.acetone/chunks/<hh>/<hex>`
/// entries reference every anchored chunk so git's reachability walk keeps
/// them alive and transfers them.
pub(crate) const ANCHORS_ENTRY: &str = "chunks";

/// Validate one trailer pair against the git trailer format.
/// Validate a commit-message trailer `(token, value)` against git's trailer
/// rules (token `[A-Za-z0-9][A-Za-z0-9-]*`; value a single non-empty line with
/// no control characters and no leading/trailing whitespace). Exposed so a
/// caller can reject bad trailer values *before* staging any work, rather than
/// discovering them when `create_commit` assembles the message.
pub fn validate_trailer(token: &str, value: &str) -> Result<(), StoreError> {
    let invalid = |reason: &str| StoreError::InvalidTrailer {
        token: token.to_owned(),
        reason: reason.to_owned(),
    };
    let mut chars = token.chars();
    match chars.next() {
        None => return Err(invalid("token must not be empty")),
        Some(c) if !c.is_ascii_alphanumeric() => {
            return Err(invalid("token must start with an ASCII letter or digit"));
        }
        Some(_) => {}
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(invalid(
            "token may contain only ASCII letters, digits and '-'",
        ));
    }
    if value.is_empty() {
        return Err(invalid("value must not be empty"));
    }
    if value.chars().any(|c| c.is_control()) {
        return Err(invalid(
            "value must be a single line without control characters",
        ));
    }
    if value != value.trim() {
        return Err(invalid(
            "value must not have leading or trailing whitespace (git trims it on read)",
        ));
    }
    Ok(())
}

/// Whether acetone keeps this trailer token for the provenance it records
/// itself (`Acetone-Source` and its companions). Git compares tokens without
/// regard to case.
fn is_reserved_trailer(token: &str) -> bool {
    const PREFIX: &[u8] = b"acetone-";
    let token = token.as_bytes();
    token.len() >= PREFIX.len() && token[..PREFIX.len()].eq_ignore_ascii_case(PREFIX)
}

/// The trailers a stored commit message carries, as every reader sees them.
fn message_trailers(message: &[u8]) -> Vec<(String, String)> {
    gix::objs::commit::MessageRef::from_bytes(message)
        .body()
        .map(|body| {
            body.trailers()
                .map(|trailer| {
                    (
                        String::from_utf8_lossy(trailer.token).into_owned(),
                        String::from_utf8_lossy(&trailer.value).into_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Check a commit's message and trailers as
/// [`create_commit`](crate::CommitStore::create_commit) will. For callers
/// that change a ref before they write the commit: check first, so that a
/// refused message leaves nothing changed.
pub fn validate_message(message: &str, trailers: &[(String, String)]) -> Result<(), StoreError> {
    assemble_message(message, trailers).map(|_| ())
}

/// Assemble the stored commit message: the message proper plus, if any, a
/// final paragraph of trailers in git trailer format.
fn assemble_message(message: &str, trailers: &[(String, String)]) -> Result<String, StoreError> {
    for (token, value) in trailers {
        validate_trailer(token, value)?;
    }
    let body = message.trim_end();
    if body.is_empty() {
        return Err(StoreError::EmptyMessage);
    }
    if trailers.is_empty() {
        let out = format!("{body}\n");
        // The message's own last paragraph is read as trailers when it looks
        // like them. `Signed-off-by:` and the like are welcome there; the
        // ones acetone records provenance with are not.
        if let Some((token, _)) = message_trailers(out.as_bytes())
            .into_iter()
            .find(|(token, _)| is_reserved_trailer(token))
        {
            return Err(StoreError::InvalidTrailer {
                token,
                reason: "acetone records provenance under this name, so the text of a \
                         message may not set it; reword the message's last paragraph \
                         (`acetone commit` can set the trailer, with `--trailer`)"
                    .to_owned(),
            });
        }
        return Ok(out);
    }
    let mut out = String::with_capacity(body.len() + 64 * trailers.len());
    out.push_str(body);
    out.push_str("\n\n");
    for (token, value) in trailers {
        out.push_str(token);
        out.push_str(": ");
        out.push_str(value);
        out.push('\n');
    }
    Ok(out)
}

/// Validate and convert an author/committer identity, stamping the time as
/// *now* (for freshly created tags).
fn git_signature(sig: &crate::store::Signature) -> Result<gix::actor::Signature, StoreError> {
    git_signature_at(sig, gix::date::Time::now_utc())
}

/// Validate and convert an identity, stamping the given time (one clock
/// reading shared by a fresh commit's author and committer).
fn git_signature_at(
    sig: &crate::store::Signature,
    time: gix::date::Time,
) -> Result<gix::actor::Signature, StoreError> {
    sig.validate()?;
    Ok(gix::actor::Signature {
        name: sig.name.as_str().into(),
        email: sig.email.as_str().into(),
        time,
    })
}

/// Convert a stored [`Identity`] to a git signature, **preserving** its
/// timestamp (for history rewrites).
fn git_identity(id: &crate::store::Identity) -> Result<gix::actor::Signature, StoreError> {
    crate::store::validate_identity_fields(&id.name, &id.email)?;
    Ok(gix::actor::Signature {
        name: id.name.as_str().into(),
        email: id.email.as_str().into(),
        time: gix::date::Time {
            seconds: id.time_seconds,
            offset: id.time_offset_seconds,
        },
    })
}

impl CommitStore for GitStore {
    fn create_commit(&self, commit: &NewCommit<'_>) -> Result<Hash, StoreError> {
        let message = assemble_message(commit.message, commit.trailers)?;
        let now = gix::date::Time::now_utc();
        let author = git_signature_at(&commit.author, now)?;
        let committer = git_signature_at(&commit.committer, now)?;
        let anchors = match commit.anchor_tree {
            Some(tree) => Some(tree),
            None => self.write_anchor_tree(commit.anchors)?,
        };
        let tree_id = self.write_commit_tree_oid(commit.manifest, commit.summary, anchors)?;

        let commit_object = gix::objs::Commit {
            tree: tree_id,
            parents: commit.parents.iter().map(Hash::oid).collect(),
            author,
            committer,
            encoding: None,
            message: message.into(),
            extra_headers: Vec::new(),
        };
        let commit_id = self.write_git_object(&commit_object, "writing commit")?;
        Ok(Hash::from_oid(commit_id))
    }

    fn read_commit(&self, id: &Hash) -> Result<Option<Commit>, StoreError> {
        let Some(header) = self.find_header(id)? else {
            return Ok(None);
        };
        let data = self.read_object_checked(id, &header, gix::object::Kind::Commit, "commit")?;
        let commit = gix::objs::CommitRef::from_bytes(&data, self.repo.object_hash())
            .map_err(|e| StoreError::corrupt("commit object", reason(&e)))?;

        let parents: Vec<Hash> = commit.parents().map(Hash::from_oid).collect();
        let author = identity_from_ref(
            commit
                .author()
                .map_err(|e| StoreError::corrupt("commit author", reason(&e)))?,
            "commit author",
        )?;
        let committer = identity_from_ref(
            commit
                .committer()
                .map_err(|e| StoreError::corrupt("commit committer", reason(&e)))?,
            "commit committer",
        )?;
        let message = String::from_utf8_lossy(commit.message).into_owned();
        let trailers = message_trailers(commit.message);

        let tree_hash = Hash::from_oid(commit.tree());
        let tree_header = self
            .find_header(&tree_hash)?
            .ok_or_else(|| StoreError::corrupt("commit tree", "tree object is missing"))?;
        let tree_data =
            self.read_object_checked(&tree_hash, &tree_header, gix::object::Kind::Tree, "tree")?;
        let tree = gix::objs::TreeRef::from_bytes(&tree_data, self.repo.object_hash())
            .map_err(|e| StoreError::corrupt("commit tree", reason(&e)))?;

        let manifest_hash = self.root_manifest_hash(&tree, "commit tree")?;
        let manifest = self
            .get(&manifest_hash)?
            .ok_or_else(|| StoreError::corrupt("commit manifest", "manifest blob is missing"))?;

        Ok(Some(Commit {
            id: *id,
            manifest,
            message,
            trailers,
            parents,
            author,
            committer,
        }))
    }
}

/// Convert a git signature reference read from a commit into a stored
/// [`Identity`], parsing its timestamp. `what` names the field in errors.
fn identity_from_ref(
    sig: gix::actor::SignatureRef<'_>,
    what: &'static str,
) -> Result<crate::store::Identity, StoreError> {
    let time = sig
        .time()
        .map_err(|e| StoreError::corrupt(what, format!("unparsable timestamp: {}", reason(&e))))?;
    Ok(crate::store::Identity {
        name: String::from_utf8_lossy(sig.name).into_owned(),
        email: String::from_utf8_lossy(sig.email).into_owned(),
        time_seconds: time.seconds,
        time_offset_seconds: time.offset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is over the cap gets no more than gix's own limit to be read in.
    #[test]
    fn only_an_object_within_the_cap_is_read_with_more_room() {
        let dir = tempfile::tempdir().expect("tempdir");
        let writer = GitStore::create(&dir.path().join("r.git")).expect("create");
        let hash = writer.put(&vec![0; 17 << 20]).expect("put");
        assert!(writer.get(&hash).expect("get").is_some());
        assert!(writer.large.get().is_some(), "read with more room");

        let options = GitStoreOptions {
            max_chunk_size: (17 << 20) - 1,
            ..Default::default()
        };
        let capped = GitStore::open_with(&dir.path().join("r.git"), options).expect("open");
        capped.get(&hash).expect_err("over the cap");
        assert!(capped.large.get().is_none(), "never tried with more room");
    }

    /// Consolidation holds the objects it reads, so none may keep the buffer it
    /// was resolved in.
    #[test]
    fn an_object_read_for_consolidation_keeps_no_spare_room() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = GitStore::create(&dir.path().join("r.git")).expect("create");
        let old: Vec<u8> = (0..9000u32).flat_map(u32::to_le_bytes).collect();
        let mut new = old.clone();
        new[500] ^= 1;
        let anchors = [&old, &new].map(|data| store.put(data).expect("put"));
        let hints = [(anchors[1], anchors[0])];
        store.record_base_hints(&hints).expect("hints");
        let mut commit = NewCommit::new(b"m\n", "h\n", "two versions");
        commit.anchors = &anchors;
        let commit = store.create_commit(&commit).expect("commit");
        store
            .write_ref("refs/heads/main", None, &commit)
            .expect("write ref");
        let stats = store.consolidate(Default::default()).expect("consolidate");
        assert_eq!(stats.deltas, 1);
        let (_, data) = store
            .read_any_capped(&anchors[1])
            .expect("read")
            .expect("present");
        assert_eq!(data, new);
        assert_eq!(data.capacity(), data.len());
    }

    #[test]
    fn signature_blocks_of_every_git_format_are_detected() {
        // gix splits the last block off a stored tag, but the message scan
        // must also catch every format (hand-built values, new messages).
        assert!(message_has_signature_block(
            "msg\n-----BEGIN PGP SIGNATURE-----\n\nAAAA\n-----END PGP SIGNATURE-----\n"
        ));
        // gpg.format=ssh.
        assert!(message_has_signature_block(
            "msg\n-----BEGIN SSH SIGNATURE-----\nU1NIU0lH\n-----END SSH SIGNATURE-----\n"
        ));
        // gpg.format=x509 (gpgsm / S-MIME).
        assert!(message_has_signature_block(
            "msg\n-----BEGIN SIGNED MESSAGE-----\nMIIB\n-----END SIGNED MESSAGE-----\n"
        ));
        // The other header git accepts from OpenPGP.
        assert!(message_has_signature_block(
            "msg\n-----BEGIN PGP MESSAGE-----\n\nAAAA\n-----END PGP MESSAGE-----\n"
        ));
        // gix reads a header by its prefix, whatever follows on the line.
        assert!(message_has_signature_block(
            "msg\n-----BEGIN PGP MESSAGE----- x\n"
        ));
        // Armour headers count only at line starts…
        assert!(!message_has_signature_block(
            "quoting `-----BEGIN SSH SIGNATURE-----` inline is fine"
        ));
        // …and plain messages never match.
        assert!(!message_has_signature_block("release one\n"));
        assert!(!message_has_signature_block(""));
    }

    fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(t, v)| (t.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn message_without_trailers_is_normalised_to_one_newline() {
        assert_eq!(assemble_message("subject", &[]).unwrap(), "subject\n");
        assert_eq!(assemble_message("subject\n\n\n", &[]).unwrap(), "subject\n");
    }

    #[test]
    fn trailers_form_the_final_paragraph() {
        let message = assemble_message(
            "subject\n\nbody paragraph.",
            &pairs(&[("Acetone-Source", "s3://x"), ("Acetone-Extractor", "t 1.0")]),
        )
        .unwrap();
        assert_eq!(
            message,
            "subject\n\nbody paragraph.\n\nAcetone-Source: s3://x\nAcetone-Extractor: t 1.0\n"
        );
    }

    #[test]
    fn message_text_may_not_set_a_reserved_trailer() {
        // The text of a message may carry trailers of its own, but not the
        // ones acetone records provenance with.
        assert!(assemble_message("s\n\nSigned-off-by: A <a@b.c>", &[]).is_ok());
        for forged in [
            "s\n\nAcetone-Source: x",
            "s\n\nacetone-extractor: x\n\n",
            "s\n\nbody\n\nSigned-off-by: A\nAcetone-Source-Hash: 0",
            "s\r\n\r\nAcetone-Source: x",
        ] {
            assert!(
                matches!(
                    assemble_message(forged, &[]),
                    Err(crate::StoreError::InvalidTrailer { .. })
                ),
                "{forged:?}"
            );
        }
        // Elsewhere in the message the words are only words, and trailers
        // given beside the message are the only ones read.
        assert!(assemble_message("s\n\nAcetone-Source: x\n\nend", &[]).is_ok());
        let given = pairs(&[("Reviewed-by", "B")]);
        let message = assemble_message("s\n\nAcetone-Source: x", &given).unwrap();
        assert_eq!(super::message_trailers(message.as_bytes()), given);
    }

    #[test]
    fn empty_message_is_rejected_even_with_trailers() {
        assert!(assemble_message("", &pairs(&[("T", "v")])).is_err());
        assert!(assemble_message("  \n", &[]).is_err());
    }

    #[test]
    fn trailer_validation_rules() {
        assert!(validate_trailer("Acetone-Source", "value").is_ok());
        assert!(validate_trailer("X0", "v v v").is_ok());
        for (token, value) in [
            ("", "v"),
            ("-x", "v"),
            ("a b", "v"),
            ("a:b", "v"),
            ("ünïcode", "v"),
            ("T", ""),
            ("T", "line\nbreak"),
            ("T", "\tleading"),
            ("T", "trailing "),
        ] {
            assert!(
                validate_trailer(token, value).is_err(),
                "should reject {token:?}: {value:?}"
            );
        }
    }

    #[test]
    fn ref_name_validation_requires_refs_namespace() {
        assert!(validated_ref_name("refs/acetone/workspaces/default").is_ok());
        assert!(validated_ref_name("HEAD").is_err());
        assert!(validated_ref_name("refs/acetone/../escape").is_err());
    }

    /// Set when the pack directory changed last.
    fn packs_changed(store: &GitStore, ago: std::time::Duration) {
        std::fs::File::open(store.objects_dir().join("pack"))
            .and_then(|dir| dir.set_modified(std::time::SystemTime::now() - ago))
            .expect("set the time");
    }

    /// How many times one lookup that always misses is made.
    fn attempts(store: &GitStore) -> usize {
        let made = std::cell::Cell::new(0);
        let found = store.look_up(|| {
            made.set(made.get() + 1);
            Ok(None::<()>)
        });
        assert!(found.expect("look up").is_none());
        made.get()
    }

    #[test]
    fn a_miss_is_repeated_until_the_packs_are_known_not_to_have_changed() {
        const LONG: std::time::Duration = std::time::Duration::from_secs(3600);
        let dir = tempfile::tempdir().expect("tempdir");
        let store = GitStore::create(&dir.path().join("r.git")).expect("create");
        packs_changed(&store, LONG);
        assert_eq!(attempts(&store), LOOKUP_ATTEMPTS, "nothing is known yet");
        assert_eq!(attempts(&store), 1);
        assert_eq!(attempts(&store), 1);

        packs_changed(&store, LONG / 2);
        assert_eq!(attempts(&store), LOOKUP_ATTEMPTS, "a pack came or went");
        assert_eq!(attempts(&store), 1);

        // Another change could bear the same time.
        packs_changed(&store, std::time::Duration::ZERO);
        assert_eq!(attempts(&store), LOOKUP_ATTEMPTS);
        assert_eq!(attempts(&store), LOOKUP_ATTEMPTS);

        // Packs elsewhere change without a sign here.
        packs_changed(&store, LONG);
        std::fs::create_dir_all(store.objects_dir().join("info")).expect("info");
        std::fs::write(store.objects_dir().join("info/alternates"), "/nowhere\n").expect("write");
        assert_eq!(attempts(&store), LOOKUP_ATTEMPTS);
        assert_eq!(attempts(&store), LOOKUP_ATTEMPTS);
    }

    /// The race the repeats are for (acetone-d5is.2): the first lookup sees the
    /// loose file and finds it gone, though a new pack holds the object.
    #[test]
    fn a_pack_installed_after_a_settled_miss_is_still_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = GitStore::create(&dir.path().join("r.git")).expect("create");
        packs_changed(&store, std::time::Duration::from_secs(3600));
        attempts(&store);
        assert_eq!(attempts(&store), 1, "settled");

        let hash = store.put(b"moved into a pack").expect("put");
        store.write_ref("refs/heads/x", None, &hash).expect("ref");
        let git = std::process::Command::new("git")
            .arg("-C")
            .arg(store.common_dir())
            .args(["repack", "-adq"])
            .status()
            .expect("git");
        assert!(git.success());
        let raced = std::cell::Cell::new(false);
        let found = store.look_up(|| {
            if !raced.replace(true) {
                return Ok(None);
            }
            store
                .repo
                .try_find_header(hash.oid())
                .map_err(|e| StoreError::backend("test", e))
        });
        assert!(found.expect("look up").is_some());
    }

    /// The buffer a delta is resolved in is several times the size of the
    /// chunk, and what is kept in memory is counted by the chunk.
    #[test]
    fn a_chunk_read_from_a_delta_holds_no_more_than_its_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = GitStore::create(&dir.path().join("r.git")).expect("create");
        let mut state = 1u64;
        let mut chunk: Vec<u8> = std::iter::repeat_with(|| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 56) as u8
        })
        .take(4096)
        .collect();
        let mut hashes = Vec::new();
        for n in 0..8 {
            chunk[n * 400] ^= 0xff;
            hashes.push(store.put(&chunk).expect("put"));
        }
        let anchors = store
            .write_anchor_tree(&hashes)
            .expect("anchor")
            .expect("some");
        store
            .write_ref("refs/heads/x", None, &Hash::from_oid(anchors.0))
            .expect("ref");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(store.common_dir())
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).expect("text")
        };
        git(&["repack", "-adfq"]);
        let deltas = git(&[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objecttype) %(deltabase)",
        ]);
        let whole = format!("blob {}", "0".repeat(40));
        assert!(deltas.lines().any(|l| l.starts_with("blob") && l != whole));

        // Keeps nothing, so each chunk returned is the only holder of its bytes.
        let store = GitStore::open(store.common_dir())
            .expect("open")
            .remembering_reads(0);
        for hash in &hashes {
            let chunk = store.get(hash).expect("get").expect("stored");
            let held = chunk.try_into_mut().expect("sole holder").capacity();
            assert_eq!(held, 4096);
        }
    }
}
