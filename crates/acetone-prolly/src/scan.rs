//! Ordered range scans, forward and reverse (spec §3.2 requires both).
//!
//! Both directions share one iterator: the scan seeks the boundary leaf on
//! its *entry* side (start bound for forward, end bound for reverse),
//! loading only that root→leaf path, then steps leaf by leaf, checking the
//! *exit* bound as it goes. Reverse is the exact mirror of forward — same
//! stack, same descent, opposite index arithmetic — not a buffered
//! afterthought.
//!
//! Corruption handling: every node is validated on read against its place in
//! the tree (`Located` in `node.rs`), so a hostile tree produces an `Err`
//! item, never out-of-order or duplicated results. After yielding an error the
//! scan is fused.

use std::ops::{Bound, RangeBounds};

use acetone_store::{Bytes, ChunkStore};

use crate::Root;
use crate::error::ProllyError;
use crate::node::{Located, Node, NodeRef};

/// Scan direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Forward,
    Reverse,
}

/// One level of the descent path: an inner node, its children and the
/// index of the child the scan is currently inside.
#[derive(Debug)]
struct Frame {
    node: Located,
    refs: Vec<NodeRef>,
    idx: usize,
}

/// Ordered iterator over a key range. Yields `Err` once and stops on
/// storage corruption. Forward scans yield ascending keys; reverse scans
/// yield descending keys.
pub struct Scan<'s, S> {
    store: &'s S,
    stack: Vec<Frame>,
    leaf: Vec<(Bytes, Bytes)>,
    /// Forward: index of the next entry to yield. Reverse: one past the
    /// next entry to yield (0 = leaf exhausted).
    pos: usize,
    /// The exit bound, checked as entries are yielded: the end bound for
    /// forward scans, the start bound for reverse scans.
    exit: Bound<Vec<u8>>,
    dir: Direction,
    done: bool,
}

fn clone_bound(b: Bound<&[u8]>) -> Bound<Vec<u8>> {
    match b {
        Bound::Included(k) => Bound::Included(k.to_vec()),
        Bound::Excluded(k) => Bound::Excluded(k.to_vec()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// Ordered forward scan over `range`, loading only the root→leaf path of
/// the start bound and then one leaf at a time.
pub fn scan<'s, S, R>(store: &'s S, root: &Root, range: R) -> Result<Scan<'s, S>, ProllyError>
where
    S: ChunkStore,
    R: RangeBounds<[u8]>,
{
    seek(
        store,
        root,
        range.start_bound(),
        clone_bound(range.end_bound()),
        Direction::Forward,
    )
}

/// Ordered reverse scan over `range`: the same entries as [`scan`], in
/// descending key order, loading only the root→leaf path of the end bound
/// and then one leaf at a time.
pub fn scan_rev<'s, S, R>(store: &'s S, root: &Root, range: R) -> Result<Scan<'s, S>, ProllyError>
where
    S: ChunkStore,
    R: RangeBounds<[u8]>,
{
    seek(
        store,
        root,
        range.end_bound(),
        clone_bound(range.start_bound()),
        Direction::Reverse,
    )
}

/// Descend to the boundary leaf on the scan's entry side.
fn seek<'s, S: ChunkStore>(
    store: &'s S,
    root: &Root,
    entry_bound: Bound<&[u8]>,
    exit: Bound<Vec<u8>>,
    dir: Direction,
) -> Result<Scan<'s, S>, ProllyError> {
    let mut out = Scan {
        store,
        stack: Vec::new(),
        leaf: Vec::new(),
        pos: 0,
        exit,
        dir,
        done: false,
    };

    let mut at = Located::root(root);
    loop {
        match at.read(store)? {
            Node::Inner(refs) => {
                // The first child whose key span can contain in-range
                // entries, seen from this scan's entry side.
                let split = match entry_bound {
                    Bound::Included(k) => refs.partition_point(|r| r.last_key.as_ref() < k),
                    Bound::Excluded(k) => match dir {
                        // Forward enters above k, reverse enters below it;
                        // either way the child holding the boundary key's
                        // neighbours is the one whose last_key first
                        // reaches the bound.
                        Direction::Forward => refs.partition_point(|r| r.last_key.as_ref() <= k),
                        Direction::Reverse => refs.partition_point(|r| r.last_key.as_ref() < k),
                    },
                    Bound::Unbounded => match dir {
                        Direction::Forward => 0,
                        Direction::Reverse => refs.len() - 1,
                    },
                };
                let idx = match dir {
                    Direction::Forward => {
                        if split == refs.len() {
                            // Every key in the tree is below the start
                            // bound: empty scan.
                            out.done = true;
                            return Ok(out);
                        }
                        split
                    }
                    // Reverse: if every child is below the bound, enter at
                    // the rightmost; in-leaf positioning trims the rest.
                    Direction::Reverse => split.min(refs.len() - 1),
                };
                let child = at.child(&refs, idx);
                let node = std::mem::replace(&mut at, child);
                out.stack.push(Frame { node, refs, idx });
            }
            Node::Leaf(entries) => {
                out.pos = match dir {
                    Direction::Forward => match entry_bound {
                        Bound::Included(k) => entries.partition_point(|(ek, _)| ek.as_ref() < k),
                        Bound::Excluded(k) => entries.partition_point(|(ek, _)| ek.as_ref() <= k),
                        Bound::Unbounded => 0,
                    },
                    Direction::Reverse => match entry_bound {
                        Bound::Included(k) => entries.partition_point(|(ek, _)| ek.as_ref() <= k),
                        Bound::Excluded(k) => entries.partition_point(|(ek, _)| ek.as_ref() < k),
                        Bound::Unbounded => entries.len(),
                    },
                };
                out.leaf = entries;
                return Ok(out);
            }
        }
    }
}

impl<S: ChunkStore> Scan<'_, S> {
    /// Whether `key` is within the exit bound for this direction.
    fn within_exit(&self, key: &[u8]) -> bool {
        match (&self.exit, self.dir) {
            (Bound::Included(e), Direction::Forward) => key <= e.as_slice(),
            (Bound::Excluded(e), Direction::Forward) => key < e.as_slice(),
            (Bound::Included(e), Direction::Reverse) => key >= e.as_slice(),
            (Bound::Excluded(e), Direction::Reverse) => key > e.as_slice(),
            (Bound::Unbounded, _) => true,
        }
    }

    /// Move to the next leaf in the scan direction, popping exhausted
    /// frames and descending on the entry side of the next subtree.
    /// Returns false when the tree is exhausted.
    fn advance_leaf(&mut self) -> Result<bool, ProllyError> {
        loop {
            let Some(frame) = self.stack.last_mut() else {
                return Ok(false);
            };
            match self.dir {
                Direction::Forward => {
                    if frame.idx + 1 < frame.refs.len() {
                        frame.idx += 1;
                        break;
                    }
                }
                Direction::Reverse => {
                    if frame.idx > 0 {
                        frame.idx -= 1;
                        break;
                    }
                }
            }
            self.stack.pop();
        }
        // Descend from the new child to a leaf, entering each inner node
        // on this direction's near side.
        let mut at = {
            let frame = self.stack.last().expect("frame checked above");
            frame.node.child(&frame.refs, frame.idx)
        };
        loop {
            match at.read(self.store)? {
                Node::Inner(refs) => {
                    let idx = match self.dir {
                        Direction::Forward => 0,
                        Direction::Reverse => refs.len() - 1,
                    };
                    let child = at.child(&refs, idx);
                    let node = std::mem::replace(&mut at, child);
                    self.stack.push(Frame { node, refs, idx });
                }
                Node::Leaf(entries) => {
                    self.pos = match self.dir {
                        Direction::Forward => 0,
                        Direction::Reverse => entries.len(),
                    };
                    self.leaf = entries;
                    return Ok(true);
                }
            }
        }
    }

    /// The next entry within the current leaf, if any.
    fn take_from_leaf(&mut self) -> Option<(Bytes, Bytes)> {
        match self.dir {
            Direction::Forward => {
                let entry = self.leaf.get(self.pos)?.clone();
                self.pos += 1;
                Some(entry)
            }
            Direction::Reverse => {
                if self.pos == 0 {
                    return None;
                }
                self.pos -= 1;
                Some(self.leaf[self.pos].clone())
            }
        }
    }
}

impl<S: ChunkStore> Iterator for Scan<'_, S> {
    type Item = Result<(Bytes, Bytes), ProllyError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            if let Some((k, v)) = self.take_from_leaf() {
                if !self.within_exit(&k) {
                    self.done = true;
                    return None;
                }
                return Some(Ok((k, v)));
            }
            match self.advance_leaf() {
                Ok(true) => continue,
                Ok(false) => {
                    self.done = true;
                    return None;
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

/// Point lookups that keep the path to the last one. A chunk that several
/// lookups in a row need is read once, so lookups in key order read each chunk
/// at most once, and only those that a key asked for leads to.
pub struct Cursor<'s, S> {
    store: &'s S,
    root: Located,
    /// The inner nodes on the way to `leaf`.
    stack: Vec<Frame>,
    /// The entries of the leaf that `stack` leads to, once it has been read.
    leaf: Option<Vec<(Bytes, Bytes)>>,
}

impl<'s, S: ChunkStore> Cursor<'s, S> {
    /// A cursor over the map at `root`. Reads nothing yet.
    pub fn new(store: &'s S, root: &Root) -> Self {
        Cursor {
            store,
            root: Located::root(root),
            stack: Vec::new(),
            leaf: None,
        }
    }

    /// The value of `key`, as [`get`](crate::get) gives it.
    pub fn get(&mut self, key: &[u8]) -> Result<Option<Bytes>, ProllyError> {
        let toward = |refs: &[NodeRef]| refs.partition_point(|r| r.last_key.as_ref() < key);
        // Keep the path as far as it leads to `key`.
        for depth in 0..self.stack.len() {
            let frame = &mut self.stack[depth];
            let idx = toward(&frame.refs);
            if idx != frame.idx {
                frame.idx = idx;
                self.stack.truncate(depth + 1);
                self.leaf = None;
                break;
            }
        }
        while self.leaf.is_none() {
            let at = match self.stack.last() {
                // Past the last key.
                Some(frame) if frame.idx == frame.refs.len() => return Ok(None),
                Some(frame) => frame.node.child(&frame.refs, frame.idx),
                None => self.root.clone(),
            };
            match at.read(self.store)? {
                Node::Inner(refs) => {
                    let idx = toward(&refs);
                    self.stack.push(Frame {
                        node: at,
                        refs,
                        idx,
                    });
                }
                Node::Leaf(entries) => self.leaf = Some(entries),
            }
        }
        let leaf = self.leaf.as_deref().unwrap_or_default();
        Ok(leaf
            .binary_search_by(|(k, _)| k.as_ref().cmp(key))
            .ok()
            .map(|at| leaf[at].1.clone()))
    }
}
