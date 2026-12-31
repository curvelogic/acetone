//! History rewrite (`acetone migrate`): re-encode every reachable graph
//! version under a format transform and rebuild the commit graph, producing
//! new hashes.
//!
//! This is the opt-in way across a format change (ADR-0025, ADR-0048): every
//! commit of the result has the current `format_version`, whatever each had
//! before. A commit in an earlier one gets a new hash, and so does everything
//! after it.
//!
//! The engine here is generic over a [`FormatTransform`]. The one that acetone
//! has is [`Rechunk`], a rebuild under new chunk parameters. Version 2 has the
//! maps of version 1 (ADR-0132), so there is nothing else for a transform to
//! change: the engine writes each manifest in the current version.
//!
//! **Fidelity.** Each commit is rebuilt with its message, `README.md`, author and
//! committer — identity *and* timestamp — preserved verbatim
//! ([`GitStore::rewrite_commit`]), parents remapped to the rewritten commits, and a fresh anchor set for the
//! transformed manifest. `git fsck` stays clean.
//!
//! **Annotated tags.** A ref whose target is an annotated-tag object (or a
//! chain of them — git permits nested tags) is rewritten faithfully: the
//! peeled commit is rewritten like any other, then each tag object in the
//! chain is rewritten innermost-first — a **new** tag object preserving the
//! original name, tagger (identity *and* timestamp) and message, pointing at
//! the rewritten target — and the ref swings to the outermost rewritten tag.
//! A **signed** tag refuses the whole migration up front
//! ([`GitStore::rewrite_tag`], [`acetone_store::StoreError::SignedTag`]):
//! rewriting would invalidate the signature and silently dropping it is
//! forbidden. A ref target that peels to anything that is not a commit is
//! still [`GraphError::NotACommit`].
//!
//! **Signed commits — documented limitation.** A `gpgsig` header on a
//! commit signs bytes that a rewrite necessarily changes, so no rewritten
//! commit can keep its signature valid. Unlike a tag — whose stale
//! signature would be *folded into the rewritten content* as corrupt data,
//! hence the refusal above — [`GitStore::rewrite_commit`] simply does not
//! carry extra headers forward: a signed commit is rewritten as a
//! well-formed **unsigned** commit. This loss is inherent to opting into a
//! history rewrite (migrate is the explicit opt-in path, ADR-0048; the
//! default read-old-write-new path never touches existing commits).
//!
//! **Damaged objects.** Every object of the old history and the workspace that
//! is read is compared with its hash. A well-formed object with the wrong
//! contents would otherwise be copied under a new, valid hash, and nothing
//! could tell afterwards. The old derived maps are rebuilt unread, but a
//! rebuilt chunk can have the address of an old, damaged one, which writing it
//! again does not replace, so every chunk of the new maps is read back too.
//! The migration names the object and moves no ref of its own. (An interrupted
//! migration's journalled swing is completed first, before this check.)
//!
//! **Crash safety — the journalled atomic swing.** The rewrite proceeds in
//! phases so that a process death at *any* point leaves the repository fully
//! old, fully new, or *detectably* in-between — never silently mixed:
//!
//! 1. **Objects.** Rewritten commits, rewritten tag objects and the new
//!    workspace tree are written first. These are pure additions: a crash
//!    here leaves every ref untouched (fully old) and only unreferenced
//!    objects behind.
//! 2. **Journal.** Every planned ref swing — branches, tags *and* the
//!    default workspace ref, and the backups below, uniformly — is recorded as
//!    `(ref, old, new)` in a journal blob, with the transform's name, and the
//!    journal ref
//!    ([`GraphRefNamespace::migrate_journal_ref`](crate::GraphRefNamespace::migrate_journal_ref))
//!    is created pointing at it. A crash before this ref exists: fully old.
//! 3. **Swing.** All swings are applied as **one** batched ref transaction
//!    ([`GitStore::write_refs_atomic`]): every precondition is checked and
//!    every per-ref lock taken before anything moves, so against concurrent
//!    writers the batch is all-or-nothing. Git's file backend cannot make
//!    the final commit step crash-atomic (loose refs are separate files), so
//!    a death in that narrow window can apply a subset — which the journal
//!    makes *detectable*: [`pending_migration`] reports it, and re-running
//!    `acetone migrate` first completes the journalled swing (each ref still
//!    at its old value is moved to its recorded new value; a ref at neither
//!    is refused with the journal kept) before proceeding.
//! 4. **Cleanup.** The journal ref is deleted. A crash before deletion:
//!    recovery finds every ref already at its new value and just cleans up.
//!
//! **The way back.** The batch also creates a backup ref for each branch and tag
//! it moves, at the old value, under
//! [`GraphRefNamespace::migrate_backup_prefix`](crate::GraphRefNamespace::migrate_backup_prefix)
//! (ADR-0097). They keep the old history alive until someone deletes them.
//!
//! **Other worktrees.** The branches are shared, but each worktree has its own
//! workspace, and only this one's can be moved. A workspace left behind could
//! never be committed on the new history, so a migration refuses while another
//! worktree has one ([`GraphError::OtherWorkspaces`]), and looks again just before
//! the swing. Finishing an interrupted migration looks before it moves anything
//! too, as another worktree may have been written in since. This worktree's
//! writer lock is held throughout.
//!
//! **Scope / limitations.** Rewrites the graph's branch and tag namespaces
//! (scoped by [`GraphRefNamespace`](crate::GraphRefNamespace), so a co-tenant
//! migrate never touches code refs); a checked-out **detached HEAD** (not
//! under the branch namespace) is left pointing at its now-superseded commit —
//! the CLI does not expose detached HEAD. Requires a clean, non-merging
//! workspace, which the swing moves to the rewritten head atomically with the
//! refs. A completed migration is deterministic and idempotent: re-running
//! produces the same hashes and is a no-op.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use acetone_model::manifest::{LabelMap, Manifest, MapRoot};
use acetone_prolly::{ChunkParams, bulk_load, scan};
use acetone_store::{
    ChunkStore, CommitStore, GitStore, Hash, MAX_TAG_PEEL_DEPTH, RefStore, RefSwing, RewriteCommit,
    StoreError, TagObject,
};

use crate::error::GraphError;
use crate::lock::WriteLock;
use crate::refns::GraphRefNamespace;
use crate::repo::{
    COMMIT_README, Repository, WORKTREE_WORKSPACE_REF, manifest_chunk_set, read_manifest_chunk,
};

/// A transform applied to every graph version during a migration: it maps one
/// version's manifest to a new manifest, writing any new chunks to `store`. It
/// MUST be a pure function of the input version so the migration is
/// deterministic (identical repository + transform ⇒ identical new hashes).
///
/// The migration itself works out `Manifest::mistyped_labels` for what the
/// transform returns, and the map of secondary labels if that is unrecorded.
pub trait FormatTransform {
    /// Transform `old` into the new manifest, writing new chunks to `store`.
    fn transform(&self, store: &GitStore, old: &Manifest) -> Result<Manifest, GraphError>;

    /// What the transform does and with which settings, on one line. The
    /// journal records it, so that an interrupted migration can say what it
    /// was.
    fn describe(&self) -> String;
}

/// Rebuild every map under new chunk parameters, which rewrites every prolly
/// root (spec §3.2: changing the chunking changes every hash). The key and
/// value encodings stay the same. Under the parameters a map has already, its
/// root stays the same too.
pub struct Rechunk {
    params: ChunkParams,
}

impl Rechunk {
    /// Rebuild every map under `params`.
    pub fn new(params: ChunkParams) -> Self {
        Rechunk { params }
    }

    /// Build a re-chunk transform from raw chunk parameters, validating them —
    /// so callers (e.g. the CLI) need not depend on `acetone-prolly` directly.
    pub fn from_raw(min_bytes: u32, mask_bits: u32, max_bytes: u32) -> Result<Self, GraphError> {
        Ok(Rechunk::new(ChunkParams::new(
            min_bytes, mask_bits, max_bytes,
        )?))
    }

    /// Read a map under its current parameters and rebuild it under the target
    /// parameters, returning the new root. Contents are unchanged, so the
    /// rebuild is history-independent and deterministic.
    fn rechunk_map(
        &self,
        store: &GitStore,
        old_params: ChunkParams,
        map_root: &MapRoot,
    ) -> Result<MapRoot, GraphError> {
        let root = map_root.to_root(old_params)?;
        let mut entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for item in scan(store, &root, ..)? {
            let (key, value) = item?;
            entries.push((key.to_vec(), value.to_vec()));
        }
        let new_root = bulk_load(store, self.params, entries)?;
        Ok(MapRoot::from_root(&new_root))
    }
}

impl FormatTransform for Rechunk {
    fn transform(&self, store: &GitStore, old: &Manifest) -> Result<Manifest, GraphError> {
        let rechunk = |root| self.rechunk_map(store, old.chunk_params, root);
        // The derived maps come from their rebuilt sources, not from the old
        // derived maps (Invariant #5). The roots are the same when those were
        // right, and this is what repairs a committed version where they were
        // not.
        crate::index::rebuild_derived(
            store,
            Manifest {
                chunk_params: self.params,
                schema: rechunk(&old.schema)?,
                nodes: rechunk(&old.nodes)?,
                edges_fwd: rechunk(&old.edges_fwd)?,
                edges_rev: old.edges_rev,
                mistyped_labels: BTreeSet::new(),
                secondary_labels: LabelMap::Unrecorded,
                indexes: BTreeMap::new(),
                conflicts: old.conflicts.as_ref().map(rechunk).transpose()?,
            },
        )
    }

    fn describe(&self) -> String {
        format!(
            "rechunk min-bytes={} mask-bits={} max-bytes={}",
            self.params.min_bytes(),
            self.params.mask_bits(),
            self.params.max_bytes()
        )
    }
}

/// What a migration changed. Whatever came out with its old hash is not counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrateReport {
    /// Number of commits that got a new hash.
    pub commits_rewritten: usize,
    /// Number of refs (branches + tags) repointed.
    pub refs_updated: usize,
    /// Number of distinct annotated-tag objects that got a new hash (a nested
    /// chain counts each object once, however many refs reach it).
    pub tags_rewritten: usize,
    /// The prefix, ending in `/`, of the backup refs to the old history;
    /// `None` if no ref moved.
    pub backup_prefix: Option<String>,
    /// Set if an interrupted migration was completed first. The counts above
    /// do not cover it.
    pub recovered: Option<MigrateJournal>,
}

/// First line of the migration journal blob; versions the format. Version 2
/// follows it with a `transform <description>` line.
const JOURNAL_HEADER: &str = "acetone-migrate-journal v2";
/// The header earlier versions wrote.
const JOURNAL_HEADER_V1: &str = "acetone-migrate-journal v1";

/// The planned ref swings of an in-flight migration, journalled before the
/// swing is performed so an interrupted migration is detectable and
/// recoverable (see the module docs on crash safety). Read one back with
/// [`pending_migration`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrateJournal {
    /// The transform that was running ([`FormatTransform::describe`]); `None`
    /// in a journal an earlier version wrote. Text from the repository, so
    /// escape it before showing it.
    pub transform: Option<String>,
    /// Every planned swing: branches, tags, the workspace ref and the backup
    /// refs, uniformly.
    pub swings: Vec<RefSwing>,
}

impl MigrateJournal {
    /// The prefix, ending in `/`, of the backup refs this migration makes for
    /// the graph behind `namespace`; `None` if it makes none, as a migration
    /// by an earlier version did not.
    pub fn backup_prefix(&self, namespace: &GraphRefNamespace) -> Option<String> {
        let prefix = namespace.migrate_backup_prefix();
        self.swings.iter().find_map(|swing| {
            let number = swing.name.strip_prefix(prefix)?.split('/').next()?;
            let number: u64 = number.parse().ok()?;
            Some(format!("{prefix}{number}/"))
        })
    }

    /// Serialise the journal: a header line, the transform's line, then one
    /// `<old-hex|-> <new-hex> <name>` line per swing (`-` marks a create —
    /// no old value). Git ref names cannot contain spaces, so the format
    /// splits unambiguously.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = match &self.transform {
            // One line whatever the transform says.
            Some(text) => format!(
                "{JOURNAL_HEADER}\ntransform {}\n",
                text.replace(['\n', '\r'], " ")
            ),
            None => format!("{JOURNAL_HEADER_V1}\n"),
        };
        for swing in &self.swings {
            match &swing.expected {
                Some(old) => out.push_str(&old.to_hex()),
                None => out.push('-'),
            }
            out.push(' ');
            out.push_str(&swing.new.to_hex());
            out.push(' ');
            out.push_str(&swing.name);
            out.push('\n');
        }
        out.into_bytes()
    }

    /// Parse a journal blob written by [`Self::encode`]. Any deviation is a
    /// [`GraphError::Migrate`] — a malformed journal must be surfaced, not
    /// silently treated as "no migration in flight".
    pub fn decode(data: &[u8]) -> Result<Self, GraphError> {
        let text = std::str::from_utf8(data)
            .map_err(|_| GraphError::Migrate("migration journal is not UTF-8".into()))?;
        let mut lines = text.lines();
        let transform = match lines.next() {
            Some(JOURNAL_HEADER_V1) => None,
            Some(JOURNAL_HEADER) => Some(
                lines
                    .next()
                    .and_then(|line| line.strip_prefix("transform "))
                    .ok_or_else(|| {
                        GraphError::Migrate("migration journal does not name its transform".into())
                    })?
                    .to_owned(),
            ),
            _ => {
                return Err(GraphError::Migrate(
                    "migration journal has an unrecognised header".into(),
                ));
            }
        };
        let mut swings = Vec::new();
        for line in lines {
            let (old, rest) = line.split_once(' ').ok_or_else(|| {
                GraphError::Migrate(format!("malformed migration journal line {line:?}"))
            })?;
            let (new, name) = rest.split_once(' ').ok_or_else(|| {
                GraphError::Migrate(format!("malformed migration journal line {line:?}"))
            })?;
            let expected = match old {
                "-" => None,
                hex => Some(Hash::from_hex(hex)?),
            };
            swings.push(RefSwing {
                name: name.to_owned(),
                expected,
                new: Hash::from_hex(new)?,
            });
        }
        Ok(MigrateJournal { transform, swings })
    }
}

/// The journal of a migration interrupted mid-swing, if the repository
/// carries one — `None` for a healthy repository. A `Some` repository is in
/// a *detectably* in-between state: some journalled refs may already point
/// at their rewritten values. Re-running `acetone migrate`
/// ([`rewrite_history`]) completes the swing and clears the journal.
pub fn pending_migration(repo: &Repository) -> Result<Option<MigrateJournal>, GraphError> {
    let journal_ref = repo.namespace().migrate_journal_ref();
    let Some(blob) = repo.store().read_ref(journal_ref)? else {
        return Ok(None);
    };
    let data = repo.store().get(&blob)?.ok_or_else(|| {
        GraphError::Migrate(format!(
            "migration journal blob {blob} is absent from the store"
        ))
    })?;
    Ok(Some(MigrateJournal::decode(&data)?))
}

/// Whether a migration of the graph behind `namespace` may legitimately swing
/// the ref `name`. The allow-list is exactly what [`rewrite_history`] plans:
/// the graph's own branches, tags and private namespace
/// ([`GraphRefNamespace::owns_ref`]), plus the graph's per-worktree workspace
/// pointer. The shared pointer ([`WORKTREE_WORKSPACE_REF`]) is allowed too: an
/// earlier version, which did not yet keep one per graph, may have named it in
/// a co-tenant graph's journal. `owns_ref` grew broader `refs/worktree/acetone/`
/// ownership for gc classification (acetone-6g5.10), but a recovery journal's
/// swing surface must not widen with it: within `refs/worktree/` the workspace
/// pointer stays the ONLY swing target — never merge state or future
/// per-worktree refs. Any other ref in a journal — the user's code branch,
/// another co-tenant graph's refs — is foreign and must never be applied by
/// recovery (acetone-w9uu).
fn migrate_may_swing(namespace: &GraphRefNamespace, name: &str) -> bool {
    if name.starts_with("refs/worktree/") {
        return name == namespace.workspace_ref() || name == WORKTREE_WORKSPACE_REF;
    }
    namespace.owns_ref(name)
}

/// Validate every journalled swing before any of it is applied — the security
/// boundary for a migrate journal, which is untrusted on-disk state that may
/// have been crafted (acetone-w9uu). A journal is refused, and **kept**, if any
/// swing:
///
/// 1. names a ref this graph may not swing ([`migrate_may_swing`]) — e.g. a
///    crafted journal naming the user's `refs/heads/main` in co-tenant mode,
///    which a routine `migrate` would otherwise repoint before its guards; or
/// 2. moves a ref to a target that names no object in the store — defence in
///    depth, since [`Hash::from_hex`] accepts any 40-hex string, so a bogus
///    hash could otherwise dangle a ref.
///
/// The refusal returns before any ref moves, so the repository and the journal
/// are left exactly as found — the same refuse-and-keep semantics as a ref
/// moved externally. The same check runs when [`rewrite_history`] first
/// journals its freshly-planned swings, so a legitimate run and a recovered run
/// share one validation point.
fn validate_journal_swings(repo: &Repository, swings: &[RefSwing]) -> Result<(), GraphError> {
    let namespace = repo.namespace();
    for swing in swings {
        if !migrate_may_swing(namespace, &swing.name) {
            return Err(GraphError::Migrate(format!(
                "migration journal names ref {:?}, which is not owned by this graph — refusing to \
                 apply it. A migration only ever swings the graph's own branches, tags and \
                 workspace, so a journal naming a foreign ref is not one this graph wrote. \
                 Resolve it by hand, then delete {:?} to clear the journal",
                swing.name,
                namespace.migrate_journal_ref(),
            )));
        }
        if !repo.store().contains_object(&swing.new)? {
            return Err(GraphError::Migrate(format!(
                "migration journal swings ref {:?} to {}, which names no object in the store — \
                 refusing to dangle the ref. Resolve it by hand, then delete {:?} to clear the \
                 journal",
                swing.name,
                swing.new.to_hex(),
                namespace.migrate_journal_ref(),
            )));
        }
    }
    Ok(())
}

/// Complete the ref swing of an interrupted migration, if one is journalled:
/// every journalled ref still at its old value is moved to its recorded new
/// value (in one batched transaction), then the journal is cleared. A ref at
/// **neither** journalled value was moved by something else while the
/// migration lay interrupted — that is refused, keeping the journal, because
/// completing the swing would discard the foreign update. Another worktree with
/// a workspace is refused in the same way, before any ref moves: it may have
/// been written in since, or be the one the migration was interrupted in, whose
/// workspace only it can move. Returns the journal, if there was one.
fn recover_pending(repo: &Repository) -> Result<Option<MigrateJournal>, GraphError> {
    let Some(journal) = pending_migration(repo)? else {
        return Ok(None);
    };
    // The journal is untrusted on-disk state: refuse (and keep) any journal
    // that names a foreign ref or a non-existent target before applying a
    // single swing (acetone-w9uu).
    validate_journal_swings(repo, &journal.swings)?;
    let store = repo.store();
    let mut current = Vec::with_capacity(journal.swings.len());
    for swing in &journal.swings {
        current.push(store.read_ref(&swing.name)?);
    }
    let unfinished = journal
        .swings
        .iter()
        .zip(&current)
        .any(|(swing, current)| current.as_ref() != Some(&swing.new));
    if unfinished {
        check_no_other_workspace(repo, true)?;
        // A merge begun since holds a commit of the old history, and resolved
        // to this side it leaves the workspace at its journalled value.
        if repo.merge_head()?.is_some() {
            return Err(GraphError::Migrate(
                "cannot finish an interrupted migration during a merge, which could not be \
                 completed afterwards. Run `acetone merge --abort`, then migrate again"
                    .into(),
            ));
        }
    }
    let mut remaining: Vec<RefSwing> = Vec::new();
    for (swing, current) in journal.swings.iter().zip(current) {
        if current.as_ref() == Some(&swing.new) {
            continue; // already swung before the interruption
        }
        if current == swing.expected {
            remaining.push(swing.clone());
        } else {
            return Err(GraphError::Migrate(format!(
                "interrupted migration: ref {:?} now points at {} — neither its pre-migration \
                 value ({}) nor its journalled rewrite ({}); it was moved while the migration \
                 lay interrupted. Resolve the ref by hand, then delete {:?} to clear the journal",
                swing.name,
                current.map_or_else(|| "nothing".to_owned(), |h| h.to_hex()),
                swing
                    .expected
                    .map_or_else(|| "created".to_owned(), |h| h.to_hex()),
                swing.new.to_hex(),
                repo.namespace().migrate_journal_ref(),
            )));
        }
    }
    store.write_refs_atomic(&remaining)?;
    store.delete_ref(repo.namespace().migrate_journal_ref())?;
    Ok(Some(journal))
}

/// Refuse while another worktree has a workspace of this graph, or an
/// unfinished merge, as only this worktree's can follow the history.
/// `interrupted` says that a migration is waiting to be finished.
fn check_no_other_workspace(repo: &Repository, interrupted: bool) -> Result<(), GraphError> {
    let namespace = repo.namespace();
    let mut names = vec![namespace.workspace_ref(), namespace.merge_head_ref()];
    // The names from before the split by graph hold this graph's state only if
    // it is the only one.
    if repo.is_sole_graph()? {
        names.extend(namespace.legacy_workspace_ref());
        names.extend(namespace.legacy_merge_head_ref());
    }
    let worktrees = repo.store().other_worktrees_with_ref(&names)?;
    if worktrees.is_empty() {
        Ok(())
    } else {
        Err(GraphError::OtherWorkspaces {
            worktrees,
            interrupted,
        })
    }
}

/// The prefix for one more migration's backup refs: `<prefix><n>/`, with `n`
/// one more than the highest in use.
fn next_backup_prefix(repo: &Repository) -> Result<String, GraphError> {
    let prefix = repo.namespace().migrate_backup_prefix();
    let last = repo
        .store()
        .list_refs(prefix)?
        .iter()
        .filter_map(|(name, _)| name.strip_prefix(prefix)?.split('/').next()?.parse().ok())
        .max()
        .unwrap_or(0u64);
    Ok(format!("{prefix}{}/", last.saturating_add(1)))
}

/// One ref to migrate: its old target, the chain of annotated-tag objects
/// from the ref to the commit (outermost first; empty for a ref pointing
/// straight at a commit), and the peeled commit.
struct RefPlan {
    name: String,
    old_target: Hash,
    tag_chain: Vec<(Hash, TagObject)>,
    commit: Hash,
}

/// Rewrite all history reachable from the graph's branch and tag namespaces
/// under `transform`, producing new hashes, and repoint every such ref — and
/// the default workspace — at the rewritten commits (rewriting any
/// annotated-tag objects along the way).
///
/// Requires a clean, non-merging workspace, and no other worktree with one. All
/// ref swings, the workspace and the backup refs included, are journalled and
/// applied as one batched transaction — see the module docs on crash safety. If
/// a previous migration was interrupted mid-swing, this first completes it from
/// the journal; an error after that is a [`GraphError::AfterRecovery`].
/// Deterministic: the same repository and transform always yield the same new
/// hashes, so re-running is idempotent.
pub fn rewrite_history(
    repo: &Repository,
    transform: &dyn FormatTransform,
) -> Result<MigrateReport, GraphError> {
    rewrite_history_with_hook(repo, transform, |_| Ok(()))
}

/// [`rewrite_history`]'s body, with a test seam: `after_journal` runs once the
/// journal is written and before any ref moves, and an error from it stops
/// there, as a crash would.
#[doc(hidden)]
pub fn rewrite_history_with_hook(
    repo: &Repository,
    transform: &dyn FormatTransform,
    after_journal: impl FnOnce(&MigrateJournal) -> Result<(), GraphError>,
) -> Result<MigrateReport, GraphError> {
    let _lock = WriteLock::acquire(repo.store().git_dir())?;
    // Complete any interrupted migration first: the crashed state legitimately
    // reads as dirty (refs swung, workspace lagging), so recovery must run
    // before the guards. Recovery-then-rerun leans on transform idempotence:
    // after the journalled swing completes, THIS invocation's transform runs
    // over the already-migrated history, which is a no-op for an idempotent
    // transform like `Rechunk` (same params ⇒ same hashes). A future
    // non-idempotent transform (one whose double application differs from a
    // single one) must not be re-applied blindly here — it would need to
    // detect already-current commits, or compare itself with the one the
    // journal names.
    let recovered = recover_pending(repo)?;
    let backups = recovered
        .as_ref()
        .map(|journal| journal.backup_prefix(repo.namespace()));
    let result = rewrite_locked(repo, transform, after_journal);
    match (result, backups) {
        (Ok(report), _) => Ok(MigrateReport {
            recovered,
            ..report
        }),
        (Err(source), Some(backups)) => Err(GraphError::AfterRecovery {
            backups,
            source: Box::new(source),
        }),
        (Err(err), None) => Err(err),
    }
}

/// One migration, with the writer lock held and none left to finish.
fn rewrite_locked(
    repo: &Repository,
    transform: &dyn FormatTransform,
    after_journal: impl FnOnce(&MigrateJournal) -> Result<(), GraphError>,
) -> Result<MigrateReport, GraphError> {
    check_no_other_workspace(repo, false)?;

    // Hash what is read (module docs, "Damaged objects"). The checked-out
    // commit and the workspace go first, because the dirty check below reads
    // them without hashing, and would take damage for an uncommitted change.
    let store = &repo.store().verifying_reads();
    if let Some(head) = repo.head_commit()? {
        store.read_commit(&head)?;
    }
    if let Some(target) = repo.workspace_ref_target()? {
        read_manifest_chunk(store, &store.workspace_manifest_hash(&target)?)?;
    }

    // The rewrite resets the workspace, so refuse to run over uncommitted or
    // mid-merge state. A merge whose conflicts are all resolved has only its
    // head left to show for it.
    if repo.merge_head()?.is_some() || repo.workspace_manifest()?.conflicts.is_some() {
        return Err(GraphError::MergeInProgress);
    }
    if repo.is_dirty()? {
        return Err(GraphError::DirtyWorkspace);
    }

    let namespace = repo.namespace();
    let mut refs: Vec<(String, Hash)> = Vec::new();
    refs.extend(store.list_refs(namespace.branch_prefix())?);
    refs.extend(store.list_refs(namespace.tag_prefix())?);

    // Peel every ref through any annotated-tag chain to its commit, refusing
    // up front — before any object is written or ref moved — anything the
    // migration could not rewrite completely (safe-by-default): a signed tag,
    // a target that is not a commit, a pathological tag chain.
    let plans: Vec<RefPlan> = refs
        .iter()
        .map(|(name, target)| peel_ref(store, name, *target))
        .collect::<Result<_, _>>()?;

    let order = topo_order(store, &plans)?;

    // Rewrite each commit, parents-first, remapping parents to their rewrites.
    let mut mapping: HashMap<Hash, Hash> = HashMap::new();
    let mut read_back: HashSet<Hash> = HashSet::new();
    for old_id in &order {
        let commit = store.read_commit(old_id)?.ok_or_else(|| {
            GraphError::Migrate(format!("reachable commit {old_id} vanished mid-rewrite"))
        })?;
        let old_manifest = Manifest::decode(&commit.manifest)?;
        // Recording the labels is what makes a version-1 manifest version 2, and
        // a transform need not have done it. Nor need it have looked at what its
        // new maps do to the declared types, and nothing else would (ADR-0141).
        let new_manifest = transform
            .transform(store, &old_manifest)
            .and_then(|manifest| match manifest.secondary_labels {
                LabelMap::Unrecorded => crate::secondary::recorded(store, manifest, None),
                _ => crate::mistyped::judged(store, manifest, None),
            })
            .map_err(|e| {
                GraphError::Migrate(format!("commit {old_id} cannot be rewritten: {e}"))
            })?;
        let manifest_bytes = new_manifest.encode();
        let anchors = manifest_chunk_set(store, &new_manifest)?;
        for chunk in &anchors {
            if read_back.insert(*chunk) {
                store.get(chunk)?;
            }
        }
        let new_parents: Vec<Hash> = commit
            .parents
            .iter()
            .map(|p| {
                mapping.get(p).copied().ok_or_else(|| {
                    GraphError::Migrate(format!("parent {p} was not rewritten before its child"))
                })
            })
            .collect::<Result<_, _>>()?;
        // The commit's own text, not today's: releases differ in what they
        // write, and a commit with nothing to repair must keep its hash.
        let summary = store.commit_summary(old_id)?;
        let mut spec = RewriteCommit::new(
            &manifest_bytes,
            summary.as_deref().unwrap_or(COMMIT_README),
            &commit.message,
            &commit.author,
            &commit.committer,
        );
        spec.parents = &new_parents;
        spec.anchors = &anchors;
        let new_id = store.rewrite_commit(&spec)?;
        mapping.insert(*old_id, new_id);
    }

    // Rewrite annotated-tag chains innermost-first (objects only — no ref
    // moves yet) and compute each ref's new target. Chains are memoised per
    // tag object, so a tag reachable through several refs is rewritten once
    // (and counted once).
    let mut tag_mapping: HashMap<Hash, Hash> = HashMap::new();
    let mut swings: Vec<RefSwing> = Vec::new();
    let mut backups: Vec<RefSwing> = Vec::new();
    let backup_prefix = next_backup_prefix(repo)?;
    for plan in &plans {
        let mut new_target = *mapping.get(&plan.commit).ok_or_else(|| {
            GraphError::Migrate(format!(
                "ref {:?} target {} was not rewritten",
                plan.name, plan.commit
            ))
        })?;
        for (old_tag_id, tag) in plan.tag_chain.iter().rev() {
            new_target = match tag_mapping.get(old_tag_id) {
                Some(new_id) => *new_id,
                None => {
                    let new_id = store.rewrite_tag(tag, &new_target)?;
                    tag_mapping.insert(*old_tag_id, new_id);
                    new_id
                }
            };
        }
        if new_target != plan.old_target {
            let kept_as = match (namespace.branch_name(&plan.name), &plan.name) {
                (Some(branch), _) => format!("heads/{branch}"),
                (None, name) => format!("tags/{}", namespace.tag_name(name).unwrap_or(name)),
            };
            backups.push(RefSwing {
                name: format!("{backup_prefix}{kept_as}"),
                expected: None,
                new: plan.old_target,
            });
            swings.push(RefSwing {
                name: plan.name.clone(),
                expected: Some(plan.old_target),
                new: new_target,
            });
        }
    }

    let refs_updated = swings.len();
    let mut swings = [backups, swings].concat();

    // The default workspace follows the rewritten head in the same swing, so
    // the repository moves in one step (the workspace was clean, i.e. equal
    // to the old head). A *virtual* workspace — no per-worktree or legacy
    // ref materialised, e.g. a fresh `git worktree add` (acetone-ayq) — needs
    // no swing and stays virtual: it reads the checked-out commit's manifest,
    // so it follows the branch swing automatically. When only the legacy
    // shared ref exists, the swing materialises the per-worktree ref at the
    // rewritten head (the same shadowing upgrade every workspace write
    // performs, ADR-0014).
    // A detached HEAD does not follow the rewrite, so neither does its
    // workspace.
    if repo.current_branch()?.is_some()
        && let Some(old_head) = repo.head_commit()?
        && repo.workspace_ref_target()?.is_some()
    {
        let new_head = *mapping.get(&old_head).ok_or_else(|| {
            GraphError::Migrate(format!("head commit {old_head} was not rewritten"))
        })?;
        let manifest_hash = repo.commit_manifest_hash(&new_head)?;
        let start = acetone_store::WorkspaceStart::Commit(new_head);
        let tree = repo.workspace_tree_for(&manifest_hash, Some(&start))?;
        // A linked worktree's workspace needs its anchor in the common
        // directory to follow it, or a `git gc` run elsewhere could delete
        // the new tree (ADR-0044).
        let anchor = repo.worktree_anchor_ref()?;
        for name in [Some(namespace.workspace_ref()), anchor.as_deref()]
            .into_iter()
            .flatten()
        {
            let current = store.read_ref(name)?;
            if current != Some(tree) {
                swings.push(RefSwing {
                    name: name.to_owned(),
                    expected: current,
                    new: tree,
                });
            }
        }
    }

    // Journal, swing atomically, clear the journal (module docs, phases 2-4).
    if !swings.is_empty() {
        // Same validation the recovery path applies, so a legitimate run and a
        // recovered run share one point of truth for "what may migrate swing".
        // These freshly-planned swings are trusted by construction; the check
        // is a cheap internal invariant guard (acetone-w9uu).
        validate_journal_swings(repo, &swings)?;
        // The rewrite can take a while, and another worktree has its own lock.
        check_no_other_workspace(repo, false)?;
        let journal = MigrateJournal {
            transform: Some(transform.describe()),
            swings,
        };
        let blob = store.put(&journal.encode())?;
        let journal_ref = namespace.migrate_journal_ref();
        store.write_ref(journal_ref, None, &blob)?;
        after_journal(&journal)?;
        store.write_refs_atomic(&journal.swings)?;
        store.delete_ref(journal_ref)?;
    }

    Ok(MigrateReport {
        commits_rewritten: mapping.iter().filter(|(old, new)| old != new).count(),
        refs_updated,
        tags_rewritten: tag_mapping.iter().filter(|(old, new)| old != new).count(),
        backup_prefix: (refs_updated > 0).then_some(backup_prefix),
        recovered: None,
    })
}

/// Peel one ref through its (possibly empty) chain of annotated-tag objects
/// to the commit behind it, collecting the chain for rewriting. Refusals are
/// deliberate and total, before the migration writes anything:
/// a signed tag anywhere in the chain ([`acetone_store::StoreError::SignedTag`],
/// with the tag's recorded name), a chain deeper than [`MAX_TAG_PEEL_DEPTH`],
/// a peeled target that is not an acetone commit ([`GraphError::NotACommit`]),
/// or a tag, commit, tree or manifest on the way that is damaged (the store's
/// own error, which says so).
fn peel_ref(store: &GitStore, name: &str, target: Hash) -> Result<RefPlan, GraphError> {
    let mut tag_chain: Vec<(Hash, TagObject)> = Vec::new();
    let mut current = target;
    loop {
        if tag_chain.len() >= MAX_TAG_PEEL_DEPTH {
            return Err(GraphError::Migrate(format!(
                "ref {name:?} is an annotated-tag chain deeper than {MAX_TAG_PEEL_DEPTH} levels"
            )));
        }
        match store.read_tag(&current)? {
            Some(tag) => {
                if tag.signed {
                    return Err(GraphError::Migrate(format!(
                        "ref {name:?} is (or wraps) the signed tag {:?}: rewriting it would \
                         invalidate the signature. Delete or replace the tag, then re-run \
                         migrate",
                        tag.name
                    )));
                }
                let next = tag.target;
                tag_chain.push((current, tag));
                current = next;
            }
            None => break,
        }
    }
    // Any failure here aborts the whole migration before any object is
    // rewritten or any ref is swung. A sound blob, tree or foreign commit is
    // the ref's fault; anything else is the object's.
    let not_a_commit = || GraphError::NotACommit {
        name: name.to_owned(),
    };
    match store.read_commit(&current) {
        Ok(Some(_)) => {}
        Ok(None) | Err(StoreError::Corrupt { .. }) => return Err(not_a_commit()),
        Err(StoreError::WrongObjectKind { hash, .. }) if hash == current => {
            // It may be a commit whose stored copy is now something else, which
            // only hashing it tells: a blob through `get`, a tree through
            // `workspace_manifest_hash`.
            for read in [
                store.get(&current).map(drop),
                store.workspace_manifest_hash(&current).map(drop),
            ] {
                if let Err(err @ StoreError::HashMismatch { .. }) = read {
                    return Err(err.into());
                }
            }
            return Err(not_a_commit());
        }
        Err(err) => return Err(err.into()),
    }
    Ok(RefPlan {
        name: name.to_owned(),
        old_target: target,
        tag_chain,
        commit: current,
    })
}

/// Collect every commit reachable from the plans' peeled commits and return
/// them in a topological order with parents before children.
fn topo_order(store: &GitStore, plans: &[RefPlan]) -> Result<Vec<Hash>, GraphError> {
    // Reachable set with each commit's parents.
    let mut parents_of: HashMap<Hash, Vec<Hash>> = HashMap::new();
    let mut stack: Vec<Hash> = plans.iter().map(|plan| plan.commit).collect();
    while let Some(h) = stack.pop() {
        if parents_of.contains_key(&h) {
            continue;
        }
        let commit = store
            .read_commit(&h)?
            .ok_or_else(|| GraphError::Migrate(format!("reachable commit {h} is absent")))?;
        for parent in &commit.parents {
            stack.push(*parent);
        }
        parents_of.insert(h, commit.parents);
    }

    // Kahn's algorithm; a sorted ready-set makes the order deterministic.
    let mut children: HashMap<Hash, Vec<Hash>> = HashMap::new();
    let mut indegree: HashMap<Hash, usize> = HashMap::new();
    for (h, parents) in &parents_of {
        indegree.insert(*h, parents.len());
        for parent in parents {
            children.entry(*parent).or_default().push(*h);
        }
    }
    let mut ready: BTreeSet<Hash> = indegree
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(h, _)| *h)
        .collect();
    let mut order = Vec::with_capacity(parents_of.len());
    while let Some(h) = ready.iter().next().copied() {
        ready.remove(&h);
        order.push(h);
        if let Some(cs) = children.get(&h) {
            for c in cs {
                let d = indegree
                    .get_mut(c)
                    .expect("every child has an indegree entry");
                *d -= 1;
                if *d == 0 {
                    ready.insert(*c);
                }
            }
        }
    }
    if order.len() != parents_of.len() {
        return Err(GraphError::Migrate(
            "commit graph has a cycle (impossible for git history)".into(),
        ));
    }
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes(&[byte; 20]).expect("hash")
    }

    #[test]
    fn journal_round_trips_including_creates() {
        let mut journal = MigrateJournal {
            transform: Some("rechunk a=1".into()),
            swings: vec![
                RefSwing {
                    name: "refs/heads/main".into(),
                    expected: Some(hash(1)),
                    new: hash(2),
                },
                RefSwing {
                    name: "refs/worktree/acetone/workspace".into(),
                    expected: None, // a create
                    new: hash(3),
                },
            ],
        };
        let decoded = MigrateJournal::decode(&journal.encode()).expect("decode");
        assert_eq!(decoded, journal);
        // As earlier versions wrote it.
        journal.transform = None;
        let encoded = journal.encode();
        assert!(encoded.starts_with(b"acetone-migrate-journal v1\n01"));
        assert_eq!(MigrateJournal::decode(&encoded).expect("decode"), journal);
        // A description cannot add a line.
        journal.transform = Some("a\nb\rc".into());
        let decoded = MigrateJournal::decode(&journal.encode()).expect("decode");
        assert_eq!(decoded.transform.as_deref(), Some("a b c"));
        assert_eq!(decoded.swings, journal.swings);
    }

    #[test]
    fn journal_rejects_unknown_headers_and_malformed_lines() {
        let refused = |journal: &[u8], why: &str| {
            let error = MigrateJournal::decode(journal).expect_err("refused");
            assert!(error.to_string().contains(why), "{error}");
        };
        let header = "unrecognised header";
        refused(b"acetone-migrate-journal v999\n", header);
        refused(b"", header);
        refused(b"\xff\xfe", "not UTF-8");
        let unnamed = format!("{JOURNAL_HEADER}\n");
        refused(unnamed.as_bytes(), "does not name its transform");
        let missing_field = format!("{JOURNAL_HEADER}\ntransform t\nonly-one-field\n");
        refused(
            missing_field.as_bytes(),
            "malformed migration journal line \"only-one-field\"",
        );
        let bad_hex = format!("{JOURNAL_HEADER_V1}\nzz zz refs/heads/main\n");
        refused(bad_hex.as_bytes(), "invalid hash");
    }
}
