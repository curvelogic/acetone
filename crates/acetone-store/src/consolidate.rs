//! Periodic garbage-collecting consolidation: acetone's own `gc` (ADR-0011,
//! bead acetone-63m.13).
//!
//! Per-commit writes land as loose objects (git-clean, cheap). The retention
//! win — recovering the ~7.1× that git's own pack heuristics leave on the
//! table for content-addressed chunks — comes from periodically rewriting the
//! reachable object set into **one self-contained pack** whose entries are
//! REF_DELTAs against acetone's hand-chosen predecessors
//! ([`GitStore::record_base_hints`]). The trees that anchor each version's
//! chunks need no hints: the walk over the history comes to each just after the
//! one it replaced (ADR-0138).
//!
//! # Representation-only (normative)
//!
//! Consolidation never changes any object's bytes, so every object ID — and
//! therefore every prolly-tree root hash and the invariants above it — is
//! preserved exactly. Two mechanisms make this robust rather than merely
//! intended: the pack writer validates every delta against the true object
//! bytes before emitting it ([`crate::pack`]), and pruning deletes a stored
//! representation only after confirming the object is in the freshly written
//! pack, or, for one in an earlier pack that nothing reaches, after writing it
//! out as a loose object (ADR-0093). A wrong or stale base hint can only cost delta quality, never
//! correctness.
//!
//! # No git subprocess
//!
//! The store opens repositories reduced-trust with gix's process-spawning
//! features disabled, so consolidation shells out to nothing: it builds the
//! pack and a native v2 index itself and writes them straight into
//! `objects/pack`. Bases are only chosen from within the packed set, so the
//! pack is self-contained and needs no `git index-pack --fix-thin` pass.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead as _, BufReader, Read, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gix::ObjectId;

use crate::error::{StoreError, reason};
use crate::expire::{Expired, Named, Place, files_in, push_children};
use crate::git::GitStore;
use crate::hash::Hash;
use crate::pack::{self, Base, Chain, PackEntry, PackWriter};

/// Whole anchor cadence: a delta chain is broken with a whole object every
/// this many links, bounding the cost of a point read (ADR-0011). The
/// validation note's depth-100 chains read correctly but are the extreme.
const MAX_CHAIN: usize = 32;

/// How many bytes of anchor trees a run holds as delta bases. An anchor tree is
/// about 66 bytes a chunk (102 for SHA-256), so this does for a graph of a million
/// chunks (650,000). A tree that does not fit is not held, and the next version of
/// it has no base.
const MAX_HELD_ANCHORS: usize = 64 * 1024 * 1024;

/// Sidecar file (under the common git dir) recording `(new, base)` predecessor
/// hints for consolidation. A local optimisation cache, not a ref and not
/// transferred by clone/push; losing it costs delta quality, never
/// correctness.
const HINTS_FILE: &str = "acetone-pack-bases";

/// Sidecar file listing the pack stems consolidation has written, so a later
/// run can supersede them.
const PACKS_FILE: &str = "acetone-consolidation-packs";

/// Tuning for [`GitStore::consolidate`].
///
/// `#[non_exhaustive]`: build with [`ConsolidateOptions::default`] and assign
/// fields, so new knobs never break callers.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ConsolidateOptions {
    /// Delete loose object files once they are safely in the new pack.
    pub prune_loose: bool,
    /// Delete earlier consolidation packs this store wrote. Everything
    /// reachable in them is in the new pack; anything else is written out as a
    /// loose object first (ADR-0093).
    pub prune_superseded_packs: bool,
    /// Delete acetone's unreachable objects once this long has passed since a
    /// run first saw them unreachable and since they were last written
    /// (ADR-0095). `None` deletes none and forgets nothing.
    ///
    /// Zero deletes them at once, and is only safe while nothing else reads or
    /// writes the repository.
    pub expire_unreachable: Option<Duration>,
    /// Whether every object in the repository is the graph's. If not, only
    /// objects that are recognisably acetone's are ever deleted.
    /// [`GitStore::consolidate`] sets this itself.
    pub whole_repository: bool,
}

/// How long an unreachable object is kept unless the caller says otherwise:
/// two weeks, as git does.
pub const DEFAULT_EXPIRY: Duration = Duration::from_secs(14 * 24 * 60 * 60);

impl Default for ConsolidateOptions {
    fn default() -> Self {
        ConsolidateOptions {
            prune_loose: true,
            prune_superseded_packs: true,
            expire_unreachable: Some(DEFAULT_EXPIRY),
            whole_repository: false,
        }
    }
}

/// What one [`GitStore::consolidate`] run did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConsolidateStats {
    /// Reachable objects written into the pack.
    pub objects: usize,
    /// Objects stored as REF_DELTAs against a chosen base.
    pub deltas: usize,
    /// Objects stored whole.
    pub whole: usize,
    /// Size of the written pack in bytes (excluding the index).
    pub pack_bytes: u64,
    /// Loose object files deleted.
    pub pruned_loose: usize,
    /// Prior consolidation packs deleted.
    pub pruned_packs: usize,
    /// Unreachable objects written out as loose objects from the packs deleted.
    pub unpacked: usize,
    /// Prior consolidation packs kept: a ref outside the graph needs an object
    /// the new pack does not have, an object could not be read back intact, the
    /// index is damaged, or it is lost and reachable objects are missing.
    pub kept_packs: usize,
    /// Unreachable objects deleted because their grace period was over.
    pub expired: usize,
    /// acetone's unreachable objects this run kept: still inside the grace
    /// period, or past it when something that stays may need them.
    pub unexpired: usize,
    /// Why unreachable objects were left alone, if they were to be deleted:
    /// something a ref needs is missing or a pack's index is damaged, so not
    /// everything in use could be found, or the repository's configuration
    /// forbids it.
    pub expiry_skipped: Option<&'static str>,
}

/// A topological emission plan: the order to write objects in (every base
/// before its dependents) and each object's chosen delta base.
struct Plan {
    order: Vec<ObjectId>,
    base: HashMap<ObjectId, ObjectId>,
}

/// What [`GitStore::supersede_packs`] did.
#[derive(Default)]
struct Retired {
    packs: usize,
    unpacked: HashSet<ObjectId>,
    kept: usize,
}

impl GitStore {
    /// Record predecessor hints `(new_chunk, base)` for a future
    /// [`consolidate`](GitStore::consolidate).
    ///
    /// These come from the prolly layer, which knows each rewritten chunk's
    /// predecessor at write time (bead acetone-63m.13). They are appended to a
    /// **local** sidecar cache — not a ref, never transferred — so losing them
    /// only makes a later consolidation store more objects whole. Idempotent
    /// in effect: consolidation keeps the last base recorded for each new
    /// object and ignores hints whose endpoints are not both reachable.
    pub fn record_base_hints(&self, hints: &[(Hash, Hash)]) -> Result<(), StoreError> {
        if hints.is_empty() {
            return Ok(());
        }
        let path = self.sidecar_path(HINTS_FILE);
        let mut buf = String::with_capacity(hints.len() * 84);
        for (new, base) in hints {
            if new == base {
                continue; // a self-hint would only ever be a no-op
            }
            buf.push_str(&new.to_hex());
            buf.push(' ');
            buf.push_str(&base.to_hex());
            buf.push('\n');
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| StoreError::backend("opening base-hint log", e))?;
        file.write_all(buf.as_bytes())
            .map_err(|e| StoreError::backend("appending base-hint log", e))?;
        Ok(())
    }

    /// Rewrite the reachable object set into one self-contained pack whose
    /// entries are REF_DELTAs against the recorded predecessor hints, then
    /// prune the superseded loose objects and prior consolidation packs.
    ///
    /// Representation-only: every object's bytes, and therefore its address,
    /// are preserved exactly (see the module docs). Safe to interrupt — a
    /// partial run leaves the old representations intact, because pruning
    /// happens only after the new pack is durably `fsync`ed.
    ///
    /// Every object that goes into the pack is checked against its address as
    /// it is read, once. One that does not match fails the run with
    /// [`StoreError::HashMismatch`]: the half-written pack, which has a
    /// temporary name until it is complete, is deleted and nothing else has
    /// changed.
    ///
    /// Consolidations are **serialised** through a dedicated lock file
    /// (`<common-dir>/acetone-gc.lock`, the same `gix::lock` mechanism the ref
    /// writer uses) so two runs cannot race the sidecar pack-list
    /// read-modify-write; a second concurrent run backs off and then fails with
    /// [`StoreError::Backend`] rather than corrupting the tracking file. The
    /// lock is deliberately *not* the ref-write lock, so a long consolidation
    /// does not block commits; a commit racing a running consolidation is
    /// harmless — its new objects simply aren't in this run's pack (they stay
    /// loose and are never pruned, since pruning is gated on this run's pack)
    /// and are picked up by the next consolidation. Ordinary readers need no
    /// coordination.
    pub fn consolidate(&self, options: ConsolidateOptions) -> Result<ConsolidateStats, StoreError> {
        // Every ref is a graph root: this is the standalone reading — pack the
        // whole reachable set, no guard. Behaviour is identical to before the
        // graph-scoping seam existed.
        let options = ConsolidateOptions {
            whole_repository: true,
            ..options
        };
        self.consolidate_scoped(options, &|_name| true)
    }

    /// Consolidate, packing only objects reachable from refs the `is_graph_ref`
    /// predicate accepts (ADR-0051 reading B, `acetone-wao`). Objects reachable
    /// from *rejected* (non-graph, e.g. co-tenant code) refs form a **prune
    /// guard**: their loose copies are never deleted, so `gc` leaves storage the
    /// graph does not own exactly as it found it. A standalone repository passes
    /// an accept-all predicate (via [`Self::consolidate`]), for which the guard
    /// is empty and the packed set is the whole reachable set — byte-identical
    /// to the pre-scoping behaviour.
    pub fn consolidate_scoped(
        &self,
        options: ConsolidateOptions,
        is_graph_ref: &dyn Fn(&str) -> bool,
    ) -> Result<ConsolidateStats, StoreError> {
        // Serialise consolidations (and their sidecar updates) on this
        // repository; released when this call returns.
        let _gc_guard = gix::lock::Marker::acquire_to_hold_resource(
            self.repo().common_dir().join("acetone-gc"),
            gix::lock::acquire::Fail::AfterDurationWithBackoff(std::time::Duration::from_secs(5)),
            None,
            0,
        )
        .map_err(|e| StoreError::backend("locking for consolidation", e))?;

        self.clear_leftovers(options.expire_unreachable.unwrap_or(DEFAULT_EXPIRY))?;

        // Before the refs are read, so that a hint added from here on, which may
        // be about chunks those refs do not reach, stays in the file.
        let hints_before = self.hints_len()?;
        // Split the refs into the graph's roots (what we pack) and the rest
        // (the prune guard — objects we must not disturb).
        let (pack_roots, guard_roots) = self.classify_ref_roots(is_graph_ref)?;

        // Everything but chunks goes into the pack as the walk reads it, and
        // the chunks after, so that no body is read twice. Nothing is
        // installed or deleted until the pack is whole and durable: on an
        // error the file is dropped with `temp`.
        let pack_dir = self.objects_dir().join("pack");
        std::fs::create_dir_all(&pack_dir)
            .map_err(|e| StoreError::backend("creating objects/pack", e))?;
        let writing = |e| StoreError::backend("writing pack", e);
        let temp = TempPack::new(&pack_dir, self.object_hash());
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp.0)
            .map_err(writing)?;
        let mut pack =
            PackWriter::new(file, self.object_hash(), self.read_limit()).map_err(writing)?;
        let mut anchors = LastAnchors::new(MAX_HELD_ANCHORS);
        let (reachable, graph_complete) =
            self.reachable_from(&pack_roots, &mut |oid, kind, place, data| {
                let entry = PackEntry {
                    oid,
                    kind,
                    data: &data,
                    base: anchors.base(kind, place),
                };
                let chain = pack.add(&entry).map_err(writing)?;
                anchors.written(oid, kind, place, data, chain);
                Ok(())
            })?;
        drop(anchors);
        let (guarded, guard_complete) =
            self.reachable_from(&guard_roots, &mut |_, _, _, _| Ok(()))?;
        let guard: HashSet<ObjectId> = guarded.into_iter().map(|(oid, _)| oid).collect();
        let present: HashSet<ObjectId> = reachable.iter().map(|(oid, _)| *oid).collect();
        let chunks: HashSet<ObjectId> = reachable
            .into_iter()
            .filter(|(_, kind)| *kind == gix::object::Kind::Blob)
            .map(|(oid, _)| oid)
            .collect();
        let hints = self.load_hints(&chunks, &guard)?;
        self.pack_chunks(Plan::build(&chunks, &hints.packed), &mut pack)?;
        drop(chunks);
        let pack = pack.finish().map_err(writing)?;
        let idx = pack::write_idx(self.object_hash(), &pack)
            .map_err(|e| StoreError::corrupt("consolidation index", e))?;

        // Pruning is gated on the OIDs the pack *actually* indexes, never on
        // what we intended to write, so a planning bug can never delete the
        // last copy of an object the pack omitted. As a loud tripwire for such
        // a bug, refuse to prune unless the pack covers the whole reachable set
        // (it must: one entry per reachable object).
        let packed: HashSet<ObjectId> = pack.oids().collect();
        if packed.len() != present.len() {
            return Err(StoreError::corrupt(
                "consolidation pack",
                format!(
                    "pack indexes {} objects but {} are reachable; refusing to prune",
                    packed.len(),
                    present.len()
                ),
            ));
        }

        let stem = format!("pack-{}", pack.trailer);
        // Track it first: if the run dies at any later point, an untracked pack
        // with a `.keep` would never be retired.
        self.record_pack_stem(&stem)?;
        self.install_pack(&stem, &temp.0, &idx)?;
        self.compact_hints(&hints, hints_before)?;

        let pruned_loose = if options.prune_loose {
            self.prune_loose(&packed, &guard)?
        } else {
            0
        };
        let retired = if options.prune_superseded_packs {
            self.supersede_packs(&stem, &packed, &guard, graph_complete && guard_complete)?
        } else {
            Retired::default()
        };

        // What a missing object referred to looks unreachable and is not, so
        // nothing is deleted while a ref needs something that is not there.
        let complete = graph_complete && guard_complete;
        let expiry_skipped = if options.expire_unreachable.is_none() {
            None
        } else if !complete {
            Some("an object that a ref needs is missing, so what else is in use is unknown")
        } else if self.objects_are_precious() {
            Some("the repository sets extensions.preciousObjects")
        } else {
            None
        };
        let expired = match options.expire_unreachable {
            Some(grace) if expiry_skipped.is_none() => {
                let mut reachable = present;
                reachable.extend(guard);
                self.expire_unreachable(
                    grace,
                    reachable,
                    &retired.unpacked,
                    options.whole_repository,
                )?
            }
            _ => Expired::default(),
        };

        Ok(ConsolidateStats {
            objects: packed.len(),
            deltas: pack.deltas,
            whole: pack.whole,
            pack_bytes: pack.len,
            pruned_loose,
            pruned_packs: retired.packs,
            unpacked: retired.unpacked.len(),
            kept_packs: retired.kept,
            expired: expired.deleted,
            unexpired: expired.waiting,
            expiry_skipped: expiry_skipped.or(expired.skipped),
        })
    }

    /// Resolve the repository's refs to root object ids, split by the
    /// `is_graph_ref` predicate: refs it accepts seed the set we pack, refs it
    /// rejects seed the prune guard. Symbolic chains are resolved to the named
    /// object (annotated tags are *not* peeled — the tag object is itself
    /// reachable); a dangling ref anchors nothing and is skipped. The predicate
    /// sees each ref's full name (e.g. `refs/heads/main`).
    pub(crate) fn classify_ref_roots(
        &self,
        is_graph_ref: &dyn Fn(&str) -> bool,
    ) -> Result<(Vec<ObjectId>, Vec<ObjectId>), StoreError> {
        let references = self
            .repo()
            .references()
            .map_err(|e| StoreError::backend("listing refs for consolidation", e))?;
        let all = references
            .all()
            .map_err(|e| StoreError::backend("iterating refs for consolidation", e))?;
        let mut pack_roots: Vec<ObjectId> = Vec::new();
        let mut guard_roots: Vec<ObjectId> = Vec::new();
        for reference in all {
            let mut reference =
                reference.map_err(|e| StoreError::corrupt("ref for consolidation", reason(&e)))?;
            let name = reference.name().as_bstr().to_string();
            if let Ok(id) = reference.follow_to_object() {
                let oid = id.detach();
                if is_graph_ref(&name) {
                    pack_roots.push(oid);
                } else {
                    guard_roots.push(oid);
                }
            }
        }
        // `references().all()` sees only THIS worktree's private refs
        // (`refs/worktree/*`) and HEAD; every OTHER worktree's — its
        // uncommitted graph workspace, merge state, or a detached HEAD —
        // is invisible here (acetone-6g5.10). Enumerate them and classify
        // each by NAME through the same predicate as common refs, so a
        // co-tenant code worktree's private state lands in the prune
        // GUARD (preserved in place, never drawn into the graph's pack —
        // ADR-0051 reading B) while the graph's own worktree refs are
        // packed. Per-worktree state this does NOT enumerate (e.g.
        // `refs/bisect/*` during a code bisect) is still never lost:
        // pruning only ever removes loose copies of objects in the
        // freshly installed pack, so un-enumerated roots keep their
        // objects loose and untouched — the invariant `prune_loose`
        // maintains and the `gc_never_deletes…` tripwire test pins.
        for (name, oid) in self.other_worktree_private_roots()? {
            if is_graph_ref(&name) {
                pack_roots.push(oid);
            } else {
                guard_roots.push(oid);
            }
        }
        Ok((pack_roots, guard_roots))
    }

    /// Resolve every OTHER worktree's private roots — `refs/worktree/*`
    /// and `HEAD` (a detached HEAD is a real root git itself treats as
    /// reachable) — by opening each worktree's repository view: every
    /// linked worktree, plus the MAIN worktree when consolidation runs
    /// from a linked one (its private refs are equally invisible from
    /// here). Returned as `(name, target)` pairs so the caller can
    /// classify ownership by ref name. A worktree gix lists but cannot
    /// open is an error — skipping it would silently expose its state
    /// to pruning; a half-created metadata directory gix does not list
    /// yet has no refs to lose (and its objects stay loose regardless).
    fn other_worktree_private_roots(&self) -> Result<Vec<(String, ObjectId)>, StoreError> {
        let mut roots = Vec::new();
        let mut collect = |wt_repo: gix::Repository| -> Result<(), StoreError> {
            let references = wt_repo
                .references()
                .map_err(|e| StoreError::backend("listing worktree refs", e))?;
            let private = references
                .prefixed("refs/worktree/")
                .map_err(|e| StoreError::backend("iterating worktree refs", e))?;
            for reference in private {
                let mut reference =
                    reference.map_err(|e| StoreError::corrupt("worktree ref", reason(&e)))?;
                let name = reference.name().as_bstr().to_string();
                if let Ok(id) = reference.follow_to_object() {
                    roots.push((name, id.detach()));
                }
            }
            // The worktree's HEAD: `head_id` resolves through a symref to
            // the branch tip (already classified via the common refs) and
            // yields the bare commit when detached; an unborn HEAD has no
            // object and is skipped.
            if let Ok(id) = wt_repo.head_id() {
                roots.push(("HEAD".to_owned(), id.detach()));
            }
            Ok(())
        };
        for proxy in self
            .repo()
            .worktrees()
            .map_err(|e| StoreError::backend("listing worktrees for consolidation", e))?
        {
            collect(
                proxy
                    .into_repo_with_possibly_inaccessible_worktree()
                    .map_err(|e| StoreError::backend("opening worktree for consolidation", e))?,
            )?;
        }
        if self.repo().common_dir() != self.repo().git_dir() {
            // Running from a linked worktree: the main worktree's private
            // refs live in the common dir's own ref store.
            // Same reduced-trust posture as every other open this store
            // performs (ADR-0034) — never ambient-config Full trust.
            let main = gix::open_opts(self.repo().common_dir(), Self::isolated_open_options())
                .map_err(|e| StoreError::backend("opening main worktree for consolidation", e))?;
            collect(main)?;
        }
        Ok(roots)
    }

    /// Enumerate every object reachable from `roots`, with its git kind. Walks
    /// the object graph iteratively (commits → tree + parents, trees → entries,
    /// tags → target) using only object decoding, so it needs no extra gix
    /// features and cannot overflow the stack on a hostile deep tree. The flag
    /// is whether every object named was found.
    ///
    /// `visit` is given the contents of everything but files. A blob that a tree
    /// lists as a file refers to nothing, so its body is not read here. Anything
    /// else is read and checked whatever its header says: a damaged commit can
    /// read as a blob, and what it leads to must not be taken for unreachable.
    fn reachable_from(
        &self,
        roots: &[ObjectId],
        visit: Visit<'_>,
    ) -> Result<(Vec<(ObjectId, gix::object::Kind)>, bool), StoreError> {
        use gix::object::Kind;

        let mut stack: Vec<Named> = roots.iter().map(|oid| Named::object(*oid)).collect();
        let mut seen: HashSet<ObjectId> = HashSet::new();
        // Files whose bodies were not read. One that is also named in another
        // way is read then.
        let mut files: HashSet<ObjectId> = HashSet::new();
        let mut complete = true;
        let mut out: Vec<(ObjectId, Kind)> = Vec::new();
        while let Some(Named { oid, file, place }) = stack.pop() {
            if seen.contains(&oid) || (file && files.contains(&oid)) {
                continue;
            }
            let hash = Hash::from_oid(oid);
            if file {
                let header = self.find_header(&hash)?;
                if header.is_some_and(|header| header.kind() == Kind::Blob) {
                    files.insert(oid);
                    continue;
                }
            }
            seen.insert(oid);
            let Some((kind, data)) = self.read_any_capped(&hash)? else {
                // A ref target or tag reference that is not actually present.
                // Nothing to pack; leave it out (git would report it broken,
                // but consolidation must not panic on a damaged repository).
                complete = false;
                continue;
            };
            push_children(oid, kind, &data, place, &mut stack)?;
            if kind != Kind::Blob {
                visit(oid, kind, place, data)?;
            }
            out.push((oid, kind));
        }
        files.retain(|oid| !seen.contains(oid));
        out.extend(files.into_iter().map(|oid| (oid, Kind::Blob)));
        Ok((out, complete))
    }

    /// Add the chunks to the pack in plan order, reading each one once. A
    /// chunk that others are deltas against is held until the last of those
    /// is written; the plan puts them soon after it.
    fn pack_chunks(&self, plan: Plan, pack: &mut PackWriter) -> Result<(), StoreError> {
        let mut bases = Bases::new(&plan);
        for oid in plan.order {
            let (kind, data) = self.read_any_capped(&Hash::from_oid(oid))?.ok_or_else(|| {
                StoreError::corrupt(
                    "consolidation",
                    "reachable object vanished mid-consolidation",
                )
            })?;
            let base = match plan.base.get(&oid) {
                Some(base) => {
                    let (data, chain) = bases.held.get(base).ok_or_else(|| {
                        StoreError::corrupt("consolidation", "a delta base was not written first")
                    })?;
                    Some(Base {
                        oid: *base,
                        data,
                        chain: *chain,
                    })
                }
                None => None,
            };
            let entry = PackEntry {
                oid,
                kind,
                data: &data,
                base,
            };
            let chain = pack
                .add(&entry)
                .map_err(|e| StoreError::backend("writing pack", e))?;
            bases.written(oid, plan.base.get(&oid), (data, chain));
        }
        Ok(())
    }

    /// Read the base-hint sidecar, keeping only hints whose endpoints are both
    /// reachable. Those whose endpoints are both to be packed are kept apart: a
    /// base outside the packed set could not be a self-contained pack's delta
    /// base. The last hint wins for each new object.
    fn load_hints(
        &self,
        chunks: &HashSet<ObjectId>,
        guard: &HashSet<ObjectId>,
    ) -> Result<Hints, StoreError> {
        let reading = |e| StoreError::backend("reading base-hint log", e);
        let mut file = match std::fs::File::open(self.sidecar_path(HINTS_FILE)) {
            Ok(file) => BufReader::new(file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Hints::default()),
            Err(e) => return Err(reading(e)),
        };
        let known = |oid: &ObjectId| chunks.contains(oid) || guard.contains(oid);
        let mut hints = Hints::default();
        let mut line: Vec<u8> = Vec::new();
        loop {
            line.clear();
            if file.read_until(b'\n', &mut line).map_err(reading)? == 0 {
                break;
            }
            // Parse defensively: a torn final line or stray content is skipped,
            // never fatal.
            let Some((new_hex, base_hex)) = std::str::from_utf8(&line)
                .ok()
                .and_then(|line| line.trim_end().split_once(' '))
            else {
                continue;
            };
            let (Ok(new), Ok(base)) = (Hash::from_hex(new_hex), Hash::from_hex(base_hex)) else {
                continue;
            };
            let (new, base) = (new.oid(), base.oid());
            if new == base {
                continue;
            }
            if chunks.contains(&new) && chunks.contains(&base) {
                hints.packed.insert(new, base);
            } else if known(&new) && known(&base) {
                hints.elsewhere.insert(new, base);
            }
        }
        Ok(hints)
    }

    /// The size of the base-hint sidecar, zero if there is none.
    fn hints_len(&self) -> Result<u64, StoreError> {
        match std::fs::metadata(self.sidecar_path(HINTS_FILE)) {
            Ok(meta) => Ok(meta.len()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(e) => Err(StoreError::backend("reading base-hint log", e)),
        }
    }

    /// Replace the first `before` bytes of the base-hint sidecar with `hints`,
    /// so that it holds a line for each reachable chunk that has a predecessor
    /// and not one for every chunk ever written.
    ///
    /// What follows was added since this run began, and may be about chunks no
    /// ref reached when the refs were read, so it stays as it is. Two kinds of
    /// hint are lost, which costs a larger pack and nothing else: those of a
    /// save that had recorded them when the run began and moved its ref after
    /// the refs were read, and, since writers take no lock, a line added in the
    /// moment before the rename.
    fn compact_hints(&self, hints: &Hints, before: u64) -> Result<(), StoreError> {
        if before == 0 {
            return Ok(());
        }
        let mut lines: Vec<String> = hints
            .packed
            .iter()
            .chain(&hints.elsewhere)
            .map(|(new, base)| format!("{new} {base}\n"))
            .collect();
        lines.sort_unstable();
        let mut body = lines.concat().into_bytes();
        let reading = |e| StoreError::backend("reading base-hint log", e);
        let mut file = std::fs::File::open(self.sidecar_path(HINTS_FILE)).map_err(reading)?;
        file.seek(SeekFrom::Start(before)).map_err(reading)?;
        file.read_to_end(&mut body).map_err(reading)?;
        self.replace_side_file(HINTS_FILE, &body)
    }

    /// Install the pack written at `temp`, and its index, into `objects/pack`,
    /// durably. `temp` is already `fsync`ed.
    ///
    /// Because consolidation prunes the old (loose) representations after this
    /// returns, the new pack must survive power loss before any pruning — so
    /// the bytes are `fsync`ed, not merely written into the page cache. git
    /// treats a pack as present only once its `.idx` exists, and then requires
    /// the `.pack`.
    ///
    /// **Idempotent.** The stem is content-addressed (`pack-<trailer>`), so an
    /// already-installed pack should be byte-for-byte what this call would
    /// produce. That is checked, not assumed from the name: the caller is about
    /// to delete the other copies of these objects. A file that matches is left
    /// alone. One that does not is damaged, and is replaced by the same atomic
    /// rename as a fresh one. It is never opened for writing: that would
    /// truncate a *live* pack, which may hold the only copy of its objects.
    ///
    /// **Atomic.** A fresh pack is written to a temp file, `fsync`ed, then
    /// published by an atomic rename, so the destination `.pack` is never a torn
    /// or truncated file even transiently. The `.pack` is published and its
    /// directory entry `fsync`ed *before* the `.idx` is written (a pack with no
    /// index is simply ignored, and the objects remain available as loose until
    /// pruning); the index is likewise temp-written, renamed, and the directory
    /// `fsync`ed again. Making pack-entry durability strictly precede idx-entry
    /// durability means no filesystem reordering can persist the index rename
    /// while dropping the pack rename. A crash at any point leaves either no
    /// index (pack ignored, loose sources still unpruned) or a complete, durable
    /// index over a complete, durable pack — never a dangling or torn index, and
    /// never a pack that can evaporate after its loose sources were deleted.
    fn install_pack(&self, stem: &str, temp: &Path, idx: &[u8]) -> Result<(), StoreError> {
        let dir = self.objects_dir().join("pack");
        let pack_path = dir.join(format!("{stem}.pack"));
        let idx_path = dir.join(format!("{stem}.idx"));
        let keep_path = dir.join(format!("{stem}.keep"));
        // If this exact pack is already installed, do not touch it. Still
        // ensure the `.keep` marker exists — a prior run may predate it.
        if same_contents(&pack_path, temp)? && file_holds(&idx_path, idx)? {
            return ensure_keep(&dir, &keep_path);
        }
        std::fs::rename(temp, &pack_path).map_err(|e| StoreError::backend("publishing pack", e))?;
        // Make the .pack directory entry durable before the .idx exists, so a
        // crash can never leave a published index over an absent pack.
        fsync_dir(&dir)?;
        let idx_tmp = dir.join(format!("{stem}.idx.tmp"));
        write_synced(&idx_tmp, idx, "writing pack index")?;
        std::fs::rename(&idx_tmp, &idx_path)
            .map_err(|e| StoreError::backend("publishing pack index", e))?;
        fsync_dir(&dir)?;
        // Mark the pack `.keep` (ADR-0053): a foreign `git gc`/`git repack`
        // (including git's automatic `gc.auto`, which a co-tenant repo's owner
        // triggers routinely) skips a kept pack, so acetone's content-aware
        // REF_DELTAs (ADR-0011) survive instead of being re-deltified back to a
        // poorly-compressed baseline. Written after the pack is durable; its
        // loss is a missed optimisation, never data loss. acetone manages the
        // kept pack's retirement itself via `supersede_packs`.
        ensure_keep(&dir, &keep_path)?;
        Ok(())
    }

    /// Delete the loose copies of the objects we just packed — except any also
    /// in `guard` (reachable from a non-graph ref), whose loose representation
    /// is left exactly as it was so `gc` never disturbs storage the graph does
    /// not own (ADR-0051 reading B). For a standalone repository `guard` is
    /// empty, so every packed object's loose copy is pruned as before.
    fn prune_loose(
        &self,
        packed: &HashSet<ObjectId>,
        guard: &HashSet<ObjectId>,
    ) -> Result<usize, StoreError> {
        let objects_dir = self.repo().common_dir().join("objects");
        let mut pruned = 0usize;
        for oid in packed {
            if guard.contains(oid) {
                continue;
            }
            let hex = oid.to_string();
            let (shard, rest) = hex.split_at(2);
            let path = objects_dir.join(shard).join(rest);
            match std::fs::remove_file(&path) {
                Ok(()) => pruned += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::backend("pruning loose object", e)),
            }
        }
        Ok(pruned)
    }

    /// Delete prior consolidation packs, then record the new pack as the
    /// current one (ADR-0093).
    ///
    /// The new pack holds everything the graph reaches. What else a prior pack
    /// holds is either reachable from a ref outside the graph (`guard`), and
    /// then the pack stays, or not reachable from any ref we can see. Those
    /// objects are written out loose first, so retiring a pack never deletes
    /// the last copy of anything: a writer in another worktree may be about to
    /// refer to one, and it would not write the object again, having found it
    /// in this pack.
    ///
    /// `complete` is whether every reachable object was found. If not, a pack
    /// that has lost its index stays: it may hold what is missing.
    /// Otherwise such a pack goes, as the remains of an interrupted run, whose
    /// unreachable objects were written out before its index was removed.
    fn supersede_packs(
        &self,
        new_stem: &str,
        packed: &HashSet<ObjectId>,
        guard: &HashSet<ObjectId>,
        complete: bool,
    ) -> Result<Retired, StoreError> {
        let dir = self.repo().common_dir().join("objects").join("pack");
        let mut retired = Retired::default();
        // A pack that stays must also stay tracked, so a later run can retire
        // it; forgetting it would leak it permanently.
        let mut survivors: Vec<String> = Vec::new();
        let mut written: HashSet<ObjectId> = HashSet::new();
        let mut stems = self.read_pack_stems()?;
        stems.extend(self.untracked_packs(&dir, &stems)?);
        for stem in stems {
            if stem == new_stem {
                continue;
            }
            let idx_path = dir.join(format!("{stem}.idx"));
            let pack_path = dir.join(format!("{stem}.pack"));
            let retire = match std::fs::read(&idx_path) {
                // A damaged index cannot say what its pack holds, so the pack
                // stays.
                Ok(bytes) => match idx_oids(&bytes, self.object_hash()) {
                    Ok(mut rest) => {
                        rest.retain(|oid| !packed.contains(oid));
                        !rest.iter().any(|oid| guard.contains(oid))
                            && self.write_loose(&rest, &mut written)?
                    }
                    Err(_) => false,
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    complete || !pack_path.exists()
                }
                Err(e) => return Err(StoreError::backend("reading prior pack index", e)),
            };
            if retire {
                let was_there = idx_path.exists() || pack_path.exists();
                // The `.idx` goes first: a reader in another process that
                // still sees the old index would find the object listed but
                // its `.pack` gone, and miss. With the index removed first, a
                // reader's refresh drops the old pack and finds the object in
                // the new one. A crash between the two removals leaves an
                // orphan `.pack`; its stem stays in the sidecar (rewritten
                // only below), and the next run takes the `NotFound` arm
                // above and removes it.
                remove_if_present(&idx_path)?;
                remove_if_present(&pack_path)?;
                // Retire the superseded pack's `.keep` too, so it does not
                // outlive its pack (ADR-0053).
                remove_if_present(&dir.join(format!("{stem}.keep")))?;
                retired.packs += usize::from(was_there);
            } else {
                retired.kept += 1;
                survivors.push(stem);
            }
        }
        retired.unpacked = written;
        survivors.push(new_stem.to_owned());
        self.write_pack_stems(&survivors)?;
        Ok(retired)
    }

    /// Write each object out as a loose object, durably, and add it to
    /// `written`; one already there is skipped. Returns false, having written
    /// nothing, if an object cannot be read back intact: its pack must stay.
    ///
    /// Each is written even if a loose copy exists, since nothing has checked
    /// that copy, and with a fresh modification time.
    fn write_loose(
        &self,
        oids: &[ObjectId],
        written: &mut HashSet<ObjectId>,
    ) -> Result<bool, StoreError> {
        use gix::objs::Write as _;

        let objects_dir = self.repo().common_dir().join("objects");
        let loose = gix::odb::loose::Store::at(&objects_dir, self.object_hash());
        let err = |e| StoreError::backend("syncing an unpacked object", e);
        let oids: Vec<&ObjectId> = oids.iter().filter(|oid| !written.contains(*oid)).collect();
        // Check them all before writing any: a pack that stays would otherwise
        // leave loose copies behind on every run.
        for oid in &oids {
            if !matches!(self.read_any_capped(&Hash::from_oid(**oid)), Ok(Some(_))) {
                return Ok(false);
            }
        }
        let mut dirs: HashSet<PathBuf> = HashSet::new();
        for oid in &oids {
            let Ok(Some((kind, data))) = self.read_any_capped(&Hash::from_oid(**oid)) else {
                return Ok(false);
            };
            loose
                .write_buf(kind, &data)
                .map_err(|e| StoreError::backend("unpacking an object", e))?;
            let path = loose.object_path(oid);
            std::fs::File::open(&path)
                .and_then(|file| file.sync_all())
                .map_err(err)?;
            dirs.extend(path.parent().map(PathBuf::from));
        }
        if !dirs.is_empty() {
            dirs.insert(objects_dir);
        }
        for dir in &dirs {
            fsync_dir(dir)?;
        }
        written.extend(oids);
        Ok(true)
    }

    /// Packs that carry acetone's `.keep` and are not in `tracked`: an earlier
    /// version tracked a pack only after installing it, and could be killed in
    /// between. Git leaves a kept pack alone, so nothing else would retire it.
    fn untracked_packs(&self, dir: &Path, tracked: &[String]) -> Result<Vec<String>, StoreError> {
        let mut found = Vec::new();
        for (name, path) in files_in(dir)? {
            if let Some(stem) = name.strip_suffix(".keep")
                && is_valid_pack_stem(stem)
                && !tracked.iter().any(|t| t == stem)
                && file_holds(&path, KEEP_REASON.as_bytes())?
            {
                found.push(stem.to_owned());
            }
        }
        found.sort_unstable();
        Ok(found)
    }

    /// Append a pack stem to the sidecar list, so a later run can supersede it.
    fn record_pack_stem(&self, stem: &str) -> Result<(), StoreError> {
        let mut stems = self.read_pack_stems()?;
        if !stems.iter().any(|s| s == stem) {
            stems.push(stem.to_owned());
        }
        self.write_pack_stems(&stems)
    }

    /// Read the tracked pack stems, keeping only well-formed ones.
    ///
    /// The sidecar is plain text in `.git`, so its lines are **untrusted
    /// input** that gets joined into `objects/pack` paths and — via the
    /// supersede pass — deleted. Every stem this store ever writes is
    /// `pack-<trailer hex>` ([`is_valid_pack_stem`]), so anything else is
    /// tampering or corruption (e.g. a `../` traversal aimed outside the pack
    /// directory) and is ignored before it can shape a path. Ignoring is the
    /// safe direction: a skipped stem can only mean a pack is *not* deleted,
    /// and the bogus line disappears on the next sidecar rewrite.
    fn read_pack_stems(&self) -> Result<Vec<String>, StoreError> {
        let path = self.sidecar_path(PACKS_FILE);
        match std::fs::read_to_string(&path) {
            Ok(t) => Ok(t
                .lines()
                .filter(|s| is_valid_pack_stem(s))
                .map(str::to_owned)
                .collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(StoreError::backend("reading consolidation-pack list", e)),
        }
    }

    fn write_pack_stems(&self, stems: &[String]) -> Result<(), StoreError> {
        self.replace_side_file(PACKS_FILE, stems.join("\n").as_bytes())
    }

    fn sidecar_path(&self, name: &str) -> PathBuf {
        self.repo().common_dir().join(name)
    }
}

/// What the base-hint sidecar says of reachable chunks: each one's predecessor.
#[derive(Default)]
struct Hints {
    /// Both chunks go into this run's pack.
    packed: HashMap<ObjectId, ObjectId>,
    /// At least one is reached only by refs outside the graph. The file serves
    /// the whole repository, and another graph's own run will want these.
    elsewhere: HashMap<ObjectId, ObjectId>,
}

/// The file a pack is written to before it has a name, deleted when dropped if
/// it was not installed. [`GitStore::clear_leftovers`] knows the name, and
/// deletes one left by a run that was killed.
struct TempPack(PathBuf);

impl TempPack {
    fn new(dir: &Path, hash_kind: gix::hash::Kind) -> Self {
        TempPack(dir.join(format!("pack-{}.pack.tmp", ObjectId::null(hash_kind))))
    }
}

impl Drop for TempPack {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Plan {
    /// Order `present` so every chosen base precedes its dependents, choosing
    /// each object's base from `hints` (restricted to objects present here).
    /// Cycles and chains longer than [`MAX_CHAIN`] are broken by dropping the
    /// base (the object is then stored whole). `present` is a set, so the
    /// duplicate-OID hazard from the streaming spike (a chunk OID reappearing
    /// after a boundary shift) collapses to a single node here.
    fn build(present: &HashSet<ObjectId>, hints: &HashMap<ObjectId, ObjectId>) -> Plan {
        let mut sorted: Vec<ObjectId> = present.iter().copied().collect();
        sorted.sort();

        // Provisional base: the hint, if its endpoint is present and distinct.
        let mut base: HashMap<ObjectId, ObjectId> = HashMap::new();
        for oid in &sorted {
            if let Some(b) = hints.get(oid)
                && *b != *oid
                && present.contains(b)
            {
                base.insert(*oid, *b);
            }
        }

        // Break cycles: follow base pointers colouring the current path; a
        // back-edge to a node in the path drops that node's base. Iterative to
        // stay safe on long chains.
        let mut colour: HashMap<ObjectId, u8> = HashMap::new(); // 0 unseen,1 in-path,2 done
        for start in &sorted {
            if colour.get(start).copied().unwrap_or(0) != 0 {
                continue;
            }
            let mut path: Vec<ObjectId> = Vec::new();
            let mut node = *start;
            loop {
                match colour.get(&node).copied().unwrap_or(0) {
                    1 => {
                        // Back-edge: `node` is on the current path, so the edge
                        // that led here closes a cycle — drop it.
                        if let Some(&prev) = path.last() {
                            base.remove(&prev);
                        }
                        break;
                    }
                    2 => break, // joined an already-resolved chain
                    _ => {}
                }
                colour.insert(node, 1);
                path.push(node);
                match base.get(&node) {
                    Some(&next) => node = next,
                    None => break,
                }
            }
            for n in path {
                colour.insert(n, 2);
            }
        }

        // Cap chain length: force a whole object every MAX_CHAIN links, so no
        // retained delta chain grows without bound. Deterministic over a sorted
        // view; iterative so a legitimately long single-chunk history cannot
        // overflow the stack.
        cap_chains(&mut base, &sorted);

        // Emit bases-first: each root (no base) in sorted order, followed at
        // once by everything built on it, depth first. So a base is written
        // shortly before what needs it, and the bases to hold at one moment
        // are those on one path, at most MAX_CHAIN of them.
        let mut dependents: BTreeMap<ObjectId, Vec<ObjectId>> = BTreeMap::new();
        let mut roots: Vec<ObjectId> = Vec::new();
        for oid in &sorted {
            match base.get(oid) {
                Some(b) => dependents.entry(*b).or_default().push(*oid),
                None => roots.push(*oid),
            }
        }
        for children in dependents.values_mut() {
            children.sort();
        }
        let mut order: Vec<ObjectId> = Vec::with_capacity(sorted.len());
        let mut stack: Vec<ObjectId> = roots.into_iter().rev().collect();
        while let Some(oid) = stack.pop() {
            order.push(oid);
            if let Some(children) = dependents.get(&oid) {
                stack.extend(children.iter().rev());
            }
        }
        debug_assert_eq!(order.len(), sorted.len(), "every object emitted once");

        Plan { order, base }
    }
}

/// Cap every delta chain at [`MAX_CHAIN`] links by clearing the base of each
/// object whose distance from its chain root would reach the cap (turning it
/// into a fresh whole "anchor"). `base` is a forest here — cycles were already
/// broken — so each node has at most one outgoing base edge.
///
/// Iterative by construction: for each unresolved object it walks *down* the
/// base chain, collecting the path until it reaches a root or an
/// already-resolved node, then assigns depths walking back *up*. A single
/// chain of length N is therefore O(N) time and O(1) stack, however long a
/// chunk's retained history is (the recursive form overflowed the stack at a
/// few thousand links).
fn cap_chains(base: &mut HashMap<ObjectId, ObjectId>, sorted: &[ObjectId]) {
    let mut depth: HashMap<ObjectId, usize> = HashMap::new();
    for &start in sorted {
        if depth.contains_key(&start) {
            continue;
        }
        // Descend the chain, collecting nodes whose depth is not yet known.
        let mut path: Vec<ObjectId> = Vec::new();
        let mut node = start;
        let (mut below, root_in_path) = loop {
            if let Some(&d) = depth.get(&node) {
                break (d, false); // joined an already-resolved chain at `node`
            }
            path.push(node);
            match base.get(&node).copied() {
                Some(b) => node = b,
                None => break (0, true), // `node` (last pushed) is a chain root
            }
        };
        if root_in_path {
            let root = path.pop().expect("root was pushed");
            depth.insert(root, 0);
            below = 0;
        }
        // Assign depths from the deepest collected node up to `start`, resetting
        // the chain whenever the cap is reached.
        for &node in path.iter().rev() {
            let d = below + 1;
            if d >= MAX_CHAIN {
                base.remove(&node); // whole anchor: reset the chain here
                depth.insert(node, 0);
                below = 0;
            } else {
                depth.insert(node, d);
                below = d;
            }
        }
    }
}

/// Parse the object IDs out of a v2 pack index (`\377tOc`, version 2). Used to
/// gate pack pruning on "every object is elsewhere". Returns a typed error on
/// anything malformed rather than panicking (indices are untrusted on a
/// hostile clone).
pub(crate) fn idx_oids(
    bytes: &[u8],
    hash_kind: gix::hash::Kind,
) -> Result<Vec<ObjectId>, StoreError> {
    let corrupt = |why: &str| StoreError::corrupt("pack index", why.to_string());
    let hash_len = hash_kind.len_in_bytes();
    if bytes.len() < 8 || bytes[0..4] != [0xff, b't', b'O', b'c'] || bytes[4..8] != [0, 0, 0, 2] {
        return Err(corrupt("not a version-2 index"));
    }
    let fanout_end = 8 + 256 * 4;
    if bytes.len() < fanout_end {
        return Err(corrupt("truncated fanout"));
    }
    let count = u32::from_be_bytes([
        bytes[fanout_end - 4],
        bytes[fanout_end - 3],
        bytes[fanout_end - 2],
        bytes[fanout_end - 1],
    ]) as usize;
    let table_end = fanout_end
        .checked_add(
            count
                .checked_mul(hash_len)
                .ok_or_else(|| corrupt("oid table overflow"))?,
        )
        .ok_or_else(|| corrupt("oid table overflow"))?;
    if bytes.len() < table_end {
        return Err(corrupt("truncated oid table"));
    }
    // The count above decides which objects are saved before the pack is
    // deleted, so check the whole file against its trailing checksum.
    let (body, checksum) = bytes.split_at(bytes.len() - hash_len);
    if pack::hash_bytes(hash_kind, body).as_slice() != checksum {
        return Err(corrupt("checksum mismatch"));
    }
    let mut oids = Vec::with_capacity(count);
    for i in 0..count {
        let start = fanout_end + i * hash_len;
        oids.push(
            ObjectId::try_from(&bytes[start..start + hash_len])
                .map_err(|_| corrupt("bad oid in table"))?,
        );
    }
    Ok(oids)
}

/// Whether `stem` has the exact shape consolidation itself writes:
/// `pack-<trailer>` where the trailer is the pack checksum in lowercase hex
/// (40 chars for SHA-1, 64 for SHA-256). Sidecar lines are validated against
/// this before they are ever joined into an `objects/pack` path, so a
/// tampered stem (`../escape`, an absolute path, a stray separator) can never
/// name — let alone delete — a file outside the pack directory (acetone-c2a).
pub(crate) fn is_valid_pack_stem(stem: &str) -> bool {
    let Some(hex) = stem.strip_prefix("pack-") else {
        return false;
    };
    matches!(hex.len(), 40 | 64)
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn remove_if_present(path: &std::path::Path) -> Result<(), StoreError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(StoreError::backend("removing superseded pack file", e)),
    }
}

/// The body of a consolidation pack's `.keep` marker. git ignores the content;
/// it records why the pack is kept for a human reading the objects directory.
const KEEP_REASON: &str = "acetone consolidation pack (ADR-0011 delta encoding, ADR-0053 durability).\n\
     Content-aware REF_DELTAs; do not repack — acetone manages this pack's\n\
     lifecycle via its own consolidation (git repack/gc skips kept packs).\n";

/// Ensure `<stem>.keep` exists next to a consolidation pack so a foreign
/// `git gc`/`git repack` leaves it (and its deltas) alone (ADR-0053). Idempotent
/// and cheap; durability is a directory `fsync` (not a temp-and-rename — a torn
/// `.keep` is impossible since git reads only its existence, never its content).
///
/// Called from `install_pack` *after* the pack and index are durable, so a
/// failure here aborts the `consolidate` run **before** any pruning — a safe,
/// recoverable state (the pack is installed and valid; the loose sources are
/// untouched; the next run heals the missing marker and prunes). This is
/// deliberately loud rather than swallowed: silently skipping the marker would
/// let a later `git gc` quietly undo the deltas the marker exists to protect.
fn ensure_keep(dir: &std::path::Path, keep_path: &std::path::Path) -> Result<(), StoreError> {
    if keep_path.exists() {
        return Ok(());
    }
    std::fs::write(keep_path, KEEP_REASON)
        .map_err(|e| StoreError::backend("writing pack .keep", e))?;
    fsync_dir(dir)?;
    Ok(())
}

/// Whether the file at `path` exists and holds exactly `data`.
fn file_holds(path: &std::path::Path, data: &[u8]) -> Result<bool, StoreError> {
    holds(path, data.len() as u64, data)
}

/// Whether the file at `path` exists and is the same as the one at `other`.
fn same_contents(path: &Path, other: &Path) -> Result<bool, StoreError> {
    let err = |e| StoreError::backend("reading a new pack", e);
    let other = std::fs::File::open(other).map_err(err)?;
    let len = other.metadata().map_err(err)?.len();
    holds(path, len, other)
}

/// Whether the file at `path` exists and holds the `len` bytes `expected` gives.
fn holds(path: &Path, len: u64, mut expected: impl Read) -> Result<bool, StoreError> {
    let err = |e| StoreError::backend("reading an installed pack", e);
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(err(e)),
    };
    if file.metadata().map_err(err)?.len() != len {
        return Ok(false);
    }
    let (mut found, mut wanted) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
    let mut left = len;
    while left > 0 {
        let step = left.min(found.len() as u64) as usize;
        expected.read_exact(&mut wanted[..step]).map_err(err)?;
        match file.read_exact(&mut found[..step]) {
            Ok(()) if found[..step] == wanted[..step] => {}
            Ok(()) => return Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(e) => return Err(err(e)),
        }
        left -= step as u64;
    }
    Ok(true)
}

/// Write `data` to `path` and `fsync` it, so the bytes are on stable storage
/// before the caller relies on them (here, before pruning the loose sources).
pub(crate) fn write_synced(
    path: &std::path::Path,
    data: &[u8],
    what: &'static str,
) -> Result<(), StoreError> {
    let mut file = std::fs::File::create(path).map_err(|e| StoreError::backend(what, e))?;
    file.write_all(data)
        .map_err(|e| StoreError::backend(what, e))?;
    file.sync_all().map_err(|e| StoreError::backend(what, e))?;
    Ok(())
}

/// `fsync` a directory so a newly created or renamed entry within it survives
/// power loss. On the Unix targets acetone supports, opening the directory and
/// `sync_all`-ing it is the portable way to do this.
pub(crate) fn fsync_dir(dir: &std::path::Path) -> Result<(), StoreError> {
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| StoreError::backend("fsyncing an object directory", e))
}

/// The delta bases that [`GitStore::pack_chunks`] still needs, with their
/// contents and what reading them takes.
struct Bases {
    /// How many deltas against each base are still to be written.
    waiting: HashMap<ObjectId, usize>,
    held: HashMap<ObjectId, (Vec<u8>, Chain)>,
}

impl Bases {
    fn new(plan: &Plan) -> Self {
        let mut waiting: HashMap<ObjectId, usize> = HashMap::new();
        for base in plan.base.values() {
            *waiting.entry(*base).or_default() += 1;
        }
        Bases {
            waiting,
            held: HashMap::new(),
        }
    }

    /// Note that `oid` has been written against `base`: let go of the base if
    /// that was the last to need it, and hold `oid` if others need it.
    fn written(&mut self, oid: ObjectId, base: Option<&ObjectId>, written: (Vec<u8>, Chain)) {
        if let Some(base) = base
            && let Some(left) = self.waiting.get_mut(base)
        {
            *left -= 1;
            if *left == 0 {
                self.held.remove(base);
            }
        }
        if self.waiting.contains_key(&oid) {
            self.held.insert(oid, written);
        }
    }
}

/// The last anchor tree written, and the last of each of its shards: what the
/// next one at the same place is stored as a delta against. The walk comes to
/// the oldest version first, so that is the one it replaced, or on a branch
/// another version not far from it (ADR-0138).
struct LastAnchors {
    held: HashMap<Place, (ObjectId, Vec<u8>, Chain)>,
    bytes: usize,
    max_bytes: usize,
}

impl LastAnchors {
    fn new(max_bytes: usize) -> Self {
        LastAnchors {
            held: HashMap::new(),
            bytes: 0,
            max_bytes,
        }
    }

    /// A delta takes its kind from its base, so only a tree is one or has one,
    /// whatever a damaged repository has in its place.
    fn holds(kind: gix::object::Kind, place: Place) -> bool {
        kind == gix::object::Kind::Tree && matches!(place, Place::Anchors | Place::Shard(_))
    }

    /// The base for an object found at `place`, if it may have one: every
    /// [`MAX_CHAIN`]th is stored whole.
    fn base(&self, kind: gix::object::Kind, place: Place) -> Option<Base<'_>> {
        let (oid, data, chain) = self.held.get(&place)?;
        (Self::holds(kind, place) && chain.links() + 1 < MAX_CHAIN).then_some(Base {
            oid: *oid,
            data,
            chain: *chain,
        })
    }

    fn written(
        &mut self,
        oid: ObjectId,
        kind: gix::object::Kind,
        place: Place,
        data: Vec<u8>,
        chain: Chain,
    ) {
        if !Self::holds(kind, place) {
            return;
        }
        if let Some((_, old, _)) = self.held.remove(&place) {
            self.bytes -= old.len();
        }
        if self.bytes + data.len() <= self.max_bytes {
            self.bytes += data.len();
            self.held.insert(place, (oid, data, chain));
        }
    }
}

/// What a walk does with each object it reads whole, other than blobs.
type Visit<'a> =
    &'a mut dyn FnMut(ObjectId, gix::object::Kind, Place, Vec<u8>) -> Result<(), StoreError>;

#[cfg(test)]
thread_local! {
    /// Every object whose body `read_any_capped` read, for the test that none
    /// is read twice.
    pub(crate) static BODIES_READ: std::cell::RefCell<Vec<Hash>> = const {
        std::cell::RefCell::new(Vec::new())
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ChunkStore as _, CommitStore as _, NewCommit, RefStore as _};
    use gix::object::Kind;

    /// A distinct blob OID per `n`, so tests can build hint graphs by number.
    fn oid(n: u16) -> ObjectId {
        gix::objs::compute_hash(gix::hash::Kind::Sha1, Kind::Blob, &n.to_be_bytes()).expect("hash")
    }

    /// As [`oid`] but over the full `u32` range, for large-chain tests.
    fn oid_u32(n: u32) -> ObjectId {
        gix::objs::compute_hash(gix::hash::Kind::Sha1, Kind::Blob, &n.to_be_bytes()).expect("hash")
    }

    fn objects(ns: &[u16]) -> HashSet<ObjectId> {
        ns.iter().map(|n| oid(*n)).collect()
    }

    fn hint_map(edges: &[(u16, u16)]) -> HashMap<ObjectId, ObjectId> {
        edges.iter().map(|(a, b)| (oid(*a), oid(*b))).collect()
    }

    /// Position of an OID in the emitted order.
    fn pos(order: &[ObjectId], target: ObjectId) -> usize {
        order.iter().position(|o| *o == target).expect("emitted")
    }

    /// Every chosen base must be emitted before the object that deltas against
    /// it — the invariant a self-contained pack depends on.
    fn assert_bases_first(plan: &Plan) {
        for (oid, base) in &plan.base {
            assert!(
                pos(&plan.order, *base) < pos(&plan.order, *oid),
                "base {base} must precede dependant {oid}"
            );
        }
    }

    #[test]
    fn chain_orders_bases_first_regardless_of_input_order() {
        // c deltas on b, b on a; feed the objects in the *reverse* order so
        // the plan must reorder to put a first.
        let objs = objects(&[3, 2, 1]);
        let hints = hint_map(&[(2, 1), (3, 2)]);
        let plan = Plan::build(&objs, &hints);
        assert_eq!(plan.order.len(), 3);
        assert_bases_first(&plan);
        assert!(pos(&plan.order, oid(1)) < pos(&plan.order, oid(2)));
        assert!(pos(&plan.order, oid(2)) < pos(&plan.order, oid(3)));
    }

    /// Every base must be in memory from when it is written until its last
    /// dependant is. The order keeps that to the bases of one chain, however
    /// many chains there are.
    #[test]
    fn few_bases_are_needed_at_one_moment() {
        // 200 chunks of 40 versions, and one that 100 others are based on.
        let chunk = |c: u16, v: u16| c * 40 + v;
        let mut edges: Vec<(u16, u16)> = (0..200)
            .flat_map(|c| (1..40).map(move |v| (chunk(c, v), chunk(c, v - 1))))
            .collect();
        edges.extend((10_000..10_100).map(|n| (n, 9_000)));
        let mut all: Vec<u16> = (0..8_000).chain(10_000..10_100).collect();
        all.push(9_000);
        let plan = Plan::build(&objects(&all), &hint_map(&edges));
        assert_eq!(plan.order.len(), all.len());
        assert_bases_first(&plan);

        let mut bases = Bases::new(&plan);
        let mut most = 0;
        for oid in &plan.order {
            let base = plan.base.get(oid);
            assert!(base.is_none_or(|base| bases.held.contains_key(base)));
            bases.written(*oid, base, Default::default());
            most = most.max(bases.held.len());
        }
        assert!(most <= 2, "{most} bases held");
        assert!(bases.held.is_empty());
    }

    #[test]
    fn a_hint_cycle_is_broken_and_every_object_emitted() {
        // a->b->a: one edge must be dropped so the pack has no delta cycle.
        let objs = objects(&[1, 2]);
        let hints = hint_map(&[(1, 2), (2, 1)]);
        let plan = Plan::build(&objs, &hints);
        assert_eq!(plan.order.len(), 2);
        assert_bases_first(&plan);
        assert_eq!(plan.base.len(), 1, "exactly one edge survives");
    }

    #[test]
    fn a_base_pointing_at_a_missing_object_is_dropped() {
        // Hint b->99 where 99 is not in the packed set: b must be stored whole.
        let objs = objects(&[1, 2]);
        let hints = hint_map(&[(2, 99)]);
        let plan = Plan::build(&objs, &hints);
        assert!(!plan.base.contains_key(&oid(2)), "unreachable base dropped");
        assert_bases_first(&plan);
    }

    #[test]
    fn long_chains_are_capped_with_whole_anchors() {
        // A chain longer than MAX_CHAIN: o0 <- o1 <- ... <- oN. After capping,
        // no surviving delta chain exceeds MAX_CHAIN links, so at least one
        // interior object is forced whole.
        let n = MAX_CHAIN as u16 + 5;
        let objs = objects(&(0..=n).collect::<Vec<_>>());
        let edges: Vec<(u16, u16)> = (1..=n).map(|i| (i, i - 1)).collect();
        let plan = Plan::build(&objs, &hint_map(&edges));
        assert_eq!(plan.order.len(), (n + 1) as usize);
        assert_bases_first(&plan);
        // Walk every object to its root; depth must never exceed MAX_CHAIN.
        for oid in &objs {
            let mut depth = 0usize;
            let mut cur = *oid;
            while let Some(b) = plan.base.get(&cur) {
                depth += 1;
                assert!(depth <= MAX_CHAIN, "chain exceeds cap at {oid}");
                cur = *b;
            }
        }
        assert!(
            plan.base.len() < n as usize,
            "capping must break at least one link"
        );
    }

    #[test]
    fn a_very_long_chain_caps_without_overflowing_the_stack() {
        // A hint chain grows one link per retained version of a chunk, so a
        // long real history reaches here. The recursive capper overflowed the
        // stack in the low thousands; this must complete and stay capped.
        let n: u32 = 100_000;
        let objs: HashSet<ObjectId> = (0..n).map(oid_u32).collect();
        let hints: HashMap<ObjectId, ObjectId> =
            (1..n).map(|i| (oid_u32(i), oid_u32(i - 1))).collect();
        let plan = Plan::build(&objs, &hints);
        assert_eq!(plan.order.len(), n as usize);
        // Bases-first, checked in O(n) via a position index (the small-N helper
        // scans linearly and would be O(n^2) here).
        let position: HashMap<ObjectId, usize> = plan
            .order
            .iter()
            .enumerate()
            .map(|(i, o)| (*o, i))
            .collect();
        for (oid, base) in &plan.base {
            assert!(
                position[base] < position[oid],
                "base must precede dependant"
            );
        }
        // No surviving delta chain exceeds the cap.
        for oid in &objs {
            let mut depth = 0usize;
            let mut cur = *oid;
            while let Some(b) = plan.base.get(&cur) {
                depth += 1;
                assert!(depth <= MAX_CHAIN, "chain exceeds cap");
                cur = *b;
            }
        }
    }

    /// What is held for the next version stays within the limit, whatever a
    /// graph's size. A tree that found no room is a base for nothing.
    #[test]
    fn anchor_trees_held_as_bases_are_limited() {
        let mut anchors = LastAnchors::new(100);
        let mut write = |n: u16, place, size: usize| {
            anchors.written(oid(n), Kind::Tree, place, vec![0; size], Chain::default());
            let held: usize = anchors.held.values().map(|(_, data, _)| data.len()).sum();
            assert_eq!(anchors.bytes, held);
            assert!(held <= 100);
            anchors.base(Kind::Tree, place).map(|base| base.oid)
        };
        assert_eq!(write(1, Place::Shard(1), 60), Some(oid(1)));
        assert_eq!(write(2, Place::Shard(2), 60), None);
        // A new version takes the room of the one before it.
        assert_eq!(write(3, Place::Shard(1), 90), Some(oid(3)));
        assert_eq!(write(4, Place::Shard(1), 101), None);
        assert_eq!(write(5, Place::Anchors, 100), Some(oid(5)));
        // Trees elsewhere are not held.
        assert_eq!(write(6, Place::Acetone, 0), None);
        assert_eq!(write(7, Place::Elsewhere, 0), None);
    }

    #[test]
    fn idx_oids_round_trips_our_own_index() {
        use crate::pack::{PackEntry, write_idx, write_pack};
        let dir = tempfile::tempdir().expect("tempdir");
        let kind = gix::hash::Kind::Sha1;
        let datas: [&[u8]; 3] = [b"alpha", b"beta-beta", b"gamma!!"];
        let entries: Vec<PackEntry> = datas
            .iter()
            .map(|d| PackEntry {
                oid: gix::objs::compute_hash(kind, Kind::Blob, d).expect("hash"),
                kind: Kind::Blob,
                data: d,
                base: None,
            })
            .collect();
        let mut expected: Vec<ObjectId> = entries.iter().map(|e| e.oid).collect();
        expected.sort();
        let pack = write_pack(&dir.path().join("p"), kind, &entries);
        let idx = write_idx(kind, &pack).expect("idx");
        assert_eq!(idx_oids(&idx, kind).expect("parse"), expected);
    }

    #[test]
    fn idx_oids_rejects_a_non_v2_index() {
        assert!(idx_oids(b"not an index", gix::hash::Kind::Sha1).is_err());
        assert!(idx_oids(&[], gix::hash::Kind::Sha1).is_err());
    }

    #[test]
    fn pack_stem_validation_accepts_only_what_consolidation_writes() {
        // The two shapes install_pack ever produces: pack-<lowercase hex
        // trailer> at SHA-1 (40) or SHA-256 (64) length.
        assert!(is_valid_pack_stem(&format!("pack-{}", "0af1".repeat(10))));
        assert!(is_valid_pack_stem(&format!("pack-{}", "0af1".repeat(16))));
        // Everything else is tampering or corruption and must be rejected
        // BEFORE it is joined into an objects/pack path. Rejection is
        // safe-by-default: a rejected stem can only mean nothing is deleted.
        for bad in [
            "",
            "../escape",
            "pack-../escape",
            "/etc/passwd",
            "pack-",                                  // no trailer
            &format!("pack-{}", "0af1".repeat(8)),    // wrong length (32)
            &format!("pack-{}", "0af1".repeat(12)),   // wrong length (48)
            &format!("pack-{}", "0AF1".repeat(10)),   // uppercase hex
            &format!("pack-{}", "0az1".repeat(10)),   // non-hex
            &format!("pack-{}/x", "0af1".repeat(10)), // trailing separator
            &format!(" pack-{}", "0af1".repeat(10)),  // leading space
        ] {
            assert!(!is_valid_pack_stem(bad), "must reject {bad:?}");
        }
    }

    /// A store in which `main` reaches six versions of one chunk, and the
    /// versions. The first is the predecessor of every other.
    fn six_versions(dir: &Path) -> (GitStore, Vec<Hash>) {
        let store = GitStore::create(&dir.join("repo.git")).expect("create");
        let mut parents: Vec<Hash> = Vec::new();
        let mut chunks: Vec<Hash> = Vec::new();
        for version in 0..6u8 {
            let mut body: Vec<u8> = (0..2000u32).map(|i| (i * i % 251) as u8).collect();
            body[usize::from(version) * 100] ^= 0xff;
            let chunk = store.put(&body).expect("put");
            chunks.push(chunk);
            if version > 0 {
                store
                    .record_base_hints(&[(chunk, chunks[0])])
                    .expect("hint");
            }
            let mut new = NewCommit::new(b"manifest", "s", "m");
            let anchors = [chunk];
            (new.parents, new.anchors) = (&parents, &anchors);
            parents = vec![store.create_commit(&new).expect("commit")];
        }
        store
            .write_ref("refs/heads/main", None, &parents[0])
            .expect("ref");
        (store, chunks)
    }

    #[test]
    fn a_run_reads_each_body_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (store, chunks) = six_versions(dir.path());
        let run = |expire_unreachable| {
            BODIES_READ.take();
            let options = ConsolidateOptions {
                expire_unreachable,
                ..Default::default()
            };
            let stats = store.consolidate(options).expect("gc");
            assert_eq!(stats.deltas, 5);
            (stats, BODIES_READ.take())
        };
        let (stats, read) = run(None);
        assert_eq!(read.len(), stats.objects);
        assert_eq!(read.iter().collect::<HashSet<_>>().len(), read.len());

        // The deletion that can follow reads commits and trees again, but no
        // chunk, wanted or not.
        let unwanted = store.put(b"nothing refers to this").expect("put");
        let (_, read) = run(Some(DEFAULT_EXPIRY));
        assert!(read.len() > stats.objects);
        for chunk in &chunks {
            assert_eq!(read.iter().filter(|hash| *hash == chunk).count(), 1);
        }
        assert!(!read.contains(&unwanted));
    }

    /// The same when something is due, and what stays is walked too: here a
    /// chunk in a pack that acetone did not write.
    #[test]
    fn a_run_that_deletes_reads_no_chunk_that_stays() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (store, _) = six_versions(dir.path());
        let body = b"in a pack of git's";
        let staying = store.put(body).expect("put");
        let pack_dir = store.objects_dir().join("pack");
        std::fs::create_dir_all(&pack_dir).expect("dir");
        let kind = store.object_hash();
        let temp = pack_dir.join("new");
        let entry = PackEntry {
            oid: staying.oid(),
            kind: gix::object::Kind::Blob,
            data: body,
            base: None,
        };
        let pack = pack::write_pack(&temp, kind, &[entry]);
        let stem = pack_dir.join(format!("pack-{}", pack.trailer));
        std::fs::write(
            stem.with_extension("idx"),
            pack::write_idx(kind, &pack).expect("index"),
        )
        .expect("write");
        std::fs::rename(&temp, stem.with_extension("pack")).expect("rename");
        std::fs::remove_file(store.loose_path(&staying.oid())).expect("remove");
        let due = store.put(b"nothing refers to this").expect("put");

        BODIES_READ.take();
        let options = ConsolidateOptions {
            expire_unreachable: Some(Duration::ZERO),
            ..Default::default()
        };
        assert_eq!(store.consolidate(options).expect("gc").expired, 1);
        let read = BODIES_READ.take();
        assert!(!read.contains(&staying) && !read.contains(&due));
        assert!(store.get(&staying).expect("get").is_some());
    }

    #[test]
    fn the_last_hint_counts_and_later_additions_stay() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (store, chunks) = six_versions(dir.path());
        let path = store.sidecar_path(HINTS_FILE);
        let mut file = b"\xff not text\n".to_vec();
        file.extend(std::fs::read(&path).expect("hints"));
        std::fs::write(&path, file).expect("write");
        store
            .record_base_hints(&[(chunks[5], chunks[4])])
            .expect("hint");
        let all: HashSet<ObjectId> = chunks.iter().map(Hash::oid).collect();
        let hints = store.load_hints(&all, &HashSet::new()).expect("load");
        assert_eq!(hints.packed.len(), 5);
        assert_eq!(hints.packed[&chunks[5].oid()], chunks[4].oid());

        // Two chunks that no ref reaches yet, recorded while the run went on.
        let before = store.hints_len().expect("length");
        let added = (Hash::from_oid(oid(1)), Hash::from_oid(oid(2)));
        store.record_base_hints(&[added]).expect("hint");
        store.compact_hints(&hints, before).expect("compact");
        let text = std::fs::read_to_string(&path).expect("hints");
        assert_eq!(text.lines().count(), 6);
        assert!(text.ends_with(&format!("{} {}\n", added.0, added.1)));
    }
}
