//! Shared helpers for the acetone-prolly integration tests.
//!
//! Each integration test binary compiles this module separately and uses a
//! different subset of it, so unused-by-one-binary is expected.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use acetone_prolly::{ChunkParams, Root};
use acetone_store::{Bytes, ChunkStore, Hash, StoreError};
use proptest::prelude::*;

// ---------------------------------------------------------------------------
// In-memory ChunkStore
// ---------------------------------------------------------------------------

/// An in-memory [`ChunkStore`] for tests.
///
/// Content-addressed with **git blob hashes** (SHA-1 by default), so a
/// chunk stored here has the same address it would have in a `GitStore` —
/// which is what makes cross-store determinism testable. Counts reads and
/// writes so tests can assert how much of the tree an operation touched,
/// and supports injecting corrupt bytes under an existing address to
/// simulate storage damage (something a real content-addressed store only
/// exhibits after bit rot, but which the decode paths must survive).
#[derive(Debug)]
pub struct MemStore {
    chunks: RefCell<BTreeMap<Hash, Bytes>>,
    reads: Cell<u64>,
    writes: Cell<u64>,
    max_chunk_size: u64,
}

impl Default for MemStore {
    fn default() -> Self {
        MemStore {
            chunks: RefCell::new(BTreeMap::new()),
            reads: Cell::new(0),
            writes: Cell::new(0),
            max_chunk_size: 64 * 1024 * 1024,
        }
    }
}

impl MemStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// A store with a non-default object-size cap.
    pub fn with_cap(max_chunk_size: u64) -> Self {
        MemStore {
            max_chunk_size,
            ..Self::default()
        }
    }

    /// Chunk fetches so far (cheap observability for O(touched) claims).
    pub fn reads(&self) -> u64 {
        self.reads.get()
    }

    /// Chunk stores so far, including idempotent re-puts.
    pub fn writes(&self) -> u64 {
        self.writes.get()
    }

    pub fn reset_counters(&self) {
        self.reads.set(0);
        self.writes.set(0);
    }

    /// Number of distinct chunks held.
    pub fn len(&self) -> usize {
        self.chunks.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.borrow().is_empty()
    }

    /// Every address currently stored, sorted.
    pub fn all_hashes(&self) -> Vec<Hash> {
        self.chunks.borrow().keys().copied().collect()
    }

    /// The stored bytes for `hash`, if any (test observability).
    pub fn raw(&self, hash: &Hash) -> Option<Bytes> {
        self.chunks.borrow().get(hash).cloned()
    }

    /// Replace the bytes stored under `hash` **without** re-addressing
    /// them: simulates on-disk corruption of an existing object.
    pub fn corrupt(&self, hash: &Hash, data: Vec<u8>) {
        self.chunks.borrow_mut().insert(*hash, Bytes::from(data));
    }

    /// Remove the chunk at `hash`: simulates a gc'd / untransferred chunk.
    pub fn remove(&self, hash: &Hash) {
        self.chunks.borrow_mut().remove(hash);
    }

    /// The git blob address of `data` (what `put` would return).
    pub fn address(data: &[u8]) -> Hash {
        let oid = gix::objs::compute_hash(gix::hash::Kind::Sha1, gix::objs::Kind::Blob, data)
            .expect("SHA-1 blob hashing is infallible for in-memory data");
        Hash::from_bytes(oid.as_bytes()).expect("git digest is a valid hash width")
    }
}

impl ChunkStore for MemStore {
    fn put(&self, data: &[u8]) -> Result<Hash, StoreError> {
        self.writes.set(self.writes.get() + 1);
        if data.len() as u64 > self.max_chunk_size {
            return Err(StoreError::ObjectTooLarge {
                size: data.len() as u64,
                limit: self.max_chunk_size,
            });
        }
        let hash = Self::address(data);
        self.chunks
            .borrow_mut()
            .entry(hash)
            .or_insert_with(|| Bytes::from(data.to_vec()));
        Ok(hash)
    }

    fn get(&self, hash: &Hash) -> Result<Option<Bytes>, StoreError> {
        self.reads.set(self.reads.get() + 1);
        match self.chunks.borrow().get(hash) {
            Some(data) if data.len() as u64 > self.max_chunk_size => {
                Err(StoreError::ObjectTooLarge {
                    size: data.len() as u64,
                    limit: self.max_chunk_size,
                })
            }
            found => Ok(found.cloned()),
        }
    }

    fn max_chunk_size(&self) -> u64 {
        self.max_chunk_size
    }
}

// ---------------------------------------------------------------------------
// Deterministic pseudo-randomness (splitmix64) — bulk detail derived from
// seeds so proptest only has to generate (and shrink) small values.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform-ish in `0..n` (`n > 0`).
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

/// `len` deterministic pseudo-random bytes.
pub fn fill_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = Rng::new(seed);
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        let chunk = rng.next_u64().to_be_bytes();
        let take = chunk.len().min(len - out.len());
        out.extend_from_slice(&chunk[..take]);
    }
    out
}

pub type Map = BTreeMap<Vec<u8>, Vec<u8>>;

/// `n` deterministic bulk entries (distinct keys, ~40–100-byte values)
/// that vary with `seed`. Cheap to generate and to shrink (only `n` and
/// `seed` are proptest-generated), used to push map sizes into the
/// thousands.
pub fn bulk_entries(n: usize, seed: u64) -> Map {
    let mut rng = Rng::new(seed);
    let mut m = Map::new();
    for i in 0..n {
        let key = format!("bulk/{seed:016x}/{i:06}").into_bytes();
        let vlen = 40 + rng.below(60);
        let vseed = rng.next_u64();
        m.insert(key, fill_bytes(vseed, vlen));
    }
    m
}

// ---------------------------------------------------------------------------
// Chunk-parameter profiles
// ---------------------------------------------------------------------------

/// The chunk parameters acetone writes into every new repository
/// (`acetone_graph::default_chunk_params`, which this crate cannot depend
/// on).
pub fn shipped_params() -> ChunkParams {
    ChunkParams::new(1024, 12, 65536).expect("shipped params")
}

/// The Phase 0 spike's profile, which no repository is created with: the
/// shipped minimum and mask, a quarter of the maximum. Its goldens are pinned
/// (ADR-0045), and its small maximum gives inner nodes from smaller maps.
pub fn spike_params() -> ChunkParams {
    ChunkParams::new(1024, 12, 16384).expect("spike params")
}

/// Valid parameter profiles: the shipped one, the spike's, and three
/// awkward ones. Tiny chunks give high boundary churn, exercising the
/// splice constantly, and reach three levels at a few hundred entries.
pub fn param_profiles() -> Vec<ChunkParams> {
    vec![
        shipped_params(),
        spike_params(),
        ChunkParams::new(64, 6, 512).expect("tiny chunks"),
        ChunkParams::new(900, 4, 1024).expect("min-dominated"),
        ChunkParams::new(256, 20, 2048).expect("max-dominated"),
    ]
}

/// Any one of [`param_profiles`], for properties whose maps are small.
pub fn any_params() -> impl Strategy<Value = ChunkParams> {
    prop::sample::select(param_profiles())
}

/// A profile with a bulk map size to go with it, weighted so that a useful
/// share of cases reaches three levels under every profile. The shipped and
/// spike profiles need some 15,000 entries for that, so those cases are
/// kept rare enough to stay cheap.
pub fn params_and_size() -> impl Strategy<Value = (ChunkParams, usize)> {
    let tiny = ChunkParams::new(64, 6, 512).expect("tiny chunks");
    prop_oneof![
        3 => (any_params(), 0usize..600),
        5 => (Just(tiny), 100usize..1200),
        1 => (Just(shipped_params()), 14_000usize..18_000),
        1 => (Just(spike_params()), 14_000usize..18_000),
    ]
}

// ---------------------------------------------------------------------------
// Tree shape
// ---------------------------------------------------------------------------

/// The last key of every leaf under `root`, in key order. A range that
/// starts or ends just after one of these leaves whole subtrees untouched
/// on that side, which an arbitrary cut almost never does. Reads the chunk
/// format directly (pinned by `golden.rs`), since node decoding is private.
pub fn leaf_ends(store: &MemStore, root: &Root) -> Vec<Vec<u8>> {
    fn take<'a>(bytes: &mut &'a [u8], n: usize) -> &'a [u8] {
        let (head, tail) = bytes.split_at(n);
        *bytes = tail;
        head
    }
    fn take_u32(bytes: &mut &[u8]) -> usize {
        u32::from_be_bytes(take(bytes, 4).try_into().expect("four bytes")) as usize
    }

    let mut level = vec![(Vec::new(), root.hash())];
    for _ in 1..root.height() {
        let mut next = Vec::new();
        for (_, hash) in &level {
            let raw = store.raw(hash).expect("inner node present");
            let mut bytes = raw.as_ref();
            take(&mut bytes, 1);
            for _ in 0..take_u32(&mut bytes) {
                let key_len = take_u32(&mut bytes);
                let key = take(&mut bytes, key_len).to_vec();
                let hash_len = usize::from(take(&mut bytes, 1)[0]);
                let child = Hash::from_bytes(take(&mut bytes, hash_len)).expect("child address");
                next.push((key, child));
            }
        }
        level = next;
    }
    level.into_iter().map(|(key, _)| key).collect()
}
