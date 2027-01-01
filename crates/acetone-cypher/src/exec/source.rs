//! The executor's view of a graph: provider-pluggable per spec §9's
//! virtual-element note. Implementations: [`MemoryGraph`] (tests, TCK
//! backend), [`GraphSnapshot`](crate::exec::GraphSnapshot) over records in
//! memory, [`StoreBackedSource`](crate::exec::StoreBackedSource) over the
//! store, and [`MutableGraph`](crate::exec::MutableGraph), the overlay that
//! write clauses change.

use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::rc::Rc;

use crate::ast::Direction;
use crate::exec::value::{EntityId, NodeValue, RelValue, Value};

/// Read access to one graph state. Object-safe; the executor holds
/// `&dyn GraphSource`.
pub trait GraphSource {
    /// Every node, in a stable order.
    fn all_nodes(&self) -> Vec<NodeValue>;

    /// Nodes carrying every one of `labels` (empty set = all nodes).
    fn nodes_by_labels(&self, labels: &[String]) -> Vec<NodeValue> {
        self.all_nodes()
            .into_iter()
            .filter(|node| labels.iter().all(|l| node.labels.contains(l)))
            .collect()
    }

    /// Hand `f` the nodes of [`Self::nodes_by_labels`], in that order, until
    /// it breaks. A source that can should read no further than that; the
    /// default reads them all first.
    fn visit_nodes(&self, labels: &[String], f: &mut dyn FnMut(NodeValue) -> ControlFlow<()>) {
        for node in self.nodes_by_labels(labels) {
            if f(node).is_break() {
                return;
            }
        }
    }

    /// Nodes an equality on the declared index `index_name` selects for
    /// the pinned `values` (one per indexed property, in the index's
    /// declared order — single or composite, ADR-0027). `None` means this
    /// source has no such
    /// index (or its index named so is over a *different property* — the
    /// hint may come from another version's catalogue, PR #206 review
    /// finding 4), so the caller falls back to a label scan; `Some` is a
    /// candidate superset the caller still filters. Indexes are
    /// null/NaN-blind, so a null or NaN `value` selects nothing. The
    /// default has no indexes.
    fn nodes_by_index(
        &self,
        _index_name: &str,
        _properties: &[String],
        _values: &[&Value],
    ) -> Option<Vec<NodeValue>> {
        None
    }

    /// Nodes a range predicate on the declared index `index_name` selects
    /// (`IndexRange`, acetone-6g5.3.3): every indexed value inside the
    /// bounds (each an optional `(value, inclusive)` pair; `None` = open
    /// end). `None` means no such index — fall back to a label scan;
    /// `Some` is a candidate superset the caller still filters, so
    /// over-selection is safe and under-selection is a bug. Numeric
    /// bounds select across the Int/Float families like the equality
    /// seek. Indexes are null/NaN-blind. The default has no indexes.
    fn nodes_by_index_range(
        &self,
        _index_name: &str,
        _property: &str,
        _lower: Option<(&Value, bool)>,
        _upper: Option<(&Value, bool)>,
    ) -> Option<Vec<NodeValue>> {
        None
    }

    /// A primary-key seek: candidate nodes of `label` whose declared key
    /// tuple could equal `key_values` under openCypher equality (`KeySeek`
    /// execution, acetone-6g5.3.3). `Some` is a candidate *superset* the
    /// caller still filters — numeric cross-typing means a pin can match
    /// several stored keys (`{id: 1}` matches keys `Int(1)` and
    /// `Float(1.0)`, distinct identities). `None` means this source
    /// cannot serve the seek — fall back to a label scan. An empty `Some`
    /// says that no node of `label` has the key, so a source may give it only
    /// when a scan would find nothing either (ADR-0120).
    fn nodes_by_key(&self, _label: &str, _key_values: &[Value]) -> Option<Vec<NodeValue>> {
        None
    }

    /// Whether `key` names the key properties of `label` in this source, in
    /// order. A query is bound against one version's schema and `AT` may run
    /// it on another's, where the same values would look up a different key.
    /// A source that can hold another version must answer for itself.
    fn has_key(&self, _label: &str, _key: &[String]) -> bool {
        true
    }

    /// The key properties of `label`, in order, if this source knows them.
    /// A write statement needs them to look a key up among the nodes it has
    /// changed; without them it scans once it has changed something.
    fn key_names(&self, _label: &str) -> Option<&[String]> {
        None
    }

    /// Relationships incident to `node` in `direction`, filtered to
    /// `types` when non-empty. Each result is (relationship, neighbour), and a
    /// loop comes once, whatever the direction.
    ///
    /// The order is the source's own: a stored graph lists incoming
    /// relationships by type and then by where they start, and a loaded one the
    /// other way round. It can change within a statement that writes, which
    /// reads the store first and may load the graph later. So a query that
    /// needs an order has to ask for it with `ORDER BY`.
    fn expand(
        &self,
        node: &EntityId,
        direction: Direction,
        types: &[String],
    ) -> Vec<(RelValue, NodeValue)>;

    /// A node by id (path/pattern re-anchoring).
    fn node(&self, id: &EntityId) -> Option<NodeValue>;

    /// How many candidates the corresponding seek WOULD materialise for
    /// `probe`, when this source can size it without paying the
    /// per-candidate point reads — the sizing pass behind costed anchor
    /// choice (acetone-7qw.10): with several hints on one pattern, the
    /// executor sizes them all and materialises only the smallest, so an
    /// unselective equality that merely fits its budget no longer beats a
    /// far more selective range (measured 65× off the best plan).
    ///
    /// `None` means "cannot size cheaply" or "this seek would decline" —
    /// the caller falls back to hint order. Sizing must never cost more
    /// than the candidate enumeration the seek itself performs before
    /// materialising. The default cannot size.
    fn seek_count(&self, _probe: &SeekProbe) -> Option<usize> {
        None
    }

    /// The most candidates that several seeks together may read before one
    /// scan is likely to be cheaper (ADR-0065): `n.k IN list` is a seek for
    /// each item. Only asked past [`CANDIDATE_FLOOR`], as it may cost reads.
    fn seek_budget(&self) -> usize {
        CANDIDATE_FLOOR
    }
}

/// Candidates a seek may always materialise, whatever the graph's size.
///
/// A result this small beats a scan on any graph large enough for the
/// question to matter, so it is served without sampling the nodes map at
/// all — which is also what keeps the estimator off the point-lookup path.
pub const CANDIDATE_FLOOR: usize = 32;

/// A fully-resolved seek that a binder's hint would perform — the shape shared
/// by sizing ([`GraphSource::seek_count`]) and materialisation, so a
/// multi-hint anchor can cost every alternative before materialising any
/// (acetone-7qw.10). Values are owned: resolution (parameter lookup,
/// inline-map evaluation) happens once, up front.
#[derive(Debug, Clone)]
pub enum SeekProbe {
    /// A primary-key point lookup (`KeySeek`).
    Key {
        /// The pinned label.
        label: String,
        /// The pinned key values, in declared key order.
        values: Vec<Value>,
    },
    /// An equality index seek (`IndexSeek`).
    Index {
        /// The declared index name.
        name: String,
        /// The indexed properties, in declared order.
        properties: Vec<String>,
        /// The pinned values, aligned to `properties`.
        values: Vec<Value>,
    },
    /// An ordered index range scan (`IndexRange`).
    Range {
        /// The declared index name.
        name: String,
        /// The indexed property.
        property: String,
        /// The lower bound, if any: (value, inclusive).
        lower: Option<(Value, bool)>,
        /// The upper bound, if any: (value, inclusive).
        upper: Option<(Value, bool)>,
    },
}

/// Runs `CALL acetone.*` procedures (spec §5.2). The executor knows the
/// procedure catalogue (arity, yield columns) but not how to compute the
/// results — those need the repository (history, diff, blame, conflicts),
/// which lives above this crate. The workbench path (acetone-cli) supplies
/// a provider over `Repository`; pure-executor callers (tests, TCK) use
/// [`NoProcedures`].
pub trait ProcedureProvider {
    /// Run procedure `name` (already existence- and arity-checked by the
    /// binder) with evaluated `args`. Returns one row per result, each a
    /// full tuple aligned to the procedure's declared yield columns (in
    /// declaration order). `Err(message)` for a bad argument or a procedure
    /// this provider cannot serve.
    ///
    /// **Contract:** every returned tuple must have exactly one value per
    /// declared yield column, in declaration order. The executor binds
    /// columns by position; a short tuple would silently yield nulls and a
    /// long one would leak extra cells, so a provider that cannot honour the
    /// shape should return `Err` rather than a mis-sized tuple. (Debug builds
    /// assert the width.)
    fn call(&self, name: &str, args: &[Value]) -> Result<Vec<Vec<Value>>, String>;
}

/// A provider that serves no procedures — every `CALL` is an error. Keeps
/// pure-executor callers (tests, the TCK backend) working without a
/// repository behind them.
pub struct NoProcedures;

impl ProcedureProvider for NoProcedures {
    fn call(&self, name: &str, _args: &[Value]) -> Result<Vec<Vec<Value>>, String> {
        Err(format!(
            "procedure {name} reads a repository, and this query runs without one"
        ))
    }
}

/// Resolves the graph a clause queries: the base (checked-out) version,
/// or the version at a refspec for a clause-group `AT` (spec §5.2).
/// Distinct `MATCH ... AT <ref>` clauses in one query may address distinct
/// versions. A clause holds its version while it runs, and the resolver may
/// keep it for the next.
pub trait VersionResolver {
    /// The base version — the graph a `MATCH` with no `AT` queries.
    fn base(&self) -> &dyn GraphSource;

    /// The graph at `refspec`. Errs (message only) if the ref cannot be
    /// resolved or this resolver has no repository behind it.
    fn at(&self, refspec: &str) -> Result<Rc<dyn GraphSource + '_>, String>;
}

/// The graph a `MATCH … AT` reads. Each node and relationship it gives is
/// marked as an older version's ([`EntityId::older`]).
pub(crate) struct OlderVersion<'v>(pub(crate) Rc<dyn GraphSource + 'v>);

fn older_node(node: NodeValue) -> NodeValue {
    NodeValue {
        id: node.id.older(),
        ..node
    }
}

fn older_nodes(nodes: Vec<NodeValue>) -> Vec<NodeValue> {
    nodes.into_iter().map(older_node).collect()
}

impl GraphSource for OlderVersion<'_> {
    fn all_nodes(&self) -> Vec<NodeValue> {
        older_nodes(self.0.all_nodes())
    }

    fn nodes_by_labels(&self, labels: &[String]) -> Vec<NodeValue> {
        older_nodes(self.0.nodes_by_labels(labels))
    }

    fn visit_nodes(&self, labels: &[String], f: &mut dyn FnMut(NodeValue) -> ControlFlow<()>) {
        self.0.visit_nodes(labels, &mut |node| f(older_node(node)));
    }

    fn nodes_by_index(
        &self,
        index_name: &str,
        properties: &[String],
        values: &[&Value],
    ) -> Option<Vec<NodeValue>> {
        let nodes = self.0.nodes_by_index(index_name, properties, values);
        nodes.map(older_nodes)
    }

    fn nodes_by_index_range(
        &self,
        index_name: &str,
        property: &str,
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
    ) -> Option<Vec<NodeValue>> {
        let nodes = self
            .0
            .nodes_by_index_range(index_name, property, lower, upper);
        nodes.map(older_nodes)
    }

    fn nodes_by_key(&self, label: &str, key_values: &[Value]) -> Option<Vec<NodeValue>> {
        self.0.nodes_by_key(label, key_values).map(older_nodes)
    }

    fn has_key(&self, label: &str, key: &[String]) -> bool {
        self.0.has_key(label, key)
    }

    fn key_names(&self, label: &str) -> Option<&[String]> {
        self.0.key_names(label)
    }

    fn expand(
        &self,
        node: &EntityId,
        direction: Direction,
        types: &[String],
    ) -> Vec<(RelValue, NodeValue)> {
        self.0
            .expand(node, direction, types)
            .into_iter()
            .map(|(rel, neighbour)| {
                let id = rel.id.older();
                (RelValue { id, ..rel }, older_node(neighbour))
            })
            .collect()
    }

    fn node(&self, id: &EntityId) -> Option<NodeValue> {
        self.0.node(id).map(older_node)
    }

    fn seek_count(&self, probe: &SeekProbe) -> Option<usize> {
        self.0.seek_count(probe)
    }

    fn seek_budget(&self) -> usize {
        self.0.seek_budget()
    }
}

/// Wraps a single graph as a resolver: `AT` is unsupported (no repository
/// behind it). Keeps pure-executor callers (tests, TCK backend) working
/// without ref-resolution plumbing.
pub struct SingleVersion<'a> {
    graph: &'a dyn GraphSource,
}

impl<'a> SingleVersion<'a> {
    pub fn new(graph: &'a dyn GraphSource) -> Self {
        SingleVersion { graph }
    }
}

impl VersionResolver for SingleVersion<'_> {
    fn base(&self) -> &dyn GraphSource {
        self.graph
    }

    fn at(&self, refspec: &str) -> Result<Rc<dyn GraphSource + '_>, String> {
        Err(format!(
            "AT '{refspec}' needs a repository-backed resolver; this query has a single fixed graph"
        ))
    }
}

/// A simple in-memory property graph.
#[derive(Debug, Default)]
pub struct MemoryGraph {
    nodes: Vec<NodeValue>,
    rels: Vec<RelValue>,
    /// Monotonic source of stable ids for elements folded in by
    /// [`MemoryGraph::apply`] (see there); never reused, so successive applies cannot collide.
    next_id: u64,
}

impl MemoryGraph {
    pub fn new() -> Self {
        MemoryGraph::default()
    }

    /// Fold a query's net [`WriteChanges`](crate::exec::write::WriteChanges)
    /// into this graph, so a following query sees them. This is the TCK
    /// harness's setup-graph accumulator (acetone-1h7): a scenario's setup
    /// queries build the base graph one statement at a time.
    ///
    /// Created elements carry overlay ids (first byte `0xFF`) whose counter
    /// restarts each query, so they are remapped to fresh stable ids before
    /// being stored; base ids (matched-and-modified elements, deletions)
    /// pass through unchanged. Deletions apply before upserts, matching the
    /// persistence layer's ordering.
    pub fn apply(&mut self, changes: &crate::exec::write::WriteChanges) {
        use std::collections::{HashMap, HashSet};

        let deleted: HashSet<EntityId> = changes.deleted_nodes.iter().cloned().collect();
        self.nodes.retain(|n| !deleted.contains(&n.id));
        let deleted_rels: HashSet<EntityId> =
            changes.deleted_rels.iter().map(|r| r.id.clone()).collect();
        self.rels.retain(|r| !deleted_rels.contains(&r.id));

        let mut remap: HashMap<EntityId, EntityId> = HashMap::new();
        let mut stable = |old: &EntityId, next: &mut u64| -> EntityId {
            if !is_overlay(old) {
                return old.clone();
            }
            remap
                .entry(old.clone())
                .or_insert_with(|| {
                    let id = EntityId::from_bytes(format!("s{next}").into_bytes());
                    *next += 1;
                    id
                })
                .clone()
        };

        for node in &changes.upserted_nodes {
            let id = stable(&node.id, &mut self.next_id);
            let value = NodeValue {
                id: id.clone(),
                labels: node.labels.clone(),
                properties: node.properties.clone(),
            };
            match self.nodes.iter_mut().find(|n| n.id == id) {
                Some(slot) => *slot = value,
                None => self.nodes.push(value),
            }
        }
        for rel in changes.created_rels.iter().chain(&changes.modified_rels) {
            let id = stable(&rel.id, &mut self.next_id);
            let value = RelValue {
                id: id.clone(),
                rel_type: rel.rel_type.clone(),
                start: stable(&rel.start, &mut self.next_id),
                end: stable(&rel.end, &mut self.next_id),
                properties: rel.properties.clone(),
            };
            match self.rels.iter_mut().find(|r| r.id == id) {
                Some(slot) => *slot = value,
                None => self.rels.push(value),
            }
        }
    }

    pub fn add_node(
        &mut self,
        labels: impl IntoIterator<Item = impl Into<String>>,
        properties: BTreeMap<String, Value>,
    ) -> EntityId {
        let id = EntityId::from_bytes(format!("n{}", self.nodes.len()).into_bytes());
        self.nodes.push(NodeValue {
            id: id.clone(),
            labels: labels.into_iter().map(Into::into).collect(),
            properties,
        });
        id
    }

    pub fn add_rel(
        &mut self,
        start: &EntityId,
        rel_type: impl Into<String>,
        end: &EntityId,
        properties: BTreeMap<String, Value>,
    ) -> EntityId {
        let id = EntityId::from_bytes(format!("r{}", self.rels.len()).into_bytes());
        self.rels.push(RelValue {
            id: id.clone(),
            rel_type: rel_type.into(),
            start: start.clone(),
            end: end.clone(),
            properties,
        });
        id
    }
}

impl MemoryGraph {
    /// Every relationship, in a stable order. The [`GraphSource`] trait
    /// exposes relationships only by expansion; the TCK side-effect diff
    /// (acetone-1h7) needs the whole set.
    pub fn all_rels(&self) -> Vec<RelValue> {
        self.rels.clone()
    }
}

impl GraphSource for MemoryGraph {
    fn all_nodes(&self) -> Vec<NodeValue> {
        self.nodes.clone()
    }

    fn expand(
        &self,
        node: &EntityId,
        direction: Direction,
        types: &[String],
    ) -> Vec<(RelValue, NodeValue)> {
        let mut out = Vec::new();
        for rel in &self.rels {
            if !types.is_empty() && !types.contains(&rel.rel_type) {
                continue;
            }
            let neighbour = match direction {
                Direction::Out if rel.start == *node => &rel.end,
                Direction::In if rel.end == *node => &rel.start,
                Direction::Undirected if rel.start == *node => &rel.end,
                Direction::Undirected if rel.end == *node => &rel.start,
                _ => continue,
            };
            if let Some(neighbour) = self.node(neighbour) {
                out.push((rel.clone(), neighbour));
            }
        }
        out
    }

    fn node(&self, id: &EntityId) -> Option<NodeValue> {
        self.nodes.iter().find(|n| n.id == *id).cloned()
    }
}

/// True when `id` is an executor overlay id — a created element's id,
/// carrying the `0xFF` tag byte reserved from the memcomparable key space
/// (acetone-j5m). Base-graph ids never start with it.
fn is_overlay(id: &EntityId) -> bool {
    id.bytes().first() == Some(&0xFF)
}

/// The empty graph — the TCK's most common fixture.
pub struct EmptyGraph;

impl GraphSource for EmptyGraph {
    fn all_nodes(&self) -> Vec<NodeValue> {
        Vec::new()
    }

    fn expand(&self, _: &EntityId, _: Direction, _: &[String]) -> Vec<(RelValue, NodeValue)> {
        Vec::new()
    }

    fn node(&self, _: &EntityId) -> Option<NodeValue> {
        None
    }
}

#[cfg(test)]
mod older_version_tests {
    use super::*;

    /// Answers every lookup with all its nodes.
    struct Seeks(MemoryGraph);

    impl GraphSource for Seeks {
        fn all_nodes(&self) -> Vec<NodeValue> {
            self.0.all_nodes()
        }

        fn nodes_by_index(&self, _: &str, _: &[String], _: &[&Value]) -> Option<Vec<NodeValue>> {
            Some(self.all_nodes())
        }

        fn nodes_by_index_range(
            &self,
            _: &str,
            _: &str,
            _: Option<(&Value, bool)>,
            _: Option<(&Value, bool)>,
        ) -> Option<Vec<NodeValue>> {
            Some(self.all_nodes())
        }

        fn nodes_by_key(&self, _: &str, _: &[Value]) -> Option<Vec<NodeValue>> {
            Some(self.all_nodes())
        }

        fn expand(
            &self,
            node: &EntityId,
            direction: Direction,
            types: &[String],
        ) -> Vec<(RelValue, NodeValue)> {
            self.0.expand(node, direction, types)
        }

        fn node(&self, id: &EntityId) -> Option<NodeValue> {
            self.0.node(id)
        }
    }

    #[test]
    fn every_read_of_an_older_version_is_marked() {
        let mut graph = MemoryGraph::new();
        let a = graph.add_node(["A"], BTreeMap::new());
        let b = graph.add_node(["A"], BTreeMap::new());
        graph.add_rel(&a, "R", &b, BTreeMap::new());
        let older = OlderVersion(Rc::new(Seeks(graph)));

        let mut visited = Vec::new();
        older.visit_nodes(&[], &mut |node| {
            visited.push(node);
            ControlFlow::Continue(())
        });
        for (read, nodes) in [
            ("all_nodes", older.all_nodes()),
            ("nodes_by_labels", older.nodes_by_labels(&["A".into()])),
            ("visit_nodes", visited),
            (
                "nodes_by_index",
                older.nodes_by_index("i", &[], &[]).unwrap(),
            ),
            (
                "nodes_by_index_range",
                older.nodes_by_index_range("i", "k", None, None).unwrap(),
            ),
            ("nodes_by_key", older.nodes_by_key("A", &[]).unwrap()),
            ("node", [&a, &b].map(|id| older.node(id).unwrap()).into()),
        ] {
            assert_eq!(nodes.len(), 2, "{read}");
            assert!(nodes.iter().all(|node| node.id.is_older()), "{read}");
            // It is the same node all the same.
            assert_eq!(nodes[0].id, a, "{read}");
        }
        let expanded = older.expand(&a, Direction::Out, &[]);
        assert_eq!(expanded.len(), 1);
        assert!(expanded[0].0.id.is_older() && expanded[0].1.id.is_older());
    }
}
