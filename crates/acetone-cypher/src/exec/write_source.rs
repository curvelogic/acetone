//! What a write statement reads the stored graph through (ADR-0123), and what
//! `MATCH … AT` reads another version through (ADR-0128).

use std::cell::{Cell, OnceCell};
use std::ops::ControlFlow;

use acetone_graph::GraphError;
use acetone_graph::repo::Snapshot;
use acetone_model::schema::SchemaEntry;

use crate::ast::Direction;
use crate::exec::adapter::GraphSnapshot;
use crate::exec::governor::ReadLimits;
use crate::exec::source::{GraphSource, SeekProbe};
use crate::exec::store_source::StoreBackedSource;
use crate::exec::value::{EntityId, NodeValue, RelValue, Value};

/// Nodes that may be read one at a time before the size of the graph is asked.
const FREE_READS: usize = 1_000;

/// Loading the graph takes about as long per stored node and relationship as
/// this fraction of reading one node by its key.
const LOADED_PER_READ: usize = 25;

/// Reads the store as a statement asks for it, until that has cost about what
/// loading the whole graph would. Then it loads the graph and answers from
/// memory, so a statement over most of a graph takes at most about twice as
/// long as loading it first would.
pub(crate) struct WriteSource<'s> {
    snapshot: &'s Snapshot<'s>,
    schema: &'s [SchemaEntry],
    store: StoreBackedSource<'s>,
    limits: ReadLimits,
    /// Nodes read one at a time.
    reads: Cell<usize>,
    /// How many of those are worth making.
    most_reads: Cell<usize>,
    /// Whether a label, or every node, has been read through to the end.
    scanned: Cell<bool>,
    /// The whole graph, or `None` within if it could not be loaded.
    loaded: OnceCell<Option<GraphSnapshot>>,
}

impl<'s> WriteSource<'s> {
    pub(crate) fn new(
        snapshot: &'s Snapshot<'s>,
        schema: &'s [SchemaEntry],
        limits: ReadLimits,
    ) -> Self {
        WriteSource {
            snapshot,
            schema,
            store: StoreBackedSource::new(snapshot, schema).with_limits(limits),
            limits,
            reads: Cell::new(0),
            most_reads: Cell::new(FREE_READS),
            scanned: Cell::new(false),
            loaded: OnceCell::new(),
        }
    }

    /// The first read that failed. What was answered after it cannot be
    /// trusted, so nothing may be saved.
    pub(crate) fn take_error(&self) -> Option<GraphError> {
        self.store.take_error()
    }

    fn loaded(&self) -> Option<&GraphSnapshot> {
        self.loaded.get()?.as_ref()
    }

    fn load(&self) -> Option<&GraphSnapshot> {
        self.loaded
            .get_or_init(|| match self.read_all() {
                Ok(graph) => graph,
                Err(e) => self.store.fail(e, None),
            })
            .as_ref()
    }

    /// The whole graph, or `None` if the deadline passes first, which the
    /// query then reports itself.
    fn read_all(&self) -> Result<Option<GraphSnapshot>, GraphError> {
        const NODES_PER_CLOCK_READ: usize = 1024;
        let mut nodes = Vec::new();
        for (at, node) in self.snapshot.nodes_in_order()?.enumerate() {
            if at % NODES_PER_CLOCK_READ == 0 && self.limits.out_of_time() {
                return Ok(None);
            }
            nodes.push(node?);
        }
        let edges = self.snapshot.edges()?;
        if self.limits.out_of_time() {
            return Ok(None);
        }
        Ok(Some(GraphSnapshot::from_records_with_schema(
            &nodes,
            &edges,
            self.schema,
        )))
    }

    /// The loaded graph, if it is loaded or the reads so far say it should be.
    fn after_reads(&self) -> Option<&GraphSnapshot> {
        if self.loaded.get().is_none() && self.reads.get() >= self.most_reads.get() {
            if self.most_reads.get() == FREE_READS {
                // A size that cannot be told is a reason to load.
                let entries = self
                    .snapshot
                    .estimate_nodes()
                    .unwrap_or(0)
                    .saturating_add(self.snapshot.estimate_edges().unwrap_or(0));
                self.most_reads
                    .set((entries / LOADED_PER_READ).max(FREE_READS + 1));
            }
            if self.reads.get() >= self.most_reads.get() {
                self.load();
            }
        }
        self.loaded()
    }

    fn count(&self, nodes: usize) {
        self.reads
            .set(self.reads.get().saturating_add(nodes).saturating_add(1));
    }

    /// The loaded graph, if a label has been scanned before: a second scan
    /// costs as much as loading.
    fn after_scan(&self) -> Option<&GraphSnapshot> {
        if self.scanned.get() {
            self.load();
        }
        self.loaded()
    }

    /// Answer a lookup from the store, or from the loaded graph where the
    /// store declines and the statement would scan a second time.
    fn look_up(
        &self,
        ask: impl Fn(&dyn GraphSource) -> Option<Vec<NodeValue>>,
    ) -> Option<Vec<NodeValue>> {
        if let Some(graph) = self.after_reads() {
            return ask(graph);
        }
        let found = ask(&self.store);
        self.count(found.as_ref().map_or(0, Vec::len));
        match found {
            Some(nodes) => Some(nodes),
            None => ask(self.after_scan()?),
        }
    }
}

impl GraphSource for WriteSource<'_> {
    fn all_nodes(&self) -> Vec<NodeValue> {
        self.nodes_by_labels(&[])
    }

    fn nodes_by_labels(&self, labels: &[String]) -> Vec<NodeValue> {
        let mut nodes = Vec::new();
        self.visit_nodes(labels, &mut |node| {
            nodes.push(node);
            ControlFlow::Continue(())
        });
        nodes
    }

    fn visit_nodes(&self, labels: &[String], f: &mut dyn FnMut(NodeValue) -> ControlFlow<()>) {
        if let Some(graph) = self.after_scan() {
            return graph.visit_nodes(labels, f);
        }
        let mut to_the_end = true;
        self.store.visit_nodes(labels, &mut |node| {
            let flow = f(node);
            to_the_end = flow.is_continue();
            flow
        });
        if to_the_end {
            self.scanned.set(true);
        }
    }

    fn nodes_by_index(
        &self,
        name: &str,
        properties: &[String],
        values: &[&Value],
    ) -> Option<Vec<NodeValue>> {
        self.look_up(|graph| graph.nodes_by_index(name, properties, values))
    }

    fn nodes_by_index_range(
        &self,
        name: &str,
        property: &str,
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
    ) -> Option<Vec<NodeValue>> {
        self.look_up(|graph| graph.nodes_by_index_range(name, property, lower, upper))
    }

    fn nodes_by_key(&self, label: &str, key_values: &[Value]) -> Option<Vec<NodeValue>> {
        self.look_up(|graph| graph.nodes_by_key(label, key_values))
    }

    fn has_key(&self, label: &str, key: &[String]) -> bool {
        self.store.has_key(label, key)
    }

    fn key_names(&self, label: &str) -> Option<&[String]> {
        self.store.key_names(label)
    }

    fn seek_count(&self, probe: &SeekProbe) -> Option<usize> {
        match self.loaded() {
            Some(graph) => graph.seek_count(probe),
            None => self.store.seek_count(probe),
        }
    }

    fn seek_budget(&self) -> usize {
        match self.loaded() {
            Some(graph) => graph.seek_budget(),
            None => self.store.seek_budget(),
        }
    }

    fn expand(
        &self,
        node: &EntityId,
        direction: Direction,
        types: &[String],
    ) -> Vec<(RelValue, NodeValue)> {
        if let Some(graph) = self.after_reads() {
            return graph.expand(node, direction, types);
        }
        let found = self.store.expand(node, direction, types);
        self.count(found.len());
        found
    }

    fn node(&self, id: &EntityId) -> Option<NodeValue> {
        if let Some(graph) = self.after_reads() {
            return graph.node(id);
        }
        self.count(0);
        self.store.node(id)
    }
}

/// Definitions as an earlier version stored them.
#[cfg(test)]
#[path = "../../../acetone-graph/tests/suite/common/stored_schema.rs"]
mod stored_schema;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use acetone_graph::repo::{InitOptions, Repository};
    use acetone_model::Value as MV;
    use acetone_model::graph_keys::{EdgeKey, NodeKey};
    use acetone_model::records::{EdgeRecord, NodeRecord};
    use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef};
    use proptest::prelude::*;

    use super::stored_schema::store_schema_as_0_7_0;
    use super::*;
    use crate::bind::{BindMode, bind};
    use crate::exec::{SingleVersion, WriteChanges, catalogue_from_schema, execute_write};

    /// Declines every lookup, so that each match scans.
    struct Scans<'a>(&'a dyn GraphSource);

    impl GraphSource for Scans<'_> {
        fn all_nodes(&self) -> Vec<NodeValue> {
            self.0.all_nodes()
        }
        fn expand(&self, n: &EntityId, d: Direction, t: &[String]) -> Vec<(RelValue, NodeValue)> {
            self.0.expand(n, d, t)
        }
        fn node(&self, id: &EntityId) -> Option<NodeValue> {
            self.0.node(id)
        }
    }

    fn key(label: &str, k: i64) -> NodeKey {
        NodeKey::new(label, vec![MV::Int(k)]).expect("key")
    }

    /// `L`, `M` and `U`, each keyed by `k` with an index on `v`; the type of
    /// `U`'s key is not declared. Six nodes of each, and an `R` or two. With
    /// `both`, three of `M` bear `L` too, and so have a key of it.
    fn graph(both: bool) -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo =
            Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
        // Only an earlier version declares a key with no type.
        store_schema_as_0_7_0(
            &repo,
            &[SchemaEntry::Label {
                name: "U".into(),
                def: LabelDef::new(vec!["k".into()], BTreeMap::new(), [], []).expect("label"),
            }],
        );
        let mut tx = repo.begin_write().expect("begin");
        for (label, typed) in [("L", true), ("M", true), ("U", false)] {
            let types = BTreeMap::from([("k".to_owned(), PropertyType::Int)]);
            if typed {
                tx.put_schema(&SchemaEntry::Label {
                    name: label.into(),
                    def: LabelDef::new(vec!["k".into()], types, [], []).expect("label"),
                })
                .expect("schema");
            }
            tx.put_schema(&SchemaEntry::Index {
                name: format!("{label}_v"),
                def: IndexDef::new(label, vec!["v".into()]).expect("index"),
            })
            .expect("schema");
            for k in 0..6 {
                let v = match k {
                    4 => MV::Float(1.0),
                    5 => MV::List(vec![MV::Int(1), MV::Int(2)]),
                    _ => MV::Int(k % 3),
                };
                let second = (both && label == "M" && k < 3).then(|| "L".to_owned());
                let record = NodeRecord::new(second, BTreeMap::from([("v".to_owned(), v)]));
                tx.put_node(&key(label, k), &record).expect("node");
            }
        }
        tx.put_schema(&SchemaEntry::RelType {
            name: "R".into(),
            def: RelTypeDef::new(None, BTreeMap::new(), []).expect("type"),
        })
        .expect("schema");
        for (from, to) in [(key("L", 0), key("L", 1)), (key("L", 1), key("M", 1))] {
            let edge = EdgeKey::new(from, "R", to, MV::Null).expect("edge");
            tx.put_edge(&edge, &EdgeRecord::new(BTreeMap::new()))
                .expect("edge");
        }
        tx.save().expect("save");
        (dir, repo)
    }

    fn run(statement: &str, schema: &[SchemaEntry], graph: &dyn GraphSource) -> Vec<String> {
        let parsed = crate::parse(statement).expect("parses");
        let catalogue = catalogue_from_schema(schema.to_vec());
        let bound = bind(statement, &parsed, &catalogue, BindMode::Strict)
            .unwrap_or_else(|e| panic!("{statement}: {e}"));
        let (_, changes) = execute_write(&bound, &SingleVersion::new(graph), &BTreeMap::new())
            .unwrap_or_else(|e| panic!("{e}"));
        summary(&changes)
    }

    /// What a statement changed, without the ids of what it created, which go
    /// by the order of the rows.
    fn summary(changes: &WriteChanges) -> Vec<String> {
        let node = |n: &NodeValue| format!("{:?} {:?}", n.labels, n.properties);
        let end = |id: &EntityId| match changes.upserted_nodes.iter().find(|n| n.id == *id) {
            Some(n) => node(n),
            None => format!("{id:?}"),
        };
        let rel = |r: &RelValue| {
            let (from, to) = (end(&r.start), end(&r.end));
            format!("{from} -{}-> {to} {:?}", r.rel_type, r.properties)
        };
        let mut out: Vec<String> = changes
            .upserted_nodes
            .iter()
            .map(|n| format!("node {}", node(n)))
            .collect();
        out.extend(
            changes
                .deleted_nodes
                .iter()
                .map(|id| format!("gone {id:?}")),
        );
        out.extend(
            changes
                .created_rels
                .iter()
                .map(|r| format!("new {}", rel(r))),
        );
        out.extend(
            changes
                .deleted_rels
                .iter()
                .map(|r| format!("cut {}", rel(r))),
        );
        out.sort();
        out
    }

    /// One step of a statement: a lookup of some kind, and a change.
    fn step() -> impl Strategy<Value = String> {
        let label = || prop_oneof![3 => Just("L"), 1 => Just("M"), 1 => Just("U")];
        // Some equal a stored value of the other number type, some none.
        let value = || prop_oneof![3 => (0..8i64).prop_map(|n| n.to_string()), 1 => (0..8i64).prop_map(|n| format!("{n}.0"))];
        // A list compares with a list item by item, across number types.
        let list = || prop_oneof![Just("[1, 2]"), Just("[1.0, 2]"), Just("[1, 2.5]")];
        let any = || prop_oneof![4 => value(), 1 => list().prop_map(str::to_owned)];
        let found = (label(), value(), any(), 0..4).prop_map(|(l, a, b, kind)| match kind {
            0 => format!("MATCH (x:{l} {{k: {a}}})"),
            1 => format!("MATCH (x:{l} {{v: {b}}})"),
            2 => format!("MATCH (x:{l}) WHERE x.v >= {b}"),
            _ => format!("MATCH (x:{l}) WHERE x.v IN [{a}, {b}]"),
        });
        prop_oneof![
            2 => (label(), value(), any())
                .prop_map(|(l, k, v)| format!("CREATE (x:{l} {{k: {k}, v: {v}}})")),
            3 => (label(), value(), any())
                .prop_map(|(l, k, v)| format!("MERGE (x:{l} {{k: {k}}}) SET x.v = {v}")),
            2 => (label(), value(), label(), value()).prop_map(|(l, a, m, b)| format!(
                "MATCH (x:{l} {{k: {a}}}) MERGE (x)-[:R]->(y:{m} {{k: {b}}})"
            )),
            1 => (label(), value(), label(), value()).prop_map(|(l, a, m, b)| format!(
                "MATCH (x:{l} {{k: {a}}}), (y:{m} {{v: {b}}}) MERGE (x)-[:R]-(y)"
            )),
            6 => (found, any(), label(), 0..7).prop_map(|(found, v, l, kind)| match kind {
                0 => format!("{found} SET x.v = {v}"),
                1 => format!("{found} REMOVE x.v"),
                2 => format!("{found} SET x:{l}"),
                3 => format!("{found} REMOVE x:{l}"),
                4 => format!("{found} DETACH DELETE x"),
                5 => format!("{found} OPTIONAL MATCH (x)-[:R]->(y) SET y.v = {v}"),
                _ => format!("{found} WITH count(x) AS n CREATE (x:U {{k: 100 + n, v: n}})"),
            }),
        ]
    }

    proptest! {
        #![proptest_config(acetone_testkit::cases(300))]

        /// A statement changes the same things whether its lookups are served
        /// or scanned for, and whenever the graph is loaded.
        #[test]
        fn lookups_after_a_change_find_what_a_scan_finds(
            steps in proptest::collection::vec(step(), 1..7),
            most_reads in 0..12usize,
            both in any::<bool>(),
        ) {
            let statement = steps.join(" WITH count(*) AS c ");
            let (_dir, repo) = graph(both);
            let snapshot = repo.workspace_snapshot().expect("snapshot");
            let schema = snapshot.schema_entries().expect("schema");
            let memory = GraphSnapshot::from_records_with_schema(
                &snapshot.nodes().expect("nodes"),
                &snapshot.edges().expect("edges"),
                &schema,
            );
            let scanned = run(&statement, &schema, &Scans(&memory));
            prop_assert_eq!(&run(&statement, &schema, &memory), &scanned, "{}", &statement);
            let never = WriteSource::new(&snapshot, &schema, ReadLimits::default());
            never.most_reads.set(usize::MAX);
            prop_assert_eq!(&run(&statement, &schema, &never), &scanned, "{}", &statement);
            let soon = WriteSource::new(&snapshot, &schema, ReadLimits::default());
            soon.most_reads.set(most_reads);
            prop_assert_eq!(&run(&statement, &schema, &soon), &scanned, "{}", &statement);
            prop_assert!(never.take_error().is_none() && soon.take_error().is_none());
        }
    }

    #[test]
    fn the_graph_is_loaded_once_that_is_cheaper() {
        let (_dir, repo) = graph(false);
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let schema = snapshot.schema_entries().expect("schema");
        let source = || WriteSource::new(&snapshot, &schema, ReadLimits::default());
        let id = snapshot.nodes().expect("nodes")[0].clone().0;
        let id = EntityId::from_bytes(id.encode().expect("id"));

        // Nodes read one at a time, by whichever way.
        type Read<'r> = &'r dyn Fn(&WriteSource<'_>);
        let reads: [Read; 3] = [
            &|s| assert!(s.node(&id).is_some()),
            &|s| assert_eq!(s.expand(&id, Direction::Out, &[]).len(), 1),
            &|s| {
                assert_eq!(
                    s.nodes_by_key("L", &[Value::Int(1)]).map_or(0, |n| n.len()),
                    1
                )
            },
        ];
        for read in reads {
            let source = source();
            read(&source);
            assert!(source.loaded().is_none());
            for _ in 0..FREE_READS {
                read(&source);
            }
            // The graph is small, so the first size asked for is the last.
            read(&source);
            read(&source);
            assert!(source.loaded().is_some());
        }

        // A second scan, though not one that the first stopped short of.
        let stopped = source();
        for _ in 0..3 {
            stopped.visit_nodes(&[], &mut |_| ControlFlow::Break(()));
        }
        assert!(stopped.loaded().is_none());
        assert_eq!(stopped.all_nodes().len(), 18);
        assert!(stopped.loaded().is_none());
        assert_eq!(stopped.all_nodes().len(), 18);
        assert!(stopped.loaded().is_some());

        // Nor does a declined lookup scan twice.
        let declined = source();
        let pin = [Value::String("a".into())];
        assert!(declined.nodes_by_key("U", &pin).is_none());
        assert!(declined.loaded().is_none());
        declined.all_nodes();
        assert!(
            declined
                .nodes_by_key("U", &pin)
                .is_some_and(|nodes| nodes.is_empty())
        );

        // Past the deadline it is not loaded, and the store still answers.
        let limits = ReadLimits {
            deadline: Some(std::time::Instant::now()),
            ..ReadLimits::default()
        };
        let late = WriteSource::new(&snapshot, &schema, limits);
        late.all_nodes();
        assert_eq!(late.all_nodes().len(), 18);
        assert!(late.loaded().is_none());
    }
}
