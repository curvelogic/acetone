//! Error taxonomy for the store layer.
//!
//! Every fallible operation returns [`StoreError`]; no code path in this
//! crate panics on untrusted data (hostile repositories, corrupt objects,
//! remote-supplied ref names). The variants distinguish the cases callers
//! genuinely branch on — absence is *not* an error (see the trait contracts
//! in [`crate::store`]): `Ok(None)` means "not there", `Err` means "there
//! but unusable" or "could not tell".

use crate::hash::Hash;
use std::path::PathBuf;

/// Errors from chunk, ref and commit operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreError {
    /// No git repository was found at the starting path or in any of its
    /// parent directories, up to the discovery boundary (the filesystem
    /// root, or a `GIT_CEILING_DIRECTORIES` entry). Raised only by the
    /// discovering open path ([`crate::GitStore::open_discovering`]); an
    /// exact open reports a plain [`StoreError::Backend`] instead.
    #[error(
        "no acetone repository at {start} or in any parent directory \
         (searched up to the filesystem root or a ceiling directory) — \
         run `acetone init` to create one"
    )]
    NotARepository {
        /// The path discovery started from.
        start: PathBuf,
    },

    /// An object exceeds the store's size cap — either data handed to
    /// `put`, or a stored object whose header announces a size above the
    /// cap. On the read side this is checked *before* the object is
    /// materialised, so a hostile multi-GiB object cannot exhaust memory.
    #[error("object of {size} bytes exceeds the store's maximum of {limit} bytes")]
    ObjectTooLarge {
        /// The announced or supplied size.
        size: u64,
        /// The store's configured cap.
        limit: u64,
    },

    /// An object exists but has the wrong git type for the requested
    /// operation (e.g. `get` on a tree, `read_commit` on a blob).
    #[error("object {hash} is a {actual}, expected a {expected}")]
    WrongObjectKind {
        /// The address that was looked up.
        hash: Hash,
        /// What the operation required.
        expected: &'static str,
        /// What was actually found.
        actual: String,
    },

    /// The object stored under an address is not the one that hashes to it:
    /// the bytes read are well formed but wrong, as bit rot or a disk fault
    /// can leave them. Raised by a handle from
    /// [`crate::GitStore::verifying_reads`], and by
    /// [`crate::GitStore::consolidate`] before it writes or deletes anything.
    #[error("object {expected} is damaged: its stored contents hash to {actual}")]
    HashMismatch {
        /// The address that was looked up.
        expected: Hash,
        /// What the stored contents hash to.
        actual: Hash,
    },

    /// A ref name failed git ref-format validation, or is outside the
    /// `refs/` namespace. Ref names arriving from remotes are untrusted
    /// strings; nothing is done with a name until it has passed this check,
    /// and filesystem paths are never derived from names by this crate.
    #[error("invalid ref name {name:?}: {reason}")]
    InvalidRefName {
        /// The offending name, verbatim.
        name: String,
        /// Why it was rejected.
        reason: String,
    },

    /// A ref exists but is symbolic, where a direct (object) ref was
    /// required. Acetone refs are always direct; a symbolic ref here means
    /// the repository was manipulated by something else.
    #[error("ref {name:?} is symbolic, expected a direct ref")]
    SymbolicRef {
        /// The ref that was looked up.
        name: String,
    },

    /// A compare-and-swap ref update lost the race: the ref's current value
    /// did not match the expected value (or the ref already existed when
    /// `expected` was `None`). Re-read the ref and retry or report.
    #[error("compare-and-swap on ref {name:?} failed: current value did not match expectation")]
    CasFailed {
        /// The ref being updated.
        name: String,
    },

    /// Bytes or hex that do not form a valid hash for any supported object
    /// format.
    #[error("invalid hash: {reason}")]
    InvalidHash {
        /// Why the input was rejected.
        reason: String,
    },

    /// An anchor passed to
    /// [`create_commit`](crate::CommitStore::create_commit) cannot be
    /// anchored: it names an object that is not in the store, or one that
    /// is not a blob. Rejecting this up front keeps every created commit
    /// fully connected under `git fsck`.
    #[error("cannot anchor {hash}: {reason}")]
    InvalidAnchor {
        /// The anchor that was rejected.
        hash: Hash,
        /// Why it cannot be anchored.
        reason: &'static str,
    },

    /// [`crate::GitStore::create_with`] was given a directory that already
    /// holds something. A new repository takes the whole directory.
    #[error("{} is not empty", path.display())]
    DirectoryNotEmpty {
        /// The directory.
        path: PathBuf,
    },

    /// A commit was given a message with no text.
    #[error("the commit message is empty")]
    EmptyMessage,

    /// A commit trailer token or value that cannot be represented in the
    /// git trailer format (spec §3.5).
    #[error("invalid commit trailer {token:?}: {reason}")]
    InvalidTrailer {
        /// The trailer token as supplied.
        token: String,
        /// Why it was rejected.
        reason: String,
    },

    /// A commit signature (author/committer) field that git cannot store
    /// faithfully.
    #[error("invalid signature: {reason}")]
    InvalidSignature {
        /// Why it was rejected.
        reason: String,
    },

    /// A history rewrite would invalidate a tag's cryptographic signature
    /// ([`crate::GitStore::rewrite_tag`]): the signature covers the tag's
    /// byte content, so a rewritten tag pointing at a rewritten target can
    /// never carry the original signature faithfully. Refusing is the safe
    /// default — silently dropping the signature is forbidden.
    #[error(
        "cannot rewrite signed tag {name:?}: the rewritten tag could not \
         carry the original signature"
    )]
    SignedTag {
        /// The tag's own recorded name.
        name: String,
    },

    /// Creating a tag whose message carries a signature block is refused
    /// ([`crate::GitStore::create_tag`], ADR-0059): acetone never creates
    /// signed tags — `migrate` could not rewrite them — and writing an
    /// object that merely *reads* as signed would be a lie. Sign with git
    /// at the graph's tag path instead.
    #[error(
        "refusing to create tag {name:?}: its message carries a signature \
         block, and acetone does not create signed tags — sign with git \
         at the graph's tag path instead"
    )]
    SignedTagCreation {
        /// The tag name as given.
        name: String,
    },

    /// An object was found but its contents do not decode as the structure
    /// acetone expects — a truncated commit, a commit tree without a
    /// manifest entry, and so on. Distinct from absence (`Ok(None)`).
    #[error("corrupt {context}: {reason}")]
    Corrupt {
        /// What was being decoded.
        context: &'static str,
        /// Why decoding failed.
        reason: String,
    },

    /// Any error surfaced by the underlying git substrate (I/O, zlib,
    /// packfile decoding, lock contention…), tagged with what the store was
    /// doing at the time.
    ///
    /// The cause is part of this variant's `Display` (call sites across the
    /// workspace flatten errors with `to_string()`, so the message must be
    /// self-contained) and therefore deliberately **not** exposed through
    /// `source()`: a chain-walking printer such as the CLI's `anyhow`
    /// `{:#}` would otherwise render the same text twice (acetone-cbl.3).
    /// It is rendered through `reason`, which gives the whole chain of
    /// causes that a plain `{}` of a `gix::Error` leaves out.
    #[error("git backend error while {context}: {}", reason(cause))]
    Backend {
        /// What the store was doing.
        context: &'static str,
        /// The underlying error.
        cause: Box<dyn std::error::Error + Send + Sync + 'static>,
    },
}

/// The most bytes of an underlying error's text a message repeats.
const MAX_REASON_LEN: usize = 2048;

/// The text of an underlying error, for one of ours to carry.
///
/// `{:#}` because a `gix::Error` shows only its outermost message, not the
/// causes, under a plain `{}`. Cut at [`MAX_REASON_LEN`] because gix repeats
/// the input it could not parse, such as a whole damaged ref file.
pub(crate) fn reason(error: &impl std::fmt::Display) -> String {
    let mut text = format!("{error:#}");
    if text.len() > MAX_REASON_LEN {
        text.truncate(text.floor_char_boundary(MAX_REASON_LEN));
        text.push_str("… (cut short)");
    }
    text
}

impl StoreError {
    /// Wrap a backend error with operation context.
    pub(crate) fn backend(
        context: &'static str,
        cause: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        StoreError::Backend {
            context,
            cause: Box::new(cause),
        }
    }

    pub(crate) fn corrupt(context: &'static str, reason: impl Into<String>) -> Self {
        StoreError::Corrupt {
            context,
            reason: reason.into(),
        }
    }
}
