//! Repository plumbing: workspace refs, write transactions and commits
//! (spec §3.5, §4; ADR-0010).
//!
//! A [`Repository`] wraps the [`GitStore`] of one graph, which has a git
//! repository to itself or lives inside a code repository under ref names of
//! its own ([`crate::refns`]). Its moving parts:
//!
//! - the **workspace**: a tree of the manifest and the chunks it needs, named
//!   by a ref of the worktree's own ([`WORKTREE_WORKSPACE_REF`], or one for
//!   each graph inside a code repository), giving Dolt-style WORKING state
//!   that survives process exit. The ref is advanced by compare-and-swap, so
//!   a workspace update is atomic and a lost race is a typed error, never a
//!   lost write. It is local-only and never pushed (transferable state lives
//!   in `refs/heads`/`refs/tags`).
//! - the **single-writer lock** ([`crate::lock::WriteLock`], spec §4):
//!   all mutation happens inside a [`Transaction`], which holds the lock
//!   for its lifetime. Readers ([`Snapshot`]) never take it — they are
//!   pinned to an immutable manifest (MVCC by construction).
//! - **commits**: `Transaction::commit` turns the workspace manifest
//!   into a real git commit (manifest + summary in the tree, trailers in
//!   the message, parents from the current branch) and advances the
//!   branch ref, again by compare-and-swap. The commit **anchors the
//!   complete chunk set** of every map root in the manifest, so `git
//!   gc`/`clone`/`push` preserve and transfer whole versions.
//!
//! # Lifecycle contracts (acetone-tqd, acetone-ayq)
//!
//! - [`Repository::open`] is **read-only**: no ref written, no object
//!   stored, no lock taken. A worktree acetone has never written in reads
//!   as a *virtual workspace* — its checked-out commit's committed state —
//!   and its per-worktree workspace ref is materialised by the first write.
//! - [`Repository::checkout_branch`] updates two refs in a fixed,
//!   documented order (workspace first, checked-out ref second); a crash
//!   between them is recovered by re-running the same checkout. See its
//!   docs for the full contract.
//!
//! # Uncommitted workspaces and git gc (acetone-huo)
//!
//! The per-worktree workspace ref points at a **workspace tree**
//! `{manifest, chunks/}` — the commit-tree shape minus the README — whose
//! `chunks/` anchor tree references every chunk the manifest needs. Git's
//! reachability walk follows the tree and keeps those chunks, so even an
//! aggressive foreign `git gc --prune=now` preserves an uncommitted
//! workspace in full. This closes ADR-0010's "commit before external gc"
//! caveat. The anchor tree references existing blobs, so it costs no chunk
//! storage and unchanged shard trees dedupe across saves; it is a
//! local-only ref-plumbing change (no `format_version` bump). A workspace
//! last written before huo (a bare manifest blob) is read transparently
//! and rewritten as a tree on its next content change.

use crate::conflicts::{NamedProperties, WrittenKeys};
use crate::constraints::{Checker, ConstraintViolations, Definitions};
use crate::diff::{EdgeChange, GraphDiff, NodeChange};
use crate::error::{DirectoryContents, GraphError};
use crate::lock::WriteLock;
use crate::merge::{ConflictMap, ManifestMerge, MergeOutcome, merge_over};
use crate::merge_base::{ConflictBase, History};
use crate::names::{check_new_ref_name, is_full_hash, reserved_graph_name};
use crate::refns::GraphRefNamespace;
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::manifest::{LabelMap, Manifest, MapRoot};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, RelTypeDef, SchemaEntry};
use acetone_prolly::{BatchOp, ChunkParams, Root, chunk_set_change, collect_reachable_chunks};
use acetone_store::{
    AnchorTree, Bytes, ChunkStore, Commit, CommitStore, ConsolidateOptions, ConsolidateStats,
    GitStore, GitStoreOptions, Hash, NewCommit, ObjectFormat, RefStore, Signature, StoreError,
    WorkspaceStart,
};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::ops::Bound;
use std::path::Path;

/// The per-worktree workspace ref (ADR-0014). Under git's `refs/worktree/*`
/// namespace, so git and gix resolve it per-worktree: each worktree has its
/// own working state, like its own index.
pub const WORKTREE_WORKSPACE_REF: &str = "refs/worktree/acetone/workspace";
/// The per-worktree `MERGE_HEAD`: names the `theirs` commit while a merge is
/// in progress (spec §6, acetone-14c.4). Present iff the workspace is
/// mid-merge; `commit` reads it as the second parent and clears it.
pub const WORKTREE_MERGE_HEAD_REF: &str = "refs/worktree/acetone/merge-head";
/// Legacy (pre-ADR-0014) shared workspace-ref namespace. Read as a
/// fallback so an existing repository keeps its workspace across the
/// upgrade; the first write migrates to [`WORKTREE_WORKSPACE_REF`]. ADR-0014
/// says why the fallback stays.
pub const WORKSPACE_REF_PREFIX: &str = "refs/acetone/workspaces/";
/// Common-dir anchors that keep a *linked* worktree's uncommitted workspace
/// gc-durable (ADR-0044). A linked worktree's own workspace ref lives under
/// `refs/worktree/*`, which git does NOT enumerate as a gc root from another
/// worktree — so a foreign `git gc --prune=now` from the main worktree would
/// prune its saved-but-uncommitted chunks. Mirroring the workspace tree into
/// `refs/acetone/worktree-anchors/<worktree-id>` — an ordinary ref in the
/// common store, which git enumerates globally — closes that gap. Local-only,
/// like all `refs/acetone/*` (never transferred; operational-constraints).
pub const WORKTREE_ANCHOR_PREFIX: &str = "refs/acetone/worktree-anchors/";
/// Per-graph linked-worktree durability anchors (acetone-j6ui.4):
/// `<worktree>/<graph>`, on a prefix of their own because a legacy flat
/// anchor is a ref FILE at `<worktree>` and git's D/F rule would forbid
/// creating `<worktree>/…` beneath it — a separate namespace lets legacy
/// and per-graph anchors genuinely coexist with no migration step.
pub const WORKTREE_GRAPH_ANCHOR_PREFIX: &str = "refs/acetone/worktree-graph-anchors/";
/// Direct marker refs recording each co-tenant graph hosted in a repository
/// (ADR-0050). `refs/acetone/graphs/<name>` exists iff the repository hosts a
/// co-tenant graph `<name>`; `open` enumerates this prefix to detect the mode
/// and the graph name. A *direct* ref (not the graph's head symref, which
/// `list_refs` skips), so it is discoverable, and local-only like all
/// `refs/acetone/*`.
pub const GRAPHS_REF_PREFIX: &str = "refs/acetone/graphs/";
/// Namespace of branches (git-native). The standalone layout's branch
/// prefix; see [`GraphRefNamespace`](crate::refns::GraphRefNamespace).
pub const BRANCH_REF_PREFIX: &str = "refs/heads/";

/// How [`Repository::rename_rel_type`] treats an edge-key collision — an
/// `old` edge and an existing `new` edge sharing `(src, dst, disc)` — when
/// renaming a relationship type into one that already exists (acetone-lwv2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenamePolicy {
    /// Refuse the rename, naming the collisions, if any edge would collapse
    /// onto an existing target-type edge. The safe default.
    Refuse,
    /// Union each colliding pair's property records into one edge — still
    /// refusing when they disagree on a shared property's value.
    Merge,
}

/// How many edge-key collisions a rename refusal names before summarising
/// the rest (the count is always exact; the sample is bounded).
const RENAME_COLLISION_SAMPLE: usize = 8;
/// Namespace of tags (git-native). The standalone layout's tag prefix.
pub const TAG_REF_PREFIX: &str = "refs/tags/";
/// The branch a fresh repository's checked-out ref points at.
pub const DEFAULT_BRANCH: &str = "main";
/// The default workspace name (one workspace per checkout in v0.1).
pub const DEFAULT_WORKSPACE: &str = "default";

/// Default chunking parameters: content-defined boundaries with a ~4 KiB
/// mean (spec §3.2), 1 KiB minimum and 64 KiB maximum.
pub fn default_chunk_params() -> ChunkParams {
    ChunkParams::new(1024, 12, 65536).expect("default parameters are valid")
}

/// Parameters for [`Repository::init`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct InitOptions {
    /// Object format (hash function) of the new repository.
    pub object_format: ObjectFormat,
    /// Chunking parameters — fixed at init, recorded in every manifest
    /// (spec §3.2: changing them changes every hash).
    pub chunk_params: ChunkParams,
}

impl Default for InitOptions {
    fn default() -> Self {
        InitOptions {
            object_format: ObjectFormat::default(),
            chunk_params: default_chunk_params(),
        }
    }
}

/// Which side to take when bulk-resolving a merge's conflicts (spec §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveSide {
    /// The value on the branch the merge began on (`--all-ours`).
    Ours,
    /// The merged-in version's value (`--all-theirs`).
    Theirs,
}

/// One commit as reported by [`Repository::log`].
#[derive(Debug, Clone)]
pub struct LogEntry {
    /// The commit's address.
    pub id: Hash,
    /// The full commit message (subject, body and trailers).
    pub message: String,
    /// Parsed trailers.
    pub trailers: Vec<(String, String)>,
    /// Parent commit addresses.
    pub parents: Vec<Hash>,
}

/// What [`Repository::attach_co_tenant`] created — all-false/empty on an
/// idempotent re-run, so callers can narrate honestly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachOutcome {
    /// The graph that was attached.
    pub graph: String,
    /// The remote whose view was attached (`None` where no remote carries the
    /// graph: its branches were already here).
    pub remote: Option<String>,
    /// Local branch short names created from remote-tracking refs.
    pub branches_created: Vec<String>,
    /// Whether the graph marker was written (false: already present).
    pub marker_written: bool,
    /// Whether the graph `HEAD` was put on a branch: created, or moved off the
    /// commit it held (false: already on one).
    pub head_set: bool,
}

/// An acetone repository: a bare git repository plus acetone's workspace
/// and lock conventions. See the module docs.
#[derive(Debug)]
pub struct Repository {
    store: GitStore,
    workspace: String,
    /// Where this graph's refs live (ADR-0049). Every branch/tag ref-path
    /// site resolves through it. Standalone for every repository today;
    /// `acetone-5w6` constructs a co-tenant layout here at `open`.
    namespace: GraphRefNamespace,
}

impl Repository {
    /// Create a new acetone repository at `path`: a bare git repository
    /// with an empty graph in the default workspace and the checked-out
    /// ref pointing at the (unborn) default branch. No commit is created
    /// — like Dolt, history starts with the first `commit`. A directory that
    /// holds anything is refused ([`GraphError::DirectoryNotEmpty`]).
    pub fn init(path: &Path, options: InitOptions) -> Result<Repository, GraphError> {
        let mut store_options = GitStoreOptions::default();
        store_options.object_format = options.object_format;
        let store = GitStore::create_with(path, store_options).map_err(|e| match e {
            StoreError::DirectoryNotEmpty { .. } => GraphError::DirectoryNotEmpty {
                found: contents_of(path),
            },
            other => other.into(),
        })?;

        provision_empty_workspace(&store, options.chunk_params, WORKTREE_WORKSPACE_REF)?;
        let namespace = GraphRefNamespace::standalone();
        store.set_head(namespace.head_ref(), &namespace.branch_ref(DEFAULT_BRANCH))?;
        Ok(Repository {
            store,
            workspace: DEFAULT_WORKSPACE.to_owned(),
            namespace,
        })
    }

    /// Add a co-tenant acetone graph named `graph` to the **existing** git
    /// repository at `path` (ADR-0050). Unlike [`init`](Self::init), which
    /// creates a fresh bare repository that *is* the graph, this initialises an
    /// acetone graph *inside* a repository that already holds code: the graph's
    /// branches live under `refs/heads/acetone/<graph>/*`, its current-branch
    /// pointer at `refs/acetone/<graph>/HEAD`, and the code's `refs/heads/*` and
    /// git `HEAD` are left completely untouched.
    ///
    /// A direct marker ref `refs/acetone/graphs/<graph>` records the graph so
    /// [`open`](Self::open) can detect the mode. `options.object_format` is
    /// ignored — the existing repository's object format governs; only
    /// `options.chunk_params` is used, for the empty graph.
    ///
    /// Errors with [`GraphError::InvalidGraphName`] if `graph` is not a valid
    /// single ref-path component, [`GraphError::GraphExists`] if the repository
    /// already hosts a graph of that name,
    /// [`GraphError::GraphBranchesExist`] if it holds branches of one that is
    /// not attached yet (ADR-0092), and
    /// [`GraphError::ExistingAcetoneWorkspace`] if it already contains a
    /// standalone acetone workspace.
    pub fn init_co_tenant(
        path: &Path,
        graph: &str,
        options: InitOptions,
    ) -> Result<Repository, GraphError> {
        validate_new_graph_name(graph)?;
        let store = GitStore::open_discovering(path)?;

        // Preconditions, checked before ANY write so a rejected init leaves the
        // repository — and the user's code — completely untouched.
        let existing_markers = store.list_refs(GRAPHS_REF_PREFIX)?;
        // (1) This graph name must not already exist (a same-graph re-init).
        //     Multiple *distinct* graphs are allowed (acetone-j6ui): each
        //     lives on its own namespace and its own per-graph workspace ref
        //     (acetone-42d), so they do not race. Refusing *before* writing
        //     the marker keeps a failed init from leaving a stray marker.
        let this_marker = format!("{GRAPHS_REF_PREFIX}{graph}");
        if existing_markers
            .iter()
            .any(|(name, _)| name == &this_marker)
        {
            return Err(GraphError::GraphExists {
                name: graph.to_owned(),
            });
        }
        //     Nor may its branches: in a clone they are there without the
        //     marker, and an empty workspace beside them would show the graph
        //     as empty (ADR-0092).
        let namespace = GraphRefNamespace::co_tenant(graph);
        let local = store.list_refs(namespace.branch_prefix())?;
        let branch = match local.into_iter().next() {
            Some((name, _)) => Some(name),
            None => remote_graph_branches(&store)?
                .iter()
                .find_map(|(remote, graphs)| {
                    let (branch, _) = graphs.get(graph)?.first()?;
                    Some(format!("refs/remotes/{remote}/acetone/{graph}/{branch}"))
                }),
        };
        if let Some(branch) = branch {
            return Err(GraphError::GraphBranchesExist {
                name: graph.to_owned(),
                branch,
            });
        }
        // (2) A co-tenant graph must not be layered onto a *standalone*
        //     acetone repository (which owns refs/heads/main etc. — a later
        //     write would race the standalone workspace). A standalone repo
        //     has a workspace ref but NO graph marker; once any graph marker
        //     exists the repo is already co-tenant, and a global workspace
        //     ref there is a first co-tenant graph's not-yet-migrated
        //     workspace (acetone-42d), not a standalone one — so only guard
        //     when there is no marker at all. The probe scans EVERY
        //     worktree (acetone-zavr.9): per-worktree refs are invisible
        //     across worktree boundaries, so a single-store read from a
        //     linked worktree would miss the main worktree's workspace.
        if existing_markers.is_empty()
            && store.any_worktree_has_ref(&[
                WORKTREE_WORKSPACE_REF,
                &workspace_ref(DEFAULT_WORKSPACE),
            ])?
        {
            return Err(GraphError::ExistingAcetoneWorkspace);
        }

        // Before adding a SECOND graph, migrate an existing sole graph's
        // workspace off the pre-split shared ref onto its own per-graph ref
        // (PR #263 review blocker 1). The shared-global fallback fires only
        // for a sole graph (`legacy_ref_value`); once this init makes the
        // repository multi-graph, the existing graph would lose visibility
        // of a workspace still on the shared ref — and a half-initialised
        // *new* graph could read it as its own. Doing this BEFORE writing
        // the new marker means a crash mid-migration leaves the repo still
        // single-graph (the new marker absent), where the fallback is still
        // valid, so no state reads another graph's workspace. Idempotent.
        if let [(only, _)] = existing_markers.as_slice() {
            let existing = only.strip_prefix(GRAPHS_REF_PREFIX).unwrap_or(only);
            validate_graph_name(existing)?;
            migrate_shared_worktree_refs(&store, &GraphRefNamespace::co_tenant(existing))?;
        }

        // Write the marker FIRST (ADR-0050). The marker is what makes `open`
        // choose the safe co-tenant layout, so it must exist before the
        // workspace ref does: were the order reversed, a crash between
        // provisioning the workspace and writing the marker would leave a repo
        // that `open` reads as *standalone* — and a later write would commit
        // onto the user's `refs/heads/main`, destroying code. Marker-first, any
        // interrupted init instead opens as co-tenant and fails safely
        // (`NoWorkspace`/`NoCurrentBranch`), touching only `refs/acetone/*`.
        let filler = store.put(b"")?;
        let marker = format!("{GRAPHS_REF_PREFIX}{graph}");
        store.write_ref(&marker, None, &filler)?;

        // Seed this graph's OWN per-worktree workspace ref (acetone-j6ui),
        // not the shared global one — so a second co-tenant graph does not
        // find an existing workspace on the global ref and refuse.
        provision_empty_workspace(&store, options.chunk_params, namespace.workspace_ref())?;

        // The graph's own current-branch pointer; the code's git HEAD is not
        // touched.
        store.set_head(namespace.head_ref(), &namespace.branch_ref(DEFAULT_BRANCH))?;
        Ok(Repository {
            store,
            workspace: DEFAULT_WORKSPACE.to_owned(),
            namespace,
        })
    }

    /// Reattach a cloned co-tenant graph (acetone-gufe): recreate the
    /// LOCAL-ONLY state a `git clone` does not transfer — the graph marker,
    /// the graph's `HEAD` symref, and local branches from their
    /// remote-tracking refs — so graph tooling works after
    /// `clone` + `attach` with no git plumbing. The ref shape comes from
    /// [`GraphRefNamespace`], the same source of truth `init`/`open` use.
    ///
    /// Idempotent: an existing local branch is never moved, an existing
    /// marker is left alone, and an existing graph `HEAD` — wherever the
    /// user has since pointed it — is never reset; the returned
    /// [`AttachOutcome`] reports exactly what was created. With `graph`
    /// omitted, exactly one attachable candidate attaches; several refuse
    /// with [`GraphError::AmbiguousAttach`] naming them; a sole candidate
    /// whose name ADR-0085 reserves attaches only when `graph` names it, or
    /// when it is already attached; none — or a named
    /// graph with no branches — refuses with
    /// [`GraphError::NoAttachableGraph`]. Candidate names are the
    /// union across remotes, or, when no remote carries a graph, the graphs
    /// with local branches, which is what a bare or mirror clone holds
    /// (ADR-0092). The chosen graph's branches come from
    /// `origin` where it carries the graph (**origin takes precedence**,
    /// even over a disagreeing second remote — git's own centre of
    /// gravity), else from the sole carrying remote, else from several
    /// remotes only when they agree byte-for-byte — disagreement without
    /// an origin refuses ([`GraphError::DisagreeingRemotes`]) rather than
    /// guessing.
    ///
    /// A `HEAD` that holds a commit instead of a branch, as a mirror clone
    /// copies it, moves to a branch at that commit; with no such branch, or
    /// several and none the default, attach refuses.
    ///
    /// Deliberately does NOT provision a workspace ref: the graph's
    /// committed state reads through the virtual-workspace fallback, and
    /// the first write materialises the per-worktree workspace — an empty
    /// provision (what `init` seeds) would be wrong for a graph with
    /// history.
    pub fn attach_co_tenant(path: &Path, graph: Option<&str>) -> Result<AttachOutcome, GraphError> {
        let store = GitStore::open_discovering(path)?;
        let by_remote = remote_graph_branches(&store)?;
        // Attach must not layer a graph onto a STANDALONE acetone
        // repository — init's ExistingAcetoneWorkspace guard, mirrored
        // (PR #285 review F1): the co-tenant legacy fallback would read the
        // standalone repository's workspace as the attached graph's own,
        // cross-wiring two graphs' data.
        let existing_markers = store.list_refs(GRAPHS_REF_PREFIX)?;
        if existing_markers.is_empty()
            && store.any_worktree_has_ref(&[
                WORKTREE_WORKSPACE_REF,
                &workspace_ref(DEFAULT_WORKSPACE),
            ])?
        {
            return Err(GraphError::ExistingAcetoneWorkspace);
        }

        // Choose the graph NAME first — the union of names across remotes —
        // then the remote view of that graph, so `--graph` works in every
        // remote configuration (PR #285 review F3b).
        // With no remote view of any graph, the candidates are the graphs with
        // branches here already: a bare or mirror clone copies a graph's
        // branches as local ones (ADR-0092).
        let mut all_graphs: BTreeSet<String> = by_remote
            .values()
            .flat_map(|graphs| graphs.keys().cloned())
            .collect();
        if all_graphs.is_empty() {
            all_graphs = store
                .list_refs("refs/heads/acetone/")?
                .iter()
                .filter_map(|(name, _)| split_graph_branch(name.strip_prefix("refs/heads/")?))
                .map(|(graph, _)| graph.to_owned())
                .collect();
        }
        let graph = match graph {
            Some(name) => {
                validate_graph_name(name)?;
                name.to_owned()
            }
            None => {
                let names: Vec<String> = all_graphs.iter().cloned().collect();
                match names.as_slice() {
                    [] => {
                        return Err(GraphError::NoAttachableGraph {
                            reason: "no acetone graph branches were found \
                                     (clone a repository that carries a co-tenant \
                                     graph, or fetch one first)"
                                .to_owned(),
                        });
                    }
                    // A reserved name (ADR-0085) is attached on request,
                    // never picked up just because a remote offers it.
                    [only] => match reserved_graph_name(only) {
                        Some(why)
                            if store
                                .read_ref(&format!("{GRAPHS_REF_PREFIX}{only}"))?
                                .is_none() =>
                        {
                            return Err(GraphError::NoAttachableGraph {
                                reason: format!(
                                    "the only graph here is called {only:?}, and {why}; \
                                     to attach it all the same, name it with `--graph=<NAME>`"
                                ),
                            });
                        }
                        _ => only.clone(),
                    },
                    several => {
                        return Err(GraphError::AmbiguousAttach {
                            candidates: several.to_vec(),
                        });
                    }
                }
            }
        };
        let namespace = GraphRefNamespace::co_tenant(&graph);
        let marker = format!("{GRAPHS_REF_PREFIX}{graph}");
        let marker_missing = store.read_ref(&marker)?.is_none();
        let head = store.read_head(namespace.head_ref())?;
        let local: GraphBranches = store
            .list_refs(namespace.branch_prefix())?
            .into_iter()
            .filter_map(|(name, tip)| Some((namespace.branch_name(&name)?.to_owned(), tip)))
            .collect();

        // The remote view of the chosen graph: `origin` wins where it
        // carries the graph (documented precedence — git's own centre of
        // gravity); else the sole carrying remote; else remotes that agree
        // byte-for-byte attach, and disagreeing ones refuse rather than
        // guess (PR #285 review F3).
        let mut views: Vec<(String, Vec<(String, Hash)>)> = by_remote
            .iter()
            .filter_map(|(remote, graphs)| {
                graphs.get(&graph).map(|branches| {
                    let mut sorted = branches.clone();
                    sorted.sort();
                    (remote.clone(), sorted)
                })
            })
            .collect();
        let (remote_used, branches) = if views.is_empty() {
            // No remote carries the graph: attach the branches already here.
            if local.is_empty() {
                return Err(GraphError::NoAttachableGraph {
                    reason: format!(
                        "graph {graph:?} has no branches here, neither local nor remote-tracking"
                    ),
                });
            }
            (None, Vec::new())
        } else if let Some(pos) = views.iter().position(|(r, _)| r == "origin") {
            let (remote, branches) = views.swap_remove(pos);
            (Some(remote), branches)
        } else if views.len() == 1 {
            let (remote, branches) = views.pop().expect("len 1");
            (Some(remote), branches)
        } else if views.windows(2).all(|w| w[0].1 == w[1].1) {
            // Several non-origin remotes in byte-for-byte agreement: any
            // view will do; name the first for the record.
            let (remote, branches) = views.swap_remove(0);
            (Some(remote), branches)
        } else {
            return Err(GraphError::DisagreeingRemotes {
                graph,
                remotes: views.into_iter().map(|(r, _)| r).collect(),
            });
        };

        // The default branch must exist on the chosen remote — it is what
        // the graph HEAD will point at.
        if let Some(remote) = &remote_used
            && !branches.iter().any(|(b, _)| b == DEFAULT_BRANCH)
        {
            return Err(GraphError::NoAttachableGraph {
                reason: format!(
                    "graph {graph:?} lacks the default branch \
                     {DEFAULT_BRANCH:?} on remote {remote:?}"
                ),
            });
        }

        // Where the graph HEAD is to point, if it is not on a branch already;
        // settled before any write.
        let head_branch = match head {
            Some(_) => None,
            None => {
                let mut tips = local.clone();
                for (branch, tip) in &branches {
                    if !local.iter().any(|(b, _)| b == branch) {
                        tips.push((branch.clone(), *tip));
                    }
                }
                let at = store.head_commit_id(namespace.head_ref())?;
                Some(choose_head_branch(&graph, &tips, at)?)
            }
        };

        // Before this attach makes the repository multi-graph, migrate a
        // sole existing graph's workspace off the pre-split shared ref —
        // init's PR #263 discipline, mirrored (PR #285 review F2): once a
        // second marker exists, the shared-ref fallback stops firing and
        // the sole graph's uncommitted work would be orphaned silently.
        if let [(only, _)] = existing_markers.as_slice() {
            let existing = only.strip_prefix(GRAPHS_REF_PREFIX).unwrap_or(only);
            if existing != graph {
                validate_graph_name(existing)?;
                migrate_shared_worktree_refs(&store, &GraphRefNamespace::co_tenant(existing))?;
            }
        }

        // Marker FIRST, inheriting init's crash-safety discipline: from the
        // marker's existence onward the repository opens co-tenant and every
        // later step touches only the graph's own namespace. A crash after
        // the marker leaves a partial state a re-run heals (tested).
        if marker_missing {
            let filler = store.put(b"")?;
            store.write_ref(&marker, None, &filler)?;
        }

        // Local branches from their remote-tracking values — never moving
        // one that already exists (idempotence; the user's local state
        // wins). Branch components are remote-controlled; the store's
        // validated_ref_name rejects traversal and control bytes at the
        // write, so a hostile name cannot escape the namespace.
        let mut branches_created = Vec::new();
        for (branch, hash) in &branches {
            let local = namespace.branch_ref(branch);
            if store.read_ref(&local)?.is_none() {
                store.write_ref(&local, None, hash)?;
                branches_created.push(branch.clone());
            }
        }
        branches_created.sort();

        // The graph HEAD, unless it is on a branch — a re-attach never resets
        // a pointer the user has since moved.
        let head_set = head_branch.is_some();
        if let Some(branch) = head_branch {
            store.set_head(namespace.head_ref(), &namespace.branch_ref(&branch))?;
        }

        Ok(AttachOutcome {
            graph,
            remote: remote_used,
            branches_created,
            marker_written: marker_missing,
            head_set,
        })
    }

    /// Open an existing acetone repository (its default workspace),
    /// discovering it by walking up from `path` — so `path` may be any
    /// subdirectory of the repository, matching `git -C <path>` (ADR-0034).
    /// The discovered repository is opened with the same reduced-trust
    /// isolated options as an exact open; discovery changes only which
    /// directory is opened, never the trust posture.
    ///
    /// Errors with [`StoreError::NotARepository`] if no repository encloses
    /// `path` up to the discovery boundary (filesystem root or a
    /// `GIT_CEILING_DIRECTORIES` entry), and with [`GraphError::NoWorkspace`]
    /// if the discovered git repository was never initialised by acetone.
    ///
    /// The ref layout — standalone or co-tenant — is detected from the graph
    /// marker refs (ADR-0050): a repository with a `refs/acetone/graphs/<name>`
    /// marker opens in co-tenant mode for that graph; otherwise standalone.
    ///
    /// `open` is **read-only** (acetone-ayq): it writes no ref, stores no
    /// object and takes no lock, so it works on a read-only filesystem and
    /// never contends with a writer. A worktree acetone has never written in —
    /// a fresh `git worktree add` — is *not* provisioned here: it reads as a
    /// **virtual workspace** equal to its checked-out commit's committed
    /// state, and the first write materialises its per-worktree workspace
    /// ref.
    pub fn open(path: &Path) -> Result<Repository, GraphError> {
        let store = GitStore::open_discovering(path)?;
        let namespace = detect_namespace(&store)?;
        let repo = Repository {
            store,
            workspace: DEFAULT_WORKSPACE.to_owned(),
            namespace,
        };
        // Fail fast (still read-only): the effective workspace manifest must
        // decode, so a damaged repository — or a git repository acetone never
        // initialised (`NoWorkspace`) — is reported at open, not on first use.
        repo.workspace_manifest()?;
        Ok(repo)
    }

    /// Open a *named* co-tenant graph, for a repository that hosts more than
    /// one (acetone-j6ui): where [`Self::open`] cannot choose and returns
    /// [`GraphError::MultipleGraphs`], this selects `graph` directly. Errors
    /// with [`GraphError::NoSuchGraph`] (listing the available names) if the
    /// repository hosts no graph by that name. Read-only, like `open`.
    pub fn open_graph(path: &Path, graph: &str) -> Result<Repository, GraphError> {
        validate_graph_name(graph)?;
        let store = GitStore::open_discovering(path)?;
        // The marker ref is the authority on which graphs exist (ADR-0050);
        // require it, so a typo names a graph rather than silently opening an
        // empty co-tenant layout that would read as `NoWorkspace`.
        let marker = format!("{GRAPHS_REF_PREFIX}{graph}");
        if store.read_ref(&marker)?.is_none() {
            return Err(GraphError::NoSuchGraph {
                name: graph.to_owned(),
                available: list_graph_names(&store)?,
            });
        }
        let repo = Repository {
            store,
            workspace: DEFAULT_WORKSPACE.to_owned(),
            namespace: GraphRefNamespace::co_tenant(graph),
        };
        repo.workspace_manifest()?;
        Ok(repo)
    }

    /// The names of every co-tenant graph this repository hosts, sorted
    /// (acetone-j6ui). Empty for a standalone repository or one acetone has
    /// never initialised. Read-only.
    pub fn list_graphs(path: &Path) -> Result<Vec<String>, GraphError> {
        let store = GitStore::open_discovering(path)?;
        list_graph_names(&store)
    }

    /// Build the workspace tree (`{manifest, chunks/}`, huo) for the manifest
    /// blob `manifest_hash`, anchoring its complete chunk set. Returns the
    /// tree hash the workspace ref should point at.
    ///
    /// `start` is the commit the workspace's changes will be changes to
    /// (ADR-0089): the commit whose manifest this is, or for a partial merge
    /// `ours`.
    pub(crate) fn workspace_tree_for(
        &self,
        manifest_hash: &Hash,
        start: Option<&WorkspaceStart>,
    ) -> Result<Hash, GraphError> {
        let manifest = read_manifest_chunk(&self.store, manifest_hash)?;
        let base = start_commit(start);
        let anchors = anchor_tree_for(&self.store, manifest_hash, &manifest, base)?;
        // The blob as it is, not encoded again: one of an earlier format version
        // would come out as another (ADR-0132).
        let bytes = manifest_chunk(&self.store, manifest_hash)?;
        Ok(self
            .store
            .write_workspace_tree_over(&bytes, anchors, start)?)
    }

    /// The workspace's manifest blob and what it started from (ADR-0089).
    ///
    /// A workspace equal to the checked-out commit holds no changes, so it
    /// starts from that commit whatever it recorded, except in a merge: settled
    /// for `theirs`, it can equal the tip of the merged branch, which another
    /// worktree of a co-tenant graph may have checked out. Any other workspace
    /// starts from what it recorded. `None`, not known, comes only from a
    /// stored workspace written before the record existed: `commit` lets that
    /// one through, so nothing else may produce it.
    fn workspace_state(&self) -> Result<(Hash, Option<WorkspaceStart>), GraphError> {
        let Some(target) = self.workspace_ref_target()? else {
            // Content and start must come from one read of the tip: another
            // worktree may move it between two.
            let (commit, manifest_hash) = self.virtual_workspace()?;
            return Ok((manifest_hash, Some(WorkspaceStart::Commit(commit))));
        };
        let manifest_hash = self.store.workspace_manifest_hash(&target)?;
        let start = match self.head_commit()? {
            Some(tip)
                if same_graph(
                    &self.store,
                    &self.commit_manifest_hash(&tip)?,
                    &manifest_hash,
                ) =>
            {
                let merging = match self.merge_head()? {
                    Some(theirs) => !self.is_merge_committed(&theirs)?,
                    None => false,
                };
                let recorded = match merging {
                    true => self.store.workspace_start(&target)?,
                    false => None,
                };
                Some(recorded.unwrap_or(WorkspaceStart::Commit(tip)))
            }
            None if is_blank(
                &self.store,
                &read_manifest_chunk(&self.store, &manifest_hash)?,
            )? =>
            {
                Some(WorkspaceStart::Unborn)
            }
            _ => self.store.workspace_start(&target)?,
        };
        Ok((manifest_hash, start))
    }

    /// What a virtual workspace (one with no ref, see
    /// [`workspace_manifest_hash`](Self::workspace_manifest_hash)) stands for:
    /// the checked-out commit and its manifest blob.
    fn virtual_workspace(&self) -> Result<(Hash, Hash), GraphError> {
        let commit = self.head_commit()?.ok_or_else(|| GraphError::NoWorkspace {
            name: self.workspace.clone(),
        })?;
        match self.commit_manifest_hash(&commit) {
            Ok(manifest) => Ok((commit, manifest)),
            // Somebody's code, not a damaged graph.
            Err(_) if self.store.is_commit_without_graph(&commit) => Err(GraphError::NoWorkspace {
                name: self.workspace.clone(),
            }),
            Err(err) => Err(err),
        }
    }

    /// Record that the workspace, whose content is already right, now starts
    /// from `commit`. Best effort, called after the commit that made it so has
    /// landed: without the record the workspace still equals that commit, and
    /// if the branch then moves elsewhere the older record is refused all the
    /// same.
    fn restart_workspace_at(&self, commit: &Hash) {
        let restart = || -> Result<(), GraphError> {
            let Some(current) = self.workspace_ref_value()? else {
                return Ok(());
            };
            let start = WorkspaceStart::Commit(*commit);
            match self.store.restart_workspace_tree(&current, &start)? {
                Some(tree) if tree != current => self.cas_workspace(Some(&current), &tree),
                _ => Ok(()),
            }
        };
        let _ = restart();
    }

    /// Refuse to use branch `full` while another worktree has it checked out
    /// (git's own rule). A co-tenant graph has one `HEAD` for all worktrees,
    /// so there it is never held by one of them alone.
    fn check_branch_not_held(&self, full: &str) -> Result<(), GraphError> {
        if self.namespace.head_ref() != "HEAD" {
            return Ok(());
        }
        match self
            .store
            .other_worktrees_on(full, self.namespace.workspace_ref())?
            .into_iter()
            .next()
        {
            None => Ok(()),
            Some(worktree) => Err(GraphError::BranchHeld {
                name: self.namespace.branch_name(full).unwrap_or(full).to_owned(),
                worktree,
            }),
        }
    }

    /// The underlying store (for layers building on the plumbing, e.g.
    /// fsck's reachability walk).
    pub fn store(&self) -> &GitStore {
        &self.store
    }

    /// The workspace's name.
    pub fn workspace_name(&self) -> &str {
        &self.workspace
    }

    /// The current value of this graph's per-worktree workspace ref, if
    /// present (acetone-j6ui: per-graph for co-tenant, the global name for
    /// standalone). This is a workspace *tree* (huo) — or, for a workspace
    /// last written before huo, the manifest blob directly. This is the ref
    /// the CAS on save targets, so it is the *only* one used for the
    /// transaction's `expected` value — the fallbacks below supply
    /// *content* to read, never the CAS baseline, which is why a
    /// fallback read cannot desync the CAS (`begin_write`).
    fn workspace_ref_value(&self) -> Result<Option<Hash>, GraphError> {
        Ok(self.store.read_ref(self.namespace.workspace_ref())?)
    }

    /// The value of a pre-split shared workspace ref this graph may still
    /// find its workspace under, in fallback order (acetone-j6ui): the
    /// shared global `refs/worktree/acetone/workspace` a co-tenant graph
    /// written before the per-graph split used, then the pre-ADR-0014
    /// shared `refs/acetone/workspaces/<name>`. Read only — never CAS'd.
    ///
    /// The shared-global fallback fires **only when this graph is the sole
    /// graph** in the repository (PR #263 review blocker 1): that ref is a
    /// single-graph pre-split artifact, and once several graphs coexist it
    /// is not attributable to any one — so a graph among many (in
    /// particular a half-initialised second graph whose per-graph ref does
    /// not exist yet) must never read it and mistake another graph's
    /// workspace for its own. `init_co_tenant` migrates the sole graph's
    /// shared workspace to its per-graph ref before adding a second graph,
    /// so the sole graph does not lose visibility of it here.
    fn legacy_ref_value(&self) -> Result<Option<Hash>, GraphError> {
        if let Some(shared) = self.namespace.legacy_workspace_ref()
            && self.is_sole_graph()?
            && let Some(hash) = self.store.read_ref(shared)?
        {
            return Ok(Some(hash));
        }
        Ok(self.store.read_ref(&workspace_ref(&self.workspace))?)
    }

    /// Whether this repository hosts at most one co-tenant graph — the
    /// condition under which a pre-split shared worktree ref is
    /// unambiguously this graph's (acetone-j6ui). Standalone repositories
    /// have no markers and never take the shared-global fallback anyway.
    pub(crate) fn is_sole_graph(&self) -> Result<bool, GraphError> {
        Ok(self.store.list_refs(GRAPHS_REF_PREFIX)?.len() <= 1)
    }

    /// The effective workspace-ref target: this graph's per-worktree ref,
    /// or — for a repository written before a workspace-ref split — a
    /// pre-split shared ref (per-graph split, then pre-ADR-0014). `None`
    /// means the workspace is **virtual** (acetone-ayq): it reads as the
    /// checked-out commit's manifest and no ref is materialised. `migrate`
    /// uses this to know whether the workspace needs a journalled ref swing
    /// at all. The per-graph ref always wins, so once the first write has
    /// materialised it a stale shared ref is never read.
    pub(crate) fn workspace_ref_target(&self) -> Result<Option<Hash>, GraphError> {
        if let Some(hash) = self.workspace_ref_value()? {
            return Ok(Some(hash));
        }
        self.legacy_ref_value()
    }

    /// The manifest blob hash of the current workspace, resolving the ref
    /// target (a workspace tree, or a bare manifest blob for a pre-huo
    /// workspace) to the manifest blob.
    ///
    /// When *neither* workspace ref exists — a worktree acetone has never
    /// written in, e.g. a fresh `git worktree add` (branch or detached,
    /// acetone-cm9) — the workspace is **virtual**: it reads as the
    /// checked-out commit's committed manifest, resolved read-only, and no
    /// ref is written (acetone-ayq). The first write materialises the
    /// per-worktree ref via [`cas_workspace`](Self::cas_workspace)'s
    /// expected-`None` create, always under the writer lock, so there is no
    /// provisioning race. Only a genuinely unborn `HEAD` with no workspace
    /// ref has no state to read at all ([`GraphError::NoWorkspace`]).
    fn workspace_manifest_hash(&self) -> Result<Hash, GraphError> {
        if let Some(target) = self.workspace_ref_target()? {
            return Ok(self.store.workspace_manifest_hash(&target)?);
        }
        Ok(self.virtual_workspace()?.1)
    }

    /// The current workspace manifest (decoded and validated).
    pub fn workspace_manifest(&self) -> Result<Manifest, GraphError> {
        let hash = self.workspace_manifest_hash()?;
        read_manifest_chunk(&self.store, &hash)
    }

    /// A read-only view of the current workspace, pinned to its manifest
    /// (later workspace advances do not affect it — MVCC).
    pub fn workspace_snapshot(&self) -> Result<Snapshot<'_>, GraphError> {
        Ok(Snapshot {
            store: &self.store,
            manifest: self.workspace_manifest()?,
            merge_head_ref: self.namespace.merge_head_ref().to_owned(),
            legacy_merge_head_ref: self.namespace.legacy_merge_head_ref().map(str::to_owned),
        })
    }

    /// Where this graph's refs live (ADR-0049): the layout every branch/tag
    /// ref-path resolves through. Standalone for every repository today.
    pub fn namespace(&self) -> &GraphRefNamespace {
        &self.namespace
    }

    /// The full ref name of the checked-out branch, if the checked-out
    /// ref is a branch.
    pub fn current_branch(&self) -> Result<Option<String>, GraphError> {
        Ok(self
            .store
            .read_head(self.namespace.head_ref())?
            .filter(|name| self.namespace.branch_name(name).is_some()))
    }

    /// The checked-out commit: the tip of the checked-out branch, or the
    /// commit a detached `HEAD` names. `None` only while the branch is unborn.
    /// Whether a branch is checked out is [`Self::current_branch`]'s question.
    pub fn head_commit(&self) -> Result<Option<Hash>, GraphError> {
        Ok(self.store.head_commit_id(self.namespace.head_ref())?)
    }

    /// The commit a merge in progress takes as `ours`: the one its workspace
    /// started from (ADR-0089). `HEAD` need not be there: it may be detached,
    /// or another worktree of a co-tenant graph may have moved it. A workspace
    /// that records none takes the tip of the checked-out branch, and
    /// [`GraphError::MergeState`] if there is no branch.
    pub fn merge_ours(&self) -> Result<Hash, GraphError> {
        match self.workspace_state()?.1 {
            Some(WorkspaceStart::Commit(ours)) => Ok(ours),
            _ => self.merge_branch_tip(),
        }
    }

    /// The tip of the branch a merge in progress will advance, for what
    /// finishes or drops the merge. Refused with no branch checked out.
    fn merge_branch_tip(&self) -> Result<Hash, GraphError> {
        if self.current_branch()?.is_none() {
            return Err(GraphError::MergeState(
                "merge in progress but no branch is checked out; point HEAD back \
                 at the branch the merge was started on",
            ));
        }
        self.head_commit()?.ok_or(GraphError::MergeState(
            "merge in progress but the branch is unborn",
        ))
    }

    /// Whether the workspace differs from the checked-out commit's committed
    /// state. True when `HEAD` is unborn and the workspace is no longer the
    /// empty graph it was initialised with — and, always, when the workspace
    /// manifest differs from the checked-out commit's. The checked-out commit is
    /// resolved via [`GitStore::head_commit_id`], so a **detached** worktree is
    /// compared against its checked-out commit (not spuriously against the empty
    /// graph, acetone-cm9), and a pristine detached bootstrap reads as clean.
    pub fn is_dirty(&self) -> Result<bool, GraphError> {
        let workspace = self.workspace_manifest_hash()?;
        match self.head_commit()? {
            None => {
                // Unborn HEAD (no commit): dirty iff the workspace has left its
                // init state (an empty graph under the manifest's own
                // chunk parameters).
                let manifest = read_manifest_chunk(&self.store, &workspace)?;
                Ok(!is_blank(&self.store, &manifest)?)
            }
            Some(head) => {
                let committed = self.commit_manifest_hash(&head)?;
                Ok(!same_graph(&self.store, &workspace, &committed))
            }
        }
    }

    /// All branches, as `(short name, commit)` pairs in name order.
    pub fn branches(&self) -> Result<Vec<(String, Hash)>, GraphError> {
        Ok(self
            .store
            .list_refs(self.namespace.branch_prefix())?
            .into_iter()
            .map(|(name, hash)| {
                let short = self
                    .namespace
                    .branch_name(&name)
                    .unwrap_or(&name)
                    .to_owned();
                (short, hash)
            })
            .collect())
    }

    /// Create branch `name` at `refspec` (default: the current head
    /// commit). Does not check the branch out.
    ///
    /// Refuses a name a refspec reads as something else — a full commit
    /// hash, `HEAD`, `@`, anything starting with `-` or `refs/`
    /// ([`GraphError::ReservedName`], ADR-0085) — and one that is a path
    /// prefix of an existing branch, or the reverse
    /// ([`GraphError::NameConflict`]).
    pub fn create_branch(&self, name: &str, refspec: Option<&str>) -> Result<Hash, GraphError> {
        let target = match refspec {
            Some(spec) => self.resolve_commit(spec)?,
            None => self.head_commit()?.ok_or(GraphError::NoCommits)?,
        };
        let full = self.namespace.branch_ref(name);
        // Existence first: a caller may treat "already there" as success,
        // and the name rules bind only new names.
        if self.store.read_ref(&full)?.is_some() {
            return Err(GraphError::BranchExists {
                name: name.to_owned(),
            });
        }
        let taken = self.branches()?;
        check_new_ref_name("branch", name, taken.iter().map(|(n, _)| n.as_str()))?;
        match self.store.write_ref(&full, None, &target) {
            Ok(()) => Ok(target),
            Err(StoreError::CasFailed { .. }) => Err(GraphError::BranchExists {
                name: name.to_owned(),
            }),
            Err(e) => Err(e.into()),
        }
    }

    /// Delete branch `name`, returning the commit it pointed at. Refuses to
    /// delete the checked-out branch ([`GraphError::BranchCheckedOut`]) or one
    /// another worktree has checked out ([`GraphError::BranchHeld`]) — either
    /// would leave a `HEAD` naming a branch that does not exist. Deletes only
    /// the commit it returns: a branch that moves meanwhile is left alone
    /// ([`GraphError::BranchConflict`]).
    ///
    /// Only the ref goes at once. The deleted branch's commits can still be
    /// read by hash, and recovered by re-creating a branch there, until a `gc`
    /// deletes them: acetone's does once its grace period (14 days by default)
    /// has passed since a run first found them unreachable (ADR-0095).
    ///
    /// Whether anything else reaches those commits is not asked:
    /// [`Self::delete_merged_branch`] does.
    pub fn delete_branch(&self, name: &str) -> Result<Hash, GraphError> {
        self.delete_branch_if(name, |_, _| Ok(()))
    }

    /// [`Self::delete_branch`], refusing a branch with a commit that no other
    /// branch or tag of the graph reaches ([`GraphError::BranchNotMerged`]).
    ///
    /// A branch that points at no commit in the store has none to lose, so it
    /// goes. Another branch or tag whose history cannot be read all the way
    /// counts for the part that can. One that is deleted at the same moment
    /// may still have counted.
    pub fn delete_merged_branch(&self, name: &str) -> Result<Hash, GraphError> {
        self.delete_branch_if(name, |full, tip| {
            if self.is_lost_without(full, tip)? {
                return Err(GraphError::BranchNotMerged {
                    name: name.to_owned(),
                    tip: *tip,
                });
            }
            Ok(())
        })
    }

    /// Whether `tip` is a commit that no branch or tag but `branch` reaches.
    fn is_lost_without(&self, branch: &str, tip: &Hash) -> Result<bool, GraphError> {
        if matches!(
            self.store.read_commit(tip),
            Ok(None) | Err(StoreError::WrongObjectKind { .. })
        ) {
            return Ok(false);
        }
        let mut refs = self.store.list_refs(self.namespace.branch_prefix())?;
        refs.extend(self.store.list_refs(self.namespace.tag_prefix())?);
        let mut pending: Vec<Hash> = refs
            .into_iter()
            .filter(|(name, _)| name != branch)
            .filter_map(|(_, target)| self.store.peel_tag(&target).ok())
            .collect();
        let mut seen = HashSet::new();
        while let Some(id) = pending.pop() {
            if id == *tip {
                return Ok(false);
            }
            // A tag may name a blob, and a damaged history stops somewhere.
            if seen.insert(id)
                && let Ok(Some(commit)) = self.store.read_commit(&id)
            {
                pending.extend(commit.parents);
            }
        }
        Ok(true)
    }

    /// Delete branch `name` if `check`, given its full name and its tip,
    /// agrees.
    fn delete_branch_if(
        &self,
        name: &str,
        check: impl FnOnce(&str, &Hash) -> Result<(), GraphError>,
    ) -> Result<Hash, GraphError> {
        let full = self.namespace.branch_ref(name);
        if self.current_branch()?.as_deref() == Some(full.as_str()) {
            return Err(GraphError::BranchCheckedOut {
                name: name.to_owned(),
            });
        }
        let target = self
            .store
            .read_ref(&full)?
            .ok_or_else(|| GraphError::NoSuchBranch {
                name: name.to_owned(),
            })?;
        self.check_branch_not_held(&full)?;
        check(&full, &target)?;
        match self.store.delete_ref_at(&full, &target) {
            Ok(()) => Ok(target),
            Err(StoreError::CasFailed { .. }) => Err(GraphError::BranchConflict {
                name: name.to_owned(),
            }),
            Err(e) => Err(e.into()),
        }
    }

    /// All tags, as `(short name, ref target)` pairs in name order — the
    /// mirror of [`Self::branches`]. The target is the ref's **raw** value:
    /// for an annotated tag (what [`Self::create_tag`] writes) that is the
    /// tag *object*, not the commit underneath — peel with
    /// [`GitStore::peel_tag`] or resolve the short name via
    /// [`Self::resolve_commit`] when the commit is wanted.
    pub fn tags(&self) -> Result<Vec<(String, Hash)>, GraphError> {
        Ok(self
            .store
            .list_refs(self.namespace.tag_prefix())?
            .into_iter()
            .map(|(name, hash)| {
                let short = self.namespace.tag_name(&name).unwrap_or(&name).to_owned();
                (short, hash)
            })
            .collect())
    }

    /// Create an **annotated** tag `name` on the commit `refspec` resolves
    /// to (default: the current head commit), returning that commit. The
    /// message defaults to the tag name. Thin by design (ADR-0059): the tag
    /// is written at this graph's namespaced path
    /// ([`GraphRefNamespace::tag_ref`]) so that short-name `--at`
    /// resolution, `gc` ownership and `migrate` rewriting all manage it —
    /// signing, verification and the rest of git's tag porcelain remain
    /// git's job, at that same path. The tagger identity is the neutral
    /// placeholder commits use; [`Self::create_tag_with_tagger`] takes a
    /// caller-supplied one.
    pub fn create_tag(
        &self,
        name: &str,
        refspec: Option<&str>,
        message: Option<&str>,
    ) -> Result<Hash, GraphError> {
        self.create_tag_with_tagger(name, refspec, message, None)
    }

    /// [`Self::create_tag`] with an explicit tagger identity (`None`: the
    /// neutral [`Signature::default`]). The library never reads an ambient
    /// identity (environment or git config); the caller supplies it
    /// (acetone-gid). An identity git cannot store faithfully is refused
    /// with [`StoreError::InvalidSignature`] before anything is written.
    /// Names are restricted as [`Self::create_branch`]'s are.
    pub fn create_tag_with_tagger(
        &self,
        name: &str,
        refspec: Option<&str>,
        message: Option<&str>,
        tagger: Option<Signature>,
    ) -> Result<Hash, GraphError> {
        let tagger = tagger.unwrap_or_default();
        tagger.validate()?;
        let full = self.namespace.tag_ref(name);
        // Read the ref first: this validates the tag name *before* any
        // object is written (a bad name fails here, leaving no debris) and
        // fast-fails the common duplicate case. The compare-and-swap on the
        // write below remains the authoritative guard.
        if self.store.read_ref(&full)?.is_some() {
            return Err(GraphError::TagExists {
                name: name.to_owned(),
            });
        }
        let taken = self.tags()?;
        check_new_ref_name("tag", name, taken.iter().map(|(n, _)| n.as_str()))?;
        let target = match refspec {
            Some(spec) => self.resolve_commit(spec)?,
            None => self.head_commit()?.ok_or(GraphError::NoCommits)?,
        };
        let message = message.unwrap_or(name);
        if message.trim().is_empty() {
            return Err(GraphError::EmptyTagMessage);
        }
        let tag_id = self.store.create_tag(name, &target, message, &tagger)?;
        match self.store.write_ref(&full, None, &tag_id) {
            Ok(()) => Ok(target),
            Err(StoreError::CasFailed { .. }) => Err(GraphError::TagExists {
                name: name.to_owned(),
            }),
            Err(e) => Err(e.into()),
        }
    }

    /// Delete tag `name`, returning the ref's former target (for an
    /// annotated tag, the tag object — exactly what `git tag -d` reports).
    /// Only the ref goes at once, as with [`Self::delete_branch`]: the tagged
    /// commit can still be read by hash until a `gc` deletes it. There is no
    /// checked-out guard — tags are never checked out.
    pub fn delete_tag(&self, name: &str) -> Result<Hash, GraphError> {
        let full = self.namespace.tag_ref(name);
        let target = self
            .store
            .read_ref(&full)?
            .ok_or_else(|| GraphError::NoSuchTag {
                name: name.to_owned(),
            })?;
        self.store.delete_ref(&full)?;
        Ok(target)
    }

    /// Check out branch `name`: point the checked-out ref at it and reset
    /// the workspace to its committed manifest. Refuses to discard
    /// uncommitted changes ([`GraphError::DirtyWorkspace`]) — precisely,
    /// refuses whenever the checkout would *change the workspace content*
    /// while it differs from the checked-out commit; when the workspace
    /// already holds exactly the target branch's committed manifest, nothing
    /// can be discarded and only the checked-out ref moves. Takes the
    /// single-writer lock (the workspace moves).
    ///
    /// Refuses a branch another worktree has checked out
    /// ([`GraphError::BranchHeld`]). Carries uncommitted changes along in one
    /// case only: the current branch has moved off the commit they started
    /// from, and `name` is at that commit (ADR-0089).
    ///
    /// # Ordering contract and crash recovery (acetone-tqd)
    ///
    /// A checkout is two ref updates, in this fixed order: (1) the workspace
    /// ref advances to the target's committed manifest (compare-and-swap),
    /// then (2) the checked-out ref moves to the branch. The pair is not
    /// atomic; a crash between the two leaves the **recoverable** interrupted
    /// state "workspace = target's committed content, checked-out ref = old
    /// branch", which reads as dirty. Recovery is to **re-run the same
    /// checkout**: it finds the workspace already at the target's manifest
    /// and idempotently completes step (2). (Precondition: the target branch
    /// has not advanced in the crash window; if it has, the retry safely
    /// degrades to an ordinary [`GraphError::DirtyWorkspace`] refusal.)
    /// Committing from the interrupted state is refused
    /// ([`GraphError::BranchMoved`]): the workspace starts from the target's
    /// commit, not the old branch's, unless the two are the same. Checking
    /// out any *other* branch from that state still refuses with
    /// [`GraphError::DirtyWorkspace`].
    ///
    /// Workspace-first is deliberate: with the opposite order, the
    /// interrupted state would pair the *new* branch's checked-out ref with
    /// the *old* branch's workspace content, and a `commit` from it would
    /// silently write the old branch's content onto the new branch — data on
    /// the wrong history. Neither order can wedge the repository now, but
    /// only workspace-first keeps every escape hatch safe.
    pub fn checkout_branch(&self, name: &str) -> Result<(), GraphError> {
        self.checkout_branch_with(name, || Ok(()))
    }

    /// [`Self::checkout_branch`], with `between` run after the workspace has
    /// moved and before the checked-out ref does. A test stops there.
    fn checkout_branch_with(
        &self,
        name: &str,
        between: impl FnOnce() -> Result<(), GraphError>,
    ) -> Result<(), GraphError> {
        let _lock = WriteLock::acquire(self.store.git_dir())?;
        self.check_no_merge_in_progress()?;
        let full = self.namespace.branch_ref(name);
        let target = self.store.read_ref(&full)?;
        // Two worktrees on one branch overwrite each other's commits
        // (ADR-0089). Staying on the branch this worktree is already on
        // changes nothing, so that is not refused.
        let current_branch = self.current_branch()?;
        if target.is_some() && current_branch.as_deref() != Some(full.as_str()) {
            self.check_branch_not_held(&full)?;
        }
        // Fast path and crash recovery in one: when the branch exists and the
        // per-worktree workspace ref already resolves to exactly its committed
        // manifest, the workspace step is complete (either a no-op checkout
        // between branches at the same commit, or step (2) of an interrupted
        // checkout) — only the checked-out ref needs to move, and nothing can
        // be discarded.
        let expected = self.workspace_ref_value()?;
        let current = match &expected {
            Some(hash) => Some(self.store.workspace_manifest_hash(hash)?),
            None => None,
        };
        if let Some(target) = &target {
            let manifest_hash = self.commit_manifest_hash(target)?;
            if let Some(current) = current
                && same_graph(&self.store, &current, &manifest_hash)
            {
                self.delete_merge_head()?;
                self.store.set_head(self.namespace.head_ref(), &full)?;
                self.restart_workspace_at(target);
                return Ok(());
            }
        }
        // The checkout would change workspace content: the dirty guard
        // applies, and — preserving the established precedence — it is
        // checked before a missing branch is reported.
        if self.is_dirty()? {
            // The way out for changes stranded by a branch that moved: they
            // cannot be committed there, but on a branch at the commit they
            // started from they are exactly what they were. So take them.
            if let Some(target) = target
                && self.workspace_is_stranded_from(&target)?
            {
                self.store.set_head(self.namespace.head_ref(), &full)?;
                return Ok(());
            }
            return Err(GraphError::DirtyWorkspace);
        }
        let target = target.ok_or_else(|| GraphError::NoSuchBranch {
            name: name.to_owned(),
        })?;
        let manifest_hash = self.commit_manifest_hash(&target)?;
        let start = WorkspaceStart::Commit(target);
        // Reset the workspace to the branch's manifest. CAS the per-worktree
        // ref against its own current value (None when this is the first
        // write after an ADR-0014 migration or in a fresh worktree reading a
        // virtual workspace — the CAS then creates it).
        //
        // What a completed merge left behind must not pass for a merge into
        // the other branch.
        self.delete_merge_head()?;
        let tree = self.workspace_tree_for(&manifest_hash, Some(&start))?;
        self.cas_workspace(expected.as_ref(), &tree)?;
        between()?;
        self.store.set_head(self.namespace.head_ref(), &full)?;
        Ok(())
    }

    /// The commit the workspace is at, when that is not the checked-out one:
    /// it holds exactly that commit's graph and no change of its own.
    ///
    /// This is what an interrupted [`Self::checkout_branch`] or
    /// [`Self::merge`] leaves, and running it again finishes it. A branch
    /// moved by something other than acetone looks the same. Either way
    /// [`Self::is_dirty`] says there are changes and `commit` refuses them
    /// ([`GraphError::BranchMoved`]), and since there are none
    /// [`Self::discard_workspace`] loses nothing. `None` whenever a merge head
    /// is recorded, or the workspace holds a conflicts map: the state is then a
    /// merge's.
    pub fn workspace_commit(&self) -> Result<Option<Hash>, GraphError> {
        if self.merge_head()?.is_some() || self.workspace_manifest()?.conflicts.is_some() {
            return Ok(None);
        }
        let (manifest_hash, start) = self.workspace_state()?;
        let Some(WorkspaceStart::Commit(commit)) = start else {
            return Ok(None);
        };
        if self.store.head_commit_id(self.namespace.head_ref())? == Some(commit) {
            return Ok(None);
        }
        // The record does not keep the commit alive, so it may be gone.
        Ok(match self.store.commit_manifest_id(&commit) {
            Ok(Some(held)) if same_graph(&self.store, &held, &manifest_hash) => Some(commit),
            _ => None,
        })
    }

    /// Whether the workspace holds changes to `commit` that the current branch
    /// can no longer take, because it has moved off that commit. Never true
    /// during a merge, which belongs to its branch.
    fn workspace_is_stranded_from(&self, commit: &Hash) -> Result<bool, GraphError> {
        if self.merge_head()?.is_some() || self.workspace_manifest()?.conflicts.is_some() {
            return Ok(false);
        }
        let (_, start) = self.workspace_state()?;
        let tip = self.head_commit()?;
        Ok(start == Some(WorkspaceStart::Commit(*commit)) && tip != Some(*commit))
    }

    /// Refuse to start what a merge in progress would be lost to or mixed
    /// with. Its workspace need not differ from the checked-out commit's: every
    /// conflict may have been settled for `ours`. Only the `MERGE_HEAD` that an
    /// interrupted `commit` left of the merge it completed refuses nothing.
    pub(crate) fn check_no_merge_in_progress(&self) -> Result<(), GraphError> {
        if self.workspace_manifest()?.conflicts.is_some() {
            return Err(GraphError::MergeInProgress);
        }
        match self.merge_head()? {
            Some(theirs) if !self.is_merge_committed(&theirs)? => Err(GraphError::MergeInProgress),
            _ => Ok(()),
        }
    }

    /// Whether the checked-out commit is the one that completes the workspace's
    /// merge of `theirs`: it has the workspace's graph, and as parents the
    /// commit the workspace records it started from and `theirs`.
    ///
    /// That `theirs` is in the history is not enough. The worktrees of a
    /// co-tenant graph share one `HEAD`, so another may have checked out a
    /// branch that has it while the merge is unfinished here.
    fn is_merge_committed(&self, theirs: &Hash) -> Result<bool, GraphError> {
        let (Some(head), Some(workspace)) = (self.head_commit()?, self.workspace_ref_target()?)
        else {
            return Ok(false);
        };
        let Some(WorkspaceStart::Commit(ours)) = self.store.workspace_start(&workspace)? else {
            return Ok(false);
        };
        let Some(commit) = self.store.read_commit(&head)? else {
            return Ok(false);
        };
        Ok(commit.parents == [ours, *theirs]
            && same_graph(
                &self.store,
                &self.commit_manifest_hash(&head)?,
                &self.store.workspace_manifest_hash(&workspace)?,
            ))
    }

    /// Refuse an operation that rewrites the graph and commits, unless a commit
    /// would hold that rewrite alone: on a branch, with no merge in progress
    /// and no uncommitted changes. Call it under the write lock, before staging
    /// anything.
    fn check_ready_to_rewrite(&self) -> Result<(), GraphError> {
        if self.current_branch()?.is_none() {
            return Err(GraphError::NoCurrentBranch);
        }
        if self.merge_head()?.is_some() || self.workspace_manifest()?.conflicts.is_some() {
            return Err(GraphError::MergeInProgress);
        }
        if self.is_dirty()? {
            return Err(GraphError::DirtyWorkspace);
        }
        Ok(())
    }

    /// Rekey a node: change its identity from `old` to `new`. A key change
    /// is modelled as delete-plus-create (Invariant #3, spec §5.9): in one
    /// transaction the old node and its incident edges are removed and
    /// recreated under the new key with the same records, less any key
    /// property the node's record repeats (ADR-0094), then committed — a
    /// single commit whose diff shows the transition.
    ///
    /// Refuses, before writing anything: the same key
    /// ([`GraphError::RekeySameKey`]); another label
    /// ([`GraphError::RekeyAcrossLabels`]), since that changes what the node
    /// is, not only its name; a merge in progress or uncommitted changes, which
    /// the commit would take in; a key of another length than the label's
    /// ([`GraphError::KeyLengthMismatch`]); an absent `old`; and a taken `new`.
    pub fn rekey(&self, old: &NodeKey, new: &NodeKey, message: &str) -> Result<Hash, GraphError> {
        if old == new {
            return Err(GraphError::RekeySameKey {
                label: new.label().to_string(),
                key: render_node_key(new),
            });
        }
        // Collapsing one entity into another across labels is `identify`
        // (ADR-0071), which can share `move_node` but not this rule.
        if old.label() != new.label() {
            return Err(GraphError::RekeyAcrossLabels {
                old: old.label().to_string(),
                new: new.label().to_string(),
            });
        }
        let mut txn = self.begin_write()?;
        self.check_ready_to_rewrite()?;
        // Read the workspace this transaction locked.
        let snapshot = self.workspace_snapshot()?;
        let declared = snapshot
            .schema_entries()?
            .into_iter()
            .find_map(|entry| match entry {
                SchemaEntry::Label { name, def } if name == old.label() => Some(def),
                _ => None,
            });
        if let Some(names) = declared.as_ref().map(LabelDef::key) {
            for key in [old, new] {
                if key.key().len() != names.len() {
                    return Err(GraphError::KeyLengthMismatch {
                        label: old.label().to_string(),
                        key: names.to_vec(),
                        got: key.key().len(),
                    });
                }
            }
        }
        let mut new = new.clone();
        if let Some(def) = &declared {
            new = crate::floats::new_node_key(&new, def)?;
            if new == *old {
                return Err(GraphError::RekeySameKey {
                    label: new.label().to_string(),
                    key: render_node_key(&new),
                });
            }
            // The equal integer is the same key, unless it is the one leaving.
            let taken = snapshot.stored_node_keys(&new, def)?;
            if let Some(taken) = taken.iter().find(|key| *key != old && **key != new) {
                return Err(GraphError::RekeyConflict {
                    label: taken.label().to_string(),
                    key: render_node_key(taken),
                });
            }
        }
        let names = declared.as_ref().map_or(&[][..], LabelDef::key);
        move_node(&mut txn, &snapshot, names, old, &new)?;
        txn.commit(message, &[], None)
    }

    /// Rename a relationship type `old` to `new`, healing the one-way growth
    /// that autodeclare (ADR-0060) otherwise bakes in — near-duplicate
    /// predicates (`influenced by` / `was influenced by`) collapse into one
    /// (ADR-0072 decision 2, acetone-lwv2). The relationship type is part of
    /// every edge key `(src, type, dst, disc)`, so this rewrites every edge
    /// of `old` in **both** the forward and reverse maps (delete-old /
    /// put-new, like [`rekey`](Self::rekey)) and moves the `rtype` schema
    /// entry, in one commit.
    ///
    /// When `new` already exists (a **merge**), two conflicts can arise and
    /// are surfaced as [`GraphError::RelTypeRenameConflict`] rather than
    /// silently resolved:
    /// - **Edge-key collision** — an `old` edge and an existing `new` edge
    ///   share `(src, dst, disc)`, so they would collapse onto one key.
    ///   Refused unless `policy` is [`RenamePolicy::Merge`], which unions
    ///   their property records (and still refuses a shared property whose
    ///   values disagree).
    /// - **Declaration mismatch** — the two types declare different
    ///   discriminator properties (the discriminator is part of the key, so
    ///   two regimes cannot be reconciled) or conflicting property types.
    ///
    /// Refuses a merge in progress or uncommitted changes, before writing
    /// anything: the commit would take them in.
    ///
    /// Workspace-level: it rewrites the current workspace and commits, so
    /// queries at *past* versions still see `old`. A history-rewriting
    /// variant (a `FormatTransform`) is future work.
    pub fn rename_rel_type(
        &self,
        old: &str,
        new: &str,
        policy: RenamePolicy,
        message: &str,
    ) -> Result<Hash, GraphError> {
        if old == new {
            return Err(GraphError::RelTypeRenameConflict {
                reason: format!("the source and target type are both {old:?}"),
            });
        }
        let mut txn = self.begin_write()?;
        self.check_ready_to_rewrite()?;
        let snapshot = self.workspace_snapshot()?;

        // Partition edges: those to rename (type == old), and the encoded
        // keys of existing `new` edges, so a rename onto an occupied key is
        // detected. `NodeKey`/`Value` are not `Ord`, so the collision index
        // is keyed on the memcomparable forward-key bytes (which already
        // encode `(src, type, dst, disc)`).
        let all_edges = snapshot.edges()?;
        let mut existing_new: BTreeMap<Vec<u8>, EdgeRecord> = BTreeMap::new();
        for (edge, record) in &all_edges {
            if edge.rtype() == new {
                existing_new.insert(edge.encode_fwd()?, record.clone());
            }
        }
        let to_rename: Vec<&(EdgeKey, EdgeRecord)> =
            all_edges.iter().filter(|(e, _)| e.rtype() == old).collect();

        // The source type must exist as a declaration or as edges — renaming
        // nothing is a mistake worth reporting, not a silent no-op.
        let has_old_decl = snapshot
            .schema_entries()?
            .iter()
            .any(|e| matches!(e, SchemaEntry::RelType { name, .. } if name == old));
        if to_rename.is_empty() && !has_old_decl {
            return Err(GraphError::NoSuchRelType {
                name: old.to_owned(),
            });
        }

        // The renamed key of an `old` edge: same endpoints and discriminator,
        // type `new`. Its forward-key bytes are the collision-index probe.
        let renamed_key = |edge: &EdgeKey| -> Result<EdgeKey, GraphError> {
            Ok(EdgeKey::new(
                edge.src().clone(),
                new,
                edge.dst().clone(),
                edge.disc().clone(),
            )?)
        };

        // Detect edge-key collisions up front, so a refusal names them all
        // before any mutation is staged.
        let mut collisions: Vec<(EdgeKey, EdgeRecord)> = Vec::new();
        for (edge, record) in &to_rename {
            if existing_new.contains_key(&renamed_key(edge)?.encode_fwd()?) {
                collisions.push(((*edge).clone(), record.clone()));
            }
        }
        if !collisions.is_empty() && policy != RenamePolicy::Merge {
            let n = collisions.len();
            let sample: Vec<String> = collisions
                .iter()
                .take(RENAME_COLLISION_SAMPLE)
                .map(|(e, _)| {
                    format!(
                        "{}-[{new}]->{}",
                        render_node_key(e.src()),
                        render_node_key(e.dst())
                    )
                })
                .collect();
            return Err(GraphError::RelTypeRenameConflict {
                reason: format!(
                    "renaming {old:?} to {new:?} would collapse {n} edge(s) onto existing \
                     {new:?} edges ({}{}); pass --merge to union their records",
                    sample.join(", "),
                    if n > sample.len() { ", …" } else { "" },
                ),
            });
        }

        // Reconcile the schema entries before touching edges, so a
        // declaration mismatch refuses cheaply.
        let merged_entry = reconcile_rel_type_entries(
            &snapshot,
            old,
            new,
            !to_rename.is_empty(),
            !existing_new.is_empty(),
        )?;

        // Rewrite every `old` edge to `new`. On a collision under
        // `--merge`, union the two records (refusing a disagreeing shared
        // property) and write the merged record onto the shared key.
        for (edge, record) in &to_rename {
            let renamed = renamed_key(edge)?;
            txn.delete_edge(edge)?;
            let record = match existing_new.get(&renamed.encode_fwd()?) {
                Some(existing) => merge_edge_records(old, new, edge, record, existing)?,
                None => (*record).clone(),
            };
            txn.put_moved_edge(&renamed, &record)?;
        }

        // Move/merge the schema entry: delete the old rtype entry, and put
        // the (possibly reconciled) entry under the new name.
        txn.delete_schema_entry(&SchemaEntry::rel_type_key(old));
        if let Some(entry) = merged_entry {
            txn.put_stored_schema(&entry);
        }
        txn.commit(message, &[], None)
    }

    /// A read-only view pinned to `refspec` — a branch short name, a full
    /// ref name, or a commit hash in hex.
    pub fn snapshot(&self, refspec: &str) -> Result<Snapshot<'_>, GraphError> {
        let commit = self.resolve_commit(refspec)?;
        let manifest_hash = self.commit_manifest_hash(&commit)?;
        Ok(Snapshot {
            store: &self.store,
            manifest: read_manifest_chunk(&self.store, &manifest_hash)?,
            merge_head_ref: self.namespace.merge_head_ref().to_owned(),
            legacy_merge_head_ref: self.namespace.legacy_merge_head_ref().map(str::to_owned),
        })
    }

    /// The graph-level difference from version `from` to version `to`
    /// (branch short names, full ref names or commit hashes) — the change
    /// stream behind `acetone diff` and `CALL acetone.diff()` (spec §7,
    /// acetone-14c.1). See [`crate::diff`].
    pub fn diff(&self, from: &str, to: &str) -> Result<GraphDiff, GraphError> {
        self.snapshot(from)?.diff(&self.snapshot(to)?)
    }

    /// Merge the version named by `theirs` into the current branch (spec §7,
    /// shaping Decision 4; acetone-14c.2).
    ///
    /// Preconditions, checked in this order: the checked-out ref is a branch
    /// ([`GraphError::NoCurrentBranch`]) — merging advances that branch, so a
    /// detached HEAD is unmergeable whatever the workspace state (acetone-060)
    /// — and the workspace has no uncommitted changes
    /// ([`GraphError::DirtyWorkspace`]).
    ///
    /// The four outcomes ([`MergeOutcome`]): **AlreadyUpToDate** when
    /// `theirs` is already an ancestor of our head; **FastForward** when our
    /// head is an ancestor of `theirs` (the branch simply advances, no merge
    /// commit); **Merged** when a genuine three-way merge over the merge base
    /// resolves cleanly (a two-parent merge commit `[ours, theirs]` is
    /// written and the branch advanced); **Conflicts** when it does not. Both
    /// conflict kinds enter merge-in-progress (ADR-0041): the conflicts are
    /// persisted and `MERGE_HEAD` names `theirs`. **Cell** conflicts are
    /// settled with `resolve` then `commit` (acetone-14c.4a); **graph-level**
    /// violations are repaired by ordinary writes, re-derived live by
    /// [`Repository::conflicts`] (ADR-0058) and gated by completion
    /// re-validation at `commit`.
    ///
    /// A merge that was interrupted after it moved the workspace and before it
    /// moved the branch is finished by merging the same version again.
    ///
    /// The merge is a pure function of the three commit manifests (Invariant
    /// #4): `merge_manifests` depends only on their contents, and `edges_rev`
    /// is rebuilt from the merged forward map (Invariant #5). The merge
    /// commit's own hash is *not* reproducible (its author/committer
    /// timestamp is wall-clock), but its tree — the merged manifest — is.
    ///
    /// A map-clean merge is **graph-validated** before it becomes a `Merged`
    /// commit (acetone-14c.3): independently merging each map can still break
    /// referential integrity or a schema constraint — e.g. `ours` adds an
    /// edge to a node that `theirs` deletes, or both sides add nodes that
    /// collide on a UNIQUE property, with no key-level conflict in either map.
    /// Such a breach demotes the merge to `Conflicts` carrying
    /// [`crate::merge::GraphViolation`]s (data, not an error), so a `Merged`
    /// result is both map-clean and graph-valid.
    pub fn merge(&self, theirs: &str, message: &str) -> Result<MergeOutcome, GraphError> {
        self.merge_with_author(theirs, message, None)
    }

    /// [`Self::merge`] with an explicit author for the clean-merge commit
    /// (`None`: the neutral [`Signature::default`]); the committer stays
    /// acetone's own. Only a [`MergeOutcome::Merged`] writes a commit — a
    /// fast-forward writes none, and a conflicted merge is completed by
    /// [`Transaction::commit`], which takes its own author. The library never
    /// reads an ambient identity (acetone-gid); an identity git cannot store
    /// faithfully is refused with [`StoreError::InvalidSignature`] before the
    /// merge starts, and so is a message a commit cannot carry (empty, or
    /// setting an `Acetone-…` trailer).
    pub fn merge_with_author(
        &self,
        theirs: &str,
        message: &str,
        author: Option<Signature>,
    ) -> Result<MergeOutcome, GraphError> {
        self.merge_with(theirs, message, author, || Ok(()))
    }

    /// [`Self::merge_with_author`], with `between` run after the workspace has
    /// moved and before the branch does. A test stops there.
    fn merge_with(
        &self,
        theirs: &str,
        message: &str,
        author: Option<Signature>,
        between: impl FnOnce() -> Result<(), GraphError>,
    ) -> Result<MergeOutcome, GraphError> {
        let author = author.unwrap_or_default();
        author.validate()?;
        acetone_store::validate_message(message, &[])?;
        let _lock = WriteLock::acquire(self.store.git_dir())?;
        // On-a-branch first: merge advances the current branch, so a detached
        // HEAD is unmergeable regardless of workspace state. Reporting
        // NoCurrentBranch before DirtyWorkspace gives the accurate cause when a
        // detached workspace also differs from its checked-out commit
        // (acetone-060).
        let branch = self.current_branch()?.ok_or(GraphError::NoCurrentBranch)?;
        self.check_no_merge_in_progress()?;
        if self.is_dirty()? && !self.is_merge_interrupted(theirs)? {
            return Err(GraphError::DirtyWorkspace);
        }
        let theirs = self.resolve_commit(theirs)?;

        // An unborn branch has no head to merge against; adopt `theirs`
        // wholesale (a degenerate fast-forward that creates the branch ref).
        let Some(ours) = self.head_commit()? else {
            return self
                .fast_forward(&branch, None, &theirs, between)
                .map(MergeOutcome::FastForward);
        };

        // `theirs` already in our history (including equal): nothing to do.
        if ours == theirs || self.is_ancestor(&theirs, &ours)? {
            return Ok(MergeOutcome::AlreadyUpToDate);
        }
        // Our head is an ancestor of `theirs`: fast-forward, no merge commit.
        if self.is_ancestor(&ours, &theirs)? {
            return self
                .fast_forward(&branch, Some(&ours), &theirs, between)
                .map(MergeOutcome::FastForward);
        }

        // Genuine divergence: three-way merge over the merge base,
        // or over several merged, where the two have merged each other.
        let history = History::of(self);
        let ancestors = history.merge_bases(&[ours], &theirs)?;
        let Some(first) = ancestors.first() else {
            return Err(GraphError::NoMergeBase {
                ours: ours.to_hex(),
                theirs: theirs.to_hex(),
            });
        };
        let valid = self.manifest_at_commit(first)?;
        let base = history.merge_base_of(&self.store, &ancestors)?;
        let ours_manifest = self.manifest_at_commit(&ours)?;
        let theirs_manifest = self.manifest_at_commit(&theirs)?;
        let start = WorkspaceStart::Commit(ours);

        match merge_over(&self.store, &base, &valid, &ours_manifest, &theirs_manifest)? {
            // A conflicted merge enters merge-in-progress state: the workspace
            // becomes the partial merge with a populated `conflicts` map, and
            // MERGE_HEAD names `theirs` for the later completion (spec §6,
            // acetone-14c.4). No commit is written.
            ManifestMerge::Conflicts {
                mut merged,
                conflicts,
            } => {
                // Both cell and graph-level conflicts now enter merge-in-progress
                // (acetone-mws). Cell conflicts resolve by picking a side
                // (`resolve --all-ours|--all-theirs`) or by writing the key;
                // graph violations (dangling edge / constraint) resolve by
                // ordinary writes that repair the graph, and the completion
                // commit re-validates before it lands. Either way `merge --abort`
                // is the escape hatch. The merged manifest for a graph-violation
                // merge is map-complete (the maps merged; validation flagged the
                // resulting graph), so the workspace shows that graph and the
                // conflicts map lists the violations to fix.
                let map = crate::conflicts::build_conflicts_map(
                    &self.store,
                    merged.chunk_params,
                    &conflicts,
                )?;
                merged.conflicts = Some(MapRoot::from_root(&map));
                let manifest_hash = self.store.put(&merged.encode())?;
                let tree = self.workspace_tree_for(&manifest_hash, Some(&start))?;
                let expected = self.workspace_ref_value()?;
                self.cas_workspace(expected.as_ref(), &tree)?;
                // Record the other side for `commit` to complete the merge.
                let merge_head = self.namespace.merge_head_ref();
                self.store
                    .write_ref(merge_head, None, &theirs)
                    .or_else(|e| match e {
                        // A stale MERGE_HEAD from an abandoned merge: overwrite.
                        StoreError::CasFailed { .. } => {
                            self.store.delete_ref(merge_head)?;
                            self.store.write_ref(merge_head, None, &theirs)
                        }
                        other => Err(other),
                    })?;
                Ok(MergeOutcome::Conflicts(conflicts))
            }
            ManifestMerge::Clean(manifest) => {
                // Write the two-parent merge commit, then fast-forward to it.
                // The workspace starts from the merge commit itself, not from
                // `ours`: a crash before the branch moves then leaves a
                // workspace `commit` refuses, where one that started from
                // `ours` would be committed with one parent (ADR-0103).
                let commit =
                    self.write_merge_commit(&manifest, &[ours, theirs], message, author)?;
                self.fast_forward(&branch, Some(&ours), &commit, between)?;
                Ok(MergeOutcome::Merged(commit))
            }
        }
    }

    /// Whether the workspace is where an interrupted merge of `theirs` left
    /// it, so that the merge can run again: at `theirs` itself, which a
    /// fast-forward was taking, or at a clean merge's commit. Neither is
    /// uncommitted work.
    fn is_merge_interrupted(&self, theirs: &str) -> Result<bool, GraphError> {
        let Some(at) = self.workspace_commit()? else {
            return Ok(false);
        };
        let theirs = self.resolve_commit(theirs)?;
        let ours = self.store.head_commit_id(self.namespace.head_ref())?;
        if let Some(ours) = ours
            && self.is_ancestor(&theirs, &ours)?
        {
            // Nothing to merge, so nothing would bring the workspace back.
            return Ok(false);
        }
        let merged = || -> Result<bool, GraphError> {
            let commit = self.store.read_commit(&at)?;
            Ok(commit.is_some_and(|c| ours.is_some_and(|ours| c.parents == [ours, theirs])))
        };
        Ok(at == theirs || merged()?)
    }

    /// Abandon a merge in progress: discard the partial merge and its
    /// `conflicts` map, resetting the workspace to `ours` (the branch tip) and
    /// clearing `MERGE_HEAD` (`acetone merge --abort`, spec §6, acetone-mws).
    /// The escape hatch when you do not want to resolve the conflicts — and the
    /// only way to back out of a graph-violation merge. Errors if no merge is in
    /// progress.
    pub fn abort_merge(&self) -> Result<(), GraphError> {
        let _lock = WriteLock::acquire(self.store.git_dir())?;
        // A merge is abortable while MERGE_HEAD is set. Also accept a workspace
        // that still carries a `conflicts` map with no MERGE_HEAD: that is a
        // *half-aborted* state a prior abort could leave if its `delete_ref`
        // succeeded but a step failed — accepting either half means re-running
        // `merge --abort` always finishes the abort (idempotent recovery),
        // whichever step failed.
        let has_merge_head = self.merge_head()?.is_some();
        let has_conflicts = self.workspace_manifest()?.conflicts.is_some();
        if !has_merge_head && !has_conflicts {
            return Err(GraphError::MergeState("no merge in progress to abort"));
        }
        let ours = self.merge_branch_tip()?;
        // Three steps, ordered so that a crash between any two leaves either
        // the merge still in progress (as if the abort had not started) or a
        // half-aborted state that `commit` refuses and a re-run abort
        // finishes — never one where the next commit records a merge whose
        // content is not the merge's (acetone-d5is.11).
        //
        // 1. A fully resolved merge has no conflicts map, so once MERGE_HEAD
        //    is gone it would read as ordinary uncommitted work. Mark it with
        //    an empty conflicts map first. A crash here leaves a merge in
        //    progress whose completion is the pre-abort one.
        if has_merge_head && !has_conflicts {
            self.mark_workspace_merge_in_progress()?;
        }
        // 2. Clear MERGE_HEAD. A crash here leaves the merge's workspace with
        //    its conflicts map and no MERGE_HEAD: `commit` refuses it
        //    (MergeInProgress), and abort accepts it and finishes.
        self.delete_merge_head()?;
        // 3. Reset the workspace to the branch tip's manifest (its
        //    `conflicts` is `None`, so the partial merge and its conflicts
        //    map are dropped). This is the "merge over" signal.
        let manifest_hash = self.commit_manifest_hash(&ours)?;
        let start = WorkspaceStart::Commit(ours);
        let tree = self.workspace_tree_for(&manifest_hash, Some(&start))?;
        let expected = self.workspace_ref_value()?;
        self.cas_workspace(expected.as_ref(), &tree)
    }

    /// Give the workspace an empty `conflicts` map, keeping its content: the
    /// mark that makes a resolved merge still read as a merge in progress
    /// without `MERGE_HEAD` (`abort_merge`'s first step). Caller holds the
    /// [`WriteLock`].
    fn mark_workspace_merge_in_progress(&self) -> Result<(), GraphError> {
        let (_, start) = self.workspace_state()?;
        let mut marked = self.workspace_manifest()?;
        let empty = acetone_prolly::empty(&self.store, marked.chunk_params)?;
        marked.conflicts = Some(MapRoot::from_root(&empty));
        let manifest_hash = self.store.put(&marked.encode())?;
        let tree = self.workspace_tree_for(&manifest_hash, start.as_ref())?;
        let expected = self.workspace_ref_value()?;
        self.cas_workspace(expected.as_ref(), &tree)
    }

    /// Reset the workspace to its committed state, discarding staged but
    /// uncommitted changes: the checked-out commit's manifest, or the
    /// init blank for an unborn branch. An `abort_merge`-style reset for
    /// callers that must clean up after a partial batched operation
    /// (streaming import, ADR-0062). Unlike `abort_merge` it leaves
    /// `MERGE_HEAD` untouched — a caller mid-merge should abort the merge
    /// instead. The user-facing verb is [`Repository::discard_workspace`],
    /// which refuses mid-merge.
    pub fn reset_workspace_to_head(&self) -> Result<(), GraphError> {
        let _lock = WriteLock::acquire(self.store.git_dir())?;
        self.reset_workspace_to_head_locked()
    }

    /// Discard every staged but uncommitted change, resetting the workspace
    /// to the checked-out commit's committed state (`acetone discard` and the
    /// daemon's `discard` verb, acetone-omk). Returns whether anything was
    /// discarded (`false` when the workspace was already clean).
    ///
    /// Refuses with [`GraphError::DiscardDuringMerge`] while a merge is in
    /// progress (`MERGE_HEAD` set, or a `conflicts` map in the workspace):
    /// `merge --abort` is that state's way out. The merge check and the
    /// reset run under **one** [`WriteLock`], so a merge cannot start between
    /// the check and the reset. The workspace is a single shared ref, so a
    /// discard throws away every writer's staged changes, not only the
    /// caller's. Derived maps come back with the committed manifest, so they
    /// equal the commit's exactly (Invariant 5).
    pub fn discard_workspace(&self) -> Result<bool, GraphError> {
        let _lock = WriteLock::acquire(self.store.git_dir())?;
        if self.merge_head()?.is_some() || self.workspace_manifest()?.conflicts.is_some() {
            return Err(GraphError::DiscardDuringMerge);
        }
        if !self.is_dirty()? {
            return Ok(false);
        }
        self.reset_workspace_to_head_locked()?;
        Ok(true)
    }

    /// [`Repository::reset_workspace_to_head`]'s body, for callers already
    /// holding the [`WriteLock`]. The checked-out commit is resolved as
    /// [`Repository::is_dirty`] resolves it, so a detached worktree resets
    /// to its checked-out commit rather than to the empty graph.
    fn reset_workspace_to_head_locked(&self) -> Result<(), GraphError> {
        let head = self.head_commit()?;
        let start = head.map_or(WorkspaceStart::Unborn, WorkspaceStart::Commit);
        let manifest_hash = match head {
            Some(head) => self.commit_manifest_hash(&head)?,
            None => {
                // Unborn branch: back to the init blank, preserving the
                // workspace's chunk parameters.
                let params = self.workspace_manifest()?.chunk_params;
                let empty = acetone_prolly::empty(&self.store, params)?;
                let blank = Manifest {
                    chunk_params: params,
                    schema: MapRoot::from_root(&empty),
                    nodes: MapRoot::from_root(&empty),
                    edges_fwd: MapRoot::from_root(&empty),
                    edges_rev: MapRoot::from_root(&empty),
                    indexes: Default::default(),
                    conflicts: None,
                    mistyped_labels: BTreeSet::new(),
                    secondary_labels: LabelMap::Empty,
                };
                self.store.put(&blank.encode())?
            }
        };
        let tree = self.workspace_tree_for(&manifest_hash, Some(&start))?;
        let expected = self.workspace_ref_value()?;
        self.cas_workspace(expected.as_ref(), &tree)
    }

    /// Blame a node: the commits that changed its record, newest first (spec
    /// §5.2, `CALL acetone.blame`; acetone-14c.6). Walks the first-parent
    /// chain from HEAD and probes the node map at `key` in each commit; a
    /// commit is attributed the change when its record differs from the next
    /// (older) commit's — an introduction (older absent), a property change,
    /// or a deletion. The probe is `O(log n)` per commit.
    ///
    /// First-parent semantics: a change merged in through a two-parent merge
    /// commit is attributed to that merge commit (its record differs from its
    /// first parent's), the same convention `git blame --first-parent` uses.
    ///
    /// The key's arity is checked against the label's declared key tuple in
    /// the workspace schema — a mismatch is a typed
    /// [`GraphError::KeyArityMismatch`] (acetone-596). A label *not* declared
    /// in the current schema is probed schema-free and returns an **empty
    /// result** rather than erroring (raw-plumbing graphs, and labels dropped
    /// from the schema whose history is still blameable).
    pub fn blame(&self, key: &NodeKey) -> Result<Vec<Hash>, GraphError> {
        // Guard the key arity against the label's declared key tuple
        // (acetone-596): probing a composite-key label with a single value
        // would otherwise silently find nothing — a wrong answer, not an empty history. An
        // *undeclared* label stays schema-free: raw-plumbing graphs and
        // labels dropped from the current schema still blame by probing.
        let declared = self
            .workspace_snapshot()?
            .schema_entries()?
            .into_iter()
            .find_map(|entry| match entry {
                SchemaEntry::Label { name, def } if name == key.label() => Some(def),
                _ => None,
            });
        if let Some(def) = declared
            && def.key().len() != key.key().len()
        {
            let columns = def
                .key()
                .iter()
                .map(|name| acetone_model::display::format_label(name))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(GraphError::KeyArityMismatch {
                label: key.label().to_owned(),
                columns: format!("[{columns}]"),
                expected: def.key().len(),
                got: key.key().len(),
            });
        }

        // First-parent chain from HEAD, newest first (as `log` walks it).
        let mut chain = Vec::new();
        let mut seen = BTreeSet::new();
        let mut next = self.head_commit()?;
        while let Some(id) = next {
            if !seen.insert(id) {
                break; // defensive: valid git data has no cycles
            }
            let commit = self
                .store
                .read_commit(&id)?
                .ok_or_else(|| GraphError::NotACommit { name: id.to_hex() })?;
            chain.push(id);
            next = commit.parents.first().copied();
        }

        // Walk oldest → newest carrying the older commit's record forward, so
        // each commit is probed exactly once. A commit is credited when its
        // record differs from the older one — introduction (older absent), a
        // property change, or a deletion.
        let mut touching = Vec::new();
        let mut older = None;
        for commit in chain.iter().rev() {
            let current = self.record_at(commit, key)?;
            if current != older {
                touching.push(*commit);
            }
            older = current;
        }
        touching.reverse(); // newest first
        Ok(touching)
    }

    /// The `theirs` commit of a merge in progress (`MERGE_HEAD`), or `None`
    /// when no merge is in progress. Reads this graph's per-worktree
    /// merge-head, falling back to the pre-split shared ref a co-tenant
    /// repo mid-merge at upgrade may still hold it under (acetone-j6ui) —
    /// the per-graph ref wins once written.
    pub fn merge_head(&self) -> Result<Option<Hash>, GraphError> {
        if let Some(hash) = self.store.read_ref(self.namespace.merge_head_ref())? {
            return Ok(Some(hash));
        }
        // Same sole-graph restriction as the workspace fallback (PR #263
        // review blocker 1): the pre-split shared merge-head is a
        // single-graph artifact, unattributable once several graphs exist.
        if let Some(legacy) = self.namespace.legacy_merge_head_ref()
            && self.is_sole_graph()?
        {
            return Ok(self.store.read_ref(legacy)?);
        }
        Ok(None)
    }

    /// Clear the merge-in-progress head. Deletes this graph's per-worktree
    /// ref and, for a co-tenant graph, any pre-split shared ref a merge
    /// begun before the split left — so a delete after upgrade is complete
    /// and idempotent whichever ref holds it (acetone-j6ui).
    fn delete_merge_head(&self) -> Result<(), GraphError> {
        if self
            .store
            .read_ref(self.namespace.merge_head_ref())?
            .is_some()
        {
            self.store.delete_ref(self.namespace.merge_head_ref())?;
        }
        if let Some(legacy) = self.namespace.legacy_merge_head_ref()
            && self.store.read_ref(legacy)?.is_some()
        {
            self.store.delete_ref(legacy)?;
        }
        Ok(())
    }

    /// The conflicts of a merge in progress, or an empty vec when none remain
    /// (spec §6). Errors if no merge is in progress.
    ///
    /// **Cell** conflicts are read from the persisted `conflicts` map, in map
    /// order. While any remain, the workspace graph is partial (conflicted
    /// keys absent), so graph validation would be meaningless (ADR-0016) and
    /// only the cell conflicts are reported. Once every cell conflict is
    /// resolved, **graph-level** violations are re-derived live (ADR-0058):
    /// the same pure `validate_merged` that gates merge and completion runs
    /// over the current workspace against the merge base, so a violation the
    /// merge composed — or one a resolution introduced (acetone-jm8) — is
    /// reported as structured [`crate::merge::GraphViolation`] data, and a
    /// repair write makes it disappear. Deterministic: cell conflicts in map
    /// order, then violations in category-then-key order (Invariant #4).
    pub fn conflicts(&self) -> Result<Vec<crate::conflicts::WorkspaceConflict>, GraphError> {
        let Some(theirs) = self.merge_head()? else {
            return Err(GraphError::MergeState("no merge in progress"));
        };
        let manifest = self.workspace_manifest()?;
        if let Some(root) = manifest.conflicts {
            let entries =
                crate::conflicts::read_entries(&self.store, &root.to_root(manifest.chunk_params)?)?;
            if !entries.cells.is_empty() {
                return Ok(entries.cells);
            }
        }
        // No cell conflicts remain: the graph is complete, so re-validate it
        // against the merge base (exactly what completion will do) and report
        // any violation as a conflict. A completing merge always has a branch
        // tip and a base (the branch is frozen at `ours` for the whole merge);
        // their absence means a corrupt or injected MERGE_HEAD.
        let tip = self.merge_ours()?;
        // Defensive (acetone-mws, m2 — the same guard `commit` applies): a
        // MERGE_HEAD already in the branch tip's history is stale, a prior
        // completion whose `delete_ref` failed. There is no live merge to
        // validate against, so derive nothing rather than fabricate
        // "violations" from ordinary uncommitted work; the next commit
        // clears the stale ref. (Read-only path: the ref is left in place.)
        if self.is_ancestor(&theirs, &tip)? {
            return Ok(Vec::new());
        }
        let base = self
            .merge_base(&tip, &theirs)?
            .ok_or_else(|| GraphError::NoMergeBase {
                ours: tip.to_hex(),
                theirs: theirs.to_hex(),
            })?;
        let base_manifest = self.manifest_at_commit(&base)?;
        // The two sides, for the discriminator check (ADR-0082): which
        // declaration an edge was written under is its side's.
        let ours_manifest = self.manifest_at_commit(&tip)?;
        let theirs_manifest = self.manifest_at_commit(&theirs)?;
        let violations = crate::merge::validate_merged(
            &self.store,
            &base_manifest,
            &ours_manifest,
            &theirs_manifest,
            &manifest,
        )?;
        Ok(violations
            .into_iter()
            .map(crate::conflicts::WorkspaceConflict::Graph)
            .collect())
    }

    /// Resolve every cell conflict of a merge in progress by taking each
    /// conflicted key's value from one side — `ours` (the branch the merge
    /// began on) or `theirs` (`MERGE_HEAD`) — clearing the conflicts map (spec §6,
    /// `acetone resolve --all-ours|--all-theirs`). Returns the number
    /// resolved. `acetone commit` then completes the merge. Graph-level
    /// violations cannot be picked a side; resolve those by editing the graph
    /// (acetone-14c.4c). The resolution itself may leave the graph invalid
    /// (e.g. taking the side that deleted a node while the merge kept an edge
    /// to it, acetone-jm8): check [`Repository::conflicts`] afterwards, which
    /// re-derives any graph violation live (ADR-0058); completion will refuse
    /// while one remains.
    pub fn resolve_all(&self, side: ResolveSide) -> Result<usize, GraphError> {
        let theirs = self
            .merge_head()?
            .ok_or(GraphError::MergeState("no merge in progress"))?;
        // Refused with no branch checked out, as the commit will be.
        self.merge_branch_tip()?;
        let ours = self.merge_ours()?;
        let source = self.manifest_at_commit(&match side {
            ResolveSide::Ours => ours,
            ResolveSide::Theirs => theirs,
        })?;
        let mut txn = self.begin_write()?;
        let count = txn.resolve_conflicts_from(&source)?;
        txn.save()?;
        Ok(count)
    }

    /// The node's record at `commit` (its non-key properties and secondary
    /// labels), or `None` when the node is absent there.
    fn record_at(&self, commit: &Hash, key: &NodeKey) -> Result<Option<NodeRecord>, GraphError> {
        let manifest = self.manifest_at_commit(commit)?;
        let root = manifest.nodes.to_root(manifest.chunk_params)?;
        match acetone_prolly::get(&self.store, &root, &key.encode()?)? {
            None => Ok(None),
            Some(bytes) => Ok(Some(NodeRecord::decode(&bytes)?)),
        }
    }

    /// The commit history from `refspec` (default: the current branch),
    /// following first parents, newest first.
    pub fn log(&self, refspec: Option<&str>) -> Result<Vec<LogEntry>, GraphError> {
        let mut next = match refspec {
            Some(spec) => Some(self.resolve_commit(spec)?),
            None => self.head_commit()?,
        };
        let mut entries = Vec::new();
        let mut seen = BTreeSet::new();
        while let Some(id) = next {
            if !seen.insert(id) {
                break; // defensive: cycles cannot occur in valid git data
            }
            let commit = self
                .store
                .read_commit(&id)?
                .ok_or_else(|| GraphError::NotACommit { name: id.to_hex() })?;
            next = commit.parents.first().copied();
            entries.push(LogEntry {
                id,
                message: commit.message,
                trailers: commit.trailers,
                parents: commit.parents,
            });
        }
        Ok(entries)
    }

    /// The commit history reachable from **every** branch (`log --all`),
    /// newest first. Where [`log`](Self::log) follows the first-parent chain
    /// of a single head, this walks the whole commit graph, so branch-side
    /// commits stay visible after a merge.
    ///
    /// The order is deterministic: reverse-topological (every commit before
    /// any of its parents), with independent commits ordered by committer
    /// timestamp, newest first, and finally by hash. No graph is rendered —
    /// merge structure is carried honestly by each entry's `parents`, and
    /// the repository is plain git underneath, so `git log --graph` remains
    /// the topology drawing.
    pub fn log_all(&self) -> Result<Vec<LogEntry>, GraphError> {
        // Load every commit reachable from any branch tip.
        let mut commits: BTreeMap<Hash, Commit> = BTreeMap::new();
        let mut queue: Vec<Hash> = self.branches()?.into_iter().map(|(_, tip)| tip).collect();
        while let Some(id) = queue.pop() {
            if commits.contains_key(&id) {
                continue;
            }
            let commit = self
                .store
                .read_commit(&id)?
                .ok_or_else(|| GraphError::NotACommit { name: id.to_hex() })?;
            queue.extend(commit.parents.iter().copied());
            commits.insert(id, commit);
        }
        // Emit newest-first topologically (Kahn's algorithm over the child →
        // parent edges): a commit becomes emittable once every reachable
        // child of it has been emitted; among the emittable, the max-heap
        // picks the newest committer timestamp, hash as the final tie-break,
        // so the sequence is fully deterministic. Cycles cannot occur in
        // valid git data; on hostile data the cyclic tail simply never
        // becomes emittable and is dropped, mirroring `log`'s cycle guard.
        let mut pending_children: BTreeMap<Hash, usize> =
            commits.keys().map(|id| (*id, 0)).collect();
        for commit in commits.values() {
            for parent in &commit.parents {
                if let Some(n) = pending_children.get_mut(parent) {
                    *n += 1;
                }
            }
        }
        let mut ready: BinaryHeap<(i64, Hash)> = commits
            .iter()
            .filter(|(id, _)| pending_children[*id] == 0)
            .map(|(id, c)| (c.committer.time_seconds, *id))
            .collect();
        let mut entries = Vec::with_capacity(commits.len());
        while let Some((_, id)) = ready.pop() {
            let Some(commit) = commits.get(&id) else {
                continue; // unreachable: the heap is fed from `commits`
            };
            for parent in &commit.parents {
                if let Some(n) = pending_children.get_mut(parent) {
                    *n -= 1;
                    if *n == 0 {
                        ready.push((commits[parent].committer.time_seconds, *parent));
                    }
                }
            }
            entries.push(LogEntry {
                id,
                message: commit.message.clone(),
                trailers: commit.trailers.clone(),
                parents: commit.parents.clone(),
            });
        }
        Ok(entries)
    }

    /// Begin a write transaction: acquires the single-writer lock and
    /// loads the workspace manifest. All mutation and committing happens
    /// through the returned [`Transaction`].
    pub fn begin_write(&self) -> Result<Transaction<'_>, GraphError> {
        let lock = WriteLock::acquire(self.store.git_dir())?;
        // `base_ref_value` is the per-worktree ref's value now (None while
        // migrating from the legacy ref); the CAS on save expects exactly
        // this. `base_hash` is the effective manifest, legacy fallback and
        // all, so reads see the current workspace.
        let base_ref_value = self.workspace_ref_value()?;
        let (base_hash, start) = self.workspace_state()?;
        let manifest = read_manifest_chunk(&self.store, &base_hash)?;
        Ok(Transaction {
            repo: self,
            _lock: lock,
            base_ref_value,
            base_hash,
            start,
            manifest,
            schema: Vec::new(),
            declared: BTreeSet::new(),
            nodes: Vec::new(),
            edges_fwd: Vec::new(),
            edges_rev: Vec::new(),
            named: Vec::new(),
            nulled: Vec::new(),
            moved: HashSet::new(),
            takes_a_side: false,
            unchecked: false,
            deadline: None,
        })
    }

    /// Rebuild every derived map of the workspace, the declared indexes and
    /// `edges_rev`, to identical roots (spec §3.3, Invariant #5). A no-op
    /// when they are already right; refused during a merge. Takes the
    /// single-writer lock. See [`Transaction::reindex`].
    pub fn reindex(&self) -> Result<(), GraphError> {
        self.begin_write()?.reindex()
    }

    /// Consolidate the object store into a self-contained packfile, deltaing
    /// rewritten chunks against the predecessors chosen at write time (ADR-0011,
    /// spec §3.1) and pruning the superseded loose objects and packs. This is
    /// acetone's own periodic maintenance: it preserves the bytes and address of
    /// every object it packs. acetone's unreachable objects are deleted once
    /// their grace period is over (ADR-0095). Takes the single-writer lock so a
    /// concurrent write's fresh loose object cannot be pruned mid-run.
    pub fn gc(&self) -> Result<ConsolidateStats, GraphError> {
        self.gc_with(ConsolidateOptions::default())
    }

    /// [`gc`](Self::gc) with other options, such as another grace period for
    /// unreachable objects. `whole_repository` is set from the graph's layout.
    pub fn gc_with(&self, options: ConsolidateOptions) -> Result<ConsolidateStats, GraphError> {
        self.gc_with_hooks(options, || {}, || {})
    }

    /// [`gc`](Self::gc)'s body, with two test seams (acetone-dfh):
    /// `after_lock` runs once the write lock is held, `after_recheck`
    /// just before the anchor sweep and consolidation — the residual
    /// window in which tests interleave a `git worktree add`
    /// deterministically. Production callers go through `gc`, which
    /// passes no-ops.
    #[doc(hidden)]
    pub fn gc_with_hooks(
        &self,
        mut options: ConsolidateOptions,
        after_lock: impl FnOnce(),
        after_recheck: impl FnOnce(),
    ) -> Result<ConsolidateStats, GraphError> {
        // gc is worktree-aware (acetone-6g5.10): consolidation
        // enumerates every other worktree's private refs and HEAD
        // (`refs/worktree/*` under `<common>/worktrees/<id>/`, plus the
        // main worktree's when run from a linked one) and classifies
        // them by ownership — the graph's own become pack roots, foreign
        // ones join ADR-0051's prune guard — so the old blanket refusal
        // (GcWithLinkedWorktrees) is gone. The enumeration is a
        // completeness improvement, not the safety floor. For pruning the
        // floor is that it only ever removes loose copies of objects in the
        // freshly installed pack, and an earlier pack only once what else
        // it held is loose (ADR-0093), so any root it misses (a worktree
        // added mid-gc, chunks a late save writes) keeps its objects —
        // acetone-dfh's residual analysis, pinned by the gc tripwire test.
        // Deleting unreachable objects looks further for names than this,
        // and waits out the grace period (ADR-0095).
        let _lock = WriteLock::acquire(self.store.git_dir())?;
        after_lock();
        after_recheck();
        // Anchors (both namespaces) whose worktree directory no
        // longer exists are leftovers from removed worktrees — pinning
        // chunks nothing live needs (ADR-0044). Delete them before
        // consolidating so their chunks are reclaimed. Each deletion is
        // gated on the directory being absent AT DELETION TIME: a
        // worktree that appears mid-gc keeps its durability anchor —
        // when in doubt, gc keeps data. (A crafted anchor id could only
        // make the existence check succeed, i.e. keep the anchor;
        // deletion goes through the ref store, never a raw path.)
        let worktrees_dir = self.store.common_dir().join("worktrees");
        // Both anchor namespaces, one staleness rule (acetone-j6ui.4): the
        // worktree id is the FIRST path component of the suffix — flat
        // legacy/standalone anchors are `<worktree>`, per-graph co-tenant
        // ones `<worktree>/<graph>` — in lock-step with fsck's coverage
        // scan.
        for prefix in [WORKTREE_ANCHOR_PREFIX, WORKTREE_GRAPH_ANCHOR_PREFIX] {
            for (anchor, _) in self.store.list_refs(prefix)? {
                let suffix = anchor.strip_prefix(prefix).unwrap_or(&anchor);
                let id = suffix.split('/').next().unwrap_or(suffix);
                if worktrees_dir.join(id).exists() {
                    continue; // a worktree appeared mid-gc: its anchor is live
                }
                self.store.delete_ref(&anchor)?;
            }
        }
        // Reading B (ADR-0051): pack only objects reachable from refs this graph
        // owns; a co-tenant's code refs form a prune guard so their objects are
        // preserved and their storage left untouched. In the standalone layout
        // the namespace owns every ref, so this is the whole reachable set.
        //
        // A worktree appearing during consolidation itself loses nothing:
        // pruning only ever removes a loose copy of an object already in the
        // durably installed pack, and a prior pack only once every object it
        // indexes is in the new pack or written out loose (ADR-0093). What it
        // writes or finds stored has a fresh modification time, so expiry
        // leaves that alone too (ADR-0095).
        let namespace = &self.namespace;
        options.whole_repository = namespace.owns_whole_repo();
        Ok(self
            .store
            .consolidate_scoped(options, &|name| namespace.owns_ref(name))?)
    }

    /// Resolve a refspec — full ref name, tag or branch short name, hex
    /// commit hash, or any of those with git ancestry suffixes — to a
    /// commit address.
    ///
    /// Ancestry syntax (acetone-bvq): `~N` walks N first-parent steps
    /// (bare `~` = 1, `~0` = identity); `^N` picks a merge's N-th parent
    /// (bare `^` = 1, `^0` = identity); operators chain left-to-right
    /// (`main~1^`, `HEAD^^`). A missing ancestor or malformed suffix is
    /// [`GraphError::UnresolvedRefspec`] naming the refspec as written.
    ///
    /// What a name means depends on its form first (ADR-0085), so no ref can
    /// change what these say:
    ///
    /// - a full-length hex hash is always that object, never a ref;
    /// - `HEAD`, or `@` for short, is always the current head;
    /// - `refs/…` is always that exact ref path.
    ///
    /// Anything else is a short name: a tag (`refs/tags/<name>` in this
    /// graph's namespace) or a branch (`refs/heads/<name>`). A name that is
    /// both is [`GraphError::AmbiguousRefspec`]. Whatever the refspec names
    /// is peeled through any annotated-tag indirection
    /// ([`GitStore::peel_tag`]) to the commit underneath, so annotated tags
    /// address their target commit just as lightweight tags do.
    ///
    /// Four or more hex digits that name no tag or branch are a short hash:
    /// the one commit whose hash they begin (ADR-0119). If they begin several,
    /// that is [`GraphError::AmbiguousHash`]. A tag or branch added later can
    /// take the name, so what is kept should be the full hash.
    ///
    /// A refspec that names nothing (no such ref, not a valid ref name, a
    /// hash of nothing or of a non-commit object) is
    /// [`GraphError::UnresolvedRefspec`]; genuine store damage — including a
    /// corrupt or over-deep annotated-tag chain behind a ref that *did*
    /// match — still surfaces as its own error.
    pub fn resolve_commit(&self, refspec: &str) -> Result<Hash, GraphError> {
        // Git ancestry syntax (acetone-bvq): the first `~` or `^` splits a
        // base name from an operator suffix. Splitting first shadows no
        // real name — git-check-ref-format (enforced by gix on every ref
        // this store writes or reads) forbids both characters in ref
        // names, and hex never contains them.
        let (base, suffix) = match refspec.find(['~', '^']) {
            Some(split) => refspec.split_at(split),
            None => (refspec, ""),
        };
        let mut commit = match self.resolve_plain(base) {
            Ok(hash) => hash,
            Err(e) => {
                return Err(match e {
                    // The error names the FULL refspec the caller wrote,
                    // not the split base.
                    GraphError::UnresolvedRefspec { .. } => GraphError::UnresolvedRefspec {
                        refspec: refspec.to_owned(),
                    },
                    other => other,
                });
            }
        };
        // Evaluate operators left-to-right: `~N` = N-th first-parent
        // ancestor (bare `~` = 1, `~0` = identity); `^N` = N-th parent
        // (bare `^` = 1, `^0` = identity) — git parity.
        let unresolved = || GraphError::UnresolvedRefspec {
            refspec: refspec.to_owned(),
        };
        let mut rest = suffix;
        while let Some(op) = rest.chars().next() {
            // Step by the operator's OWN width: a multibyte character in
            // the operator position (hostile params.at input) must be
            // refused typed, never sliced mid-char (a panic — found by
            // this unit's own review prep).
            rest = &rest[op.len_utf8()..];
            let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            let count: usize = if digits == 0 {
                1
            } else {
                rest[..digits].parse().map_err(|_| unresolved())?
            };
            rest = &rest[digits..];
            match op {
                '~' => {
                    for _ in 0..count {
                        let parents = self
                            .store
                            .read_commit(&commit)?
                            .ok_or_else(unresolved)?
                            .parents;
                        commit = *parents.first().ok_or_else(unresolved)?;
                    }
                }
                '^' if count == 0 => {}
                '^' => {
                    let parents = self
                        .store
                        .read_commit(&commit)?
                        .ok_or_else(unresolved)?
                        .parents;
                    commit = *parents.get(count - 1).ok_or_else(unresolved)?;
                }
                _ => return Err(unresolved()),
            }
        }
        Ok(commit)
    }

    /// Resolve a refspec with its ancestry suffix removed, by the rules
    /// [`Self::resolve_commit`] documents.
    fn resolve_plain(&self, refspec: &str) -> Result<Hash, GraphError> {
        let unresolved = || GraphError::UnresolvedRefspec {
            refspec: refspec.to_owned(),
        };
        if is_full_hash(refspec) {
            let hash = Hash::from_hex(refspec).map_err(|_| unresolved())?;
            // A hex address of an annotated tag object peels to its target
            // commit (git parity); identity for anything else.
            let peeled = self.store.peel_tag(&hash)?;
            return match self.store.read_commit(&peeled) {
                Ok(Some(_)) => Ok(peeled),
                // A hex address naming nothing, or a non-commit object,
                // is an unresolvable refspec, not a store failure.
                Ok(None) | Err(StoreError::WrongObjectKind { .. }) => Err(unresolved()),
                Err(e) => Err(e.into()),
            };
        }
        if matches!(refspec, "HEAD" | "@") {
            return self.head_commit()?.ok_or_else(unresolved);
        }
        if refspec.starts_with("refs/") {
            let hash = read_ref_lenient(&self.store, refspec)?.ok_or_else(unresolved)?;
            return Ok(self.store.peel_tag(&hash)?);
        }
        let as_tag = self.namespace.tag_ref(refspec);
        let as_branch = self.namespace.branch_ref(refspec);
        let hash = match (
            read_ref_lenient(&self.store, &as_tag)?,
            read_ref_lenient(&self.store, &as_branch)?,
        ) {
            (Some(_), Some(_)) => {
                return Err(GraphError::AmbiguousRefspec {
                    refspec: refspec.to_owned(),
                    tag: as_tag,
                    branch: as_branch,
                });
            }
            (Some(hash), None) | (None, Some(hash)) => hash,
            (None, None) => {
                let mut commits = self.store.commits_with_prefix(refspec)?;
                return match commits.len() {
                    0 => Err(unresolved()),
                    1 => Ok(commits.remove(0)),
                    _ => Err(GraphError::AmbiguousHash {
                        prefix: refspec.to_owned(),
                        commits,
                    }),
                };
            }
        };
        Ok(self.store.peel_tag(&hash)?)
    }

    /// The manifest blob hash inside a commit, read from the commit's tree
    /// — a pure read (acetone-ayq): no object is written, so every read path
    /// that resolves a commit's manifest (open's fail-fast, snapshots, diff,
    /// dirtiness) stays side-effect-free. Content addressing makes this the
    /// same hash the historical re-`put` route returned.
    pub(crate) fn commit_manifest_hash(&self, commit: &Hash) -> Result<Hash, GraphError> {
        self.store
            .commit_manifest_id(commit)?
            .ok_or_else(|| GraphError::NotACommit {
                name: commit.to_hex(),
            })
    }

    /// The manifest of the version at `commit` (its manifest blob, decoded).
    pub(crate) fn manifest_at_commit(&self, commit: &Hash) -> Result<Manifest, GraphError> {
        read_manifest_chunk(&self.store, &self.commit_manifest_hash(commit)?)
    }

    /// Advance `branch` to `target` and reset the workspace to match — the
    /// fast-forward path (and the unborn-branch adoption, with
    /// `expected = None`). No merge commit is created; `target` already
    /// contains our history. A crash between the two, where `between` runs,
    /// leaves the workspace at `target` ([`Self::workspace_commit`]).
    fn fast_forward(
        &self,
        branch: &str,
        expected: Option<&Hash>,
        target: &Hash,
        between: impl FnOnce() -> Result<(), GraphError>,
    ) -> Result<Hash, GraphError> {
        let manifest_hash = self.commit_manifest_hash(target)?;
        let start = WorkspaceStart::Commit(*target);
        let tree = self.workspace_tree_for(&manifest_hash, Some(&start))?;
        // This consumes no MERGE_HEAD, but clear any stale one (e.g. a prior
        // completion whose delete failed, acetone-mws) so a later ordinary
        // commit is not turned into a spurious merge commit. Before the
        // workspace moves, or a crash in between would read as the old merge
        // and not as this one.
        self.delete_merge_head()?;
        let ws_expected = self.workspace_ref_value()?;
        self.cas_workspace(ws_expected.as_ref(), &tree)?;
        between()?;
        match self.store.write_ref(branch, expected, target) {
            Ok(()) => Ok(*target),
            Err(StoreError::CasFailed { .. }) => Err(GraphError::BranchConflict {
                name: branch.to_owned(),
            }),
            Err(e) => Err(e.into()),
        }
    }

    /// Write a merge commit over `manifest` with the given `parents`,
    /// anchoring the manifest's complete chunk set (like
    /// `Transaction::commit`, but with an explicit manifest and parent list
    /// rather than the workspace manifest and the single branch tip). Does
    /// not touch any ref — the caller advances the branch.
    fn write_merge_commit(
        &self,
        manifest: &Manifest,
        parents: &[Hash],
        message: &str,
        author: Signature,
    ) -> Result<Hash, GraphError> {
        let manifest_bytes = manifest.encode();
        let manifest_hash = self.store.put(&manifest_bytes)?;
        let anchors = anchor_tree_for(&self.store, &manifest_hash, manifest, parents.first())?;
        let mut new_commit = NewCommit::new(&manifest_bytes, COMMIT_README, message);
        new_commit.parents = parents;
        new_commit.anchor_tree = anchors;
        new_commit.author = author;
        Ok(self.store.create_commit(&new_commit)?)
    }

    /// Whether `anc` is an ancestor of `desc` (reflexive: true when equal).
    /// Walks `desc`'s ancestry, short-circuiting when `anc` is reached.
    fn is_ancestor(&self, anc: &Hash, desc: &Hash) -> Result<bool, GraphError> {
        let mut seen = BTreeSet::new();
        let mut stack = vec![*desc];
        while let Some(id) = stack.pop() {
            if &id == anc {
                return Ok(true);
            }
            if !seen.insert(id) {
                continue;
            }
            let commit = self
                .store
                .read_commit(&id)?
                .ok_or_else(|| GraphError::NotACommit { name: id.to_hex() })?;
            stack.extend(commit.parents);
        }
        Ok(false)
    }

    /// A merge base (lowest common ancestor) of `a` and `b` over the commit
    /// DAG, or `None` when they share no ancestor (unrelated histories).
    ///
    /// Two branches that have merged each other (a criss-cross history) can
    /// have several. This is then the one with the smallest manifest address,
    /// as the current format writes it: a choice made on content, because a
    /// commit's hash holds the time (ADR-0106). It is a graph that was
    /// committed, so what a merge breaks is judged against it. It is *not*
    /// what a merge of such branches compares its sides with: that is all of
    /// the ancestors, merged (ADR-0107, [`conflict_base`](Self::conflict_base)).
    pub fn merge_base(&self, a: &Hash, b: &Hash) -> Result<Option<Hash>, GraphError> {
        Ok(History::of(self).merge_bases(&[*a], b)?.first().copied())
    }

    /// What the merge of `ours` and `theirs` compares them with, or `None` when
    /// they share no ancestor. For a merge inspector, which shows its values
    /// beside those of the two sides (`acetone.conflicts`, acetone-s7d). They
    /// are worked out again, not persisted, and nothing is written.
    pub fn conflict_base(
        &self,
        ours: &Hash,
        theirs: &Hash,
    ) -> Result<Option<ConflictBase<'_>>, GraphError> {
        ConflictBase::new(self, ours, theirs)
    }

    /// Compare-and-swap the per-worktree workspace ref. `expected` is its
    /// value at transaction begin — `None` creates it (first write after an
    /// ADR-0014 migration, or a fresh transaction whose ref was absent).
    ///
    /// Every workspace advance funnels through here (init bootstrap,
    /// transaction save, merge, abort, reindex), so this is also where a
    /// *linked* worktree renews its common-dir durability anchor (ADR-0044):
    /// once the per-worktree CAS has committed the new workspace tree, mirror
    /// it into the namespace's anchor ref — flat
    /// `refs/acetone/worktree-anchors/<id>` for standalone,
    /// `refs/acetone/worktree-graph-anchors/<id>/<graph>` for co-tenant
    /// (acetone-j6ui.4) — so a foreign `git gc` from
    /// the main worktree cannot prune the linked worktree's uncommitted chunks.
    /// The anchor merely follows the workspace tree, so it is force-written; a
    /// failure to anchor fails the save (durability is the whole point).
    fn cas_workspace(&self, expected: Option<&Hash>, new: &Hash) -> Result<(), GraphError> {
        match self
            .store
            .write_ref(self.namespace.workspace_ref(), expected, new)
        {
            Ok(()) => {}
            Err(StoreError::CasFailed { .. }) => {
                return Err(GraphError::WorkspaceConflict {
                    name: self.workspace.clone(),
                });
            }
            Err(e) => return Err(e.into()),
        }
        if let Some(anchor) = self.worktree_anchor_ref()? {
            self.store.overwrite_ref(&anchor, new)?;
        }
        // Litter cleanup (acetone-j6ui.3): a sole co-tenant graph that read
        // its workspace through the pre-split shared ref has just
        // materialised (or advanced) its per-graph ref — the shared ref is
        // now dead, never read again (the per-graph ref always wins), so
        // delete it under the SAME sole-graph condition the fallback read
        // it (unambiguously ours). `migrate_shared_worktree_refs` also
        // migrates-then-deletes a shared merge-head, the same litter class.
        // Cost on the hot path: nothing for standalone (no legacy name),
        // one read_ref miss for an already-clean co-tenant repo. Not sole:
        // leave it alone — when in doubt, never delete.
        if let Some(shared) = self.namespace.legacy_workspace_ref()
            && self.store.read_ref(shared)?.is_some()
            && self.is_sole_graph()?
        {
            migrate_shared_worktree_refs(&self.store, &self.namespace)?;
        }
        Ok(())
    }

    /// The common-dir durability anchor ref for *this* worktree, or `None` for
    /// the main worktree (whose `refs/worktree/*` workspace ref already lives
    /// in the common store and is gc-enumerated — it needs no anchor). A linked
    /// worktree's git dir is `<common>/worktrees/<id>`; its basename is the
    /// stable worktree id git itself uses, and keys the anchor (ADR-0044).
    ///
    /// A linked worktree whose id is not usable as a ref-name component is an
    /// error, not a silent `None`: skipping the anchor would quietly drop this
    /// worktree's foreign-gc durability. (The narrower "id is not valid UTF-8"
    /// case is caught here; a UTF-8 id that still fails git's ref-name rules is
    /// caught downstream by `overwrite_ref`'s `validated_ref_name`.)
    pub(crate) fn worktree_anchor_ref(&self) -> Result<Option<String>, GraphError> {
        let git_dir = self.store.git_dir();
        if git_dir == self.store.common_dir() {
            return Ok(None); // main worktree — no anchor needed
        }
        match git_dir.file_name().and_then(|id| id.to_str()) {
            Some(id) => Ok(Some(self.namespace.worktree_anchor_ref(id))),
            None => Err(GraphError::WorktreeAnchorUnnameable {
                id: git_dir
                    .file_name()
                    .unwrap_or(git_dir.as_os_str())
                    .to_string_lossy()
                    .into_owned(),
            }),
        }
    }
}

/// Stage moving the node at `old`, with its record and every incident edge, to
/// `new`. `names` are the key properties `old`'s label declares. A record may
/// repeat one of them (ADR-0094): the repeat goes with the old key, and any
/// other value there is left for the save to refuse. Errors if `old` is absent
/// or `new` is taken.
fn move_node(
    txn: &mut Transaction<'_>,
    snapshot: &Snapshot<'_>,
    names: &[String],
    old: &NodeKey,
    new: &NodeKey,
) -> Result<(), GraphError> {
    let record = snapshot
        .get_node(old)?
        .ok_or_else(|| GraphError::NoSuchNode {
            label: old.label().to_string(),
            key: render_node_key(old),
        })?;
    if snapshot.get_node(new)?.is_some() {
        return Err(GraphError::RekeyConflict {
            label: new.label().to_string(),
            key: render_node_key(new),
        });
    }
    let mut properties = record.properties().clone();
    for (name, value) in names.iter().zip(old.key()) {
        // A stored null reads as absent, so it says nothing against the key.
        if matches!(properties.get(name), Some(held) if held == value || *held == Value::Null) {
            properties.remove(name);
        }
    }
    let record = NodeRecord::new(record.secondary_labels().iter().cloned(), properties);
    // Rewrite every incident edge onto the new endpoint (delete old, put new)
    // so no edge is left dangling. An edge from the node to itself leads both
    // ways: it is taken once, among those leading out.
    let mut incident = snapshot.out_edges(old)?;
    incident.extend(
        snapshot
            .in_edges(old)?
            .into_iter()
            .filter(|(edge, _)| edge.src() != old),
    );
    for (edge, record) in incident {
        let src = if edge.src() == old { new } else { edge.src() };
        let dst = if edge.dst() == old { new } else { edge.dst() };
        let moved = EdgeKey::new(src.clone(), edge.rtype(), dst.clone(), edge.disc().clone())?;
        txn.delete_edge(&edge)?;
        txn.put_moved_edge(&moved, &record)?;
    }
    // Delete the old node before creating the new one (ordering per map): a
    // same-label move shares neither key, so this is a plain move, but the
    // delete-before-put discipline keeps it robust.
    txn.delete_node(old)?;
    txn.put_node(new, &record)
}

/// Render a node key's values for an error message (`[a, 1]`-style),
/// escaping string values so attacker-writable keys cannot leak terminal
/// control sequences or Rust `Debug` internals.
fn render_node_key(key: &NodeKey) -> String {
    acetone_model::display::format_key_tuple(key.key())
}

/// Reject a schema change that alters a label's key tuple while nodes bearing
/// that label already exist in `base_nodes` (Invariant #3). Node identity is
/// `(primary label, key tuple)`, so changing the key would orphan every existing
/// node's key from the schema — an unsupported mutation (`migrate` is the path).
fn check_label_key_stability(
    store: &GitStore,
    params: ChunkParams,
    base_nodes: &MapRoot,
    old_keys: &BTreeMap<String, Vec<String>>,
    new_keys: &BTreeMap<String, Vec<String>>,
) -> Result<(), GraphError> {
    let root = base_nodes.to_root(params)?;
    for (label, new_key) in new_keys {
        // A label absent from the old schema is a first declaration, which
        // `check_first_key_declarations` judges; an unchanged key tuple is
        // fine.
        match old_keys.get(label) {
            Some(old_key) if old_key != new_key => {}
            _ => continue,
        }
        // The key tuple changed: reject if any pre-existing node bears this
        // label. Its encoded key is prefixed by the label, so a single
        // prefix scan decides existence.
        let prefix = acetone_model::graph_keys::node_label_prefix(label);
        if let Some(item) = acetone_prolly::scan(
            store,
            &root,
            (Bound::Included(prefix.as_slice()), Bound::Unbounded),
        )?
        .next()
        {
            let (key, _) = item?;
            if key.starts_with(&prefix) {
                return Err(GraphError::LabelKeyChanged {
                    label: label.clone(),
                });
            }
        }
    }
    Ok(())
}

/// A label's first key declaration must agree with the nodes already stored
/// under it (ADR-0094). It gives their key values names, so a record that
/// holds another value under one of those names, or a key with another number
/// of values, would leave two answers to what the property is. Refuses, naming
/// the nodes; `nodes` is the map this transaction is about to save, so it may
/// carry the repair as well.
///
/// Returns the newly declared labels that `base_nodes` holds nodes of. Those
/// nodes now draw the key properties from the key, so an index on one of them
/// is out of date for every such node, not only those this transaction wrote.
///
/// Cost: a scan of each newly declared label's nodes.
fn check_first_key_declarations(
    store: &GitStore,
    params: ChunkParams,
    base_nodes: &MapRoot,
    nodes: &MapRoot,
    old_keys: &BTreeMap<String, Vec<String>>,
    new_entries: &[SchemaEntry],
) -> Result<BTreeSet<String>, GraphError> {
    let base_root = base_nodes.to_root(params)?;
    let root = nodes.to_root(params)?;
    let mut populated = BTreeSet::new();
    for entry in new_entries {
        let SchemaEntry::Label { name, def } = entry else {
            continue;
        };
        if old_keys.contains_key(name) {
            continue;
        }
        let prefix = acetone_model::graph_keys::node_label_prefix(name);
        let from = (Bound::Included(prefix.as_slice()), Bound::Unbounded);
        if let Some(first) = acetone_prolly::scan(store, &base_root, from)?.next()
            && first?.0.starts_with(&prefix)
        {
            populated.insert(name.clone());
        }
        let mut found = Vec::new();
        let mut total = 0;
        for item in acetone_prolly::scan(store, &root, from)? {
            let (key, value) = item?;
            if !key.starts_with(&prefix) {
                break;
            }
            let node = NodeKey::decode(&key)?;
            let record = NodeRecord::decode(&value)?;
            if let Some(why) = crate::constraints::key_contradiction(&node, &record, def) {
                total += 1;
                if found.len() < crate::constraints::REPORT_LIMIT {
                    found.push(why);
                }
            }
        }
        if total > 0 {
            return Err(GraphError::KeyDeclarationContradicted {
                label: name.clone(),
                nodes: found,
                total,
            });
        }
    }
    Ok(populated)
}

/// The relationship counterpart of [`check_label_key_stability`]
/// (acetone-7qw.12, PR #243 review blocker 1): a schema change must not
/// alter a relationship type's DISCRIMINATOR while edges of that type
/// written under the old one survive it. The discriminator decides which
/// stored position a declared type governs (key vs record) and which
/// parallel edges are distinct — so a silent change (including the wipe
/// `declare-rel-type` performs by construction, since the CLI cannot
/// express a discriminator) would falsify declarations and violate spec
/// §2's parallel-edge rule without any writer noticing. Such a change
/// needs the relationships deleted first and created again after it.
///
/// The judgement is by provenance, as at merge time (ADR-0082): a type's
/// discriminator *changes* when its effective declaration differs between
/// the old and new schema, where an absent entry declares none. So a type
/// new to the schema declared with a discriminator over edges already
/// stored under it is a change, and so is deleting an entry that declared
/// one (acetone-d5is.9). A change is refused when an edge of that type in
/// the new edge map was already in the old one: it was written under the
/// old declaration. Edges this transaction writes under new keys, or
/// deletes, are not judged here — which is what lets `rename_rel_type`
/// delete the old entry and move its edges in one step. Edges a rename
/// moves keep the discriminator value they were written with, so the
/// rename checks their declaration itself: `reconcile_rel_type_entries`
/// refuses a move that would put them under a different discriminator.
///
/// Cost: the forward edge map has no per-type prefix, so this is one
/// streaming scan of the new map, with a point lookup in the old map per
/// edge of a changed type, bailing at the first survivor —
/// schema-change-only, like its label sibling.
fn check_rel_disc_stability(
    store: &GitStore,
    params: ChunkParams,
    base_edges: &MapRoot,
    new_edges: &MapRoot,
    old_entries: &[SchemaEntry],
    new_entries: &[SchemaEntry],
) -> Result<(), GraphError> {
    fn discs(entries: &[SchemaEntry]) -> BTreeMap<&str, Option<&str>> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                SchemaEntry::RelType { name, def } => Some((name.as_str(), def.discriminator())),
                _ => None,
            })
            .collect()
    }
    let old_discs = discs(old_entries);
    let new_discs = discs(new_entries);
    // An absent entry declares no discriminator.
    let effective = |map: &BTreeMap<&str, Option<&str>>, name: &str| -> Option<String> {
        map.get(name).copied().flatten().map(str::to_owned)
    };
    let changed: BTreeSet<&str> = old_discs
        .keys()
        .chain(new_discs.keys())
        .copied()
        .filter(|name| effective(&old_discs, name) != effective(&new_discs, name))
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    let base_root = base_edges.to_root(params)?;
    let new_root = new_edges.to_root(params)?;
    for item in acetone_prolly::scan(store, &new_root, ..)? {
        let (key, _) = item?;
        let edge = EdgeKey::decode_fwd(&key)?;
        if changed.contains(edge.rtype()) && acetone_prolly::get(store, &base_root, &key)?.is_some()
        {
            return Err(GraphError::RelDiscriminatorChanged {
                rtype: edge.rtype().to_owned(),
            });
        }
    }
    Ok(())
}

/// A `GraphError::DanglingEdge` naming the offending edge and missing endpoint.
fn dangling_edge(rtype: &str, role: &'static str, endpoint: &NodeKey) -> GraphError {
    GraphError::DanglingEdge {
        rtype: rtype.to_owned(),
        role,
        endpoint: acetone_model::display::format_node_identity(endpoint.label(), endpoint.key()),
    }
}

/// Enforce referential integrity for one transaction's staged changes against
/// its resulting map roots (ADR-0028, Invariant #3). An edge must never exist
/// without both its endpoint nodes. A save can break this in two ways: by
/// putting an edge whose `src` or `dst` node is absent from the new `nodes`
/// map, or by deleting a node while an edge still references it. Both are
/// checked against the post-transaction roots, so the check is correct
/// regardless of op order within the transaction. It is incremental: only the
/// edges added and nodes deleted this transaction are examined, and a deleted
/// node's incident edges are a degree-bounded prefix scan (its key bytes are
/// exactly the prefix of every edge whose leading endpoint is that node —
/// out-edges in `edges_fwd`, in-edges in `edges_rev`).
fn check_referential_integrity(
    store: &GitStore,
    params: ChunkParams,
    nodes: &MapRoot,
    edges_fwd: &MapRoot,
    edges_rev: &MapRoot,
    put_edge_keys: &[Vec<u8>],
    deleted_node_keys: &[Vec<u8>],
) -> Result<(), GraphError> {
    let nodes_root = nodes.to_root(params)?;

    // (1) Every edge added this transaction must have both endpoints present.
    for raw in put_edge_keys {
        let edge = EdgeKey::decode_fwd(raw)?;
        for (role, endpoint) in [("source", edge.src()), ("target", edge.dst())] {
            if acetone_prolly::get(store, &nodes_root, &endpoint.encode()?)?.is_none() {
                return Err(dangling_edge(edge.rtype(), role, endpoint));
            }
        }
    }

    // (2) Every node genuinely deleted this transaction must have no surviving
    // incident edge.
    if !deleted_node_keys.is_empty() {
        let fwd_root = edges_fwd.to_root(params)?;
        let rev_root = edges_rev.to_root(params)?;
        for key in deleted_node_keys {
            // A `Delete` op only dangles if the node really is gone from the
            // new map (a re-add in the same transaction is not a deletion).
            if acetone_prolly::get(store, &nodes_root, key)?.is_some() {
                continue;
            }
            let node = NodeKey::decode(key)?;
            // `edges_fwd` is keyed by src, `edges_rev` by dst; in both the
            // leading endpoint's key is the prefix, so the deleted node's key
            // bytes select exactly its out-edges (fwd) and in-edges (rev).
            for (root, reversed) in [(&fwd_root, false), (&rev_root, true)] {
                let hit = acetone_prolly::scan(
                    store,
                    root,
                    (Bound::Included(key.as_slice()), Bound::Unbounded),
                )?
                .next();
                if let Some(item) = hit {
                    let (edge_key, _) = item?;
                    if edge_key.starts_with(key) {
                        let edge = if reversed {
                            EdgeKey::decode_rev(&edge_key)?
                        } else {
                            EdgeKey::decode_fwd(&edge_key)?
                        };
                        // The deleted node is this edge's leading endpoint: its
                        // source for a forward hit, its target for a reverse.
                        let role = if reversed { "target" } else { "source" };
                        return Err(dangling_edge(edge.rtype(), role, &node));
                    }
                }
            }
        }
    }
    Ok(())
}

fn workspace_ref(name: &str) -> String {
    format!("{WORKSPACE_REF_PREFIX}{name}")
}

/// Whether `manifest` is exactly the blank state a fresh `init` writes: an
/// empty graph under the manifest's own chunk parameters. The "no change yet"
/// baseline for an unborn branch, shared by [`Repository::is_dirty`] and the
/// no-change commit guard (acetone-k78).
fn is_blank(store: &GitStore, manifest: &Manifest) -> Result<bool, GraphError> {
    let empty = acetone_prolly::empty(store, manifest.chunk_params)?;
    let blank = Manifest {
        chunk_params: manifest.chunk_params,
        schema: MapRoot::from_root(&empty),
        nodes: MapRoot::from_root(&empty),
        edges_fwd: MapRoot::from_root(&empty),
        edges_rev: MapRoot::from_root(&empty),
        indexes: Default::default(),
        conflicts: None,
        mistyped_labels: BTreeSet::new(),
        secondary_labels: LabelMap::Empty,
    };
    Ok(manifest.is_same_graph(&blank))
}

/// Reconcile the `rtype` schema entries of a rename `old` → `new`, returning
/// the entry to write under `new` (acetone-lwv2). `None` means neither type
/// is declared (an edges-only rename with no schema entry to move). When
/// both are declared, the two declarations must agree: the discriminator is
/// part of the edge key, so two discriminator regimes cannot merge, and a
/// property declared with different types on each side is a genuine
/// conflict. Otherwise the property types and existence constraints are
/// unioned onto `new`.
///
/// An absent declaration declares no discriminator (acetone-d5is.9). When
/// only one side is declared, its discriminator is carried onto `new`, so
/// the undeclared side's edges — whose keys carry no discriminator value —
/// would end up stored under a discriminator they were never written for.
/// That is refused whenever the undeclared side has edges and the declared
/// side names a discriminator, exactly as the both-declared mismatch is.
fn reconcile_rel_type_entries(
    snapshot: &Snapshot<'_>,
    old: &str,
    new: &str,
    old_has_edges: bool,
    new_has_edges: bool,
) -> Result<Option<SchemaEntry>, GraphError> {
    let entries = snapshot.schema_entries()?;
    let find = |want: &str| {
        entries.iter().find_map(|e| match e {
            SchemaEntry::RelType { name, def } if name == want => Some(def.clone()),
            _ => None,
        })
    };
    let old_def = find(old);
    let new_def = find(new);
    let def = match (old_def, new_def) {
        (None, None) => return Ok(None),
        // Only one side declared: carry that declaration onto `new`, unless
        // the undeclared side's edges would land under its discriminator.
        (Some(def), None) | (None, Some(def)) => {
            let (declared, undeclared, undeclared_has_edges) = if find(old).is_some() {
                (old, new, new_has_edges)
            } else {
                (new, old, old_has_edges)
            };
            if let Some(disc) = def.discriminator()
                && undeclared_has_edges
            {
                return Err(GraphError::RelTypeRenameConflict {
                    reason: format!(
                        "{declared:?} declares discriminator {disc:?} but {undeclared:?} \
                         is undeclared and has edges keyed without one — the \
                         discriminator is part of the edge key and cannot be merged"
                    ),
                });
            }
            def
        }
        (Some(od), Some(nd)) => {
            if od.discriminator() != nd.discriminator() {
                return Err(GraphError::RelTypeRenameConflict {
                    reason: format!(
                        "{old:?} and {new:?} declare different discriminators \
                         ({:?} vs {:?}) — the discriminator is part of the edge key \
                         and cannot be merged",
                        od.discriminator(),
                        nd.discriminator(),
                    ),
                });
            }
            let mut types = nd.types().clone();
            for (prop, ty) in od.types() {
                if let Some(existing) = types.get(prop)
                    && existing != ty
                {
                    return Err(GraphError::RelTypeRenameConflict {
                        reason: format!(
                            "{old:?} and {new:?} declare property {prop:?} with \
                             different types",
                        ),
                    });
                }
                types.insert(prop.clone(), *ty);
            }
            let mut exists: std::collections::BTreeSet<String> =
                nd.exists().iter().cloned().collect();
            exists.extend(od.exists().iter().cloned());
            RelTypeDef::new(od.discriminator().map(str::to_owned), types, exists).map_err(|e| {
                GraphError::RelTypeRenameConflict {
                    reason: format!("reconciled declaration is invalid: {e}"),
                }
            })?
        }
    };
    Ok(Some(SchemaEntry::RelType {
        name: new.to_owned(),
        def,
    }))
}

/// Union a colliding pair's property records for a `--merge` rename
/// (acetone-lwv2): the renamed `old` edge and the existing `new` edge share
/// a key, so their records become one. A property present on both must
/// agree; a disagreement is a conflict the operator must resolve, not a
/// silent last-writer-wins.
fn merge_edge_records(
    old: &str,
    new: &str,
    edge: &EdgeKey,
    old_rec: &EdgeRecord,
    existing: &EdgeRecord,
) -> Result<EdgeRecord, GraphError> {
    let mut merged = crate::constraints::without_nulls(existing.properties().clone());
    for (prop, value) in crate::constraints::without_nulls(old_rec.properties().clone()) {
        if let Some(current) = merged.get(&prop)
            && *current != value
        {
            return Err(GraphError::RelTypeRenameConflict {
                reason: format!(
                    "merging {old:?} into {new:?} on {}-[{new}]->{}: property {prop:?} \
                     disagrees between the two edges",
                    render_node_key(edge.src()),
                    render_node_key(edge.dst()),
                ),
            });
        }
        merged.insert(prop, value);
    }
    Ok(EdgeRecord::new(merged))
}

/// Move a sole co-tenant graph's uncommitted workspace and merge-head off
/// the pre-split shared refs (`refs/worktree/acetone/{workspace,merge-head}`)
/// onto `target`'s per-graph refs, then delete the shared refs
/// (acetone-j6ui / PR #263 review blocker 1). Called by `init_co_tenant`
/// just before a repository becomes multi-graph, so the shared ref — which
/// is only attributable while a single graph exists — does not linger to be
/// read by another graph. Idempotent and best-effort per ref: writes the
/// per-graph ref only if absent (a prior partial migration leaves it
/// present), then removes the shared source. The per-graph ref is written
/// before the shared one is deleted, so a crash between leaves the
/// authoritative per-graph copy in place with the shared ref merely
/// lingering — still safe, and a retry completes it.
fn migrate_shared_worktree_refs(
    store: &GitStore,
    target: &GraphRefNamespace,
) -> Result<(), GraphError> {
    for (shared, per_graph) in [
        (target.legacy_workspace_ref(), target.workspace_ref()),
        (target.legacy_merge_head_ref(), target.merge_head_ref()),
    ] {
        let Some(shared) = shared else { continue };
        if let Some(value) = store.read_ref(shared)? {
            if store.read_ref(per_graph)?.is_none() {
                store.write_ref(per_graph, None, &value)?;
            }
            store.delete_ref(shared)?;
        }
    }
    Ok(())
}

/// Write the empty-graph workspace: build the empty manifest under
/// `chunk_params`, anchor its chunk set in a workspace tree, and point
/// `workspace_ref` at it. Shared by [`Repository::init`] (standalone, the
/// global ref) and [`Repository::init_co_tenant`] (the graph's per-graph
/// ref, so a second co-tenant graph does not collide on the global one —
/// acetone-j6ui); the two differ only in the ref they seed and the layout
/// they then set up, not in the empty graph they start from.
fn provision_empty_workspace(
    store: &GitStore,
    chunk_params: ChunkParams,
    workspace_ref: &str,
) -> Result<(), GraphError> {
    let empty = acetone_prolly::empty(store, chunk_params)?;
    let manifest = Manifest {
        chunk_params,
        schema: MapRoot::from_root(&empty),
        nodes: MapRoot::from_root(&empty),
        edges_fwd: MapRoot::from_root(&empty),
        edges_rev: MapRoot::from_root(&empty),
        indexes: Default::default(),
        conflicts: None,
        mistyped_labels: BTreeSet::new(),
        secondary_labels: LabelMap::Empty,
    };
    // The workspace ref points at a workspace tree that anchors the manifest's
    // chunk set, so uncommitted state survives a foreign gc (huo). For the
    // empty graph that is just the empty prolly root.
    let anchors = manifest_chunk_set(store, &manifest)?;
    let tree = store.write_workspace_tree_from(
        &manifest.encode(),
        &anchors,
        Some(&WorkspaceStart::Unborn),
    )?;
    store.write_ref(workspace_ref, None, &tree)?;
    Ok(())
}

/// The names of every co-tenant graph marker in `store`, stripped and
/// sorted (acetone-j6ui). `list_refs` returns direct refs sorted by full
/// name, and the prefix is common, so the stripped names are sorted too.
pub(crate) fn list_graph_names(store: &GitStore) -> Result<Vec<String>, GraphError> {
    Ok(store
        .list_refs(GRAPHS_REF_PREFIX)?
        .into_iter()
        .map(|(name, _)| {
            name.strip_prefix(GRAPHS_REF_PREFIX)
                .unwrap_or(&name)
                .to_owned()
        })
        .collect())
}

/// Detect a repository's ref layout from its co-tenant graph markers
/// (ADR-0050): no marker ⇒ standalone; exactly one ⇒ co-tenant for that graph.
/// More than one is [`GraphError::MultipleGraphs`] — plain `open` cannot
/// choose, so the caller selects with [`Repository::open_graph`] (the CLI
/// `--graph` flag). The marker is a *direct* ref, so `list_refs` enumerates it.
///
/// The marker-derived name is **re-validated** before it shapes a namespace
/// (acetone-c2a): `init_co_tenant` validates the name it writes, but a marker
/// is just a ref in `.git`, so a hand-crafted one (e.g.
/// `refs/acetone/graphs/a/b`, a valid git ref whose stripped name would split
/// the namespace) could otherwise smuggle in an arbitrary layout. A marker
/// that fails validation is [`GraphError::InvalidGraphName`] — a loud refusal
/// to open, never a silently odd namespace.
pub(crate) fn detect_namespace(store: &GitStore) -> Result<GraphRefNamespace, GraphError> {
    let markers = store.list_refs(GRAPHS_REF_PREFIX)?;
    match markers.as_slice() {
        [] => Ok(GraphRefNamespace::standalone()),
        [(name, _)] => {
            let graph = name.strip_prefix(GRAPHS_REF_PREFIX).unwrap_or(name);
            validate_graph_name(graph)?;
            Ok(GraphRefNamespace::co_tenant(graph))
        }
        _ => Err(GraphError::MultipleGraphs {
            names: markers
                .into_iter()
                .map(|(name, _)| {
                    name.strip_prefix(GRAPHS_REF_PREFIX)
                        .unwrap_or(&name)
                        .to_owned()
                })
                .collect(),
        }),
    }
}

/// Validate a co-tenant graph name: it namespaces the graph's refs
/// (`refs/heads/acetone/<name>/*`, ADR-0050), so it must be a single, well-formed
/// ref-path component. Rejects the empty string, any `/` (which would split the
/// namespace), `..` (traversal-shaped), a leading `.` or a trailing `.lock`
/// (git ref-format rules), and ASCII control/space/special characters git
/// forbids in ref components. The store door (`validated_ref_name`) is the final
/// backstop; this keeps the rejection close to the caller.
pub(crate) fn validate_graph_name(graph: &str) -> Result<(), GraphError> {
    let reject = |reason: &'static str| {
        Err(GraphError::InvalidGraphName {
            name: graph.to_owned(),
            reason,
        })
    };
    if graph.is_empty() {
        return reject("empty");
    }
    if graph.contains('/') {
        return reject("must be a single ref-path component (no '/')");
    }
    if graph == "." || graph == ".." || graph.contains("..") {
        return reject("must not contain '..'");
    }
    if graph.starts_with('.') {
        return reject("must not start with '.'");
    }
    if graph.ends_with(".lock") {
        return reject("must not end with '.lock'");
    }
    if graph.chars().any(|c| {
        c.is_ascii_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) {
        return reject("contains a character git forbids in a ref component");
    }
    Ok(())
}

/// Validate the name of a graph `init` is about to create: well formed, and
/// not one ADR-0085 reserves. Opening or attaching a graph that already exists
/// checks only the form ([`validate_graph_name`]), so one that already has a
/// reserved name stays usable.
fn validate_new_graph_name(graph: &str) -> Result<(), GraphError> {
    validate_graph_name(graph)?;
    match reserved_graph_name(graph) {
        Some(reason) => Err(GraphError::InvalidGraphName {
            name: graph.to_owned(),
            reason,
        }),
        None => Ok(()),
    }
}

/// The key of a staged batch op (present on both `Put` and `Delete`).
fn batch_op_key(op: &BatchOp) -> &[u8] {
    match op {
        BatchOp::Put(key, _) => key,
        BatchOp::Delete(key) => key,
    }
}

/// For each key that `ops` writes, the place of the last op on it.
fn last_ops(ops: &[BatchOp]) -> HashMap<&[u8], usize> {
    ops.iter()
        .enumerate()
        .map(|(at, op)| (batch_op_key(op), at))
        .collect()
}

/// The graph and branch short name in `acetone/<graph>/<branch>`, or `None`
/// if `name` has another shape or the graph name is not a valid one.
fn split_graph_branch(name: &str) -> Option<(&str, &str)> {
    let (graph, branch) = name.strip_prefix("acetone/")?.split_once('/')?;
    (validate_graph_name(graph).is_ok() && !branch.is_empty()).then_some((graph, branch))
}

/// A graph's branches, as short names and tips.
type GraphBranches = Vec<(String, Hash)>;

/// The co-tenant branches the remote-tracking refs hold: by remote, then by
/// graph. The remote is the longest configured name that leaves a graph's
/// branch, since a name may contain `/`; for refs no configured remote owns, it is the first
/// component.
fn remote_graph_branches(
    store: &GitStore,
) -> Result<BTreeMap<String, BTreeMap<String, GraphBranches>>, GraphError> {
    let mut configured = store.remote_names();
    configured.sort_by_key(|name| std::cmp::Reverse(name.len()));
    let mut by_remote: BTreeMap<String, BTreeMap<String, GraphBranches>> = BTreeMap::new();
    for (name, hash) in store.list_refs("refs/remotes/")? {
        let Some(tracked) = name.strip_prefix("refs/remotes/") else {
            continue;
        };
        let owned = configured.iter().find_map(|remote| {
            let rest = tracked.strip_prefix(remote.as_str())?.strip_prefix('/')?;
            Some((remote.as_str(), split_graph_branch(rest)?))
        });
        let split = owned.or_else(|| {
            let (remote, rest) = tracked.split_once('/')?;
            Some((remote, split_graph_branch(rest)?))
        });
        let Some((remote, (graph, branch))) = split else {
            continue;
        };
        by_remote
            .entry(remote.to_owned())
            .or_default()
            .entry(graph.to_owned())
            .or_default()
            .push((branch.to_owned(), hash));
    }
    Ok(by_remote)
}

/// The branch `attach` points a graph's `HEAD` at when it is on none.
///
/// `at` is the commit a detached `HEAD` holds: a mirror clone copies the
/// pointer as the commit it stood for, not as a branch. The branch is then one
/// whose tip is that commit, so that nothing the graph shows changes.
fn choose_head_branch(
    graph: &str,
    tips: &[(String, Hash)],
    at: Option<Hash>,
) -> Result<String, GraphError> {
    let default_tip = tips.iter().find(|(b, _)| b == DEFAULT_BRANCH);
    let Some(at) = at else {
        return match default_tip {
            Some(_) => Ok(DEFAULT_BRANCH.to_owned()),
            None => Err(GraphError::NoAttachableGraph {
                reason: format!("graph {graph:?} lacks the default branch {DEFAULT_BRANCH:?}"),
            }),
        };
    };
    if default_tip.is_some_and(|(_, tip)| *tip == at) {
        return Ok(DEFAULT_BRANCH.to_owned());
    }
    let mut here = tips.iter().filter(|(_, tip)| *tip == at);
    match (here.next(), here.next()) {
        (Some((branch, _)), None) => Ok(branch.clone()),
        (first, _) => Err(GraphError::NoAttachableGraph {
            reason: format!(
                "graph {graph:?} has commit {at} checked out, and {} at it; \
                 choose a branch with `acetone --graph=<NAME> checkout <branch>`",
                if first.is_some() {
                    "several branches are"
                } else {
                    "no branch is"
                }
            ),
        }),
    }
}

/// What the directory at `path`, which is not empty, holds.
fn contents_of(path: &Path) -> DirectoryContents {
    match GitStore::open(path) {
        Ok(store) if matches!(crate::fsck::holds_no_graph(&store), Ok(true)) => {
            DirectoryContents::GitRepository
        }
        Ok(_) => DirectoryContents::AcetoneRepository,
        Err(_) => DirectoryContents::Files,
    }
}

/// Read a ref for refspec resolution: a name that is not a valid direct
/// ref (invalid format, symbolic) reads as absent rather than an error,
/// so resolution can fall through to the next interpretation.
fn read_ref_lenient(store: &GitStore, name: &str) -> Result<Option<Hash>, GraphError> {
    match store.read_ref(name) {
        Ok(found) => Ok(found),
        Err(StoreError::InvalidRefName { .. } | StoreError::SymbolicRef { .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Render chunk parameters for the [`GraphError::ChunkParamsMismatch`]
/// message.
fn render_chunk_params(params: ChunkParams) -> String {
    format!(
        "(min_bytes {}, mask_bits {}, max_bytes {})",
        params.min_bytes(),
        params.mask_bits(),
        params.max_bytes()
    )
}

pub(crate) fn read_manifest_chunk(store: &GitStore, hash: &Hash) -> Result<Manifest, GraphError> {
    Ok(Manifest::decode(&manifest_chunk(store, hash)?)?)
}

/// The bytes of the manifest `hash` names.
fn manifest_chunk(store: &GitStore, hash: &Hash) -> Result<Bytes, GraphError> {
    let bytes = store.get(hash)?.ok_or_else(|| StoreError::InvalidHash {
        reason: format!("workspace manifest chunk {hash} is missing"),
    })?;
    Ok(bytes)
}

/// Whether two manifest blobs are of the same graph. Equal hashes are, and so
/// are two that differ only in the format version they were written in
/// ([`Manifest::is_same_graph`]), which is why no hash comparison will do. One
/// that cannot be read is the same only as itself.
fn same_graph(store: &GitStore, a: &Hash, b: &Hash) -> bool {
    a == b
        || matches!(
            (read_manifest_chunk(store, a), read_manifest_chunk(store, b)),
            (Ok(a), Ok(b)) if a.is_same_graph(&b)
        )
}

/// The span of node keys whose primary label is `label`: from its prefix up to,
/// but not including, the first key past it.
fn label_range(label: &str) -> (Bound<Vec<u8>>, Bound<Vec<u8>>) {
    let prefix = acetone_model::graph_keys::node_label_prefix(label);
    let end = match acetone_model::graph_keys::prefix_successor(&prefix) {
        Some(end) => Bound::Excluded(end),
        None => Bound::Unbounded,
    };
    (Bound::Included(prefix), end)
}

/// A write transaction: staged mutations against the workspace, applied
/// atomically by [`Transaction::save`] (or [`Transaction::commit`]).
/// Holds the single-writer lock for its lifetime.
///
/// Staging a mutation judges little. The save does: it holds the state it
/// would leave to the declared keys, types and constraints, and to every
/// relationship having both its nodes, and it brings the indexes and
/// `edges_rev` up to date in the same atomic step (spec §2, §3.3).
#[derive(Debug)]
pub struct Transaction<'r> {
    repo: &'r Repository,
    _lock: WriteLock,
    /// The per-worktree workspace ref's value at begin (the CAS expected;
    /// `None` while migrating from the legacy ref).
    base_ref_value: Option<Hash>,
    base_hash: Hash,
    /// What the workspace started from (ADR-0089), `None` if not known.
    start: Option<WorkspaceStart>,
    manifest: Manifest,
    schema: Vec<BatchOp>,
    /// The labels given to [`Transaction::put_schema`], for saving to judge
    /// their keys.
    declared: BTreeSet<String>,
    nodes: Vec<BatchOp>,
    edges_fwd: Vec<BatchOp>,
    edges_rev: Vec<BatchOp>,
    /// Properties named by [`Transaction::resolve_node`] and
    /// [`Transaction::resolve_edge`], by encoded key.
    named: Vec<(ConflictMap, Vec<u8>, NamedProperties)>,
    /// The nulls that [`Transaction::put_node`] was given and left out, so that
    /// saving can refuse one for a key property.
    nulled: Vec<(NodeKey, NodeRecord)>,
    /// The relationships that a rekey or a rename puts at a new key, whose
    /// discriminators stay as they are stored.
    moved: HashSet<Vec<u8>>,
    /// Whether this transaction takes one side of every conflict, which may
    /// leave a dangling edge for the merge's completion to refuse
    /// (ADR-0028, amended).
    takes_a_side: bool,
    /// Whether this save leaves `REQUIRE`, `UNIQUE` and discriminators
    /// unjudged ([`Transaction::save_unchecked`]).
    unchecked: bool,
    /// When to give up comparing the writes with the stored graph.
    deadline: Option<std::time::Instant>,
}

impl<'r> Transaction<'r> {
    /// Insert or replace a node.
    ///
    /// During a merge this resolves the node's conflicts on the properties
    /// `record` carries a value for, and no others: a property that is
    /// conflicted and absent from `record` stays conflicted. To resolve one by
    /// removing it, name it with [`resolve_node`](Self::resolve_node).
    ///
    /// A property that `record` gives as null is left out (ADR-0112), and named
    /// as `resolve_node` would name it.
    ///
    /// Saving stores an integer as a float where the label declares `float`,
    /// in the key too (ADR-0116). If the node is already stored under the
    /// number's other form, this replaces that node.
    pub fn put_node(&mut self, key: &NodeKey, record: &NodeRecord) -> Result<(), GraphError> {
        let Some((values, nulls)) = split_nulls(record.properties()) else {
            self.nodes
                .push(BatchOp::Put(key.encode()?, record.encode()?));
            return Ok(());
        };
        let labels = record.secondary_labels().iter().cloned();
        self.nodes.push(BatchOp::Put(
            key.encode()?,
            NodeRecord::new(labels, values).encode()?,
        ));
        self.resolve_node(key, NamedProperties::Only(nulls.keys().cloned().collect()))?;
        self.nulled.push((key.clone(), NodeRecord::new([], nulls)));
        Ok(())
    }

    /// Put a relationship that a rekey or a rename moves.
    fn put_moved_edge(&mut self, key: &EdgeKey, record: &EdgeRecord) -> Result<(), GraphError> {
        self.moved.insert(key.encode_fwd()?);
        self.put_edge(key, record)
    }

    /// Delete a node if present. (Plumbing: does not touch edges — the
    /// graph-semantics layer will handle cascades and constraints.)
    pub fn delete_node(&mut self, key: &NodeKey) -> Result<(), GraphError> {
        self.nodes.push(BatchOp::Delete(key.encode()?));
        Ok(())
    }

    /// Say which of a node's properties this transaction decided on, removed
    /// ones included, so that saving it resolves the merge conflicts on them
    /// (ADR-0088). It writes no property, so pair it with
    /// [`put_node`](Self::put_node); outside a merge it does nothing.
    pub fn resolve_node(
        &mut self,
        key: &NodeKey,
        properties: NamedProperties,
    ) -> Result<(), GraphError> {
        self.named
            .push((ConflictMap::Nodes, key.encode()?, properties));
        Ok(())
    }

    /// The relationship counterpart of [`resolve_node`](Self::resolve_node).
    pub fn resolve_edge(
        &mut self,
        key: &EdgeKey,
        properties: NamedProperties,
    ) -> Result<(), GraphError> {
        self.named
            .push((ConflictMap::Edges, key.encode_fwd()?, properties));
        Ok(())
    }

    /// Insert or replace an edge, maintaining both edge maps. During a merge
    /// it resolves conflicts as [`put_node`](Self::put_node) does, and it
    /// leaves out a null as that does.
    pub fn put_edge(&mut self, key: &EdgeKey, record: &EdgeRecord) -> Result<(), GraphError> {
        let encoded = match split_nulls(record.properties()) {
            None => record.encode()?,
            Some((values, nulls)) => {
                self.resolve_edge(key, NamedProperties::Only(nulls.into_keys().collect()))?;
                EdgeRecord::new(values).encode()?
            }
        };
        self.edges_fwd
            .push(BatchOp::Put(key.encode_fwd()?, encoded));
        self.edges_rev
            .push(BatchOp::Put(key.encode_rev()?, Vec::new()));
        Ok(())
    }

    /// Delete an edge if present, from both edge maps.
    pub fn delete_edge(&mut self, key: &EdgeKey) -> Result<(), GraphError> {
        self.edges_fwd.push(BatchOp::Delete(key.encode_fwd()?));
        self.edges_rev.push(BatchOp::Delete(key.encode_rev()?));
        Ok(())
    }

    /// Insert or replace a schema entry. A relationship type with a required
    /// property is refused, since nothing enforces one (ADR-0121). Saving
    /// refuses a label that is new or changed and gives a key property no type
    /// (ADR-0136).
    pub fn put_schema(&mut self, entry: &SchemaEntry) -> Result<(), GraphError> {
        if let SchemaEntry::RelType { name, def } = entry {
            crate::constraints::check_rel_type_def(name, def)?;
        }
        if let SchemaEntry::Label { name, .. } = entry {
            self.declared.insert(name.clone());
        }
        self.put_stored_schema(entry);
        Ok(())
    }

    /// As [`put_schema`](Self::put_schema), for a definition made from stored
    /// ones, which may have a required property on a relationship type, or a
    /// label's key property with no type.
    pub(crate) fn put_stored_schema(&mut self, entry: &SchemaEntry) {
        self.schema
            .push(BatchOp::Put(entry.map_key(), entry.encode_value()));
    }

    /// Stage removal of the schema entry with map key `map_key` (e.g.
    /// [`SchemaEntry::rel_type_key`]). Used by the relationship-type rename
    /// to drop the old-named entry (acetone-lwv2); a Delete of an absent key
    /// is a harmless no-op at apply time.
    fn delete_schema_entry(&mut self, map_key: &[u8]) {
        self.schema.push(BatchOp::Delete(map_key.to_vec()));
    }

    /// Whether any mutations are staged.
    pub fn is_dirty(&self) -> bool {
        !(self.schema.is_empty()
            && self.nodes.is_empty()
            && self.edges_fwd.is_empty()
            && self.edges_rev.is_empty()
            && self.named.is_empty())
    }

    /// Hold the staged writes to the declared keys (ADR-0094), and show them to
    /// `checker` for the rest. Only the last write of each key counts there,
    /// since it is what the save leaves.
    ///
    /// They are read by reference before they are used up, so a large batch
    /// costs no second copy.
    fn check_staged(
        &self,
        defs: &Definitions,
        checker: &mut Checker<'_>,
    ) -> Result<(), GraphError> {
        // No label is declared: nothing to enforce, and no record decoding.
        if !defs.labels.is_empty() {
            // A null removes a property, and a key property cannot be removed.
            for (node, nulls) in &self.nulled {
                if let Some(def) = defs.labels.get(node.label())
                    && let Some(why) = crate::constraints::key_contradiction(node, nulls, def)
                {
                    return Err(GraphError::NodeContradictsKey(why));
                }
            }
            let last = last_ops(&self.nodes);
            for (at, op) in self.nodes.iter().enumerate() {
                let BatchOp::Put(key, value) = op else {
                    continue;
                };
                let node = NodeKey::decode(key)?;
                let def = defs.labels.get(node.label());
                if def.is_none()
                    && !NodeRecord::decode_secondary_labels(value)?
                        .iter()
                        .any(|label| defs.labels.contains_key(label))
                {
                    continue;
                }
                let record = NodeRecord::decode(value)?;
                if let Some(def) = def
                    && let Some(why) = crate::constraints::key_contradiction(&node, &record, def)
                {
                    return Err(GraphError::NodeContradictsKey(why));
                }
                if last[key.as_slice()] == at {
                    checker.node(key, &node, &record, true);
                }
            }
        }
        let judged = |def: &RelTypeDef| !def.types().is_empty() || def.discriminator().is_some();
        if defs.rel_types.values().any(judged) {
            let stored = self
                .manifest
                .edges_fwd
                .to_root(self.manifest.chunk_params)?;
            let last = last_ops(&self.edges_fwd);
            for (at, op) in self.edges_fwd.iter().enumerate() {
                let BatchOp::Put(key, value) = op else {
                    continue;
                };
                if last[key.as_slice()] != at {
                    continue;
                }
                let edge = EdgeKey::decode_fwd(key)?;
                if !defs.rel_types.get(edge.rtype()).is_some_and(judged) {
                    continue;
                }
                // The discriminator is in the key, so one that was stored
                // without it can only be changed by adding another. Changing
                // its properties, or moving it, is not what left it out.
                let added = matches!(edge.disc(), acetone_model::Value::Null)
                    && !self.moved.contains(key)
                    && acetone_prolly::get(&self.repo.store, &stored, key)?.is_none();
                checker.edge(&edge, &EdgeRecord::decode(value)?, true, added);
            }
        }
        Ok(())
    }

    /// The graphs whose entries this transaction may write as they are, whatever
    /// their size (ADR-0137): the workspace's, and the two sides of a merge in
    /// progress.
    fn held_manifests(&self) -> Result<Vec<Manifest>, GraphError> {
        let mut held = vec![self.manifest.clone()];
        if let Some(theirs) = self.repo.merge_head()? {
            for side in [self.repo.merge_ours()?, theirs] {
                held.push(self.repo.manifest_at_commit(&side)?);
            }
        }
        Ok(held)
    }

    /// Refuse a write to `map` whose key or value is over the size limit
    /// (ADR-0137), unless what it writes is stored already. Only the last write
    /// of each key counts. `schema` gives a key's properties their names.
    ///
    /// Taking a side of a conflict puts that side's values beside what the merge
    /// took from the other, so it has a merge's rule: a value no larger than one
    /// stored is let through.
    fn check_sizes(
        &self,
        map: ConflictMap,
        ops: &[BatchOp],
        schema: &MapRoot,
    ) -> Result<(), GraphError> {
        let is_large = |op: &BatchOp| match op {
            BatchOp::Put(key, value) => crate::sizes::is_large(key, value),
            BatchOp::Delete(_) => false,
        };
        if !ops.iter().any(is_large) {
            return Ok(());
        }
        let last = last_ops(ops);
        let held = self.held_manifests()?;
        let schema = schema.to_root(self.manifest.chunk_params)?;
        let defs = Definitions::of(crate::merge::schema_entries(&self.repo.store, &schema)?);
        for (at, op) in ops.iter().enumerate() {
            let BatchOp::Put(key, value) = op else {
                continue;
            };
            if last[key.as_slice()] != at || !is_large(op) {
                continue;
            }
            let mut has_key = false;
            let mut has_value = false;
            for manifest in &held {
                let root = map.of(manifest).to_root(manifest.chunk_params)?;
                if let Some(stored) = acetone_prolly::get(&self.repo.store, &root, key)? {
                    has_key = true;
                    has_value |= stored[..] == value[..]
                        || (self.takes_a_side && value.len() <= stored.len());
                }
            }
            if !has_key && let Some(refusal) = crate::sizes::large_key(map, key, value, &defs)? {
                return Err(refusal.into());
            }
            if !has_value && let Some(refusal) = crate::sizes::large_value(map, key, value)? {
                return Err(refusal.into());
            }
        }
        Ok(())
    }

    /// Refuse a write that gives a node a secondary label whose entry in the map
    /// of them is over the size limit, unless the node has that label already
    /// ([`check_sizes`](Self::check_sizes)).
    fn check_label_sizes(&self, schema: &MapRoot) -> Result<(), GraphError> {
        let store = &self.repo.store;
        let last = last_ops(&self.nodes);
        for (at, op) in self.nodes.iter().enumerate() {
            let BatchOp::Put(key, value) = op else {
                continue;
            };
            // Text takes at most twice its length and ten bytes in a key, so this
            // rules out every node of ordinary size unread.
            if key.len() + 2 * value.len() + 10 <= acetone_model::MAX_ENTRY_KEY_BYTES
                || last[key.as_slice()] != at
            {
                continue;
            }
            for label in NodeRecord::decode_secondary_labels(value)? {
                let entry = crate::secondary::entry_key(&label, key);
                if !crate::sizes::is_large(&entry, &[]) {
                    continue;
                }
                let mut held = false;
                for manifest in self.held_manifests()? {
                    let nodes = manifest.nodes.to_root(manifest.chunk_params)?;
                    if let Some(record) = acetone_prolly::get(store, &nodes, key)? {
                        // A damaged record holds nothing.
                        held |= NodeRecord::decode_secondary_labels(&record)
                            .is_ok_and(|labels| labels.contains(&label));
                    }
                }
                if !held {
                    let schema = schema.to_root(self.manifest.chunk_params)?;
                    let defs = Definitions::of(crate::merge::schema_entries(store, &schema)?);
                    let node = NodeKey::decode(key)?;
                    return Err(
                        crate::sizes::large_label_entry(label, node, entry.len(), &defs).into(),
                    );
                }
            }
        }
        Ok(())
    }

    /// Store floats where `schema` declares them: put every staged integer in a
    /// float property or key column in its stored form (ADR-0116).
    ///
    /// Taking a side of a conflict is left alone: it restores what a branch
    /// holds, under the keys that branch gave.
    fn settle_floats(&mut self, schema: &MapRoot) -> Result<(), GraphError> {
        if self.takes_a_side || (self.nodes.is_empty() && self.edges_fwd.is_empty()) {
            return Ok(());
        }
        let store = &self.repo.store;
        let params = self.manifest.chunk_params;
        let mut entries = Vec::new();
        for item in acetone_prolly::scan(store, &schema.to_root(params)?, ..)? {
            let (key, value) = item?;
            entries.push(SchemaEntry::decode(&key, &value)?);
        }
        let Some(declared) = crate::floats::Declared::of(entries) else {
            return Ok(());
        };
        let nodes_root = self.manifest.nodes.to_root(params)?;
        let edges_root = self.manifest.edges_fwd.to_root(params)?;
        let node_stored = |key: &[u8]| Ok(acetone_prolly::get(store, &nodes_root, key)?.is_some());
        let edge_stored = |key: &[u8]| Ok(acetone_prolly::get(store, &edges_root, key)?.is_some());

        let nodes = crate::floats::settle_nodes(&declared, &node_stored, &mut self.nodes)?;
        let after: HashMap<&[u8], bool> = self
            .nodes
            .iter()
            .map(|op| (batch_op_key(op), matches!(op, BatchOp::Put(..))))
            .collect();
        let there = crate::floats::NodeThere {
            after: &|key| match after.get(key) {
                Some(there) => Ok(*there),
                None => node_stored(key),
            },
            before: &|key| Ok(after.contains_key(key) || node_stored(key)?),
        };
        let edges = crate::floats::settle_edges(
            &declared,
            &edge_stored,
            &there,
            &self.moved,
            &mut self.edges_fwd,
        )?;
        if !edges.is_empty() {
            self.edges_rev = self
                .edges_fwd
                .iter()
                .map(|op| {
                    let rev = EdgeKey::decode_fwd(batch_op_key(op))?.encode_rev()?;
                    Ok(match op {
                        BatchOp::Put(..) => BatchOp::Put(rev, Vec::new()),
                        BatchOp::Delete(_) => BatchOp::Delete(rev),
                    })
                })
                .collect::<Result<_, GraphError>>()?;
        }
        for (map, key, _) in &mut self.named {
            let renamed = match map {
                ConflictMap::Nodes => &nodes,
                ConflictMap::Edges => &edges,
                ConflictMap::Schema => continue,
            };
            if let Some(settled) = renamed.get(key) {
                *key = settled.clone();
            }
        }
        Ok(())
    }

    /// Apply staged ops to one map, returning the new root and the
    /// `(new_chunk, predecessor)` base hints the splice discovered — recorded
    /// for a later `gc` so rewritten chunks delta against their predecessors
    /// (ADR-0011). The root is identical to a plain `apply_batch`.
    fn apply_map(
        store: &GitStore,
        params: ChunkParams,
        root: &MapRoot,
        ops: Vec<BatchOp>,
    ) -> Result<MapRoot, GraphError> {
        if ops.is_empty() {
            return Ok(*root);
        }
        let root = root.to_root(params)?;
        // Record the `(new_chunk, predecessor)` base hints the splice discovers
        // (a local sidecar, never transferred) so a later `gc` deltas rewritten
        // chunks against their predecessors (ADR-0011). The root is identical to
        // a plain `apply_batch`; losing hints only makes gc store more whole.
        let (new_root, hints) = acetone_prolly::apply_batch_recording(store, &root, ops)?;
        // Best-effort: the hints are a local gc optimisation, so a failed write
        // to the sidecar must never fail an otherwise-valid commit — losing
        // them only makes a later gc store more objects whole.
        if !hints.is_empty() {
            let _ = store.record_base_hints(&hints);
        }
        Ok(MapRoot::from_root(&new_root))
    }

    /// The map of secondary labels with `ops` applied. One that is not recorded
    /// is left so: [`Self::persist_manifest`] makes it, if there is a change to
    /// persist.
    fn apply_labels(&self, ops: Vec<BatchOp>) -> Result<LabelMap, GraphError> {
        let labels = self.manifest.secondary_labels;
        if ops.is_empty() || labels == LabelMap::Unrecorded {
            return Ok(labels);
        }
        let store = &self.repo.store;
        let params = self.manifest.chunk_params;
        let root = match labels.root() {
            Some(root) => *root,
            None => MapRoot::from_root(&acetone_prolly::empty(store, params)?),
        };
        let root = Self::apply_map(store, params, &root, ops)?.to_root(params)?;
        crate::secondary::of_root(store, &root)
    }

    /// Apply the staged mutations: new map roots, new manifest chunk,
    /// atomic workspace advance (compare-and-swap against the manifest
    /// this transaction loaded). Returns the new manifest.
    ///
    /// The workspace advance goes through the store's ref writer lock
    /// (`acetone-refs.lock`) like every other acetone ref update — with one
    /// deliberate exception: a save whose staged operations net to **no
    /// manifest change** (manifests are content-addressed, so re-applying
    /// already-present values reproduces the identical hash) performs no ref
    /// update at all, and therefore succeeds even when a stale lock would
    /// block a real advance (acetone-3gy). See [`Transaction::save`]'s
    /// pinning tests in `tests/suite/repository.rs`.
    ///
    /// A save is refused, with [`GraphError::Constraints`], if the state it
    /// would leave breaches a constraint that the schema declares and this
    /// transaction is what breaches it: it wrote the node or relationship, or
    /// it newly declares the constraint (ADR-0129). A breach that was there
    /// before does not stop an unrelated write.
    pub fn save(mut self) -> Result<Manifest, GraphError> {
        self.save_in_place()?;
        Ok(self.manifest)
    }

    /// As [`save`](Self::save), but without judging required properties,
    /// `UNIQUE` and missing discriminators. It is for a caller that judges a
    /// series of saves once, at its end, as import does (ADR-0110), and for
    /// building or mending a graph that breaches them; `fsck` lists what is
    /// left.
    ///
    /// Everything that a read relies on is enforced still: declared types,
    /// declared keys, and that a relationship has both its nodes.
    pub fn save_unchecked(mut self) -> Result<Manifest, GraphError> {
        self.unchecked = true;
        self.save_in_place()?;
        Ok(self.manifest)
    }

    /// Give up a save, with [`GraphError::DeadlinePassed`], if `deadline`
    /// passes while it compares the writes with the stored graph, or while it
    /// or a commit makes the map of secondary labels that a version-1 graph
    /// lacks, or judges every node against its declared types and key (ADR-0141).
    pub fn set_deadline(&mut self, deadline: Option<std::time::Instant>) {
        self.deadline = deadline;
    }

    fn save_in_place(&mut self) -> Result<(), GraphError> {
        if !self.is_dirty() {
            return Ok(());
        }
        // A conflicts map without MERGE_HEAD is a half-aborted merge (an
        // interrupted `abort_merge`, acetone-d5is.11). A write here would
        // let `clear_written` reduce the map, possibly to `None`, and the
        // merge's content would then commit as ordinary work. Refuse every
        // write until `merge --abort` finishes the abort.
        if self.manifest.conflicts.is_some() && self.repo.merge_head()?.is_none() {
            return Err(GraphError::MergeState(
                "an interrupted merge or merge abort left conflicts without MERGE_HEAD: run `merge --abort` to finish backing out",
            ));
        }
        let store = &self.repo.store;
        let params = self.manifest.chunk_params;
        // The schema map is applied first and on its own, so that what follows
        // sees THIS transaction's schema changes (declaring a type and writing
        // conforming values in one save must succeed).
        let schema_changed = !self.schema.is_empty();
        let schema_ops = std::mem::take(&mut self.schema);
        self.check_sizes(ConflictMap::Schema, &schema_ops, &self.manifest.schema)?;
        let new_schema = Self::apply_map(store, params, &self.manifest.schema, schema_ops.clone())?;
        // Before anything reads the staged keys: this may change them.
        self.settle_floats(&new_schema)?;
        // `edges_rev` has the keys of `edges_fwd`, in another order.
        self.check_sizes(ConflictMap::Nodes, &self.nodes, &new_schema)?;
        self.check_label_sizes(&new_schema)?;
        self.check_sizes(ConflictMap::Edges, &self.edges_fwd, &new_schema)?;
        // Captured before the staged node ops are consumed below, for derived
        // index maintenance (spec §3.3): the pre-transaction `nodes` root, the
        // node keys written this save, the pre-transaction index roots, and
        // whether the schema changed (a new index may have been declared).
        let base_nodes = self.manifest.nodes;
        let base_indexes = self.manifest.indexes.clone();
        let touched_nodes: Vec<Vec<u8>> = self
            .nodes
            .iter()
            .map(|op| batch_op_key(op).to_vec())
            .collect();
        let base_edges = self.manifest.edges_fwd;
        let touched_edges: Vec<Vec<u8>> = self
            .edges_fwd
            .iter()
            .map(|op| batch_op_key(op).to_vec())
            .collect();
        // By-write conflict resolution (spec §6, acetone-14c.4c): while a merge
        // is in progress, writing a conflicted property resolves it. Collect
        // what this save writes (before the ops are consumed) so the
        // conflicts map can be reduced by it below.
        let named = std::mem::take(&mut self.named);
        let mut written = WrittenKeys::default();
        if self.manifest.conflicts.is_some() {
            written.add_ops(ConflictMap::Schema, &schema_ops)?;
            written.add_ops(ConflictMap::Nodes, &self.nodes)?;
            written.add_ops(ConflictMap::Edges, &self.edges_fwd)?;
            for (map, key, properties) in &named {
                written.add_named(*map, key, properties);
            }
        }
        let conflicts = match self.manifest.conflicts {
            Some(root) if !written.is_empty() => {
                crate::conflicts::clear_written(store, &root.to_root(params)?, &written)?
                    .map(|r| MapRoot::from_root(&r))
            }
            other => other,
        };
        // For the referential-integrity check (ADR-0028), captured before the
        // staged ops are consumed below: forward-edge keys added, and node keys
        // deleted, this transaction. An edge deleted again after it was added
        // is not in the result, so only a key whose last op is a put counts.
        let last_op: HashMap<&[u8], bool> = self
            .edges_fwd
            .iter()
            .map(|op| match op {
                BatchOp::Put(k, _) => (k.as_slice(), true),
                BatchOp::Delete(k) => (k.as_slice(), false),
            })
            .collect();
        let put_edge_keys: Vec<Vec<u8>> = self
            .edges_fwd
            .iter()
            .filter_map(|op| match op {
                BatchOp::Put(k, _) if last_op[k.as_slice()] => Some(k.clone()),
                _ => None,
            })
            .collect();
        let deleted_node_keys: Vec<Vec<u8>> = self
            .nodes
            .iter()
            .filter_map(|op| match op {
                BatchOp::Delete(k) => Some(k.clone()),
                BatchOp::Put(..) => None,
            })
            .collect();
        // Constraints are enforced HERE, at the one point every writer and
        // every declaration passes through, and under the writer lock
        // (ADR-0129). Reads rely on it: `cypher/exec/store_source.rs`
        // probe_value serves a raw string index probe because the declared
        // type says it may, so one unchecked writer would be enough to make a
        // seek return fewer rows than the equivalent scan (ADR-0066).
        //
        // What the save writes is judged first, while it is at hand. What it
        // must be compared with is read below, from the state it makes.
        let writes = !(self.nodes.is_empty() && self.edges_fwd.is_empty());
        let read_schema = |schema: &MapRoot| -> Result<Definitions, GraphError> {
            let root = schema.to_root(params)?;
            Ok(Definitions::of(crate::merge::schema_entries(store, &root)?))
        };
        let (before, defs) = if schema_changed || writes {
            let defs = read_schema(&new_schema)?;
            let before = if schema_changed {
                read_schema(&self.manifest.schema)?
            } else {
                defs.clone()
            };
            (before, defs)
        } else {
            Default::default()
        };
        let label_ops = crate::secondary::changes(store, &self.manifest, &self.nodes)?;
        let mut checker = Checker::for_save(&defs, &before, self.takes_a_side || self.unchecked);
        self.check_staged(&defs, &mut checker)?;
        let mut manifest = Manifest {
            chunk_params: params,
            schema: new_schema,
            nodes: Self::apply_map(
                store,
                params,
                &self.manifest.nodes,
                std::mem::take(&mut self.nodes),
            )?,
            edges_fwd: Self::apply_map(
                store,
                params,
                &self.manifest.edges_fwd,
                std::mem::take(&mut self.edges_fwd),
            )?,
            edges_rev: Self::apply_map(
                store,
                params,
                &self.manifest.edges_rev,
                std::mem::take(&mut self.edges_rev),
            )?,
            indexes: base_indexes.clone(),
            conflicts,
            mistyped_labels: self.manifest.mistyped_labels.clone(),
            secondary_labels: self.apply_labels(label_ops)?,
        };
        // Guard node identity (Invariant #3): a schema change must not alter a
        // label's key tuple while nodes bearing that label already exist — that
        // would orphan every existing node's key from the schema. Such a change
        // needs an explicit `migrate`, not a redeclare.
        let mut first_declared = BTreeSet::new();
        if schema_changed {
            let old_entries = Snapshot::new(store, self.manifest.clone()).schema_entries()?;
            let after = Snapshot::new(store, manifest.clone());
            let new_entries = after.schema_entries()?;
            for (name, def) in &defs.labels {
                let had = before.labels.get(name);
                if had == Some(def) {
                    continue;
                }
                if self.declared.contains(name) {
                    after.check_key_types(name, def)?;
                }
                if !self.takes_a_side {
                    crate::key_types::check_one_identity(&after, name, had, def)?;
                }
            }
            let old_keys = crate::index::schema_index_info(&old_entries).1;
            let new_keys = crate::index::schema_index_info(&new_entries).1;
            check_label_key_stability(store, params, &base_nodes, &old_keys, &new_keys)?;
            first_declared = check_first_key_declarations(
                store,
                params,
                &base_nodes,
                &manifest.nodes,
                &old_keys,
                &new_entries,
            )?;
            check_rel_disc_stability(
                store,
                params,
                &base_edges,
                &manifest.edges_fwd,
                &old_entries,
                &new_entries,
            )?;
        }
        // Maintain the derived `idx/<name>` maps (spec §3.3, Invariant #5).
        // Skipped entirely when no index exists and the schema is unchanged, so
        // the common index-free write path costs nothing.
        if !base_indexes.is_empty() || schema_changed {
            let entries = Snapshot::new(store, manifest.clone()).schema_entries()?;
            let (index_defs, label_keys) = crate::index::schema_index_info(&entries);
            // On a schema change an index's *definition* may have changed
            // (redeclaration under the same name). Incrementally deltaing the new
            // definition onto the map built for the old one leaves stale/wrong
            // entries, so a redefined index must be rebuilt from scratch: drop
            // its base root, which sends `maintain` down the full-build path.
            // So must an index on a property that a first key declaration moved
            // from the record to the key, for nodes this save did not touch.
            // Other indexes keep their base root and stay cheap-incremental.
            // (Only possible on a schema change, so the common path is
            // untouched.)
            let base_for_maintain = if schema_changed {
                let old_entries = Snapshot::new(store, self.manifest.clone()).schema_entries()?;
                let old_defs: BTreeMap<String, IndexDef> =
                    crate::index::schema_index_info(&old_entries)
                        .0
                        .into_iter()
                        .collect();
                let new_defs: BTreeMap<String, IndexDef> = index_defs.iter().cloned().collect();
                let rekeyed: BTreeSet<&String> = first_declared
                    .iter()
                    .filter_map(|label| label_keys.get(label))
                    .flatten()
                    .collect();
                base_indexes
                    .iter()
                    .filter(|(name, _)| old_defs.get(*name) == new_defs.get(*name))
                    .filter(|(name, _)| {
                        old_defs.get(*name).is_some_and(|def| {
                            !def.properties().iter().any(|p| rekeyed.contains(p))
                        })
                    })
                    .map(|(k, v)| (k.clone(), *v))
                    .collect()
            } else {
                base_indexes.clone()
            };
            let held = std::cell::OnceCell::new();
            let stored = |name: &str, key: &[u8]| {
                let held = match held.get() {
                    Some(held) => held,
                    None => {
                        let read = self.held_manifests()?;
                        held.get_or_init(|| read)
                    }
                };
                let held: Vec<&Manifest> = held.iter().collect();
                crate::sizes::has_index_entry(store, &held, name, key)
            };
            manifest.indexes = crate::index::maintain(
                store,
                params,
                &base_nodes,
                &manifest.nodes,
                &touched_nodes,
                &base_for_maintain,
                &index_defs,
                &label_keys,
                &stored,
            )?;
        }
        // The constraints again, for what the writes and the new declarations
        // meet in the rest of the graph. After the indexes, which serve UNIQUE.
        checker.check_stored(
            store,
            &manifest,
            &touched_nodes.into_iter().collect(),
            &touched_edges.into_iter().collect(),
            self.deadline,
        )?;
        let violations = checker.finish()?;
        if !violations.is_empty() {
            return Err(GraphError::Constraints(ConstraintViolations(violations)));
        }
        // Referential integrity (ADR-0028): reject before the workspace CAS
        // advances if this transaction would leave any edge without an endpoint
        // node — an edge put whose endpoint is absent, or a node deleted while
        // an edge still references it. Taking a side of every conflict is let
        // through: the merge is still in progress, `Repository::conflicts` lists
        // the edge, and completion refuses it.
        if !self.takes_a_side && !(put_edge_keys.is_empty() && deleted_node_keys.is_empty()) {
            check_referential_integrity(
                store,
                params,
                &manifest.nodes,
                &manifest.edges_fwd,
                &manifest.edges_rev,
                &put_edge_keys,
                &deleted_node_keys,
            )?;
        }
        // What passed the checks above contradicts no declared type and no key,
        // taking a side included, so a list of the labels that a node contradicts
        // can only shrink (ADR-0141, ADR-0142).
        let changed =
            manifest.nodes != self.manifest.nodes || manifest.schema != self.manifest.schema;
        if changed && !manifest.mistyped_labels.is_empty() {
            manifest = crate::mistyped::judged(store, manifest, self.deadline)?;
        }
        self.persist_manifest(manifest)
    }

    /// Write a new manifest chunk and atomically advance the workspace ref to a
    /// fresh tree anchoring its chunk set (compare-and-swap against the tree
    /// this transaction loaded). Updates the transaction's base state.
    ///
    /// The advance is skipped when the manifest is unchanged and the ref
    /// already exists as a tree: no ref update happens, so the store's
    /// `acetone-refs.lock` is never consulted — the no-op fast path pinned by
    /// `stale_refs_lock_does_not_block_a_save_that_changes_nothing`
    /// (acetone-3gy).
    fn persist_manifest(&mut self, manifest: Manifest) -> Result<(), GraphError> {
        let store = &self.repo.store;
        // An unchanged graph keeps the manifest it has, of whatever format
        // version: a save that changes nothing must write nothing.
        let base_bytes = manifest_chunk(store, &self.base_hash)?;
        let base = Manifest::decode(&base_bytes)?;
        if base.is_same_graph(&manifest) {
            return self.advance_workspace(base, base_bytes, self.base_hash);
        }
        let manifest = crate::secondary::recorded(store, manifest, self.deadline)?;
        let bytes = Bytes::from(manifest.encode());
        let hash = store.put(&bytes)?;
        self.advance_workspace(manifest, bytes, hash)
    }

    /// The advance of [`persist_manifest`](Self::persist_manifest), to this very
    /// manifest, which is stored.
    fn advance_workspace(
        &mut self,
        manifest: Manifest,
        manifest_bytes: Bytes,
        new_manifest_hash: Hash,
    ) -> Result<(), GraphError> {
        let store = &self.repo.store;
        // Advance the per-worktree ref to a fresh workspace tree that
        // anchors the new manifest's chunk set (huo). Skip only when the
        // manifest is unchanged *and* the ref already exists as a tree
        // (i.e. not a pending pre-huo/migration write).
        if new_manifest_hash != self.base_hash || self.base_ref_value.is_none() {
            let base = self
                .base_ref_value
                .as_ref()
                .or(start_commit(self.start.as_ref()));
            let anchors = anchor_tree_for(store, &new_manifest_hash, &manifest, base)?;
            let tree =
                store.write_workspace_tree_over(&manifest_bytes, anchors, self.start.as_ref())?;
            self.repo
                .cas_workspace(self.base_ref_value.as_ref(), &tree)?;
            self.base_ref_value = Some(tree);
        }
        self.base_hash = new_manifest_hash;
        self.manifest = manifest;
        Ok(())
    }

    /// Rebuild every derived map of the workspace and persist the result:
    /// each declared index from `nodes`, and `edges_rev` from `edges_fwd`
    /// (spec §3.3, Invariant #5: `reindex` reproduces identical roots). A
    /// no-op — same manifest hash — when they are already right.
    ///
    /// Also anchors the workspace's chunks afresh (ADR-0099).
    ///
    /// Refuses with [`GraphError::MergeInProgress`] while a merge is in
    /// progress.
    pub fn reindex(mut self) -> Result<(), GraphError> {
        if self.repo.workspace_snapshot()?.merge_in_progress() {
            return Err(GraphError::MergeInProgress);
        }
        let store = &self.repo.store;
        let manifest = crate::index::rebuild_derived(store, self.manifest.clone())?;
        let manifest = crate::mistyped::judged(store, manifest, None)?;
        self.persist_manifest(manifest)?;
        self.rebuild_anchors()
    }

    /// Anchor the workspace's chunks afresh. A save changes the anchors it
    /// finds, so one that began with an incomplete set would keep it.
    fn rebuild_anchors(&mut self) -> Result<(), GraphError> {
        let store = &self.repo.store;
        let anchors = store.write_anchor_tree(&manifest_chunk_set(store, &self.manifest)?)?;
        let tree = store.write_workspace_tree_over(
            &manifest_chunk(store, &self.base_hash)?,
            anchors,
            self.start.as_ref(),
        )?;
        if self.base_ref_value != Some(tree) {
            self.repo
                .cas_workspace(self.base_ref_value.as_ref(), &tree)?;
            self.base_ref_value = Some(tree);
        }
        Ok(())
    }

    /// Save any staged mutations, then turn the workspace manifest into a
    /// git commit on the current branch and advance the branch ref.
    /// Returns the commit's address.
    ///
    /// Refuses a commit that would record **no change**
    /// ([`GraphError::NothingToCommit`], acetone-k78): after staged writes
    /// apply, the workspace manifest must differ from the checked-out
    /// commit's (or, on an unborn branch, from the blank init state). The
    /// check is manifest-level, so a transaction whose operations net to no
    /// change is refused too. A merge completion (`MERGE_HEAD` set) always
    /// commits — it records two-parent history even when the resolved
    /// content equals ours. A deliberate empty commit is the explicit
    /// opt-in [`commit_allow_empty`](Self::commit_allow_empty).
    ///
    /// The commit anchors the complete chunk set of every map in the
    /// manifest, so the whole version survives `git gc` and travels with
    /// `clone`/`push`/`fetch` (spec §3.5).
    ///
    /// `author` sets the commit's git **author only** (acetone-gid); `None`
    /// is acetone's neutral signature. The committer is always acetone's
    /// neutral identity, whatever the author, as with `git commit --author`.
    /// An identity git cannot store faithfully (empty name, angle brackets,
    /// control characters) fails with `StoreError::InvalidSignature`
    /// (wrapped in [`GraphError::Store`]) **before** any staged write is
    /// applied, so a refused commit leaves the workspace as it was. So does
    /// a message that is empty or sets an `Acetone-…` trailer.
    pub fn commit(
        self,
        message: &str,
        trailers: &[(String, String)],
        author: Option<Signature>,
    ) -> Result<Hash, GraphError> {
        self.commit_impl(message, trailers, author, false)
    }

    /// Like [`commit`](Self::commit), but permits a commit that records no
    /// change — a deliberate empty commit (a marker, a CI convention), the
    /// analogue of `git commit --allow-empty`. Everything else is identical:
    /// same anchoring, same merge-completion semantics, same branch advance,
    /// and the same authorship rule: `author` is the author only, the
    /// committer is always acetone's neutral identity, and an invalid
    /// identity fails with `StoreError::InvalidSignature` before any staged
    /// write is applied.
    pub fn commit_allow_empty(
        self,
        message: &str,
        trailers: &[(String, String)],
        author: Option<Signature>,
    ) -> Result<Hash, GraphError> {
        self.commit_impl(message, trailers, author, true)
    }

    fn commit_impl(
        mut self,
        message: &str,
        trailers: &[(String, String)],
        author: Option<Signature>,
        allow_empty: bool,
    ) -> Result<Hash, GraphError> {
        let repo = self.repo;
        // A caller-supplied author git cannot store faithfully is refused
        // before anything is applied (acetone-gid), not at the object write.
        if let Some(author) = &author {
            author.validate()?;
        }
        // So is a message or trailer the commit cannot carry.
        acetone_store::validate_message(message, trailers)?;
        // Committing advances a branch, so a detached-HEAD worktree cannot
        // commit. Resolve the branch *before* applying staged writes, so a
        // detached commit fails cleanly (`NoCurrentBranch`) without partially
        // mutating the workspace (acetone-cm9 review).
        let branch = repo.current_branch()?.ok_or(GraphError::NoCurrentBranch)?;
        // Defence in depth (acetone-093, Gate D freeze audit): chunking
        // parameters are fixed at init (spec §3.2) and propagate through
        // every manifest, so this commit's params must equal its parent's.
        // Checked before applying staged writes, so a mismatched
        // transaction fails cleanly without mutating the workspace. The
        // first commit on an unborn branch has no parent to agree with.
        let parent = repo.store.read_ref(&branch)?;
        // The workspace's changes are changes to the commit it started from.
        // On any other tip the commit would undo what others changed, so the
        // branch must still be there (ADR-0089).
        let tip = parent.map_or(WorkspaceStart::Unborn, WorkspaceStart::Commit);
        if let Some(start) = self.start
            && start != tip
        {
            let commit = |at: WorkspaceStart| match at {
                WorkspaceStart::Commit(hash) => Some(hash),
                WorkspaceStart::Unborn => None,
            };
            return Err(GraphError::BranchMoved {
                name: repo
                    .namespace
                    .branch_name(&branch)
                    .unwrap_or(&branch)
                    .to_owned(),
                started_from: commit(start),
                tip: commit(tip),
                merging: repo.merge_head()?.is_some() || self.manifest.conflicts.is_some(),
            });
        }
        if let Some(parent) = parent {
            let parent_params = repo.manifest_at_commit(&parent)?.chunk_params;
            if parent_params != self.manifest.chunk_params {
                return Err(GraphError::ChunkParamsMismatch {
                    expected: render_chunk_params(parent_params),
                    actual: render_chunk_params(self.manifest.chunk_params),
                });
            }
        }
        // A merge in progress (MERGE_HEAD set) completes here: the commit gets
        // `theirs` as a second parent (spec §6). It may only complete once
        // every conflict is resolved. Apply staged writes first, so a write
        // that resolves the last conflict in this same transaction is seen
        // (14c.4c) before the unresolved-conflicts check.
        let merge_head = repo.merge_head()?;
        self.save_in_place()?;

        // Defensive (acetone-mws, m2): a MERGE_HEAD already in the branch tip's
        // history is stale — a prior completion whose `delete_ref` failed. (The
        // tip is what the workspace started from, or this refused above, and no
        // merge starts from a commit that has `theirs` already.) Do not add it
        // as a second parent; clear it and commit as an ordinary
        // single-parent commit.
        let merge_head = match (merge_head, parent) {
            (Some(theirs), Some(tip)) if repo.is_ancestor(&theirs, &tip)? => {
                repo.delete_merge_head()?;
                None
            }
            (mh, _) => mh,
        };

        if let Some(theirs) = merge_head {
            // Completing a genuine merge. Every cell conflict must be resolved
            // (each resolving write clears its entry via `clear_written`); a
            // remaining cell entry means unresolved work. Graph-violation entries
            // are never cleared by a write — they are resolved by repairing the
            // graph, and cleared here once the resolved graph re-validates.
            let unresolved_cells = match self.manifest.conflicts {
                Some(root) => !crate::conflicts::read_entries(
                    &repo.store,
                    &root.to_root(self.manifest.chunk_params)?,
                )?
                .cells
                .is_empty(),
                None => false,
            };
            if unresolved_cells {
                return Err(GraphError::MergeState(
                    "cannot commit: unresolved merge conflicts remain — resolve them first",
                ));
            }
            // Re-validate the resolved graph against the merge base
            // (acetone-mws / acetone-36y): a resolution can itself introduce a
            // dangling edge, drop a required property, or create a UNIQUE
            // collision, none of which may be committed. A completing merge
            // always has a branch tip and a base (the branch is frozen at `ours`
            // for the whole merge); their absence means a corrupt or injected
            // MERGE_HEAD, so refuse rather than commit an unrelated history
            // unchecked.
            let tip = parent.ok_or(GraphError::MergeState(
                "merge in progress but the branch is unborn",
            ))?;
            let base = repo
                .merge_base(&tip, &theirs)?
                .ok_or_else(|| GraphError::NoMergeBase {
                    ours: tip.to_hex(),
                    theirs: theirs.to_hex(),
                })?;
            let base_manifest = repo.manifest_at_commit(&base)?;
            let ours_manifest = repo.manifest_at_commit(&tip)?;
            let theirs_manifest = repo.manifest_at_commit(&theirs)?;
            let violations = crate::merge::validate_merged(
                &repo.store,
                &base_manifest,
                &ours_manifest,
                &theirs_manifest,
                &self.manifest,
            )?;
            if !violations.is_empty() {
                // Name each violation (bounded) rather than refusing
                // anonymously — the operator must learn *which* edge dangles
                // or *which* constraint broke from the refusal itself, not
                // from fsck (acetone-jm8). The same records are available as
                // data via `Repository::conflicts`.
                return Err(GraphError::MergeViolations(violations));
            }
            // Clean: drop any advisory graph-violation entries so the completed
            // manifest carries no conflicts map.
            if self.manifest.conflicts.is_some() {
                self.manifest.conflicts = None;
                self.persist_manifest(self.manifest.clone())?;
            }
        } else if self.manifest.conflicts.is_some() {
            // No merge in progress, yet the workspace still holds a conflicts
            // map: a wedged merge-in-progress workspace with no MERGE_HEAD.
            return Err(GraphError::MergeInProgress);
        }

        // No-change guard (acetone-k78): an ordinary commit must record a
        // change. Manifest-level, evaluated after the staged writes applied
        // (`base_hash` is the post-save workspace manifest hash), so staged
        // operations that net to nothing are refused too. Merge completions
        // (merge_head above) are exempt: they record two-parent history.
        if !allow_empty && merge_head.is_none() {
            let unchanged = match &parent {
                Some(tip) => same_graph(
                    &repo.store,
                    &repo.commit_manifest_hash(tip)?,
                    &self.base_hash,
                ),
                None => is_blank(&repo.store, &self.manifest)?,
            };
            if unchanged {
                return Err(GraphError::NothingToCommit);
            }
        }

        // Every new commit is in the current format version, which records the
        // secondary labels and those that a node contradicts. The workspace
        // moves to it too, or its readers would go on working both out.
        let manifest =
            crate::secondary::recorded(&repo.store, self.manifest.clone(), self.deadline)?;
        if manifest != self.manifest {
            let bytes = Bytes::from(manifest.encode());
            let hash = repo.store.put(&bytes)?;
            self.advance_workspace(manifest, bytes, hash)?;
        }
        let manifest = &self.manifest;
        let manifest_bytes = manifest.encode();
        let manifest_hash = self.base_hash;
        // The workspace mostly anchors this very manifest, unless there is none
        // yet and the workspace is the branch tip.
        let base = self.base_ref_value.as_ref().or(parent.as_ref());
        let anchors = anchor_tree_for(&repo.store, &manifest_hash, manifest, base)?;
        // `ours` (the branch tip) first; a completing merge adds `theirs`.
        let mut parents: Vec<Hash> = parent.into_iter().collect();
        if let Some(theirs) = merge_head {
            parents.push(theirs);
        }

        let mut new_commit = NewCommit::new(&manifest_bytes, COMMIT_README, message);
        new_commit.trailers = trailers;
        new_commit.parents = &parents;
        new_commit.anchor_tree = anchors;
        if let Some(author) = author {
            new_commit.author = author;
        }
        let commit_id = repo.store.create_commit(&new_commit)?;

        match repo.store.write_ref(&branch, parents.first(), &commit_id) {
            Ok(()) => {
                // The merge is complete: clear MERGE_HEAD so the next commit
                // is an ordinary single-parent one.
                if merge_head.is_some() {
                    repo.delete_merge_head()?;
                }
                repo.restart_workspace_at(&commit_id);
                Ok(commit_id)
            }
            Err(StoreError::CasFailed { .. }) => Err(GraphError::BranchConflict {
                name: branch.clone(),
            }),
            Err(e) => Err(e.into()),
        }
    }

    /// Resolve every cell conflict by taking its value from `source` (the
    /// `ours` or `theirs` manifest), maintaining `edges_rev`, and clear the
    /// merge-in-progress `conflicts` map. Returns the number resolved. Graph
    /// violations cannot be picked a side and must be resolved by ordinary
    /// writes (acetone-14c.4c), so their presence is an error here.
    fn resolve_conflicts_from(&mut self, source: &Manifest) -> Result<usize, GraphError> {
        let params = self.manifest.chunk_params;
        let conflicts_root = self
            .manifest
            .conflicts
            .ok_or(GraphError::MergeState("no conflicts to resolve"))?
            .to_root(params)?;
        let entries = crate::conflicts::read_entries(&self.repo.store, &conflicts_root)?;
        if entries.graph_markers > 0 {
            return Err(GraphError::MergeState(
                "graph-level violations must be resolved by editing the graph, not by picking a side",
            ));
        }

        // Group the per-property conflicts by their `(map, key)`, so a node or
        // edge conflicted on several properties (ADR-0035, cell-wise merge) is
        // rebuilt once. A whole-record conflict (`property == None`) resolves by
        // taking the entire record from `source`; a set of property conflicts
        // resolves by overwriting only those properties on the merged record,
        // preserving the properties that auto-merged.
        let mut by_key: BTreeMap<(ConflictMap, Vec<u8>), Vec<Option<String>>> = BTreeMap::new();
        for conflict in &entries.cells {
            let crate::conflicts::WorkspaceConflict::Cell { map, key, property } = conflict else {
                continue;
            };
            by_key
                .entry((*map, key.clone()))
                .or_default()
                .push(property.clone());
        }

        let mut count = 0;
        for ((map, key), properties) in &by_key {
            count += properties.len();
            let whole_record = properties.iter().any(Option::is_none);
            let source_root = match map {
                ConflictMap::Schema => source.schema,
                ConflictMap::Nodes => source.nodes,
                ConflictMap::Edges => source.edges_fwd,
            }
            .to_root(params)?;

            if whole_record {
                // Existence is disputed (or a schema key): take the whole record
                // from the chosen side — a `Put` if it has one, else a `Delete`.
                let value = acetone_prolly::get(&self.repo.store, &source_root, key)?;
                self.resolve_whole_record(*map, key, value.as_deref())?;
            } else {
                // Overwrite only the conflicted properties on the merged record,
                // taking each value from the chosen side (or dropping it when
                // that side has none — a resolved delete-vs-modify).
                let names: Vec<&str> = properties.iter().filter_map(|p| p.as_deref()).collect();
                self.resolve_properties(*map, key, &source_root, &names)?;
            }
        }
        // The merge is fully resolved: drop the conflicts map. `save_in_place`
        // persists a transaction only when `is_dirty()` (it does not observe a
        // `conflicts` delta on its own), so clearing the map must always
        // co-occur with a staged map op — which it does: every resolved key
        // stages at least one op, so a non-empty conflicts map yields count > 0
        // and a dirty transaction. Guard the invariant a future refactor could
        // break.
        debug_assert!(
            count == 0 || self.is_dirty(),
            "resolving conflicts must stage a write so `conflicts = None` persists"
        );
        self.manifest.conflicts = None;
        self.takes_a_side = true;
        Ok(count)
    }

    /// Resolve a whole-record cell conflict by taking `value` (the chosen
    /// side's encoded record, or `None` to delete) verbatim, mirroring
    /// `edges_rev` for an edge.
    fn resolve_whole_record(
        &mut self,
        map: ConflictMap,
        key: &[u8],
        value: Option<&[u8]>,
    ) -> Result<(), GraphError> {
        let op = match value {
            Some(bytes) => BatchOp::Put(key.to_vec(), bytes.to_vec()),
            None => BatchOp::Delete(key.to_vec()),
        };
        match map {
            ConflictMap::Schema => self.schema.push(op),
            ConflictMap::Nodes => self.nodes.push(op),
            ConflictMap::Edges => {
                self.edges_fwd.push(op);
                // `edges_rev` is derived: mirror the forward change.
                let rev = EdgeKey::decode_fwd(key)?.encode_rev()?;
                self.edges_rev.push(match value {
                    Some(_) => BatchOp::Put(rev, Vec::new()),
                    None => BatchOp::Delete(rev),
                });
            }
        }
        Ok(())
    }

    /// Resolve a set of per-property conflicts on one node/edge: start from the
    /// merged record (its auto-merged properties), overwrite each named property
    /// with the chosen side's value (or drop it when that side lacks it), and
    /// write the record back. The map key — and so the edge's endpoints — is
    /// unchanged, so `edges_rev` needs no update.
    fn resolve_properties(
        &mut self,
        map: ConflictMap,
        key: &[u8],
        source_root: &Root,
        names: &[&str],
    ) -> Result<(), GraphError> {
        let store = &self.repo.store;
        let source_value = acetone_prolly::get(store, source_root, key)?;
        match map {
            ConflictMap::Nodes => {
                let merged_root = self.manifest.nodes.to_root(self.manifest.chunk_params)?;
                let merged = match acetone_prolly::get(store, &merged_root, key)? {
                    Some(bytes) => NodeRecord::decode(&bytes)?,
                    None => NodeRecord::new(Vec::new(), BTreeMap::new()),
                };
                let source = match &source_value {
                    Some(bytes) => Some(NodeRecord::decode(bytes)?),
                    None => None,
                };
                let labels: Vec<String> = merged.secondary_labels().to_vec();
                let mut properties: BTreeMap<String, Value> = merged.properties().clone();
                for name in names {
                    match source
                        .as_ref()
                        .and_then(|s| crate::constraints::held(s.properties(), name))
                    {
                        Some(v) => {
                            properties.insert((*name).to_owned(), v.clone());
                        }
                        None => {
                            properties.remove(*name);
                        }
                    }
                }
                let resolved = NodeRecord::new(labels, properties);
                self.nodes
                    .push(BatchOp::Put(key.to_vec(), resolved.encode()?));
            }
            ConflictMap::Edges => {
                let merged_root = self
                    .manifest
                    .edges_fwd
                    .to_root(self.manifest.chunk_params)?;
                let merged = match acetone_prolly::get(store, &merged_root, key)? {
                    Some(bytes) => EdgeRecord::decode(&bytes)?,
                    None => EdgeRecord::new(BTreeMap::new()),
                };
                let source = match &source_value {
                    Some(bytes) => Some(EdgeRecord::decode(bytes)?),
                    None => None,
                };
                let mut properties: BTreeMap<String, Value> = merged.properties().clone();
                for name in names {
                    match source
                        .as_ref()
                        .and_then(|s| crate::constraints::held(s.properties(), name))
                    {
                        Some(v) => {
                            properties.insert((*name).to_owned(), v.clone());
                        }
                        None => {
                            properties.remove(*name);
                        }
                    }
                }
                let merged = EdgeRecord::new(properties);
                self.edges_fwd
                    .push(BatchOp::Put(key.to_vec(), merged.encode()?));
            }
            // A schema conflict is never per-property (it has `property == None`
            // and is handled as a whole record).
            ConflictMap::Schema => {
                return Err(GraphError::MergeState(
                    "schema conflicts have no per-property form",
                ));
            }
        }
        Ok(())
    }
}

/// `properties` parted into those with a value and those given as null, or
/// `None` if none is null.
fn split_nulls(
    properties: &BTreeMap<String, Value>,
) -> Option<(BTreeMap<String, Value>, BTreeMap<String, Value>)> {
    if !properties.values().any(|value| *value == Value::Null) {
        return None;
    }
    Some(
        properties
            .clone()
            .into_iter()
            .partition(|(_, value)| *value != Value::Null),
    )
}

/// The byte string a bound constrains against, for the inverted-range
/// guard (`None` for an unbounded end).
fn bound_bytes(bound: &Bound<Vec<u8>>) -> Option<&[u8]> {
    match bound {
        Bound::Included(b) | Bound::Excluded(b) => Some(b.as_slice()),
        Bound::Unbounded => None,
    }
}

/// The complete chunk set of a manifest: every chunk of every map root,
/// as sorted anchor list for [`NewCommit::anchors`].
pub(crate) fn manifest_chunk_set(
    store: &GitStore,
    manifest: &Manifest,
) -> Result<Vec<Hash>, GraphError> {
    let params = manifest.chunk_params;
    let mut set = BTreeSet::new();
    let mut add = |map_root: &MapRoot| -> Result<(), GraphError> {
        let root = map_root.to_root(params)?;
        collect_reachable_chunks(store, &root, &mut set)?;
        Ok(())
    };
    add(&manifest.schema)?;
    add(&manifest.nodes)?;
    add(&manifest.edges_fwd)?;
    add(&manifest.edges_rev)?;
    if let Some(labels) = manifest.secondary_labels.root() {
        add(labels)?;
    }
    for map_root in manifest.indexes.values() {
        add(map_root)?;
    }
    if let Some(conflicts) = &manifest.conflicts {
        add(conflicts)?;
    }
    Ok(set.into_iter().collect())
}

/// The anchor tree for `manifest`, whose blob is `manifest_hash`: the tree that
/// anchors its complete chunk set.
///
/// `base` is a commit or workspace tree with most of the same chunks. Its
/// anchors are changed by what differs between the two manifests, so the cost
/// follows the size of the change and not that of the graph (ADR-0099). Without
/// a base, or with one that turns out to be damaged or to anchor something
/// other than its manifest's chunks, the whole graph is walked.
fn anchor_tree_for(
    store: &GitStore,
    manifest_hash: &Hash,
    manifest: &Manifest,
    base: Option<&Hash>,
) -> Result<Option<AnchorTree>, GraphError> {
    if let Some(base) = base
        && let Ok(Some(tree)) = anchor_tree_from(store, manifest_hash, manifest, base)
    {
        return Ok(Some(tree));
    }
    let anchors = manifest_chunk_set(store, manifest)?;
    Ok(store.write_anchor_tree(&anchors)?)
}

/// [`anchor_tree_for`] from the anchors of `base`; `None` if they are not what
/// they should be.
fn anchor_tree_from(
    store: &GitStore,
    manifest_hash: &Hash,
    manifest: &Manifest,
    base: &Hash,
) -> Result<Option<AnchorTree>, GraphError> {
    let Some((old_hash, tree)) = store.version_anchors(base)? else {
        return Ok(None);
    };
    if old_hash == *manifest_hash {
        return Ok(Some(tree));
    }
    let old = read_manifest_chunk(store, &old_hash)?;
    let pair = |a: Option<&MapRoot>, b: Option<&MapRoot>| -> Result<_, GraphError> {
        let old_root = a.map(|a| a.to_root(old.chunk_params)).transpose()?;
        let new_root = b.map(|b| b.to_root(manifest.chunk_params)).transpose()?;
        Ok((old_root, new_root))
    };
    let mut maps = vec![
        pair(Some(&old.schema), Some(&manifest.schema))?,
        pair(Some(&old.nodes), Some(&manifest.nodes))?,
        pair(Some(&old.edges_fwd), Some(&manifest.edges_fwd))?,
        pair(Some(&old.edges_rev), Some(&manifest.edges_rev))?,
        pair(old.conflicts.as_ref(), manifest.conflicts.as_ref())?,
        pair(
            old.secondary_labels.root(),
            manifest.secondary_labels.root(),
        )?,
    ];
    let names: BTreeSet<_> = old.indexes.keys().chain(manifest.indexes.keys()).collect();
    for name in names {
        maps.push(pair(old.indexes.get(name), manifest.indexes.get(name))?);
    }
    let change = chunk_set_change(store, &maps)?;
    Ok(store.change_anchor_tree(tree, &change.removed, &change.added)?)
}

fn start_commit(start: Option<&WorkspaceStart>) -> Option<&Hash> {
    match start {
        Some(WorkspaceStart::Commit(commit)) => Some(commit),
        _ => None,
    }
}

/// The `README.md` at the root of every commit tree, for whoever browses the
/// repository with a git tool. It says nothing about this one version: counting
/// nodes would read the whole graph on every commit (ADR-0099).
pub(crate) const COMMIT_README: &str = "# acetone graph\n\n\
    This commit is a version of an [acetone](https://github.com/curvelogic/acetone) graph. \
    `.acetone/manifest` is its machine-readable record, and `.acetone/chunks/` anchors its \
    data. Read it with acetone, not by hand: `acetone log`, `acetone query`.\n";

/// A read-only view of one graph version, pinned to its manifest.
/// Snapshots never observe later writes (MVCC, spec §4).
pub struct Snapshot<'s> {
    store: &'s GitStore,
    manifest: Manifest,
    /// This graph's per-worktree merge-head ref, and — for a co-tenant
    /// graph whose merge began before the per-graph split — the pre-split
    /// shared name it may still be under (acetone-j6ui).
    /// [`Self::merge_in_progress`] must read BOTH: `manifest.conflicts`
    /// alone is NOT a sufficient signal, because resolving the last
    /// conflict clears the map to `None` while the merge stays in progress
    /// until the completion commit (`conflicts::clear_written`; the
    /// soundness contract in `exec::store_source`, PR #228 blocker 1). So
    /// the merge-head read is load-bearing, and it must fall back exactly
    /// as [`Repository::merge_head`] does. The repo-less constructors that
    /// never call `merge_in_progress` (fsck's `new`) pass the
    /// standalone global name and `None`.
    merge_head_ref: String,
    legacy_merge_head_ref: Option<String>,
}

impl<'s> Snapshot<'s> {
    /// Pin a read-only view to an arbitrary manifest and store. Used by
    /// [`crate::fsck`], which verifies historical and workspace manifests
    /// that are not the current workspace snapshot.
    pub(crate) fn new(store: &'s GitStore, manifest: Manifest) -> Self {
        // fsck verifies manifests repo-less and never calls
        // `merge_in_progress`; the standalone global name matches fsck's
        // documented use of the standalone prefix constants.
        Snapshot {
            store,
            manifest,
            merge_head_ref: WORKTREE_MERGE_HEAD_REF.to_owned(),
            legacy_merge_head_ref: None,
        }
    }

    /// Refuse, with [`GraphError::UntypedKey`], a definition of `label` that
    /// gives a key property no type, as a save that newly declares it would
    /// (ADR-0136). The error names the type that the values stored here share.
    pub fn check_key_types(&self, label: &str, def: &LabelDef) -> Result<(), GraphError> {
        match crate::key_types::untyped_columns(self, label, def)? {
            columns if columns.is_empty() => Ok(()),
            columns => Err(GraphError::UntypedKey {
                label: label.to_owned(),
                columns,
            }),
        }
    }

    /// The labels with a node that contradicts a type they declare (ADR-0141), or
    /// that is stored under them and contradicts their key (ADR-0142). A reader
    /// must not rely on their declared types, nor on their nodes having the keys
    /// they are stored under.
    ///
    /// A version in storage format 1 does not record them, so there every node
    /// is read, and this gives up with [`GraphError::DeadlinePassed`] if
    /// `deadline` passes first.
    pub fn mistyped_labels(
        &self,
        deadline: Option<std::time::Instant>,
    ) -> Result<BTreeSet<String>, GraphError> {
        match self.manifest.secondary_labels {
            LabelMap::Unrecorded => crate::mistyped::judge(self.store, &self.manifest, deadline),
            LabelMap::Empty | LabelMap::Stored(_) => Ok(self.manifest.mistyped_labels.clone()),
        }
    }

    /// The manifest this snapshot is pinned to.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Whether a merge is unfinished in this worktree — the state in which
    /// the workspace may hold one branch's schema beside the other's data.
    ///
    /// **The conflicts map alone is not this signal**, which is why this
    /// method exists rather than callers testing `manifest.conflicts`.
    /// `merge_manifests` short-circuits graph validation when cell conflicts
    /// are present, and resolving those ends with an unconditional
    /// `conflicts = None`, so a merge can be mid-flight with an empty map
    /// while [`Repository::conflicts`] still re-derives graph violations live
    /// (ADR-0058) and commit is still refused. [`Repository::abort_merge`]
    /// takes the same disjunction, for the same reason.
    ///
    /// The read path uses this to stop believing declared property types
    /// while it holds (`acetone-7qw.14`): in that state a declaration can be
    /// false of the data beside it, and a seek that trusted one would return
    /// fewer rows than the equivalent scan.
    ///
    /// A ref read that fails is reported as "in progress": the safe answer is
    /// the one that costs a scan, not the one that risks a short answer. A
    /// false positive here is free of correctness risk by construction —
    /// distrust only ever turns a seek into a scan, never changing a result
    /// set — so every uncertain case is resolved that way. `reset_workspace`
    /// leaves the ref set deliberately, so it can report a merge over a
    /// workspace that is already clean; the cost is one scan.
    ///
    /// Two things this deliberately does **not** do. It does not check
    /// whether MERGE_HEAD is stale (already an ancestor of the branch tip,
    /// from a completion whose `delete_ref` failed) the way
    /// [`Repository::conflicts`] does: that needs a history walk, this sits
    /// on the per-query read path, and the commit path clears such a ref
    /// itself, so the state self-heals and costs only speed meanwhile. And it
    /// does not cache — one ref read per call, which is once per query today.
    pub fn merge_in_progress(&self) -> bool {
        // `manifest.conflicts` is NOT sufficient alone: resolving the last
        // conflict clears it to `None` while the merge stays in progress
        // until the completion commit (PR #228 blocker 1). So read the
        // merge-head — this graph's per-worktree ref, then the pre-split
        // shared fallback a co-tenant merge begun before the split is
        // still under (acetone-j6ui), exactly as `Repository::merge_head`.
        let merge_head_set = |name: &str| {
            self.store
                .read_ref(name)
                .map(|head| head.is_some())
                .unwrap_or(true)
        };
        self.manifest.conflicts.is_some()
            || merge_head_set(&self.merge_head_ref)
            || self
                .legacy_merge_head_ref
                .as_deref()
                .is_some_and(merge_head_set)
    }

    fn root(&self, map_root: &MapRoot) -> Result<Root, GraphError> {
        Ok(map_root.to_root(self.manifest.chunk_params)?)
    }

    fn count(&self, map_root: &MapRoot) -> Result<usize, GraphError> {
        let root = self.root(map_root)?;
        let mut n = 0usize;
        for item in acetone_prolly::scan(self.store, &root, ..)? {
            item?;
            n += 1;
        }
        Ok(n)
    }

    /// The number of nodes, by a streaming scan of the node map — unlike
    /// [`nodes`](Self::nodes), no record is decoded or materialised, so
    /// counting stays cheap at scale (acetone-k78, security review LOW-2).
    pub fn node_count(&self) -> Result<usize, GraphError> {
        self.count(&self.manifest.nodes)
    }

    /// The number of edges (from the forward map), by a streaming scan —
    /// the counting analogue of [`edges`](Self::edges).
    pub fn edge_count(&self) -> Result<usize, GraphError> {
        self.count(&self.manifest.edges_fwd)
    }

    /// The number of schema entries, by a streaming scan — the counting
    /// analogue of [`schema_entries`](Self::schema_entries).
    pub fn schema_entry_count(&self) -> Result<usize, GraphError> {
        self.count(&self.manifest.schema)
    }

    /// Point lookup of a node.
    pub fn get_node(&self, key: &NodeKey) -> Result<Option<NodeRecord>, GraphError> {
        let root = self.root(&self.manifest.nodes)?;
        match acetone_prolly::get(self.store, &root, &key.encode()?)? {
            None => Ok(None),
            Some(bytes) => Ok(Some(NodeRecord::decode(&bytes)?)),
        }
    }

    /// Point lookup of a relationship.
    pub fn get_edge(&self, key: &EdgeKey) -> Result<Option<EdgeRecord>, GraphError> {
        let root = self.root(&self.manifest.edges_fwd)?;
        match acetone_prolly::get(self.store, &root, &key.encode_fwd()?)? {
            None => Ok(None),
            Some(bytes) => Ok(Some(EdgeRecord::decode(&bytes)?)),
        }
    }

    /// The keys under which the node that `key` names is stored: `key` itself,
    /// and any that differ from it only in holding the equal integer or float
    /// where `def`, its label's definition, declares a `float` key column. More
    /// than one, or one other than `key` with its floats, dates from before
    /// writes stored the float (ADR-0116).
    pub fn stored_node_keys(
        &self,
        key: &NodeKey,
        def: &LabelDef,
    ) -> Result<Vec<NodeKey>, GraphError> {
        let mut stored = Vec::new();
        for spelling in crate::floats::node_spellings(key, def)? {
            if self.get_node(&spelling)?.is_some() {
                stored.push(spelling);
            }
        }
        Ok(stored)
    }

    /// The keys that may name the node that `key` names, stored or not, `key`
    /// itself first. The others hold the equal integer or float where the label
    /// declares a `float` key column (ADR-0116); a label that declares none, or
    /// is not declared, has only `key`.
    pub fn node_key_spellings(&self, key: &NodeKey) -> Result<Vec<NodeKey>, GraphError> {
        for entry in self.schema_entries()? {
            if let SchemaEntry::Label { name, def } = entry
                && name == key.label()
            {
                return crate::floats::node_spellings(key, &def);
            }
        }
        Ok(vec![key.clone()])
    }

    /// The keys under which the relationship that `key` names is stored, as
    /// [`Self::stored_node_keys`] is for a node: its discriminator may be the
    /// equal integer or float where `def` declares it a `float`.
    pub fn stored_edge_keys(
        &self,
        key: &EdgeKey,
        def: &RelTypeDef,
    ) -> Result<Vec<EdgeKey>, GraphError> {
        let mut stored = Vec::new();
        for spelling in crate::floats::edge_spellings(key, def)? {
            if self.get_edge(&spelling)?.is_some() {
                stored.push(spelling);
            }
        }
        Ok(stored)
    }

    /// Stream the raw node-map entries in key order without decoding —
    /// callers decode lazily (e.g. the streaming UNIQUE seed skips
    /// non-unique labels before touching record bytes, ADR-0062).
    pub fn scan_nodes(
        &self,
    ) -> Result<
        impl Iterator<Item = Result<(acetone_prolly::Bytes, acetone_prolly::Bytes), GraphError>> + '_,
        GraphError,
    > {
        let root = self.root(&self.manifest.nodes)?;
        Ok(acetone_prolly::scan(self.store, &root, ..)?.map(|item| item.map_err(GraphError::from)))
    }

    /// All nodes, in key order.
    pub fn nodes(&self) -> Result<Vec<(NodeKey, NodeRecord)>, GraphError> {
        self.nodes_in_order()?.collect()
    }

    /// The nodes in key order, each read as it is asked for.
    pub fn nodes_in_order(
        &self,
    ) -> Result<impl Iterator<Item = Result<(NodeKey, NodeRecord), GraphError>> + '_, GraphError>
    {
        self.decoded_nodes((Bound::Unbounded, Bound::Unbounded))
    }

    /// The nodes whose primary label is `label`, in key order, each read as it
    /// is asked for. A node's key begins with that label, so nothing else is
    /// read. A node that bears `label` as a secondary one is not among them:
    /// see [`Self::nodes_bearing`].
    pub fn nodes_of_label(
        &self,
        label: &str,
    ) -> Result<impl Iterator<Item = Result<(NodeKey, NodeRecord), GraphError>> + '_, GraphError>
    {
        self.decoded_nodes(label_range(label))
    }

    /// The nodes that bear every one of `labels`, as the primary label or a
    /// secondary one, each read as it is asked for. No labels means every node.
    ///
    /// First come those whose primary label is the first of `labels`, then the
    /// others, each part in key order. A map says which nodes bear that label as
    /// a secondary one, so no other node is read (ADR-0139). Only a version in
    /// storage format 1 has no such map: there the second part passes over every
    /// other node, but reads no further into its record than its labels. A
    /// caller that stops within the first part never starts the second.
    pub fn nodes_bearing<'a>(
        &'a self,
        labels: &'a [String],
    ) -> Result<impl Iterator<Item = Result<(NodeKey, NodeRecord), GraphError>> + 'a, GraphError>
    {
        let bears_all = move |key: &NodeKey, record: &NodeRecord| {
            labels
                .iter()
                .all(|label| label == key.label() || record.secondary_labels().contains(label))
        };
        let own = match labels.first() {
            Some(first) => label_range(first),
            None => (Bound::Unbounded, Bound::Unbounded),
        };
        let own = self.decoded_nodes(own)?;
        // Opened only when the first part has been read.
        let others = labels.first().into_iter().flat_map(move |first| {
            let (nodes, failed) = match self.nodes_of_secondary_label(first) {
                Ok(nodes) => (Some(nodes), None),
                Err(e) => (None, Some(Err(e))),
            };
            failed.into_iter().chain(nodes.into_iter().flatten())
        });
        Ok(own.chain(others).filter(move |item| match item {
            Ok((key, record)) => bears_all(key, record),
            Err(_) => true,
        }))
    }

    /// Stream the raw node-map entries, as [`Self::scan_nodes`] does, but for
    /// those whose primary label is `label`, which are not read.
    pub fn scan_nodes_outside(
        &self,
        label: &str,
    ) -> impl Iterator<Item = Result<(acetone_prolly::Bytes, acetone_prolly::Bytes), GraphError>> + '_
    {
        let (from, to) = label_range(label);
        let before = match from {
            Bound::Included(from) => Some((Bound::Unbounded, Bound::Excluded(from))),
            _ => None,
        };
        let after = match to {
            Bound::Excluded(to) => Some((Bound::Included(to), Bound::Unbounded)),
            _ => None,
        };
        // The second part is opened only when the first has been read.
        before.into_iter().chain(after).flat_map(move |range| {
            let (entries, failed) = match self.raw_nodes(range) {
                Ok(entries) => (Some(entries), None),
                Err(e) => (None, Some(Err(e))),
            };
            failed.into_iter().chain(entries.into_iter().flatten())
        })
    }

    /// The nodes that bear `label` only as a secondary one, in key order, each
    /// read as it is asked for: with [`Self::nodes_of_label`], all that bear
    /// it. What is read is as [`Self::nodes_bearing`] says.
    pub fn nodes_of_secondary_label<'a>(
        &'a self,
        label: &'a str,
    ) -> Result<impl Iterator<Item = Result<(NodeKey, NodeRecord), GraphError>> + 'a, GraphError>
    {
        let listed = match &self.manifest.secondary_labels {
            LabelMap::Stored(root) => Some(self.raw_nodes_by_secondary(label, *root)?),
            LabelMap::Empty | LabelMap::Unrecorded => None,
        };
        let pass_over = self.manifest.secondary_labels == LabelMap::Unrecorded;
        let passed_over = pass_over.then(|| self.scan_nodes_outside(label));
        let passed_over = passed_over.into_iter().flatten();
        let nodes = listed.into_iter().flatten().chain(passed_over);
        Ok(nodes.filter_map(move |item| {
            let read = |(key, value): (acetone_prolly::Bytes, acetone_prolly::Bytes)| {
                let labels = NodeRecord::decode_secondary_labels(&value)?;
                if !labels.iter().any(|borne| borne == label) {
                    return Ok(None);
                }
                Ok(Some((NodeKey::decode(&key)?, NodeRecord::decode(&value)?)))
            };
            item.and_then(read).transpose()
        }))
    }

    /// The node-map entries, as stored, that `root`, the map of secondary
    /// labels, lists for `label`, but for those whose primary label is the same.
    fn raw_nodes_by_secondary(
        &self,
        label: &str,
        root: MapRoot,
    ) -> Result<
        impl Iterator<Item = Result<(acetone_prolly::Bytes, acetone_prolly::Bytes), GraphError>> + '_,
        GraphError,
    > {
        let prefix = acetone_model::graph_keys::label_entry_prefix(label);
        let own = acetone_model::graph_keys::node_label_prefix(label);
        let end = acetone_model::graph_keys::prefix_successor(&prefix);
        let range = (
            Bound::Included(prefix.as_slice()),
            end.as_deref().map_or(Bound::Unbounded, Bound::Excluded),
        );
        let entries = acetone_prolly::scan(self.store, &self.root(&root)?, range)?;
        // In key order, so a chunk with several of the nodes is read once.
        let mut nodes = acetone_prolly::Cursor::new(self.store, &self.root(&self.manifest.nodes)?);
        Ok(entries.filter_map(move |entry| {
            let read = || {
                let node = entry?.0.slice(prefix.len()..);
                if node.starts_with(&own) {
                    return Ok(None);
                }
                // A node that is not there cannot match. `fsck` reports the
                // entry.
                Ok(nodes.get(&node)?.map(|record| (node, record)))
            };
            read().transpose()
        }))
    }

    /// The nodes with keys in `range`, decoded.
    fn decoded_nodes(
        &self,
        range: (Bound<Vec<u8>>, Bound<Vec<u8>>),
    ) -> Result<impl Iterator<Item = Result<(NodeKey, NodeRecord), GraphError>> + '_, GraphError>
    {
        Ok(self.raw_nodes(range)?.map(|item| {
            let (key, value) = item?;
            Ok((NodeKey::decode(&key)?, NodeRecord::decode(&value)?))
        }))
    }

    /// The node-map entries with keys in `range`, as stored.
    fn raw_nodes(
        &self,
        range: (Bound<Vec<u8>>, Bound<Vec<u8>>),
    ) -> Result<
        impl Iterator<Item = Result<(acetone_prolly::Bytes, acetone_prolly::Bytes), GraphError>> + '_,
        GraphError,
    > {
        let root = self.root(&self.manifest.nodes)?;
        let range = (
            range.0.as_ref().map(Vec::as_slice),
            range.1.as_ref().map(Vec::as_slice),
        );
        Ok(acetone_prolly::scan(self.store, &root, range)?
            .map(|item| item.map_err(GraphError::from)))
    }

    /// All edges (from the forward map), in key order.
    pub fn edges(&self) -> Result<Vec<(EdgeKey, EdgeRecord)>, GraphError> {
        let root = self.root(&self.manifest.edges_fwd)?;
        let mut out = Vec::new();
        for item in acetone_prolly::scan(self.store, &root, ..)? {
            let (key, value) = item?;
            out.push((EdgeKey::decode_fwd(&key)?, EdgeRecord::decode(&value)?));
        }
        Ok(out)
    }

    /// The entries of a declared index map `idx/<name>`, in key order, or an
    /// empty vec when no such index is present.
    pub fn index_entries(
        &self,
        name: &str,
    ) -> Result<Vec<acetone_model::graph_keys::IndexEntry>, GraphError> {
        let Some(map_root) = self.manifest.indexes.get(name) else {
            return Ok(Vec::new());
        };
        let root = self.root(map_root)?;
        let mut out = Vec::new();
        for item in acetone_prolly::scan(self.store, &root, ..)? {
            let (key, _) = item?;
            out.push(acetone_model::graph_keys::IndexEntry::decode(&key)?);
        }
        Ok(out)
    }

    /// Estimated number of nodes, for planning only (acetone-2ck.2).
    ///
    /// This is what a label scan would cost, and therefore what a seek is
    /// competing against. Sampled from the nodes map rather than counted,
    /// since an exact count is a full walk and a stored count would be a
    /// format change (`acetone_prolly::estimate_entries`). Never a
    /// correctness input: a wrong estimate can only pick a slower plan.
    pub fn estimate_nodes(&self) -> Option<usize> {
        let root = self.root(&self.manifest.nodes).ok()?;
        acetone_prolly::estimate_entries(self.store, &root).ok()
    }

    /// Roughly how many relationships there are, as [`Self::estimate_nodes`].
    pub fn estimate_edges(&self) -> Option<usize> {
        let root = self.root(&self.manifest.edges_fwd).ok()?;
        acetone_prolly::estimate_entries(self.store, &root).ok()
    }

    /// Scan an index map over an explicit byte range, returning the node
    /// keys of every entry whose key falls inside it (acetone-2ck.14).
    /// The caller builds the bounds in index-key space; this is the range
    /// counterpart of [`Self::index_scan`]'s prefix form. Stops as soon as
    /// `cap + 1` entries have been collected, so a caller that means to
    /// decline an unselective range pays for the walk it needs and no more.
    pub fn index_range(
        &self,
        name: &str,
        lower: Bound<Vec<u8>>,
        upper: Bound<Vec<u8>>,
        cap: usize,
    ) -> Result<Option<Vec<NodeKey>>, GraphError> {
        let Some(map_root) = self.manifest.indexes.get(name) else {
            return Ok(None);
        };
        // An inverted range selects nothing. `scan` handles it correctly
        // on its own (it seeks the start and checks the exit bound per
        // entry, unlike `BTreeMap::range`, which panics) — this is a
        // short-circuit, not a safety guard.
        if let (Some(start), Some(end)) = (bound_bytes(&lower), bound_bytes(&upper))
            && start > end
        {
            return Ok(Some(Vec::new()));
        }
        let root = self.root(map_root)?;
        let mut out = Vec::new();
        let bounds = (
            match &lower {
                Bound::Included(b) => Bound::Included(b.as_slice()),
                Bound::Excluded(b) => Bound::Excluded(b.as_slice()),
                Bound::Unbounded => Bound::Unbounded,
            },
            match &upper {
                Bound::Included(b) => Bound::Included(b.as_slice()),
                Bound::Excluded(b) => Bound::Excluded(b.as_slice()),
                Bound::Unbounded => Bound::Unbounded,
            },
        );
        for item in acetone_prolly::scan(self.store, &root, bounds)? {
            let (key, _) = item?;
            out.push(
                acetone_model::graph_keys::IndexEntry::decode(&key)?
                    .node()
                    .clone(),
            );
            if out.len() > cap {
                break;
            }
        }
        Ok(Some(out))
    }

    /// The node keys a declared index `name` selects for `prefix` — the
    /// memcomparable [`index_value_prefix`](acetone_model::graph_keys::index_value_prefix)
    /// of an equality probe. Read **lazily**: only the index leaves covering the
    /// prefix are loaded, not the whole map. `None` when the index map is absent
    /// (the caller falls back to a scan). The result is a candidate set (in index
    /// order) the caller still filters, so being over-broad is safe; the scan
    /// stops at the first key past the prefix (index order guarantees no later
    /// key matches). This is the store-backed `IndexSeek` primitive (ADR-0040).
    pub fn index_scan(
        &self,
        name: &str,
        prefix: &[u8],
    ) -> Result<Option<Vec<NodeKey>>, GraphError> {
        self.index_scan_capped(name, prefix, usize::MAX)
    }

    /// [`Self::index_scan`], stopping as soon as `cap + 1` entries have
    /// been collected — so a caller that means to decline an unselective
    /// probe pays for the index walk it needs and no point reads at all
    /// (acetone-2ck.2). A result of `cap` or fewer entries is therefore a
    /// COMPLETE walk; more means the caller should decline.
    pub fn index_scan_capped(
        &self,
        name: &str,
        prefix: &[u8],
        cap: usize,
    ) -> Result<Option<Vec<NodeKey>>, GraphError> {
        let Some(map_root) = self.manifest.indexes.get(name) else {
            return Ok(None);
        };
        let root = self.root(map_root)?;
        let mut out = Vec::new();
        for item in acetone_prolly::scan(
            self.store,
            &root,
            (Bound::Included(prefix), Bound::Unbounded),
        )? {
            let (key, _) = item?;
            if !key.starts_with(prefix) {
                break;
            }
            out.push(
                acetone_model::graph_keys::IndexEntry::decode(&key)?
                    .node()
                    .clone(),
            );
            if out.len() > cap {
                break;
            }
        }
        Ok(Some(out))
    }

    /// Edges leading out of `node` (`edges_fwd`, keyed by `src`), read lazily by
    /// a degree-bounded prefix scan — only the leaves holding this node's
    /// out-edges are loaded, not the whole edge map.
    pub fn out_edges(&self, node: &NodeKey) -> Result<Vec<(EdgeKey, EdgeRecord)>, GraphError> {
        self.incident(&self.manifest.edges_fwd, node, false)
    }

    /// Edges leading into `node` (`edges_rev`, keyed by `dst`), read lazily by a
    /// degree-bounded prefix scan.
    pub fn in_edges(&self, node: &NodeKey) -> Result<Vec<(EdgeKey, EdgeRecord)>, GraphError> {
        self.incident(&self.manifest.edges_rev, node, true)
    }

    /// A degree-bounded prefix scan of an edge map: the leading endpoint's key
    /// bytes prefix every edge key incident to it (spec §3.3), so `node`'s key
    /// selects exactly its out-edges (`edges_fwd`) or in-edges (`edges_rev`).
    ///
    /// The forward map stores the [`EdgeRecord`]; the reverse map stores only
    /// keys (Invariant #5), so an in-edge's record is a point lookup on
    /// `edges_fwd`.
    fn incident(
        &self,
        map_root: &MapRoot,
        node: &NodeKey,
        reversed: bool,
    ) -> Result<Vec<(EdgeKey, EdgeRecord)>, GraphError> {
        let prefix = acetone_model::graph_keys::edge_endpoint_prefix(node)?;
        let root = self.root(map_root)?;
        let fwd_root = if reversed {
            Some(self.root(&self.manifest.edges_fwd)?)
        } else {
            None
        };
        let mut out = Vec::new();
        for item in acetone_prolly::scan(
            self.store,
            &root,
            (Bound::Included(prefix.as_slice()), Bound::Unbounded),
        )? {
            let (key, value) = item?;
            if !key.starts_with(&prefix) {
                break;
            }
            let (edge, record) = if reversed {
                let edge = EdgeKey::decode_rev(&key)?;
                let bytes = acetone_prolly::get(
                    self.store,
                    fwd_root.as_ref().expect("set when reversed"),
                    &edge.encode_fwd()?,
                )?
                .ok_or_else(|| GraphError::InconsistentReverseEdge {
                    edge: acetone_model::display::format_node_identity(
                        edge.src().label(),
                        edge.src().key(),
                    ),
                })?;
                (edge, EdgeRecord::decode(&bytes)?)
            } else {
                (EdgeKey::decode_fwd(&key)?, EdgeRecord::decode(&value)?)
            };
            out.push((edge, record));
        }
        Ok(out)
    }

    /// The edge keys of the reverse map, in key order (fsck's
    /// edge-symmetry check reads both maps through this pair).
    pub fn reverse_edge_keys(&self) -> Result<Vec<EdgeKey>, GraphError> {
        let root = self.root(&self.manifest.edges_rev)?;
        let mut out = Vec::new();
        for item in acetone_prolly::scan(self.store, &root, ..)? {
            let (key, _) = item?;
            out.push(EdgeKey::decode_rev(&key)?);
        }
        Ok(out)
    }

    /// Classify the graph-level difference from `self` (the `from` version)
    /// to `to`, over the node and forward-edge maps (spec §7). The reverse
    /// edge map is derived from the forward map and is not diffed. Both
    /// snapshots must belong to the same repository (they share its store);
    /// this is documented, not enforced — but chunks are content-addressed, so
    /// diffing across stores fails cleanly with `ChunkNotFound` (a missing
    /// hash), never silent corruption.
    pub fn diff(&self, to: &Snapshot<'_>) -> Result<GraphDiff, GraphError> {
        let mut nodes = Vec::new();
        let (a, b) = (
            self.root(&self.manifest.nodes)?,
            to.root(&to.manifest.nodes)?,
        );
        for entry in acetone_prolly::diff(self.store, &a, &b)? {
            let entry = entry?;
            let before = entry
                .before
                .as_ref()
                .map(|v| NodeRecord::decode(v.as_ref()))
                .transpose()?;
            let after = entry
                .after
                .as_ref()
                .map(|v| NodeRecord::decode(v.as_ref()))
                .transpose()?;
            nodes.push(NodeChange {
                kind: crate::diff::classify(before.is_some(), after.is_some()),
                key: NodeKey::decode(&entry.key)?,
                before,
                after,
            });
        }
        let mut edges = Vec::new();
        let (a, b) = (
            self.root(&self.manifest.edges_fwd)?,
            to.root(&to.manifest.edges_fwd)?,
        );
        for entry in acetone_prolly::diff(self.store, &a, &b)? {
            let entry = entry?;
            let before = entry
                .before
                .as_ref()
                .map(|v| EdgeRecord::decode(v.as_ref()))
                .transpose()?;
            let after = entry
                .after
                .as_ref()
                .map(|v| EdgeRecord::decode(v.as_ref()))
                .transpose()?;
            edges.push(EdgeChange {
                kind: crate::diff::classify(before.is_some(), after.is_some()),
                key: EdgeKey::decode_fwd(&entry.key)?,
                before,
                after,
            });
        }
        Ok(GraphDiff { nodes, edges })
    }

    /// All schema entries, in key order.
    pub fn schema_entries(&self) -> Result<Vec<SchemaEntry>, GraphError> {
        let root = self.root(&self.manifest.schema)?;
        let mut out = Vec::new();
        for item in acetone_prolly::scan(self.store, &root, ..)? {
            let (key, value) = item?;
            out.push(SchemaEntry::decode(&key, &value)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acetone_model::Value;

    fn node(key: &str) -> NodeKey {
        NodeKey::new("Host", vec![Value::String(key.to_owned())]).expect("valid key")
    }

    /// A fork on `Host` `web1` (`v` 1 on main, 2 on `other`) merged into
    /// main and resolved to theirs: a merge in progress with no conflicts
    /// map and a workspace that differs from the branch tip. Returns
    /// (repo dir guard, repo, main tip, theirs).
    fn conflicted_merge() -> (tempfile::TempDir, Repository, Hash, Hash) {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo =
            Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
        let rec = |v: i64| {
            NodeRecord::new(
                [],
                std::collections::BTreeMap::from([("v".to_owned(), Value::Int(v))]),
            )
        };
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&node("web1"), &rec(0)).expect("put");
        let base = tx.commit("base", &[], None).expect("base");
        repo.create_branch("other", Some(&base.to_hex()))
            .expect("branch");
        repo.checkout_branch("other").expect("checkout");
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&node("web1"), &rec(2)).expect("put");
        let theirs = tx.commit("theirs", &[], None).expect("theirs");
        repo.checkout_branch("main").expect("checkout");
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&node("web1"), &rec(1)).expect("put");
        let ours = tx.commit("ours", &[], None).expect("ours");
        assert!(matches!(
            repo.merge("other", "m").expect("merge"),
            crate::merge::MergeOutcome::Conflicts(_)
        ));
        (dir, repo, ours, theirs)
    }

    /// [`conflicted_merge`], resolved for `other` and not committed.
    fn resolved_merge() -> (tempfile::TempDir, Repository, Hash, Hash) {
        let (dir, repo, ours, theirs) = conflicted_merge();
        repo.resolve_all(ResolveSide::Theirs).expect("resolve");
        assert!(repo.workspace_manifest().expect("ws").conflicts.is_none());
        assert!(repo.is_dirty().expect("dirty"));
        (dir, repo, ours, theirs)
    }

    /// acetone-rrbj.7: what a merge in progress stands in the way of says so.
    /// A merge settled for `ours` leaves the workspace as the branch has it,
    /// so it does not look like uncommitted changes.
    #[test]
    fn nothing_starts_over_a_merge_in_progress() {
        for side in [ResolveSide::Theirs, ResolveSide::Ours] {
            let (_dir, repo, ours, theirs) = conflicted_merge();
            repo.create_branch("third", None).expect("branch");
            let refuses = |when: &str| {
                for (what, result) in [
                    ("merge", repo.merge("third", "m").map(|_| ())),
                    ("merge again", repo.merge("other", "m").map(|_| ())),
                    ("checkout", repo.checkout_branch("third")),
                    ("checkout main", repo.checkout_branch("main")),
                    ("checkout nowhere", repo.checkout_branch("nowhere")),
                ] {
                    assert!(
                        matches!(result, Err(GraphError::MergeInProgress)),
                        "{what}, {when}: {result:?}"
                    );
                }
                assert_eq!(repo.merge_head().expect("merge head"), Some(theirs));
            };
            refuses("in conflict");
            repo.resolve_all(side).expect("resolve");
            refuses("resolved");
            let tx = repo.begin_write().expect("begin");
            let merged = tx.commit("merged", &[], None).expect("commit");
            let commit = repo.store.read_commit(&merged).expect("read");
            assert_eq!(commit.expect("a commit").parents, [ours, theirs]);

            // A commit stopped after it moved the branch leaves the merge head
            // and the old start behind, and no merge.
            repo.restart_workspace_at(&ours);
            repo.store
                .write_ref(repo.namespace.merge_head_ref(), None, &theirs)
                .expect("stale");
            assert!(matches!(
                repo.checkout_branch("nowhere"),
                Err(GraphError::NoSuchBranch { .. })
            ));
            assert_eq!(repo.merge_head().expect("merge head"), Some(theirs));
            repo.checkout_branch("third").expect("checkout");
            assert_eq!(repo.merge_head().expect("merge head"), None);
            repo.checkout_branch("main").expect("back");
            repo.merge("third", "m").expect("merge");
        }
    }

    /// The merge head of a merge whose commit stopped after it moved the branch
    /// is cleared by the next commit, an ordinary one: with the write in it, or
    /// saved before.
    #[test]
    fn a_finished_merges_head_is_cleared_by_the_next_commit() {
        for side in [ResolveSide::Theirs, ResolveSide::Ours] {
            for save_first in [false, true] {
                let (_dir, repo, ours, theirs) = conflicted_merge();
                repo.resolve_all(side).expect("resolve");
                let tx = repo.begin_write().expect("begin");
                let merged = tx.commit("merged", &[], None).expect("commit");
                repo.restart_workspace_at(&ours);
                repo.store
                    .write_ref(repo.namespace.merge_head_ref(), None, &theirs)
                    .expect("stale");

                assert_eq!(repo.merge_ours().expect("ours"), merged);
                assert!(repo.conflicts().expect("conflicts").is_empty());
                let mut tx = repo.begin_write().expect("begin");
                tx.put_node(&node("web9"), &NodeRecord::new([], Default::default()))
                    .expect("put");
                if save_first {
                    tx.save().expect("save");
                    tx = repo.begin_write().expect("begin");
                }
                let next = tx.commit("next", &[], None).expect("commit");
                let commit = repo.store.read_commit(&next).expect("read");
                assert_eq!(commit.expect("a commit").parents, [merged]);
                assert_eq!(repo.merge_head().expect("merge head"), None);
            }
        }
    }

    /// `main` and `other` at a common base, with a node of its own on each
    /// side when `diverged`, else on `other` alone. `main` is checked out.
    /// Returns (repo dir guard, repo, main tip, other's tip).
    fn two_branches(diverged: bool) -> (tempfile::TempDir, Repository, Hash, Hash) {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo =
            Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
        let add = |key: &str| {
            let mut tx = repo.begin_write().expect("begin");
            tx.put_node(
                &node(key),
                &NodeRecord::new([], std::collections::BTreeMap::new()),
            )
            .expect("put");
            tx.commit(key, &[], None).expect("commit")
        };
        let base = add("base");
        repo.create_branch("other", None).expect("branch");
        repo.checkout_branch("other").expect("checkout");
        let theirs = add("theirs");
        repo.checkout_branch("main").expect("checkout");
        let ours = if diverged { add("ours") } else { base };
        (dir, repo, ours, theirs)
    }

    fn crash() -> Result<(), GraphError> {
        Err(GraphError::MergeState("the test's crash"))
    }

    /// What every interrupted move must be: named, refused by `commit`, and
    /// free to discard.
    fn assert_interrupted(repo: &Repository, head: Hash, at: Hash) {
        assert_eq!(repo.head_commit().expect("head"), Some(head));
        assert_eq!(repo.workspace_commit().expect("at"), Some(at));
        assert!(repo.is_dirty().expect("dirty"));
        assert!(repo.merge_head().expect("merge head").is_none());
        let tx = repo.begin_write().expect("begin");
        assert!(matches!(
            tx.commit("after a crash", &[], None),
            Err(GraphError::BranchMoved { .. })
        ));
        assert_eq!(repo.head_commit().expect("head"), Some(head));
    }

    /// acetone-dxhx.8: a clean merge stopped between its two steps must not
    /// become an ordinary commit that has lost a parent.
    #[test]
    fn an_interrupted_clean_merge_is_refused_by_commit_and_finished_by_merging_again() {
        let (_dir, repo, ours, theirs) = two_branches(true);
        repo.create_branch("third", None).expect("branch");
        repo.checkout_branch("third").expect("checkout");
        let mut tx = repo.begin_write().expect("begin");
        tx.delete_node(&node("base")).expect("delete");
        tx.commit("third", &[], None).expect("commit");
        repo.checkout_branch("main").expect("checkout");
        repo.merge_with("other", "m", None, crash)
            .expect_err("crashed");
        let at = repo.workspace_commit().expect("at").expect("a commit");
        assert_interrupted(&repo, ours, at);
        let parents = |id: &Hash| {
            repo.store
                .read_commit(id)
                .expect("read")
                .expect("c")
                .parents
        };
        assert_eq!(parents(&at), [ours, theirs]);

        // No other version may be merged over it, nor checked out.
        for refused in [
            repo.merge("third", "m").map(drop),
            repo.checkout_branch("other"),
        ] {
            assert!(matches!(refused, Err(GraphError::DirtyWorkspace)));
        }

        let MergeOutcome::Merged(merged) = repo.merge("other", "m").expect("again") else {
            panic!("a clean merge");
        };
        assert_eq!(parents(&merged), [ours, theirs]);
        assert_eq!(repo.head_commit().expect("head"), Some(merged));
        assert_eq!(repo.workspace_commit().expect("at"), None);
        assert!(!repo.is_dirty().expect("dirty"));
        for key in ["base", "ours", "theirs"] {
            let snap = repo.snapshot("main").expect("snapshot");
            assert!(snap.get_node(&node(key)).expect("get").is_some(), "{key}");
        }
    }

    #[test]
    fn an_interrupted_fast_forward_is_finished_by_merging_again() {
        let (_dir, repo, ours, theirs) = two_branches(false);
        repo.merge_with("other", "m", None, crash)
            .expect_err("crashed");
        assert_interrupted(&repo, ours, theirs);
        assert!(matches!(
            repo.merge("other", "m").expect("again"),
            MergeOutcome::FastForward(at) if at == theirs
        ));
        assert_eq!(repo.head_commit().expect("head"), Some(theirs));
        assert!(!repo.is_dirty().expect("dirty"));
    }

    /// A merge head that a finished merge left behind does not hide the state.
    #[test]
    fn an_interrupted_merge_after_a_stale_merge_head_is_still_finished() {
        for diverged in [true, false] {
            // `main` is at a finished merge of `first`, and `other` is ahead of
            // it.
            let (_dir, repo, before, first) = two_branches(true);
            let merged = match repo.merge("other", "first").expect("merge") {
                MergeOutcome::Merged(commit) => commit,
                other => panic!("{other:?}"),
            };
            let add = |key: &str| {
                let mut tx = repo.begin_write().expect("begin");
                let record = NodeRecord::new([], std::collections::BTreeMap::new());
                tx.put_node(&node(key), &record).expect("put");
                tx.commit(key, &[], None).expect("commit")
            };
            repo.checkout_branch("other").expect("checkout");
            repo.merge("main", "level").expect("fast-forward");
            let theirs = add("ahead");
            repo.checkout_branch("main").expect("checkout");
            let ours = if diverged {
                // Another finished merge of `first`, on a commit of its own.
                let mine = add("mine");
                let manifest = repo.manifest_at_commit(&mine).expect("manifest");
                let again = repo
                    .write_merge_commit(&manifest, &[mine, first], "again", Signature::default())
                    .expect("merge commit");
                repo.store
                    .write_ref("refs/heads/main", Some(&mine), &again)
                    .expect("main");
                repo.restart_workspace_at(&mine);
                again
            } else {
                repo.restart_workspace_at(&before);
                merged
            };
            // What a commit leaves that stops once it has moved the branch.
            repo.store
                .write_ref(repo.namespace.merge_head_ref(), None, &first)
                .expect("a stale merge head");
            repo.merge_with("other", "m", None, crash)
                .expect_err("crashed");
            let at = repo.workspace_commit().expect("at").expect("a commit");
            assert_eq!(at == theirs, !diverged, "a fast-forward goes to theirs");
            assert_interrupted(&repo, ours, at);
            repo.merge("other", "m").expect("again");
            assert!(!repo.is_dirty().expect("dirty"));
        }
    }

    #[test]
    fn an_interrupted_merge_into_a_branch_with_no_commits_is_finished_by_merging_again() {
        let (_dir, repo, _, theirs) = two_branches(false);
        repo.store
            .set_head("HEAD", "refs/heads/new")
            .expect("unborn");
        repo.discard_workspace().expect("the empty graph");
        repo.merge_with("other", "m", None, crash)
            .expect_err("crashed");
        assert_eq!(repo.head_commit().expect("head"), None);
        assert_eq!(repo.workspace_commit().expect("at"), Some(theirs));
        let tx = repo.begin_write().expect("begin");
        assert!(matches!(
            tx.commit("after a crash", &[], None),
            Err(GraphError::BranchMoved { .. })
        ));
        repo.merge("other", "m").expect("again");
        assert_eq!(repo.head_commit().expect("head"), Some(theirs));
        assert!(!repo.is_dirty().expect("dirty"));
    }

    #[test]
    fn an_interrupted_checkout_is_finished_by_checking_out_again() {
        let (_dir, repo, ours, theirs) = two_branches(true);
        repo.checkout_branch_with("other", crash)
            .expect_err("crashed");
        assert_interrupted(&repo, ours, theirs);
        repo.checkout_branch("other").expect("again");
        assert_eq!(repo.head_commit().expect("head"), Some(theirs));
        assert_eq!(repo.workspace_commit().expect("at"), None);
    }

    /// Any interrupted move can be given up instead; and work written on top of
    /// one is uncommitted work, which nothing takes for an interrupted move.
    #[test]
    fn an_interrupted_merge_can_be_discarded_and_a_write_over_it_is_kept() {
        let (_dir, repo, ours, _) = two_branches(true);
        repo.merge_with("other", "m", None, crash)
            .expect_err("crashed");
        assert!(repo.discard_workspace().expect("discard"));
        assert_eq!(repo.head_commit().expect("head"), Some(ours));
        assert!(!repo.is_dirty().expect("dirty"));

        repo.merge_with("other", "m", None, crash)
            .expect_err("crashed");
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(
            &node("mine"),
            &NodeRecord::new([], std::collections::BTreeMap::new()),
        )
        .expect("put");
        tx.save().expect("save");
        assert_eq!(repo.workspace_commit().expect("at"), None);
        assert!(matches!(
            repo.merge("other", "m"),
            Err(GraphError::DirtyWorkspace)
        ));
        let snap = repo.workspace_snapshot().expect("snapshot");
        assert!(snap.get_node(&node("mine")).expect("get").is_some());
    }

    /// A branch moved forward under an unchanged workspace is not a merge to
    /// finish: merging what the branch already has would leave the workspace
    /// behind.
    #[test]
    fn a_workspace_behind_its_branch_is_not_an_interrupted_merge() {
        let (_dir, repo, ours, theirs) = two_branches(false);
        repo.store
            .write_ref("refs/heads/main", Some(&ours), &theirs)
            .expect("move the branch");
        assert_eq!(repo.workspace_commit().expect("at"), Some(ours));
        assert!(matches!(
            repo.merge(&ours.to_hex(), "m"),
            Err(GraphError::DirtyWorkspace)
        ));
        repo.discard_workspace().expect("discard");
        assert_eq!(repo.workspace_commit().expect("at"), None);
    }

    /// acetone-d5is.11: a crash after `abort_merge`'s first two steps over
    /// a RESOLVED merge (marked, MERGE_HEAD gone, workspace not yet reset)
    /// must not let the next commit record the resolved content as
    /// ordinary work: the mark makes `commit` refuse, and abort finishes.
    #[test]
    fn a_half_aborted_resolved_merge_is_refused_by_commit_and_finished_by_abort() {
        let (_dir, repo, ours, _theirs) = resolved_merge();
        {
            let _lock = WriteLock::acquire(repo.store.git_dir()).expect("lock");
            repo.mark_workspace_merge_in_progress().expect("mark");
            repo.delete_merge_head().expect("delete merge head");
        }
        assert!(repo.workspace_snapshot().expect("snap").merge_in_progress());
        let tx = repo.begin_write().expect("begin");
        assert!(matches!(
            tx.commit("after a crash", &[], None),
            Err(GraphError::MergeInProgress)
        ));
        assert_eq!(repo.head_commit().expect("head"), Some(ours));
        for refused in [
            repo.checkout_branch("other"),
            repo.merge("other", "m").map(|_| ()),
        ] {
            assert!(
                matches!(refused, Err(GraphError::MergeInProgress)),
                "{refused:?}"
            );
        }

        repo.abort_merge().expect("abort finishes");
        assert!(!repo.is_dirty().expect("dirty"));
        assert!(!repo.workspace_snapshot().expect("snap").merge_in_progress());
    }

    /// Review B1 (PR #312): in the half-aborted state a write must not
    /// reduce the mark away — a save or a commit carrying a write is
    /// refused, so the resolved content can never commit as ordinary work.
    #[test]
    fn writes_are_refused_in_a_half_aborted_merge() {
        let (_dir, repo, ours, _theirs) = resolved_merge();
        {
            let _lock = WriteLock::acquire(repo.store.git_dir()).expect("lock");
            repo.mark_workspace_merge_in_progress().expect("mark");
            repo.delete_merge_head().expect("delete merge head");
        }
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&node("web9"), &NodeRecord::new([], Default::default()))
            .expect("stage");
        assert!(matches!(
            tx.commit("after a crash", &[], None),
            Err(GraphError::MergeState(_))
        ));
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&node("web1"), &NodeRecord::new([], Default::default()))
            .expect("stage");
        assert!(matches!(tx.save(), Err(GraphError::MergeState(_))));
        assert!(repo.workspace_manifest().expect("ws").conflicts.is_some());
        assert_eq!(repo.head_commit().expect("head"), Some(ours));

        repo.abort_merge().expect("abort finishes");
        assert!(!repo.is_dirty().expect("dirty"));
    }

    /// A crash after only the mark leaves the merge in progress exactly as
    /// before the abort: completing it records the resolved merge, with
    /// both parents and the resolved content, and no conflicts map.
    #[test]
    fn a_crash_after_the_mark_leaves_the_merge_completable() {
        let (_dir, repo, ours, theirs) = resolved_merge();
        let resolved = repo.workspace_manifest().expect("ws");
        {
            let _lock = WriteLock::acquire(repo.store.git_dir()).expect("lock");
            repo.mark_workspace_merge_in_progress().expect("mark");
        }
        let tx = repo.begin_write().expect("begin");
        let commit = tx.commit("complete", &[], None).expect("completes");
        let parents = repo
            .store
            .read_commit(&commit)
            .expect("read")
            .expect("commit")
            .parents;
        assert_eq!(parents, vec![ours, theirs]);
        let committed = repo.manifest_at_commit(&commit).expect("manifest");
        assert!(committed.conflicts.is_none());
        assert_eq!(committed.nodes, resolved.nodes);
    }

    /// The whole abort over a resolved merge: back to the tip, no
    /// MERGE_HEAD, and the next commit is an ordinary single-parent one.
    #[test]
    fn aborting_a_resolved_merge_restores_the_tip() {
        let (_dir, repo, ours, _theirs) = resolved_merge();
        repo.abort_merge().expect("abort");
        assert!(!repo.is_dirty().expect("dirty"));
        assert_eq!(repo.merge_head().expect("merge head"), None);
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&node("web9"), &NodeRecord::new([], Default::default()))
            .expect("put");
        let next = tx.commit("next", &[], None).expect("commit");
        let parents = repo
            .store
            .read_commit(&next)
            .expect("read")
            .expect("commit")
            .parents;
        assert_eq!(parents, vec![ours]);
    }

    /// The state the old step order could leave (the workspace reset to
    /// the tip under a live MERGE_HEAD) is still recovered by abort.
    #[test]
    fn abort_recovers_the_old_order_half_aborted_state() {
        let (_dir, repo, ours, _theirs) = resolved_merge();
        repo.reset_workspace_to_head().expect("reset");
        repo.abort_merge().expect("abort");
        assert_eq!(repo.merge_head().expect("merge head"), None);
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&node("web9"), &NodeRecord::new([], Default::default()))
            .expect("put");
        let next = tx.commit("next", &[], None).expect("commit");
        assert_eq!(
            repo.store
                .read_commit(&next)
                .expect("read")
                .expect("commit")
                .parents,
            vec![ours]
        );
    }

    /// Commit-time chunk-parameter guard (acetone-093, Gate D freeze
    /// audit): a commit whose workspace manifest carries chunk parameters
    /// different from its parent commit's is rejected with the typed
    /// error, before anything advances. The tampering is only possible
    /// from inside the crate (the manifest field is private) — exactly
    /// why the guard is defence in depth, not a reachable user error.
    #[test]
    fn commit_rejects_chunk_params_that_differ_from_the_parent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo =
            Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");

        // First commit: no parent, so no agreement to check.
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&node("web1"), &NodeRecord::new([], Default::default()))
            .expect("put");
        tx.commit("base", &[], None).expect("first commit");

        // Second commit with tampered parameters must be rejected.
        let mut tx = repo.begin_write().expect("begin");
        tx.manifest.chunk_params = ChunkParams::new(512, 10, 8192).expect("valid params");
        tx.put_node(&node("web2"), &NodeRecord::new([], Default::default()))
            .expect("put");
        let err = tx
            .commit("tampered", &[], None)
            .expect_err("mismatched chunk params must not commit");
        assert!(
            matches!(err, GraphError::ChunkParamsMismatch { .. }),
            "expected ChunkParamsMismatch, got {err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("min_bytes 512"), "{msg}");
        assert!(msg.contains("spec §3.2"), "{msg}");

        // The branch did not advance and an untampered commit still works.
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&node("web2"), &NodeRecord::new([], Default::default()))
            .expect("put");
        tx.commit("clean", &[], None).expect("untampered commit");
    }
}
