//! The read-only scenarios of the corpus, run on a stored graph as well (bead
//! acetone-953m.3). The harness runs them on a graph in memory with no schema,
//! where every match is a scan. Here the scenario's graph is also stored, with
//! a key for each label that is some node's first, and an index on each
//! property of its nodes, and has to give the same rows. The rows are compared
//! as a set, also where the query orders them. What the TCK expects is the harness's business; this compares
//! the two graphs with each other, whatever the verdict on the scenario. Few
//! scenarios ask for anything an index or a key can look up: for those, see
//! `crates/acetone-cypher/tests/stored_and_in_memory.rs`.
//!
//! A TCK graph has no keys. A label takes one of its properties as its key if
//! that tells its nodes apart, and otherwise every node of it is given
//! another property that does. A node with no label is given one, and the
//! relationships of a type are numbered if two of them join the same nodes.
//! Both graphs get what is added, so a query sees it in both.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use acetone_cypher::ast::Query;
use acetone_cypher::bind::{BindMode, Catalogue, bind};
use acetone_cypher::exec::value::EntityId;
use acetone_cypher::exec::{
    GraphSource, MemoryGraph, SingleVersion, StoreBackedSource, Value, catalogue_from_schema,
    execute, execute_write,
};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value as MV;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_tck::ScenarioPlan;
use acetone_tck::scenario;

#[path = "../../crates/acetone-cypher/tests/common/show.rs"]
mod show;
use show::rows;

/// What the test adds to a fixture. No scenario uses these names.
const ADDED_KEY: &str = "addedKey";
const ADDED_NUMBER: &str = "addedNumber";
const ADDED_LABEL: &str = "AddedLabel";

type Props = BTreeMap<String, Value>;

struct Node {
    /// The first is the primary label.
    labels: Vec<String>,
    props: Props,
}

struct Rel {
    from: usize,
    rel_type: String,
    to: usize,
    props: Props,
}

/// A scenario's graph, with a key for each of its nodes.
struct Fixture {
    nodes: Vec<Node>,
    rels: Vec<Rel>,
    /// The key property of each primary label.
    keys: BTreeMap<String, String>,
    /// The types whose relationships had to be numbered.
    numbered: BTreeSet<String>,
    added: bool,
}

fn model(value: &Value) -> Option<MV> {
    Some(match value {
        Value::Null => MV::Null,
        Value::Bool(b) => MV::Bool(*b),
        Value::Int(n) => MV::Int(*n),
        Value::Float(x) => MV::Float(*x),
        Value::String(s) => MV::String(s.clone()),
        Value::List(items) => MV::List(items.iter().map(model).collect::<Option<_>>()?),
        _ => return None,
    })
}

fn without_nulls(props: &Props) -> Props {
    let mut props = props.clone();
    props.retain(|_, value| !value.is_null());
    props
}

impl Fixture {
    fn of(graph: &MemoryGraph) -> Fixture {
        let mut added = false;
        let mut place: BTreeMap<EntityId, usize> = BTreeMap::new();
        let mut nodes = Vec::new();
        for node in graph.all_nodes() {
            place.insert(node.id.clone(), nodes.len());
            let mut labels = node.labels;
            if labels.is_empty() {
                labels.push(ADDED_LABEL.into());
                added = true;
            }
            let props = without_nulls(&node.properties);
            nodes.push(Node { labels, props });
        }
        let mut keys = BTreeMap::new();
        for label in nodes
            .iter()
            .map(|n| n.labels[0].clone())
            .collect::<BTreeSet<_>>()
        {
            let mut of_label: Vec<&mut Node> =
                nodes.iter_mut().filter(|n| n.labels[0] == label).collect();
            let key = match natural_key(&of_label) {
                Some(key) => key,
                None => {
                    added = true;
                    for (i, node) in of_label.iter_mut().enumerate() {
                        let i = Value::Int(i as i64);
                        node.props.insert(ADDED_KEY.into(), i);
                    }
                    ADDED_KEY.into()
                }
            };
            keys.insert(label, key);
        }
        let mut rels: Vec<Rel> = graph
            .all_rels()
            .into_iter()
            .map(|rel| Rel {
                from: place[&rel.start],
                to: place[&rel.end],
                props: without_nulls(&rel.properties),
                rel_type: rel.rel_type,
            })
            .collect();
        let mut joined = BTreeSet::new();
        let numbered: BTreeSet<String> = rels
            .iter()
            .filter(|r| !joined.insert((r.from, r.rel_type.clone(), r.to)))
            .map(|r| r.rel_type.clone())
            .collect();
        for (i, rel) in rels.iter_mut().enumerate() {
            if numbered.contains(&rel.rel_type) {
                added = true;
                rel.props.insert(ADDED_NUMBER.into(), Value::Int(i as i64));
            }
        }
        Fixture {
            nodes,
            rels,
            keys,
            numbered,
            added,
        }
    }

    fn in_memory(&self) -> MemoryGraph {
        let mut graph = MemoryGraph::new();
        let ids: Vec<EntityId> = self
            .nodes
            .iter()
            .map(|n| graph.add_node(n.labels.iter().cloned(), n.props.clone()))
            .collect();
        for rel in &self.rels {
            let (from, to) = (&ids[rel.from], &ids[rel.to]);
            graph.add_rel(from, rel.rel_type.clone(), to, rel.props.clone());
        }
        graph
    }

    /// A key for each label, its properties' types where all its nodes agree,
    /// and an index on each property.
    fn schema(&self) -> Vec<SchemaEntry> {
        let mut entries = Vec::new();
        for (label, key) in &self.keys {
            let bearing = || self.nodes.iter().filter(|n| n.labels.contains(label));
            let names: BTreeSet<&String> = bearing().flat_map(|n| n.props.keys()).collect();
            let mut types = BTreeMap::new();
            for name in names {
                let mut held = bearing().filter_map(|n| n.props.get(name)).map(declared);
                let first = held.next().flatten();
                if let Some(first) = first
                    && held.all(|t| t == Some(first))
                {
                    types.insert(name.clone(), first);
                }
                let def = IndexDef::new(label.clone(), vec![name.clone()]).expect("index");
                entries.push(SchemaEntry::Index {
                    name: format!("{label}_{name}"),
                    def,
                });
            }
            entries.push(SchemaEntry::Label {
                name: label.clone(),
                def: LabelDef::new(vec![key.clone()], types, [], []).expect("label"),
            });
        }
        for name in self
            .rels
            .iter()
            .map(|r| &r.rel_type)
            .collect::<BTreeSet<_>>()
        {
            let number = self.numbered.contains(name).then(|| ADDED_NUMBER.into());
            entries.push(SchemaEntry::RelType {
                name: name.clone(),
                def: RelTypeDef::new(number, BTreeMap::new(), []).expect("type"),
            });
        }
        entries
    }

    /// `None` if a property holds what cannot be stored.
    fn stored(&self, schema: &[SchemaEntry]) -> Option<(tempfile::TempDir, Repository)> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("graph.git");
        let repo = Repository::init(&path, InitOptions::default()).expect("init");
        let mut txn = repo.begin_write().expect("begin");
        for entry in schema {
            txn.put_schema(entry).expect("schema");
        }
        let record = |props: &Props, apart: Option<&str>| -> Option<BTreeMap<String, MV>> {
            props
                .iter()
                .filter(|(name, _)| Some(name.as_str()) != apart)
                .map(|(name, value)| Some((name.clone(), model(value)?)))
                .collect()
        };
        let mut keys = Vec::new();
        for node in &self.nodes {
            let label = &node.labels[0];
            let name = &self.keys[label];
            let key = NodeKey::new(label.clone(), vec![model(&node.props[name])?]).expect("key");
            let others = node.labels[1..].iter().cloned();
            let record = NodeRecord::new(others, record(&node.props, Some(name))?);
            txn.put_node(&key, &record).expect("node");
            keys.push(key);
        }
        for rel in &self.rels {
            let (apart, number) = if self.numbered.contains(&rel.rel_type) {
                (Some(ADDED_NUMBER), model(&rel.props[ADDED_NUMBER])?)
            } else {
                (None, MV::Null)
            };
            let (from, to) = (keys[rel.from].clone(), keys[rel.to].clone());
            let key = EdgeKey::new(from, rel.rel_type.clone(), to, number).expect("edge");
            let record = EdgeRecord::new(record(&rel.props, apart)?);
            txn.put_edge(&key, &record).expect("edge");
        }
        txn.save().expect("save");
        Some((dir, repo))
    }
}

/// A property that every node here has, with a value of its own that can be a
/// key.
fn natural_key(nodes: &[&mut Node]) -> Option<String> {
    nodes[0]
        .props
        .keys()
        .find(|name| {
            // Of one type, since a key has a type.
            let mut seen = BTreeSet::new();
            let mut types = BTreeSet::new();
            let apart = nodes.iter().all(|n| match n.props.get(*name) {
                Some(Value::Int(i)) => types.insert("int") | seen.insert(i.to_string()),
                Some(Value::String(s)) => types.insert("string") | seen.insert(s.clone()),
                _ => false,
            });
            apart && types.len() == 1 && seen.len() == nodes.len()
        })
        .cloned()
}

fn declared(value: &Value) -> Option<PropertyType> {
    match value {
        Value::Bool(_) => Some(PropertyType::Bool),
        Value::Int(_) => Some(PropertyType::Int),
        Value::Float(_) => Some(PropertyType::Float),
        Value::String(_) => Some(PropertyType::String),
        _ => None,
    }
}

/// The scenario's graph, or `None` if it has none or acetone does not build
/// it.
fn built(plan: &ScenarioPlan) -> Option<MemoryGraph> {
    let mut graph = MemoryGraph::new();
    for setup in &plan.setup_queries {
        let parsed = acetone_cypher::parse(setup).ok()?;
        let bound = bind(setup, &parsed, &Catalogue::empty(), BindMode::Lenient).ok()?;
        let version = SingleVersion::new(&graph);
        let (_, changes) = execute_write(&bound, &version, &BTreeMap::new()).ok()?;
        graph.apply(&changes);
    }
    (!graph.all_nodes().is_empty()).then_some(graph)
}

fn answer(
    text: &str,
    parsed: &Query,
    catalogue: &Catalogue,
    graph: &dyn GraphSource,
    params: &BTreeMap<String, Value>,
) -> Result<Vec<String>, String> {
    let bound =
        bind(text, parsed, catalogue, BindMode::Lenient).map_err(|e| format!("bind: {e}"))?;
    let result = execute(&bound, graph, params).map_err(|e| format!("execute: {e}"))?;
    Ok(rows(&result, false))
}

#[test]
fn read_scenarios_give_the_same_rows_on_a_stored_graph() {
    let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/features"));
    let plans = scenario::load_all(root).expect("corpus loads");
    let (mut compared, mut unchanged, mut with_rows) = (0, 0, 0);
    let mut wrong = Vec::new();
    for plan in &plans {
        let Some(text) = &plan.query else { continue };
        let Ok(parsed) = acetone_cypher::parse(text) else {
            continue;
        };
        if parsed.clauses.iter().any(|c| c.is_write()) || plan.needs_procedures {
            continue;
        }
        let Some(graph) = built(plan) else { continue };
        let fixture = Fixture::of(&graph);
        let schema = fixture.schema();
        let Some((_dir, repo)) = fixture.stored(&schema) else {
            continue;
        };
        let (none, params) = (Catalogue::empty(), &plan.parameters);
        let expected = answer(text, &parsed, &none, &fixture.in_memory(), params);

        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let store = StoreBackedSource::new(&snapshot, &schema);
        let catalogue = catalogue_from_schema(schema.clone());
        let found = answer(text, &parsed, &catalogue, &store, params);
        if let Some(error) = store.take_error() {
            panic!("{} / {}: {error}", plan.feature_path, plan.scenario_name);
        }
        compared += 1;
        unchanged += usize::from(!fixture.added);
        with_rows += usize::from(expected.as_ref().is_ok_and(|rows| !rows.is_empty()));
        if found != expected {
            wrong.push(format!(
                "{} / {}\n{text}\n  in memory: {expected:#?}\n  stored: {found:#?}",
                plan.feature_path, plan.scenario_name
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} differ\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    // So that the comparison cannot quietly shrink to nothing: there were 647,
    // 145 and 540 when this was written.
    assert!(
        compared >= 600 && unchanged >= 130 && with_rows >= 500,
        "{compared} compared, {unchanged} of them with nothing added, {with_rows} with rows"
    );
}
