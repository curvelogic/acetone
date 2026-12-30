//! Which chunks came and went between two versions of a set of maps, without
//! walking either whole.
//!
//! A tree is a set of chunks. Going from one version to the next, a chunk with
//! the same address roots the same subtree, so only the nodes whose addresses
//! differ need opening: the cost follows the size of the change, times the
//! height of the tree.
//!
//! Within one tree no chunk occurs twice. Keys are unique and a node holds a
//! contiguous run of them, and nodes of different levels differ in their level
//! tag. So below a node that only one version has, whatever the other version
//! shares is found by comparing the two sets level by level. *Between* maps
//! that does not hold: every empty map is the same chunk, and two indexes over
//! equal values are the same tree. A chunk that left one map is therefore
//! looked up in the others before it is called removed.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use acetone_store::{Bytes, ChunkStore, Hash};

use crate::Root;
use crate::error::ProllyError;
use crate::node::{Located, Node};

/// The result of [`chunk_set_change`]. Both lists are sorted and hold no
/// duplicates, and no chunk is in both.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChunkSetChange {
    /// Chunks that some old map holds and no new one does.
    pub removed: Vec<Hash>,
    /// Chunks that a changed map gained. Another of the old maps may have
    /// held one already.
    pub added: Vec<Hash>,
}

/// How the chunks of a set of maps change when each `(old, new)` pair is one
/// map's two versions. `None` is a map that does not exist on that side.
///
/// `(chunks of old) - removed + added` is exactly the chunks of `new`. Reads
/// only the inner nodes that differ, and a path in each map to look for the
/// removed chunks.
pub fn chunk_set_change<S: ChunkStore>(
    store: &S,
    maps: &[(Option<Root>, Option<Root>)],
) -> Result<ChunkSetChange, ProllyError> {
    let mut removed: BTreeMap<Hash, Located> = BTreeMap::new();
    let mut added: BTreeSet<Hash> = BTreeSet::new();
    for (old, new) in maps {
        one_map(store, old.as_ref(), new.as_ref(), &mut removed, &mut added)?;
    }
    if !removed.is_empty() {
        for (_, new) in maps {
            if let Some(new) = new {
                keep_present(store, new, &mut removed)?;
            }
        }
    }
    Ok(ChunkSetChange {
        removed: removed.into_keys().collect(),
        added: added.into_iter().collect(),
    })
}

fn one_map<S: ChunkStore>(
    store: &S,
    old: Option<&Root>,
    new: Option<&Root>,
    removed: &mut BTreeMap<Hash, Located>,
    added: &mut BTreeSet<Hash>,
) -> Result<(), ProllyError> {
    let top = old.into_iter().chain(new).map(Root::top_level).max();
    let mut only_old: HashMap<Hash, Located> = HashMap::new();
    let mut only_new: HashMap<Hash, Located> = HashMap::new();
    for level in (0..=top.unwrap_or(0)).rev() {
        for (root, nodes) in [(old, &mut only_old), (new, &mut only_new)] {
            if let Some(root) = root
                && root.top_level() == level
            {
                nodes.insert(root.hash, Located::root(root));
            }
        }
        only_old.retain(|hash, _| only_new.remove(hash).is_none());
        added.extend(only_new.keys());
        let below_new = children(store, &only_new)?;
        let below_old = children(store, &only_old)?;
        removed.extend(only_old);
        (only_old, only_new) = (below_old, below_new);
    }
    Ok(())
}

/// The children of `nodes`, which are all at one level.
fn children<S: ChunkStore>(
    store: &S,
    nodes: &HashMap<Hash, Located>,
) -> Result<HashMap<Hash, Located>, ProllyError> {
    let mut below = HashMap::new();
    for node in nodes.values().filter(|node| node.level > 0) {
        let Node::Inner(refs) = node.read(store)? else {
            unreachable!("level > 0 checked by the read")
        };
        below.extend((0..refs.len()).map(|i| (refs[i].hash, node.child(&refs, i))));
    }
    Ok(below)
}

/// Take from `candidates` every chunk that the map at `root` holds.
///
/// A node sits in a tree where its largest key says, so each candidate is
/// looked for on one path, and paths that agree are read once.
fn keep_present<S: ChunkStore>(
    store: &S,
    root: &Root,
    candidates: &mut BTreeMap<Hash, Located>,
) -> Result<(), ProllyError> {
    candidates.remove(&root.hash);
    if root.top_level() == 0 {
        return Ok(());
    }
    let mut wanted: Vec<(Bytes, u8, Hash)> = Vec::new();
    for node in candidates.values() {
        // Above the top there is nothing, and at the top only the root.
        if node.level >= root.top_level() {
            continue;
        }
        let last_key = match &node.last_key {
            Some(key) => key.clone(),
            // A root, whose parent does not say. An empty one is no node's
            // child.
            None => match node.read(store)?.last_key() {
                Some(key) => Bytes::copy_from_slice(key),
                None => continue,
            },
        };
        wanted.push((last_key, node.level, node.hash));
    }
    wanted.sort();

    let mut frontier = vec![(Located::root(root), 0..wanted.len())];
    while let Some((node, range)) = frontier.pop() {
        if !wanted[range.clone()]
            .iter()
            .any(|(_, level, _)| *level < node.level)
        {
            continue;
        }
        let Node::Inner(refs) = node.read(store)? else {
            unreachable!("only nodes above a wanted level are read")
        };
        let mut start = range.start;
        for (i, r) in refs.iter().enumerate() {
            let within = wanted[start..range.end].partition_point(|(key, ..)| *key <= r.last_key);
            if within == 0 {
                continue;
            }
            candidates.remove(&r.hash);
            if node.level > 1 {
                frontier.push((node.child(&refs, i), start..start + within));
            }
            start += within;
        }
    }
    Ok(())
}
