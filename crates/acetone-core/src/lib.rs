//! # acetone-core — the acetone library API
//!
//! acetone is an embedded, single-node, **version-controlled labelled property
//! graph**: Dolt-style prolly trees stored in a git-compatible object store,
//! queried with openCypher, operated as a workbench (spec §7, §8). This crate
//! is the **real product surface** — the single dependency a library consumer
//! adds. The `acetone` CLI is a thin client over the same crates.
//!
//! ## Stability
//!
//! Everything re-exported flat at this crate root is **frozen** (ADR-0046):
//! a patch release only adds to it, and a breaking change needs a new minor
//! version. The root is usable on its own (ADR-0145): every acetone type that a
//! root item's methods, public fields or variants use is at the root too, apart
//! from the two raw storage types named under *Deep access* below.
//! `tests/surface.rs` checks that, and the committed public-API snapshots guard
//! the list and the signatures. `STABILITY.md` has the list and the policy in
//! full.
//!
//! ```no_run
//! use acetone_core::{InitOptions, Repository, Session};
//!
//! let repo = Repository::init("graph.git".as_ref(), InitOptions::default())?;
//! let session = Session::new(&repo);
//! let outcome = session.run("MATCH (n) RETURN count(n)")?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! ## Deep access (unstable)
//!
//! The constituent crates are also re-exported as modules — [`graph`],
//! [`model`], [`cypher`], [`store`] — for full access to everything they
//! expose. What can be reached **only** through these modules is not frozen and
//! may change in any release. Raw storage is there on purpose: the
//! [`GitStore`](store::GitStore) that [`Repository::store`] returns and that a
//! [`FormatTransform`] is given, and the prolly-tree root behind a [`MapRoot`].

#![forbid(unsafe_code)]

// ─── Deep access (unstable — see the crate docs) ────────────────────────────
// The whole constituent-crate surface, for consumers who accept churn.
pub use acetone_cypher as cypher;
pub use acetone_graph as graph;
pub use acetone_model as model;
pub use acetone_store as store;

// ─── The frozen surface (ADR-0046, ADR-0145) ─────────────────────────────────
// Changes here are semver-significant: additive in a patch release, breaking in
// a minor one. A type that an item here uses must be here too; a test checks it.

// Repository, transactions and history.
pub use acetone_graph::ConflictBase;
pub use acetone_graph::GraphRefNamespace;
pub use acetone_graph::repo::{
    AttachOutcome, DEFAULT_BRANCH, DEFAULT_WORKSPACE, InitOptions, LogEntry, RenamePolicy,
    Repository, ResolveSide, Snapshot, Transaction,
};
// The migrate escape hatch.
pub use acetone_graph::{FormatTransform, MigrateJournal, MigrateReport, Rechunk, rewrite_history};
// Merges, and the conflicts they leave. `NamedProperties` is what
// `Transaction::resolve_node` and `resolve_edge` take (ADR-0088).
pub use acetone_graph::conflicts::{NamedProperties, WorkspaceConflict};
pub use acetone_graph::merge::{
    CellConflict, ConflictMap, Endpoint, GraphViolation, MergeConflict, MergeOutcome,
};
// Diffs.
pub use acetone_graph::diff::{ChangeKind, EdgeChange, GraphDiff, NodeChange};
// The integrity check: of an open repository, or of a path that may not open.
pub use acetone_graph::fsck::{
    Finding, FindingKind, FsckReport, MapId, Origin, Severity, check as fsck,
    check_path_graph as fsck_path,
};

/// `GraphError` is `#[non_exhaustive]` from 0.4 (`acetone-fht`): match it with
/// a wildcard arm and the variants added by each release — `NothingToCommit`
/// in 0.3.1, `Constraints` in 0.8 — stop breaking your build.
///
/// ```
/// use acetone_core::GraphError;
/// fn describe(e: &GraphError) -> &'static str {
///     match e {
///         GraphError::NothingToCommit => "nothing to commit",
///         _ => "something else",
///     }
/// }
/// assert_eq!(describe(&GraphError::NothingToCommit), "nothing to commit");
/// ```
///
/// **This example illustrates the attribute; the freeze gate guards it.**
/// `crates/acetone-graph/public-api.txt` signature-tracks this type in its
/// hosting crate (variants, methods and attributes included, `acetone-7qw.20`),
/// so removing the attribute — or removing a variant (`acetone-7qw.5`) — is a
/// snapshot diff that fails CI until deliberately re-blessed. The core snapshot
/// still records only the re-export by name; the signature coverage lives in
/// the per-crate snapshots (see STABILITY.md, "How it is enforced").
pub use acetone_graph::GraphError;
// What its variants carry.
pub use acetone_graph::constraints::{ConstraintViolation, ConstraintViolations};
pub use acetone_graph::projection::ProjectionError;
pub use acetone_graph::{DirectoryContents, ImportError, LargeEntry, TooLarge, UntypedColumn};

// The governed query entry point (ADR-0039) and its caps/result (ADR-0036/0043).
pub use acetone_cypher::exec::{QueryLimits, QueryResult, ResourceLimit, WriteSummary};
pub use acetone_cypher::session::{Outcome, QueryError, Session};
// What the variants of `QueryError` carry.
pub use acetone_cypher::bind::error::{BindError, Suggestion};
pub use acetone_cypher::exec::ExecError;
pub use acetone_cypher::persist::{PersistError, SaveError};
pub use acetone_cypher::{ParseError, Span};
// The runtime value type of the query interface — the element type of
// `QueryResult` rows and of the `run_with` parameter map (ADR-0038). Distinct
// from the stored-domain `Value` below: this is what queries *return and take*.
// Re-exported (and thus frozen by name, not only via the cypher snapshot) so
// the query API is nameable end-to-end without reaching into the unstable
// `cypher` module.
pub use acetone_cypher::exec::Value as QueryValue;
pub use acetone_cypher::exec::value::{EntityId, NodeValue, PathValue, RelValue, Ternary};

// The stored value domain, keys and records — what you put and get.
pub use acetone_model::coerce::CoercionError;
pub use acetone_model::graph_keys::{EdgeKey, GraphKeyError, IndexEntry, NodeKey};
pub use acetone_model::keys::{KeyDecodeError, KeyEncodeError};
pub use acetone_model::records::{EdgeRecord, NodeRecord, RecordDecodeError, RecordEncodeError};
pub use acetone_model::values::{ValueDecodeError, ValueEncodeError};
pub use acetone_model::{Date, DateTime, Duration, Time, Value};

// The schema — what `Transaction::put_schema` takes.
pub use acetone_model::schema::{
    IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry, SchemaError,
};

// The manifest a save returns, and the chunk sizes a repository is made with.
pub use acetone_model::manifest::{LabelMap, Manifest, ManifestDecodeError, MapRoot};
pub use acetone_prolly::{ChunkParams, ProllyError};

// The store: identity, object format, signatures and `gc`.
pub use acetone_store::{
    Bytes, ConsolidateOptions, ConsolidateStats, Hash, ObjectFormat, RefSwing, Signature,
    StoreError,
};
