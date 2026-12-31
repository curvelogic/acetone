//! What a merge compares its two sides with (ADR-0107).
//!
//! Where the two sides have one lowest common ancestor, that is its graph.
//! Branches that have merged each other have several, and no one of them will
//! do: over an ancestor that already holds one side's value, that side has not
//! changed it, so the other side's value is taken without a word. The
//! ancestors are therefore merged first, over their own ancestors, as git's
//! recursive merge does. Where they disagree, the result says so
//! ([`Disputes`]), and a merge over it reports a conflict wherever its sides
//! still differ.
//!
//! The history is untrusted: a crafted one can hold any number of ancestors, at
//! any depth. [`MAX_ANCESTOR_MERGES`] bounds the work and the recursion. Past
//! it, everything the ancestors differ on is in dispute, which can report a
//! conflict that a deeper look would have settled, but never hides one.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::manifest::{LabelMap, Manifest, MapRoot};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_prolly::{diff, get};
use acetone_store::{Bytes, ChunkHasher, ChunkStore, CommitStore, GitStore, Hash, StoreError};

use crate::error::GraphError;
use crate::merge::{ConflictMap, GraphViolation, merge_ancestors};
use crate::repo::Repository;

/// How many pairs of ancestors one merge will look for older ancestors of, and
/// merge if it finds any.
const MAX_ANCESTOR_MERGES: usize = 64;

/// What the common ancestors disagree on, for one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Dispute {
    /// The whole record, or whether there is one.
    Record,
    /// These properties.
    Properties(BTreeSet<String>),
}

impl Dispute {
    /// Whether `property` is in dispute.
    pub(crate) fn covers(&self, property: &str) -> bool {
        match self {
            Dispute::Record => true,
            Dispute::Properties(names) => names.contains(property),
        }
    }
}

/// Everything the common ancestors disagree on.
#[derive(Debug, Clone, Default)]
pub(crate) struct Disputes(BTreeMap<(ConflictMap, Vec<u8>), Dispute>);

impl Disputes {
    pub(crate) fn add_record(&mut self, map: ConflictMap, key: Vec<u8>) {
        self.0.insert((map, key), Dispute::Record);
    }

    pub(crate) fn add_property(&mut self, map: ConflictMap, key: Vec<u8>, property: String) {
        let dispute = self
            .0
            .entry((map, key))
            .or_insert_with(|| Dispute::Properties(BTreeSet::new()));
        if let Dispute::Properties(names) = dispute {
            names.insert(property);
        }
    }

    /// Dispute whatever `violation`, found in the merged ancestors, names.
    /// Each branch had to repair it, and may have done so its own way.
    pub(crate) fn add_violation(&mut self, violation: GraphViolation) {
        match violation {
            GraphViolation::DanglingEdge { edge, endpoint, .. } => {
                self.add_record(ConflictMap::Edges, edge);
                self.add_record(ConflictMap::Nodes, endpoint);
            }
            GraphViolation::MissingRequired { node, property }
            | GraphViolation::WrongType { node, property, .. } => {
                self.add_property(ConflictMap::Nodes, node, property);
            }
            GraphViolation::EdgeWrongType { edge, property, .. } => {
                self.add_property(ConflictMap::Edges, edge, property);
            }
            GraphViolation::StaleDiscriminator { edge, .. }
            | GraphViolation::UndeclaredType { edge } => {
                self.add_record(ConflictMap::Edges, edge);
            }
            GraphViolation::StaleKey { node, .. } => {
                self.add_record(ConflictMap::Nodes, node);
            }
            GraphViolation::UniqueViolation {
                property, nodes, ..
            } => {
                for node in nodes {
                    self.add_property(ConflictMap::Nodes, node, property.clone());
                }
            }
        }
    }

    /// The disputes on the keys of `map`, in key order.
    pub(crate) fn of(&self, map: ConflictMap) -> impl Iterator<Item = (&[u8], &Dispute)> {
        self.0
            .range((map, Vec::new())..)
            .take_while(move |((of, _), _)| *of == map)
            .map(|((_, key), dispute)| (key.as_slice(), dispute))
    }

    fn get(&self, map: ConflictMap, key: &[u8]) -> Option<&Dispute> {
        self.0.get(&(map, key.to_vec()))
    }
}

/// The graph a merge compares its two sides with, and what is in dispute there.
#[derive(Debug, Clone)]
pub(crate) struct MergeBase {
    /// The common ancestor, or the ancestors merged. Of merged ancestors only
    /// the schema, nodes and forward edges mean anything: the derived maps are
    /// not rebuilt.
    pub(crate) manifest: Manifest,
    /// Empty for a single ancestor.
    pub(crate) disputes: Disputes,
}

impl From<Manifest> for MergeBase {
    fn from(manifest: Manifest) -> Self {
        MergeBase {
            manifest,
            disputes: Disputes::default(),
        }
    }
}

/// The commits of a repository, each one's parents read once: working out one
/// base can walk the same history many times over.
pub(crate) struct History<'r> {
    repo: &'r Repository,
    parents: RefCell<HashMap<Hash, Vec<Hash>>>,
}

impl<'r> History<'r> {
    pub(crate) fn of(repo: &'r Repository) -> Self {
        History {
            repo,
            parents: RefCell::default(),
        }
    }

    fn parents(&self, id: &Hash) -> Result<Vec<Hash>, GraphError> {
        if let Some(parents) = self.parents.borrow().get(id) {
            return Ok(parents.clone());
        }
        let commit = self
            .repo
            .store()
            .read_commit(id)?
            .ok_or_else(|| GraphError::NotACommit { name: id.to_hex() })?;
        self.parents
            .borrow_mut()
            .insert(*id, commit.parents.clone());
        Ok(commit.parents)
    }

    /// Every commit reachable from `stack` by following parents, those in it
    /// included. Bounded by history size; valid git data has no cycles, and
    /// the visited set makes a corrupt one terminate rather than loop.
    fn reachable(&self, mut stack: Vec<Hash>) -> Result<BTreeSet<Hash>, GraphError> {
        let mut seen = BTreeSet::new();
        while let Some(id) = stack.pop() {
            if seen.insert(id) {
                stack.extend(self.parents(&id)?);
            }
        }
        Ok(seen)
    }

    /// The lowest common ancestors of `b` and a merge of all of `a`, in order
    /// of manifest address, then commit hash. None if they share no ancestor.
    ///
    /// Computed as the maximal elements of the common-ancestor set: a common
    /// ancestor that is itself a proper ancestor of another common ancestor
    /// is not lowest and is dropped. For the ordinary (non-criss-cross)
    /// topology this leaves exactly one commit.
    pub(crate) fn merge_bases(&self, a: &[Hash], b: &Hash) -> Result<Vec<Hash>, GraphError> {
        // Two O(V + E) walks (acetone-vgt, fixing the Phase 4 L1
        // finding: the old per-pair `is_ancestor` cross-check over the
        // common-ancestor set was worst-case ~O(V^2 E) on a hostile
        // shared history). The common set is ancestor-closed (a common
        // commit's parents are common), so its *maximal* elements — the
        // candidate bases — are exactly the common commits that are a
        // strict ancestor of no other common commit. One multi-source
        // parentward sweep from every common commit's parents marks the
        // dominated (strict-ancestor) subset; maximal = common − dominated.
        let from_a = self.reachable(a.to_vec())?;
        let from_b = self.reachable(vec![*b])?;
        let common: BTreeSet<Hash> = from_a.intersection(&from_b).copied().collect();
        let mut above = Vec::new();
        for id in &common {
            above.extend(self.parents(id)?);
        }
        let dominated = self.reachable(above)?;
        let bases: Vec<Hash> = common.difference(&dominated).copied().collect();
        if bases.len() < 2 {
            return Ok(bases);
        }
        let mut by_content = Vec::with_capacity(bases.len());
        for base in bases {
            // The address it would have now: the stored one would order the same
            // graphs differently in another format version (ADR-0132). And one
            // version records secondary labels where another does not (ADR-0139),
            // and mistyped ones (ADR-0141).
            let manifest = Manifest {
                mistyped_labels: BTreeSet::new(),
                secondary_labels: LabelMap::Empty,
                ..self.repo.manifest_at_commit(&base)?
            }
            .encode();
            let address = self.repo.store().chunk_hasher().put(&manifest)?;
            by_content.push((address, base));
        }
        by_content.sort();
        Ok(by_content.into_iter().map(|(_, base)| base).collect())
    }

    /// The base for a merge whose lowest common ancestors are `ancestors`, as
    /// [`merge_bases`](Self::merge_bases) gives them. New chunks go to `store`,
    /// and what is merged over the base shares its chunks: only a merge that is
    /// thrown away may put them anywhere but in the repository.
    pub(crate) fn merge_base_of<S: ChunkStore>(
        &self,
        store: &S,
        ancestors: &[Hash],
    ) -> Result<MergeBase, GraphError> {
        let mut left = MAX_ANCESTOR_MERGES;
        self.fold(store, ancestors, &mut left)
    }

    /// Merge `ancestors` one after another, in the order given. `left` is how
    /// many more pairs may be looked at, at every depth together, so it bounds
    /// the recursion too.
    fn fold<S: ChunkStore>(
        &self,
        store: &S,
        ancestors: &[Hash],
        left: &mut usize,
    ) -> Result<MergeBase, GraphError> {
        let Some((first, rest)) = ancestors.split_first() else {
            return Err(GraphError::MergeState("a merge needs a common ancestor"));
        };
        let mut merged = MergeBase::from(self.repo.manifest_at_commit(first)?);
        for (done, next) in rest.iter().enumerate() {
            let manifest = self.repo.manifest_at_commit(next)?;
            // `rest[done]` is `ancestors[done + 1]`, so these are the ones
            // merged already.
            let older = if *left == 0 {
                Vec::new()
            } else {
                // Spent on the search, not on finding something: the search
                // walks the history whether or not it does.
                *left -= 1;
                self.merge_bases(&ancestors[..=done], next)?
            };
            let Some(valid) = older.first() else {
                dispute_differences(store, &mut merged, &manifest)?;
                continue;
            };
            let base = self.fold(store, &older, left)?;
            let valid = self.repo.manifest_at_commit(valid)?;
            merged = merge_ancestors(store, &base, &valid, &merged, &manifest)?;
        }
        Ok(merged)
    }
}

/// Without an older ancestor to compare with, put every key on which `other`
/// differs from `merged` in dispute.
fn dispute_differences<S: ChunkStore>(
    store: &S,
    merged: &mut MergeBase,
    other: &Manifest,
) -> Result<(), GraphError> {
    for map in [ConflictMap::Schema, ConflictMap::Nodes, ConflictMap::Edges] {
        let a = map
            .of(&merged.manifest)
            .to_root(merged.manifest.chunk_params)?;
        let b = map.of(other).to_root(other.chunk_params)?;
        for entry in diff(store, &a, &b)? {
            merged.disputes.add_record(map, entry?.key.to_vec());
        }
    }
    Ok(())
}

/// The base of a merge in progress, for showing beside the two sides of its
/// conflicts ([`Repository::conflict_base`]). Working it out writes nothing to
/// the repository.
pub struct ConflictBase<'r> {
    store: Scratch<'r>,
    base: MergeBase,
}

impl<'r> ConflictBase<'r> {
    pub(crate) fn new(
        repo: &'r Repository,
        ours: &Hash,
        theirs: &Hash,
    ) -> Result<Option<Self>, GraphError> {
        let history = History::of(repo);
        let ancestors = history.merge_bases(&[*ours], theirs)?;
        if ancestors.is_empty() {
            return Ok(None);
        }
        let store = Scratch::over(repo.store());
        let base = history.merge_base_of(&store, &ancestors)?;
        Ok(Some(ConflictBase { store, base }))
    }

    /// The value the base holds for a node's `property`. `None` if it holds
    /// none, or if the common ancestors disagree on it.
    pub fn node_property(
        &self,
        node: &NodeKey,
        property: &str,
    ) -> Result<Option<Value>, GraphError> {
        let nodes = &self.base.manifest.nodes;
        let record = self.record(ConflictMap::Nodes, nodes, &node.encode()?, property)?;
        Ok(match record {
            None => None,
            Some(bytes) => NodeRecord::decode(&bytes)?
                .properties()
                .get(property)
                .cloned(),
        })
    }

    /// The same for a relationship's `property`.
    pub fn edge_property(
        &self,
        edge: &EdgeKey,
        property: &str,
    ) -> Result<Option<Value>, GraphError> {
        let edges = &self.base.manifest.edges_fwd;
        let record = self.record(ConflictMap::Edges, edges, &edge.encode_fwd()?, property)?;
        Ok(match record {
            None => None,
            Some(bytes) => EdgeRecord::decode(&bytes)?
                .properties()
                .get(property)
                .cloned(),
        })
    }

    /// The record the base holds under `key`, unless the common ancestors
    /// disagree on its `property`.
    fn record(
        &self,
        map: ConflictMap,
        root: &MapRoot,
        key: &[u8],
        property: &str,
    ) -> Result<Option<Bytes>, GraphError> {
        let dispute = self.base.disputes.get(map, key);
        if dispute.is_some_and(|dispute| dispute.covers(property)) {
            return Ok(None);
        }
        let root = root.to_root(self.base.manifest.chunk_params)?;
        Ok(get(&self.store, &root, key)?)
    }
}

/// A store that keeps what is put in it in memory, and reads the rest from the
/// repository.
struct Scratch<'r> {
    under: &'r GitStore,
    hasher: ChunkHasher,
    chunks: RefCell<HashMap<Hash, Bytes>>,
}

impl<'r> Scratch<'r> {
    fn over(under: &'r GitStore) -> Self {
        Scratch {
            under,
            hasher: under.chunk_hasher(),
            chunks: RefCell::default(),
        }
    }
}

impl ChunkStore for Scratch<'_> {
    fn put(&self, data: &[u8]) -> Result<Hash, StoreError> {
        let hash = self.hasher.put(data)?;
        self.chunks
            .borrow_mut()
            .entry(hash)
            .or_insert_with(|| Bytes::copy_from_slice(data));
        Ok(hash)
    }

    fn get(&self, hash: &Hash) -> Result<Option<Bytes>, StoreError> {
        if let Some(chunk) = self.chunks.borrow().get(hash) {
            return Ok(Some(chunk.clone()));
        }
        self.under.get(hash)
    }

    fn max_chunk_size(&self) -> u64 {
        self.under.max_chunk_size()
    }
}
