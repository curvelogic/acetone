//! Consolidation (gc) contract tests (ADR-0011, bead acetone-63m.13).
//!
//! The load-bearing property is **representation-only**: consolidation must
//! preserve every object's bytes and address exactly while changing only how
//! they are stored. These tests build a multi-version repository, consolidate,
//! and assert the whole object set is byte-for-byte identical (via git's own
//! object walk and via the store's read path), that deltas were actually
//! chosen, that pruning shrank the store, and that git accepts the result.

mod common;

use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, UNIX_EPOCH};

use acetone_store::{
    ChunkStore, CommitStore, ConsolidateOptions, GitStore, GitStoreOptions, Hash, NewCommit,
    ObjectFormat, RefStore, StoreError,
};
use common::{git, new_store, repo_path};

/// splitmix64, for deterministic chunk bodies.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// A deterministic ~4 KiB chunk `i` at version `v`: version 0 is a random
/// body, each later version rewrites one 32-byte window — the near-identical
/// successive-version shape consolidation exists to delta.
fn make_chunk(i: usize, v: usize) -> Vec<u8> {
    let mut rng = Rng(0x100 + i as u64);
    let mut data: Vec<u8> = (0..4096).map(|_| (rng.next() & 0xff) as u8).collect();
    for k in 0..v {
        let pos = (i * 7 + k * 131) % (4096 - 32);
        let mut r = Rng(0x9999 + (v * 1000 + i * 10 + k) as u64);
        for b in &mut data[pos..pos + 32] {
            *b = (r.next() & 0xff) as u8;
        }
    }
    data
}

/// The set of every object OID present in the repository, via git's own walk.
fn all_object_oids(repo: &std::path::Path) -> BTreeSet<String> {
    git(
        repo,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    )
    .lines()
    .map(str::to_owned)
    .collect()
}

/// Count loose object files (two-hex shard dirs under objects/).
fn loose_object_count(repo: &std::path::Path) -> usize {
    let objects = repo.join("objects");
    let mut count = 0;
    for shard in std::fs::read_dir(&objects).into_iter().flatten().flatten() {
        let name = shard.file_name();
        let name = name.to_string_lossy();
        if name.len() == 2 && name.chars().all(|c| c.is_ascii_hexdigit()) {
            count += std::fs::read_dir(shard.path())
                .into_iter()
                .flatten()
                .count();
        }
    }
    count
}

/// Build `versions` versions of `chunks` chunks each, anchoring every version
/// in a commit on a `refs/heads/main` chain, recording the (new→previous)
/// predecessor hint for each rewritten chunk. Returns every chunk's
/// (hash, bytes) across all versions.
fn build_history(store: &GitStore, chunks: usize, versions: usize) -> Vec<(Hash, Vec<u8>)> {
    let mut all: Vec<(Hash, Vec<u8>)> = Vec::new();
    let mut prev: Vec<Hash> = Vec::new();
    let mut ref_current: Option<Hash> = None;
    for v in 0..versions {
        let mut cur = Vec::with_capacity(chunks);
        let mut hints = Vec::new();
        for i in 0..chunks {
            let data = make_chunk(i, v);
            let hash = store.put(&data).expect("put chunk");
            if let Some(&base) = prev.get(i) {
                hints.push((hash, base));
            }
            all.push((hash, data));
            cur.push(hash);
        }
        store.record_base_hints(&hints).expect("record hints");
        let manifest = format!("version {v}\n");
        let message = format!("v{v}");
        let mut new = NewCommit::new(manifest.as_bytes(), "history\n", &message);
        let parents: Vec<Hash> = ref_current.into_iter().collect();
        new.parents = &parents;
        new.anchors = &cur;
        let commit = store.create_commit(&new).expect("commit");
        store
            .write_ref("refs/heads/main", ref_current.as_ref(), &commit)
            .expect("write ref");
        ref_current = Some(commit);
        prev = cur;
    }
    all
}

#[test]
fn consolidation_is_representation_only_and_deltifies() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let all = build_history(&store, 16, 6);

    let before = all_object_oids(&repo);
    let loose_before = loose_object_count(&repo);

    let stats = store
        .consolidate(ConsolidateOptions::default())
        .expect("consolidate");

    // Deltas were actually chosen (the whole point) and every reachable
    // object was packed.
    assert_eq!(
        stats.objects,
        before.len(),
        "packed the whole reachable set"
    );
    assert!(stats.deltas > 0, "predecessor hints must produce deltas");
    assert!(stats.pruned_loose > 0, "loose objects must be pruned");

    // Representation-only: git sees exactly the same object set afterwards —
    // no OID changed, nothing was lost or added.
    let store = GitStore::open(&repo).expect("reopen");
    let after = all_object_oids(&repo);
    assert_eq!(before, after, "the object set must be byte-identical");

    // Every chunk still reads back byte-for-byte through the store.
    for (hash, data) in &all {
        let got = store.get(hash).expect("get").expect("present");
        assert_eq!(
            got.as_ref(),
            data.as_slice(),
            "chunk {hash} content preserved"
        );
    }

    // The tip commit and its manifest survive unchanged.
    let tip = store
        .read_ref("refs/heads/main")
        .expect("read ref")
        .expect("ref present");
    let commit = store
        .read_commit(&tip)
        .expect("read commit")
        .expect("present");
    assert_eq!(commit.manifest.as_ref(), b"version 5\n");

    // Pruning actually shrank the loose store, and git is happy with the pack.
    assert!(
        loose_object_count(&repo) < loose_before,
        "loose objects should have dropped"
    );
    git(&repo, &["fsck", "--strict"]);
}

/// `refs/replace/X` makes git (and gix, by default) return another object
/// when asked for X. A store that followed it would read the wrong bytes, and
/// consolidation would pack them under X's id and prune the real X.
#[test]
fn replacement_refs_change_neither_reads_nor_consolidation() {
    for own_config in [None, Some("true")] {
        let (dir, store) = new_store();
        let repo = repo_path(&dir);
        let all = build_history(&store, 4, 2);
        drop(store);
        let (replaced, original) = &all[0];
        let (other, _) = &all[1];
        git(&repo, &["replace", &replaced.to_hex(), &other.to_hex()]);
        if let Some(value) = own_config {
            git(&repo, &["config", "core.useReplaceRefs", value]);
        }

        let store = GitStore::open(&repo).expect("open");
        let read = |store: &GitStore| store.get(replaced).expect("get").expect("present");
        assert_eq!(
            read(&store).as_ref(),
            original.as_slice(),
            "a read returns the object asked for (own config: {own_config:?})"
        );

        let stats = store
            .consolidate(ConsolidateOptions::default())
            .expect("consolidate");
        assert!(stats.pruned_loose > 0, "loose objects must be pruned");
        let store = GitStore::open(&repo).expect("reopen");
        assert_eq!(
            read(&store).as_ref(),
            original.as_slice(),
            "the object survives consolidation (own config: {own_config:?})"
        );
        git(&repo, &["--no-replace-objects", "fsck", "--strict"]);
    }
}

/// The `.pack` files under `objects/pack`.
fn pack_files(repo: &std::path::Path) -> Vec<std::path::PathBuf> {
    let dir = repo.join("objects").join("pack");
    std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "pack"))
        .collect()
}

/// Running `gc` twice must never truncate the live pack in place. The stem is
/// content-addressed (`pack-<trailer>`), so a no-change second consolidation
/// regenerates the identical stem; and once the first run pruned the loose
/// sources, the pack is the *only* copy of those objects — reopening it for a
/// truncate-then-rewrite is a crash window that can destroy the repository.
/// Installing an already-present pack must be a no-op.
///
/// The test dates the installed pack long ago and consolidates again. Writing
/// the pack in place would change its modification time, and replacing it would
/// change its inode too, even though the bytes come out the same. Neither check
/// depends on permissions, which do not bind root.
#[test]
fn second_consolidation_does_not_truncate_the_live_pack() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let all = build_history(&store, 8, 4);

    store
        .consolidate(ConsolidateOptions::default())
        .expect("first consolidate");

    let packs = pack_files(&repo);
    assert_eq!(
        packs.len(),
        1,
        "exactly one consolidation pack after first gc"
    );
    let pack_path = packs.into_iter().next().expect("one pack");
    let bytes_before = std::fs::read(&pack_path).expect("read pack bytes");

    // Opened for reading only: setting the times needs ownership, not write
    // access, and an installed pack may be read-only.
    std::fs::File::open(&pack_path)
        .and_then(|pack| pack.set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000)))
        .expect("date the pack");
    let identity = || {
        let meta = std::fs::metadata(&pack_path).expect("meta");
        (meta.ino(), meta.modified().expect("mtime"))
    };
    let before = identity();

    store
        .consolidate(ConsolidateOptions::default())
        .expect("second consolidate");
    assert_eq!(
        identity(),
        before,
        "the live pack must not be written again"
    );

    // Same content-addressed stem (not a spurious second pack), left untouched.
    let packs_after = pack_files(&repo);
    assert_eq!(
        packs_after,
        vec![pack_path.clone()],
        "still the one same pack"
    );
    let bytes_after = std::fs::read(&pack_path).expect("read pack bytes");
    assert_eq!(
        bytes_before, bytes_after,
        "the live pack must be byte-identical"
    );

    // Every object still reads back byte-for-byte across the double gc.
    let store = GitStore::open(&repo).expect("reopen");
    for (hash, data) in &all {
        let got = store.get(hash).expect("get").expect("present");
        assert_eq!(
            got.as_ref(),
            data.as_slice(),
            "chunk {hash} preserved across double gc"
        );
    }
}

/// The idempotent no-op only fires when *both* `{stem}.pack` and `{stem}.idx`
/// exist. The other crash state — a `.pack` published but the run interrupted
/// before the `.idx` (git ignores such a pack; the loose sources are still
/// unpruned) — must instead be *healed*: a later `gc` proceeds and rewrites the
/// pack via temp+rename, producing a complete pack+index. This test recreates
/// that state (pack present, index removed, loose sources intact) and asserts
/// the next consolidation heals it and git accepts the result.
#[test]
fn consolidation_heals_a_pack_present_without_its_index() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let all = build_history(&store, 8, 4);

    // Consolidate WITHOUT pruning loose, so the objects remain available as
    // loose while we simulate the crash-between-renames state below.
    let mut opts = ConsolidateOptions::default();
    opts.prune_loose = false;
    store
        .consolidate(opts)
        .expect("first consolidate (no prune)");

    let packs = pack_files(&repo);
    assert_eq!(packs.len(), 1, "one pack after first gc");
    let pack_path = packs.into_iter().next().expect("one pack");
    let idx_path = pack_path.with_extension("idx");

    // Simulate a crash after the .pack rename but before the .idx: the index is
    // gone, git ignores the pack, but the loose sources are intact.
    std::fs::remove_file(&idx_path).expect("remove index");
    assert!(
        pack_path.exists() && !idx_path.exists(),
        "pack without index"
    );

    // The next gc must not no-op (index absent): it heals the pack+index.
    store
        .consolidate(ConsolidateOptions::default())
        .expect("second consolidate heals the pack");

    assert!(idx_path.exists(), "index restored");
    assert!(pack_path.exists(), "pack present");
    git(&repo, &["fsck", "--strict"]);

    let store = GitStore::open(&repo).expect("reopen");
    for (hash, data) in &all {
        let got = store.get(hash).expect("get").expect("present");
        assert_eq!(got.as_ref(), data.as_slice(), "chunk {hash} healed");
    }
}

#[test]
fn consolidation_is_representation_only_on_a_sha256_repo() {
    // The pack/index writers are hash-kind parameterised; exercise the 32-byte
    // OID path end to end (base refs, oid table, both trailers) against a real
    // SHA-256 repository.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo.git");
    let mut options = GitStoreOptions::default();
    options.object_format = ObjectFormat::Sha256;
    let store = GitStore::create_with(&repo, options).expect("create sha256 store");
    let all = build_history(&store, 8, 4);

    let before = all_object_oids(&repo);
    let stats = store
        .consolidate(ConsolidateOptions::default())
        .expect("consolidate");
    assert_eq!(stats.objects, before.len());
    assert!(stats.deltas > 0, "sha256 deltas must be chosen too");

    let store = GitStore::open(&repo).expect("reopen");
    assert_eq!(
        before,
        all_object_oids(&repo),
        "representation-only (sha256)"
    );
    for (hash, data) in &all {
        assert_eq!(store.get(hash).unwrap().unwrap().as_ref(), data.as_slice());
    }
    git(&repo, &["fsck", "--strict"]);
}

#[test]
fn consolidation_without_hints_stores_whole_and_preserves_bytes() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);

    // A repository with no recorded hints: build history but skip the hint
    // log by using a store that never records (record nothing).
    let mut all = Vec::new();
    let mut ref_current: Option<Hash> = None;
    for v in 0..3 {
        let data = make_chunk(0, v);
        let hash = store.put(&data).expect("put");
        all.push((hash, data));
        let mut new = NewCommit::new(b"m\n", "s\n", "c");
        let parents: Vec<Hash> = ref_current.into_iter().collect();
        new.parents = &parents;
        let anchors = [hash];
        new.anchors = &anchors;
        let commit = store.create_commit(&new).expect("commit");
        store
            .write_ref("refs/heads/main", ref_current.as_ref(), &commit)
            .expect("ref");
        ref_current = Some(commit);
    }

    let before = all_object_oids(&repo);
    let stats = store
        .consolidate(ConsolidateOptions::default())
        .expect("consolidate");
    assert_eq!(stats.deltas, 0, "no hints ⇒ no deltas");
    assert_eq!(stats.whole, stats.objects);

    let store = GitStore::open(&repo).expect("reopen");
    assert_eq!(before, all_object_oids(&repo), "representation-only");
    for (hash, data) in &all {
        assert_eq!(store.get(hash).unwrap().unwrap().as_ref(), data.as_slice());
    }
    git(&repo, &["fsck", "--strict"]);
}

/// Count `*.pack` files in the repository's pack directory.
fn pack_count(repo: &std::path::Path) -> usize {
    std::fs::read_dir(repo.join("objects/pack"))
        .expect("pack dir")
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "pack"))
        .count()
}

#[test]
fn re_consolidating_an_unchanged_repo_is_a_stable_no_op() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    build_history(&store, 8, 4);

    let first = store
        .consolidate(ConsolidateOptions::default())
        .expect("first consolidate");
    let objects_before = all_object_oids(&repo);
    let second = store
        .consolidate(ConsolidateOptions::default())
        .expect("second consolidate");

    // Consolidation is deterministic: an unchanged reachable set yields the
    // identical pack, so nothing churns and the object set is stable.
    assert_eq!(first.objects, second.objects);
    assert_eq!(objects_before, all_object_oids(&repo));
    assert_eq!(pack_count(&repo), 1, "no pack pile-up");
    git(&repo, &["fsck", "--strict"]);
}

#[test]
fn a_tampered_pack_stem_cannot_reach_outside_objects_pack() {
    // acetone-c2a finding 3: the sidecar pack list is plain text in `.git`, so
    // its lines are untrusted input. A tampered traversal stem (`../escape`)
    // must never be joined into a filesystem path: without sanitisation, the
    // supersede pass would read `objects/pack/../escape.idx`, find it absent,
    // take the "already gone" branch and delete `objects/pack/../escape.pack`
    // — a file OUTSIDE the pack directory. Sanitised, the stem is ignored
    // (ignoring is the safe direction: a skipped stem can only mean a pack is
    // NOT deleted) and dropped from the sidecar on the next rewrite.
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    build_history(&store, 8, 2);
    store
        .consolidate(ConsolidateOptions::default())
        .expect("first consolidate");

    // Plant a decoy victim outside objects/pack, and the traversal stem that
    // targets it. Deliberately no `objects/escape.idx`, to steer the
    // unsanitised code down its deleting branch.
    let decoy = repo.join("objects").join("escape.pack");
    std::fs::write(&decoy, b"decoy: must survive").expect("write decoy");
    let sidecar = repo.join("acetone-consolidation-packs");
    let mut list = std::fs::read_to_string(&sidecar).expect("sidecar exists");
    list.push_str("\n../escape\n");
    std::fs::write(&sidecar, &list).expect("tamper sidecar");

    // The supersede pass runs on every consolidation; it must not touch the
    // decoy.
    store
        .consolidate(ConsolidateOptions::default())
        .expect("second consolidate");
    assert!(
        decoy.exists(),
        "a tampered '../escape' stem deleted a file outside objects/pack"
    );
    // The bogus line is gone from the rewritten sidecar (self-healing), while
    // the live pack is still tracked.
    let healed = std::fs::read_to_string(&sidecar).expect("sidecar");
    assert!(
        !healed.contains("escape"),
        "the tampered stem should be dropped on rewrite, got: {healed:?}"
    );
    assert_eq!(
        pack_count(&repo),
        1,
        "the real pack is still tracked/present"
    );
    git(&repo, &["fsck", "--strict"]);
}

#[test]
fn a_later_consolidation_supersedes_the_earlier_pack() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let mut all = build_history(&store, 8, 4);

    store
        .consolidate(ConsolidateOptions::default())
        .expect("first consolidate");
    assert_eq!(pack_count(&repo), 1);

    // Grow the repository, then consolidate again: the new pack covers the
    // old one's objects, so the earlier pack must be superseded rather than
    // left to pile up.
    let mut ref_current = store
        .read_ref("refs/heads/main")
        .expect("ref")
        .expect("present");
    let mut prev_data = make_chunk(0, 3);
    let mut prev_hash = store.put(&prev_data).expect("seed");
    all.push((prev_hash, prev_data.clone()));
    for v in 4..7 {
        prev_data = make_chunk(0, v);
        let hash = store.put(&prev_data).expect("put");
        store.record_base_hints(&[(hash, prev_hash)]).expect("hint");
        let mut new = NewCommit::new(b"grow\n", "s\n", "grow");
        let parents = [ref_current];
        new.parents = &parents;
        let anchors = [hash];
        new.anchors = &anchors;
        let commit = store.create_commit(&new).expect("commit");
        store
            .write_ref("refs/heads/main", Some(&ref_current), &commit)
            .expect("ref");
        ref_current = commit;
        all.push((hash, prev_data.clone()));
        prev_hash = hash;
    }

    let stats = store
        .consolidate(ConsolidateOptions::default())
        .expect("second consolidate");
    assert!(
        stats.pruned_packs >= 1,
        "the earlier pack must be superseded"
    );
    assert_eq!(pack_count(&repo), 1, "only the newest pack should remain");

    // Everything still reads back through a freshly opened store.
    let store = GitStore::open(&repo).expect("reopen");
    for (hash, data) in &all {
        assert_eq!(store.get(hash).unwrap().unwrap().as_ref(), data.as_slice());
    }
    git(&repo, &["fsck", "--strict"]);
}

/// Superseding a pack removes its `.idx` before its `.pack`, so a reader
/// never sees an index whose pack is gone (acetone-d5is.2). A crash between
/// the two removals leaves an orphan `.pack` with no index, still tracked in
/// the sidecar (rewritten only after the removals); the next consolidation
/// must retire it.
#[test]
fn an_orphan_pack_left_by_an_interrupted_supersede_is_retired_next_run() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    build_history(&store, 8, 2);
    // A branch with a submodule names a commit this repository never has. That
    // is not a missing object, and must not keep the orphan.
    let gitlink = format!("160000,{},sub", "12".repeat(20));
    git(&repo, &["update-index", "--add", "--cacheinfo", &gitlink]);
    let tree = git(&repo, &["write-tree"]);
    let commit = git(&repo, &["commit-tree", tree.trim(), "-m", "submodule"]);
    git(&repo, &["update-ref", "refs/heads/code", commit.trim()]);
    store
        .consolidate(ConsolidateOptions::default())
        .expect("first consolidate");
    let live = pack_files(&repo);
    assert_eq!(live.len(), 1);

    // The state the interrupted supersede leaves: a tracked stem whose `.idx`
    // is gone but whose `.pack` remains.
    let orphan_stem = format!("pack-{}", "ab".repeat(20));
    let orphan = repo
        .join("objects")
        .join("pack")
        .join(format!("{orphan_stem}.pack"));
    std::fs::copy(&live[0], &orphan).expect("plant orphan pack");
    let sidecar = repo.join("acetone-consolidation-packs");
    let mut list = std::fs::read_to_string(&sidecar).expect("sidecar exists");
    list.push('\n');
    list.push_str(&orphan_stem);
    std::fs::write(&sidecar, &list).expect("track the orphan");

    store
        .consolidate(ConsolidateOptions::default())
        .expect("second consolidate");
    assert!(!orphan.exists(), "the orphan .pack must be retired");
    let healed = std::fs::read_to_string(&sidecar).expect("sidecar");
    assert!(!healed.contains(&orphan_stem), "{healed:?}");
    assert_eq!(pack_count(&repo), 1, "the live pack stays");
    git(&repo, &["fsck", "--strict"]);
}

/// An installed pack is trusted for its bytes, not its name. Damage in a part
/// no read touches (the pack's trailer, the index's checksums) goes unseen
/// while the objects are walked, and `gc` is about to delete the loose copies,
/// so it must replace the damaged file first.
#[test]
fn a_damaged_installed_pack_is_replaced_before_loose_copies_go() {
    for extension in ["pack", "idx"] {
        let (dir, store) = new_store();
        let repo = repo_path(&dir);
        let all = build_history(&store, 8, 4);
        let mut keep_loose = ConsolidateOptions::default();
        keep_loose.prune_loose = false;
        store.consolidate(keep_loose).expect("first consolidate");

        let pack = pack_files(&repo).pop().expect("one pack");
        let damaged = pack.with_extension(extension);
        let good = std::fs::read(&damaged).expect("read");
        let mut bad = good.clone();
        *bad.last_mut().expect("not empty") ^= 0xff;
        std::fs::write(&damaged, &bad).expect("damage");

        let store = GitStore::open(&repo).expect("reopen");
        let stats = store
            .consolidate(ConsolidateOptions::default())
            .expect("second consolidate");
        assert!(stats.pruned_loose > 0, "the loose copies are deleted");
        assert_eq!(
            std::fs::read(&damaged).expect("read"),
            good,
            "{extension} was not replaced"
        );
        git(&repo, &["fsck", "--strict"]);
        let store = GitStore::open(&repo).expect("reopen");
        for (hash, data) in &all {
            let got = store.get(hash).expect("get").expect("present");
            assert_eq!(got.as_ref(), data.as_slice(), "chunk {hash} preserved");
        }
    }
}

/// A verifying handle compares contents with the address in either hash
/// format; an ordinary one does not.
#[test]
fn a_verifying_handle_rejects_contents_that_do_not_hash_to_the_address() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo.git");
        let mut options = GitStoreOptions::default();
        options.object_format = format;
        let store = GitStore::create_with(&repo, options).expect("create");
        let (one, two) = (
            store.put(b"one").expect("put"),
            store.put(b"two").expect("put"),
        );
        let loose = |hash: &Hash| {
            let hex = hash.to_hex();
            repo.join("objects").join(&hex[..2]).join(&hex[2..])
        };
        let bytes = std::fs::read(loose(&one)).expect("read");
        std::fs::remove_file(loose(&two)).expect("remove");
        std::fs::write(loose(&two), bytes).expect("write");

        let verifying = store.verifying_reads();
        assert!(verifying.get(&one).expect("intact").is_some());
        match verifying.get(&two) {
            Err(StoreError::HashMismatch { expected, actual }) => {
                assert_eq!((expected, actual), (two, one));
            }
            other => panic!("expected a hash mismatch, got {other:?}"),
        }
        assert_eq!(&store.get(&two).expect("get").expect("present")[..], b"one");
    }
}

/// Point `name` at a new parentless commit anchoring one new chunk.
fn start_afresh(store: &GitStore, name: &str, chunk: usize) -> Hash {
    let hash = store.put(&make_chunk(chunk, 0)).expect("put");
    let mut new = NewCommit::new(b"afresh\n", "s\n", "afresh");
    let anchors = [hash];
    new.anchors = &anchors;
    let commit = store.create_commit(&new).expect("commit");
    store.overwrite_ref(name, &commit).expect("ref");
    hash
}

/// Retiring a pack never deletes the last copy of an object. Those the graph
/// no longer reaches come out loose.
#[test]
fn unreachable_objects_in_a_retired_pack_are_written_out_loose() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let all = build_history(&store, 8, 4);
    store
        .consolidate(ConsolidateOptions::default())
        .expect("first consolidate");
    let before = all_object_oids(&repo);
    assert_eq!(loose_object_count(&repo), 0);

    start_afresh(&store, "refs/heads/main", 50);
    let stats = store
        .consolidate(ConsolidateOptions::default())
        .expect("second consolidate");
    assert_eq!((stats.pruned_packs, stats.kept_packs), (1, 0));
    assert_eq!(pack_count(&repo), 1);
    assert_eq!(stats.unpacked, before.len());
    assert_eq!(loose_object_count(&repo), before.len());
    assert!(before.is_subset(&all_object_oids(&repo)));

    let store = GitStore::open(&repo).expect("reopen");
    for (hash, data) in &all {
        let got = store.get(hash).expect("get").expect("present");
        assert_eq!(got.as_ref(), data.as_slice());
    }
    git(&repo, &["fsck", "--strict"]);
}

/// Two graphs share the list of packs. Consolidating one must not break up the
/// other's pack, however often each runs, and neither piles packs up.
#[test]
fn a_pack_another_graph_needs_is_kept() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let names = ["refs/heads/a", "refs/heads/b"];
    for round in 0..3 {
        for (i, name) in names.into_iter().enumerate() {
            let hash = start_afresh(&store, name, 10 * round + i);
            let stats = store
                .consolidate_scoped(ConsolidateOptions::default(), &|r| r == name)
                .expect("consolidate");
            // The other graph's pack stays from its first run on; this one's
            // own earlier pack goes.
            let others = usize::from(round > 0 || i > 0);
            assert_eq!(stats.kept_packs, others, "round {round}, {name}");
            assert_eq!(stats.pruned_packs, usize::from(round > 0));
            assert_eq!(pack_count(&repo), 1 + others);
            assert!(store.get(&hash).expect("get").is_some());
        }
    }
    git(&repo, &["fsck", "--strict"]);
}

/// A pack holding an unreachable object that cannot be read back is kept: the
/// damaged bytes may still be of use, and nothing else has them.
#[test]
fn a_pack_with_a_damaged_unreachable_object_is_kept() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    build_history(&store, 8, 1);
    store
        .consolidate(ConsolidateOptions::default())
        .expect("first consolidate");
    let pack = pack_files(&repo).pop().expect("one pack");
    let mut bytes = std::fs::read(&pack).expect("read");
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    std::fs::remove_file(&pack).expect("remove");
    std::fs::write(&pack, &bytes).expect("damage");

    let store = GitStore::open(&repo).expect("reopen");
    start_afresh(&store, "refs/heads/main", 50);
    for _ in 0..2 {
        let stats = store
            .consolidate(ConsolidateOptions::default())
            .expect("consolidate");
        assert_eq!((stats.pruned_packs, stats.kept_packs), (0, 1));
        assert!(pack.exists());
        // The pack has the sound objects still, so none is copied out.
        assert_eq!(stats.unpacked, 0);
        assert_eq!(loose_object_count(&repo), 0);
    }
}

/// An index that does not match its checksum cannot say what its pack holds,
/// so the pack stays. One whose object count reads zero used to look empty, and
/// its pack was deleted with everything in it.
#[test]
fn a_pack_with_a_damaged_index_is_kept() {
    let zero_count: fn(&mut Vec<u8>) = |idx| idx[8 + 1020..8 + 1024].fill(0);
    let cut_short: fn(&mut Vec<u8>) = |idx| idx.truncate(100);
    let empty: fn(&mut Vec<u8>) = Vec::clear;
    for damage in [zero_count, cut_short, empty] {
        let (dir, store) = new_store();
        let repo = repo_path(&dir);
        build_history(&store, 8, 1);
        store
            .consolidate(ConsolidateOptions::default())
            .expect("first consolidate");
        let pack = pack_files(&repo).pop().expect("one pack");
        let idx = pack.with_extension("idx");
        let mut bytes = std::fs::read(&idx).expect("read");
        damage(&mut bytes);
        std::fs::remove_file(&idx).expect("remove");
        std::fs::write(&idx, &bytes).expect("damage");

        let store = GitStore::open(&repo).expect("reopen");
        start_afresh(&store, "refs/heads/main", 50);
        let stats = store
            .consolidate(ConsolidateOptions::default())
            .expect("consolidate");
        assert_eq!((stats.pruned_packs, stats.kept_packs), (0, 1));
        assert!(pack.exists());
    }
}

/// An object in several earlier packs is written out, and counted, once.
#[test]
fn an_object_in_several_retired_packs_is_unpacked_once() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let mut keep_packs = ConsolidateOptions::default();
    keep_packs.prune_superseded_packs = false;
    build_history(&store, 8, 2);
    for (i, name) in ["refs/heads/a", "refs/heads/b", "refs/heads/c"]
        .into_iter()
        .enumerate()
    {
        start_afresh(&store, name, 20 + i);
        store
            .consolidate(keep_packs.clone())
            .expect("consolidate, keeping packs");
    }
    assert_eq!(pack_count(&repo), 3);

    for name in ["main", "a", "b", "c"] {
        start_afresh(&store, &format!("refs/heads/{name}"), 50);
    }
    let stats = store
        .consolidate(ConsolidateOptions::default())
        .expect("consolidate");
    assert_eq!((stats.pruned_packs, stats.kept_packs), (3, 0));
    assert_eq!(stats.unpacked, loose_object_count(&repo));
}

/// A pack whose index is lost looks like one half removed by an interrupted
/// run. If reachable objects are missing, it may be the only copy of them.
#[test]
fn a_pack_without_an_index_is_kept_while_reachable_objects_are_missing() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let all = build_history(&store, 8, 1);
    store
        .consolidate(ConsolidateOptions::default())
        .expect("first consolidate");
    let pack = pack_files(&repo).pop().expect("one pack");
    std::fs::remove_file(pack.with_extension("idx")).expect("remove index");

    let store = GitStore::open(&repo).expect("reopen");
    let stats = store
        .consolidate(ConsolidateOptions::default())
        .expect("consolidate");
    assert_eq!((stats.pruned_packs, stats.kept_packs), (0, 1));

    // git can rebuild the index, and everything is back.
    git(&repo, &["index-pack", pack.to_str().expect("utf-8")]);
    let store = GitStore::open(&repo).expect("reopen");
    for (hash, data) in &all {
        let got = store.get(hash).expect("get").expect("present");
        assert_eq!(got.as_ref(), data.as_slice());
    }
}

/// An unreachable object whose contents do not match its address is as good as
/// unreadable: writing it out would lose the evidence, so its pack stays.
#[test]
fn a_pack_holding_an_object_under_the_wrong_address_is_kept() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    build_history(&store, 8, 1);
    store
        .consolidate(ConsolidateOptions::default())
        .expect("first consolidate");
    let pack = pack_files(&repo).pop().expect("one pack");
    let idx = pack.with_extension("idx");
    let mut bytes = std::fs::read(&idx).expect("read");
    // The first address follows the 8-byte header and the 1,024-byte fan-out
    // table. Change its last byte, which leaves the table sorted.
    // The index's own checksum is made to match, so only hashing the object
    // can tell.
    bytes[8 + 1024 + 19] ^= 0x01;
    let body = bytes.len() - 20;
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
    hasher.update(&bytes[..body]);
    let sum = hasher.try_finalize().expect("hash");
    bytes[body..].copy_from_slice(sum.as_slice());
    std::fs::remove_file(&idx).expect("remove");
    std::fs::write(&idx, &bytes).expect("damage");

    let store = GitStore::open(&repo).expect("reopen");
    start_afresh(&store, "refs/heads/main", 50);
    let stats = store
        .consolidate(ConsolidateOptions::default())
        .expect("consolidate");
    assert_eq!((stats.pruned_packs, stats.kept_packs), (0, 1));
    assert!(pack.exists());
}

/// A run that fails while it unpacks (a full disk, say) leaves nothing behind
/// that a later run cannot retire: its own new pack is tracked already.
#[test]
fn a_run_that_fails_while_unpacking_leaves_its_new_pack_tracked() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    build_history(&store, 8, 1);
    store
        .consolidate(ConsolidateOptions::default())
        .expect("first consolidate");
    let old = all_object_oids(&repo);
    start_afresh(&store, "refs/heads/main", 50);

    // Files where the loose objects' directories should be.
    let new = all_object_oids(&repo);
    let mut blocked = Vec::new();
    for oid in &old {
        let shard = store.git_dir().join("objects").join(&oid[..2]);
        if !new.difference(&old).any(|o| o[..2] == oid[..2]) && !shard.is_file() {
            let _ = std::fs::remove_dir(&shard);
            std::fs::write(&shard, b"").expect("block");
            blocked.push(shard);
        }
    }
    assert!(!blocked.is_empty());
    store
        .consolidate(ConsolidateOptions::default())
        .expect_err("cannot unpack");
    assert_eq!(pack_count(&repo), 2, "the old pack must stay");
    for shard in blocked {
        std::fs::remove_file(shard).expect("unblock");
    }

    start_afresh(&store, "refs/heads/main", 51);
    let stats = store
        .consolidate(ConsolidateOptions::default())
        .expect("consolidate");
    assert_eq!((stats.pruned_packs, stats.kept_packs), (2, 0));
    assert_eq!(pack_count(&repo), 1);
    assert!(old.is_subset(&all_object_oids(&repo)));
}

/// The hints file keeps what later runs can use: one line for each chunk in the
/// pack that has a predecessor there.
#[test]
fn the_hints_file_is_cut_down_and_the_next_pack_is_the_same() {
    let (dir, store) = new_store();
    build_history(&store, 8, 5);
    let hints = repo_path(&dir).join("acetone-pack-bases");
    let recorded = std::fs::read(&hints).expect("hints");
    // The same lines many times over, one about chunks that do not exist, one
    // that is not text, and one cut short.
    let mut long = recorded.repeat(20);
    long.extend_from_slice(format!("{} {}\n", "1".repeat(40), "2".repeat(40)).as_bytes());
    long.extend_from_slice(b"\xff\xfe not text\n1234");
    std::fs::write(&hints, &long).expect("write");

    let first = store
        .consolidate(ConsolidateOptions::default())
        .expect("gc");
    assert!(first.deltas > 0);
    let lines = |bytes: &[u8]| -> BTreeSet<String> {
        let text = String::from_utf8(bytes.to_vec()).expect("text");
        text.lines().map(str::to_owned).collect()
    };
    let kept = std::fs::read(&hints).expect("hints");
    assert_eq!(lines(&kept), lines(&recorded));
    assert_eq!(kept.len(), recorded.len(), "each line once");

    let packs = pack_files(&repo_path(&dir));
    let second = store
        .consolidate(ConsolidateOptions::default())
        .expect("gc");
    assert_eq!(second.deltas, first.deltas);
    assert_eq!(pack_files(&repo_path(&dir)), packs);
    assert_eq!(std::fs::read(&hints).expect("hints"), kept);
}

/// A run that stops half way through the pack leaves nothing behind, and the
/// next clears what a killed one could not.
#[test]
fn a_half_written_pack_does_not_stay() {
    let (dir, store) = new_store();
    let chunks = build_history(&store, 4, 2);
    let pack_dir = repo_path(&dir).join("objects/pack");
    let hex = chunks[0].0.to_hex();
    let object = repo_path(&dir)
        .join("objects")
        .join(&hex[..2])
        .join(&hex[2..]);
    let sound = std::fs::read(&object).expect("read");
    std::fs::remove_file(&object).expect("remove");
    std::fs::write(&object, &sound[..sound.len() / 2]).expect("write");
    let files = || std::fs::read_dir(&pack_dir).expect("dir").count();
    store
        .consolidate(ConsolidateOptions::default())
        .expect_err("a damaged chunk");
    assert_eq!(files(), 0);

    std::fs::write(&object, &sound).expect("write");
    let killed = pack_dir.join(format!("pack-{}.pack.tmp", "0".repeat(40)));
    std::fs::write(&killed, b"PACK half").expect("write");
    store
        .consolidate(ConsolidateOptions::default())
        .expect("gc");
    assert!(!killed.exists());
    git(&repo_path(&dir), &["fsck", "--strict"]);
}

/// The hints file serves every graph in the repository, so a run for one keeps
/// what a run for another will need.
#[test]
fn a_run_for_one_graph_keeps_the_hints_of_another() {
    let (dir, store) = new_store();
    build_history(&store, 6, 4);
    start_afresh(&store, "refs/heads/other", 90);
    let hints = repo_path(&dir).join("acetone-pack-bases");
    let recorded = std::fs::read(&hints).expect("hints").len();
    store
        .consolidate_scoped(ConsolidateOptions::default(), &|name| {
            name == "refs/heads/other"
        })
        .expect("gc");
    assert_eq!(std::fs::read(&hints).expect("hints").len(), recorded);
    let main = store
        .consolidate_scoped(ConsolidateOptions::default(), &|name| {
            name == "refs/heads/main"
        })
        .expect("gc");
    assert_eq!(main.deltas, 18);
}

/// Another graph's commit, or one of its trees, damaged so that it reads as a
/// blob, stops the run. Taken for a file, it would hide what it leads to, which
/// the run would then delete.
#[test]
fn a_commit_or_tree_that_reads_as_a_blob_stops_the_run() {
    /// How the damaged object comes to be named.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Named {
        ByRef,
        ByTag,
        AsParent,
        /// By a ref, after a tree has listed it as a file.
        AsFileToo,
        /// It is the commit's root tree.
        ByCommit,
        /// It is a directory in that tree.
        AsDirectory,
    }
    use Named::*;
    for (packed, named) in [
        (true, ByRef),
        (false, ByRef),
        (false, ByTag),
        (false, AsParent),
        (false, AsFileToo),
        (false, ByCommit),
        (false, AsDirectory),
    ] {
        let case = format!("packed: {packed}, {named:?}");
        let (dir, store) = new_store();
        let repo = repo_path(&dir);
        let chunks = build_history(&store, 2, 2);
        let other = start_afresh(&store, "refs/heads/other", 90);
        let commit = store
            .read_ref("refs/heads/other")
            .expect("ref")
            .expect("commit");
        let hex = match named {
            ByCommit => git(&repo, &["rev-parse", "other^{tree}"]),
            AsDirectory => git(&repo, &["rev-parse", "other:.acetone"]),
            _ => commit.to_hex(),
        };
        let hex = hex.trim().to_owned();
        let loose = |hex: &str| repo.join("objects").join(&hex[..2]).join(&hex[2..]);
        let sound = std::fs::read(loose(&hex)).expect("read");

        // The commit has to be sound while git makes something that names it.
        match named {
            ByRef | AsFileToo | ByCommit | AsDirectory => {}
            ByTag => {
                git(&repo, &["tag", "-a", "-m", "t", "t", &hex]);
                git(&repo, &["update-ref", "-d", "refs/heads/other"]);
            }
            AsParent => {
                let tree = git(&repo, &["mktree"]);
                let args = ["commit-tree", "-p", &hex, "-m", "child", tree.trim()];
                let child = git(&repo, &args);
                git(&repo, &["update-ref", "refs/heads/other", child.trim()]);
            }
        }
        std::fs::remove_file(loose(&hex)).expect("remove");
        if packed {
            std::fs::write(loose(&hex), &sound).expect("write");
            let list = dir.path().join("list");
            std::fs::write(&list, format!("{hex}\n")).expect("write");
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["pack-objects", "-q", "objects/pack/pack"])
                .stdin(std::fs::File::open(&list).expect("open"))
                .output()
                .expect("run git");
            assert!(out.status.success(), "{case}: {out:?}");
            std::fs::remove_file(loose(&hex)).expect("remove");
            let packs = pack_files(&repo);
            let pack = packs
                .iter()
                .find(|path| path.extension().is_some_and(|e| e == "pack"))
                .expect("a pack");
            let mut bytes = std::fs::read(pack).expect("read");
            assert_eq!(bytes[12] >> 4 & 7, 1, "{case}: a commit");
            bytes[12] ^= 0x20;
            std::fs::remove_file(pack).expect("remove");
            std::fs::write(pack, &bytes).expect("write");
        } else {
            let blob = std::fs::read(loose(&chunks[0].0.to_hex())).expect("read");
            std::fs::write(loose(&hex), blob).expect("write");
        }
        if named == AsFileToo {
            // Refs are walked last to first, so this tree comes before `other`.
            let list = dir.path().join("list");
            std::fs::write(&list, format!("100644 blob {hex}\tfile\n")).expect("write");
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .arg("mktree")
                .stdin(std::fs::File::open(&list).expect("open"))
                .output()
                .expect("run git");
            assert!(out.status.success(), "{case}: {out:?}");
            let tree = String::from_utf8(out.stdout).expect("text");
            let last = git(&repo, &["commit-tree", "-m", "last", tree.trim()]);
            git(&repo, &["update-ref", "refs/heads/z", last.trim()]);
        }

        let store = GitStore::open(&repo).expect("reopen");
        let mut options = ConsolidateOptions::default();
        options.expire_unreachable = Some(std::time::Duration::ZERO);
        let result = store.consolidate_scoped(options, &|name| name == "refs/heads/main");
        assert!(
            matches!(result, Err(StoreError::HashMismatch { .. })),
            "{case}: {result:?}"
        );
        assert!(store.get(&other).expect("get").is_some(), "{case}");
    }
}

/// A ref can name a blob, as those that list a repository's graphs do.
#[test]
fn a_ref_to_a_blob_is_no_obstacle() {
    let (_dir, store) = new_store();
    build_history(&store, 2, 2);
    let ours = store.put(b"named by the graph").expect("put");
    let theirs = store.put(b"named by another").expect("put");
    store
        .overwrite_ref("refs/acetone/graphs/a", &ours)
        .expect("ref");
    store
        .overwrite_ref("refs/acetone/graphs/b", &theirs)
        .expect("ref");
    let mut options = ConsolidateOptions::default();
    options.expire_unreachable = Some(std::time::Duration::ZERO);
    store
        .consolidate_scoped(options, &|name| name != "refs/acetone/graphs/b")
        .expect("gc");
    for blob in [ours, theirs] {
        assert!(store.get(&blob).expect("get").is_some());
    }
}

/// An object between gix's allocation limit for an untrusted repository
/// (16 MiB) and the store's cap, and a smaller one whose delta needs more than
/// that limit to resolve (acetone-yljb.17).
#[test]
fn what_the_store_accepts_it_reads_back_however_large() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let noise = |size: usize| -> Vec<u8> {
        let mut rng = Rng(size as u64);
        std::iter::repeat_with(|| rng.next().to_le_bytes())
            .take(size / 8)
            .flatten()
            .collect()
    };
    let old = noise(9 << 20);
    let mut new = old.clone();
    new[4 << 20] ^= 0xff;
    let stored: Vec<(Hash, Vec<u8>)> = [noise(17 << 20), old, new]
        .into_iter()
        .map(|data| (store.put(&data).expect("put"), data))
        .collect();
    store
        .record_base_hints(&[(stored[2].0, stored[1].0)])
        .expect("record hints");
    let anchors: Vec<Hash> = stored.iter().map(|(hash, _)| *hash).collect();
    let mut commit = NewCommit::new(b"large\n", "history\n", "large");
    commit.anchors = &anchors;
    let commit = store.create_commit(&commit).expect("commit");
    store
        .write_ref("refs/heads/main", None, &commit)
        .expect("write ref");

    // Which of the three did not read back, and why.
    let unread = || -> Vec<(usize, String)> {
        let store = GitStore::open(&repo).expect("open");
        let read = stored.iter().map(|(hash, data)| match store.get(hash) {
            Ok(Some(read)) if read[..] == data[..] => None,
            Ok(_) => Some("missing or different".to_owned()),
            Err(e) => Some(e.to_string()),
        });
        read.enumerate()
            .filter_map(|(at, why)| Some((at, why?)))
            .collect()
    };
    let loose = unread();
    let stats = store
        .consolidate(ConsolidateOptions::default())
        .expect("consolidate");
    assert_eq!(stats.deltas, 1, "{stats:?}");
    assert_eq!((loose, unread()), (Vec::new(), Vec::new()));
}

/// Versions of one value, each mostly rewritten, so that a full chain of deltas
/// needs more than the store may allocate to read its end (acetone-yljb.17).
#[test]
fn a_chain_too_costly_to_read_is_never_packed() {
    let (dir, _) = new_store();
    let mut options = GitStoreOptions::default();
    // 8 times this is less than 16 MiB, which is always allowed.
    options.max_chunk_size = 1 << 20;
    let open = || GitStore::open_with(&repo_path(&dir), options.clone()).expect("open");
    let store = open();
    let mut rng = Rng(17);
    let mut data = vec![0u8; 1 << 20];
    let mut versions: Vec<(Hash, Vec<u8>)> = Vec::new();
    for at in 0..18 {
        // All but the first or the last eighth, in turn.
        let kept = data.len() / 8;
        let range = if at % 2 == 0 {
            kept..1 << 20
        } else {
            0..7 * kept
        };
        for bytes in data[range].chunks_mut(8) {
            bytes.copy_from_slice(&rng.next().to_le_bytes());
        }
        let hash = store.put(&data).expect("put");
        if let Some((before, _)) = versions.last() {
            store.record_base_hints(&[(hash, *before)]).expect("hints");
        }
        versions.push((hash, data.clone()));
    }
    let anchors: Vec<Hash> = versions.iter().map(|(hash, _)| *hash).collect();
    let mut commit = NewCommit::new(b"large\n", "history\n", "large");
    commit.anchors = &anchors;
    let commit = store.create_commit(&commit).expect("commit");
    store
        .write_ref("refs/heads/main", None, &commit)
        .expect("write ref");
    let stats = store
        .consolidate(ConsolidateOptions::default())
        .expect("consolidate");
    let store = open();
    for (at, (hash, data)) in versions.iter().enumerate() {
        let read = store
            .get(hash)
            .unwrap_or_else(|e| panic!("version {at}: {e}"));
        assert!(read.as_deref() == Some(&data[..]), "version {at}");
    }
    // Two chains, where every version but the first could have been a delta.
    assert_eq!(stats.deltas, 16, "{stats:?}");
}

/// Bodies of chunks whose hashes start with `first`, so that one shard of the
/// anchor tree lists them all.
fn chunks_in_one_shard(store: &GitStore, first: &str, count: usize) -> Vec<Vec<u8>> {
    let hasher = store.chunk_hasher();
    (0u32..)
        .map(|i| i.to_le_bytes().to_vec())
        .filter(|body| hasher.put(body).expect("hash").to_hex().starts_with(first))
        .take(count)
        .collect()
}

/// A commit that anchors `chunks`.
fn commit_of(store: &GitStore, chunks: &[Hash], parents: &[Hash], name: &str) -> Hash {
    let mut commit = NewCommit::new(name.as_bytes(), "anchors\n", name);
    (commit.anchors, commit.parents) = (chunks, parents);
    store.create_commit(&commit).expect("commit")
}

/// The object that git says `oid` is stored as a delta against, if any.
fn delta_base(repo: &std::path::Path, oid: &str) -> Option<String> {
    let base = repo.join("deltabase-query");
    std::fs::write(&base, format!("{oid}\n")).expect("query");
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "--batch-check=%(deltabase)"])
        .stdin(std::fs::File::open(&base).expect("query"))
        .output()
        .expect("git");
    std::fs::remove_file(&base).expect("remove");
    let base = String::from_utf8_lossy(&output.stdout);
    let base = base.trim();
    assert!(output.status.success() && !base.is_empty(), "{output:?}");
    (!base.bytes().all(|b| b == b'0')).then(|| base.to_owned())
}

/// Forty versions of a graph, each with one chunk replaced. Every anchor tree
/// and shard must be a delta against the one it replaced, but for one in 32.
#[test]
fn an_anchor_tree_is_a_delta_against_the_one_it_replaced() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = repo_path(&dir);
        let mut options = GitStoreOptions::default();
        options.object_format = format;
        let store = GitStore::create_with(&repo, options).expect("create");
        let put = |body: &Vec<u8>| store.put(body).expect("put");
        let moving: Vec<Hash> = chunks_in_one_shard(&store, "ab", 60)
            .iter()
            .map(put)
            .collect();
        let still: Vec<Hash> = (0..200).map(|i| put(&vec![i; 100])).collect();
        let mut commits: Vec<Hash> = Vec::new();
        for version in 0..40 {
            let chunks = [&still[..], &moving[version..version + 20]].concat();
            let parent = commits.last().copied();
            commits.push(commit_of(&store, &chunks, parent.as_slice(), "version"));
        }
        store
            .write_ref("refs/heads/main", None, &commits[39])
            .expect("ref");
        let before = all_object_oids(&repo);
        store
            .consolidate(ConsolidateOptions::default())
            .expect("consolidate");

        for place in [".acetone/chunks", ".acetone/chunks/ab"] {
            let trees: Vec<String> = commits
                .iter()
                .map(|commit| git(&repo, &["rev-parse", &format!("{commit}:{place}")]))
                .map(|oid| oid.trim().to_owned())
                .collect();
            for (at, tree) in trees.iter().enumerate() {
                let expected = (at % 32 != 0).then(|| trees[at - 1].clone());
                assert_eq!(delta_base(&repo, tree), expected, "version {at} of {place}");
            }
        }
        assert_eq!(all_object_oids(&repo), before);
        git(&repo, &["fsck", "--strict"]);
    }
}

/// Two branches and their merge: only the first version of a shard is whole.
#[test]
fn anchor_trees_of_branches_are_deltas_too() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let chunks: Vec<Hash> = chunks_in_one_shard(&store, "ab", 40)
        .iter()
        .map(|body| store.put(body).expect("put"))
        .collect();
    let version = |from: usize, parents: &[Hash]| {
        commit_of(&store, &chunks[from..from + 20], parents, "version")
    };
    let root = version(0, &[]);
    let ours = version(2, &[version(1, &[root])]);
    let theirs = version(5, &[version(4, &[root])]);
    let merged = version(7, &[ours, theirs]);
    store
        .write_ref("refs/heads/main", None, &merged)
        .expect("ref");
    let stats = store
        .consolidate(ConsolidateOptions::default())
        .expect("consolidate");
    assert_eq!(stats.deltas, 5, "{stats:?}");
    git(&repo, &["fsck", "--strict"]);
}

/// A delta is read back as an object of its base's kind. In a damaged or
/// crafted repository what stands for a shard may be a commit, and no tree may
/// come back as one, nor it as a tree.
#[test]
fn a_commit_in_the_place_of_a_shard_is_no_delta_base() {
    use std::io::Write as _;

    let write = |repo: &std::path::Path, kind: &str, data: &[u8]| -> String {
        let mut child = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["hash-object", "-t", kind, "-w", "--stdin", "--literally"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("git");
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(data).expect("write");
        drop(stdin);
        let output = child.wait_with_output().expect("git");
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .expect("text")
            .trim()
            .to_owned()
    };
    let entry = |mode: &str, name: &str, oid: &str| -> Vec<u8> {
        let oid = Hash::from_hex(oid).expect("hash");
        let mut entry = format!("{mode} {name}\0").into_bytes();
        entry.extend(oid.as_bytes());
        entry
    };
    let kinds = |repo: &std::path::Path| {
        git(
            repo,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname) %(objecttype)",
            ],
        )
    };
    for commit_first in [true, false] {
        let (dir, store) = new_store();
        let repo = repo_path(&dir);
        let chunks: Vec<Hash> = chunks_in_one_shard(&store, "ab", 20)
            .iter()
            .map(|body| store.put(body).expect("put"))
            .collect();
        let good = commit_of(&store, &chunks, &[], "good");
        let shard = git(&repo, &["rev-parse", &format!("{good}:.acetone/chunks/ab")]);
        let listing = store
            .commit_anchors(&good, &mut Default::default())
            .expect("anchors")
            .expect("some");
        let mut body: Vec<u8> = Vec::new();
        for hash in listing.iter() {
            body.extend(entry("100644", &hash.to_hex()[2..], &hash.to_hex()));
        }
        assert_eq!(
            write(&repo, "tree", &body),
            shard.trim(),
            "the shard's bytes"
        );

        // A commit whose message is the shard, so that either would make a
        // small delta against the other, standing where the shard would.
        let empty = write(&repo, "tree", b"");
        let who = "A <a@example.com> 1700000000 +0000";
        let commit = |tree: &str, message: &[u8]| {
            let mut data = format!("tree {tree}\nauthor {who}\ncommitter {who}\n\n").into_bytes();
            data.extend(message);
            write(&repo, "commit", &data)
        };
        let odd = commit(&empty, &body);
        let mut above = odd;
        for name in ["ab", "chunks", ".acetone"] {
            above = write(&repo, "tree", &entry("40000", name, &above));
        }
        let bad = Hash::from_hex(&commit(&above, b"bad\n")).expect("hash");
        let (first, second) = if commit_first {
            (bad, good)
        } else {
            (good, bad)
        };
        let tip = commit_of(&store, &[], &[second, first], "tip");
        store.write_ref("refs/heads/main", None, &tip).expect("ref");

        let before = kinds(&repo);
        store
            .consolidate(ConsolidateOptions::default())
            .expect("consolidate");
        assert_eq!(kinds(&repo), before, "commit first: {commit_first}");
        assert_eq!(loose_object_count(&repo), 0);
    }
}
