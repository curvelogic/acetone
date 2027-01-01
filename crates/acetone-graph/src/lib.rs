//! Graph semantics and repository plumbing for acetone (spec §2–§4, §6).
//!
//! - [`repo::Repository`] — init/open a repository, standalone or inside a
//!   code repository; a workspace manifest for each worktree, branches as
//!   ordinary git refs, commits as real git commits carrying the manifest
//!   and anchoring the complete chunk set of the version; and the
//!   operations over versions, `merge`, `gc` and `reindex` among them;
//! - [`repo::Transaction`] — the single-writer transaction (spec §4):
//!   staged mutations, the schema's constraints enforced at the save
//!   ([`constraints`], ADR-0129), derived maps kept in step ([`index`]),
//!   and an atomic workspace advance by compare-and-swap;
//! - [`repo::Snapshot`] — readers pinned to immutable manifests (MVCC;
//!   snapshot isolation by construction);
//! - [`lock::WriteLock`] — the single-writer lock file;
//! - [`mod@diff`], [`merge`] and [`conflicts`] — the changes between two
//!   versions, their three-way merge, and its conflicts as data;
//! - [`mod@import`] and [`projection`] — loading a declarative source, and the
//!   graph as rows;
//! - [`mod@fsck`] — the integrity verifier (spec §7): chunks, manifests,
//!   derived maps and constraints over every workspace and every reachable
//!   commit;
//! - [`migrate`] — rewriting history to another chunk profile or storage
//!   version.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod cell_merge;
pub mod conflicts;
pub mod constraints;
pub mod diff;
pub mod error;
mod floats;
pub mod fsck;
pub mod import;
pub mod index;
mod key_types;
pub mod lock;
pub mod merge;
mod merge_base;
pub mod migrate;
mod mistyped;
mod names;
pub mod projection;
pub mod refns;
pub mod repo;
mod secondary;
mod sizes;

pub use error::{DirectoryContents, GraphError};
pub use fsck::{Finding, FindingKind, FsckReport, MapId, Origin, Severity, check as fsck};
pub use import::{
    EndpointRef, ImportError, ImportOptions, ImportOutcome, ImportRecord, Provenance,
    SourceExtractor, SourceField, run as import,
};
pub use key_types::UntypedColumn;
pub use lock::WriteLock;
pub use merge_base::ConflictBase;
pub use migrate::{
    FormatTransform, MigrateJournal, MigrateReport, Rechunk, pending_migration, rewrite_history,
};
pub use refns::GraphRefNamespace;
pub use repo::{
    DEFAULT_BRANCH, DEFAULT_WORKSPACE, InitOptions, LogEntry, Repository, Snapshot, Transaction,
};
pub use sizes::{LargeEntry, TooLarge};
