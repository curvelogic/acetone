//! Graph-level three-way merge (spec §7, shaping Decision 4; Phase 4,
//! acetone-14c.2, acetone-14c.3).
//!
//! [`merge_manifests`] is the pure, deterministic core. It three-way-merges
//! the `schema`, `nodes` and `edges_fwd` maps of two versions against their
//! common base via the prolly three-way merge ([`acetone_prolly::merge`]),
//! whose result depends only on the three maps' contents — Load-Bearing
//! Invariant #4 (merge determinism). Conflicts are **data**, not errors
//! (ADR-0007): a conflicted key is absent from the merged map and reported
//! in the outcome.
//!
//! `edges_rev` is a **derived** map (Invariant #5), so it is not merged
//! independently — it is rebuilt from the merged `edges_fwd`, guaranteeing
//! forward/reverse symmetry no matter how the two sides diverged.
//!
//! A map-clean merge is then **graph-validated** (acetone-14c.3, ADR-0016):
//! independently merging each map can still produce a referentially- or
//! constraint-invalid graph — e.g. one side adds an edge while the other
//! deletes its endpoint (dangling edge), or two sides add nodes that collide
//! on a UNIQUE property. [`validate_merged`] re-checks referential integrity
//! and schema constraints over the keys the merge changed and surfaces any
//! breach as a [`GraphViolation`] conflict. Validation is a pure function of
//! the base, the two sides and the merged manifests, so it stays
//! deterministic.
//!
//! The commit-graph wrapper ([`crate::repo::Repository::merge`]) resolves
//! the merge base and turns a clean result into a two-parent merge commit;
//! persisting the conflicts map and `resolve` arrive with acetone-14c.4.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Bound;

use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::manifest::{LabelMap, Manifest, MapRoot};
use acetone_model::records::{EdgeRecord, NodeRecord, RecordEncodeError};
use acetone_model::schema::{LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_model::values::encode_value;
use acetone_prolly::{
    BatchOp, ChunkParams, ProllyError, Root, apply_batch, diff as prolly_diff, empty, get,
    merge as prolly_merge, scan,
};
use acetone_store::{Bytes, ChunkStore, Hash};

use crate::cell_merge::{PropertyConflict, merge_edge_record_over, merge_node_record_over};
use crate::constraints::{Checker, ConstraintViolation, Definitions};
use crate::error::GraphError;
use crate::merge_base::{Dispute, MergeBase};

/// The outcome of the commit-graph merge wrapper
/// ([`crate::repo::Repository::merge`]) — the four ways merging one version
/// into the current branch can resolve.
#[derive(Debug)]
pub enum MergeOutcome {
    /// The version to merge was already an ancestor of the current branch
    /// (including equal): nothing changed.
    AlreadyUpToDate,
    /// The current branch was an ancestor of the version to merge, so it
    /// fast-forwarded — no merge commit was created. Carries the new head.
    FastForward(Hash),
    /// A genuine three-way merge that resolved cleanly: a two-parent merge
    /// commit was written and the branch advanced to it. Carries the merge
    /// commit's address.
    Merged(Hash),
    /// The merge conflicted; no commit was written. Both conflict kinds enter
    /// merge-in-progress (ADR-0041): the conflicts are persisted and
    /// MERGE_HEAD is set. **Cell** conflicts resolve by picking a side
    /// (`resolve --all-ours|--all-theirs`) or writing the key; **graph-level**
    /// violations resolve by repairing the graph with ordinary writes, gated
    /// by completion re-validation at `commit`. Carries the conflicts in
    /// category-then-key order.
    Conflicts(Vec<MergeConflict>),
}

/// Which graph map a cell-level conflict arose in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConflictMap {
    /// The schema map.
    Schema,
    /// The nodes map.
    Nodes,
    /// The forward edges map.
    Edges,
}

impl ConflictMap {
    /// This map in `manifest`.
    pub(crate) fn of(self, manifest: &Manifest) -> &MapRoot {
        match self {
            ConflictMap::Schema => &manifest.schema,
            ConflictMap::Nodes => &manifest.nodes,
            ConflictMap::Edges => &manifest.edges_fwd,
        }
    }
}

/// One key that changed incompatibly on both sides — a cell-level conflict.
/// The raw encoded key and the three side values are preserved so the
/// resolution machinery (acetone-14c.4) can render and resolve it.
///
/// For a node or edge modified on both branches, the clash is refined to the
/// **property** level (ADR-0035, cell-wise merge): `property` names the single
/// property that diverged, and `base`/`ours`/`theirs` hold that property's
/// canonical value on each side (absent when the side lacks it). A whole-record
/// conflict — a schema-map key, or a node/edge deleted on one side and modified
/// on the other (its very existence disputed) — has `property == None` and the
/// three fields hold the whole record's bytes.
///
/// Where the two sides have several common ancestors, and those disagree on
/// what is in conflict, `base` is `None` whatever each of them holds. A node
/// whose existence they disagree on is then a whole-record conflict also when
/// both sides have it, with different labels (ADR-0107).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellConflict {
    /// Which map the key belongs to.
    pub map: ConflictMap,
    /// The conflicted key (encoded), whose merged record is either partial
    /// (auto-merged properties only) or, for a whole-record conflict, absent.
    pub key: Vec<u8>,
    /// The conflicted property name, or `None` for a whole-record conflict.
    pub property: Option<String>,
    /// The value in the merge base, if present, and if its ancestors agree.
    pub base: Option<Vec<u8>>,
    /// The value in `ours`, if present.
    pub ours: Option<Vec<u8>>,
    /// The value in `theirs`, if present.
    pub theirs: Option<Vec<u8>>,
}

/// Which endpoint of a forward edge a [`GraphViolation::DanglingEdge`] names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endpoint {
    /// The source (tail) node.
    Src,
    /// The destination (head) node.
    Dst,
}

impl Endpoint {
    /// The human-readable role name ("source" / "destination").
    pub fn role_name(self) -> &'static str {
        match self {
            Endpoint::Src => "source",
            Endpoint::Dst => "destination",
        }
    }
}

/// A graph-level violation introduced by an otherwise map-clean merge —
/// broken referential integrity or a breached schema constraint (spec §7,
/// acetone-14c.3). Surfaced as a conflict (data), never an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphViolation {
    /// A forward edge whose `endpoint` node is absent from the merged graph:
    /// one side kept or added the edge while the other deleted the endpoint.
    DanglingEdge {
        /// The dangling forward edge key (encoded).
        edge: Vec<u8>,
        /// The absent endpoint's node key (encoded).
        endpoint: Vec<u8>,
        /// Which end of the edge is absent.
        role: Endpoint,
    },
    /// A merged node lacks a property that a label it bears requires (an
    /// existence constraint, spec §2).
    MissingRequired {
        /// The offending node's key (encoded).
        node: Vec<u8>,
        /// The required property that is absent.
        property: String,
    },
    /// A merged node holds a value contradicting the type a label it bears
    /// declares for that property (spec §2, ADR-0066). Either side may have
    /// been legal alone: one branch retypes a property, the other writes a
    /// value of the old type, and only the merged state breaches.
    WrongType {
        /// The offending node's key (encoded).
        node: Vec<u8>,
        /// The mistyped property.
        property: String,
        /// The type the merged schema declares.
        declared: PropertyType,
        /// The type the merged value actually has.
        actual: PropertyType,
    },
    /// A merged edge holds a value contradicting the type its relationship
    /// type declares for that property (spec §2; acetone-7qw.12 — the edge
    /// counterpart of `WrongType`, same either-side-legal merge story).
    EdgeWrongType {
        /// The offending forward edge key (encoded).
        edge: Vec<u8>,
        /// The mistyped property.
        property: String,
        /// The type the merged schema declares.
        declared: PropertyType,
        /// The type the merged value actually has.
        actual: PropertyType,
    },
    /// A merged edge written under a different relationship-type
    /// discriminator from the one the merged schema declares for its type
    /// (acetone-7qw.26, ADR-0082). One branch changed the discriminator
    /// while it had no edges of the type — legal, `check_rel_disc_stability`
    /// — and the other branch wrote edges under the old declaration; only
    /// the merged state pairs them. Left alone, the edge's key would be read
    /// under the wrong declaration: a `Null`-keyed edge's record value
    /// under a newly declared name is shadowed on read and erased on the
    /// next write, and a renamed discriminator silently reinterprets the
    /// key's value.
    StaleDiscriminator {
        /// The offending forward edge key (encoded).
        edge: Vec<u8>,
        /// The discriminator the merged schema declares for the edge's type
        /// (`None`: none — the merge wiped it, or the type is undeclared).
        declared: Option<String>,
        /// The discriminator the edge was written under (`None`: none).
        minted: Option<String>,
    },
    /// A merged node written under a different key declaration from the one
    /// the merged schema holds for its label (ADR-0096), the node counterpart
    /// of `StaleDiscriminator`. One branch declared, changed or dropped the key
    /// while it had no such node, which is legal, and the other branch wrote
    /// the node under the old declaration. Left alone, its key values would be
    /// read as other properties, or as none.
    StaleKey {
        /// The offending node's key (encoded).
        node: Vec<u8>,
        /// The key the merged schema declares for the node's label (`None`:
        /// the merge dropped the declaration).
        declared: Option<Vec<String>>,
        /// The key the node was written under (`None`: its label was not
        /// declared).
        minted: Option<Vec<String>>,
    },
    /// A merged edge of a type that the merged schema does not declare, though
    /// the side it came from did (ADR-0131). One branch renamed the type, which
    /// removes the old declaration, and the other wrote the edge under the old
    /// name. Left alone, no pattern could name its type.
    UndeclaredType {
        /// The offending forward edge key (encoded).
        edge: Vec<u8>,
    },
    /// Two or more merged nodes of `label` share a value for a UNIQUE
    /// property (spec §2). `nodes` are the colliding node keys (encoded),
    /// in key order.
    UniqueViolation {
        /// The label the constraint is declared on.
        label: String,
        /// The UNIQUE property whose value collides.
        property: String,
        /// The shared value (canonical encoding).
        value: Vec<u8>,
        /// The colliding nodes' keys (encoded), in key order.
        nodes: Vec<Vec<u8>>,
    },
}

impl GraphViolation {
    /// A breach that the shared constraint check found, as a merge stores it:
    /// `None` for one that a merge reports in its own way.
    fn of_constraint(violation: ConstraintViolation) -> Result<Option<Self>, GraphError> {
        Ok(Some(match violation {
            ConstraintViolation::MissingRequired { node, property, .. } => {
                GraphViolation::MissingRequired {
                    node: node.encode()?,
                    property,
                }
            }
            ConstraintViolation::WrongType {
                node,
                property,
                declared,
                actual,
                ..
            } => GraphViolation::WrongType {
                node: node.encode()?,
                property,
                declared,
                actual,
            },
            ConstraintViolation::RelWrongType {
                edge,
                property,
                declared,
                actual,
            } => GraphViolation::EdgeWrongType {
                edge: edge.encode_fwd()?,
                property,
                declared,
                actual,
            },
            // `StaleDiscriminator`.
            ConstraintViolation::MissingDiscriminator { .. } => return Ok(None),
            ConstraintViolation::Unique {
                label,
                property,
                value,
                nodes,
            } => GraphViolation::UniqueViolation {
                label,
                property,
                value: encode_value(&value).map_err(RecordEncodeError::from)?,
                nodes: nodes
                    .iter()
                    .map(NodeKey::encode)
                    .collect::<Result<_, _>>()?,
            },
        }))
    }
}

/// Render an encoded node key for a violation message, falling back to hex
/// when it does not decode (a corrupt or hostile map must not panic the
/// display path). Decoded keys render escaped via [`acetone_model::display`],
/// so attacker-writable labels cannot inject terminal control sequences.
fn display_node_key(key: &[u8]) -> String {
    match NodeKey::decode(key) {
        Ok(k) => acetone_model::display::format_node_key(&k),
        Err(_) => hex_bytes(key),
    }
}

/// Render an encoded forward edge key, falling back to hex (see
/// [`display_node_key`]).
fn display_edge_key(key: &[u8]) -> String {
    match EdgeKey::decode_fwd(key) {
        Ok(k) => acetone_model::display::format_edge_key(&k),
        Err(_) => hex_bytes(key),
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl std::fmt::Display for GraphViolation {
    /// One human-readable line naming the violation — shared by the CLI's
    /// merge report and [`crate::error::GraphError::MergeViolations`], so the
    /// completion refusal names exactly what the merge report named
    /// (acetone-jm8). Labels, properties and keys are escaped via
    /// [`acetone_model::display`] (attacker-writable data never reaches a
    /// terminal raw).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use acetone_model::display::format_label;
        match self {
            GraphViolation::DanglingEdge {
                edge,
                endpoint,
                role,
            } => {
                // The endpoint may be absent because a side deleted it, or
                // because an added edge references a node that is not present —
                // "absent" covers both.
                write!(
                    f,
                    "dangling relationship {}: {} node {} is absent",
                    display_edge_key(edge),
                    role.role_name(),
                    display_node_key(endpoint)
                )
            }
            GraphViolation::WrongType {
                node,
                property,
                declared,
                actual,
            } => {
                write!(
                    f,
                    "node {} property {} is declared {} but the merged value is of type {}",
                    display_node_key(node),
                    format_label(property),
                    declared.as_str(),
                    actual.as_str()
                )
            }
            GraphViolation::MissingRequired { node, property } => {
                write!(
                    f,
                    "node {} is missing required property {}",
                    display_node_key(node),
                    format_label(property)
                )
            }
            GraphViolation::EdgeWrongType {
                edge,
                property,
                declared,
                actual,
            } => {
                write!(
                    f,
                    "relationship {} property {} is declared {} but the merged value is of type {}",
                    display_edge_key(edge),
                    format_label(property),
                    declared.as_str(),
                    actual.as_str()
                )
            }
            GraphViolation::StaleDiscriminator {
                edge,
                declared,
                minted,
            } => {
                let disc = |d: &Option<String>| match d {
                    Some(name) => format!("discriminator {}", format_label(name)),
                    None => "no discriminator".to_owned(),
                };
                write!(
                    f,
                    "relationship {} was written under {} but the merged schema declares {}",
                    display_edge_key(edge),
                    disc(minted),
                    disc(declared)
                )
            }
            GraphViolation::StaleKey {
                node,
                declared,
                minted,
            } => {
                let key = |k: &Option<Vec<String>>| match k {
                    Some(names) if !names.is_empty() => {
                        let names: Vec<String> = names.iter().map(|n| format_label(n)).collect();
                        format!("key ({})", names.join(", "))
                    }
                    _ => "no key".to_owned(),
                };
                let written_under = match minted {
                    Some(_) => key(minted),
                    None => "no declaration".to_owned(),
                };
                let had_key = minted.as_ref().is_some_and(|names| !names.is_empty());
                let way_on = match declared {
                    Some(names) if names.is_empty() && had_key => {
                        "delete it, or abort the merge and give the label that key again"
                    }
                    // Stored by the library under a label its branch did not declare.
                    Some(names) if names.is_empty() => {
                        "delete it, or abort the merge and declare the label with a key"
                    }
                    Some(_) => "delete it, and create it again once the merge is committed",
                    None => "declare the label again, or delete the node",
                };
                write!(
                    f,
                    "node {} was written under {} but the merged schema declares {}; {way_on}",
                    display_node_key(node),
                    written_under,
                    key(declared)
                )
            }
            GraphViolation::UndeclaredType { edge } => {
                let declare = match EdgeKey::decode_fwd(edge) {
                    Ok(k) => acetone_model::display::format_declare_rel_type(k.rtype()),
                    Err(_) => "acetone declare-rel-type".to_owned(),
                };
                write!(
                    f,
                    "relationship {} is of a type that the merged schema no longer declares; \
                     declare it again with `{declare}`, or delete the relationship",
                    display_edge_key(edge)
                )
            }
            GraphViolation::UniqueViolation {
                label,
                property,
                nodes,
                ..
            } => {
                let keys: Vec<String> = nodes.iter().map(|n| display_node_key(n)).collect();
                write!(
                    f,
                    "UNIQUE {}.{} shared by {} nodes: {}",
                    format_label(label),
                    format_label(property),
                    nodes.len(),
                    keys.join(", ")
                )
            }
        }
    }
}

/// One conflict surfaced by a merge: a cell-level clash (same key edited
/// incompatibly on both sides) or a graph-level violation introduced by an
/// otherwise map-clean merge. This is spec §7's structured conflict record —
/// "key and base/ours/theirs values, or a violation class for graph-level
/// conflicts". A single merge yields conflicts of one kind: cell conflicts
/// short-circuit before the merged graph exists to validate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeConflict {
    /// A cell-level conflict on one map key.
    Cell(CellConflict),
    /// A graph-level referential or constraint violation.
    Graph(GraphViolation),
}

/// The outcome of a graph-level three-way merge.
#[derive(Debug)]
pub enum ManifestMerge {
    /// A clean, graph-validated merge: the merged manifest, with `edges_rev`
    /// rebuilt from the merged forward map and no conflicts.
    Clean(Box<Manifest>),
    /// Conflicts (cell-level, or graph-level from post-merge validation).
    Conflicts {
        /// The partially-merged manifest: conflicted keys are absent (cell
        /// conflicts merge every non-conflicted key), or the graph-invalid
        /// merge (graph violations). Its `conflicts` field is `None`;
        /// populating the persisted conflicts map is the commit-graph
        /// wrapper's job (acetone-14c.4).
        merged: Box<Manifest>,
        /// The conflicts, in category-then-key order.
        conflicts: Vec<MergeConflict>,
    },
}

/// Three-way merge of graph manifests `ours` and `theirs` against their
/// common `base`. Deterministic and symmetric for a clean merge: the merged
/// roots depend only on the three inputs' contents, not on which side is
/// "ours" (Invariant #4). All three must share the repository's chunk
/// parameters; [`ProllyError::ParamsMismatch`] otherwise.
///
/// A map-clean result is then graph-validated ([`validate_merged`]); any
/// dangling edge or constraint breach the merge introduces demotes it to
/// [`ManifestMerge::Conflicts`] carrying [`GraphViolation`]s.
pub fn merge_manifests<S: ChunkStore>(
    store: &S,
    base: &Manifest,
    ours: &Manifest,
    theirs: &Manifest,
) -> Result<ManifestMerge, GraphError> {
    merge_over(store, &MergeBase::from(base.clone()), base, ours, theirs)
}

/// [`merge_manifests`] over a base that may be several ancestors merged
/// (ADR-0107). `valid` is one of them, a graph that was committed: what the
/// merge breaks is judged against it, because merged ancestors may themselves
/// break the rules.
pub(crate) fn merge_over<S: ChunkStore>(
    store: &S,
    base: &MergeBase,
    valid: &Manifest,
    ours: &Manifest,
    theirs: &Manifest,
) -> Result<ManifestMerge, GraphError> {
    let params = base.manifest.chunk_params;
    let MergedMaps {
        schema,
        nodes,
        edges_fwd,
        cells,
    } = merge_maps(store, base, ours, theirs, true)?;

    // `edges_rev` is derived: rebuild it from the merged forward map rather
    // than merging it, so forward and reverse can never diverge (Invariant
    // #5) — including on the cell-conflict path, where the conflicted edges
    // are absent from both maps.
    let edges_rev = rebuild_reverse(store, &edges_fwd, params)?;

    let mut merged = Manifest {
        chunk_params: params,
        schema: MapRoot::from_root(&schema),
        nodes: MapRoot::from_root(&nodes),
        edges_fwd: MapRoot::from_root(&edges_fwd),
        edges_rev: MapRoot::from_root(&edges_rev),
        indexes: Default::default(),
        conflicts: None,
        mistyped_labels: BTreeSet::new(),
        secondary_labels: LabelMap::Unrecorded,
    };
    // Secondary `indexes` are likewise derived (Invariant #5): rebuild them from
    // the merged schema + nodes, exactly as `edges_rev` is rebuilt from
    // `edges_fwd`, so a merge of any indexed repository is supported and the
    // index maps can never diverge from `nodes`. On the cell-conflict path the
    // merged `nodes` are partial (a property in conflict is absent from its
    // record, and a record in conflict as a whole from the map); the indexes rebuilt
    // here are consistent with that partial graph and are brought up to date
    // incrementally when the conflict is resolved (`save_in_place`).
    let entries = schema_entries(store, &schema)?;
    let sides = [ours, theirs];
    let stored = |name: &str, key: &[u8]| crate::sizes::has_index_entry(store, &sides, name, key);
    merged.indexes = crate::index::rebuild_all(store, &merged, &entries, Some(&stored))?;
    // And so are the map of secondary labels and the list of mistyped ones.
    let merged = crate::secondary::recorded(store, merged, None)?;

    // Cell conflicts short-circuit graph validation: the merged graph is
    // partial (what is in conflict is absent), so referential/constraint checks
    // would be over an incomplete graph. The partial manifest is returned so
    // the wrapper can persist the conflicts as a merge-in-progress workspace.
    if !cells.is_empty() {
        return Ok(ManifestMerge::Conflicts {
            merged: Box::new(merged),
            conflicts: cells.into_iter().map(MergeConflict::Cell).collect(),
        });
    }

    // Referential integrity and schema constraints can be broken by an
    // otherwise map-clean merge (acetone-14c.3); surface any breach as data.
    let violations = validate_merged(store, valid, ours, theirs, &merged)?;
    if !violations.is_empty() {
        return Ok(ManifestMerge::Conflicts {
            merged: Box::new(merged),
            conflicts: violations.into_iter().map(MergeConflict::Graph).collect(),
        });
    }

    Ok(ManifestMerge::Clean(Box::new(merged)))
}

/// Merge `theirs` into `ours`, both common ancestors of a later merge, for use
/// as its base (ADR-0107). `ours` may itself be ancestors merged before. What
/// they disagree on goes in the result's disputes. `valid` is a committed graph
/// both descend from.
pub(crate) fn merge_ancestors<S: ChunkStore>(
    store: &S,
    base: &MergeBase,
    valid: &Manifest,
    ours: &MergeBase,
    theirs: &Manifest,
) -> Result<MergeBase, GraphError> {
    // Not a graph that anyone keeps, so its sizes are not limited.
    let maps = merge_maps(store, base, &ours.manifest, theirs, false)?;
    let manifest = Manifest {
        schema: MapRoot::from_root(&maps.schema),
        nodes: MapRoot::from_root(&maps.nodes),
        edges_fwd: MapRoot::from_root(&maps.edges_fwd),
        // Not kept, so not worth the making.
        mistyped_labels: BTreeSet::new(),
        secondary_labels: LabelMap::Unrecorded,
        ..ours.manifest.clone()
    };
    // A dispute between earlier ancestors stands, whatever this one holds.
    let mut disputes = ours.disputes.clone();
    let mut schema_disputed = disputes.of(ConflictMap::Schema).next().is_some();
    for cell in maps.cells {
        schema_disputed |= cell.map == ConflictMap::Schema;
        match cell.property {
            Some(property) => disputes.add_property(cell.map, cell.key, property),
            None => disputes.add_record(cell.map, cell.key),
        }
    }
    for violation in validate_merged(store, valid, &ours.manifest, theirs, &manifest)? {
        // A declaration in dispute is missing from the merged schema, so every
        // record written under it would look stale. The dispute is about the
        // declaration, not about them.
        let stale = matches!(
            violation,
            GraphViolation::StaleKey { .. }
                | GraphViolation::StaleDiscriminator { .. }
                | GraphViolation::UndeclaredType { .. }
        );
        if !(stale && schema_disputed) {
            disputes.add_violation(violation);
        }
    }
    Ok(MergeBase { manifest, disputes })
}

/// The three maps a merge merges, with the clashes left out of them.
struct MergedMaps {
    schema: Root,
    nodes: Root,
    edges_fwd: Root,
    cells: Vec<CellConflict>,
}

/// `limited` refuses a record that is over the size limit once merged, and
/// larger than either side's.
fn merge_maps<S: ChunkStore>(
    store: &S,
    base: &MergeBase,
    ours: &Manifest,
    theirs: &Manifest,
    limited: bool,
) -> Result<MergedMaps, GraphError> {
    let params = base.manifest.chunk_params;
    // Chunk parameters are fixed per repository (spec §3.2); all three
    // manifests must agree. `to_root(params)` below stamps base's params
    // onto every side, which would defeat the prolly `ParamsMismatch`
    // guard, so check it here.
    if ours.chunk_params != params || theirs.chunk_params != params {
        return Err(ProllyError::ParamsMismatch.into());
    }
    let mut cells = Vec::new();
    let mut merge = |map| merge_one(store, map, base, ours, theirs, limited, &mut cells);
    let schema = merge(ConflictMap::Schema)?;
    let nodes = merge(ConflictMap::Nodes)?;
    let edges_fwd = merge(ConflictMap::Edges)?;
    Ok(MergedMaps {
        schema,
        nodes,
        edges_fwd,
        cells,
    })
}

/// Three-way merge one map, appending any cell conflicts (tagged with `map`).
///
/// For the schema map a whole-record conflict is opaque (identity/definition,
/// not properties). For the `nodes` and `edges` maps a key modified on both
/// sides is refined **cell-wise** (ADR-0035): the base/ours/theirs records are
/// decoded and merged property-by-property. A key edited on *different*
/// properties auto-merges; the merged record — carrying the auto-merged
/// properties, with any conflicted ones omitted — is written back into the
/// merged root, and each divergent property becomes one per-property
/// [`CellConflict`]. A node/edge deleted on one side and modified on the other
/// stays a whole-record conflict (property `None`): its very existence is
/// disputed, so there is nothing to merge cell-wise.
///
/// Where the base's ancestors disagree on a key (ADR-0107), the prolly merge
/// cannot be relied on: it takes whichever side differs from what the base
/// happens to hold. Such a key is looked at again, and two sides that differ on
/// what is in dispute conflict.
fn merge_one<S: ChunkStore>(
    store: &S,
    map: ConflictMap,
    base: &MergeBase,
    ours: &Manifest,
    theirs: &Manifest,
    limited: bool,
    conflicts: &mut Vec<CellConflict>,
) -> Result<Root, GraphError> {
    let params = base.manifest.chunk_params;
    let base_root = map.of(&base.manifest).to_root(params)?;
    let ours_root = map.of(ours).to_root(params)?;
    let theirs_root = map.of(theirs).to_root(params)?;
    let outcome = prolly_merge(store, &base_root, &ours_root, &theirs_root)?;

    let mut clashes: BTreeMap<Vec<u8>, Clash<'_>> = BTreeMap::new();
    for c in outcome.conflicts {
        let clash = Clash {
            base: c.base,
            ours: c.ours,
            theirs: c.theirs,
            dispute: None,
        };
        clashes.insert(c.key.to_vec(), clash);
    }
    let mut ops: Vec<BatchOp> = Vec::new();
    for (key, dispute) in base.disputes.of(map) {
        if let Some(clash) = clashes.get_mut(key) {
            clash.dispute = Some(dispute);
            continue;
        }
        let ours = get(store, &ours_root, key)?;
        let theirs = get(store, &theirs_root, key)?;
        if ours == theirs {
            continue;
        }
        // The prolly merge took a side here. Take it out again: what is agreed
        // is put back below.
        ops.push(BatchOp::Delete(key.to_vec()));
        let clash = Clash {
            base: get(store, &base_root, key)?,
            ours,
            theirs,
            dispute: Some(dispute),
        };
        clashes.insert(key.to_vec(), clash);
    }

    for (key, clash) in clashes {
        // Nodes and edges on both sides: refine cell-wise. Auto-merged (and
        // partially-merged) records are written back to the merged root so the
        // merge-in-progress workspace holds the union of the two sides'
        // independent edits; conflicted properties are surfaced individually.
        if let Some(cells) = clash.merge_cells(map)? {
            // One that an earlier version stored may be larger, and the merge
            // may keep it, but not add to it.
            let sides = [&clash.ours, &clash.theirs].into_iter().flatten();
            let largest_side = sides.map(|side| side.len()).max().unwrap_or(0);
            if limited
                && cells.record.len() > largest_side
                && let Some(refusal) = crate::sizes::large_value(map, &key, &cells.record)?
            {
                return Err(refusal.into());
            }
            ops.push(BatchOp::Put(key.clone(), cells.record));
            for pc in cells.conflicts {
                conflicts.push(CellConflict {
                    map,
                    key: key.clone(),
                    property: Some(pc.property),
                    base: encode_opt_value(pc.base.as_ref())?,
                    ours: encode_opt_value(pc.ours.as_ref())?,
                    theirs: encode_opt_value(pc.theirs.as_ref())?,
                });
            }
            continue;
        }
        // A schema entry is an identity or a definition, not a bag of
        // independently-mergeable properties. Delete-vs-modify at the record
        // level: existence is disputed, so there is no per-property merge.
        let base = match clash.dispute {
            Some(Dispute::Record) => None,
            _ => clash.base,
        };
        conflicts.push(CellConflict {
            map,
            key,
            property: None,
            base: base.map(|b| b.to_vec()),
            ours: clash.ours.map(|b| b.to_vec()),
            theirs: clash.theirs.map(|b| b.to_vec()),
        });
    }
    let root = if ops.is_empty() {
        outcome.root
    } else {
        apply_batch(store, &outcome.root, ops)?
    };
    Ok(root)
}

/// A key that both sides changed, or that the base's ancestors disagree on.
struct Clash<'d> {
    base: Option<Bytes>,
    ours: Option<Bytes>,
    theirs: Option<Bytes>,
    dispute: Option<&'d Dispute>,
}

/// A record merged property by property: encoded, without the properties that
/// conflict, and those.
struct MergedCells {
    record: Vec<u8>,
    conflicts: Vec<PropertyConflict>,
}

impl Clash<'_> {
    /// Merge the record property by property. `None` if it can only be taken
    /// whole.
    fn merge_cells(&self, map: ConflictMap) -> Result<Option<MergedCells>, GraphError> {
        let (Some(ours), Some(theirs)) = (&self.ours, &self.theirs) else {
            return Ok(None);
        };
        // A missing base (both sides *added* the same key) merges against an
        // empty record, so their contents still fold together property-wise.
        match map {
            ConflictMap::Schema => Ok(None),
            ConflictMap::Nodes => {
                let base = match &self.base {
                    Some(b) => NodeRecord::decode(b)?,
                    None => NodeRecord::new(Vec::new(), BTreeMap::new()),
                };
                let ours = NodeRecord::decode(ours)?;
                let theirs = NodeRecord::decode(theirs)?;
                // Labels cannot conflict on their own, so where they are in
                // dispute the record is.
                if self.dispute == Some(&Dispute::Record)
                    && ours.secondary_labels() != theirs.secondary_labels()
                {
                    return Ok(None);
                }
                let (record, conflicts) =
                    merge_node_record_over(&base, self.dispute, &ours, &theirs)?;
                Ok(Some(MergedCells {
                    record: record.encode()?,
                    conflicts,
                }))
            }
            ConflictMap::Edges => {
                let base = match &self.base {
                    Some(b) => EdgeRecord::decode(b)?,
                    None => EdgeRecord::new(BTreeMap::new()),
                };
                let ours = EdgeRecord::decode(ours)?;
                let theirs = EdgeRecord::decode(theirs)?;
                let (record, conflicts) =
                    merge_edge_record_over(&base, self.dispute, &ours, &theirs)?;
                Ok(Some(MergedCells {
                    record: record.encode()?,
                    conflicts,
                }))
            }
        }
    }
}

/// Canonical-encode an optional property value for a [`CellConflict`] side.
fn encode_opt_value(value: Option<&acetone_model::Value>) -> Result<Option<Vec<u8>>, GraphError> {
    match value {
        Some(v) => Ok(Some(encode_value(v)?)),
        None => Ok(None),
    }
}

/// Rebuild the reverse edge map from a forward edge map: one key-only entry
/// per forward edge, re-encoded in reverse order. The reverse map mirrors
/// the forward map exactly (Invariant #5; the same relation `fsck` checks).
pub(crate) fn rebuild_reverse<S: ChunkStore>(
    store: &S,
    edges_fwd: &Root,
    params: ChunkParams,
) -> Result<Root, GraphError> {
    let mut ops = Vec::new();
    for item in scan(store, edges_fwd, ..)? {
        let (key, _) = item?;
        ops.push(BatchOp::Put(
            EdgeKey::decode_fwd(&key)?.encode_rev()?,
            Vec::new(),
        ));
    }
    let base = empty(store, params)?;
    Ok(apply_batch(store, &base, ops)?)
}

/// Validate a map-clean merged manifest against `base` (acetone-14c.3):
/// referential integrity (no dangling edges) and schema constraints
/// (existence, declared types, relationship discriminators, node keys, UNIQUE),
/// re-checked over the keys the merge changed. Returns the violations in
/// category order (dangling edges, then existence, then declared node types,
/// then declared relationship types, then stale discriminators, then stale
/// node keys, then UNIQUE), each category in key order — deterministic, so the
/// merge stays a pure function of its inputs (Invariant #4).
///
/// `ours` and `theirs` are the two merged sides. Only the discriminator and
/// node key checks read them: which declaration an edge or a node was written
/// under is a fact about the side that wrote it, not about the base or the
/// merged state (ADR-0082, ADR-0096).
///
/// Note the persisted conflicts map sorts `WrongType` *last* rather than
/// third: its entry-key tag is 3;
/// relationship type breaches carry tag 4, stale discriminators tag 5 and
/// stale node keys tag 6, assigned after UNIQUE's 2 so existing conflict keys
/// did not move. Both orders are deterministic, so Invariant #4 holds either
/// way, but `GraphError::MergeViolations` and
/// `CALL acetone.conflicts()` therefore list the same merge's categories in
/// different orders.
///
/// Only **merge-introduced** breaches are reported: a violation is attributed
/// to the merge when it arises from a key the merge changed (an added edge, a
/// deleted endpoint, an added/modified node) or a constraint the merge newly
/// tightened. A breach already present in `base` that neither side touched is
/// left alone — the merge did not cause it, and re-reporting it would attach
/// unrelated history to this merge.
///
/// Also called at merge **completion** (`Transaction::commit` while a merge is
/// in progress, acetone-mws / acetone-36y) to re-check the resolved graph
/// against the merge base before the two-parent commit lands: a resolution can
/// itself introduce a breach (a dangling edge, a resolve-to-delete of a
/// required property, a UNIQUE collision), which must be caught, not committed.
/// And called by `Repository::conflicts` (ADR-0058, acetone-jm8) once no cell
/// conflicts remain, so those same breaches are visible as structured conflict
/// data *before* completion refuses them.
pub(crate) fn validate_merged<S: ChunkStore>(
    store: &S,
    base: &Manifest,
    ours: &Manifest,
    theirs: &Manifest,
    merged: &Manifest,
) -> Result<Vec<GraphViolation>, GraphError> {
    let params = merged.chunk_params;
    let base_nodes = base.nodes.to_root(params)?;
    let merged_nodes = merged.nodes.to_root(params)?;
    let base_edges = base.edges_fwd.to_root(params)?;
    let merged_edges = merged.edges_fwd.to_root(params)?;

    // Node changes base -> merged: deletions (endpoints that may now dangle)
    // and additions/modifications (nodes to re-validate against constraints).
    let mut deleted_nodes: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut changed_nodes: BTreeSet<Vec<u8>> = BTreeSet::new();
    for entry in prolly_diff(store, &base_nodes, &merged_nodes)? {
        let entry = entry?;
        match (entry.before.is_some(), entry.after.is_some()) {
            (true, false) => {
                deleted_nodes.insert(entry.key.to_vec());
            }
            (_, true) => {
                changed_nodes.insert(entry.key.to_vec());
            }
            (false, false) => {}
        }
    }
    // Forward edges the merge added (may reference an absent endpoint) and
    // changed (added or modified — to re-validate declared types on).
    let mut added_edges: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut changed_edges: BTreeSet<Vec<u8>> = BTreeSet::new();
    for entry in prolly_diff(store, &base_edges, &merged_edges)? {
        let entry = entry?;
        if entry.after.is_some() {
            changed_edges.insert(entry.key.to_vec());
            if entry.before.is_none() {
                added_edges.insert(entry.key.to_vec());
            }
        }
    }

    let mut violations = Vec::new();

    // --- Referential integrity: dangling forward edges ---
    for item in scan(store, &merged_edges, ..)? {
        let (raw_key, _) = item?;
        let edge = EdgeKey::decode_fwd(&raw_key)?;
        let is_added = added_edges.contains(raw_key.as_ref());
        for role in [Endpoint::Src, Endpoint::Dst] {
            let endpoint = match role {
                Endpoint::Src => edge.src(),
                Endpoint::Dst => edge.dst(),
            };
            let endpoint_enc = endpoint.encode()?;
            if get(store, &merged_nodes, &endpoint_enc)?.is_none()
                && (is_added || deleted_nodes.contains(&endpoint_enc))
            {
                violations.push(GraphViolation::DanglingEdge {
                    edge: raw_key.to_vec(),
                    endpoint: endpoint_enc,
                    role,
                });
            }
        }
    }

    // --- Schema constraints ---
    //
    // The check a save does, with the merge as the change: what it changed is
    // what was written, and the base is what was declared before. The case only
    // a merge has is the one neither side can see alone: `ours` retypes `port`
    // to int while `theirs` writes `port: "8080"`.
    let entries = schema_entries(store, &merged.schema.to_root(params)?)?;
    let defs = Definitions::of(entries);
    let base_entries = schema_entries(store, &base.schema.to_root(params)?)?;
    let base_defs = Definitions::of(base_entries);
    let mut checker = Checker::new(&defs, Some(&base_defs));
    for item in scan(store, &merged_nodes, ..)? {
        let (raw_key, value) = item?;
        let key = NodeKey::decode(&raw_key)?;
        let changed = changed_nodes.contains(raw_key.as_ref());
        checker.node(&raw_key, &key, &NodeRecord::decode(&value)?, changed);
    }
    if defs.rel_types.values().any(|def| !def.types().is_empty()) {
        for item in scan(store, &merged_edges, ..)? {
            let (raw_key, value) = item?;
            let edge = EdgeKey::decode_fwd(&raw_key)?;
            let changed = changed_edges.contains(raw_key.as_ref());
            // A relationship that a side wrote under another discriminator is
            // `stale_discriminators`' business, below.
            checker.edge(&edge, &EdgeRecord::decode(&value)?, changed, false);
        }
    }
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for violation in checker.finish()? {
        // A conflict does not say which label of the node asks, so two labels
        // that ask the same make one conflict.
        let asks = match &violation {
            ConstraintViolation::MissingRequired { node, property, .. } => {
                Some((node.encode()?, property.clone(), None))
            }
            ConstraintViolation::WrongType {
                node,
                property,
                declared,
                ..
            } => Some((node.encode()?, property.clone(), Some(declared.as_str()))),
            _ => None,
        };
        if asks.is_none_or(|asks| seen.insert(asks)) {
            found.extend(GraphViolation::of_constraint(violation)?);
        }
    }
    let unique = found
        .iter()
        .position(|v| matches!(v, GraphViolation::UniqueViolation { .. }))
        .unwrap_or(found.len());
    let unique = found.split_off(unique);
    // Existence breaches come first, then the types; each stays in key order.
    let (missing, mistyped): (Vec<_>, Vec<_>) = found
        .into_iter()
        .partition(|v| matches!(v, GraphViolation::MissingRequired { .. }));
    violations.extend(missing.into_iter().chain(mistyped));

    // Relationship discriminators (acetone-7qw.26, ADR-0082) — the merge-time
    // mirror of `check_rel_disc_stability`.
    stale_discriminators(
        store,
        &defs.rel_types,
        ours,
        theirs,
        &merged_edges,
        &mut violations,
    )?;

    // Relationship types the merge left undeclared (ADR-0131).
    undeclared_types(
        store,
        &defs.rel_types,
        ours,
        theirs,
        &merged_edges,
        &mut violations,
    )?;

    // Node keys (ADR-0096): the merge-time mirror of `check_label_key_stability`.
    stale_keys(
        store,
        &defs.labels,
        base,
        ours,
        theirs,
        &merged_nodes,
        &mut violations,
    )?;

    violations.extend(unique);
    Ok(violations)
}

/// Report every merged edge written under a different discriminator from the
/// one the merged schema declares for its type (acetone-7qw.26, ADR-0082).
///
/// Every edge in a committed manifest was written under that manifest's
/// discriminator for its type: `check_rel_disc_stability` refuses to change a
/// discriminator while edges of the type exist. So the declaration an edge was
/// written under is its side's, and the merge is responsible exactly when a
/// side's discriminator for a type differs from the merged schema's — one
/// branch declared, renamed or dropped it while holding no edges of the type,
/// the other wrote edges under the old one. Every such side edge the merged
/// graph still holds is reported. Provenance, not key shape, is the test: a
/// `Null` key under a declared discriminator is detectable from the key
/// alone, but a renamed discriminator leaves values that look equally valid
/// under either name.
///
/// An undeclared type counts as declaring no discriminator. Edges the
/// workspace wrote during the merge are in neither side, and so are judged
/// only by the transaction checks that wrote them. Costs a schema read per
/// side and nothing more unless a side disagrees with the merged schema; then
/// one scan of that side's forward edges with a point lookup per edge of a
/// disagreeing type. Emitted in edge-key order, each edge once (`ours` first
/// should both sides disagree — which needs the workspace to have changed the
/// discriminator since, as a schema conflict blocks validation otherwise).
fn stale_discriminators<S: ChunkStore>(
    store: &S,
    merged_rel_types: &BTreeMap<String, RelTypeDef>,
    ours: &Manifest,
    theirs: &Manifest,
    merged_edges: &Root,
    violations: &mut Vec<GraphViolation>,
) -> Result<(), GraphError> {
    let merged_disc = |rtype: &str| {
        merged_rel_types
            .get(rtype)
            .and_then(|def| def.discriminator())
    };
    let mut stale: BTreeMap<Vec<u8>, GraphViolation> = BTreeMap::new();
    for side in [ours, theirs] {
        let params = side.chunk_params;
        let side_rel_types = rel_type_defs(store, &side.schema.to_root(params)?)?;
        // Types whose discriminator on this side differs from the merged
        // schema's, mapped to the side's discriminator. A type the merged
        // schema declares but the side does not counts too (side: none).
        let mut disagreeing: BTreeMap<&str, Option<&str>> = BTreeMap::new();
        for (name, def) in &side_rel_types {
            if def.discriminator() != merged_disc(name) {
                disagreeing.insert(name.as_str(), def.discriminator());
            }
        }
        for name in merged_rel_types.keys() {
            if !side_rel_types.contains_key(name) && merged_disc(name).is_some() {
                disagreeing.insert(name.as_str(), None);
            }
        }
        if disagreeing.is_empty() {
            continue;
        }
        for item in scan(store, &side.edges_fwd.to_root(params)?, ..)? {
            let (raw_key, _) = item?;
            let edge = EdgeKey::decode_fwd(&raw_key)?;
            let Some(minted) = disagreeing.get(edge.rtype()) else {
                continue;
            };
            if stale.contains_key(raw_key.as_ref()) || get(store, merged_edges, &raw_key)?.is_none()
            {
                continue;
            }
            stale.insert(
                raw_key.to_vec(),
                GraphViolation::StaleDiscriminator {
                    edge: raw_key.to_vec(),
                    declared: merged_disc(edge.rtype()).map(str::to_owned),
                    minted: minted.map(str::to_owned),
                },
            );
        }
    }
    violations.extend(stale.into_values());
    Ok(())
}

/// Report every merged edge whose type the side it came from declared and the
/// merged schema does not (ADR-0131).
///
/// An edge whose side did not declare its type either was undeclared before the
/// merge, which `fsck` reports. So was one that both sides hold, as the side that
/// dropped the declaration held it without one. One written under a discriminator is
/// `stale_discriminators`' business. Costs a schema read per side, and one scan
/// of a side's forward edges only when the merge dropped a type it declares.
/// Emitted in edge-key order, each edge once.
fn undeclared_types<S: ChunkStore>(
    store: &S,
    merged_rel_types: &BTreeMap<String, RelTypeDef>,
    ours: &Manifest,
    theirs: &Manifest,
    merged_edges: &Root,
    violations: &mut Vec<GraphViolation>,
) -> Result<(), GraphError> {
    let mut undeclared: BTreeSet<Vec<u8>> = BTreeSet::new();
    for (side, other) in [(ours, theirs), (theirs, ours)] {
        let side_types = rel_type_defs(store, &side.schema.to_root(side.chunk_params)?)?;
        let dropped: BTreeSet<&str> = side_types
            .iter()
            .filter(|(name, def)| {
                def.discriminator().is_none() && !merged_rel_types.contains_key(*name)
            })
            .map(|(name, _)| name.as_str())
            .collect();
        if dropped.is_empty() {
            continue;
        }
        let other_edges = other.edges_fwd.to_root(other.chunk_params)?;
        for item in scan(store, &side.edges_fwd.to_root(side.chunk_params)?, ..)? {
            let (raw_key, _) = item?;
            let edge = EdgeKey::decode_fwd(&raw_key)?;
            if dropped.contains(edge.rtype())
                && get(store, &other_edges, &raw_key)?.is_none()
                && get(store, merged_edges, &raw_key)?.is_some()
            {
                undeclared.insert(raw_key.to_vec());
            }
        }
    }
    violations.extend(
        undeclared
            .into_iter()
            .map(|edge| GraphViolation::UndeclaredType { edge }),
    );
    Ok(())
}

/// Report every merged node written under a different key declaration from the
/// one the merged schema holds for its label (ADR-0096).
///
/// The reasoning is `stale_discriminators`': a save refuses to change a key
/// while nodes of the label exist, so a node was written under its side's
/// declaration, and the merge is responsible exactly when that differs from the
/// merged schema's. Every such node the merged graph keeps is reported, with
/// two exceptions, where the save check of ADR-0094 judges instead and only a
/// node that contradicts the merged key is reported:
///
/// - The side did not declare the label. Its key values have no names yet, so
///   the merge is a first declaration over them.
/// - The base holds the node, and so does the other side, which has the merged
///   declaration. That side has already moved the node to the new key, as
///   far as it can be moved.
///
/// Costs a schema read per side and nothing more unless a side disagrees with
/// the merged schema; then one scan of that side's nodes of each such label.
/// Emitted in node-key order, each node once.
fn stale_keys<S: ChunkStore>(
    store: &S,
    merged_labels: &BTreeMap<String, LabelDef>,
    base: &Manifest,
    ours: &Manifest,
    theirs: &Manifest,
    merged_nodes: &Root,
    violations: &mut Vec<GraphViolation>,
) -> Result<(), GraphError> {
    let labels_of = |side: &Manifest| label_defs(store, &side.schema.to_root(side.chunk_params)?);
    let (our_labels, their_labels) = (labels_of(ours)?, labels_of(theirs)?);
    let key_in = |labels: &BTreeMap<String, LabelDef>, label: &str| {
        labels.get(label).map(|def| def.key().to_vec())
    };
    let base_nodes = base.nodes.to_root(base.chunk_params)?;
    let mut stale: BTreeMap<Vec<u8>, GraphViolation> = BTreeMap::new();
    for (side, side_labels, other, other_labels) in [
        (ours, &our_labels, theirs, &their_labels),
        (theirs, &their_labels, ours, &our_labels),
    ] {
        let side_nodes = side.nodes.to_root(side.chunk_params)?;
        let other_nodes = other.nodes.to_root(other.chunk_params)?;
        let names: BTreeSet<&String> = side_labels.keys().chain(merged_labels.keys()).collect();
        for label in names {
            let declared = key_in(merged_labels, label);
            let minted = key_in(side_labels, label);
            if declared == minted {
                continue;
            }
            let other_agrees = key_in(other_labels, label) == declared;
            let prefix = acetone_model::graph_keys::node_label_prefix(label);
            for item in scan(
                store,
                &side_nodes,
                (Bound::Included(prefix.as_slice()), Bound::Unbounded),
            )? {
                let (raw_key, _) = item?;
                if !raw_key.starts_with(&prefix) {
                    break;
                }
                if stale.contains_key(raw_key.as_ref()) {
                    continue;
                }
                let Some(record) = get(store, merged_nodes, &raw_key)? else {
                    continue;
                };
                let adopted = minted.is_none()
                    || (other_agrees
                        && get(store, &base_nodes, &raw_key)?.is_some()
                        && get(store, &other_nodes, &raw_key)?.is_some());
                if adopted {
                    let contradicts = match merged_labels.get(label) {
                        Some(def) => crate::constraints::key_contradiction(
                            &NodeKey::decode(&raw_key)?,
                            &NodeRecord::decode(&record)?,
                            def,
                        )
                        .is_some(),
                        None => false,
                    };
                    if !contradicts {
                        continue;
                    }
                }
                stale.insert(
                    raw_key.to_vec(),
                    GraphViolation::StaleKey {
                        node: raw_key.to_vec(),
                        declared: declared.clone(),
                        minted: minted.clone(),
                    },
                );
            }
        }
    }
    violations.extend(stale.into_values());
    Ok(())
}

/// Read the label definitions of a `schema` map root, keyed by label name.
/// Every schema entry in a schema map, decoded (labels, indexes, rel types) —
/// used to rebuild the derived index maps for a merged manifest.
pub(crate) fn schema_entries<S: ChunkStore>(
    store: &S,
    schema: &Root,
) -> Result<Vec<SchemaEntry>, GraphError> {
    let mut out = Vec::new();
    for item in scan(store, schema, ..)? {
        let (key, value) = item?;
        out.push(SchemaEntry::decode(&key, &value)?);
    }
    Ok(out)
}

/// The relationship-type definitions in a schema root (acetone-7qw.12).
fn rel_type_defs<S: ChunkStore>(
    store: &S,
    schema: &Root,
) -> Result<BTreeMap<String, RelTypeDef>, GraphError> {
    let mut rel_types = BTreeMap::new();
    for item in scan(store, schema, ..)? {
        let (key, value) = item?;
        if let SchemaEntry::RelType { name, def } = SchemaEntry::decode(&key, &value)? {
            rel_types.insert(name, def);
        }
    }
    Ok(rel_types)
}

fn label_defs<S: ChunkStore>(
    store: &S,
    schema: &Root,
) -> Result<BTreeMap<String, LabelDef>, GraphError> {
    let mut labels = BTreeMap::new();
    for item in scan(store, schema, ..)? {
        let (key, value) = item?;
        if let SchemaEntry::Label { name, def } = SchemaEntry::decode(&key, &value)? {
            labels.insert(name, def);
        }
    }
    Ok(labels)
}
