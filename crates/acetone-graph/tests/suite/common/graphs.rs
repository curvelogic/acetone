//! Generated graphs, for the property tests that hold for any graph.
//!
//! The nodes come from a fixed [`universe`] of keys chosen to be hard to keep
//! apart, and there are enough of them, in chunks small enough, that each map
//! is a tree of several levels. A second version of a graph is a few
//! [`Edit`]s of the first: two unrelated graphs would conflict nearly
//! everywhere, and say little about what they share.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::manifest::{Manifest, MapRoot};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, RelTypeDef, SchemaEntry};
use acetone_prolly::ChunkParams;
use proptest::prelude::*;

use super::manifest_at;
use super::stored_schema::store_schema_as_0_7_0;

/// Most edits fall on the first this many nodes, so that two sides meet.
const HOT: usize = 5;

/// And most of those to the base's edges on the first this many.
const HOT_EDGES: usize = 2;

/// The keys a node may have. `N` has one key property and `NB` two, neither of
/// a declared type.
static UNIVERSE: LazyLock<Vec<NodeKey>> = LazyLock::new(|| {
    let text = |s: &str| Value::String(s.into());
    let mut keys: Vec<(&str, Vec<Value>)> = vec![
        // The first five are edited the most. 1 and 1.0 are equal to a query
        // and yet two keys, and one label's name begins with the other's.
        ("N", vec![Value::Int(1)]),
        ("N", vec![Value::Float(1.0)]),
        ("NB", vec![text("a"), Value::Int(1)]),
        ("NB", vec![text("a"), Value::Float(1.0)]),
        ("N", vec![text("a")]),
        // Strings that begin alike, and one that ends in the padding byte.
        ("N", vec![text("ab")]),
        ("N", vec![text("a\0")]),
        ("NB", vec![text("ab"), Value::Int(1)]),
        // Key strings are stored in groups of eight bytes.
        ("N", vec![text("abcdefgh")]),
        ("N", vec![text("abcdefghi")]),
        ("N", vec![text("")]),
        ("N", vec![Value::Bool(true)]),
        ("N", vec![Value::Int(-1)]),
        ("N", vec![Value::Int(i64::MAX)]),
        ("N", vec![Value::Float(-0.5)]),
        ("N", vec![Value::Float(1e300)]),
    ];
    keys.extend((100..124).map(|n| ("N", vec![Value::Int(n)])));
    keys.extend((0..24).map(|n| ("NB", vec![text(&format!("r{}", n % 3)), Value::Int(n)])));
    let key = |(label, key)| NodeKey::new(label, key).expect("node key");
    keys.into_iter().map(key).collect()
});

fn universe() -> &'static [NodeKey] {
    &UNIVERSE
}

/// What a write gives a property: a value, null, or nothing. The last two
/// leave the node without it.
type Given = Option<Value>;

/// What a node or an edge holds. An edge has no labels.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Record {
    pub labels: BTreeSet<String>,
    pub properties: BTreeMap<String, Value>,
}

impl Record {
    pub fn of_node(record: &NodeRecord) -> Record {
        Record {
            labels: record.secondary_labels().iter().cloned().collect(),
            properties: record.properties().clone(),
        }
    }

    pub fn of_edge(record: &EdgeRecord) -> Record {
        Record {
            labels: BTreeSet::new(),
            properties: record.properties().clone(),
        }
    }

    fn set(&mut self, name: &str, value: Given) {
        self.properties.remove(name);
        let property = value.map(|value| (name.to_owned(), value));
        self.properties.extend(property);
    }

    pub fn node_record(&self) -> NodeRecord {
        NodeRecord::new(self.labels.iter().cloned(), self.properties.clone())
    }

    pub fn edge_record(&self) -> EdgeRecord {
        EdgeRecord::new(self.properties.clone())
    }
}

/// The records of one map by encoded key.
pub type Records = BTreeMap<Vec<u8>, Record>;

/// What a graph holds, in the form it is stored in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Contents {
    pub nodes: Records,
    pub edges: Records,
}

/// An edge by the places of its ends in the [`universe`], its type and its
/// discriminator.
type EdgeId = (usize, u8, usize, u8);

/// A valid graph: each edge has both its ends.
#[derive(Debug, Clone, Default)]
pub struct Graph {
    nodes: BTreeMap<usize, Record>,
    edges: BTreeMap<EdgeId, Record>,
}

#[derive(Debug, Clone)]
pub enum Edit {
    PutNode(usize, Record),
    SetProperty(usize, &'static str, Given),
    SetLabels(usize, BTreeSet<String>),
    /// Deletes the node's edges too.
    DeleteNode(usize),
    /// Does nothing unless both ends are there.
    PutEdge(EdgeId, Record),
    /// The edge is one of the base's, by its place there, counted round. The
    /// edit does nothing if an earlier one deleted it.
    SetEdgeProperty(usize, &'static str, Given),
    DeleteEdge(usize),
}

fn value() -> impl Strategy<Value = Value> {
    prop_oneof![
        3 => (0i64..3).prop_map(Value::Int),
        1 => Just(Value::Float(1.0)),
        2 => prop_oneof![Just("a"), Just("ab")].prop_map(|s| Value::String(s.into())),
        1 => Just(Value::List(vec![Value::Int(1), Value::String("a".into())])),
        1 => Just(Value::Null),
    ]
}

fn labels() -> impl Strategy<Value = BTreeSet<String>> {
    let label = prop_oneof![Just("Extra"), Just("More")].prop_map(str::to_owned);
    prop::collection::btree_set(label, 0..=2)
}

fn properties() -> impl Strategy<Value = BTreeMap<String, Value>> {
    let given = || prop::option::weighted(0.7, value());
    (given(), given()).prop_map(|(v, w)| {
        let some = |(name, value): (&str, Given)| Some((name.to_owned(), value?));
        [("v", v), ("w", w)].into_iter().filter_map(some).collect()
    })
}

fn node() -> impl Strategy<Value = Record> {
    (labels(), properties()).prop_map(|(labels, properties)| Record { labels, properties })
}

fn edge() -> impl Strategy<Value = Record> {
    properties().prop_map(|properties| Record {
        labels: BTreeSet::new(),
        properties,
    })
}

fn edge_id() -> impl Strategy<Value = EdgeId> {
    let kind = prop_oneof![3 => (Just(0), 0u8..3), 1 => (Just(1), Just(0))];
    (place(), kind, place()).prop_map(|(from, (rel_type, disc), to)| (from, rel_type, to, disc))
}

fn place() -> impl Strategy<Value = usize> {
    prop_oneof![5 => 0..HOT, 1 => 0..universe().len()]
}

/// A graph with most of the [`universe`] in it, or, less often, with little.
pub fn graph() -> impl Strategy<Value = Graph> {
    let with = |share: f64, most: usize| {
        let nodes = prop::collection::vec(prop::option::weighted(share, node()), universe().len());
        let edges = prop::collection::btree_map(edge_id(), edge(), 0..most);
        (nodes, edges).prop_map(|(nodes, mut edges)| {
            let nodes: BTreeMap<usize, Record> = nodes
                .into_iter()
                .enumerate()
                .filter_map(|(i, node)| Some((i, node?)))
                .collect();
            edges.retain(|(from, _, to, _), _| nodes.contains_key(from) && nodes.contains_key(to));
            Graph { nodes, edges }
        })
    };
    prop_oneof![4 => with(0.8, 40), 1 => with(0.05, 8)]
}

pub fn edits() -> impl Strategy<Value = Vec<Edit>> {
    let property = || prop_oneof![Just("v"), Just("w")];
    let given = || prop::option::weighted(0.8, value());
    let old_edge = || prop_oneof![5 => 0..HOT_EDGES, 1 => 0usize..40];
    let edit = prop_oneof![
        1 => (place(), node()).prop_map(|(i, node)| Edit::PutNode(i, node)),
        6 => (place(), property(), given())
            .prop_map(|(i, name, value)| Edit::SetProperty(i, name, value)),
        2 => (place(), labels()).prop_map(|(i, labels)| Edit::SetLabels(i, labels)),
        1 => place().prop_map(Edit::DeleteNode),
        3 => (edge_id(), edge()).prop_map(|(id, edge)| Edit::PutEdge(id, edge)),
        10 => (old_edge(), property(), given())
            .prop_map(|(i, name, value)| Edit::SetEdgeProperty(i, name, value)),
        1 => old_edge().prop_map(Edit::DeleteEdge),
    ];
    prop::collection::vec(edit, 0..16)
}

/// The edits of two sides. Two cases that are rare by chance have a share of
/// their own: one side deletes nodes and the other adds edges, which can leave
/// an edge without an end; and both write the same nodes and edges, of which
/// the base has only some.
pub fn sides() -> impl Strategy<Value = (Vec<Edit>, Vec<Edit>)> {
    let deletes = prop::collection::vec(place().prop_map(Edit::DeleteNode), 1..3);
    let put = (edge_id(), edge()).prop_map(|(id, edge)| Edit::PutEdge(id, edge));
    let puts = prop::collection::vec(put, 1..5);
    let apart =
        (deletes, puts, any::<bool>()).prop_map(|(a, b, swap)| if swap { (b, a) } else { (a, b) });
    let nodes = prop::collection::vec((place(), node(), node()), 1..4);
    let edges = prop::collection::vec((edge_id(), edge(), edge()), 1..4);
    let same = (nodes, edges).prop_map(|(nodes, edges)| {
        let node = |(i, a, b)| (Edit::PutNode(i, a), Edit::PutNode(i, b));
        let edge = |(id, a, b)| (Edit::PutEdge(id, a), Edit::PutEdge(id, b));
        let nodes = nodes.into_iter().map(node);
        nodes.chain(edges.into_iter().map(edge)).unzip()
    });
    prop_oneof![6 => (edits(), edits()), 2 => apart, 1 => same]
}

impl Graph {
    pub fn edited(&self, edits: &[Edit]) -> Graph {
        let mut graph = self.clone();
        for edit in edits {
            match edit.clone() {
                Edit::PutNode(i, node) => {
                    graph.nodes.insert(i, node);
                }
                Edit::SetProperty(i, name, value) => {
                    if let Some(node) = graph.nodes.get_mut(&i) {
                        node.set(name, value);
                    }
                }
                Edit::SetLabels(i, labels) => {
                    if let Some(node) = graph.nodes.get_mut(&i) {
                        node.labels = labels;
                    }
                }
                Edit::DeleteNode(i) => {
                    graph.nodes.remove(&i);
                    graph
                        .edges
                        .retain(|(from, _, to, _), _| *from != i && *to != i);
                }
                Edit::PutEdge(id, edge) => {
                    if graph.nodes.contains_key(&id.0) && graph.nodes.contains_key(&id.2) {
                        graph.edges.insert(id, edge);
                    }
                }
                Edit::SetEdgeProperty(i, name, value) => {
                    let id = self.edge_at(i);
                    if let Some(edge) = id.and_then(|id| graph.edges.get_mut(&id)) {
                        edge.set(name, value);
                    }
                }
                Edit::DeleteEdge(i) => {
                    if let Some(id) = self.edge_at(i) {
                        graph.edges.remove(&id);
                    }
                }
            }
        }
        graph
    }

    fn edge_at(&self, i: usize) -> Option<EdgeId> {
        self.edges.keys().cycle().nth(i).copied()
    }

    /// What is to be stored of the graph: everything but the nulls.
    pub fn contents(&self) -> Contents {
        let stored = |record: &Record| {
            let mut record = record.clone();
            record.properties.retain(|_, value| *value != Value::Null);
            record
        };
        let node = |(i, node): (&usize, &Record)| (node_key(*i), stored(node));
        let edge = |(id, edge): (&EdgeId, &Record)| {
            let key = edge_key(*id).encode_fwd().expect("encode");
            (key, stored(edge))
        };
        Contents {
            nodes: self.nodes.iter().map(node).collect(),
            edges: self.edges.iter().map(edge).collect(),
        }
    }
}

fn node_key(i: usize) -> Vec<u8> {
    universe()[i].encode().expect("encode")
}

/// `T0` tells its edges apart by a discriminator, of which two are equal to a
/// query, and `T1` has none.
fn edge_key((from, rel_type, to, disc): EdgeId) -> EdgeKey {
    let disc = match (rel_type, disc) {
        (1, _) => Value::Null,
        (_, 0) => Value::Int(1),
        (_, 1) => Value::Float(1.0),
        _ => Value::String("a".into()),
    };
    let ends = (universe()[from].clone(), universe()[to].clone());
    EdgeKey::new(ends.0, format!("T{rel_type}"), ends.1, disc).expect("edge key")
}

/// A repository whose chunks hold a few entries each, with an index on a
/// property, on a property of a secondary label, on part of a key, and on two
/// properties.
#[track_caller]
pub fn init_indexed(dir: &Path) -> Repository {
    let mut options = InitOptions::default();
    options.chunk_params = ChunkParams::new(64, 5, 512).expect("params");
    let repo = Repository::init(&dir.join("graph.git"), options).expect("init");
    let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    // As an earlier version declared them, with keys of any type.
    let labels = [("N", &["id"][..]), ("NB", &["a", "b"])].map(|(name, key)| {
        let def = LabelDef::new(names(key), BTreeMap::new(), [], []).expect("label");
        let name = name.to_owned();
        SchemaEntry::Label { name, def }
    });
    store_schema_as_0_7_0(&repo, &labels);
    let mut tx = repo.begin_write().expect("begin");
    for (name, discriminator) in [("T0", Some("on")), ("T1", None)] {
        let discriminator = discriminator.map(str::to_owned);
        let def = RelTypeDef::new(discriminator, BTreeMap::new(), []).expect("type");
        let name = name.to_owned();
        tx.put_schema(&SchemaEntry::RelType { name, def })
            .expect("declare type");
    }
    for (name, label, properties) in [
        ("n_v", "N", &["v"][..]),
        ("extra_v", "Extra", &["v"]),
        ("nb_b", "NB", &["b"]),
        ("n_v_id", "N", &["v", "id"]),
    ] {
        let def = IndexDef::new(label, names(properties)).expect("index");
        let name = name.to_owned();
        tx.put_schema(&SchemaEntry::Index { name, def })
            .expect("declare index");
    }
    tx.commit("schema", &[], None).expect("commit");
    repo
}

/// Commit what turns `from` into `to`, writing only what differs, and return
/// the manifest.
#[track_caller]
pub fn commit_change(repo: &Repository, from: &Graph, to: &Graph, message: &str) -> Manifest {
    let mut tx = repo.begin_write().expect("begin");
    for id in from.edges.keys().filter(|id| !to.edges.contains_key(id)) {
        tx.delete_edge(&edge_key(*id)).expect("delete edge");
    }
    for i in from.nodes.keys().filter(|i| !to.nodes.contains_key(i)) {
        tx.delete_node(&universe()[*i]).expect("delete node");
    }
    for (i, node) in &to.nodes {
        if from.nodes.get(i) != Some(node) {
            // With its nulls, as the write has to leave them out.
            tx.put_node(&universe()[*i], &node.node_record())
                .expect("put node");
        }
    }
    for (id, edge) in &to.edges {
        if from.edges.get(id) != Some(edge) {
            tx.put_edge(&edge_key(*id), &edge.edge_record())
                .expect("put edge");
        }
    }
    // Any two graphs may be the same one.
    let commit = tx.commit_allow_empty(message, &[], None).expect("commit");
    manifest_at(repo, &commit.to_hex())
}

/// Commit `ours` on `main` and `theirs` on `other`, both from `base`, and
/// return the three manifests.
#[track_caller]
pub fn commit_sides(
    repo: &Repository,
    base: &Graph,
    ours: &Graph,
    theirs: &Graph,
) -> (Manifest, Manifest, Manifest) {
    let base_manifest = commit_change(repo, &Graph::default(), base, "base");
    let (ours, theirs) = super::diverge(
        repo,
        || commit_change(repo, base, ours, "ours"),
        || commit_change(repo, base, theirs, "theirs"),
    );
    (base_manifest, ours, theirs)
}

/// What a manifest's maps hold.
fn stored_contents(repo: &Repository, manifest: &Manifest) -> Contents {
    let scan = |root: &MapRoot, decode: &dyn Fn(&[u8]) -> Record| -> Records {
        let root = root.to_root(manifest.chunk_params).expect("root");
        acetone_prolly::scan(repo.store(), &root, ..)
            .expect("scan")
            .map(|item| item.expect("entry"))
            .map(|(key, value)| (key.to_vec(), decode(&value)))
            .collect()
    };
    let node = |bytes: &[u8]| Record::of_node(&NodeRecord::decode(bytes).expect("node record"));
    let edge = |bytes: &[u8]| Record::of_edge(&EdgeRecord::decode(bytes).expect("edge record"));
    Contents {
        nodes: scan(&manifest.nodes, &node),
        edges: scan(&manifest.edges_fwd, &edge),
    }
}

/// Assert that a manifest holds exactly `want`, in the trees that a build from
/// nothing gives (Invariant #1), and that its derived maps match.
#[track_caller]
pub fn assert_holds(repo: &Repository, manifest: &Manifest, want: &Contents) {
    let got = stored_contents(repo, manifest);
    let shown = |key: &[u8]| format!("{:?}", NodeKey::decode(key));
    assert_same_records("nodes", &got.nodes, &want.nodes, shown);
    let shown = |key: &[u8]| format!("{:?}", EdgeKey::decode_fwd(key));
    assert_same_records("edges_fwd", &got.edges, &want.edges, shown);
    let assert_built = |name: &str, root: &MapRoot, entries: Vec<(&Vec<u8>, Vec<u8>)>| {
        // The hasher keeps no chunks, so this adds nothing to the repository.
        let built = acetone_prolly::build_sorted(
            &repo.store().chunk_hasher(),
            manifest.chunk_params,
            entries.into_iter().map(Ok),
        );
        let built = MapRoot::from_root(&built.expect("build"));
        assert_eq!(*root, built, "{name} is a tree of another shape");
    };
    let node = |record: &Record| record.node_record().encode().expect("encode");
    let edge = |record: &Record| record.edge_record().encode().expect("encode");
    let nodes = want.nodes.iter().map(|(key, r)| (key, node(r))).collect();
    let edges = want.edges.iter().map(|(key, r)| (key, edge(r))).collect();
    assert_built("nodes", &manifest.nodes, nodes);
    assert_built("edges_fwd", &manifest.edges_fwd, edges);
    super::assert_derived_maps_of(repo, manifest);
}

/// Equality that shows only what differs.
#[track_caller]
fn assert_same_records(name: &str, got: &Records, want: &Records, shown: fn(&[u8]) -> String) {
    let keys: BTreeSet<&Vec<u8>> = got.keys().chain(want.keys()).collect();
    let differ: Vec<String> = keys
        .into_iter()
        .filter(|key| got.get(*key) != want.get(*key))
        .map(|key| (shown(key), got.get(key), want.get(key)))
        .map(|(key, got, want)| format!("{key}\n   is {got:?}\n  not {want:?}"))
        .collect();
    assert!(differ.is_empty(), "{name} differs:\n{}", differ.join("\n"));
}
