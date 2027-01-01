//! `fsck`: verify a repository's chunk reachability and manifest
//! integrity (spec §7, ADR-0012).
//!
//! [`check`] first compares every pack and pack index with its checksum
//! ([`GitStore::check_packs`]), because one damaged file makes each object in
//! it look missing. Then it walks every version a repository can reach — the
//! workspace of each worktree, whichever one it runs in (ADR-0143), and every
//! commit reachable from `refs/heads/*`, `refs/tags/*` and each worktree's
//! detached `HEAD` (a lightweight tag is walked
//! like a branch; an annotated tag is peeled to its target commit, which is
//! then verified like any other — acetone-8t3). Symbolic refs under every walked
//! namespace are resolved and verified the same way; one that resolves to
//! nothing (dangling or unborn) is named as an advisory rather than
//! silently skipped (acetone-5lo). For each version it confirms:
//!
//! 1. **Manifest integrity**: the manifest bytes exist and decode under
//!    the strict decoder; its map roots have valid heights.
//! 2. **Chunk reachability**: every chunk transitively reachable from each
//!    map root is present in the store and decodes as a valid prolly node
//!    consistent with its position — with **missing** chunks reported
//!    distinctly from **corrupt** ones
//!    ([`acetone_prolly::verify_reachable`]).
//!
//!    Every object read, chunk or not, is hashed and compared with its
//!    address, so one that is well formed but wrong is reported too.
//! 3. **Records** (error): every entry of every map decodes as what that map
//!    holds. The checks below need whole maps, so each is skipped when a map
//!    it reads has an entry that does not.
//! 4. **Reverse edges** (error): `edges_rev` is exactly the map `edges_fwd`
//!    implies (spec §3.3, Invariant #5).
//! 5. **Indexes** (error): every declared `idx/<name>` map is exactly the map
//!    `nodes` implies (Invariant #5), every declared index is present,
//!    and no undeclared one is.
//! 6. **Secondary labels** (error): the `secondary_labels` map is exactly the
//!    one `nodes` implies (ADR-0139).
//! 7. **Mistyped labels** (error): the manifest's list of the labels that a node
//!    contradicts is the one `nodes` and `schema` imply (ADR-0141, ADR-0142).
//!
//!    Checks 4 to 6 work out the root the source map implies, in memory, and
//!    compare roots, so a missing entry, a wrong value and a tree that is not
//!    canonical are all caught. A query reads these maps, so a wrong one
//!    gives wrong answers, as does a wrong list of mistyped labels. `acetone
//!    reindex` rebuilds them all.
//! 8. **Workspace base** (error): what a workspace records of the commit it
//!    started from can be read (ADR-0089). The commit itself may be gone.
//! 9. **History-independence spot-check** (error): the primary content maps
//!    are the canonical prolly tree for their contents — rebuilding a map from
//!    what it holds reproduces its root (Invariant #1). A mismatch is damage
//!    or a foreign, non-canonical writer.
//!
//! The result is structured data, not a boolean: a healthy repository
//! yields an empty [`FsckReport`], and every finding names the ref/commit,
//! the map and (for chunk faults) the offending chunk. The library API is
//! deliberately CLI-free; `acetone fsck` renders it.
//!
//! # What was not checked
//!
//! A ref of acetone's own that is damaged or symbolic is an error: the commands
//! that read it stop there.
//!
//! A check that cannot run is a finding too ([`FindingKind::Unverified`]),
//! never a pass. Findings that share a kind and a map are named up to a limit
//! and then counted, so [`FsckReport::error_count`] can be more than the
//! number of lines.
//!
//! # Totality
//!
//! `check` treats every version it enumerates as untrusted: a manifest
//! that will not decode, a branch tip that is not a commit, a missing
//! workspace blob and every kind of chunk damage become **findings**, not
//! aborts or panics. Only a failure of the enumeration primitives
//! themselves (listing refs) propagates as [`GraphError`].

use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::rc::Rc;

use acetone_model::Value;
use acetone_model::coerce::equal_number;
use acetone_model::display;
use acetone_model::graph_keys::{EdgeKey, IndexEntry, LabelEntry, NodeKey};
use acetone_model::keys::decode_key;
use acetone_model::manifest::{LabelMap, Manifest, MapRoot};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{KIND_INDEX, KIND_LABEL, KIND_RTYPE, SchemaEntry};
use acetone_prolly::{
    ChunkFaultKind, ChunkParams, ChunkWalker, build_sorted, scan, verify_reachable,
};
use acetone_store::{ChunkStore, CommitStore, GitStore, Hash, RefStore, StoreError};

use crate::conflicts::WorkspaceConflict;
use crate::constraints::{
    ConstraintViolation, Definitions, REPORT_LIMIT, contradicted_labels, cut,
};
use crate::error::GraphError;
use crate::merge::ConflictMap;
use crate::names::reserved_graph_name;
use crate::refns::GraphRefNamespace;
use crate::repo::{
    Repository, Snapshot, WORKSPACE_REF_PREFIX, WORKTREE_ANCHOR_PREFIX,
    WORKTREE_GRAPH_ANCHOR_PREFIX, WORKTREE_WORKSPACE_REF,
};
use acetone_store::{AnchorCache, OtherWorktree, PackFaultKind, WorkspaceAnchors};

/// How serious a [`Finding`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// The version is damaged: data cannot be read back faithfully.
    Error,
    /// A consistency property not yet enforced by the write path is
    /// violated, but the data is structurally intact.
    Advisory,
}

/// What kind of problem a [`Finding`] records (ADR-0012).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindingKind {
    /// A manifest blob is missing, the wrong object kind, or does not
    /// decode under the strict decoder.
    Manifest,
    /// The record of the commit that a workspace started from (ADR-0089) is
    /// missing or cannot be read, so its changes cannot be committed.
    WorkspaceBase,
    /// A ref target or ancestor reachable from `refs/heads/*` is not a
    /// readable acetone commit.
    Commit,
    /// A map root transitively references a chunk absent from the store.
    MissingChunk,
    /// A chunk exists but does not hash to its address, is not a valid prolly
    /// node at its position, or could not be returned by the store.
    CorruptChunk,
    /// A map root records a height outside `1..=MAX_HEIGHT` (in practice
    /// unreachable via the strict decoder; kept so the walk stays total).
    MapRoot,
    /// An entry of a map does not decode as what that map holds. The chunk it
    /// is in is sound, so only decoding finds it.
    UndecodableRecord,
    /// The reverse edge map is not the one `edges_fwd` implies (a derived-map
    /// divergence, Invariant #5). An advisory up to 0.7.0. Repairable with
    /// `acetone reindex`.
    EdgeAsymmetry,
    /// A declared index map is not the one `nodes` implies (a derived-map
    /// divergence, Invariant #5), is missing, or has no declaration. An
    /// advisory up to 0.7.0. Repairable with `acetone reindex`.
    IndexInconsistency,
    /// The map of secondary labels is not the one `nodes` implies (a derived-map
    /// divergence, Invariant #5). Repairable with `acetone reindex`.
    LabelInconsistency,
    /// The list of labels that a node contradicts is not the one `nodes` and
    /// `schema` imply (ADR-0141). Repairable with `acetone reindex`.
    MistypedInconsistency,
    /// A map's stored prolly tree is not the canonical tree for its contents:
    /// rebuilding the map from what it holds yields a different root
    /// (Invariant #1 — history independence). Real damage or a foreign writer.
    HistoryIndependence,
    /// An edge in `edges_fwd` references an endpoint node absent from `nodes`
    /// (referential integrity, ADR-0028 / Invariant #3). The write path now
    /// rejects this, but an older or foreign-written repository may carry one.
    DanglingEdge,
    /// A commit's `.acetone/chunks/` anchor tree does not cover every
    /// chunk its manifest reaches: the version verifies clean TODAY, but
    /// a foreign `git gc` may prune the unanchored chunks later — the
    /// clean-now-gone-later class (acetone-5a8).
    AnchorIncomplete,
    /// Something was not checked, and is named rather than passed over. An
    /// advisory for a symbolic branch or tag that leads to nothing, for a check that
    /// needs a map already reported as damaged, and for a pack with no index.
    /// An error when a check failed to run and no other finding says why.
    Unverified,
    /// A pack, a pack index or a multi-pack index is damaged or lacks its
    /// other half. The objects in it can then be reported missing or corrupt
    /// as well, one by one; this names the file that is the cause.
    PackFile,
    /// Advisory: a label gives a key property no type (ADR-0136), so `1` and
    /// `1.0` name two nodes there. Versions up to 0.7.0 allowed it. Named for
    /// each workspace and branch as it is now, since an old commit cannot be
    /// repaired; once where several hold the same graph.
    UntypedKey,
    /// Advisory: a node breaches a declared schema constraint (existence,
    /// declared property type, or UNIQUE, spec §2), or contradicts the key its
    /// label declares (ADR-0094); or a relationship breaches a declared property
    /// type, lacks the discriminator its type declares, or has a type that the
    /// schema does not declare (ADR-0126). The write and import paths
    /// now enforce these (acetone-9gw, ADR-0066), but a repository written
    /// before enforcement — or by a foreign tool — may carry breaches; fsck
    /// names them without failing, because the data is structurally intact.
    ///
    /// A declared-type breach on a node costs speed too: a lookup of a text value
    /// scans the label until the breach is mended (ADR-0141). So does a key that
    /// is contradicted, for every lookup by it (ADR-0142).
    ConstraintViolation,
}

impl FindingKind {
    fn severity(&self) -> Severity {
        match self {
            FindingKind::Unverified
            | FindingKind::UntypedKey
            | FindingKind::ConstraintViolation => Severity::Advisory,
            _ => Severity::Error,
        }
    }

    /// A few words for the line that counts findings of this kind.
    fn describe(&self) -> &'static str {
        match self {
            FindingKind::Manifest => "manifest",
            FindingKind::WorkspaceBase => "workspace base",
            FindingKind::Commit => "commit",
            FindingKind::MissingChunk => "missing chunk",
            FindingKind::CorruptChunk => "corrupt chunk",
            FindingKind::MapRoot => "map root",
            FindingKind::UndecodableRecord => "entry that does not decode",
            FindingKind::EdgeAsymmetry => "wrong reverse edge map",
            FindingKind::IndexInconsistency => "wrong index",
            FindingKind::LabelInconsistency => "wrong map of secondary labels",
            FindingKind::MistypedInconsistency => "wrong list of mistyped labels",
            FindingKind::HistoryIndependence => "map not in canonical form",
            FindingKind::DanglingEdge => "relationship without an end node",
            FindingKind::AnchorIncomplete => "incomplete anchor tree",
            FindingKind::Unverified => "not checked",
            FindingKind::UntypedKey => "key with no declared type",
            FindingKind::ConstraintViolation => "breach of a constraint or key",
            FindingKind::PackFile => "pack file",
        }
    }
}

/// The version a finding belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// A workspace manifest, named by its full ref.
    Workspace {
        /// The ref. One that is private to another worktree starts, as git has
        /// it, with `main-worktree/` or `worktrees/<id>/`.
        reference: String,
    },
    /// A commit reachable from a branch, a tag or a detached `HEAD`.
    Commit {
        /// The ref the commit was reached from.
        reference: String,
        /// The commit's address.
        commit: Hash,
    },
    /// A file of the object store that belongs to no one version.
    File {
        /// Where the file is.
        path: PathBuf,
    },
    /// A ref that resolved to no object at all (e.g. a dangling symbolic
    /// ref), so there is no version to attribute the finding to.
    Ref {
        /// The full ref name.
        reference: String,
    },
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Origin::Workspace { reference } => write!(f, "workspace {reference}"),
            Origin::Commit { reference, commit } => write!(f, "commit {commit} (via {reference})"),
            Origin::File { path } => write!(f, "file {}", path.display()),
            Origin::Ref { reference } => write!(f, "ref {reference}"),
        }
    }
}

/// Which map within a manifest a finding concerns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapId {
    /// The `nodes` map.
    Nodes,
    /// The `schema` map.
    Schema,
    /// The `edges_fwd` map.
    EdgesFwd,
    /// The `edges_rev` map.
    EdgesRev,
    /// A declared index map `idx/<name>`.
    Index(String),
    /// The `secondary_labels` map.
    SecondaryLabels,
    /// The `conflicts` map (present only mid-merge).
    Conflicts,
}

impl fmt::Display for MapId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MapId::Nodes => f.write_str("nodes"),
            MapId::Schema => f.write_str("schema"),
            MapId::EdgesFwd => f.write_str("edges_fwd"),
            MapId::EdgesRev => f.write_str("edges_rev"),
            MapId::Index(name) => write!(f, "index {name}"),
            MapId::SecondaryLabels => f.write_str("secondary_labels"),
            MapId::Conflicts => f.write_str("conflicts"),
        }
    }
}

/// One problem `fsck` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// How serious it is.
    pub severity: Severity,
    /// What kind of problem.
    pub kind: FindingKind,
    /// The version it belongs to.
    pub origin: Origin,
    /// The map within the manifest, when the problem is map-specific.
    pub map: Option<MapId>,
    /// The offending chunk, for chunk-level faults.
    pub chunk: Option<Hash>,
    /// Human-readable detail.
    pub detail: String,
    /// How many problems this stands for: one, except in the line that closes
    /// a long list by counting what it leaves out.
    pub stands_for: usize,
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sev = match self.severity {
            Severity::Error => "error",
            Severity::Advisory => "advisory",
        };
        write!(f, "[{sev}] {}", self.origin)?;
        if let Some(map) = &self.map {
            write!(f, " / {map}")?;
        }
        if let Some(chunk) = &self.chunk {
            write!(f, " / chunk {chunk}")?;
        }
        write!(f, ": {}", self.detail)
    }
}

/// The result of an [`fsck`](check) run: an empty [`Self::findings`] means
/// the repository is intact.
#[derive(Debug, Clone, Default)]
pub struct FsckReport {
    /// Every problem found, in discovery order.
    pub findings: Vec<Finding>,
}

impl FsckReport {
    /// Whether the repository is entirely clean — no findings of any
    /// severity, advisories included.
    pub fn is_clean(&self) -> bool {
        self.findings.is_empty()
    }

    /// Whether any finding is an [`Severity::Error`] (damage, as opposed to
    /// an advisory).
    pub fn has_errors(&self) -> bool {
        self.findings.iter().any(|f| f.severity == Severity::Error)
    }

    /// The error-severity findings.
    pub fn errors(&self) -> impl Iterator<Item = &Finding> {
        self.findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
    }

    /// The advisory-severity findings.
    pub fn advisories(&self) -> impl Iterator<Item = &Finding> {
        self.findings
            .iter()
            .filter(|f| f.severity == Severity::Advisory)
    }

    /// How many errors were found, those only counted included.
    pub fn error_count(&self) -> usize {
        self.errors().map(|f| f.stands_for).sum()
    }

    /// How many advisories were found, those only counted included.
    pub fn advisory_count(&self) -> usize {
        self.advisories().map(|f| f.stands_for).sum()
    }
}

/// Collects findings, naming the first [`REPORT_LIMIT`] that share a kind, a
/// severity and a map, and counting the rest. Without the limit one fault in a
/// chunk that a thousand commits share would be a thousand lines, and hide the
/// next fault.
#[derive(Default)]
struct Findings {
    /// The findings named, in the order found.
    named: Vec<Finding>,
    groups: Vec<Group>,
    /// What was found in refs that several graphs share, if several are checked
    /// in turn: each pass walks those refs again, and a repeat is not counted.
    shared: Option<HashSet<String>>,
}

/// The findings of one kind and severity in one map.
struct Group {
    severity: Severity,
    kind: FindingKind,
    map: Option<MapId>,
    named: usize,
    unnamed: Option<Unnamed>,
}

/// The findings of a [`Group`] beyond the limit.
struct Unnamed {
    count: usize,
    /// How many versions they are in. The findings of one version come
    /// together, so comparing with the last one is enough to count.
    versions: usize,
    first: Origin,
    last: Origin,
}

impl Findings {
    fn push(&mut self, kind: FindingKind, origin: &Origin, map: Option<MapId>, detail: String) {
        self.add(kind.severity(), kind, origin, map, None, || detail);
    }

    /// A check that did not run to its end. As an advisory when the reason is
    /// damage that has its own finding; as an error when nothing else says that
    /// something is wrong, so that `fsck` cannot pass what it did not check.
    fn not_checked(
        &mut self,
        severity: Severity,
        origin: &Origin,
        map: Option<MapId>,
        detail: String,
    ) {
        self.add(severity, FindingKind::Unverified, origin, map, None, || {
            detail
        });
    }

    /// Record one finding. `detail` is called only if it will be named.
    fn add(
        &mut self,
        severity: Severity,
        kind: FindingKind,
        origin: &Origin,
        map: Option<MapId>,
        chunk: Option<Hash>,
        detail: impl FnOnce() -> String,
    ) {
        // A branch or tag belongs to one graph, so only the rest can repeat.
        let mut detail = Some(detail);
        let mut made = None;
        if let Some(shared) = &mut self.shared
            && !matches!(origin, Origin::Commit { .. })
        {
            let text = detail.take().map(|detail| detail()).unwrap_or_default();
            let whole = format!("{:?}", (severity, &kind, origin, &map, &chunk, &text));
            if !shared.insert(whole) {
                return;
            }
            made = Some(text);
        }
        let same = |g: &Group| g.severity == severity && g.kind == kind && g.map == map;
        let at = self.groups.iter().position(same).unwrap_or_else(|| {
            self.groups.push(Group {
                severity,
                kind: kind.clone(),
                map: map.clone(),
                named: 0,
                unnamed: None,
            });
            self.groups.len() - 1
        });
        let group = &mut self.groups[at];
        if group.named < REPORT_LIMIT {
            group.named += 1;
            self.named.push(Finding {
                severity,
                kind,
                origin: origin.clone(),
                map,
                chunk,
                detail: made
                    .or_else(|| detail.map(|detail| detail()))
                    .unwrap_or_default(),
                stands_for: 1,
            });
            return;
        }
        match &mut group.unnamed {
            Some(unnamed) => {
                unnamed.count += 1;
                if unnamed.last != *origin {
                    unnamed.versions += 1;
                    unnamed.last = origin.clone();
                }
            }
            None => {
                group.unnamed = Some(Unnamed {
                    count: 1,
                    versions: 1,
                    first: origin.clone(),
                    last: origin.clone(),
                });
            }
        }
    }

    /// The report: the findings named, then one line for each group that has
    /// more.
    fn finish(self) -> FsckReport {
        let mut findings = self.named;
        for group in self.groups {
            let Some(unnamed) = group.unnamed else {
                continue;
            };
            let spread = match unnamed.versions {
                1 => String::new(),
                n => format!(", in this and {} more place(s)", n - 1),
            };
            findings.push(Finding {
                severity: group.severity,
                detail: format!(
                    "… and {} more of this kind ({}){spread}; only the first {REPORT_LIMIT} \
                     are listed",
                    unnamed.count,
                    group.kind.describe(),
                ),
                kind: group.kind,
                origin: unnamed.first,
                map: group.map,
                chunk: None,
                stands_for: unnamed.count,
            });
        }
        FsckReport { findings }
    }
}

/// The memo identity of one map root: `(chunk hash, height)`. The hash alone
/// is not enough — see [`Verified::roots`].
type RootKey = (Hash, u32);

/// The [`RootKey`] of a manifest map root.
fn root_key(root: &MapRoot) -> RootKey {
    (root.hash, root.height)
}

/// Cross-version memoisation, so verifying deep history stays close to
/// O(distinct chunks) rather than O(history × tree): a map root, whole
/// manifest, or content-level check input set verified once is not
/// re-walked when a later version reuses it (acetone-7fe).
///
/// The content-level memos (`edge_symmetry`, `referential`, `canonical`,
/// `indexes`) record their input roots **before** the check runs, like
/// `manifests`: a shared *faulty* input set is therefore attributed only to
/// the first origin that reaches it — an under-attribution of the same
/// fault across origins, never a missed fault — and the O(distinct inputs)
/// bound holds even on damaged repositories.
#[derive(Default)]
struct Verified {
    /// Map roots confirmed to reach only intact chunks, keyed by
    /// **`(chunk hash, height)`**. The hash alone is not enough: what
    /// `verify_reachable` checks depends on the height too (it sets the
    /// root's expected level to `height - 1`), and the height lives in the
    /// manifest, not in the content-addressed chunk — so a manifest that
    /// pairs a known-good root hash with a *wrong* height must still be
    /// verified, and rejected, rather than skipped. (Chunk parameters are
    /// fixed per repository and do not affect the structural walk, so they
    /// are not part of the key.)
    roots: BTreeSet<RootKey>,
    /// The internal nodes and the anchor trees read so far, for
    /// [`check_anchor_completeness`]: a version costs reads only for those that
    /// no earlier one had.
    walker: ChunkWalker,
    anchors: AnchorCache,
    /// Manifest blob hashes already fully checked. Sound to key on the blob
    /// hash alone: the manifest bytes fix every `(root hash, height)` pair
    /// it names. A shared *damaged* manifest is therefore attributed only to
    /// the first origin that reaches it — an under-attribution of the same
    /// fault across origins, never a missed fault.
    manifests: BTreeSet<Hash>,
    /// The decoded entries of each map; see [`DecodedMap`]. The derived maps and
    /// the conflicts are only checked, so nothing of them is kept.
    schema: DecodedMap<SchemaEntry>,
    nodes: DecodedMap<(NodeKey, NodeRecord)>,
    edges: DecodedMap<(EdgeKey, EdgeRecord)>,
    edges_rev: DecodedMap<()>,
    index_entries: DecodedMap<()>,
    secondary_labels: DecodedMap<()>,
    conflicts: DecodedMap<()>,
    /// `(edges_fwd, edges_rev)` root pairs, with the chunk parameters, whose
    /// comparison has already run: its outcome is a pure function of those
    /// inputs, so an unchanged pair is not re-materialised for every commit
    /// that shares it (the deep-history amplification of acetone-7fe).
    edge_symmetry: BTreeSet<(RootKey, RootKey, ChunkParams)>,
    /// `(nodes, edges_fwd)` root pairs whose referential-integrity check
    /// has already run — it too materialises both maps in full.
    referential: BTreeSet<(RootKey, RootKey)>,
    /// Map roots whose canonical-tree (history-independence) rebuild has
    /// already run, keyed by root **and chunk parameters**: the canonical
    /// tree for the same contents differs under different parameters, and
    /// parameters live in the manifest, so a hostile manifest pairing a
    /// known root with different parameters must still be rebuilt.
    canonical: BTreeSet<(RootKey, ChunkParams)>,
    /// Index consistency inputs already checked: the check is a pure
    /// function of the schema (index definitions), the nodes map, the named
    /// index map and the chunk parameters.
    indexes: BTreeSet<(RootKey, RootKey, RootKey, String, ChunkParams)>,
    /// The `nodes` roots and maps of secondary labels that have been compared,
    /// with the chunk parameters.
    label_maps: BTreeSet<(RootKey, Option<RootKey>, ChunkParams)>,
    /// The `schema` and `nodes` roots and lists of mistyped labels that have been
    /// compared.
    mistyped: BTreeSet<(RootKey, RootKey, BTreeSet<String>)>,
    /// `(schema, nodes)` root pairs whose declared-constraint advisory has
    /// already run — a pure function of those two maps' contents
    /// (acetone-9gw).
    constraints: BTreeSet<(RootKey, RootKey)>,
    /// `(schema, nodes)` root pairs whose labels' key properties have been
    /// checked for a type.
    key_types: BTreeSet<(RootKey, RootKey)>,
    /// `(schema, edges_fwd)` root pairs whose relationship property types have
    /// been checked.
    rel_types: BTreeSet<(RootKey, RootKey)>,
}

/// One content map's entries, decoded once per root and shared by every check
/// that needs them.
///
/// Only the last root's entries are kept, so a check over a long history holds
/// one version of each map. Consecutive versions usually share a root.
struct DecodedMap<T> {
    /// Roots whose entries have been decoded, and whether all of them did. The
    /// faults were reported against the first origin that reached the root.
    checked: std::collections::BTreeMap<RootKey, bool>,
    last: Option<(RootKey, Rc<Vec<T>>)>,
}

impl<T> Default for DecodedMap<T> {
    fn default() -> Self {
        DecodedMap {
            checked: Default::default(),
            last: None,
        }
    }
}

impl<T> DecodedMap<T> {
    /// Decode the map at `root` unless that has been done, reporting each entry
    /// that fails. Whether every entry decodes.
    fn check(
        &mut self,
        map: &MapAt<'_>,
        decode: impl Fn(&[u8], &[u8]) -> Result<T, String>,
        report: &mut Findings,
    ) -> bool {
        match self.checked.get(&root_key(map.root)) {
            Some(sound) => *sound,
            None => self.entries(map, decode, report).is_some(),
        }
    }

    /// The map's entries, or `None` if any does not decode.
    fn entries(
        &mut self,
        map: &MapAt<'_>,
        decode: impl Fn(&[u8], &[u8]) -> Result<T, String>,
        report: &mut Findings,
    ) -> Option<Rc<Vec<T>>> {
        let key = root_key(map.root);
        if let Some((last, entries)) = &self.last
            && *last == key
        {
            return Some(Rc::clone(entries));
        }
        let first_visit = match self.checked.get(&key) {
            Some(false) => return None,
            Some(true) => false,
            None => true,
        };
        let (entries, sound) = decode_entries(map, decode, first_visit, report);
        self.checked.insert(key, sound);
        if !sound {
            return None;
        }
        let entries = Rc::new(entries);
        self.last = Some((key, Rc::clone(&entries)));
        Some(entries)
    }
}

/// One map of one version: what [`decode_entries`] reads and blames.
struct MapAt<'a> {
    store: &'a GitStore,
    origin: &'a Origin,
    id: MapId,
    root: &'a MapRoot,
    params: ChunkParams,
}

impl MapAt<'_> {
    fn undecodable(&self, detail: String, report: &mut Findings) {
        report.push(
            FindingKind::UndecodableRecord,
            self.origin,
            Some(self.id.clone()),
            detail,
        );
    }
}

/// Decode every entry of a structurally sound map. Unless this is a repeat of
/// an earlier decode (`first_visit` false), report those that fail. A map
/// that cannot be read is reported either way, since the earlier decode did
/// read it. Returns the entries that decode, and whether that is the whole map.
fn decode_entries<T>(
    map: &MapAt<'_>,
    decode: impl Fn(&[u8], &[u8]) -> Result<T, String>,
    first_visit: bool,
    report: &mut Findings,
) -> (Vec<T>, bool) {
    let mut entries = Vec::new();
    let items = map
        .root
        .to_root(map.params)
        .and_then(|root| scan(map.store, &root, ..));
    let items = match items {
        Ok(items) => items,
        Err(err) => {
            map.undecodable(format!("the map could not be read: {err}"), report);
            return (entries, false);
        }
    };
    let mut sound = true;
    for item in items {
        let (key, value) = match item {
            Ok(item) => item,
            Err(err) => {
                let detail = format!("the map could not be read to its end: {err}");
                map.undecodable(detail, report);
                return (entries, false);
            }
        };
        match decode(&key, &value) {
            Ok(entry) => entries.push(entry),
            Err(reason) => {
                sound = false;
                if first_visit {
                    map.undecodable(reason, report);
                }
            }
        }
    }
    (entries, sound)
}

/// The start of a key that does not decode, in hex.
fn raw_key(key: &[u8]) -> String {
    const SHOWN: usize = 32;
    let hex: String = key.iter().take(SHOWN).map(|b| format!("{b:02x}")).collect();
    let more = if key.len() > SHOWN { "…" } else { "" };
    format!("0x{hex}{more}")
}

fn decode_schema(key: &[u8], value: &[u8]) -> Result<SchemaEntry, String> {
    let entry = schema_entry_name(key)?;
    SchemaEntry::decode(key, value).map_err(|err| format!("{entry} does not decode: {err}"))
}

/// What the schema entry at `key` declares, for a message, or why the key does
/// not decode.
fn schema_entry_name(key: &[u8]) -> Result<String, String> {
    let fault = |err: &dyn fmt::Display| {
        let key = raw_key(key);
        format!("schema entry {key} does not decode: {err}")
    };
    let tuple = decode_key(key).map_err(|err| fault(&err))?;
    let [Value::String(kind), Value::String(name)] = tuple.as_slice() else {
        return Err(fault(&"its key is not a kind and a name"));
    };
    let kind = match kind.as_str() {
        KIND_LABEL => "label",
        KIND_RTYPE => "relationship type",
        KIND_INDEX => "index",
        _ => return Err(fault(&"its key names an unknown kind")),
    };
    Ok(format!(
        "the schema entry of {kind} {}",
        display::format_label(name)
    ))
}

fn decode_node(key: &[u8], value: &[u8]) -> Result<(NodeKey, NodeRecord), String> {
    let node = NodeKey::decode(key)
        .map_err(|err| format!("node key {} does not decode: {err}", raw_key(key)))?;
    match NodeRecord::decode(value) {
        Ok(record) => Ok((node, record)),
        Err(err) => Err(format!(
            "the record of node {} does not decode: {err}",
            display::format_node_key(&node)
        )),
    }
}

fn decode_edge(key: &[u8], value: &[u8]) -> Result<(EdgeKey, EdgeRecord), String> {
    let edge = EdgeKey::decode_fwd(key)
        .map_err(|err| format!("relationship key {} does not decode: {err}", raw_key(key)))?;
    match EdgeRecord::decode(value) {
        Ok(record) => Ok((edge, record)),
        Err(err) => Err(format!(
            "the record of relationship {} does not decode: {err}",
            display::format_edge_key(&edge)
        )),
    }
}

fn decode_edge_rev(key: &[u8], _: &[u8]) -> Result<(), String> {
    EdgeKey::decode_rev(key).map(drop).map_err(|err| {
        let key = raw_key(key);
        format!("reverse edge entry {key} does not decode: {err}; {REINDEX_HINT}")
    })
}

fn decode_index(key: &[u8], _: &[u8]) -> Result<(), String> {
    IndexEntry::decode(key).map(drop).map_err(|err| {
        let key = raw_key(key);
        format!("index entry {key} does not decode: {err}; {REINDEX_HINT}")
    })
}

fn decode_label_entry(key: &[u8], _: &[u8]) -> Result<(), String> {
    LabelEntry::decode(key).map(drop).map_err(|err| {
        let key = raw_key(key);
        format!("secondary label entry {key} does not decode: {err}; {REINDEX_HINT}")
    })
}

fn decode_conflict(key: &[u8], _: &[u8]) -> Result<(), String> {
    let fault = |err: &dyn fmt::Display| {
        let key = raw_key(key);
        format!("conflict entry {key} does not decode: {err}")
    };
    let (map, cell_key) = match crate::conflicts::decode_entry(key).map_err(|err| fault(&err))? {
        Some(WorkspaceConflict::Cell { map, key, .. }) => (map, key),
        // A graph violation's entry is a marker: nothing reads its details.
        _ => return Ok(()),
    };
    // The entry holds the key of the record in conflict. Listing or resolving
    // the conflict decodes it for a node or relationship; a schema key is used
    // undecoded, so a bad one would not be noticed there.
    match map {
        ConflictMap::Schema => schema_entry_name(&cell_key).map(drop),
        ConflictMap::Nodes => NodeKey::decode(&cell_key)
            .map(drop)
            .map_err(|err| err.to_string()),
        ConflictMap::Edges => EdgeKey::decode_fwd(&cell_key)
            .map(drop)
            .map_err(|err| err.to_string()),
    }
    .map_err(|err| fault(&err))
}

/// Verify a repository's chunk reachability and manifest integrity.
///
/// Checks the workspace of every worktree, and every commit reachable from a
/// branch, a tag or a worktree's detached `HEAD`. See the module
/// docs for the finding taxonomy and totality guarantees. A clean
/// repository returns an [`FsckReport`] with no findings.
pub fn check(repo: &Repository) -> Result<FsckReport, GraphError> {
    // Scope to the opened graph's namespace (acetone-j6ui): a co-tenant
    // graph must fsck only its OWN branches and tags, never the user's
    // code branches sharing the repository — reporting those as findings
    // is a bug even for a single co-tenant graph today.
    let mut report = check_packs(repo.store());
    let mut findings = Findings::default();
    check_store(repo.store(), repo.namespace(), &mut findings)?;
    report.findings.extend(findings.finish().findings);
    Ok(report)
}

/// Verify the repository at `path` without first constructing a
/// [`Repository`] — so `fsck` runs even when the default workspace manifest is
/// **damaged or absent**, which is exactly when the diagnostic is needed
/// (acetone-zhp). [`Repository::open`] fail-fasts by decoding that manifest, so
/// `check(&repo)` cannot be reached on a broken repository; this opens only the
/// underlying [`GitStore`] and runs the same checks, reporting the damage as
/// [`Finding`]s rather than erroring at open.
pub fn check_path(path: &std::path::Path) -> Result<FsckReport, GraphError> {
    check_path_graph(path, None)
}

/// `check_path`, scoped to a named co-tenant graph (acetone-j6ui): the CLI
/// `--graph` flag routes here so `acetone fsck --graph <g>` checks that
/// graph even when the repository hosts several (where the auto-detecting
/// `check_path` would otherwise fall back to the whole-store standalone
/// scope). `None` is exactly `check_path`. Still store-only, so it runs on
/// a damaged workspace — the marker ref that names the graph is intact even
/// when the workspace blob is not.
pub fn check_path_graph(
    path: &std::path::Path,
    graph: Option<&str>,
) -> Result<FsckReport, GraphError> {
    let store = GitStore::open_discovering(path)?;
    let mut report = check_packs(&store);
    // Resolve the namespace the way `open`/`open_graph` do, so a
    // damaged-workspace fsck of a co-tenant graph still scopes to that
    // graph. Without an explicit graph, a repository with a damaged marker
    // or multiple graphs falls back to the standalone prefixes — fsck must
    // run even then, and the wider scope is the safe direction for a
    // diagnostic.
    let ns = match graph {
        Some(name) => {
            crate::repo::validate_graph_name(name)?;
            GraphRefNamespace::co_tenant(name)
        }
        None => match crate::repo::detect_namespace(&store) {
            Ok(ns) => ns,
            // A MULTI-graph repository (acetone-j6ui.1): check the UNION
            // of the graph namespaces — every graph's refs verified under
            // its own scope, the user's code branches excluded by
            // construction. (The pre-multi-graph fallback walked
            // refs/heads/* and reported the user's own commits as
            // findings.)
            Err(GraphError::MultipleGraphs { names }) => {
                // Shared resources (the legacy shared workspace ref, the
                // pre-split shared names, worktree anchors) are enumerated
                // by every per-graph pass, so repeats are dropped before
                // anything is counted (PR #288 review F2).
                let mut findings = Findings {
                    shared: Some(HashSet::new()),
                    ..Findings::default()
                };
                for name in names {
                    // An invalid marker name must not abort the diagnostic
                    // (the acetone-zhp discipline, PR #288 review F1): name
                    // the unverifiable namespace as a finding and keep
                    // checking the valid graphs — partial coverage beats
                    // none, and the finding names the silence.
                    if crate::repo::validate_graph_name(&name).is_err() {
                        findings.not_checked(
                            Severity::Advisory,
                            &Origin::Ref {
                                reference: format!("{}{name}", crate::repo::GRAPHS_REF_PREFIX),
                            },
                            None,
                            "graph marker has an invalid graph name; its namespace was not \
                             checked"
                                .to_owned(),
                        );
                        continue;
                    }
                    check_store(&store, &GraphRefNamespace::co_tenant(&name), &mut findings)?;
                }
                report.findings.extend(findings.finish().findings);
                // Deliberate narrowing, documented (PR #288 review F4): an
                // acetone namespace whose marker was hand-deleted is outside
                // every graph's scope and is NOT walked here — matching the
                // single-graph co-tenant scoping that shipped in 0.6.0. A
                // future advisory could flag marker-less acetone/<name>/
                // prefixes; today the marker IS the registry.
                return Ok(report);
            }
            // Any other detection failure (a damaged marker store): the
            // wide standalone scope stays the safe direction for a
            // diagnostic — err towards checking too much, never too
            // little.
            Err(_) => GraphRefNamespace::standalone(),
        },
    };
    if let Some(name) = graph
        && !holds_graph_named(&store, name, &ns)?
    {
        return Err(GraphError::NoSuchGraph {
            name: name.to_owned(),
            available: crate::repo::list_graph_names(&store)?,
        });
    }
    if graph.is_none() && report.findings.is_empty() && holds_no_graph(&store)? {
        return Err(GraphError::NoWorkspace {
            name: crate::repo::DEFAULT_WORKSPACE.to_owned(),
        });
    }
    let mut findings = Findings::default();
    check_store(&store, &ns, &mut findings)?;
    report.findings.extend(findings.finish().findings);
    Ok(report)
}

/// Whether anything of the graph called `name` is here: its marker, its
/// `HEAD`, a workspace, a branch or a tag. A graph that has lost some of them
/// is still checked. The workspace ref that every graph once shared does not
/// count: it names no graph, and a standalone repository has it too.
fn holds_graph_named(
    store: &GitStore,
    name: &str,
    ns: &GraphRefNamespace,
) -> Result<bool, GraphError> {
    let marker = format!("{}{name}", crate::repo::GRAPHS_REF_PREFIX);
    let refs = [marker.as_str(), ns.workspace_ref(), ns.head_ref()];
    // One that cannot be read, or is symbolic, is there: the check reports it.
    if refs
        .into_iter()
        .any(|reference| !matches!(store.read_ref(reference), Ok(None)))
    {
        return Ok(true);
    }
    if matches!(store.any_worktree_has_ref(&[ns.workspace_ref()]), Ok(true)) {
        return Ok(true);
    }
    for prefix in [ns.branch_prefix(), ns.tag_prefix()] {
        if !store.list_refs(prefix)?.is_empty() || !store.list_symbolic_refs(prefix)?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether this is a repository acetone has nothing to do with: none of
/// acetone's own refs, and no graph at `HEAD` or at any branch or tag.
/// Anything unreadable counts as a graph, so that the check runs and reports
/// it.
pub(crate) fn holds_no_graph(store: &GitStore) -> Result<bool, GraphError> {
    for prefix in ["refs/acetone/", "refs/worktree/acetone/"] {
        // One that cannot be read is there, and `check_own_refs` names it.
        let none = |listed: Result<bool, StoreError>| listed.unwrap_or(false);
        if !none(store.list_refs(prefix).map(|refs| refs.is_empty()))
            || !none(store.list_symbolic_refs(prefix).map(|refs| refs.is_empty()))
        {
            return Ok(false);
        }
    }
    // A clone may have a detached HEAD and no branch or tag at all.
    let mut tips = match store.head_commit_id("HEAD") {
        Ok(head) => Vec::from_iter(head),
        Err(_) => return Ok(false),
    };
    // Another worktree may hold the only workspace, or lead to the only commit.
    for other in store.other_worktrees()? {
        let Ok(theirs) = other.store else {
            return Ok(false);
        };
        match (
            theirs.read_ref(WORKTREE_WORKSPACE_REF),
            theirs.head_commit_id("HEAD"),
        ) {
            (Ok(None), Ok(head)) => tips.extend(head),
            _ => return Ok(false),
        }
    }
    for prefix in ["refs/heads/", "refs/tags/"] {
        tips.extend(store.list_refs(prefix)?.into_iter().map(|(_, tip)| tip));
        for (_, target) in store.list_symbolic_refs(prefix)? {
            match store.read_ref(&target) {
                Ok(Some(tip)) => tips.push(tip),
                _ => return Ok(false),
            }
        }
    }
    Ok(tips.iter().all(|tip| {
        store.peel_tag(tip).is_ok_and(|object| {
            store.is_commit_without_graph(&object)
                // Git lets a tag name a file or a directory.
                || matches!(
                    store.read_commit(&object),
                    Err(StoreError::WrongObjectKind { actual, .. })
                        if actual == "blob" || actual == "tree"
                )
        })
    }))
}

/// How much of the chunks read `fsck` keeps in memory. Each version is read
/// several times, once for each check, and shares most of its chunks with the
/// version before.
const READ_CACHE_BYTES: usize = 64 << 20;

/// The store-level fsck used by both [`check`] and [`check_path`]. It needs only
/// the chunk/ref/commit store — never a decoded workspace manifest — so it is
/// robust to a damaged workspace. `ns` scopes it to one graph (acetone-j6ui).
fn check_store(
    store: &GitStore,
    ns: &GraphRefNamespace,
    report: &mut Findings,
) -> Result<(), GraphError> {
    // Every object body read below is compared with its address.
    let store = &store.verifying_reads().remembering_reads(READ_CACHE_BYTES);
    let mut verified = Verified::default();
    let others = store.other_worktrees()?;
    check_own_refs(store, ns, &others, report);
    check_workspaces(
        store,
        &others,
        ns.workspace_ref(),
        ns.legacy_workspace_ref(),
        &mut verified,
        report,
    )?;
    // A detached HEAD may be all that leads to its commit. One at a commit
    // that holds no graph is somebody's code, beside a graph on a branch.
    // Git keeps one for each worktree, a co-tenant graph one for them all.
    let head = ns.head_ref();
    let mut heads = vec![(head.to_owned(), store)];
    if head == "HEAD" {
        // One that could not be opened is reported with its workspace.
        let opened = others.iter().filter_map(|other| {
            let theirs = other.store.as_ref().ok()?;
            Some((format!("{}/{head}", other.name), theirs))
        });
        heads.extend(opened);
    }
    let mut detached = Vec::new();
    for (reference, worktree) in heads {
        let checked_out = worktree
            .read_head(head)
            .and_then(|branch| Ok((branch, worktree.head_commit_id(head)?)));
        match checked_out {
            Ok((None, Some(at))) if !store.is_commit_without_graph(&at) => {
                detached.push((reference, at));
            }
            Ok(_) => {}
            // The branches and tags are checked all the same.
            Err(err) => report.not_checked(
                Severity::Error,
                &Origin::Ref { reference },
                None,
                format!("what is checked out cannot be read: {err}"),
            ),
        }
    }
    let (branches, tags) = (ns.branch_prefix(), ns.tag_prefix());
    check_commit_tips(store, branches, detached, false, &mut verified, report)?;
    check_commit_tips(store, tags, Vec::new(), true, &mut verified, report)?;
    Ok(())
}

/// Report the refs of the graph's own that cannot be read, such as the record of
/// an unfinished merge or migration: nothing else here reads most of them, and
/// other commands stop at them. The workspace and `HEAD` are left to the checks
/// that read them, and another graph's refs to that graph. Those that the graphs
/// share, such as the worktree anchors, are checked for each.
///
/// A symbolic one is reported as unreadable too. Acetone writes them all as direct
/// but a co-tenant graph's `HEAD`, so something else made it. The workspace is
/// named here too, because the check that reads it follows it and says nothing of
/// how it got there.
fn check_own_refs(
    store: &GitStore,
    ns: &GraphRefNamespace,
    others: &[OtherWorktree],
    report: &mut Findings,
) {
    let mut listed = vec![
        (String::new(), store, "refs/acetone/"),
        (String::new(), store, "refs/worktree/acetone/"),
    ];
    for other in others {
        if let Ok(theirs) = &other.store {
            listed.push((format!("{}/", other.name), theirs, "refs/worktree/acetone/"));
        }
    }
    let own_worktree_refs = ns.workspace_ref().trim_end_matches("workspace");
    for (worktree, store, prefix) in listed {
        let (unreadable, symbolic) = match store.list_every_ref(prefix) {
            Ok(listed) => (listed.unreadable, listed.symbolic),
            Err(err) => (vec![(prefix.to_owned(), err)], Vec::new()),
        };
        let symbolic = symbolic
            .into_iter()
            .filter(|(name, _)| !is_graph_head(name))
            .map(|(name, _)| (name.clone(), StoreError::SymbolicRef { name }));
        for (name, err) in unreadable.into_iter().chain(symbolic) {
            let workspace =
                name == ns.workspace_ref() || Some(name.as_str()) == ns.legacy_workspace_ref();
            let followed = workspace && matches!(err, StoreError::SymbolicRef { .. });
            let read_elsewhere = (workspace && !followed) || name == ns.head_ref();
            // Workspaces from before ADR-0014 are checked for every graph.
            let ours = followed
                || name == prefix
                || name.starts_with(WORKSPACE_REF_PREFIX)
                || match name.starts_with("refs/worktree/acetone/") {
                    // `owns_ref` takes in every graph's of these.
                    true => {
                        name.starts_with(own_worktree_refs)
                            || Some(name.as_str()) == ns.legacy_merge_head_ref()
                    }
                    false => ns.owns_ref(&name),
                };
            if read_elsewhere || !ours {
                continue;
            }
            report.not_checked(
                Severity::Error,
                &Origin::Ref {
                    reference: format!("{worktree}{name}"),
                },
                None,
                format!("the ref cannot be read: {err}"),
            );
        }
    }
}

/// Whether `name` is where a co-tenant graph keeps its `HEAD`, which is symbolic
/// while a branch is checked out: `refs/acetone/<graph>/HEAD`.
fn is_graph_head(name: &str) -> bool {
    name.strip_prefix("refs/acetone/")
        .and_then(|rest| rest.strip_suffix("/HEAD"))
        // A worktree may be called `HEAD`, and its anchor is no graph's.
        .is_some_and(|graph| !graph.contains('/') && reserved_graph_name(graph).is_none())
}

/// Check the pack files, before anything is read through them: a damaged one
/// makes sound objects look missing.
fn check_packs(store: &GitStore) -> FsckReport {
    let mut report = Findings::default();
    let faults = match store.check_packs() {
        Ok(faults) => faults,
        Err(err) => {
            let origin = Origin::File {
                path: store.common_dir().join("objects").join("pack"),
            };
            report.not_checked(
                Severity::Error,
                &origin,
                None,
                format!("the pack files were not checked: {err}"),
            );
            return report.finish();
        }
    };
    for fault in faults {
        let origin = Origin::File { path: fault.path };
        match fault.kind {
            PackFaultKind::Damaged => report.push(
                FindingKind::PackFile,
                &origin,
                None,
                format!(
                    "{}; objects in this pack may be reported missing or corrupt below",
                    fault.reason
                ),
            ),
            PackFaultKind::NoIndex => report.not_checked(
                Severity::Advisory,
                &origin,
                None,
                format!(
                    "{}. Harmless unless something is reported missing below; \
                     `git index-pack` on the file makes the index",
                    fault.reason
                ),
            ),
        }
    }
    report.finish()
}

/// Verify every workspace manifest. Workspace refs point straight at a
/// manifest blob (ADR-0010), so this reads the blob and checks the
/// manifest directly.
///
/// Post-ADR-0014 the current worktree's workspace is a single per-worktree
/// ref, checked by name — `workspace_ref` is the opened graph's own
/// (`refs/worktree/acetone/workspace` standalone, or
/// `refs/worktree/acetone/<graph>/workspace` co-tenant, acetone-j6ui).
/// `legacy_workspace_ref` is the pre-split shared name a co-tenant graph
/// may still hold uncommitted state under (`None` standalone); it is
/// checked too, so a not-yet-migrated co-tenant workspace is verified.
/// Any legacy shared `refs/acetone/workspaces/*` refs (a pre-ADR-0014
/// repository) are still enumerated and checked.
///
/// The same two refs are checked in each of the `others`, the repository's
/// other worktrees, and one that cannot be read is reported (ADR-0143).
fn check_workspaces(
    store: &GitStore,
    others: &[OtherWorktree],
    workspace_ref: &str,
    legacy_workspace_ref: Option<&str>,
    verified: &mut Verified,
    report: &mut Findings,
) -> Result<(), GraphError> {
    // What cannot be read here or among the anchors, `check_own_refs` reports.
    let shared = store.list_every_ref(WORKSPACE_REF_PREFIX)?;
    let mut refs: Vec<(String, Hash)> = shared.direct;
    // It reports a symbolic one too, wherever it leads (acetone-smvq.17). What
    // it leads to is verified all the same (acetone-5lo).
    let follow = |store: &GitStore, name: &str| store.resolve_symref(name).ok().flatten();
    for (reference, _) in shared.symbolic {
        if let Some(hash) = follow(store, &reference) {
            refs.push((reference, hash));
        }
    }
    // The opened graph's own per-worktree workspace ref, and any pre-split
    // shared ref a co-tenant graph still holds uncommitted state under
    // (acetone-j6ui) — both must be verified, or a corrupt uncommitted
    // co-tenant workspace goes unreported.
    for name in std::iter::once(workspace_ref).chain(legacy_workspace_ref) {
        match store.read_ref(name) {
            Ok(Some(hash)) => refs.push((name.to_owned(), hash)),
            Ok(None) => {}
            // A foreign tool can make even the per-worktree workspace ref
            // symbolic; before acetone-5lo this aborted the whole fsck run.
            Err(StoreError::SymbolicRef { .. }) => {
                refs.extend(follow(store, name).map(|hash| (name.to_owned(), hash)));
            }
            Err(err) => report.not_checked(
                Severity::Error,
                &Origin::Workspace {
                    reference: name.to_owned(),
                },
                None,
                format!("the workspace ref cannot be read, so it was not checked: {err}"),
            ),
        }
    }
    // ADR-0044 durability anchors are workspace trees too, and they are
    // checked for themselves, since gc keeps a workspace's chunks by them.
    // Symbolic ones are followed like workspace refs.
    // Both anchor namespaces (acetone-j6ui.4): legacy/standalone flat
    // anchors and co-tenant per-graph ones.
    let mut anchor_refs: Vec<(String, Hash)> = Vec::new();
    for prefix in [WORKTREE_ANCHOR_PREFIX, WORKTREE_GRAPH_ANCHOR_PREFIX] {
        let anchors = store.list_every_ref(prefix)?;
        anchor_refs.extend(anchors.direct);
        for (reference, _) in anchors.symbolic {
            if let Some(hash) = follow(store, &reference) {
                anchor_refs.push((reference, hash));
            }
        }
    }

    // Coverage (ADR-0063) exists for exactly ONE shape: a superseded
    // legacy shared ref (`refs/acetone/workspaces/*`, pre-ADR-0014) that
    // no writer can ever upgrade or delete, whose chunks the shadowing
    // live worktrees do anchor. It is NOT a general relaxation: every
    // live workspace must anchor its own chunks, or an anchoring bug in
    // acetone's own writers would hide behind a peer worktree at the same
    // state, and a chunk kept alive only by a *stale* anchor dies the
    // moment `acetone gc` sweeps it (PR #217 review Major, driven to real
    // data loss). So coverage is built only when a legacy ref exists, and
    // only from sources that are themselves durable and gc-enumerable
    // from here: this worktree's own workspace tree (its ref lives in the
    // common dir — and on a pre-ADR-0014 repository, which by
    // construction predates linked worktrees, it is usually the ONLY
    // source) and LIVE linked-worktree anchors (their `worktrees/<id>`
    // directory still present — the same staleness test gc uses). All of
    // it applies only when this process sees the whole picture from the
    // common dir.
    let has_legacy = refs
        .iter()
        .any(|(reference, _)| reference.starts_with(WORKSPACE_REF_PREFIX));
    let mut coverage: BTreeSet<Hash> = BTreeSet::new();
    if has_legacy && store.git_dir() == store.common_dir() {
        let worktrees_dir = store.common_dir().join("worktrees");
        let live_sources = refs
            .iter()
            .filter(|(reference, _)| reference == workspace_ref)
            .chain(anchor_refs.iter().filter(|(reference, _)| {
                // A removed worktree's anchor: gc will sweep it, so it
                // guarantees nothing.
                worktrees_dir.join(anchored_worktree(reference)).exists()
            }));
        for (_, ref_hash) in live_sources {
            if let Ok(WorkspaceAnchors::Anchored(set)) = store.workspace_anchors(ref_hash) {
                coverage.extend(set);
            }
        }
    }
    // This worktree's own anchor says nothing more than its workspace does.
    if store.git_dir() != store.common_dir() {
        let own = store.git_dir().file_name().and_then(|id| id.to_str());
        anchor_refs.retain(|(anchor, anchored)| {
            own != Some(anchored_worktree(anchor))
                || !refs.iter().any(|(reference, hash)| {
                    hash == anchored
                        && (reference == workspace_ref
                            || Some(reference.as_str()) == legacy_workspace_ref)
                })
        });
    }
    for other in others {
        let theirs = match &other.store {
            Ok(theirs) => theirs,
            Err(err) => {
                let origin = Origin::Workspace {
                    reference: format!("{}/{workspace_ref}", other.name),
                };
                let detail = format!("the worktree cannot be opened, so it was not checked: {err}");
                report.not_checked(Severity::Error, &origin, None, detail);
                continue;
            }
        };
        for name in std::iter::once(workspace_ref).chain(legacy_workspace_ref) {
            let reference = format!("{}/{name}", other.name);
            let target = match theirs.read_ref(name) {
                Err(StoreError::SymbolicRef { .. }) => Ok(follow(theirs, name)),
                direct => direct,
            };
            match target {
                // An anchor holds what the workspace did when it was last
                // saved, so the two are nearly always one check.
                Ok(Some(hash))
                    if anchor_refs.iter().any(|(anchor, anchored)| {
                        *anchored == hash
                            && other.name.strip_prefix("worktrees/")
                                == Some(anchored_worktree(anchor))
                    }) => {}
                Ok(Some(hash)) => refs.push((reference, hash)),
                Ok(None) => {}
                Err(err) => report.not_checked(
                    Severity::Error,
                    &Origin::Workspace { reference },
                    None,
                    format!("the workspace ref cannot be read, so it was not checked: {err}"),
                ),
            }
        }
    }
    refs.extend(anchor_refs);

    for (reference, ref_hash) in refs {
        let legacy_shared = reference.starts_with(WORKSPACE_REF_PREFIX);
        let shape = store.workspace_anchors(&ref_hash);
        let origin = Origin::Workspace { reference };
        // The ref points at a workspace tree (huo) whose `manifest` entry is
        // the blob, or — for a pre-huo workspace — the manifest blob
        // directly; the store resolves both.
        let manifest_hash = match store.workspace_manifest_hash(&ref_hash) {
            Ok(hash) => hash,
            Err(err) => {
                report.push(
                    FindingKind::Manifest,
                    &origin,
                    None,
                    format!("workspace ref {ref_hash} does not resolve to a manifest: {err}"),
                );
                continue;
            }
        };
        // Queries work without it, but `status` and every write need it.
        if let Err(err) = store.workspace_start(&ref_hash) {
            report.push(
                FindingKind::WorkspaceBase,
                &origin,
                None,
                format!("the record of the commit it started from cannot be read: {err}"),
            );
        }
        match store.get(&manifest_hash) {
            Ok(Some(bytes)) => {
                check_manifest(store, &origin, manifest_hash, &bytes, verified, report);
                check_key_types(store, &origin, &bytes, verified, report);
                // The workspace-side clean-now-gone-later class
                // (acetone-2ck.11): uncommitted chunks survive a foreign
                // git gc only if SOME reachable anchor tree names them.
                check_anchor_completeness(
                    store,
                    &origin,
                    AnchorSource::Workspace {
                        shape: &shape,
                        coverage: &coverage,
                        legacy_shared,
                    },
                    &bytes,
                    verified,
                    report,
                );
            }
            Ok(None) => report.push(
                FindingKind::Manifest,
                &origin,
                None,
                format!("workspace manifest blob {manifest_hash} is absent from the store"),
            ),
            Err(err) => report.push(
                FindingKind::Manifest,
                &origin,
                None,
                format!("workspace manifest blob {manifest_hash} could not be read: {err}"),
            ),
        }
    }
    Ok(())
}

/// The id of the worktree that a durability anchor belongs to: the first part
/// of what follows the prefix, in a per-graph anchor (`<worktree>/<graph>`,
/// acetone-j6ui.4) and a flat one alike. `gc` reads them the same way.
fn anchored_worktree(reference: &str) -> &str {
    let suffix = reference
        .strip_prefix(WORKTREE_ANCHOR_PREFIX)
        .or_else(|| reference.strip_prefix(WORKTREE_GRAPH_ANCHOR_PREFIX))
        .unwrap_or(reference);
    suffix.split('/').next().unwrap_or(suffix)
}

/// Resolve one symbolic ref and either queue it for verification alongside
/// the direct refs, or report it: a dangling chain is a named
/// [`FindingKind::Unverified`] advisory (the sin fsck must avoid is
/// silence), and a resolution failure (a cycle, or hostile nesting) is an
/// error finding. This is for branches and tags, which git lets a user make
/// symbolic; a symbolic ref of acetone's own is an error (`check_own_refs`).
fn push_resolved_symref(
    store: &GitStore,
    reference: String,
    target: &str,
    refs: &mut Vec<(String, Hash)>,
    report: &mut Findings,
) {
    match store.resolve_symref(&reference) {
        Ok(Some(hash)) => refs.push((reference, hash)),
        Ok(None) => {
            let origin = Origin::Ref { reference };
            report.push(
                FindingKind::Unverified,
                &origin,
                None,
                format!(
                    "symbolic ref (-> {target:?}) resolves to no object (dangling or \
                     unborn), so there is nothing to verify"
                ),
            );
        }
        Err(err) => {
            let origin = Origin::Ref { reference };
            report.push(
                FindingKind::Commit,
                &origin,
                None,
                format!("symbolic ref could not be resolved: {err}"),
            );
        }
    }
}

/// Verify every commit reachable from the refs under `prefix` — direct refs
/// and resolved symbolic refs alike (acetone-5lo) — following all parents
/// and deduplicating commits so shared history is checked once.
///
/// When `is_tag` is set, a ref pointing at a git tag *object* rather than a
/// commit (an annotated tag) is peeled to its target, which is then
/// verified like any other reachable commit (acetone-8t3); a tag that
/// cannot be peeled is an error finding, and a peeled target that is not a
/// commit is reported exactly like a lightweight tag on a non-commit.
fn check_commit_tips(
    store: &GitStore,
    prefix: &str,
    also: Vec<(String, Hash)>,
    is_tag: bool,
    verified: &mut Verified,
    report: &mut Findings,
) -> Result<(), GraphError> {
    let mut tips: Vec<(String, Hash)> = store.list_refs(prefix)?;
    for (reference, target) in store.list_symbolic_refs(prefix)? {
        push_resolved_symref(store, reference, &target, &mut tips, report);
    }
    tips.extend(also);
    let mut seen = BTreeSet::new();
    for (reference, tip) in tips {
        // A detached HEAD is not a branch to repair, and its workspace is checked.
        if !is_tag
            && reference.starts_with(prefix)
            && let Ok(Some(commit)) = store.read_commit(&tip)
        {
            let origin = Origin::Commit {
                reference: reference.clone(),
                commit: tip,
            };
            check_key_types(store, &origin, &commit.manifest, verified, report);
        }
        let mut stack = vec![(tip, true)];
        while let Some((id, is_tip)) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            let origin = Origin::Commit {
                reference: reference.clone(),
                commit: id,
            };
            match store.read_commit(&id) {
                Ok(Some(commit)) => {
                    check_manifest(
                        store,
                        &origin,
                        commit.id,
                        &commit.manifest,
                        verified,
                        report,
                    );
                    check_anchor_completeness(
                        store,
                        &origin,
                        AnchorSource::Commit(commit.id),
                        &commit.manifest,
                        verified,
                        report,
                    );
                    stack.extend(commit.parents.into_iter().map(|p| (p, false)));
                }
                Ok(None) => report.push(
                    FindingKind::Commit,
                    &origin,
                    None,
                    format!("commit {id} is referenced by history but absent from the store"),
                ),
                // An annotated tag's tip is a tag object, not a commit: peel
                // it and verify its target (acetone-8t3). The peeled id joins
                // the same walk, so an absent or non-commit target is
                // reported through the ordinary branches above/below, and a
                // target already seen via another ref is not re-walked.
                Err(StoreError::WrongObjectKind { actual, .. })
                    if is_tag && is_tip && actual == "tag" =>
                {
                    match store.peel_tag(&id) {
                        Ok(target) => stack.push((target, false)),
                        Err(err) => report.push(
                            FindingKind::Commit,
                            &origin,
                            None,
                            format!(
                                "{reference:?} is an annotated tag that could not be peeled: {err}"
                            ),
                        ),
                    }
                }
                Err(err) => report.push(
                    FindingKind::Commit,
                    &origin,
                    None,
                    format!("commit {id} is not a readable acetone commit: {err}"),
                ),
            }
        }
    }
    Ok(())
}

/// Where a version's anchor tree lives: a commit's `.acetone/chunks/`
/// or a workspace object's. Commits must be SELF-complete (their anchor
/// tree travels with them), and so must every LIVE workspace; only the
/// un-upgradable legacy shared ref may borrow durability from live
/// peers' anchors (`coverage`, ADR-0063).
enum AnchorSource<'a> {
    Commit(Hash),
    Workspace {
        shape: &'a Result<WorkspaceAnchors, StoreError>,
        coverage: &'a BTreeSet<Hash>,
        legacy_shared: bool,
    },
}

/// Anchor completeness (acetone-5a8): every chunk a commit's manifest
/// reaches must appear in the commit's `.acetone/chunks/` anchor tree —
/// otherwise the version verifies clean today but a foreign `git gc`
/// may prune the unanchored chunks later (the clean-now-gone-later
/// class).
fn check_anchor_completeness(
    store: &GitStore,
    origin: &Origin,
    source: AnchorSource,
    manifest_bytes: &[u8],
    verified: &mut Verified,
    report: &mut Findings,
) {
    // An undecodable manifest was already reported by `check_manifest`.
    let Ok(manifest) = Manifest::decode(manifest_bytes) else {
        return;
    };
    // Every map the manifest names, the conflicts included (a foreign-written
    // commit may carry one).
    let maps = [
        &manifest.schema,
        &manifest.nodes,
        &manifest.edges_fwd,
        &manifest.edges_rev,
    ]
    .into_iter()
    .chain(manifest.indexes.values())
    .chain(manifest.secondary_labels.root())
    .chain(manifest.conflicts.iter());
    let mut chunks = HashSet::new();
    for map_root in maps.clone() {
        let walked = map_root
            .to_root(manifest.chunk_params)
            .and_then(|root| verified.walker.collect(store, &root, &mut chunks));
        if let Err(err) = walked {
            // A damaged map has its own finding. If every map was sound a
            // moment ago, nothing else says that this check did not run.
            let severity = if maps
                .into_iter()
                .all(|m| verified.roots.contains(&root_key(m)))
            {
                Severity::Error
            } else {
                Severity::Advisory
            };
            report.not_checked(
                severity,
                origin,
                None,
                format!("anchor completeness could not be computed: {err}"),
            );
            return;
        }
    }
    let unreadable = |err: &StoreError, report: &mut Findings| {
        report.push(
            FindingKind::AnchorIncomplete,
            origin,
            None,
            format!("anchor tree is unreadable: {err}"),
        );
    };
    let (anchors, shape_note): (HashSet<Hash>, Option<&WorkspaceAnchors>) = match &source {
        AnchorSource::Commit(commit) => match store.commit_anchors(commit, &mut verified.anchors) {
            Ok(Some(anchors)) => (anchors.iter().collect(), None),
            Ok(None) => (HashSet::new(), None),
            Err(err) => return unreadable(&err, report),
        },
        AnchorSource::Workspace {
            shape,
            coverage,
            legacy_shared,
        } => {
            let (mut own, note) = match shape {
                Ok(WorkspaceAnchors::Anchored(set)) => (set.iter().copied().collect(), None),
                Ok(shape @ WorkspaceAnchors::PreHuoBlob)
                | Ok(shape @ WorkspaceAnchors::TreeUnanchored) => (HashSet::new(), Some(shape)),
                Err(err) => return unreadable(err, report),
            };
            // Only the un-upgradable legacy shape borrows durability from
            // live peers (ADR-0063); every live workspace anchors its own.
            if *legacy_shared {
                own.extend(coverage.iter().copied());
            }
            (own, note)
        }
    };
    let mut missing: Vec<&Hash> = chunks.difference(&anchors).collect();
    if missing.is_empty() {
        return;
    }
    missing.sort();
    let sample: Vec<String> = missing.iter().take(3).map(|h| h.to_hex()).collect();
    let detail = match (&source, shape_note) {
        (
            AnchorSource::Workspace {
                legacy_shared: true,
                ..
            },
            Some(WorkspaceAnchors::PreHuoBlob),
        ) => format!(
            "superseded shared workspace ref (pre-worktree layout, ADR-0014) anchors nothing, \
             and {} reachable chunk(s) are covered by no live worktree's anchors either and \
             would not survive a foreign git gc (e.g. {}) — save from the live worktree to \
             carry the state over, then remove the superseded ref with `git update-ref -d <ref>`",
            missing.len(),
            sample.join(", "),
        ),
        (AnchorSource::Workspace { .. }, Some(WorkspaceAnchors::PreHuoBlob)) => format!(
            "workspace predates anchor trees (bare manifest blob, pre-huo): {} reachable \
             chunk(s) would not survive a foreign git gc (e.g. {}) — any acetone write \
             that saves the workspace upgrades it to an anchored tree",
            missing.len(),
            sample.join(", "),
        ),
        (AnchorSource::Workspace { .. }, Some(WorkspaceAnchors::TreeUnanchored)) => format!(
            "workspace tree has no chunks/ anchor tree (nonconforming — real writers always \
             anchor): {} reachable chunk(s) would not survive a foreign git gc (e.g. {})",
            missing.len(),
            sample.join(", "),
        ),
        (AnchorSource::Workspace { .. }, _) => format!(
            "{} of {} reachable chunk(s) are not anchored in the workspace tree's chunks/ \
             (nor any other worktree's) and would not survive a foreign git gc (e.g. {}) — \
             `acetone reindex` rebuilds them",
            missing.len(),
            chunks.len(),
            sample.join(", "),
        ),
        (AnchorSource::Commit(_), _) => format!(
            "{} of {} reachable chunk(s) are not anchored in the commit's chunks/ tree and \
             would not survive a foreign git gc (e.g. {}) — `acetone migrate` anchors them, \
             in a new commit",
            missing.len(),
            chunks.len(),
            sample.join(", "),
        ),
    };
    report.push(FindingKind::AnchorIncomplete, origin, None, detail);
}

/// Decode one manifest (identified by its blob `hash`) and verify every map
/// it references. A manifest already fully checked in this run is skipped.
fn check_manifest(
    store: &GitStore,
    origin: &Origin,
    hash: Hash,
    bytes: &[u8],
    verified: &mut Verified,
    report: &mut Findings,
) {
    if !verified.manifests.insert(hash) {
        return;
    }
    let manifest = match Manifest::decode(bytes) {
        Ok(manifest) => manifest,
        Err(err) => {
            report.push(
                FindingKind::Manifest,
                origin,
                None,
                format!("manifest does not decode: {err}"),
            );
            return;
        }
    };

    let nodes_ok = verify_map(
        store,
        origin,
        MapId::Nodes,
        &manifest.nodes,
        &manifest,
        verified,
        report,
    );
    let schema_ok = verify_map(
        store,
        origin,
        MapId::Schema,
        &manifest.schema,
        &manifest,
        verified,
        report,
    );
    let fwd_ok = verify_map(
        store,
        origin,
        MapId::EdgesFwd,
        &manifest.edges_fwd,
        &manifest,
        verified,
        report,
    );
    let rev_ok = verify_map(
        store,
        origin,
        MapId::EdgesRev,
        &manifest.edges_rev,
        &manifest,
        verified,
        report,
    );
    let at = |id: MapId, root| MapAt {
        store,
        origin,
        id,
        root,
        params: manifest.chunk_params,
    };
    let mut sound_indexes = Vec::new();
    for (name, root) in &manifest.indexes {
        if verify_map(
            store,
            origin,
            MapId::Index(name.clone()),
            root,
            &manifest,
            verified,
            report,
        ) && verified.index_entries.check(
            &at(MapId::Index(name.clone()), root),
            decode_index,
            report,
        ) {
            sound_indexes.push(name.clone());
        }
    }
    let labels_decode = manifest.secondary_labels.root().is_none_or(|root| {
        verify_map(
            store,
            origin,
            MapId::SecondaryLabels,
            root,
            &manifest,
            verified,
            report,
        ) && verified.secondary_labels.check(
            &at(MapId::SecondaryLabels, root),
            decode_label_entry,
            report,
        )
    });
    if let Some(conflicts) = &manifest.conflicts
        && verify_map(
            store,
            origin,
            MapId::Conflicts,
            conflicts,
            &manifest,
            verified,
            report,
        )
    {
        let map = at(MapId::Conflicts, conflicts);
        verified.conflicts.check(&map, decode_conflict, report);
    }

    // Decode the maps, naming each entry that does not. A map with one
    // is no use to the checks below, so it counts as unsound from here on.
    let schema_map = at(MapId::Schema, &manifest.schema);
    let nodes_map = at(MapId::Nodes, &manifest.nodes);
    let edges_map = at(MapId::EdgesFwd, &manifest.edges_fwd);
    let schema_decodes = schema_ok && verified.schema.check(&schema_map, decode_schema, report);
    let nodes_decode = nodes_ok && verified.nodes.check(&nodes_map, decode_node, report);
    let edges_decode = fwd_ok && verified.edges.check(&edges_map, decode_edge, report);
    let rev_map = at(MapId::EdgesRev, &manifest.edges_rev);
    let rev_decodes = rev_ok && verified.edges_rev.check(&rev_map, decode_edge_rev, report);

    // Say what the damage above keeps from being checked.
    let mut skipped: Vec<String> = Vec::new();
    for (runs, what) in [
        (edges_decode && rev_decodes, "reverse edges"),
        (nodes_decode && edges_decode, "relationship end nodes"),
        (nodes_decode && schema_decodes, "indexes"),
        (nodes_decode && labels_decode, "secondary labels"),
        (nodes_decode && schema_decodes, "node constraints and keys"),
        (nodes_decode && schema_decodes, "mistyped labels"),
        (edges_decode && schema_decodes, "relationship types"),
        (nodes_ok, "canonical form of nodes"),
        (fwd_ok, "canonical form of edges_fwd"),
    ] {
        if !runs {
            skipped.push(what.to_owned());
        }
    }
    if nodes_decode && schema_decodes {
        let unsound = manifest
            .indexes
            .keys()
            .filter(|n| !sound_indexes.contains(n));
        skipped.extend(unsound.map(|name| format!("index {name:?}")));
    }
    if !skipped.is_empty() {
        report.not_checked(
            Severity::Advisory,
            origin,
            None,
            format!(
                "not checked, because of damage to a map they need: {}",
                skipped.join(", ")
            ),
        );
    }

    // Only compare the edge maps when both are sound: otherwise the damage has
    // already been reported. Memoised by the inputs
    // (acetone-7fe), so a pair shared across versions is compared once and
    // attributed to the first origin that reaches it.
    if edges_decode
        && rev_decodes
        && verified.edge_symmetry.insert((
            root_key(&manifest.edges_fwd),
            root_key(&manifest.edges_rev),
            manifest.chunk_params,
        ))
        && let Some(edges) = verified.edges.entries(&edges_map, decode_edge, report)
    {
        check_edge_symmetry(&rev_map, &edges, report);
    }

    // The same for the map of secondary labels, which `nodes` implies. Version 1
    // has none to check, and must not stand for a later version that lacks it.
    if manifest.secondary_labels != LabelMap::Unrecorded
        && nodes_decode
        && labels_decode
        && verified.label_maps.insert((
            root_key(&manifest.nodes),
            manifest.secondary_labels.root().map(root_key),
            manifest.chunk_params,
        ))
        && let Some(nodes) = verified.nodes.entries(&nodes_map, decode_node, report)
    {
        check_secondary_labels(store, origin, &manifest, &nodes, report);
    }

    // And for the list of mistyped labels, which `nodes` and `schema` imply.
    if manifest.secondary_labels != LabelMap::Unrecorded
        && nodes_decode
        && schema_decodes
        && verified.mistyped.insert((
            root_key(&manifest.schema),
            root_key(&manifest.nodes),
            manifest.mistyped_labels.clone(),
        ))
        && let Some(nodes) = verified.nodes.entries(&nodes_map, decode_node, report)
        && let Some(schema) = verified.schema.entries(&schema_map, decode_schema, report)
    {
        check_mistyped_labels(origin, &manifest, &schema, &nodes, report);
    }

    // Referential integrity (ADR-0028, Invariant #3): every forward edge must
    // have both its endpoint nodes present in `nodes`. Gated on both maps being
    // sound so damage already reported is not double-counted. Memoised by the
    // (nodes, edges_fwd) root pair (acetone-7fe).
    if nodes_decode
        && edges_decode
        && verified
            .referential
            .insert((root_key(&manifest.nodes), root_key(&manifest.edges_fwd)))
        && let Some(nodes) = verified.nodes.entries(&nodes_map, decode_node, report)
        && let Some(edges) = verified.edges.entries(&edges_map, decode_edge, report)
    {
        check_referential_integrity(origin, &nodes, &edges, report);
    }

    // Index consistency (spec §3.3, Invariant #5): each declared index must be
    // exactly reproducible from `nodes`. Only checked when the index, nodes and
    // schema maps are sound — otherwise the real damage is already reported.
    if nodes_decode
        && schema_decodes
        && let Some(schema) = verified.schema.entries(&schema_map, decode_schema, report)
    {
        // A schema-declared index with no `idx/<name>` map at all is missing
        // entirely (the mirror of a map with no declaration).
        let (index_defs, label_keys) = crate::index::schema_index_info(&schema);
        for (name, _) in &index_defs {
            if !manifest.indexes.contains_key(name) {
                report.push(
                    FindingKind::IndexInconsistency,
                    origin,
                    Some(MapId::Index(name.clone())),
                    format!("index {name:?} is declared but has no map; {REINDEX_HINT}"),
                );
            }
        }
        for name in &sound_indexes {
            // Memoised by everything the check is a function of (acetone-7fe).
            let Some(index_root) = manifest.indexes.get(name) else {
                continue;
            };
            if verified.indexes.insert((
                root_key(&manifest.schema),
                root_key(&manifest.nodes),
                root_key(index_root),
                name.clone(),
                manifest.chunk_params,
            )) && let Some(nodes) = verified.nodes.entries(&nodes_map, decode_node, report)
            {
                let def = index_defs.iter().find(|(n, _)| n == name);
                let mut unindexable = Vec::new();
                let expected = def.map(|(_, def)| {
                    nodes
                        .iter()
                        .filter_map(|(key, record)| {
                            crate::index::index_entry_key(key, Some(record), def, &label_keys)
                                .unwrap_or_else(|err| {
                                    unindexable.push(err);
                                    None
                                })
                        })
                        .collect()
                });
                let map = at(MapId::Index(name.clone()), index_root);
                // An earlier version left such a node out of the index without
                // a word, so a seek misses it. `reindex` cannot mend that.
                if let Some(first) = unindexable.first() {
                    let more = match unindexable.len() - 1 {
                        0 => String::new(),
                        n => format!(" (and {n} more)"),
                    };
                    let remedy = match map.origin {
                        Origin::Commit { .. } => "a commit cannot be corrected, only a later one",
                        _ => "change the value",
                    };
                    let cause = std::error::Error::source(first)
                        .map(|cause| format!(" ({cause})"))
                        .unwrap_or_default();
                    report.push(
                        FindingKind::IndexInconsistency,
                        map.origin,
                        Some(map.id.clone()),
                        format!("index {name:?} is incomplete: {first}{cause}{more}; {remedy}"),
                    );
                }
                check_index_consistency(&map, name, expected, report);
            }
        }
    }

    // Declared-constraint advisory (spec §2, acetone-9gw): existence and
    // UNIQUE breaches are named, not silently passed — but only as
    // advisories, since a pre-enforcement repository may legitimately carry
    // them and the data is structurally intact. Gated on both inputs being
    // sound and memoised by the (schema, nodes) root pair: the outcome is a
    // pure function of those two maps' contents.
    if schema_decodes
        && nodes_decode
        && verified
            .constraints
            .insert((root_key(&manifest.schema), root_key(&manifest.nodes)))
        && let Some(schema) = verified.schema.entries(&schema_map, decode_schema, report)
        && let Some(nodes) = verified.nodes.entries(&nodes_map, decode_node, report)
    {
        check_declared_keys(origin, &schema, &nodes, report);
        check_constraint_violations(origin, &schema, &nodes, report);
        check_declared_floats(origin, &schema, &nodes, &[], report);
    }
    // The same for the declared property types of relationships.
    if schema_decodes
        && edges_decode
        && verified
            .rel_types
            .insert((root_key(&manifest.schema), root_key(&manifest.edges_fwd)))
        && let Some(schema) = verified.schema.entries(&schema_map, decode_schema, report)
        && let Some(edges) = verified.edges.entries(&edges_map, decode_edge, report)
    {
        check_undeclared_types(
            origin,
            &schema,
            &edges,
            manifest.conflicts.is_some(),
            report,
        );
        check_relationship_types(origin, &schema, &edges, report);
        check_declared_floats(origin, &schema, &[], &edges, report);
    }

    // History-independence spot-checks (spec §7, Invariant #1): the primary
    // content maps must be the canonical prolly tree for their contents.
    // Gated on structural soundness — a corrupt tree is reported above.
    // Memoised by (root, chunk params), since the canonical tree for the
    // same contents differs under different parameters (acetone-7fe).
    let params = manifest.chunk_params;
    if nodes_ok
        && verified
            .canonical
            .insert((root_key(&manifest.nodes), params))
    {
        check_canonical(store, params, &manifest.nodes, MapId::Nodes, origin, report);
    }
    if fwd_ok
        && verified
            .canonical
            .insert((root_key(&manifest.edges_fwd), params))
    {
        check_canonical(
            store,
            params,
            &manifest.edges_fwd,
            MapId::EdgesFwd,
            origin,
            report,
        );
    }
}

/// What to do about a derived map that is wrong. `reindex` saves to the
/// workspace; a committed version keeps its map until history is rewritten.
const REINDEX_HINT: &str = "run `acetone reindex` (and `acetone migrate` for committed versions)";

/// Verify a map's stored root is the canonical prolly tree for its contents:
/// scan what it holds, work out the root a fresh build would have, and
/// compare. A mismatch is a history-independence violation (Invariant #1) —
/// the tree was not built canonically (damage or a foreign writer).
///
/// The walk before this found the tree sound, so a failure to read it here is
/// an error of its own: the check did not run. Nothing is written, and nothing
/// but the current chunk of each level is held.
fn check_canonical(
    store: &GitStore,
    params: ChunkParams,
    map_root: &MapRoot,
    map_id: MapId,
    origin: &Origin,
    report: &mut Findings,
) {
    let rebuilt = map_root.to_root(params).and_then(|root| {
        scan(store, &root, ..).and_then(|items| build_sorted(&store.chunk_hasher(), params, items))
    });
    let rebuilt = match rebuilt {
        Ok(rebuilt) => rebuilt,
        Err(err) => {
            report.not_checked(
                Severity::Error,
                origin,
                Some(map_id),
                format!("not checked for canonical form: {err}"),
            );
            return;
        }
    };
    if rebuilt.hash() != map_root.hash {
        report.push(
            FindingKind::HistoryIndependence,
            origin,
            Some(map_id),
            "map root is not the canonical prolly tree for its contents \
             (history-independence violation, Invariant #1); \
             `acetone migrate` rebuilds it"
                .to_owned(),
        );
    }
}

/// Compare a derived map with the entries its source implies (Invariant #5:
/// a derived map is exactly reproducible from its source, root and all).
/// Every derived map is key-only, so `expected` is the keys. Returns what is
/// wrong, or `None` when the stored root is the one those entries give.
fn derived_map_fault(
    store: &GitStore,
    params: ChunkParams,
    stored: &MapRoot,
    mut expected: Vec<Vec<u8>>,
) -> Result<Option<String>, GraphError> {
    expected.sort_unstable();
    expected.dedup();
    let implied = build_sorted(
        &store.chunk_hasher(),
        params,
        expected.iter().map(|key| Ok((key, b""))),
    )?;
    if MapRoot::from_root(&implied) == *stored {
        return Ok(None);
    }

    // The roots differ. Walk both key lists to say how.
    let (mut missing, mut stale, mut valued) = (0usize, 0usize, 0usize);
    let mut wanted = expected.iter().peekable();
    for item in scan(store, &stored.to_root(params)?, ..)? {
        let (key, value) = item?;
        while wanted.next_if(|want| want.as_slice() < &key[..]).is_some() {
            missing += 1;
        }
        if wanted.next_if(|want| want.as_slice() == &key[..]).is_none() {
            stale += 1;
        } else if !value.is_empty() {
            valued += 1;
        }
    }
    missing += wanted.count();
    let mut parts = Vec::new();
    for (count, what) in [
        (missing, "missing"),
        (stale, "stale"),
        (valued, "with a value where none belongs"),
    ] {
        if count > 0 {
            parts.push(format!("{count} {what}"));
        }
    }
    Ok(Some(if parts.is_empty() {
        "the entries are right but the tree is not the canonical one for them".to_owned()
    } else {
        format!("entries: {}", parts.join(", "))
    }))
}

/// Check that an index map holds the `expected` entries: those
/// `nodes` implies, from the same entry-key function the write path uses (so
/// only a genuine divergence trips it), or `None` when no schema entry declares
/// the index. Repairable with `acetone reindex`.
fn check_index_consistency(
    map: &MapAt<'_>,
    name: &str,
    expected: Option<Vec<Vec<u8>>>,
    report: &mut Findings,
) {
    let fault = match expected {
        None => format!("index {name:?} has a map but no schema declaration; {REINDEX_HINT}"),
        Some(expected) => match derived_map_fault(map.store, map.params, map.root, expected) {
            Ok(None) => return,
            Ok(Some(fault)) => {
                format!("index {name:?} disagrees with nodes: {fault}; {REINDEX_HINT}")
            }
            Err(err) => format!("index {name:?} could not be compared with nodes: {err}"),
        },
    };
    report.push(
        FindingKind::IndexInconsistency,
        map.origin,
        Some(map.id.clone()),
        fault,
    );
}

/// Advisory check that every label types its key (ADR-0136): one finding for
/// each label, with the command that puts it right.
///
/// Anything that cannot be read is passed over: the checks of the maps
/// themselves report it.
fn check_key_types(
    store: &GitStore,
    origin: &Origin,
    manifest: &[u8],
    verified: &mut Verified,
    report: &mut Findings,
) {
    let Ok(manifest) = Manifest::decode(manifest) else {
        return;
    };
    let roots = (root_key(&manifest.schema), root_key(&manifest.nodes));
    if !verified.key_types.insert(roots) {
        return;
    }
    let version = Snapshot::new(store, manifest);
    let Ok(schema) = version.schema_entries() else {
        return;
    };
    for entry in &schema {
        let SchemaEntry::Label { name, def } = entry else {
            continue;
        };
        let Ok(columns) = crate::key_types::untyped_columns(&version, name, def) else {
            continue;
        };
        if columns.is_empty() {
            continue;
        }
        report.push(
            FindingKind::UntypedKey,
            origin,
            Some(MapId::Schema),
            crate::key_types::advice(origin, name, def, &columns),
        );
    }
}

/// Advisory check that every node agrees with the key its label declares
/// (ADR-0094), using the check a save does. A save has refused such a node only
/// since then, so an older repository may hold one, and its reads and matches
/// disagree about the property.
fn check_declared_keys(
    origin: &Origin,
    schema: &[SchemaEntry],
    node_list: &[(NodeKey, NodeRecord)],
    report: &mut Findings,
) {
    let labels: std::collections::BTreeMap<_, _> = schema
        .iter()
        .filter_map(|entry| match entry {
            SchemaEntry::Label { name, def } => Some((name.as_str(), def)),
            _ => None,
        })
        .collect();
    let found = node_list.iter().filter_map(|(key, record)| {
        crate::constraints::key_contradiction(key, record, labels.get(key.label())?)
    });
    let remedy = match origin {
        Origin::Commit { .. } => "a commit cannot be corrected, only a later one",
        _ => "replace the node",
    };
    for why in found {
        report.add(
            FindingKind::ConstraintViolation.severity(),
            FindingKind::ConstraintViolation,
            origin,
            Some(MapId::Nodes),
            None,
            || format!("node contradicts its label's key: {why}; {remedy}"),
        );
    }
}

/// Advisory check that no integer is stored where the schema declares a float
/// (ADR-0116). Writes stored them before that; reads find them still, but an
/// integer in a key prints and exports as another key than the float.
fn check_declared_floats(
    origin: &Origin,
    schema: &[SchemaEntry],
    node_list: &[(NodeKey, NodeRecord)],
    edge_list: &[(EdgeKey, EdgeRecord)],
    report: &mut Findings,
) {
    let mut labels = std::collections::BTreeMap::new();
    let mut rel_types = std::collections::BTreeMap::new();
    for entry in schema {
        match entry {
            SchemaEntry::Label { name, def } => {
                labels.insert(name.clone(), def.clone());
            }
            SchemaEntry::RelType { name, def } if !def.types().is_empty() => {
                rel_types.insert(name.as_str(), def);
            }
            _ => {}
        }
    }
    let mut found = |map: MapId, what: String, held: Vec<(String, i64, bool)>, of_key: &str| {
        for (property, integer, in_key) in held {
            report.add(
                Severity::Advisory,
                FindingKind::ConstraintViolation,
                origin,
                Some(map.clone()),
                None,
                || {
                    let remedy = match (origin, in_key) {
                        (Origin::Commit { .. }, _) => {
                            "a commit cannot be corrected, only a later one"
                        }
                        _ if equal_number(&Value::Int(integer)).is_none() => {
                            "no float equals it, so give it another value or declare the type int"
                        }
                        (_, true) => of_key,
                        (_, false) => "set it again",
                    };
                    format!(
                        "{what} property {} is declared float but holds the integer {integer}; \
                         {remedy}",
                        display::format_label(&property),
                    )
                },
            );
        }
    };
    if labels.values().any(|def| !def.types().is_empty()) {
        for (key, record) in node_list {
            let held = crate::floats::integers_in_node(key, record, &labels);
            let what = format!("node {}", display::format_node_key(key));
            found(MapId::Nodes, what, held, "rekey it to the float");
        }
    }
    for (key, record) in edge_list {
        if let Some(def) = rel_types.get(key.rtype()) {
            let held = crate::floats::integers_in_edge(key, record, def);
            let what = format!("relationship {}", display::format_edge_key(key));
            let remedy = "delete it and create it again";
            found(MapId::EdgesFwd, what, held, remedy);
        }
    }
}

/// Advisory check that every node satisfies the existence, type and UNIQUE
/// constraints of every label it bears (spec §2, ADR-0130), using the check a
/// save does.
fn check_constraint_violations(
    origin: &Origin,
    schema: &[SchemaEntry],
    node_list: &[(NodeKey, NodeRecord)],
    report: &mut Findings,
) {
    let labels = schema
        .iter()
        .filter(|entry| matches!(entry, SchemaEntry::Label { .. }));
    let defs = Definitions::of(labels.cloned());
    if defs.labels.is_empty() {
        return;
    }
    let mut checker = crate::constraints::Checker::new(&defs, None);
    for (key, record) in node_list {
        match key.encode() {
            Ok(encoded) => checker.node(&encoded, key, record, true),
            Err(err) => return constraints_not_checked(origin, &err, report),
        }
    }
    let violations = match checker.finish() {
        Ok(violations) => violations,
        Err(err) => return constraints_not_checked(origin, &err, report),
    };
    for violation in &violations {
        report.add(
            Severity::Advisory,
            FindingKind::ConstraintViolation,
            origin,
            Some(MapId::Nodes),
            None,
            || violation.to_string(),
        );
    }
}

fn constraints_not_checked(origin: &Origin, err: &dyn fmt::Display, report: &mut Findings) {
    report.not_checked(
        Severity::Error,
        origin,
        Some(MapId::Nodes),
        format!("declared constraints were not checked: {err}"),
    );
}

/// Advisory check that the schema declares the type of every relationship
/// (ADR-0126): one finding for each type, as one declaration puts right all of
/// its relationships. `import` and `put-edge` stored them up to 0.7.0.
///
/// A graph that declares nothing is schema-free: a query can name any type in
/// it, so nothing is wrong.
fn check_undeclared_types(
    origin: &Origin,
    schema: &[SchemaEntry],
    edge_list: &[(EdgeKey, EdgeRecord)],
    merging: bool,
    report: &mut Findings,
) {
    let declared: BTreeSet<&str> = schema
        .iter()
        .filter_map(|entry| match entry {
            SchemaEntry::RelType { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    if schema.is_empty() {
        return;
    }
    let mut found = std::collections::BTreeMap::<&str, usize>::new();
    for (key, _) in edge_list {
        if !declared.contains(key.rtype()) {
            *found.entry(key.rtype()).or_default() += 1;
        }
    }
    for (rtype, count) in found {
        report.add(
            FindingKind::ConstraintViolation.severity(),
            FindingKind::ConstraintViolation,
            origin,
            Some(MapId::EdgesFwd),
            None,
            || {
                let remedy = match origin {
                    Origin::Commit { .. } => {
                        "a commit cannot be corrected, only a later one".to_owned()
                    }
                    // A declaration in conflict is not in the schema, and
                    // making one now would settle the conflict.
                    _ if merging => "resolve the merge's conflicts, then declare it if it \
                                     is still not declared"
                        .to_owned(),
                    _ => format!(
                        "declare it with `{}`",
                        display::format_declare_rel_type(rtype)
                    ),
                };
                format!(
                    "{count} relationship(s) have the type {}, which the schema does \
                     not declare; {remedy}",
                    display::format_label(rtype)
                )
            },
        );
    }
}

/// The same advisory for relationships (acetone-7qw.12): every one holds values
/// of its type's declared property types, and a value of the discriminator if
/// its type declares one (acetone-d5is.17). `fsck` is the detector for manifests
/// assembled outside a transaction (spec §2/§10 — a FormatTransform, or a
/// repository written before enforcement).
fn check_relationship_types(
    origin: &Origin,
    schema: &[SchemaEntry],
    edge_list: &[(EdgeKey, EdgeRecord)],
    report: &mut Findings,
) {
    let judged: std::collections::BTreeMap<_, _> = schema
        .iter()
        .filter_map(|entry| match entry {
            SchemaEntry::RelType { name, def }
                if !def.types().is_empty() || def.discriminator().is_some() =>
            {
                Some((name.as_str(), def))
            }
            _ => None,
        })
        .collect();
    if judged.is_empty() {
        return;
    }
    let committed = matches!(origin, Origin::Commit { .. });
    for (key, record) in edge_list {
        let Some(def) = judged.get(key.rtype()) else {
            continue;
        };
        for violation in crate::constraints::edge_violations(key, record, def) {
            // Written before every save asked for one. An import may have left
            // the value in the record. A read shows the key's null in its
            // place, so say what it is: a repair by query would lose it.
            let missing = match &violation {
                ConstraintViolation::MissingDiscriminator { property, .. } => Some(property),
                _ => None,
            };
            report.add(
                Severity::Advisory,
                FindingKind::ConstraintViolation,
                origin,
                Some(MapId::EdgesFwd),
                None,
                || {
                    let Some(name) = missing else {
                        return violation.to_string();
                    };
                    let held = match record.properties().get(name) {
                        None | Some(Value::Null) => String::new(),
                        Some(value) => format!(
                            " (it holds {} as a property, which a query shows as null)",
                            acetone_model::display::format_value(value)
                        ),
                    };
                    let remedy = match (committed, held.is_empty()) {
                        (true, _) => "a commit cannot be corrected, only a later one",
                        (false, true) => "delete it and create it again with one",
                        (false, false) => "delete it and create it again with that value",
                    };
                    format!("{violation}{held}; {remedy}")
                },
            );
        }
    }
}

/// Verify chunk reachability for one map root, returning `true` if it was
/// clean. A `(root hash, height)` confirmed clean earlier in this run is
/// trusted without re-walking — see [`Verified::roots`] for why the height
/// is part of the key.
fn verify_map(
    store: &GitStore,
    origin: &Origin,
    map: MapId,
    map_root: &MapRoot,
    manifest: &Manifest,
    verified: &mut Verified,
    report: &mut Findings,
) -> bool {
    let root_key = (map_root.hash, map_root.height);
    if verified.roots.contains(&root_key) {
        return true;
    }
    let root = match map_root.to_root(manifest.chunk_params) {
        Ok(root) => root,
        Err(err) => {
            report.push(
                FindingKind::MapRoot,
                origin,
                Some(map),
                format!("map root does not reconstruct: {err}"),
            );
            return false;
        }
    };
    let faults = verify_reachable(store, &root);
    if faults.is_empty() {
        verified.roots.insert(root_key);
        return true;
    }
    for fault in faults {
        let kind = match fault.kind {
            ChunkFaultKind::Missing => FindingKind::MissingChunk,
            ChunkFaultKind::Corrupt => FindingKind::CorruptChunk,
        };
        report.add(
            kind.severity(),
            kind,
            origin,
            Some(map.clone()),
            Some(fault.hash),
            || fault.reason,
        );
    }
    false
}

/// Referential integrity (ADR-0028, Invariant #3): every edge in `edges_fwd`
/// must have both endpoint nodes present in `nodes`. The write path now rejects
/// dangling edges, but an older or foreign-written repository may carry one, and
/// fsck must name it rather than stay silent.
fn check_referential_integrity(
    origin: &Origin,
    nodes: &[(NodeKey, NodeRecord)],
    edges: &[(EdgeKey, EdgeRecord)],
    report: &mut Findings,
) {
    let checked = (|| {
        let present: HashSet<Vec<u8>> = nodes
            .iter()
            .map(|(key, _)| key.encode())
            .collect::<Result<_, _>>()?;
        for (edge, _) in edges {
            for (role, endpoint) in [("source", edge.src()), ("target", edge.dst())] {
                if present.contains(&endpoint.encode()?) {
                    continue;
                }
                report.add(
                    Severity::Error,
                    FindingKind::DanglingEdge,
                    origin,
                    Some(MapId::EdgesFwd),
                    None,
                    || {
                        format!(
                            "edge :{} from {}{:?} to {}{:?} has no {} node",
                            edge.rtype(),
                            edge.src().label(),
                            edge.src().key(),
                            edge.dst().label(),
                            edge.dst().key(),
                            role,
                        )
                    },
                );
            }
        }
        Ok::<(), GraphError>(())
    })();
    if let Err(err) = checked {
        report.not_checked(
            Severity::Error,
            origin,
            Some(MapId::EdgesFwd),
            format!("not every relationship was checked for its end nodes: {err}"),
        );
    }
}

/// The reverse edge map must be the one `edges_fwd` implies (spec §3.3,
/// Invariant #5): one key-only entry per forward edge.
fn check_edge_symmetry(map: &MapAt<'_>, forward: &[(EdgeKey, EdgeRecord)], report: &mut Findings) {
    let expected: Result<Vec<_>, _> = forward.iter().map(|(key, _)| key.encode_rev()).collect();
    let fault = expected
        .map_err(GraphError::from)
        .and_then(|expected| derived_map_fault(map.store, map.params, map.root, expected));
    let detail = match fault {
        Ok(None) => return,
        Ok(Some(fault)) => {
            format!("edges_rev disagrees with edges_fwd: {fault}; {REINDEX_HINT}")
        }
        Err(err) => format!("edges_rev could not be compared with edges_fwd: {err}"),
    };
    report.push(
        FindingKind::EdgeAsymmetry,
        map.origin,
        Some(map.id.clone()),
        detail,
    );
}

/// The map of secondary labels must be the one `nodes` implies (Invariant #5),
/// and be left out if that is empty (ADR-0139). Version 1 has none.
fn check_secondary_labels(
    store: &GitStore,
    origin: &Origin,
    manifest: &Manifest,
    nodes: &[(NodeKey, NodeRecord)],
    report: &mut Findings,
) {
    let stored = match manifest.secondary_labels {
        LabelMap::Unrecorded => return,
        LabelMap::Empty => None,
        LabelMap::Stored(root) => Some(root),
    };
    let expected: Result<Vec<_>, GraphError> = nodes
        .iter()
        .flat_map(|(key, record)| record.secondary_labels().iter().map(move |l| (key, l)))
        .map(|(key, label)| Ok(crate::secondary::entry_key(label, &key.encode()?)))
        .collect();
    let fault = expected.and_then(|expected| match stored {
        None if expected.is_empty() => Ok(None),
        None => Ok(Some(format!("entries: {} missing", expected.len()))),
        Some(root) => {
            let empty = expected.is_empty();
            let fault = derived_map_fault(store, manifest.chunk_params, &root, expected)?;
            Ok(fault.or_else(|| empty.then(|| "it is stored, though it is empty".to_owned())))
        }
    });
    let detail = match fault {
        Ok(None) => return,
        Ok(Some(fault)) => {
            format!("secondary_labels disagrees with nodes: {fault}; {REINDEX_HINT}")
        }
        Err(err) => format!("secondary_labels could not be compared with nodes: {err}"),
    };
    report.push(
        FindingKind::LabelInconsistency,
        origin,
        Some(MapId::SecondaryLabels),
        detail,
    );
}

/// The list of labels that a node contradicts must be the one `nodes` and
/// `schema` imply (ADR-0141, ADR-0142): a reader relies on the declared types and the
/// stored keys of the rest.
fn check_mistyped_labels(
    origin: &Origin,
    manifest: &Manifest,
    schema: &[SchemaEntry],
    nodes: &[(NodeKey, NodeRecord)],
    report: &mut Findings,
) {
    let labels = Definitions::of(schema.iter().cloned()).labels;
    let implied: BTreeSet<String> = nodes
        .iter()
        .flat_map(|(key, record)| contradicted_labels(&labels, key, record))
        .map(str::to_owned)
        .collect();
    let stored = &manifest.mistyped_labels;
    let shown = |labels: &BTreeSet<String>, others: &BTreeSet<String>| {
        let only: Vec<_> = labels.difference(others).collect();
        let first = only.first().map(|label| cut(display::format_label(label)));
        first.map(|first| match only.len() {
            1 => first,
            n => format!("{first} and {} more", n - 1),
        })
    };
    let faults: Vec<String> = [
        ("missing", shown(&implied, stored)),
        ("not mistyped", shown(stored, &implied)),
    ]
    .into_iter()
    .filter_map(|(what, labels)| labels.map(|labels| format!("{what}: {labels}")))
    .collect();
    if !faults.is_empty() {
        report.push(
            FindingKind::MistypedInconsistency,
            origin,
            None,
            format!(
                "the list of mistyped labels disagrees with nodes and schema: {}; {REINDEX_HINT}",
                faults.join("; ")
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The walk before the comparison found the tree sound. If it cannot be
    /// read now, no other finding says so, and the run must not pass.
    #[test]
    fn a_comparison_that_cannot_run_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = GitStore::create(dir.path()).expect("store");
        let absent = MapRoot {
            hash: Hash::from_hex(&"5".repeat(40)).expect("hash"),
            height: 1,
        };
        let origin = Origin::Ref {
            reference: "refs/heads/main".into(),
        };
        let mut report = Findings::default();
        let params = ChunkParams::new(1024, 12, 16384).expect("params");
        check_canonical(&store, params, &absent, MapId::Nodes, &origin, &mut report);
        let report = report.finish();
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].kind, FindingKind::Unverified);
        assert!(report.has_errors());
    }

    fn origin() -> Origin {
        Origin::Ref {
            reference: "refs/heads/main".into(),
        }
    }

    /// The one finding of `report`, which must be `Unverified`.
    fn only_unverified(report: Findings) -> Finding {
        let mut findings = report.finish().findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].kind, FindingKind::Unverified);
        findings.remove(0)
    }

    /// If a map cannot be walked for its anchors, that is an advisory beside a
    /// map already found damaged and an error when every map was sound.
    #[test]
    fn anchors_that_cannot_be_compared_are_an_error_unless_the_damage_is_known() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = GitStore::create(dir.path()).expect("store");
        let absent = MapRoot {
            hash: Hash::from_hex(&"5".repeat(40)).expect("hash"),
            // Taller than one chunk: a leaf need not be read to be anchored.
            height: 2,
        };
        let manifest = Manifest {
            chunk_params: ChunkParams::new(1024, 12, 16384).expect("params"),
            schema: absent,
            nodes: absent,
            edges_fwd: absent,
            edges_rev: absent,
            indexes: Default::default(),
            conflicts: None,
            mistyped_labels: BTreeSet::new(),
            secondary_labels: LabelMap::Empty,
        };
        let bytes = manifest.encode();
        let commit = absent.hash;
        for (sound, severity) in [(false, Severity::Advisory), (true, Severity::Error)] {
            let mut verified = Verified::default();
            if sound {
                verified.roots.insert(root_key(&absent));
            }
            let mut report = Findings::default();
            let source = AnchorSource::Commit(commit);
            check_anchor_completeness(
                &store,
                &origin(),
                source,
                &bytes,
                &mut verified,
                &mut report,
            );
            assert_eq!(only_unverified(report).severity, severity);
        }
    }

    /// If the pack files cannot be listed, the run must not pass.
    #[test]
    fn packs_that_cannot_be_listed_are_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = GitStore::create(dir.path()).expect("store");
        let packs = store.common_dir().join("objects").join("pack");
        std::fs::remove_dir_all(&packs).expect("remove");
        std::fs::write(&packs, "not a directory").expect("write");
        let findings = check_packs(&store).findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].kind, FindingKind::Unverified);
        assert_eq!(findings[0].severity, Severity::Error);
        assert_eq!(findings[0].origin, Origin::File { path: packs });
    }

    /// No stored key decodes to one that cannot be encoded again, so these two
    /// only guard against a later change to the encoding.
    #[test]
    fn nodes_and_relationships_whose_keys_cannot_be_compared_are_an_error() {
        // A time of day past midnight.
        let late = acetone_model::Time { nanos: u64::MAX };
        let bad = NodeKey::new("L", vec![Value::Time(late)]).expect("key");
        let node = [(bad.clone(), NodeRecord::new([], Default::default()))];

        let def = acetone_model::schema::LabelDef::new(
            vec!["k".into()],
            [("k".to_owned(), acetone_model::schema::PropertyType::Int)].into(),
            vec!["p".into()],
            Vec::new(),
        )
        .expect("label");
        let schema = [SchemaEntry::Label {
            name: "L".into(),
            def,
        }];
        let mut report = Findings::default();
        check_constraint_violations(&origin(), &schema, &node, &mut report);
        assert_eq!(only_unverified(report).severity, Severity::Error);

        let edge = EdgeKey::new(bad.clone(), "R", bad, Value::Null).expect("edge");
        let edges = [(edge, EdgeRecord::default())];
        let mut report = Findings::default();
        check_referential_integrity(&origin(), &[], &edges, &mut report);
        assert_eq!(only_unverified(report).severity, Severity::Error);
    }
}
