//! The workspace `conflicts` map of a merge-in-progress (spec §6,
//! acetone-14c.4). A conflicted merge does not commit; instead it records
//! *which* keys conflict in the manifest's `conflicts` map and enters a
//! merge-in-progress state (a `MERGE_HEAD` ref names `theirs`). The conflict
//! values themselves are **not** stored — they are re-derived on demand from
//! the `ours` (branch tip) and `theirs` (`MERGE_HEAD`) manifests, so the map
//! stays a compact, deterministic index.
//!
//! Each entry's key is `[kind][detail…]` so entries are unique and scan in a
//! stable order; the value is empty. `kind` distinguishes a cell conflict
//! (the same map key edited incompatibly on both sides — resolvable by
//! picking a side) from a graph-level violation (dangling edge / constraint,
//! resolved by ordinary writes; acetone-14c.4c). Graph-violation entries are
//! **advisory markers only** (ADR-0058): their details are never decoded —
//! reporting re-derives the violations live from the workspace graph, so a
//! repair (or a violation introduced *after* persistence, by a resolution) is
//! always reflected. The encoding is unchanged from ADR-0020/0041.

use std::collections::{BTreeMap, BTreeSet};

use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_prolly::{BatchOp, ChunkParams, ProllyError, Root, apply_batch, empty, scan};
use acetone_store::ChunkStore;

use crate::error::GraphError;
use crate::merge::{ConflictMap, Endpoint, GraphViolation, MergeConflict};

const KIND_CELL: u8 = 0;
const KIND_GRAPH: u8 = 1;

const MAP_SCHEMA: u8 = 0;
const MAP_NODES: u8 = 1;
const MAP_EDGES: u8 = 2;

fn map_tag(map: ConflictMap) -> u8 {
    match map {
        ConflictMap::Schema => MAP_SCHEMA,
        ConflictMap::Nodes => MAP_NODES,
        ConflictMap::Edges => MAP_EDGES,
    }
}

fn map_from_tag(tag: u8) -> Option<ConflictMap> {
    match tag {
        MAP_SCHEMA => Some(ConflictMap::Schema),
        MAP_NODES => Some(ConflictMap::Nodes),
        MAP_EDGES => Some(ConflictMap::Edges),
        _ => None,
    }
}

/// One outstanding conflict of a merge in progress, as reported by
/// `Repository::conflicts` (spec §6/§7: conflicts are data).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceConflict {
    /// A cell conflict: the key in `map` was edited incompatibly on both
    /// sides. Read back from the persisted map; resolvable by picking a side
    /// (its values are re-derived from the ours/theirs manifests).
    Cell {
        /// Which working map the key belongs to.
        map: ConflictMap,
        /// The conflicted key (encoded).
        key: Vec<u8>,
        /// The conflicted property (ADR-0035, cell-wise merge), or `None` for a
        /// whole-record conflict (a schema key, or a node/edge whose existence
        /// is disputed by delete-vs-modify).
        property: Option<String>,
    },
    /// A graph-level violation (dangling edge / constraint breach). Not read
    /// back from the persisted map — the map only carries advisory markers —
    /// but **re-derived live** from the workspace graph against the merge
    /// base (ADR-0058), so it appears whether the merge itself composed the
    /// violation or a later cell resolution did, and disappears as soon as a
    /// repair write fixes it. Resolved by ordinary writes, gated by
    /// completion re-validation (ADR-0041).
    Graph(GraphViolation),
}

/// The entries of a persisted `conflicts` map root: the cell conflicts (as
/// [`WorkspaceConflict::Cell`], in map order) and a count of the advisory
/// graph-violation markers. The markers' violation details are deliberately
/// not decoded — reporting re-derives them live (ADR-0058); the persisted
/// entries only record that the merge flagged the workspace.
pub(crate) struct PersistedEntries {
    /// The cell conflicts, in map order — always `WorkspaceConflict::Cell`.
    pub cells: Vec<WorkspaceConflict>,
    /// How many graph-violation marker entries the map holds.
    pub graph_markers: usize,
}

/// Which of a node's or relationship's properties a write named, and so which
/// of its property conflicts the write resolves (ADR-0088).
///
/// A conflicted property is missing from the merged record, so a record alone
/// cannot tell "removed on purpose" from "never mentioned". The writer says
/// which, through [`Transaction::resolve_node`] and
/// [`Transaction::resolve_edge`].
///
/// [`Transaction::resolve_node`]: crate::repo::Transaction::resolve_node
/// [`Transaction::resolve_edge`]: crate::repo::Transaction::resolve_edge
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamedProperties {
    /// Every property: the write replaced the whole property map.
    All,
    /// These properties, whether given a value or removed.
    Only(BTreeSet<String>),
}

impl NamedProperties {
    /// Names nothing yet.
    pub fn none() -> Self {
        NamedProperties::Only(BTreeSet::new())
    }

    /// Add one property.
    pub fn name(&mut self, property: impl Into<String>) {
        if let NamedProperties::Only(names) = self {
            names.insert(property.into());
        }
    }

    /// Add everything `other` names.
    pub fn extend(&mut self, other: &NamedProperties) {
        match (&mut *self, other) {
            (NamedProperties::All, _) => {}
            (_, NamedProperties::All) => *self = NamedProperties::All,
            (NamedProperties::Only(names), NamedProperties::Only(more)) => {
                names.extend(more.iter().cloned());
            }
        }
    }

    fn contains(&self, property: &str) -> bool {
        match self {
            NamedProperties::All => true,
            NamedProperties::Only(names) => names.contains(property),
        }
    }
}

/// What one save did to one key.
struct Written {
    /// The key itself was put or deleted, which settles a whole-record
    /// conflict (its existence, or a schema entry).
    record: bool,
    /// The properties the staged record carries a value for.
    carried: BTreeSet<String>,
    /// The properties the writer named, and `All` once the key was deleted.
    named: NamedProperties,
}

/// Every key a save writes, and which conflicts on it, if it has any, the save
/// resolves. Built from the staged operations before they are applied.
#[derive(Default)]
pub(crate) struct WrittenKeys(BTreeMap<(ConflictMap, Vec<u8>), Written>);

impl WrittenKeys {
    fn entry(&mut self, map: ConflictMap, key: &[u8]) -> &mut Written {
        self.0.entry((map, key.to_vec())).or_insert(Written {
            record: false,
            carried: BTreeSet::new(),
            named: NamedProperties::none(),
        })
    }

    /// Record the staged operations on one map, in order.
    pub(crate) fn add_ops(&mut self, map: ConflictMap, ops: &[BatchOp]) -> Result<(), GraphError> {
        for op in ops {
            match op {
                BatchOp::Put(key, value) => {
                    let carried = match map {
                        // Schema conflicts are whole-record only.
                        ConflictMap::Schema => BTreeSet::new(),
                        ConflictMap::Nodes => {
                            let record = NodeRecord::decode(value)?;
                            record.properties().keys().cloned().collect()
                        }
                        ConflictMap::Edges => {
                            let record = EdgeRecord::decode(value)?;
                            record.properties().keys().cloned().collect()
                        }
                    };
                    let written = self.entry(map, key);
                    written.record = true;
                    // The last put is the one that lands.
                    written.carried = carried;
                }
                BatchOp::Delete(key) => {
                    let written = self.entry(map, key);
                    written.record = true;
                    written.named = NamedProperties::All;
                }
            }
        }
        Ok(())
    }

    /// Record the properties a writer named on one key.
    pub(crate) fn add_named(&mut self, map: ConflictMap, key: &[u8], named: &NamedProperties) {
        self.entry(map, key).named.extend(named);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether this save resolves the conflict on `(map, key, property)`.
    fn resolves(&self, map: ConflictMap, key: Vec<u8>, property: Option<&str>) -> bool {
        self.0
            .get(&(map, key))
            .is_some_and(|written| match property {
                None => written.record,
                Some(name) => written.carried.contains(name) || written.named.contains(name),
            })
    }
}

/// Append a length-prefixed field, so a run of them cannot alias. Keys and
/// property names are bounded far below 4 GiB by the graph's own encodings; one
/// that is not is an error, because a truncated prefix would name another
/// conflict.
fn push_field(key: &mut Vec<u8>, bytes: &[u8]) -> Result<(), GraphError> {
    key.extend_from_slice(&field_length(bytes.len())?.to_be_bytes());
    key.extend_from_slice(bytes);
    Ok(())
}

/// A field's length as its prefix holds it.
fn field_length(len: usize) -> Result<u32, GraphError> {
    u32::try_from(len).map_err(|_| {
        GraphError::Prolly(ProllyError::KeyTooLong {
            len,
            max: acetone_prolly::MAX_KEY_LEN,
        })
    })
}

/// The `[KIND_CELL][map_tag][key_len][key]` prefix every conflict entry for a
/// `(map, key)` pair shares — a node/edge may carry several per-property
/// conflicts, each resolved on its own. The map key is
/// length-prefixed so the property suffix cannot alias into it.
fn cell_key_prefix(map: ConflictMap, key: &[u8]) -> Result<Vec<u8>, GraphError> {
    let mut prefix = Vec::with_capacity(2 + 4 + key.len());
    prefix.push(KIND_CELL);
    prefix.push(map_tag(map));
    push_field(&mut prefix, key)?;
    Ok(prefix)
}

/// The persisted-map entry key for one conflict.
fn entry_key(conflict: &MergeConflict) -> Result<Vec<u8>, GraphError> {
    Ok(match conflict {
        MergeConflict::Cell(cell) => {
            // `[…prefix…][prop_present:u8][if present: len-prefixed property]`,
            // so all of a key's per-property conflicts sort together after the
            // shared prefix and none aliases another.
            let mut key = cell_key_prefix(cell.map, &cell.key)?;
            match &cell.property {
                Some(property) => {
                    key.push(1);
                    push_field(&mut key, property.as_bytes())?;
                }
                None => key.push(0),
            }
            key
        }
        MergeConflict::Graph(violation) => {
            // Every distinguishing field is length-prefixed so distinct
            // violations never alias to the same entry key (e.g. an edge with
            // *both* endpoints missing yields two DanglingEdge violations that
            // must stay separate). Decode only recovers the kind, so the
            // fields need not be parseable back — only unique.
            let mut key = vec![KIND_GRAPH];
            match violation {
                GraphViolation::DanglingEdge { edge, role, .. } => {
                    key.push(0);
                    key.push(match role {
                        Endpoint::Src => 0,
                        Endpoint::Dst => 1,
                    });
                    push_field(&mut key, edge)?;
                }
                GraphViolation::MissingRequired { node, property } => {
                    key.push(1);
                    push_field(&mut key, property.as_bytes())?;
                    push_field(&mut key, node)?;
                }
                GraphViolation::WrongType {
                    node,
                    property,
                    declared,
                    ..
                } => {
                    key.push(3);
                    push_field(&mut key, property.as_bytes())?;
                    // The declared type distinguishes two violations on the
                    // same (node, property) across a retyping merge; `actual`
                    // is a function of the stored value, so it adds nothing.
                    push_field(&mut key, declared.as_str().as_bytes())?;
                    push_field(&mut key, node)?;
                }
                GraphViolation::EdgeWrongType {
                    edge,
                    property,
                    declared,
                    ..
                } => {
                    // 4: the edge counterpart of WrongType's 3 — same
                    // (property, declared) discrimination, edge key last
                    // (acetone-7qw.12).
                    key.push(4);
                    push_field(&mut key, property.as_bytes())?;
                    push_field(&mut key, declared.as_str().as_bytes())?;
                    push_field(&mut key, edge)?;
                }
                GraphViolation::StaleDiscriminator { edge, declared, .. } => {
                    // 5: a relationship written under a different
                    // discriminator from the merged one (acetone-7qw.26,
                    // ADR-0082). The declared discriminator (presence byte,
                    // then name) distinguishes the same edge across two
                    // merges; `minted` is a function of the sides, so it
                    // adds nothing. A marker only, like every graph entry:
                    // older readers see `KIND_GRAPH` and never decode the
                    // tag, so it needs no new `format_version`.
                    key.push(5);
                    match declared {
                        Some(name) => {
                            key.push(1);
                            push_field(&mut key, name.as_bytes())?;
                        }
                        None => key.push(0),
                    }
                    push_field(&mut key, edge)?;
                }
                GraphViolation::StaleKey { node, declared, .. } => {
                    // 6: a node written under a different key declaration
                    // from the merged one (ADR-0096). Shaped like tag 5, and
                    // a marker only, so it needs no new `format_version`.
                    key.push(6);
                    match declared {
                        Some(names) => {
                            key.push(1);
                            push_field(&mut key, &(names.len() as u64).to_be_bytes())?;
                            for name in names {
                                push_field(&mut key, name.as_bytes())?;
                            }
                        }
                        None => key.push(0),
                    }
                    push_field(&mut key, node)?;
                }
                GraphViolation::UndeclaredType { edge } => {
                    // 7: a relationship whose type the merge left undeclared
                    // (ADR-0131). A marker only: `format_version` is unchanged.
                    key.push(7);
                    push_field(&mut key, edge)?;
                }
                GraphViolation::UniqueViolation {
                    label,
                    property,
                    value,
                    ..
                } => {
                    key.push(2);
                    push_field(&mut key, label.as_bytes())?;
                    push_field(&mut key, property.as_bytes())?;
                    push_field(&mut key, value)?;
                }
            }
            key
        }
    })
}

/// Read a big-endian `u32` length prefix and the field it introduces from
/// `bytes` at `pos`, advancing `pos` past both.
fn read_field<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len_end = pos.checked_add(4)?;
    let len = u32::from_be_bytes(bytes.get(*pos..len_end)?.try_into().ok()?) as usize;
    let field_end = len_end.checked_add(len)?;
    let field = bytes.get(len_end..field_end)?;
    *pos = field_end;
    Some(field)
}

/// Decode a persisted-map entry key: a cell conflict decodes fully; a
/// graph-violation entry is an advisory marker (`None` — its violation is
/// re-derived live, not decoded; see [`PersistedEntries`]).
pub(crate) fn decode_entry(key: &[u8]) -> Result<Option<WorkspaceConflict>, GraphError> {
    let invalid = || GraphError::CorruptConflicts {
        reason: "conflicts-map entry key is malformed",
    };
    match key.first().copied() {
        Some(KIND_CELL) => {
            let tag = *key.get(1).ok_or_else(invalid)?;
            let map = map_from_tag(tag).ok_or_else(invalid)?;
            let mut pos = 2;
            let map_key = read_field(key, &mut pos).ok_or_else(invalid)?.to_vec();
            let property = match key.get(pos).copied().ok_or_else(invalid)? {
                0 => None,
                1 => {
                    pos += 1;
                    let bytes = read_field(key, &mut pos).ok_or_else(invalid)?;
                    Some(String::from_utf8(bytes.to_vec()).map_err(|_| invalid())?)
                }
                _ => return Err(invalid()),
            };
            Ok(Some(WorkspaceConflict::Cell {
                map,
                key: map_key,
                property,
            }))
        }
        Some(KIND_GRAPH) => Ok(None),
        _ => Err(invalid()),
    }
}

/// Build the `conflicts` prolly map for a merge's conflicts. The values are
/// empty; the entry keys carry the whole record (see the module docs).
pub fn build_conflicts_map<S: ChunkStore>(
    store: &S,
    params: ChunkParams,
    conflicts: &[MergeConflict],
) -> Result<Root, GraphError> {
    let ops: Vec<BatchOp> = conflicts
        .iter()
        .map(|c| Ok(BatchOp::Put(entry_key(c)?, Vec::new())))
        .collect::<Result<_, GraphError>>()?;
    let base = empty(store, params)?;
    Ok(apply_batch(store, &base, ops)?)
}

/// Clear the cell-conflict entries that `written` resolves (spec §6,
/// acetone-14c.4c). A single node/edge may carry several per-property conflicts
/// (ADR-0035); a write clears only those on properties it names or carries a
/// value for, so the others stay outstanding (ADR-0088). A whole-record
/// conflict clears when its key is written or deleted. Returns the reduced
/// root, or `None` when no conflicts remain (the merge is fully resolved).
pub(crate) fn clear_written<S: ChunkStore>(
    store: &S,
    root: &Root,
    written: &WrittenKeys,
) -> Result<Option<Root>, GraphError> {
    let mut ops: Vec<BatchOp> = Vec::new();
    for item in scan(store, root, ..)? {
        let (entry, _) = item?;
        if let Some(WorkspaceConflict::Cell { map, key, property }) = decode_entry(&entry)?
            && written.resolves(map, key, property.as_deref())
        {
            ops.push(BatchOp::Delete(entry.to_vec()));
        }
    }
    let reduced = apply_batch(store, root, ops)?;
    // Any entries left?
    match scan(store, &reduced, ..)?.next() {
        None => Ok(None),
        Some(_) => Ok(Some(reduced)),
    }
}

/// Read a `conflicts` map root back: the cell conflicts in the map's key
/// order (deterministic) plus the count of graph-violation markers.
pub(crate) fn read_entries<S: ChunkStore>(
    store: &S,
    root: &Root,
) -> Result<PersistedEntries, GraphError> {
    let mut cells = Vec::new();
    let mut graph_markers = 0;
    for item in scan(store, root, ..)? {
        let (key, _) = item?;
        match decode_entry(&key)? {
            Some(cell) => cells.push(cell),
            None => graph_markers += 1,
        }
    }
    Ok(PersistedEntries {
        cells,
        graph_markers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry_key(conflict: &MergeConflict) -> Vec<u8> {
        super::entry_key(conflict).expect("short fields")
    }

    /// Truncated to 32 bits, a field of 4 GiB and 3 bytes would claim to be 3
    /// bytes long and so name another conflict.
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn a_field_too_long_for_its_prefix_is_an_error() {
        assert_eq!(field_length(u32::MAX as usize).expect("fits"), u32::MAX);
        let err = field_length(u32::MAX as usize + 4).expect_err("too long");
        assert!(
            matches!(err, GraphError::Prolly(ProllyError::KeyTooLong { .. })),
            "{err:?}"
        );
    }
    use crate::merge::CellConflict;

    /// Distinct violations that share a primary entity must not collide on
    /// their entry key (M1 regression): an edge with both endpoints missing
    /// yields a Src and a Dst DanglingEdge on the same edge.
    #[test]
    fn distinct_graph_violations_get_distinct_entry_keys() {
        let src = MergeConflict::Graph(GraphViolation::DanglingEdge {
            edge: vec![1, 2, 3],
            endpoint: vec![9],
            role: Endpoint::Src,
        });
        let dst = MergeConflict::Graph(GraphViolation::DanglingEdge {
            edge: vec![1, 2, 3],
            endpoint: vec![8],
            role: Endpoint::Dst,
        });
        assert_ne!(entry_key(&src), entry_key(&dst));

        // Two missing-required properties on one node stay distinct.
        let a = MergeConflict::Graph(GraphViolation::MissingRequired {
            node: vec![7],
            property: "email".into(),
        });
        let b = MergeConflict::Graph(GraphViolation::MissingRequired {
            node: vec![7],
            property: "name".into(),
        });
        assert_ne!(entry_key(&a), entry_key(&b));

        // One relationship can be stale and undeclared across two merges, so
        // the tags must differ.
        let undeclared = MergeConflict::Graph(GraphViolation::UndeclaredType {
            edge: vec![1, 2, 3],
        });
        let undeclared = entry_key(&undeclared);
        assert_eq!(undeclared, [KIND_GRAPH, 7, 0, 0, 0, 3, 1, 2, 3]);

        // Stale keys differ by the declared key, however its names split.
        let stale = |declared: Option<&[&str]>| {
            entry_key(&MergeConflict::Graph(GraphViolation::StaleKey {
                node: vec![7],
                declared: declared.map(|names| names.iter().map(|n| (*n).to_owned()).collect()),
                minted: None,
            }))
        };
        let keys = [
            stale(None),
            stale(Some(&["ab"])),
            stale(Some(&["a", "b"])),
            stale(Some(&["b", "a"])),
        ];
        let distinct: std::collections::BTreeSet<_> = keys.iter().collect();
        assert_eq!(distinct.len(), keys.len());
    }

    /// A cell conflict and a graph violation on the same key stay distinct,
    /// and cell keys across maps do not alias.
    #[test]
    fn cell_and_graph_keys_do_not_alias() {
        let cell = MergeConflict::Cell(CellConflict {
            map: ConflictMap::Nodes,
            key: vec![1, 2],
            property: None,
            base: None,
            ours: None,
            theirs: None,
        });
        let node_missing = MergeConflict::Graph(GraphViolation::MissingRequired {
            node: vec![1, 2],
            property: "x".into(),
        });
        assert_ne!(entry_key(&cell), entry_key(&node_missing));

        let schema_cell = MergeConflict::Cell(CellConflict {
            map: ConflictMap::Schema,
            key: vec![1, 2],
            property: None,
            base: None,
            ours: None,
            theirs: None,
        });
        assert_ne!(entry_key(&cell), entry_key(&schema_cell));
    }

    /// Per-property conflicts on one node round-trip through the entry key, and
    /// stay distinct from each other and from a whole-record conflict on the
    /// same key. A key-prefix collision here would let one property's
    /// resolution silently clear another's.
    #[test]
    fn per_property_cell_entries_are_distinct_and_decode() {
        let key = vec![7, 7];
        let owner = MergeConflict::Cell(CellConflict {
            map: ConflictMap::Nodes,
            key: key.clone(),
            property: Some("owner".into()),
            base: None,
            ours: None,
            theirs: None,
        });
        let os = MergeConflict::Cell(CellConflict {
            map: ConflictMap::Nodes,
            key: key.clone(),
            property: Some("os".into()),
            base: None,
            ours: None,
            theirs: None,
        });
        let whole = MergeConflict::Cell(CellConflict {
            map: ConflictMap::Nodes,
            key: key.clone(),
            property: None,
            base: None,
            ours: None,
            theirs: None,
        });
        assert_ne!(entry_key(&owner), entry_key(&os));
        assert_ne!(entry_key(&owner), entry_key(&whole));

        assert_eq!(
            decode_entry(&entry_key(&owner)).unwrap(),
            Some(WorkspaceConflict::Cell {
                map: ConflictMap::Nodes,
                key: key.clone(),
                property: Some("owner".into()),
            })
        );
        assert_eq!(
            decode_entry(&entry_key(&whole)).unwrap(),
            Some(WorkspaceConflict::Cell {
                map: ConflictMap::Nodes,
                key,
                property: None,
            })
        );
    }

    /// A property name whose bytes end in a length-prefix-shaped run must not
    /// alias a different (key, property) split — the length-prefixed map key
    /// pins the boundary.
    #[test]
    fn key_and_property_boundary_is_unambiguous() {
        let a = MergeConflict::Cell(CellConflict {
            map: ConflictMap::Nodes,
            key: vec![1],
            property: Some("ab".into()),
            base: None,
            ours: None,
            theirs: None,
        });
        let b = MergeConflict::Cell(CellConflict {
            map: ConflictMap::Nodes,
            key: vec![1, b'a'],
            property: Some("b".into()),
            base: None,
            ours: None,
            theirs: None,
        });
        assert_ne!(entry_key(&a), entry_key(&b));
        assert_eq!(
            decode_entry(&entry_key(&a)).unwrap(),
            Some(WorkspaceConflict::Cell {
                map: ConflictMap::Nodes,
                key: vec![1],
                property: Some("ab".into()),
            })
        );
    }
}
