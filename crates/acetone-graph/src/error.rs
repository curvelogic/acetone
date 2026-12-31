//! Error type for the repository/graph layer.

use acetone_model::graph_keys::GraphKeyError;
use acetone_model::manifest::ManifestDecodeError;
use acetone_model::records::{RecordDecodeError, RecordEncodeError};
use acetone_model::schema::SchemaError;
use acetone_model::values::ValueEncodeError;
use acetone_prolly::ProllyError;
use acetone_store::{Hash, StoreError};
use std::path::PathBuf;
use thiserror::Error;

/// What [`Repository::init`](crate::repo::Repository::init) found in a
/// directory it was to put a new repository in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DirectoryContents {
    /// A repository that holds an acetone graph.
    AcetoneRepository,
    /// A git repository with no acetone graph.
    GitRepository,
    /// Anything else.
    Files,
}

impl std::fmt::Display for DirectoryContents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DirectoryContents::AcetoneRepository => "it already holds an acetone graph",
            DirectoryContents::GitRepository => {
                "it already holds a git repository — `acetone init --co-tenant <name>` adds a \
                 graph to that one"
            }
            DirectoryContents::Files => {
                "the directory is not empty — `acetone init <directory>` takes a new or empty one"
            }
        })
    }
}

/// The most commits [`GraphError::AmbiguousHash`] lists.
const MAX_LISTED_COMMITS: usize = 5;

fn ambiguous_hash_message(prefix: &str, commits: &[Hash]) -> String {
    let mut listed: Vec<String> = commits
        .iter()
        .take(MAX_LISTED_COMMITS)
        .map(Hash::to_hex)
        .collect();
    if let Some(more @ 1..) = commits.len().checked_sub(MAX_LISTED_COMMITS) {
        listed.push(format!("{more} more"));
    }
    format!(
        "{prefix:?} begins the hash of {} commits — give more of it: {}",
        commits.len(),
        listed.join(", ")
    )
}

/// Errors from repository operations.
///
/// **Non-exhaustive.** New variants are added as the repository layer grows
/// (`NothingToCommit` arrived in 0.3.1, `Constraints` with
/// ADR-0129), and under ADR-0046 adding one is an *additive* change to the
/// frozen surface. It is only additive for a downstream `match` if that
/// match cannot be exhaustive, hence this attribute: consumers must carry a
/// wildcard arm, and a new variant then never breaks their build. Adding the
/// attribute is itself the one-time break, taken deliberately at the 0.4
/// minor boundary rather than in a patch (`acetone-fht`).
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum GraphError {
    /// The chunk/ref/commit store failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A prolly-tree operation failed.
    #[error(transparent)]
    Prolly(#[from] ProllyError),
    /// The workspace or commit manifest did not decode.
    #[error(transparent)]
    Manifest(#[from] ManifestDecodeError),
    /// A graph key failed to encode or decode.
    #[error(transparent)]
    GraphKey(#[from] GraphKeyError),
    /// A node holds a value of an indexed property that no index entry can
    /// hold, such as a list nested too deep. Leaving the node out would make
    /// the index answer wrongly, so the write (or the index) is refused.
    #[error(
        "node {node} cannot be indexed on ({}): the value has no index entry",
        properties.join(", ")
    )]
    Unindexable {
        /// The node, as the CLI displays it.
        node: String,
        /// The index's properties, in declaration order.
        properties: Vec<String>,
        /// Why the entry has no encoding.
        source: GraphKeyError,
    },
    /// A write, a merge or a new index would store an entry over the size
    /// limits (ADR-0137).
    #[error("{0}")]
    TooLarge(Box<crate::sizes::TooLarge>),
    /// A record failed to encode.
    #[error(transparent)]
    RecordEncode(#[from] RecordEncodeError),
    /// A property value failed to canonically encode (cell-wise merge equality).
    #[error(transparent)]
    ValueEncode(#[from] ValueEncodeError),
    /// A record failed to decode.
    #[error(transparent)]
    RecordDecode(#[from] RecordDecodeError),
    /// A schema entry failed to decode or validate.
    #[error(transparent)]
    Schema(#[from] SchemaError),
    /// Another writer holds the repository's single-writer lock
    /// (spec §4).
    #[error(
        "repository is locked by another writer ({holder}); if that process is dead, \
         remove {path} manually"
    )]
    Locked {
        /// Contents of the lock file (pid and timestamp of the holder).
        holder: String,
        /// The lock file's path, for the manual-recovery instruction.
        path: PathBuf,
    },
    /// Another daemon already holds this worktree's exclusivity lock
    /// (ADR-0077). Deliberately NOT the [`GraphError::Locked`] advice: the
    /// lock lives in the kernel, not in the file's existence — removing the
    /// file would not release it, and WOULD let a second daemon lock a
    /// fresh file at the same path, reopening the double-daemon window.
    #[error(
        "another acetone daemon is already serving this worktree ({holder}); \
         stop it before starting a new one"
    )]
    DaemonExclusive {
        /// Contents of the lock file (pid of the running daemon).
        holder: String,
        /// The lock file's path, for diagnostics.
        path: PathBuf,
    },
    /// `attach` found no attachable co-tenant graph (acetone-gufe); the
    /// reason says which precondition failed: no graph has branches here,
    /// local or remote-tracking; the named graph has none; its default branch
    /// is missing; the only graph's name is reserved; or its `HEAD` holds a
    /// commit that does not settle which branch to be on.
    #[error("no attachable co-tenant graph: {reason}")]
    NoAttachableGraph {
        /// Which precondition failed, in user terms.
        reason: String,
    },
    /// `attach` without `--graph` found several candidate graphs — the
    /// caller must choose.
    #[error("attach needs --graph: candidates are {candidates:?}")]
    AmbiguousAttach {
        /// The attachable graph names.
        candidates: Vec<String>,
    },
    /// The remotes carrying this graph disagree about its branches, and no
    /// `origin` remote (which takes precedence) exists to break the tie —
    /// `attach` refuses rather than guessing (acetone-gufe).
    #[error(
        "remotes {remotes:?} disagree about graph {graph:?}; fetch or prune \
         until they agree, or add an `origin` remote (origin takes precedence)"
    )]
    DisagreeingRemotes {
        /// The graph whose branches disagree.
        graph: String,
        /// The remotes that disagree.
        remotes: Vec<String>,
    },
    /// The workspace ref moved underneath this transaction (another
    /// writer advanced it between load and save).
    #[error("workspace {name:?} changed concurrently; reload and retry")]
    WorkspaceConflict {
        /// Workspace name.
        name: String,
    },
    /// A branch ref moved underneath a commit (concurrent advance).
    #[error("branch {name:?} changed concurrently; reload and retry")]
    BranchConflict {
        /// Branch name.
        name: String,
    },
    /// The repository has no graph checked out: no workspace, and either no
    /// commit yet or one that holds no graph (a repository acetone never
    /// initialised, or the wrong directory).
    #[error(
        "no acetone graph is checked out in this repository — `acetone init \
         --co-tenant <name>` adds one to it, `acetone attach` finds one that \
         came with a clone, and `acetone init <directory>` starts a new \
         repository"
    )]
    NoWorkspace {
        /// Workspace name.
        name: String,
    },
    /// A refspec did not resolve to a tag, branch, ref or commit.
    #[error("cannot resolve {refspec:?} to a tag, branch, ref or commit")]
    UnresolvedRefspec {
        /// The refspec as given.
        refspec: String,
    },
    /// A short name is both a tag and a branch, so it does not say which
    /// one is meant. Either full ref path does.
    #[error("{refspec:?} is both a tag and a branch — write {tag:?} or {branch:?}")]
    AmbiguousRefspec {
        /// The refspec as given.
        refspec: String,
        /// The tag's full ref path.
        tag: String,
        /// The branch's full ref path.
        branch: String,
    },
    /// A short hash begins more than one commit's.
    #[error("{}", ambiguous_hash_message(prefix, commits))]
    AmbiguousHash {
        /// The digits given.
        prefix: String,
        /// The commits they begin, in hash order.
        commits: Vec<Hash>,
    },
    /// [`Repository::init`](crate::repo::Repository::init) was given a
    /// directory that already holds something.
    #[error("{found}")]
    DirectoryNotEmpty {
        /// What it holds.
        found: DirectoryContents,
    },
    /// A new branch or tag was given a name that a refspec already reads as
    /// something else (ADR-0085).
    #[error("a {kind} cannot be named {name:?}: {reason}")]
    ReservedName {
        /// `"branch"` or `"tag"`.
        kind: &'static str,
        /// The name asked for.
        name: String,
        /// Why it is refused.
        reason: &'static str,
    },
    /// A new branch or tag name is a path prefix of an existing one, or the
    /// reverse. Git stores refs as paths, so both cannot exist.
    #[error(
        "{kind} {name:?} cannot exist beside {kind} {existing:?}: one is a path prefix of the other"
    )]
    NameConflict {
        /// `"branch"` or `"tag"`.
        kind: &'static str,
        /// The name asked for.
        name: String,
        /// The name already taken.
        existing: String,
    },
    /// A ref resolved but the object it names is not a readable commit.
    #[error("ref {name:?} does not point at an acetone commit")]
    NotACommit {
        /// The ref name.
        name: String,
    },
    /// Committing requires the checked-out ref to be a branch.
    #[error("cannot commit: the checked-out ref is not a branch")]
    NoCurrentBranch,
    /// A new branch or tag starts at the checked-out commit, and there is none:
    /// nothing has been committed on the branch.
    #[error("nothing is committed yet, so a branch or tag has nowhere to start: commit first")]
    NoCommits,
    /// The workspace has uncommitted changes that the operation would
    /// discard.
    #[error("workspace has uncommitted changes; commit them first")]
    DirtyWorkspace,
    /// `commit` found no change to record: the workspace manifest matches the
    /// checked-out commit's (or, on an unborn branch, is still the blank init
    /// state). A deliberate empty commit — a marker, a CI convention — is the
    /// explicit opt-in
    /// [`Transaction::commit_allow_empty`](crate::repo::Transaction::commit_allow_empty).
    #[error(
        "nothing to commit (workspace matches HEAD); use an allow-empty commit \
         to record one deliberately"
    )]
    NothingToCommit,
    /// A merge is in progress, and this operation is not available until it
    /// is completed or aborted.
    #[error(
        "a merge is in progress; resolve and `commit` it, or drop it with `merge --abort`, first"
    )]
    MergeInProgress,
    /// A workspace discard was asked for while a merge is in progress
    /// (acetone-omk). Discarding would drop the partial merge but leave
    /// `MERGE_HEAD`, so a later commit would record a spurious merge; the
    /// merge's own escape hatch, `merge --abort`, is the way out.
    #[error("a merge is in progress; abort it with `merge --abort` to discard the partial merge")]
    DiscardDuringMerge,
    /// A branch that was expected to exist does not.
    #[error("no such branch {name:?}")]
    NoSuchBranch {
        /// Branch name.
        name: String,
    },
    /// A branch that was expected not to exist already does.
    #[error("branch {name:?} already exists")]
    BranchExists {
        /// Branch name.
        name: String,
    },
    /// A tag that was expected to exist does not.
    #[error("no such tag {name:?}")]
    NoSuchTag {
        /// Tag short name.
        name: String,
    },
    /// An explicitly supplied tag message was empty (or whitespace only).
    /// Caught here, before the store's own guard, so the user sees a
    /// validation message rather than a corruption report.
    #[error("tag message must not be empty — omit the message to default it to the tag name")]
    EmptyTagMessage,
    /// A tag that was expected not to exist already does. Tags are
    /// immutable pointers by design — move one by deleting and re-creating
    /// it deliberately.
    #[error("tag {name:?} already exists")]
    TagExists {
        /// Tag short name.
        name: String,
    },
    /// Deleting the checked-out branch is refused: it would leave the
    /// checked-out ref naming a branch that does not exist.
    #[error("cannot delete branch {name:?}: it is checked out — switch to another branch first")]
    BranchCheckedOut {
        /// Branch name.
        name: String,
    },
    /// The branch has commits that no other branch or tag of the graph
    /// reaches, so deleting it would leave them to be collected
    /// ([`Repository::delete_merged_branch`](crate::repo::Repository::delete_merged_branch)).
    #[error(
        "branch {name:?} has commits that no other branch or tag reaches, the last of them \
         {tip} — merge or tag them first, or delete it anyway with `--force`"
    )]
    BranchNotMerged {
        /// Branch name.
        name: String,
        /// The commit the branch points at.
        tip: Hash,
    },
    /// Another worktree has the branch checked out, so this one may neither
    /// check it out nor delete it (ADR-0089).
    #[error(
        "branch {name:?} is checked out in the worktree at {worktree} — switch that \
         worktree to another branch first (if its directory is gone, `git worktree prune` \
         forgets it)",
        worktree = worktree.display()
    )]
    BranchHeld {
        /// Branch name.
        name: String,
        /// The other worktree.
        worktree: std::path::PathBuf,
    },
    /// `migrate` replaces the history under every worktree but moves only its
    /// own worktree's workspace, so it refuses while another has one
    /// (ADR-0097).
    #[error("{}", other_workspaces_message(worktrees, *interrupted))]
    OtherWorkspaces {
        /// Each other worktree, with the names of the refs that hold its
        /// workspace or unfinished merge.
        worktrees: Vec<(std::path::PathBuf, Vec<String>)>,
        /// Whether an interrupted migration is waiting to be finished. Then a
        /// commit would move a branch that it has still to move.
        interrupted: bool,
    },
    /// `migrate` finished an interrupted migration, then failed at the one it
    /// was asked for.
    #[error(
        "an interrupted migration was finished first{}, but the new one failed",
        backups.as_ref().map(|at| format!(" (the old history is kept under {at})")).unwrap_or_default()
    )]
    AfterRecovery {
        /// The prefix of the finished migration's backup refs, if it has any.
        backups: Option<String>,
        /// What stopped the new migration.
        source: Box<GraphError>,
    },
    /// The branch no longer points at the commit the workspace started from,
    /// so committing would overwrite what others changed (ADR-0089).
    #[error("{}", branch_moved_message(name, started_from.as_ref(), tip.as_ref(), *merging))]
    BranchMoved {
        /// Branch name.
        name: String,
        /// The commit the workspace started from; `None` for a branch that
        /// had no commits.
        started_from: Option<Hash>,
        /// Where the branch is now; `None` if it no longer exists.
        tip: Option<Hash>,
        /// Whether a merge is in progress, which changes the way out.
        merging: bool,
    },
    /// A node lookup supplied the wrong number of key values for the label's
    /// declared key tuple (e.g. `CALL acetone.blame` with one value for a
    /// composite key). Without this guard the
    /// lookup would silently find nothing (acetone-596).
    #[error("{}", key_arity_message(.label, .columns, *.expected, *.got))]
    KeyArityMismatch {
        /// The label whose key tuple was mismatched.
        label: String,
        /// The declared key property names, rendered (e.g. `["dc", "rack"]`).
        columns: String,
        /// The declared key arity.
        expected: usize,
        /// The number of key values supplied.
        got: usize,
    },
    /// A node the operation targets does not exist.
    #[error("no node {label:?} with key {key}")]
    NoSuchNode {
        /// Primary label.
        label: String,
        /// Rendered key.
        key: String,
    },
    /// A rekey named the key the node already has.
    #[error("cannot rekey {label:?} {key} to the same key: nothing would change")]
    RekeySameKey {
        /// Primary label.
        label: String,
        /// Rendered key.
        key: String,
    },
    /// A rekey named another label. A rekey changes a node's key; its label is
    /// part of what the node is.
    #[error("cannot rekey a {old:?} node to label {new:?}: rekey keeps the label")]
    RekeyAcrossLabels {
        /// The node's label.
        old: String,
        /// The label asked for.
        new: String,
    },
    /// A key was given with another number of values than its label declares.
    #[error("{}", key_length_message(.label, .key, *.got))]
    KeyLengthMismatch {
        /// Primary label.
        label: String,
        /// The declared key properties.
        key: Vec<String>,
        /// The number of values given.
        got: usize,
    },
    /// A rekey target key is already taken by another node.
    #[error("cannot rekey to {label:?} {key}: a node with that key already exists")]
    RekeyConflict {
        /// Primary label.
        label: String,
        /// Rendered key.
        key: String,
    },
    /// A relationship-type rename/merge named a source type that the graph
    /// does not have (no schema entry and no edges of that type).
    #[error("no relationship type {name:?} to rename (no declaration and no edges)")]
    NoSuchRelType {
        /// The source type name.
        name: String,
    },
    /// A relationship-type rename/merge cannot proceed as asked
    /// (acetone-lwv2): renaming into an existing type would collapse edges
    /// onto identical keys and `--merge` was not given, the two types'
    /// declarations are irreconcilable (differing discriminator regimes or
    /// property types), or `--merge` hit records that disagree on a shared
    /// property. The `reason` names the specific conflicts (bounded).
    #[error("cannot rename relationship type: {reason}")]
    RelTypeRenameConflict {
        /// A human-readable account of the blocking conflicts.
        reason: String,
    },
    /// A schema change would alter a label's key tuple while nodes bearing that
    /// label already exist. Node identity is `(primary label, key tuple)`
    /// (Invariant #3), so changing the key orphans every existing node's key
    /// from the schema — an unsupported mutation. Redeclare the key only before
    /// adding data, or evolve it with `migrate`.
    #[error(
        "cannot change the key of label {label:?}: nodes already exist under its current key \
         (node identity is immutable — redeclare before adding data, or use migrate)"
    )]
    LabelKeyChanged {
        /// The label whose key tuple the change would alter.
        label: String,
    },
    /// A label was declared, or its declaration changed, with a key property
    /// that has no type (ADR-0136).
    #[error("{}", crate::key_types::refusal(.label, .columns))]
    UntypedKey {
        /// The label being declared.
        label: String,
        /// Its key properties with no type, in key order.
        columns: Vec<crate::key_types::UntypedColumn>,
    },
    /// Declaring a key property `float` would give one key to nodes that are
    /// stored under an integer and the float equal to it (ADR-0136).
    #[error("{}", crate::key_types::shared_identity(.label, .nodes, *.total))]
    KeysBecomeEqual {
        /// The label being declared.
        label: String,
        /// The nodes that would have one key, for the first few such keys.
        nodes: Vec<Vec<acetone_model::graph_keys::NodeKey>>,
        /// How many there are in all.
        total: usize,
    },
    /// A label's first key declaration disagrees with nodes already stored
    /// under the label (ADR-0094): a record holds another value for a property
    /// the key now holds, or a key has another number of values.
    #[error("{}", key_declaration_message(.label, .nodes, *.total))]
    KeyDeclarationContradicted {
        /// The label being declared.
        label: String,
        /// The first few such nodes, each rendered with what is wrong.
        nodes: Vec<String>,
        /// How many there are in all.
        total: usize,
    },
    /// A node was written whose record holds another value for a property its
    /// label's key holds, or whose key has another number of values than the
    /// label declares (ADR-0094).
    #[error("cannot write a node that contradicts its label's key: {0}")]
    NodeContradictsKey(
        /// The node, rendered with what is wrong.
        String,
    ),
    /// A schema change would alter a relationship type's discriminator
    /// while relationships of that type exist (acetone-7qw.12) — the edge
    /// counterpart of [`GraphError::LabelKeyChanged`].
    #[error(
        "cannot change relationship type {rtype:?}'s discriminator while relationships of \
         that type exist: the discriminator decides which stored position a declared type \
         governs and which parallel relationships are distinct. Delete the relationships, \
         change the declaration with `schema apply`, and create them again \
         (`declare-rel-type` cannot express a discriminator, so redeclaring a \
         discriminated type with it would drop the discriminator)"
    )]
    RelDiscriminatorChanged {
        /// The relationship type whose discriminator would change.
        rtype: String,
    },
    /// A write would leave an edge without one of its endpoint nodes present
    /// (referential integrity — Invariant #3 / ADR-0028). The transaction is
    /// rejected before it can commit a structurally invalid graph.
    #[error(
        "operation would leave a dangling {rtype} relationship: its {role} endpoint node {endpoint} does not exist"
    )]
    DanglingEdge {
        /// The relationship type of the offending edge.
        rtype: String,
        /// Which endpoint is missing ("source" or "target").
        role: &'static str,
        /// The rendered missing endpoint (label and key).
        endpoint: String,
    },
    /// A commit's chunking parameters differ from its parent commit's.
    /// Parameters are fixed at repository init (spec §3.2) and propagate
    /// through every manifest unchanged, so a divergence can only be a bug
    /// or tampering; committing it would silently re-chunk history.
    /// Defence in depth from the Gate D freeze audit (acetone-093).
    #[error(
        "cannot commit: workspace chunk parameters {actual} differ from the parent commit's \
         {expected} — chunking is fixed at repository init (spec §3.2)"
    )]
    ChunkParamsMismatch {
        /// The parent commit's parameters, rendered.
        expected: String,
        /// The workspace manifest's parameters, rendered.
        actual: String,
    },
    /// Two versions share no common ancestor, so there is no base for a
    /// three-way merge (unrelated histories).
    #[error("cannot merge {theirs} into {ours}: no common ancestor (unrelated histories)")]
    NoMergeBase {
        /// The current branch's head, in hex.
        ours: String,
        /// The version being merged in, in hex.
        theirs: String,
    },
    /// The persisted `conflicts` map did not decode (spec §6).
    #[error("corrupt conflicts map: {reason}")]
    CorruptConflicts {
        /// What was malformed.
        reason: &'static str,
    },
    /// An `edges_rev` entry has no matching `edges_fwd` record — the reverse map
    /// is derived from the forward map by construction (Invariant #5), so this
    /// can only mean a corrupt reverse map (fsck's edge-symmetry check catches
    /// it). Surfaced rather than silently dropped when reading in-edges.
    #[error("corrupt reverse edge map: {edge} has no forward record")]
    InconsistentReverseEdge {
        /// The rendered offending edge.
        edge: String,
    },
    /// An operation needs a merge in progress but none is (or vice versa).
    #[error("{0}")]
    MergeState(&'static str),
    /// Completing a merge was refused because the resolved graph still
    /// carries graph-level violations (ADR-0041 completion re-validation;
    /// acetone-jm8). Each violation is named in the message — a resolution
    /// can itself compose a dangling edge, drop a required property, or
    /// create a UNIQUE collision, and the operator must be told *which*
    /// (rather than an anonymous refusal that only `fsck` can explain).
    /// Violations are conflict data (Invariant #4): the same records are
    /// reported by `Repository::conflicts` / `CALL acetone.conflicts()`.
    #[error("{}", render_merge_violations(.0))]
    MergeViolations(Vec<crate::merge::GraphViolation>),
    /// The state being saved breaches constraints that the schema declares, by
    /// what the save wrote or newly declares (spec §2, ADR-0129).
    #[error("{0}")]
    Constraints(crate::constraints::ConstraintViolations),
    /// The deadline given by
    /// [`Transaction::set_deadline`](crate::repo::Transaction::set_deadline)
    /// passed while a save compared its writes with the stored graph, or made
    /// the map of secondary labels that a version-1 graph lacks. Nothing was
    /// saved.
    #[error("the time allowed ran out while reading the stored graph; nothing was saved")]
    DeadlinePassed,
    /// A declaration gives a relationship type a required property, which
    /// nothing enforces (ADR-0121).
    #[error(
        "cannot declare relationship type {name:?} with required properties {properties:?}: \
         acetone does not enforce them on relationships. Leave them out (in a schema \
         document, leave out \"required\")"
    )]
    RequiredOnRelType {
        /// The relationship type.
        name: String,
        /// The properties it was to require.
        properties: Vec<String>,
    },
    /// An integer was written to a property declared `float`, and no float
    /// equals it (ADR-0116).
    #[error(
        "cannot write {place}: property {property:?} is declared float, and {reason}. Write a \
         float, or declare the property int"
    )]
    InexactFloat {
        /// The node or relationship, rendered and escaped for display.
        place: String,
        /// The property declared `float`.
        property: String,
        /// Which integer, and why it is refused.
        reason: acetone_model::coerce::CoercionError,
    },
    /// A history rewrite (`acetone migrate`) hit an internal inconsistency
    /// (a cycle in the commit graph, or a reachable commit that vanished), or
    /// a commit whose graph version it cannot rewrite.
    #[error("migrate: {0}")]
    Migrate(String),
    /// An import extractor failed, or a source record could not be mapped to
    /// a canonical node/edge record (spec §7, ADR-0021).
    #[error(transparent)]
    Import(#[from] crate::import::ImportError),
    /// The graph has no faithful projection into tables (spec §9).
    #[error(transparent)]
    Projection(#[from] crate::projection::ProjectionError),
    /// A linked worktree's git-dir basename (its worktree id) is not usable
    /// as a ref-name component, so its durability anchor (ADR-0044) cannot be
    /// written. Failing the save loudly is deliberate: silently skipping the
    /// anchor would revert this worktree to the pre-fix, foreign-gc-vulnerable
    /// state without any signal.
    #[error(
        "cannot anchor linked worktree {id:?} for gc-durability: its id is not \
         a usable ref name"
    )]
    WorktreeAnchorUnnameable {
        /// The offending worktree id (git-dir basename), lossily rendered.
        id: String,
    },
    /// Creating or inspecting the lock file failed for filesystem
    /// reasons other than the lock being held.
    ///
    /// The cause is exposed through `source()` (thiserror infers it from
    /// the field name) and deliberately **not** interpolated into this
    /// variant's `Display`: a chain-walking printer such as the CLI's
    /// `anyhow` `{:#}` renders the cause once via the chain, and rendering
    /// it in both places printed it twice (acetone-cbl.3). `GraphError` is
    /// re-exported on acetone-core's frozen surface (STABILITY.md), so the
    /// field keeps its name.
    #[error("lock file I/O at {path}")]
    LockIo {
        /// The lock file's path.
        path: PathBuf,
        /// The underlying I/O error.
        source: std::io::Error,
    },
    /// A co-tenant `init` or `attach` was asked to add a graph whose name is
    /// not a valid single ref-path component (empty, containing `/` or `..`,
    /// or otherwise rejected by git's ref-format rules), or is one acetone
    /// reserves (ADR-0085). The graph name namespaces the
    /// graph's refs (ADR-0050), so it must be a well-formed ref component.
    #[error("invalid graph name {name:?}: {reason}")]
    InvalidGraphName {
        /// The offending graph name.
        name: String,
        /// Why it was rejected.
        reason: &'static str,
    },
    /// A co-tenant `init` was asked to add a graph that this repository already
    /// hosts (its marker ref already exists).
    #[error("graph {name:?} already exists in this repository")]
    GraphExists {
        /// The graph name.
        name: String,
    },
    /// A co-tenant `init` named a graph whose branches are already here,
    /// though it is not attached: a clone copies the branches and not the
    /// marker (ADR-0092).
    #[error(
        "graph {name:?} already has a branch here, {branch:?}; to use that graph, \
         run `acetone --graph={name} attach`; to start a new one, choose another name"
    )]
    GraphBranchesExist {
        /// The graph name.
        name: String,
        /// One of its branches, as a full ref name.
        branch: String,
    },
    /// A co-tenant `init` targeted a repository that already contains a
    /// standalone acetone workspace of its own. Co-tenant init starts a fresh
    /// graph and shares the per-worktree workspace ref, so it cannot be layered
    /// onto an existing acetone repository (ADR-0050).
    #[error(
        "repository already contains a standalone acetone workspace; cannot add \
         a co-tenant graph to it"
    )]
    ExistingAcetoneWorkspace,
    /// Plain `open` found more than one co-tenant graph marker and cannot
    /// choose. The caller must name one (`open_graph`, or the CLI `--graph`
    /// flag); the names are listed so a UI can offer them (acetone-j6ui).
    #[error(
        "repository hosts multiple acetone graphs ({names:?}); select one with \
         --graph <name>"
    )]
    MultipleGraphs {
        /// The graph names found.
        names: Vec<String>,
    },
    /// `open_graph` (or `--graph`) named a graph this repository does not
    /// host. The available graph names are listed (acetone-j6ui).
    #[error("no acetone graph named {name:?} in this repository; available: {available:?}")]
    NoSuchGraph {
        /// The requested graph name.
        name: String,
        /// The graph names the repository does host.
        available: Vec<String>,
    },
}

/// How many violations a [`GraphError::MergeViolations`] message names before
/// summarising the rest — the full set is available as data via
/// `Repository::conflicts`, so the message stays bounded however large the
/// merge.
const MAX_NAMED_VIOLATIONS: usize = 8;

/// Render the completion-refusal message: a bounded list naming each
/// violation (each line rendered by `GraphViolation`'s `Display`, which
/// escapes attacker-writable labels and keys).
fn render_merge_violations(violations: &[crate::merge::GraphViolation]) -> String {
    let named: Vec<String> = violations
        .iter()
        .take(MAX_NAMED_VIOLATIONS)
        .map(|v| v.to_string())
        .collect();
    let more = violations.len().saturating_sub(MAX_NAMED_VIOLATIONS);
    let suffix = if more > 0 {
        format!("; … and {more} more")
    } else {
        String::new()
    };
    format!(
        "cannot commit: the merge leaves {} graph-level violation(s) — repair the graph \
         (delete the dangling relationship, restore the endpoint, or fix the constraint \
         breach), then commit: {}{suffix}",
        violations.len(),
        named.join("; "),
    )
}

/// Why a key cannot be of `label`, which is declared with none.
fn no_key_message(label: &str) -> String {
    format!("label {label:?} is declared with no key, so it cannot identify a node")
}

fn key_arity_message(label: &str, columns: &str, expected: usize, got: usize) -> String {
    if expected == 0 {
        return no_key_message(label);
    }
    format!(
        "label {label:?} declares a {expected}-column key {columns}, but {got} key value(s) \
         were given — pass a list with one value per key column"
    )
}

fn key_length_message(label: &str, key: &[String], got: usize) -> String {
    if key.is_empty() {
        return no_key_message(label);
    }
    format!(
        "label {label:?} has the key {key:?}, which takes {} value(s), not {got}",
        key.len()
    )
}

fn key_declaration_message(label: &str, nodes: &[String], total: usize) -> String {
    let more = match total.saturating_sub(nodes.len()) {
        0 => String::new(),
        more => format!("\n  … and {more} more"),
    };
    format!(
        "cannot declare this key for label {label:?}: {total} existing node{} it; declare \
         one name for each key value these nodes have, using names their records do not \
         hold:\n  {}{more}",
        if total == 1 {
            " contradicts"
        } else {
            "s contradict"
        },
        nodes.join("\n  "),
    )
}

/// The text of [`GraphError::OtherWorkspaces`].
fn other_workspaces_message(
    worktrees: &[(std::path::PathBuf, Vec<String>)],
    interrupted: bool,
) -> String {
    let shown: Vec<String> = worktrees
        .iter()
        .map(|(at, refs)| format!("{} ({})", at.display(), refs.join(", ")))
        .collect();
    let shown = shown.join("; ");
    let delete = "delete each ref shown with `git update-ref -d <ref>`, run in that worktree \
                  (if its directory is gone, `git worktree prune` forgets it)";
    if interrupted {
        format!(
            "cannot finish an interrupted migration while another worktree has an acetone \
             workspace: {shown}. If the migration was interrupted in one of them, run this \
             there. In any other, abort a merge or discard the changes, but do not commit, as \
             the migration may still have to move the branch; then {delete}"
        )
    } else {
        format!(
            "cannot rewrite history while another worktree has an acetone workspace, which would \
             be left on the old history: {shown}. Commit or discard its changes, then {delete}. \
             It reads its checked-out commit until the next write"
        )
    }
}

fn branch_moved_message(
    name: &str,
    started_from: Option<&Hash>,
    tip: Option<&Hash>,
    merging: bool,
) -> String {
    let start = match started_from {
        Some(start) => format!("started from {start}"),
        None => "started before the branch had any commits".to_owned(),
    };
    let now = match tip {
        Some(tip) => format!(
            "is now at {tip}, but this workspace {start}, so the commit would overwrite whatever \
             differs between the two"
        ),
        None => format!("does not exist, but this workspace {start}"),
    };
    // Each way out must be one that works from here. In a merge, `discard` and
    // `checkout` refuse; with no branch, `merge --abort` refuses and `discard`
    // would leave the empty graph.
    let way_out = match (merging, tip) {
        (true, Some(_)) => "if another worktree checked this branch out, check out there the \
                            one the merge began on, then commit; otherwise run `acetone merge \
                            --abort`, then merge again"
            .to_owned(),
        (true, None) => "a merge is in progress: point HEAD back at the branch it began on, or \
                         restore that branch, then commit"
            .to_owned(),
        (false, _) => {
            let drop = match tip {
                Some(_) => "to drop the workspace's changes, run `acetone discard`",
                None => "if HEAD names the wrong branch, check out the right one",
            };
            let keep = match started_from {
                Some(start) => format!(
                    "run `acetone branch <new> {start}`, `acetone checkout <new>` and commit \
                     there, then merge"
                ),
                None => "export them first".to_owned(),
            };
            format!("{drop}; to keep its changes, {keep}")
        }
    };
    format!("cannot commit: branch {name:?} {now}; {way_out}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::{Endpoint, GraphViolation};

    fn dangling(n: u8) -> GraphViolation {
        GraphViolation::DanglingEdge {
            edge: vec![n],
            endpoint: vec![n],
            role: Endpoint::Dst,
        }
    }

    /// The refusal names each violation, and stays bounded past the cap.
    #[test]
    fn merge_violations_message_is_named_and_bounded() {
        let err = GraphError::MergeViolations(vec![GraphViolation::MissingRequired {
            node: vec![1],
            property: "email".into(),
        }]);
        let message = err.to_string();
        assert!(message.contains("1 graph-level violation(s)"), "{message}");
        assert!(message.contains("\"email\""), "{message}");

        let err = GraphError::MergeViolations((0..20).map(dangling).collect());
        let message = err.to_string();
        assert!(message.contains("20 graph-level violation(s)"), "{message}");
        assert!(message.contains("… and 12 more"), "{message}");
        // Exactly the cap's worth of violation lines are named ("is absent"
        // appears once per named DanglingEdge, not in the guidance text).
        assert_eq!(message.matches("is absent").count(), MAX_NAMED_VIOLATIONS);
    }
}
