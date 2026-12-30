//! Tree-node serialisation: deterministic, length-framed, level-tagged.
//!
//! Format (all integers big-endian):
//!
//! ```text
//! node        := level:u8 count:u32 entry*
//! leaf entry  := klen:u32 key vlen:u32 value            (level 0)
//! inner entry := klen:u32 last_key hlen:u8 hash_bytes   (level > 0)
//! ```
//!
//! The encoding is part of the format: every root hash depends on it, and
//! any change bumps `format_version` (spec §3.4/§10).
//!
//! # Hostile input
//!
//! Chunks come from untrusted repositories. Decoding:
//!
//! - returns [`ProllyError::Corrupt`] on anything malformed — never panics;
//! - never allocates from declared counts or lengths: entries are parsed
//!   one at a time against the remaining input, and keys/values are
//!   zero-copy [`Bytes`] slices of the (already size-capped) chunk;
//! - validates structure, not just framing: the level tag must equal the
//!   level the tree said this node is at, keys must be strictly ascending
//!   (so sorted-order invariants cannot be forged), inner nodes must be
//!   non-empty, and no trailing bytes may follow the declared entries.
//!
//! A parent's claim about a child (`last_key`) is verified against the
//! child's actual content on every read ([`Located::read`]), so a
//! wrong-but-well-formed node yields `Corrupt`, not a wrong answer.

use std::ops::Range;

use acetone_store::{Bytes, ChunkStore, Hash};

use crate::Root;
use crate::error::ProllyError;
use crate::{MAX_KEY_LEN, MAX_VALUE_LEN};

/// Bytes of node header: level tag plus entry count.
pub(crate) const NODE_HEADER_LEN: usize = 5;

/// Reference to a child node: its content address plus the largest key
/// reachable beneath it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NodeRef {
    pub last_key: Bytes,
    pub hash: Hash,
}

/// A decoded node.
#[derive(Debug)]
pub(crate) enum Node {
    /// Sorted `(key, value)` entries.
    Leaf(Vec<(Bytes, Bytes)>),
    /// Sorted `(last_key, child hash)` references; never empty.
    Inner(Vec<NodeRef>),
}

impl Node {
    /// The largest key in (or beneath) this node; `None` only for the
    /// canonical empty leaf.
    pub(crate) fn last_key(&self) -> Option<&[u8]> {
        match self {
            Node::Leaf(entries) => entries.last().map(|(k, _)| k.as_ref()),
            Node::Inner(refs) => refs.last().map(|r| r.last_key.as_ref()),
        }
    }

    /// The smallest key in (or beneath) this node; `None` only for the
    /// canonical empty leaf.
    pub(crate) fn first_key(&self) -> Option<&[u8]> {
        match self {
            Node::Leaf(entries) => entries.first().map(|(k, _)| k.as_ref()),
            Node::Inner(refs) => refs.first().map(|r| r.last_key.as_ref()),
        }
    }
}

fn corrupt(reason: impl Into<String>) -> ProllyError {
    ProllyError::corrupt("tree node", reason)
}

/// Step over the next `n` bytes of the chunk at `*pos`, returning where they
/// are. Bounded by the actual input, whatever lengths the chunk declares.
#[inline]
fn advance(data: &[u8], pos: &mut usize, n: usize) -> Result<Range<usize>, ProllyError> {
    let start = *pos;
    match start.checked_add(n) {
        Some(end) if end <= data.len() => {
            *pos = end;
            Ok(start..end)
        }
        Some(_) => Err(corrupt("truncated node")),
        None => Err(corrupt("length overflow")),
    }
}

#[inline]
fn take_u8(data: &[u8], pos: &mut usize) -> Result<u8, ProllyError> {
    Ok(data[advance(data, pos, 1)?][0])
}

#[inline]
fn take_u32(data: &[u8], pos: &mut usize) -> Result<u32, ProllyError> {
    match data[*pos..].first_chunk() {
        Some(bytes) => {
            *pos += bytes.len();
            Ok(u32::from_be_bytes(*bytes))
        }
        None => Err(corrupt("truncated node")),
    }
}

/// Where one entry of a node lies in its chunk.
struct EntryAt {
    key: Range<usize>,
    /// A leaf entry's value, or the bytes of an inner entry's child hash.
    rest: Range<usize>,
}

/// Step through every entry of a node, validating the whole of it: that its
/// level tag equals `expect_level` (the level the parent, or the root
/// descriptor, says it is at), its framing, and that its keys ascend.
///
/// `each` may stop the walk only by failing, so whoever returns `Ok` has seen
/// a sound node.
#[inline]
fn walk_node(
    data: &[u8],
    expect_level: u8,
    mut each: impl FnMut(EntryAt) -> Result<(), ProllyError>,
) -> Result<(), ProllyError> {
    let mut pos = 0usize;
    let level = take_u8(data, &mut pos)?;
    if level != expect_level {
        return Err(corrupt(format!(
            "level tag {level} where the tree requires level {expect_level}"
        )));
    }
    let count = take_u32(data, &mut pos)? as usize;
    if level > 0 && count == 0 {
        return Err(corrupt("empty inner node"));
    }
    let mut before: Option<Range<usize>> = None;
    for _ in 0..count {
        let klen = take_u32(data, &mut pos)? as usize;
        let key = advance(data, &mut pos, klen)?;
        let len = match level {
            0 => take_u32(data, &mut pos)? as usize,
            _ => take_u8(data, &mut pos)? as usize,
        };
        let rest = advance(data, &mut pos, len)?;
        if before.is_some_and(|before| data[before] >= data[key.clone()]) {
            return Err(corrupt(match level {
                0 => "leaf keys not strictly ascending",
                _ => "inner keys not strictly ascending",
            }));
        }
        before = Some(key.clone());
        each(EntryAt { key, rest })?;
    }
    if pos != data.len() {
        return Err(corrupt("trailing bytes after declared entries"));
    }
    Ok(())
}

fn child_hash(bytes: &[u8]) -> Result<Hash, ProllyError> {
    Hash::from_bytes(bytes).map_err(|e| corrupt(format!("bad child hash: {e}")))
}

/// Decode one node, validating it as [`walk_node`] does.
pub(crate) fn decode_node(data: &Bytes, expect_level: u8) -> Result<Node, ProllyError> {
    if expect_level == 0 {
        let mut entries: Vec<(Bytes, Bytes)> = Vec::new();
        walk_node(data, 0, |at| {
            entries.push((data.slice(at.key), data.slice(at.rest)));
            Ok(())
        })?;
        return Ok(Node::Leaf(entries));
    }
    let mut refs: Vec<NodeRef> = Vec::new();
    walk_node(data, expect_level, |at| {
        refs.push(NodeRef {
            last_key: data.slice(at.key),
            hash: child_hash(&data[at.rest])?,
        });
        Ok(())
    })?;
    Ok(Node::Inner(refs))
}

/// What a node says about one key.
pub(crate) enum Found {
    /// The key's value, from a leaf.
    Value(Bytes),
    /// The child whose range holds the key.
    Child(Located),
    /// The key is not in this tree.
    Nothing,
}

/// Decode a chunk against its *own* level tag, with no claim about where
/// it sits in a tree. Used by the fsck walk, which validates position
/// separately so it can classify a level mismatch as a fault rather than
/// abort. Returns the self-reported level alongside the decoded node.
pub(crate) fn decode_node_self(data: &Bytes) -> Result<(u8, Node), ProllyError> {
    let level = *data.first().ok_or_else(|| corrupt("empty chunk"))?;
    let node = decode_node(data, level)?;
    Ok((level, node))
}

/// A reference to a node together with everything its place in the tree says
/// about it. Reads, scans, diffs, rebuilds and `verify_reachable` all follow
/// references through this type, so one function decides whether a node lies
/// where the tree says ([`Located::position_fault`]).
///
/// The bounds hold for the whole subtree: a node ends exactly at the key its
/// parent declares, and starts above the end of whatever precedes it at any
/// level. So keys met in tree order are strictly ascending without a further
/// check.
#[derive(Debug, Clone)]
pub(crate) struct Located {
    pub hash: Hash,
    /// The level the parent, or the root descriptor, says the node is at.
    pub level: u8,
    /// The parent's claim about the node's largest key; `None` for a root.
    pub last_key: Option<Bytes>,
    /// The largest key before the node, which its smallest must exceed;
    /// `None` on the left spine.
    pub min_key: Option<Bytes>,
}

impl Located {
    /// The root of a tree, about which nothing but the level is claimed.
    pub(crate) fn root(root: &Root) -> Self {
        Located {
            hash: root.hash,
            level: root.top_level(),
            last_key: None,
            min_key: None,
        }
    }

    /// The child at `index` of this node, whose references are `refs`. A
    /// first child inherits this node's own lower bound; losing it would let
    /// a leaf on the left edge of a subtree hold keys below its position.
    /// Only for an inner node, whose level is above 0.
    pub(crate) fn child(&self, refs: &[NodeRef], index: usize) -> Self {
        Located {
            hash: refs[index].hash,
            level: self.level - 1,
            last_key: Some(refs[index].last_key.clone()),
            min_key: match index.checked_sub(1) {
                Some(before) => Some(refs[before].last_key.clone()),
                None => self.min_key.clone(),
            },
        }
    }

    /// Fetch and decode the node, validating that:
    ///
    /// - the chunk exists ([`ProllyError::MissingChunk`] otherwise: a
    ///   dangling reference is detected, never followed silently);
    /// - it lies where the tree says ([`Located::position_fault`]).
    pub(crate) fn read<S: ChunkStore>(&self, store: &S) -> Result<Node, ProllyError> {
        let data = self.fetch(store)?;
        let node = decode_node(&data, self.level)?;
        self.check_position(node.first_key(), node.last_key())?;
        Ok(node)
    }

    /// Look `key` up in the node, making every check [`Located::read`] makes
    /// but keeping only the entry asked for. Decoding a node whole costs
    /// several times as much, which a point lookup pays at every level.
    pub(crate) fn find<S: ChunkStore>(&self, store: &S, key: &[u8]) -> Result<Found, ProllyError> {
        let data = self.fetch(store)?;
        let mut first: Option<Range<usize>> = None;
        let mut last: Option<Range<usize>> = None;
        // The entry sought: in a leaf the one with this key, in an inner node
        // the first that ends at it or later. And the key before that entry.
        let mut hit: Option<EntryAt> = None;
        let mut before_hit: Option<Range<usize>> = None;
        // Whether bytes are a hash turns on how many there are, so one check
        // does for all of that length.
        let mut hash_len = None;
        walk_node(&data, self.level, |at| {
            if self.level > 0 && hash_len != Some(at.rest.len()) {
                child_hash(&data[at.rest.clone()])?;
                hash_len = Some(at.rest.len());
            }
            if first.is_none() {
                first = Some(at.key.clone());
            }
            let before = last.replace(at.key.clone());
            if hit.is_none() && data[at.key.clone()] >= *key {
                before_hit = before;
                hit = Some(at);
            }
            Ok(())
        })?;
        let bytes = |at: Option<Range<usize>>| at.map(|at| &data[at]);
        self.check_position(bytes(first), bytes(last))?;
        let Some(hit) = hit else {
            return Ok(Found::Nothing);
        };
        if self.level == 0 {
            return Ok(match data[hit.key] == *key {
                true => Found::Value(data.slice(hit.rest)),
                false => Found::Nothing,
            });
        }
        Ok(Found::Child(Located {
            hash: child_hash(&data[hit.rest])?,
            level: self.level - 1,
            last_key: Some(data.slice(hit.key)),
            min_key: match before_hit {
                Some(before) => Some(data.slice(before)),
                None => self.min_key.clone(),
            },
        }))
    }

    fn fetch<S: ChunkStore>(&self, store: &S) -> Result<Bytes, ProllyError> {
        let hash = self.hash;
        store.get(&hash)?.ok_or(ProllyError::MissingChunk { hash })
    }

    fn check_position(
        &self,
        first_key: Option<&[u8]>,
        last_key: Option<&[u8]>,
    ) -> Result<(), ProllyError> {
        match self.position_fault(self.level, first_key, last_key) {
            None => Ok(()),
            Some(fault) => Err(corrupt(format!("chunk {} {fault}", self.hash))),
        }
    }

    /// Why a node with this level tag, first key and last key does not belong
    /// here, or `None` when it does:
    ///
    /// - its level must be the one the tree requires (levels strictly
    ///   decrease, so no reference cycle can trap a walk);
    /// - its last key must be the one its parent declares;
    /// - its first key must lie above its lower bound, so a node cannot
    ///   smuggle keys into a range it does not own.
    pub(crate) fn position_fault(
        &self,
        level: u8,
        first_key: Option<&[u8]>,
        last_key: Option<&[u8]>,
    ) -> Option<String> {
        if level != self.level {
            return Some(format!(
                "has level tag {level} where the tree requires level {}",
                self.level
            ));
        }
        if self.last_key.is_some() && self.last_key.as_deref() != last_key {
            return Some("does not end at the key its parent declares".to_owned());
        }
        if let (Some(min), Some(first)) = (self.min_key.as_deref(), first_key)
            && first <= min
        {
            return Some("contains keys below its position in the tree".to_owned());
        }
        None
    }
}

/// Append the deterministic serialisation of one leaf entry, rejecting
/// over-length keys/values (never truncating them into the u32 frames).
pub(crate) fn encode_leaf_entry(
    key: &[u8],
    value: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), ProllyError> {
    let klen = u32::try_from(key.len()).map_err(|_| ProllyError::KeyTooLong {
        len: key.len(),
        max: MAX_KEY_LEN,
    })?;
    let vlen = u32::try_from(value.len()).map_err(|_| ProllyError::ValueTooLong {
        len: value.len(),
        max: MAX_VALUE_LEN,
    })?;
    out.extend_from_slice(&klen.to_be_bytes());
    out.extend_from_slice(key);
    out.extend_from_slice(&vlen.to_be_bytes());
    out.extend_from_slice(value);
    Ok(())
}

/// Append the deterministic serialisation of one inner entry.
pub(crate) fn encode_inner_entry(
    last_key: &[u8],
    hash: &Hash,
    out: &mut Vec<u8>,
) -> Result<(), ProllyError> {
    let klen = u32::try_from(last_key.len()).map_err(|_| ProllyError::KeyTooLong {
        len: last_key.len(),
        max: MAX_KEY_LEN,
    })?;
    out.extend_from_slice(&klen.to_be_bytes());
    out.extend_from_slice(last_key);
    let digest = hash.as_bytes();
    // Digest widths are 20 (SHA-1) or 32 (SHA-256) by construction of
    // `Hash`; the guard keeps a future width honest rather than truncating.
    let hlen = u8::try_from(digest.len()).map_err(|_| {
        ProllyError::corrupt("tree node", "digest width exceeds the u8 length frame")
    })?;
    out.push(hlen);
    out.extend_from_slice(digest);
    Ok(())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes(&[byte; 20]).expect("20-byte digest is a valid SHA-1 width")
    }

    fn leaf_chunk(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut out = vec![0u8];
        out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for (k, v) in entries {
            encode_leaf_entry(k, v, &mut out).expect("encode leaf entry");
        }
        out
    }

    fn inner_chunk(level: u8, refs: &[(&[u8], Hash)]) -> Vec<u8> {
        let mut out = vec![level];
        out.extend_from_slice(&(refs.len() as u32).to_be_bytes());
        for (k, h) in refs {
            encode_inner_entry(k, h, &mut out).expect("encode inner entry");
        }
        out
    }

    #[test]
    fn leaf_round_trips() {
        let chunk = Bytes::from(leaf_chunk(&[(b"a", b"1"), (b"b", b""), (b"cc", b"33")]));
        let node = decode_node(&chunk, 0).expect("decode");
        let Node::Leaf(entries) = node else {
            panic!("expected leaf")
        };
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].0.as_ref(), b"a");
        assert_eq!(entries[1].1.as_ref(), b"");
        assert_eq!(entries[2].0.as_ref(), b"cc");
    }

    #[test]
    fn inner_round_trips() {
        let chunk = Bytes::from(inner_chunk(2, &[(b"m", hash(1)), (b"z", hash(2))]));
        let node = decode_node(&chunk, 2).expect("decode");
        let Node::Inner(refs) = node else {
            panic!("expected inner")
        };
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].last_key.as_ref(), b"m");
        assert_eq!(refs[1].hash, hash(2));
    }

    #[test]
    fn empty_leaf_is_valid_and_empty_inner_is_not() {
        let leaf = Bytes::from(leaf_chunk(&[]));
        assert!(matches!(
            decode_node(&leaf, 0),
            Ok(Node::Leaf(entries)) if entries.is_empty()
        ));

        let mut inner = vec![1u8];
        inner.extend_from_slice(&0u32.to_be_bytes());
        assert!(decode_node(&Bytes::from(inner), 1).is_err());
    }

    #[test]
    fn wrong_level_tag_is_corrupt() {
        let chunk = Bytes::from(leaf_chunk(&[(b"a", b"1")]));
        assert!(decode_node(&chunk, 1).is_err());
        let chunk = Bytes::from(inner_chunk(3, &[(b"a", hash(1))]));
        assert!(decode_node(&chunk, 2).is_err());
    }

    #[test]
    fn unsorted_or_duplicate_keys_are_corrupt() {
        let chunk = Bytes::from(leaf_chunk(&[(b"b", b"1"), (b"a", b"2")]));
        assert!(decode_node(&chunk, 0).is_err(), "descending keys");
        let chunk = Bytes::from(leaf_chunk(&[(b"a", b"1"), (b"a", b"2")]));
        assert!(decode_node(&chunk, 0).is_err(), "duplicate keys");
        let chunk = Bytes::from(inner_chunk(1, &[(b"b", hash(1)), (b"b", hash(2))]));
        assert!(decode_node(&chunk, 1).is_err(), "duplicate inner keys");
    }

    #[test]
    fn truncation_anywhere_is_corrupt_not_panic() {
        let full = leaf_chunk(&[(b"alpha", b"12345"), (b"beta", b"67890")]);
        for cut in 0..full.len() {
            let chunk = Bytes::from(full[..cut].to_vec());
            assert!(
                decode_node(&chunk, 0).is_err(),
                "truncation at {cut} must be corrupt"
            );
        }
        let full = inner_chunk(1, &[(b"alpha", hash(7))]);
        for cut in 0..full.len() {
            let chunk = Bytes::from(full[..cut].to_vec());
            assert!(
                decode_node(&chunk, 1).is_err(),
                "truncation at {cut} must be corrupt"
            );
        }
    }

    #[test]
    fn trailing_bytes_are_corrupt() {
        let mut chunk = leaf_chunk(&[(b"a", b"1")]);
        chunk.push(0);
        assert!(decode_node(&Bytes::from(chunk), 0).is_err());
    }

    #[test]
    fn huge_declared_count_is_corrupt_without_allocation() {
        // A tiny chunk declaring u32::MAX entries must fail on the missing
        // first entry, not allocate for the declared count.
        let mut chunk = vec![0u8];
        chunk.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(decode_node(&Bytes::from(chunk), 0).is_err());
    }

    #[test]
    fn huge_declared_length_is_corrupt() {
        let mut chunk = vec![0u8];
        chunk.extend_from_slice(&1u32.to_be_bytes());
        chunk.extend_from_slice(&u32::MAX.to_be_bytes()); // klen
        chunk.extend_from_slice(b"tiny");
        assert!(decode_node(&Bytes::from(chunk), 0).is_err());
    }

    #[test]
    fn bad_digest_width_is_corrupt() {
        let mut chunk = vec![1u8];
        chunk.extend_from_slice(&1u32.to_be_bytes());
        chunk.extend_from_slice(&1u32.to_be_bytes());
        chunk.push(b'k');
        chunk.push(5); // hlen: not a valid digest width
        chunk.extend_from_slice(&[0xaa; 5]);
        assert!(decode_node(&Bytes::from(chunk), 1).is_err());
    }

    /// A store of one chunk.
    struct One(Bytes);

    impl ChunkStore for One {
        fn put(&self, _: &[u8]) -> Result<Hash, acetone_store::StoreError> {
            unreachable!("nothing is written")
        }
        fn get(&self, _: &Hash) -> Result<Option<Bytes>, acetone_store::StoreError> {
            Ok(Some(self.0.clone()))
        }
        fn max_chunk_size(&self) -> u64 {
            u64::MAX
        }
    }

    /// What `find` should say of `key`, from the node decoded whole.
    fn found_by_reading(at: &Located, node: &Node, key: &[u8]) -> String {
        match node {
            Node::Leaf(entries) => match entries.iter().find(|(k, _)| k == key) {
                Some((_, value)) => format!("value {value:?}"),
                None => "nothing".to_owned(),
            },
            Node::Inner(refs) => match refs.iter().position(|r| r.last_key >= key) {
                Some(index) => format!("child {:?}", at.child(refs, index)),
                None => "nothing".to_owned(),
            },
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2048))]

        /// `find` refuses exactly the chunks `read` refuses, for the same
        /// reason, and otherwise says what the whole node says.
        #[test]
        fn find_agrees_with_read(
            level in 0u8..3,
            keys in proptest::collection::btree_set(proptest::collection::vec(0u8..4, 0..4), 0..12),
            damage in proptest::option::of((any::<proptest::sample::Index>(), any::<u8>())),
            cut in proptest::option::weighted(0.1, any::<proptest::sample::Index>()),
            swap in proptest::bool::weighted(0.1),
            last_key in proptest::option::weighted(0.2, proptest::collection::vec(0u8..4, 0..4)),
            min_key in proptest::option::weighted(0.2, proptest::collection::vec(0u8..4, 0..4)),
            expect_level in proptest::option::weighted(0.1, 0u8..3),
            sought in proptest::collection::vec(0u8..4, 0..4),
        ) {
            let mut keys: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
            if swap {
                keys.reverse();
            }
            let mut chunk = match level {
                0 => leaf_chunk(&keys.iter().map(|k| (*k, &b"value"[..])).collect::<Vec<_>>()),
                _ => {
                    let refs: Vec<_> = (1..).zip(&keys).map(|(n, k)| (*k, hash(n))).collect();
                    inner_chunk(level, &refs)
                }
            };
            if let Some((at, byte)) = damage {
                let at = at.index(chunk.len());
                chunk[at] = byte;
            }
            if let Some(cut) = cut {
                chunk.truncate(cut.index(chunk.len()));
            }
            let store = One(Bytes::from(chunk));
            let at = Located {
                hash: hash(9),
                level: expect_level.unwrap_or(level),
                last_key: last_key.map(Bytes::from),
                min_key: min_key.map(Bytes::from),
            };
            let read = at
                .read(&store)
                .map(|node| found_by_reading(&at, &node, &sought))
                .map_err(|e| e.to_string());
            let found = at
                .find(&store, &sought)
                .map(|found| match found {
                    Found::Value(value) => format!("value {value:?}"),
                    Found::Child(child) => format!("child {child:?}"),
                    Found::Nothing => "nothing".to_owned(),
                })
                .map_err(|e| e.to_string());
            prop_assert_eq!(read, found);
        }
    }
}
