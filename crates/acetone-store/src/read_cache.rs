//! A bounded memory of chunks already read and checked.

use std::collections::HashMap;

use bytes::Bytes;

use crate::hash::Hash;

/// What keeping a chunk takes beyond its bytes, roughly: a hash and a handle in
/// each of the map's slots, over half of which may be empty, and the allocations'
/// own records. It matters only where chunks are tiny, as a crafted repository
/// can make them.
const PER_CHUNK: usize = 256;

/// Recently read chunks, up to a number of bytes, [`PER_CHUNK`] included.
///
/// A chunk is counted by its length, so it must hold no more memory than that.
///
/// Two halves: a chunk is put in the new one, and when that is full the old
/// one is dropped and the new one takes its place. A chunk found in the old
/// half moves to the new, so what is in steady use stays.
#[derive(Debug)]
pub(crate) struct ReadCache {
    half: usize,
    held: usize,
    new: HashMap<Hash, Bytes>,
    old: HashMap<Hash, Bytes>,
}

impl ReadCache {
    pub(crate) fn new(bytes: usize) -> Self {
        ReadCache {
            half: bytes / 2,
            held: 0,
            new: HashMap::new(),
            old: HashMap::new(),
        }
    }

    pub(crate) fn get(&mut self, hash: &Hash) -> Option<Bytes> {
        if let Some(data) = self.new.get(hash) {
            return Some(data.clone());
        }
        let data = self.old.remove(hash)?;
        self.insert(*hash, data.clone());
        Some(data)
    }

    pub(crate) fn insert(&mut self, hash: Hash, data: Bytes) {
        let size = data.len() + PER_CHUNK;
        if size > self.half {
            return;
        }
        if self.held + size > self.half {
            self.old = std::mem::take(&mut self.new);
            self.held = 0;
        }
        self.held += size;
        if let Some(before) = self.new.insert(hash, data) {
            self.held -= before.len() + PER_CHUNK;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(n: u8) -> Hash {
        Hash::from_bytes(&[n; 20]).expect("hash")
    }

    #[test]
    fn it_keeps_what_is_used_and_stays_within_its_bound() {
        let mut cache = ReadCache::new(10 * (10 + PER_CHUNK));
        for n in 0..50 {
            cache.insert(hash(n), Bytes::from(vec![n; 10]));
            // In use throughout, so never dropped.
            assert_eq!(cache.get(&hash(0)).expect("kept")[0], 0);
            let held: usize = cache
                .new
                .values()
                .chain(cache.old.values())
                .map(|data| data.len() + PER_CHUNK)
                .sum();
            assert!(held <= 10 * (10 + PER_CHUNK), "{held}");
        }
        assert!(cache.get(&hash(49)).is_some());
        assert!(cache.get(&hash(1)).is_none());
        // More than a half can hold.
        cache.insert(hash(60), Bytes::from(vec![0; 5 * (10 + PER_CHUNK)]));
        assert!(cache.get(&hash(60)).is_none());
    }
}
