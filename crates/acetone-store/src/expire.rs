//! Deleting the unreachable objects acetone leaves behind (ADR-0095).
//!
//! Every save of a workspace leaves the tree of the one before it unreachable,
//! and an interrupted run can leave temporary files and a pack that nothing
//! tracks. [`GitStore::consolidate`] calls in here, holding the `acetone-gc`
//! lock, to clean up both.
//!
//! An object goes only if all of this holds:
//!
//! - it is loose, and it is acetone's (`GitStore::recognised` and the retired
//!   packs say so; in a repository that is wholly the graph's, every object is);
//! - no ref reaches it, nor any hash in a reflog, an index or another file in
//!   which git records what it is doing, in any worktree, nor the start of a
//!   workspace or the journal of an interrupted `migrate` (the reflogs of
//!   acetone's private refs do not count, and lose the lines that name it);
//! - nothing that stays refers to it, loose or in a pack, and git's commit-graph
//!   does not list it;
//! - an earlier run first saw it unreachable, and its file was last written or
//!   touched, longer ago than the grace period.
//!
//! The first-seen time is what protects a reader. An object can be years old
//! when it becomes unreachable, and a query may have been reading it at that
//! moment. The list does not see a spell of being reachable that began and ended
//! between two runs. The modification time protects a writer, which touches an object it
//! finds already stored (`GitStore::write_git_object`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gix::ObjectId;
use gix::object::Kind;

use crate::consolidate::{
    fsync_dir, idx_oids, is_valid_pack_stem, remove_if_present, write_synced,
};
use crate::error::{StoreError, reason};
use crate::git::{
    ACETONE_DIR, ANCHORS_ENTRY, GitStore, MANIFEST_ENTRY, START_ENTRY, SUMMARY_ENTRY,
};
use crate::hash::Hash;

/// Side file listing the unreachable objects known to be acetone's, each with
/// the time (seconds since 1970) a run first saw it unreachable.
const UNREACHABLE_FILE: &str = "acetone-unreachable";

/// Directory under `objects/` that holds an object between the decision to
/// delete it and the last look at its modification time.
const ASIDE_DIR: &str = "acetone-gc";

/// Directories of refs that only acetone uses. Their reflogs do not keep an
/// object from being deleted.
const PRIVATE_REFS: [&str; 2] = ["refs/worktree/acetone", "refs/acetone"];

/// Temporary object files younger than this are left alone whatever the grace
/// period: one may belong to a write that is still running.
const MIN_TEMP_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// What [`GitStore::expire_unreachable`] did.
#[derive(Default)]
pub(crate) struct Expired {
    /// Objects deleted.
    pub(crate) deleted: usize,
    /// acetone's unreachable objects kept, whether for the grace period or for
    /// what may need them.
    pub(crate) waiting: usize,
    /// Why nothing was deleted although some objects were due, if so.
    pub(crate) skipped: Option<&'static str>,
}

/// A loose object nothing named, and when its file was last written.
type Loose = HashMap<ObjectId, SystemTime>;

impl GitStore {
    /// Clear what an interrupted run left: an object set aside but not deleted
    /// goes back, and temporary files go.
    pub(crate) fn clear_leftovers(&self, grace: Duration) -> Result<(), StoreError> {
        let objects = self.objects_dir();
        let aside = objects.join(ASIDE_DIR);
        for (name, path) in files_in(&aside)? {
            if let Ok(hash) = Hash::from_hex(&name) {
                put_back(&path, &self.loose_path(&hash.oid()))?;
            }
        }
        let _ = std::fs::remove_dir(&aside);

        // Only consolidation writes these names, and we hold its lock.
        for (name, path) in files_in(&objects.join("pack"))? {
            let stem = name
                .strip_suffix(".pack.tmp")
                .or_else(|| name.strip_suffix(".idx.tmp"));
            if stem.is_some_and(is_valid_pack_stem) {
                remove_if_present(&path)?;
            }
        }
        // The names gix gives an object it is still writing.
        let old_enough = grace.max(MIN_TEMP_AGE);
        for (name, path) in files_in(&objects)? {
            let is_temp = name.strip_prefix(".tmp").is_some_and(|rest| {
                rest.len() == 6 && rest.bytes().all(|b| b.is_ascii_alphanumeric())
            });
            if is_temp && modified(&path)?.is_some_and(|at| older_than(at, old_enough)) {
                remove_if_present(&path)?;
            }
        }
        Ok(())
    }

    /// Whether the repository's configuration forbids deleting any object
    /// (`extensions.preciousObjects`, which git honours too).
    pub(crate) fn objects_are_precious(&self) -> bool {
        self.repo()
            .config_snapshot()
            .boolean("extensions.preciousObjects")
            .unwrap_or(false)
    }

    /// Delete acetone's unreachable loose objects whose grace period is over.
    ///
    /// `reachable` is every object some ref reaches, complete. `retired` are
    /// the objects just written out of packs that acetone wrote, so its own.
    /// `whole_repository` says every object in the repository is the graph's.
    pub(crate) fn expire_unreachable(
        &self,
        grace: Duration,
        reachable: HashSet<ObjectId>,
        retired: &HashSet<ObjectId>,
        whole_repository: bool,
    ) -> Result<Expired, StoreError> {
        self.expire_with(grace, reachable, retired, whole_repository, &|| {})
    }

    /// [`Self::expire_unreachable`], calling `walked` before the last look at
    /// the refs, so that a test can move one then.
    fn expire_with(
        &self,
        grace: Duration,
        mut reachable: HashSet<ObjectId>,
        retired: &HashSet<ObjectId>,
        whole_repository: bool,
        walked: &dyn Fn(),
    ) -> Result<Expired, StoreError> {
        // The refs are read again: packing can take minutes.
        self.add_reachable(self.named_objects()?, &mut reachable);
        let mut loose = self.loose_objects(&reachable)?;
        let listed = self.listed_objects(&loose)?;
        self.add_reachable(listed, &mut reachable);
        loose.retain(|oid, _| !reachable.contains(oid));

        let now = SystemTime::now();
        let earlier = self.read_unreachable()?;
        let ours: HashSet<ObjectId> = if whole_repository {
            loose.keys().copied().collect()
        } else {
            let mut ours = self.recognised(&loose);
            ours.extend(
                loose
                    .keys()
                    .filter(|oid| retired.contains(*oid) || earlier.contains_key(*oid)),
            );
            ours
        };
        let mut seen: HashMap<ObjectId, SystemTime> = ours
            .iter()
            .map(|oid| {
                // A time in the future says the clock was wrong: start again.
                let first = earlier.get(oid).copied().filter(|at| *at <= now);
                (*oid, first.unwrap_or(now))
            })
            .collect();
        // Written before anything is deleted: once a root is gone, only this
        // list says that what it held was acetone's.
        self.write_unreachable(&seen)?;

        // Whatever stays keeps what it refers to.
        let mut due: HashSet<ObjectId> = seen
            .iter()
            .filter(|(oid, first)| older_than(**first, grace) && older_than(loose[*oid], grace))
            .map(|(oid, _)| *oid)
            .collect();
        let mut expired = Expired {
            deleted: 0,
            waiting: seen.len(),
            skipped: None,
        };
        if due.is_empty() {
            return Ok(expired);
        }
        let mut staying: Vec<ObjectId> = loose
            .keys()
            .filter(|oid| !due.contains(*oid))
            .copied()
            .collect();
        // git's own `gc` packs unreachable objects too.
        let Ok(packed) = self.packed_objects() else {
            expired.skipped =
                Some("the index of a pack cannot be read, so what it needs is unknown");
            return Ok(expired);
        };
        staying.extend(packed);
        let mut kept = reachable;
        self.add_reachable(staying, &mut kept);
        walked();
        // One last look, for a ref moved while the walks above ran.
        self.add_reachable(self.named_objects()?, &mut kept);
        due.retain(|oid| !kept.contains(oid));
        if !due.is_empty() {
            let still_logged = self.forget_in_private_logs(&due)?;
            self.add_reachable(still_logged, &mut kept);
            due.retain(|oid| !kept.contains(oid));
        }

        for oid in &due {
            if self.delete_untouched(oid, loose[oid])? {
                expired.deleted += 1;
                seen.remove(oid);
            }
        }
        let _ = std::fs::remove_dir(self.objects_dir().join(ASIDE_DIR));
        expired.waiting = seen.len();
        if expired.deleted > 0 {
            self.write_unreachable(&seen)?;
        }
        Ok(expired)
    }

    /// Delete a loose object unless its file has been touched since `modified`.
    ///
    /// A writer that finds an object stored touches it and relies on it from
    /// then on. The file is renamed first, so a writer either touched it before
    /// that, which the second look sees, or finds it gone from its place after
    /// the touch and writes it anew.
    fn delete_untouched(&self, oid: &ObjectId, seen: SystemTime) -> Result<bool, StoreError> {
        let path = self.loose_path(oid);
        if modified(&path)? != Some(seen) {
            return Ok(false);
        }
        let aside = self.objects_dir().join(ASIDE_DIR);
        std::fs::create_dir_all(&aside)
            .map_err(|e| StoreError::backend("creating a directory for expired objects", e))?;
        let aside = aside.join(oid.to_string());
        match std::fs::rename(&path, &aside) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(StoreError::backend("setting an expired object aside", e)),
        }
        if modified(&aside)? != Some(seen) {
            put_back(&aside, &path)?;
            return Ok(false);
        }
        remove_if_present(&aside)?;
        Ok(true)
    }

    /// Add to `seen` everything reachable from `roots` that is not there yet.
    ///
    /// Unlike the walk that decides what to pack, this one takes what it can
    /// get: an object that is missing or damaged is kept and leads nowhere,
    /// since most of what it visits is garbage already.
    fn add_reachable(&self, roots: Vec<ObjectId>, seen: &mut HashSet<ObjectId>) {
        let mut stack: Vec<Named> = roots.into_iter().map(Named::object).collect();
        while let Some(Named { oid, place, .. }) = stack.pop() {
            if !seen.insert(oid) {
                continue;
            }
            let hash = Hash::from_oid(oid);
            // A blob leads nowhere, so its body is not read. A damaged object
            // that reads as one would lead nowhere here either way.
            let header = self.find_header(&hash);
            if matches!(header, Ok(Some(header)) if header.kind() == Kind::Blob) {
                continue;
            }
            if let Ok(Some((kind, data))) = self.read_any_capped(&hash) {
                let _ = push_children(oid, kind, &data, place, &mut stack);
            }
        }
    }

    /// Every object named by a ref, a reflog or one of the files in which git
    /// records an operation in progress, in any worktree.
    ///
    /// The refs acetone knows how to read come through the ref store. The rest
    /// is found by looking for hashes in the text of the files, which cannot
    /// miss a ref namespace or a state file that this code has not heard of.
    fn named_objects(&self) -> Result<Vec<ObjectId>, StoreError> {
        let (graph, others) = self.classify_ref_roots(&|_| true)?;
        let mut named: HashSet<ObjectId> = graph.into_iter().chain(others).collect();
        for dir in self.git_dirs()? {
            for (name, path) in files_in(&dir)? {
                // acetone's own side files name objects without needing them.
                if !name.starts_with("acetone-") && !name.starts_with("config") {
                    self.hashes_in(&path, &mut named)?;
                }
            }
            let logs = dir.join("logs");
            for sub in ["refs", "logs", "rebase-merge", "rebase-apply", "sequencer"] {
                for path in files_under(&dir.join(sub))? {
                    if !PRIVATE_REFS.iter().any(|r| path.starts_with(logs.join(r))) {
                        self.hashes_in(&path, &mut named)?;
                    }
                }
            }
        }
        // Two of acetone's own records name commits that no ref need reach: the
        // start of a workspace, and the journal of an interrupted `migrate`.
        let roots: Vec<ObjectId> = named.iter().copied().collect();
        for oid in roots {
            self.hashes_noted_in(oid, &mut named);
        }
        let null = ObjectId::null(self.object_hash());
        named.remove(&null);
        Ok(named.into_iter().collect())
    }

    /// Drop the lines that name an object in `due` from the reflogs of acetone's
    /// private refs, since `git fsck` calls a line that names a missing object
    /// an error. Returns the hashes in any log that cannot be changed now.
    ///
    /// Outside a bare repository every save of a workspace is logged, so taking
    /// these logs as a reason to keep an object would keep every workspace until
    /// git next expires its reflogs.
    fn forget_in_private_logs(&self, due: &HashSet<ObjectId>) -> Result<Vec<ObjectId>, StoreError> {
        let mut kept = HashSet::new();
        for dir in self.git_dirs()? {
            let logs = dir.join("logs");
            for private in PRIVATE_REFS {
                for path in files_under(&logs.join(private))? {
                    let mut named = HashSet::new();
                    self.hashes_in(&path, &mut named)?;
                    if named.is_disjoint(due) {
                        continue;
                    }
                    // Whoever appends to a reflog holds the lock on its ref.
                    let name = path.strip_prefix(&logs).unwrap_or(&path);
                    let lock = gix::lock::Marker::acquire_to_hold_resource(
                        dir.join(name),
                        gix::lock::acquire::Fail::Immediately,
                        Some(dir.clone()),
                        0,
                    );
                    if lock.is_err() {
                        kept.extend(named);
                        continue;
                    }
                    let text = read_file(&path)?;
                    let mut left = Vec::with_capacity(text.len());
                    for line in text.split_inclusive(|b| *b == b'\n') {
                        let mut named = HashSet::new();
                        self.hashes_in_text(line, &mut named);
                        if named.is_disjoint(due) {
                            left.extend_from_slice(line);
                        }
                    }
                    let temp = self.repo().common_dir().join("acetone-reflog.tmp");
                    write_synced(&temp, &left, "writing a reflog")?;
                    std::fs::rename(&temp, &path)
                        .map_err(|e| StoreError::backend("replacing a reflog", e))?;
                }
            }
        }
        Ok(kept.into_iter().collect())
    }

    /// The common directory and that of every linked worktree.
    fn git_dirs(&self) -> Result<Vec<PathBuf>, StoreError> {
        let common = self.repo().common_dir();
        let mut dirs = dirs_in(&common.join("worktrees"))?;
        dirs.push(common.to_owned());
        Ok(dirs)
    }

    /// Add the hashes written in `oid` if it is a blob, or in the start entry of
    /// the workspace tree that it is.
    fn hashes_noted_in(&self, oid: ObjectId, found: &mut HashSet<ObjectId>) {
        let read = |oid: ObjectId| self.read_any_capped(&Hash::from_oid(oid)).ok().flatten();
        let entry = |data: &[u8], name: &str| {
            let mut entries = entries(data, self.object_hash())?.into_iter();
            entries.find(|(n, ..)| n == name).map(|(_, oid, _)| oid)
        };
        let note = match read(oid) {
            Some((Kind::Tree, root)) => entry(&root, ACETONE_DIR)
                .and_then(read)
                .and_then(|(_, dir)| entry(&dir, START_ENTRY))
                .and_then(read),
            other => other,
        };
        if let Some((Kind::Blob, text)) = note {
            self.hashes_in_text(&text, found);
        }
    }

    /// Add every object hash written out in full in the text file at `path`.
    fn hashes_in(&self, path: &Path, found: &mut HashSet<ObjectId>) -> Result<(), StoreError> {
        self.hashes_in_text(&read_file(path)?, found);
        Ok(())
    }

    fn hashes_in_text(&self, text: &[u8], found: &mut HashSet<ObjectId>) {
        let len = self.object_hash().len_in_hex();
        for run in text.split(|b| !b.is_ascii_hexdigit()) {
            if run.len() == len
                && let Ok(oid) = ObjectId::from_hex(run)
            {
                found.insert(oid);
            }
        }
    }

    /// Every object in a pack of this repository.
    fn packed_objects(&self) -> Result<Vec<ObjectId>, StoreError> {
        let mut packed = Vec::new();
        for (name, path) in files_in(&self.objects_dir().join("pack"))? {
            if name.ends_with(".idx") {
                packed.extend(idx_oids(&read_file(&path)?, self.object_hash())?);
            }
        }
        Ok(packed)
    }

    /// Those of `loose` that one of git's binary files lists: files staged for a
    /// commit, in an index, and commits in a commit-graph. `git fsck` calls a
    /// commit-graph that lists a missing commit an error.
    ///
    /// Both store an object id as plain bytes, so the ids are looked for at
    /// every position. A chance match only keeps an object.
    fn listed_objects(&self, loose: &Loose) -> Result<Vec<ObjectId>, StoreError> {
        let mut listed = Vec::new();
        if loose.is_empty() {
            return Ok(listed);
        }
        let info = self.objects_dir().join("info");
        let mut dirs = self.git_dirs()?;
        dirs.extend([info.join("commit-graphs"), info]);
        for dir in dirs {
            for (_, path) in files_in(&dir)? {
                let data = read_file(&path)?;
                if !data.starts_with(b"DIRC") && !data.starts_with(b"CGPH") {
                    continue;
                }
                listed.extend(
                    data.windows(self.object_hash().len_in_bytes())
                        .filter_map(|bytes| ObjectId::try_from(bytes).ok())
                        .filter(|oid| loose.contains_key(oid)),
                );
            }
        }
        Ok(listed)
    }

    /// Every loose object not in `reachable`, with its modification time.
    fn loose_objects(&self, reachable: &HashSet<ObjectId>) -> Result<Loose, StoreError> {
        let mut loose = Loose::new();
        for dir in dirs_in(&self.objects_dir())? {
            let Some(shard) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if shard.len() != 2 {
                continue;
            }
            for (rest, path) in files_in(&dir)? {
                let hex = format!("{shard}{rest}");
                let Ok(oid) = ObjectId::from_hex(hex.as_bytes()) else {
                    continue;
                };
                if oid.kind() == self.object_hash()
                    && !reachable.contains(&oid)
                    && let Some(at) = modified(&path)?
                {
                    loose.insert(oid, at);
                }
            }
        }
        Ok(loose)
    }

    /// The members of `loose` that are acetone's by their shape: a workspace or
    /// commit tree, what it holds, and the commits and tags that name one.
    fn recognised(&self, loose: &Loose) -> HashSet<ObjectId> {
        let mut ours = HashSet::new();
        // Commits and tags, each with the object it names.
        let mut naming: Vec<(ObjectId, ObjectId)> = Vec::new();
        for oid in loose.keys() {
            let Ok(Some((kind, data))) = self.read_any_capped(&Hash::from_oid(*oid)) else {
                continue;
            };
            match kind {
                Kind::Tree => {
                    if let Some(members) = self.graph_tree(&data) {
                        ours.insert(*oid);
                        ours.extend(members);
                    }
                }
                Kind::Commit => {
                    if let Ok(commit) = gix::objs::CommitRef::from_bytes(&data, oid.kind()) {
                        naming.push((*oid, commit.tree()));
                    }
                }
                Kind::Tag => {
                    if let Ok(tag) = gix::objs::TagRef::from_bytes(&data, oid.kind()) {
                        naming.push((*oid, tag.target()));
                    }
                }
                Kind::Blob => {}
            }
        }
        // A tag can name a tag, so go round until nothing is added.
        loop {
            let before = naming.len();
            naming.retain(|(oid, target)| {
                let named = ours.contains(target) || self.is_graph_tree(target);
                if named {
                    ours.insert(*oid);
                }
                !named
            });
            if naming.len() == before {
                break;
            }
        }
        ours.retain(|oid| loose.contains_key(oid));
        ours
    }

    fn is_graph_tree(&self, oid: &ObjectId) -> bool {
        matches!(
            self.read_any_capped(&Hash::from_oid(*oid)),
            Ok(Some((Kind::Tree, data))) if self.graph_tree(&data).is_some()
        )
    }

    /// Everything under the root tree `data` if it has exactly the shape
    /// acetone writes, else `None`.
    ///
    /// The shape is `.acetone/` and perhaps a summary, with nothing else beside
    /// them. Inside are a manifest and, unless the graph is empty, anchors:
    /// blobs each filed under its own hash. A tree of the user's own files
    /// that contains a copy of a graph has other entries, and does not match.
    fn graph_tree(&self, data: &[u8]) -> Option<Vec<ObjectId>> {
        let read = |oid: ObjectId| match self.read_any_capped(&Hash::from_oid(oid)) {
            Ok(Some((Kind::Tree, data))) => entries(&data, oid.kind()),
            _ => None,
        };
        let mut members = Vec::new();
        let mut acetone = None;
        for (name, oid, is_tree) in entries(data, self.object_hash())? {
            match name.as_str() {
                ACETONE_DIR if is_tree => acetone = Some(oid),
                SUMMARY_ENTRY if !is_tree => {}
                _ => return None,
            }
            members.push(oid);
        }
        let mut has_manifest = false;
        let mut anchors = None;
        for (name, oid, is_tree) in read(acetone?)? {
            match name.as_str() {
                MANIFEST_ENTRY if !is_tree => has_manifest = true,
                START_ENTRY if !is_tree => {}
                ANCHORS_ENTRY if is_tree => anchors = Some(oid),
                _ => return None,
            }
            members.push(oid);
        }
        if !has_manifest {
            return None;
        }
        if let Some(anchors) = anchors {
            for (prefix, shard, is_tree) in read(anchors)? {
                if !is_tree {
                    return None;
                }
                members.push(shard);
                for (rest, oid, is_tree) in read(shard)? {
                    if is_tree || format!("{prefix}{rest}") != *oid {
                        return None;
                    }
                    members.push(oid);
                }
            }
        }
        Some(members)
    }

    /// The list a previous run left. Lines that do not parse are skipped: an
    /// object that is not listed only waits longer.
    fn read_unreachable(&self) -> Result<HashMap<ObjectId, SystemTime>, StoreError> {
        let data = read_file(&self.repo().common_dir().join(UNREACHABLE_FILE))?;
        Ok(String::from_utf8_lossy(&data)
            .lines()
            .filter_map(|line| {
                let (hex, seconds) = line.split_once(' ')?;
                let at = UNIX_EPOCH.checked_add(Duration::from_secs(seconds.parse().ok()?))?;
                Some((Hash::from_hex(hex).ok()?.oid(), at))
            })
            .collect())
    }

    fn write_unreachable(&self, seen: &HashMap<ObjectId, SystemTime>) -> Result<(), StoreError> {
        let mut lines: Vec<String> = seen
            .iter()
            .map(|(oid, at)| {
                let seconds = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
                format!("{oid} {seconds}\n")
            })
            .collect();
        lines.sort_unstable();
        self.replace_side_file(UNREACHABLE_FILE, lines.concat().as_bytes())
    }

    /// Replace a side file in the common directory through a temporary one, so
    /// that a crash leaves the old contents or the new.
    pub(crate) fn replace_side_file(&self, name: &str, body: &[u8]) -> Result<(), StoreError> {
        let dir = self.repo().common_dir();
        let temp = dir.join(format!("{name}.tmp"));
        write_synced(&temp, body, "writing a gc side file")?;
        std::fs::rename(&temp, dir.join(name))
            .map_err(|e| StoreError::backend("replacing a gc side file", e))?;
        fsync_dir(dir)
    }

    pub(crate) fn objects_dir(&self) -> PathBuf {
        self.repo().common_dir().join("objects")
    }

    pub(crate) fn loose_path(&self, oid: &ObjectId) -> PathBuf {
        let hex = oid.to_string();
        let (shard, rest) = hex.split_at(2);
        self.objects_dir().join(shard).join(rest)
    }
}

/// An object to visit in a walk.
pub(crate) struct Named {
    pub(crate) oid: ObjectId,
    /// Whether it was named by a tree entry for a file (or a symbolic link),
    /// which can only be a blob.
    pub(crate) file: bool,
    pub(crate) place: Place,
}

/// What a tree is for, going by the names on the way to it. Whatever is there
/// may not be what it should, so this decides only how it is packed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Place {
    /// Anything but the three below.
    Elsewhere,
    /// The `.acetone/` directory.
    Acetone,
    /// The anchor tree, `.acetone/chunks/`.
    Anchors,
    /// The part of an anchor tree for the chunks whose hashes start with this
    /// byte.
    Shard(u8),
}

impl Place {
    /// The place of the directory called `name` in a tree at this one.
    fn directory(self, name: &[u8]) -> Self {
        let shard = |name: &[u8]| match name {
            [_, _] => u8::from_str_radix(std::str::from_utf8(name).ok()?, 16).ok(),
            _ => None,
        };
        match self {
            Place::Elsewhere if name == ACETONE_DIR.as_bytes() => Place::Acetone,
            Place::Acetone if name == ANCHORS_ENTRY.as_bytes() => Place::Anchors,
            Place::Anchors => shard(name).map_or(Place::Elsewhere, Place::Shard),
            _ => Place::Elsewhere,
        }
    }
}

impl Named {
    /// One named by a ref, a commit, a tag or a tree entry for a directory.
    pub(crate) fn object(oid: ObjectId) -> Self {
        Named {
            oid,
            file: false,
            place: Place::Elsewhere,
        }
    }
}

/// Push the objects that `oid`, found at `place` and with contents `data`,
/// refers to. A commit's parents go on top of its tree, so that a walk comes to
/// the trees of a history oldest first, each just after the one it replaced.
pub(crate) fn push_children(
    oid: ObjectId,
    kind: Kind,
    data: &[u8],
    place: Place,
    stack: &mut Vec<Named>,
) -> Result<(), StoreError> {
    match kind {
        Kind::Commit => {
            let commit = gix::objs::CommitRef::from_bytes(data, oid.kind())
                .map_err(|e| StoreError::corrupt("commit for consolidation", reason(&e)))?;
            stack.push(Named::object(commit.tree()));
            stack.extend(commit.parents().map(Named::object));
        }
        Kind::Tree => {
            let tree = gix::objs::TreeRef::from_bytes(data, oid.kind())
                .map_err(|e| StoreError::corrupt("tree for consolidation", reason(&e)))?;
            for entry in tree.entries {
                // A submodule's commit lives in another repository.
                if !entry.mode.is_commit() {
                    stack.push(Named {
                        oid: entry.oid.to_owned(),
                        file: entry.mode.is_blob_or_symlink(),
                        place: if entry.mode.is_tree() {
                            place.directory(entry.filename)
                        } else {
                            Place::Elsewhere
                        },
                    });
                }
            }
        }
        Kind::Tag => {
            let tag = gix::objs::TagRef::from_bytes(data, oid.kind())
                .map_err(|e| StoreError::corrupt("tag for consolidation", reason(&e)))?;
            stack.push(Named::object(tag.target()));
        }
        Kind::Blob => {}
    }
    Ok(())
}

/// A tree's entries as (name, object, whether it is a tree). `None` if the tree
/// does not decode or holds anything but trees and plain files.
fn entries(data: &[u8], hash: gix::hash::Kind) -> Option<Vec<(String, ObjectId, bool)>> {
    gix::objs::TreeRef::from_bytes(data, hash)
        .ok()?
        .entries
        .iter()
        .map(|entry| {
            let name = std::str::from_utf8(entry.filename).ok()?;
            let plain = entry.mode.is_blob() && !entry.mode.is_executable();
            (entry.mode.is_tree() || plain)
                .then(|| (name.to_owned(), entry.oid.to_owned(), entry.mode.is_tree()))
        })
        .collect()
}

/// Rename an object set aside back to its place, unless a writer has put a new
/// copy there.
fn put_back(aside: &Path, path: &Path) -> Result<(), StoreError> {
    // A link, unlike a rename, does not replace what is there: a new copy may
    // have been touched, and this one looks old.
    match std::fs::hard_link(aside, path) {
        Ok(()) => return remove_if_present(aside),
        Err(_) if path.exists() => return remove_if_present(aside),
        // Not every file system has hard links.
        Err(_) => {}
    }
    std::fs::rename(aside, path).map_err(|e| StoreError::backend("putting an object back", e))
}

/// Set the time of the file at `path` to now. `NotFound` if `gc` sets the file
/// aside meanwhile: between the open and the touch it would not see the touch.
/// `opened` is called there, so that a test can be `gc`.
pub(crate) fn touch(path: &Path, opened: impl FnOnce()) -> std::io::Result<()> {
    let file = std::fs::File::open(path)?;
    opened();
    file.set_modified(SystemTime::now())?;
    std::fs::metadata(path).map(|_| ())
}

fn older_than(at: SystemTime, age: Duration) -> bool {
    // An error means the time is in the future: not old.
    at.elapsed().is_ok_and(|elapsed| elapsed >= age)
}

/// When the file was last modified, or `None` if it is gone.
fn modified(path: &Path) -> Result<Option<SystemTime>, StoreError> {
    match std::fs::symlink_metadata(path).and_then(|meta| meta.modified()) {
        Ok(at) => Ok(Some(at)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(StoreError::backend("reading an object's age", e)),
    }
}

/// The contents of a file, empty if it is gone.
fn read_file(path: &Path) -> Result<Vec<u8>, StoreError> {
    match std::fs::read(path) {
        Ok(data) => Ok(data),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(StoreError::backend(
            "reading a file in the git directory",
            e,
        )),
    }
}

/// The files directly in `dir` with their names; none if there is no `dir`.
pub(crate) fn files_in(dir: &Path) -> Result<Vec<(String, PathBuf)>, StoreError> {
    let mut files = Vec::new();
    for (path, is_dir) in children(dir)? {
        // A symbolic link counts by what it leads to: old git links refs.
        if !is_dir
            && path.is_file()
            && let Some(name) = path.file_name()
        {
            files.push((name.to_string_lossy().into_owned(), path));
        }
    }
    Ok(files)
}

/// The files in `dir` and in every directory below it.
fn files_under(dir: &Path) -> Result<Vec<PathBuf>, StoreError> {
    let mut files = Vec::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        files.extend(files_in(&dir)?.into_iter().map(|(_, path)| path));
        dirs.extend(dirs_in(&dir)?);
    }
    Ok(files)
}

/// The directories directly in `dir`, symbolic links not followed.
fn dirs_in(dir: &Path) -> Result<Vec<PathBuf>, StoreError> {
    Ok(children(dir)?
        .into_iter()
        .filter_map(|(path, is_dir)| is_dir.then_some(path))
        .collect())
}

fn children(dir: &Path) -> Result<Vec<(PathBuf, bool)>, StoreError> {
    let err = |e| StoreError::backend("listing a git directory", e);
    let listing = match std::fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(err(e)),
    };
    listing
        .map(|entry| {
            let entry = entry.map_err(err)?;
            Ok((entry.path(), entry.file_type().map_err(err)?.is_dir()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ChunkStore as _;

    fn new_store() -> (tempfile::TempDir, GitStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = GitStore::create(&dir.path().join("repo.git")).expect("create");
        (dir, store)
    }

    fn age(path: &Path) -> SystemTime {
        let old = SystemTime::now() - Duration::from_secs(1_000_000);
        std::fs::File::open(path)
            .and_then(|file| file.set_modified(old))
            .expect("age");
        modified(path).expect("stat").expect("there")
    }

    /// `gc` sets the object aside after a writer has opened it and before the
    /// writer touches it: the writer must learn that the file is gone.
    #[test]
    fn a_touch_that_gc_did_not_see_does_not_count() {
        let (_dir, store) = new_store();
        let oid = store.put(b"wanted again").expect("put").oid();
        let path = store.loose_path(&oid);
        let seen = age(&path);
        let touched = touch(&path, || {
            assert!(store.delete_untouched(&oid, seen).expect("delete"));
        });
        assert_eq!(
            touched.expect_err("gone").kind(),
            std::io::ErrorKind::NotFound
        );
    }

    /// A ref can start to name an object while the walks run.
    #[test]
    fn a_ref_moved_during_the_walk_keeps_its_object() {
        for moved in [false, true] {
            let (_dir, store) = new_store();
            let hash = store.put(b"wanted again").expect("put");
            let path = store.loose_path(&hash.oid());
            age(&path);
            let name = store.repo().common_dir().join("refs/heads/late");
            let walked = || {
                if moved {
                    std::fs::write(&name, format!("{hash}\n")).expect("ref");
                }
            };
            store
                .expire_with(
                    Duration::ZERO,
                    HashSet::new(),
                    &HashSet::new(),
                    true,
                    &walked,
                )
                .expect("expire");
            assert_eq!(path.exists(), moved);
        }
    }

    /// The new copy is the one whose time a writer relies on.
    #[test]
    fn putting_an_object_back_leaves_a_new_copy_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (aside, path) = (dir.path().join("aside"), dir.path().join("object"));
        std::fs::write(&aside, "old").expect("write");
        age(&aside);
        std::fs::write(&path, "new").expect("write");
        put_back(&aside, &path).expect("put back");
        assert_eq!(std::fs::read(&path).expect("read"), b"new");
        assert!(!aside.exists());

        std::fs::rename(&path, &aside).expect("rename");
        put_back(&aside, &path).expect("put back");
        assert!(path.exists() && !aside.exists());
    }

    /// A writer that stores an object at the moment it is being deleted ends up
    /// with the object stored, whichever of the two is first.
    #[test]
    fn a_touch_during_the_deletion_saves_the_object() {
        let (dir, store) = new_store();
        let path = dir.path().join("repo.git");
        let writer = GitStore::open(&path).expect("open");
        let oid = store.put(b"wanted again").expect("put").oid();
        let mut deleted = 0;
        for round in 0..1000 {
            store.put(b"wanted again").expect("put");
            let seen = age(&store.loose_path(&oid));
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let gc = GitStore::open(&path).expect("open");
                    barrier.wait();
                    for _ in 0..round % 40 {
                        std::hint::spin_loop();
                    }
                    deleted += usize::from(gc.delete_untouched(&oid, seen).expect("delete"));
                });
                barrier.wait();
                writer.put(b"wanted again").expect("put");
            });
            assert!(store.loose_path(&oid).exists(), "lost in round {round}");
        }
        assert!(deleted > 0, "the writer always won, so nothing was tested");
    }
}
