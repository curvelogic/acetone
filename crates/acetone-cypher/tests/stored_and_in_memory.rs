//! The same statements on a stored graph and on the same graph in memory
//! (bead acetone-953m.3). The graph in memory has no schema, so nothing there
//! is looked up by key or by index: every match is a scan. That makes it the
//! check on the stored graph, whose lookups, record decoding and edge maps all
//! have to give what the scan gives.
//!
//! A read runs a third way, on the [`GraphSnapshot`] that a write reads from
//! once that is cheaper than reading the store.

use std::collections::BTreeMap;

use acetone_cypher::ast::Direction;
use acetone_cypher::bind::{BindMode, Catalogue, bind};
use acetone_cypher::exec::value::NodeValue;
use acetone_cypher::exec::{
    GraphSnapshot, GraphSource, MemoryGraph, SingleVersion, StoreBackedSource, Value,
    catalogue_from_schema, execute, execute_write, run_query,
};
use acetone_cypher::session::{Outcome, Session};
use acetone_graph::repo::{InitOptions, Repository, Snapshot};
use acetone_model::Value as MV;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};

#[path = "common/show.rs"]
mod show;
use show::{rows, show_node, show_rel};

type Props = Vec<(&'static str, MV)>;

/// A node: its primary label, its other labels, its key and its other
/// properties.
type Node = (&'static str, &'static [&'static str], Vec<MV>, Props);

/// An edge: the nodes it joins, by their place in [`nodes`], its type, its
/// discriminator (null for a type with none) and its other properties.
type Edge = (usize, &'static str, usize, MV, Props);

fn text(s: &str) -> MV {
    MV::String(s.into())
}

/// The key properties of a label.
fn key_names(label: &str) -> &'static [&'static str] {
    match label {
        "Person" => &["id"],
        "City" => &["name"],
        "Room" => &["floor", "door"],
        other => panic!("{other} has no key here"),
    }
}

fn nodes() -> Vec<Node> {
    let person =
        |id, labels: &'static [&'static str], props| ("Person", labels, vec![MV::Int(id)], props);
    let city = |name, props| ("City", &[][..], vec![text(name)], props);
    let room = |floor, door, props| ("Room", &[][..], vec![text(floor), MV::Int(door)], props);
    vec![
        person(
            1,
            &["Admin"],
            vec![
                ("name", text("Ann")),
                ("age", MV::Int(40)),
                ("badge", MV::Int(7)),
                ("score", MV::Int(1)),
                ("token", MV::Bytes(vec![0xab, 1])),
                ("tags", MV::List(vec![text("a"), text("b")])),
            ],
        ),
        person(
            2,
            &[],
            vec![
                ("name", text("Bob")),
                ("age", MV::Int(25)),
                ("score", MV::Float(1.0)),
            ],
        ),
        person(
            3,
            &["Admin", "Guest"],
            vec![
                ("name", text("Cy")),
                ("age", MV::Int(40)),
                ("score", MV::Float(2.5)),
                ("tags", MV::List(vec![])),
            ],
        ),
        person(4, &[], vec![("name", text("Ann")), ("score", text("high"))]),
        person(-5, &["Guest"], vec![("age", MV::Int(0))]),
        city(
            "Lyon",
            vec![("size", MV::Int(500)), ("inland", MV::Bool(true))],
        ),
        city(
            "Nice",
            vec![("size", MV::Int(300)), ("inland", MV::Bool(false))],
        ),
        city("Århus", vec![]),
        room("ground", 1, vec![("seats", MV::Int(4))]),
        room("ground", 2, vec![("seats", MV::Int(4))]),
        room("first", 1, vec![("seats", MV::Int(12))]),
    ]
}

fn edges() -> Vec<Edge> {
    vec![
        (0, "KNOWS", 1, MV::Null, vec![("since", MV::Int(2001))]),
        (1, "KNOWS", 2, MV::Null, vec![("since", MV::Int(2005))]),
        (2, "KNOWS", 0, MV::Null, vec![]),
        (2, "KNOWS", 3, MV::Null, vec![("since", MV::Float(2001.0))]),
        // A loop.
        (3, "KNOWS", 3, MV::Null, vec![("since", MV::Int(1999))]),
        (0, "LIVES_IN", 5, MV::Null, vec![]),
        (1, "LIVES_IN", 5, MV::Null, vec![]),
        (2, "LIVES_IN", 6, MV::Null, vec![]),
        // More than one edge between the same two nodes.
        (0, "BOOKED", 8, text("mon"), vec![("hours", MV::Int(2))]),
        (0, "BOOKED", 8, text("tue"), vec![("hours", MV::Int(3))]),
        (1, "BOOKED", 8, text("mon"), vec![("hours", MV::Int(1))]),
        (1, "BOOKED", 10, text("fri"), vec![]),
        // City 5 has edges of several types coming in, and their order by
        // type is not their order by where they start.
        (8, "IN", 5, MV::Null, vec![]),
        (10, "IN", 5, MV::Null, vec![]),
        (3, "ADMIRES", 5, MV::Null, vec![]),
    ]
}

fn schema() -> Vec<SchemaEntry> {
    let label = |name: &str, types: &[(&str, PropertyType)]| SchemaEntry::Label {
        name: name.into(),
        def: LabelDef::new(
            key_names(name).iter().map(|k| k.to_string()).collect(),
            types.iter().map(|(p, t)| (p.to_string(), *t)).collect(),
            [],
            [],
        )
        .expect("label"),
    };
    let index = |name: &str, label: &str, properties: &[&str]| SchemaEntry::Index {
        name: name.into(),
        def: IndexDef::new(label, properties.iter().map(|p| p.to_string()).collect())
            .expect("index"),
    };
    let mut entries = vec![
        label(
            "Person",
            &[("id", PropertyType::Int), ("name", PropertyType::String)],
        ),
        label(
            "City",
            &[("name", PropertyType::String), ("size", PropertyType::Int)],
        ),
        label(
            "Room",
            &[("floor", PropertyType::String), ("door", PropertyType::Int)],
        ),
        index("person_name", "Person", &["name"]),
        index("person_age", "Person", &["age"]),
        // Of no declared type, and holding more than one.
        index("person_score", "Person", &["score"]),
        index("person_token", "Person", &["token"]),
        index("person_name_age", "Person", &["name", "age"]),
        index("city_size", "City", &["size"]),
    ];
    for secondary in ["Admin", "Guest"] {
        entries.push(SchemaEntry::Label {
            name: secondary.into(),
            def: LabelDef::new(
                vec!["badge".into()],
                [("badge".to_owned(), PropertyType::Int)].into(),
                [],
                [],
            )
            .expect("label"),
        });
    }
    for (name, discriminator) in [
        ("KNOWS", None),
        ("LIVES_IN", None),
        ("BOOKED", Some("day".to_owned())),
        ("IN", None),
        ("ADMIRES", None),
    ] {
        entries.push(SchemaEntry::RelType {
            name: name.into(),
            def: RelTypeDef::new(discriminator, BTreeMap::new(), []).expect("type"),
        });
    }
    entries
}

fn model_map(props: Props) -> BTreeMap<String, MV> {
    props.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

fn stored() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    let mut txn = repo.begin_write().expect("begin");
    for entry in schema() {
        txn.put_schema(&entry).expect("schema");
    }
    let mut keys = Vec::new();
    for (label, others, key, props) in nodes() {
        let key = NodeKey::new(label, key).expect("key");
        let others = others.iter().map(|l| l.to_string());
        txn.put_node(&key, &NodeRecord::new(others, model_map(props)))
            .expect("node");
        keys.push(key);
    }
    for (from, rel_type, to, discriminator, props) in edges() {
        let key = EdgeKey::new(
            keys[from].clone(),
            rel_type,
            keys[to].clone(),
            discriminator,
        )
        .expect("edge");
        txn.put_edge(&key, &EdgeRecord::new(model_map(props)))
            .expect("edge");
    }
    txn.save().expect("save");
    (dir, repo)
}

fn runtime_value(value: MV) -> Value {
    match value {
        MV::Null => Value::Null,
        MV::Bool(b) => Value::Bool(b),
        MV::Int(n) => Value::Int(n),
        MV::Float(x) => Value::Float(x),
        MV::String(s) => Value::String(s),
        MV::List(items) => Value::List(items.into_iter().map(runtime_value).collect()),
        other => Value::Stored(other),
    }
}

fn in_memory() -> MemoryGraph {
    let runtime_map = |props: Props| -> BTreeMap<String, Value> {
        props
            .into_iter()
            .map(|(k, v)| (k.to_owned(), runtime_value(v)))
            .collect()
    };
    let mut graph = MemoryGraph::new();
    let mut ids = Vec::new();
    for (label, others, key, mut props) in nodes() {
        props.extend(key_names(label).iter().copied().zip(key));
        let labels = std::iter::once(label).chain(others.iter().copied());
        ids.push(graph.add_node(labels, runtime_map(props)));
    }
    for (from, rel_type, to, discriminator, mut props) in edges() {
        if rel_type == "BOOKED" {
            props.push(("day", discriminator));
        }
        graph.add_rel(&ids[from], rel_type, &ids[to], runtime_map(props));
    }
    graph
}

/// Each query, and how many rows it gives. The count shows that the answer is
/// not merely the same nothing three times over. A query that ends in an
/// `ORDER BY` here orders every row, so its rows are compared in order.
const READS: &[(usize, &str)] = &[
    // Scans, by one label, several, and none.
    (11, "MATCH (n) RETURN n"),
    (5, "MATCH (n:Person) RETURN n"),
    (2, "MATCH (n:Admin) RETURN n, labels(n)"),
    (1, "MATCH (n:Guest:Admin) RETURN n"),
    (
        1,
        "MATCH (n:Person) WHERE n:Admin AND NOT n:Guest RETURN n.id",
    ),
    // Keys: whole, across number types, missing, and in part.
    (1, "MATCH (n:Person {id: 3}) RETURN n"),
    (1, "MATCH (n:Person {id: 3.0}) RETURN n"),
    (1, "MATCH (n:Person {id: -5}) RETURN properties(n), keys(n)"),
    (0, "MATCH (n:Person {id: 99}) RETURN n"),
    (0, "MATCH (n:Person {id: '3'}) RETURN n"),
    (1, "MATCH (c:City {name: 'Århus'}) RETURN c, c.size"),
    (1, "MATCH (r:Room {floor: 'ground', door: 2}) RETURN r"),
    (2, "MATCH (r:Room {floor: 'ground'}) RETURN r"),
    (
        2,
        "MATCH (n:Person) WHERE n.id IN [1, 2.0, 7, null] RETURN n.id",
    ),
    // A key looked up through a label the node bears second.
    (1, "MATCH (n:Admin {id: 1}) RETURN n"),
    // The key of a label that the node bears second, so no key of the graph.
    (1, "MATCH (n:Admin {badge: 7}) RETURN n"),
    // A byte string is equal to its text, which is not how it is stored.
    (
        1,
        "MATCH (n:Person) WHERE n.token = 'ab01' RETURN n.id, n.token",
    ),
    // Indexes: equality, across types, in part, and ranges.
    (2, "MATCH (n:Person {name: 'Ann'}) RETURN n"),
    (1, "MATCH (n:Person {name: 'Ann', age: 40}) RETURN n"),
    (2, "MATCH (n:Person {score: 1}) RETURN n.id, n.score"),
    (2, "MATCH (n:Person {score: 1.0}) RETURN n.id, n.score"),
    (1, "MATCH (n:Person {score: 'high'}) RETURN n"),
    (3, "MATCH (n:Person) WHERE n.score >= 1 RETURN n.id"),
    (
        3,
        "MATCH (n:Person) WHERE n.age > 0 AND n.age <= 40 RETURN n.id",
    ),
    (
        1,
        "MATCH (n:Person) WHERE n.name > 'Ann' AND n.name < 'C' RETURN n.id",
    ),
    (
        3,
        "MATCH (n:Person) WHERE n.name STARTS WITH 'A' OR n.age = 25 RETURN n.id",
    ),
    (1, "MATCH (c:City) WHERE c.size < 400 RETURN c.name"),
    (
        2,
        "MATCH (n:Person) WHERE n.age = 40 AND n.name <> 'Bob' RETURN n.id",
    ),
    // What is not there.
    (1, "MATCH (n:Person) WHERE n.age IS NULL RETURN n.id"),
    (
        5,
        "MATCH (n:Person) RETURN n.id, n.nothing, n.tags, size(n.tags)",
    ),
    // Edges each way, by type, and by what they hold.
    (15, "MATCH (a)-[r]->(b) RETURN a, r, b"),
    (15, "MATCH (a)<-[r]-(b) RETURN a, r, b"),
    // The loop is found once, not once each way.
    (29, "MATCH (a)-[r]-(b) RETURN a, type(r), b"),
    (
        5,
        "MATCH (n)-[r]->(c:City {name: 'Lyon'}) RETURN type(r), n",
    ),
    (
        5,
        "MATCH (c:City {name: 'Lyon'})<-[r]-(n) RETURN type(r), n",
    ),
    (
        3,
        "MATCH (:Person {id: 1})-[r:BOOKED|LIVES_IN]->(x) RETURN r, x",
    ),
    (
        2,
        "MATCH (p)-[r:BOOKED {day: 'mon'}]->(room) RETURN p.id, r.day, r.hours, room",
    ),
    (
        2,
        "MATCH (a)-[r:KNOWS {since: 2001}]->(b) RETURN a.id, r.since, b.id",
    ),
    (1, "MATCH (a)-[r]->(a) RETURN a.id, r"),
    (
        2,
        "MATCH (a:Person)-[:LIVES_IN]->(c)<-[:LIVES_IN]-(b) RETURN a.id, b.id, c.name",
    ),
    (15, "MATCH ()-[r]->() RETURN startNode(r), endNode(r)"),
    // Paths.
    (
        4,
        "MATCH p = (:Person {id: 1})-[:KNOWS*1..3]->(x) RETURN p, length(p)",
    ),
    (
        6,
        "MATCH p = (:Person {id: 2})-[:KNOWS*0..2]-(x) RETURN nodes(p), relationships(p)",
    ),
    (3, "MATCH (a:City)<-[:LIVES_IN*0..1]-(x:Person) RETURN a, x"),
    // OPTIONAL MATCH, WITH and UNWIND.
    (
        7,
        "MATCH (n:Person) OPTIONAL MATCH (n)-[r:BOOKED]->(x) RETURN n.id, r, x",
    ),
    (
        3,
        "MATCH (c:City) OPTIONAL MATCH (c)<-[:LIVES_IN]-(p {age: 40}) RETURN c.name, p.id",
    ),
    (
        2,
        "MATCH (n:Person) WITH n.name AS name, count(*) AS many WHERE many > 1 OR name = 'Cy' RETURN name, many",
    ),
    (
        3,
        "UNWIND [1, 3, 99] AS id OPTIONAL MATCH (n:Person {id: id}) RETURN id, n",
    ),
    (2, "MATCH (n:Person) UNWIND n.tags AS tag RETURN n.id, tag"),
    (4, "MATCH (n:Person) WHERE (n)-[:KNOWS]->() RETURN n.id"),
    // DISTINCT and the aggregates, whose lists come in no set order.
    (4, "MATCH (n:Person) RETURN DISTINCT n.age"),
    (4, "MATCH (n:Person) RETURN DISTINCT n.name"),
    (
        4,
        "MATCH (n:Person)-[r]->() WITH type(r) AS t, collect(DISTINCT n.id) AS ids UNWIND ids AS id WITH t, count(id) AS many RETURN t, many",
    ),
    (
        1,
        "MATCH (n:Person) RETURN count(n), count(n.age), count(DISTINCT n.age), sum(n.age), avg(n.age), min(n.age), max(n.age)",
    ),
    (
        5,
        "MATCH (n:Person) WITH n ORDER BY n.id WITH collect(n) AS people UNWIND people AS n RETURN n.id, size(people)",
    ),
    // ORDER BY, SKIP and LIMIT.
    (
        5,
        "MATCH (n:Person) RETURN n.id, n.age ORDER BY n.age DESC, n.id",
    ),
    (
        5,
        "MATCH (n:Person) RETURN n.id, n.score ORDER BY n.score, n.id",
    ),
    (
        2,
        "MATCH (n:Person) RETURN n.name AS name, n.id AS id ORDER BY name, id SKIP 1 LIMIT 2",
    ),
    (
        3,
        "MATCH (n:Person) WHERE n.age >= 0 RETURN n.id ORDER BY n.id DESC LIMIT 3",
    ),
];

fn in_order(query: &str) -> bool {
    query
        .rsplit_once("RETURN")
        .is_some_and(|(_, last)| last.contains("ORDER BY"))
}

#[test]
fn a_read_gives_the_same_rows_stored_and_in_memory() {
    let (_dir, repo) = stored();
    let memory = in_memory();
    let session = Session::new(&repo);
    let entries = schema();
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let loaded = loaded(&snapshot, &entries);
    let catalogue = catalogue_from_schema(entries);
    let none = BTreeMap::new();

    let mut wrong = Vec::new();
    for &(count, query) in READS {
        let ordered = in_order(query);
        let expected = run_query(query, &memory, &none)
            .map(|r| rows(&r, ordered))
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        if expected.len() != count {
            wrong.push(format!(
                "{query}\n  in memory: {} rows, not {count}",
                expected.len()
            ));
        }
        let from_store = match session.run(query) {
            Ok(Outcome::Read(result)) => rows(&result, ordered),
            Ok(Outcome::Write(_)) => panic!("{query}: a read"),
            Err(e) => vec![e.to_string()],
        };
        let parsed = acetone_cypher::parse(query).expect("parses");
        let bound = bind(query, &parsed, &catalogue, BindMode::Strict).expect("binds");
        let from_loaded = match execute(&bound, &loaded, &none) {
            Ok(result) => rows(&result, ordered),
            Err(e) => vec![e.to_string()],
        };
        for (how, found) in [("stored", from_store), ("loaded", from_loaded)] {
            if found != expected {
                wrong.push(format!(
                    "{query}\n  in memory: {expected:#?}\n  {how}: {found:#?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn loaded(snapshot: &Snapshot<'_>, schema: &[SchemaEntry]) -> GraphSnapshot {
    let nodes = snapshot.nodes().expect("nodes");
    let edges = snapshot.edges().expect("edges");
    GraphSnapshot::from_records_with_schema(&nodes, &edges, schema)
}

/// Each write, with the rows it returns. They cover each clause that writes,
/// on what a lookup finds and on what a scan does.
const WRITES: &[(usize, &str)] = &[
    (
        1,
        "CREATE (n:Person {id: 6, name: 'Di', age: 1 + 1}) RETURN n",
    ),
    (
        0,
        "UNWIND [7, 8] AS id CREATE (:Person {id: id})-[:KNOWS {since: id}]->(:City {name: 'c' + toString(id)})",
    ),
    (
        2,
        "MATCH (a:Person {id: 4}), (r:Room {floor: 'ground'}) CREATE (a)-[b:BOOKED {day: 'sun'}]->(r) RETURN a, b, r",
    ),
    (
        1,
        "MATCH (n:Person {id: 1}) SET n.age = 41, n.name = null RETURN n",
    ),
    (
        2,
        "MATCH (n:Person {name: 'Ann'}) SET n.name = 'Bob' WITH n MATCH (m:Person {name: 'Bob'}) RETURN DISTINCT n.id",
    ),
    (
        1,
        "MATCH (n:Person {id: 2}) SET n += {score: 1, tags: ['x'], age: null} RETURN n",
    ),
    (
        1,
        "MATCH (n:Person {id: 3}) SET n = {id: 3, name: 'Only'} RETURN n",
    ),
    (1, "MATCH (n:Admin {id: 3}) REMOVE n:Admin, n.tags RETURN n"),
    (
        4,
        "MATCH ()-[r:KNOWS]->() WHERE r.since IS NOT NULL SET r.since = r.since + 1 RETURN r",
    ),
    (
        1,
        "MATCH ()-[r:BOOKED {day: 'tue'}]->() SET r = {day: 'tue', note: 'moved'} RETURN r",
    ),
    (
        1,
        "MERGE (n:Person {id: 3}) ON CREATE SET n.new = true ON MATCH SET n.new = false RETURN n",
    ),
    (
        1,
        "MERGE (n:Person {id: 30}) ON CREATE SET n.new = true ON MATCH SET n.new = false RETURN n",
    ),
    (
        3,
        "MATCH (c:City), (p:Person {id: 2}) MERGE (c)<-[r:LIVES_IN]-(p) RETURN c.name, p.id",
    ),
    (
        1,
        "MATCH (a:Person {id: 2}), (b:Person {id: 4}) MERGE (a)-[r:KNOWS]-(b) RETURN startNode(r).id",
    ),
    (
        0,
        "MATCH (:Person {id: 1})-[r:BOOKED {day: 'mon'}]->() DELETE r",
    ),
    (0, "MATCH (n:Person {id: 3}) DETACH DELETE n"),
    (
        0,
        "MATCH (n:Person {id: -5}) DELETE n CREATE (:Person {id: -5, name: 'again'})",
    ),
    (0, "MATCH (n) DETACH DELETE n"),
    (
        1,
        "MATCH (n:Person) SET n.seen = n.age RETURN count(n.seen)",
    ),
    (
        3,
        "MATCH (n:Person)-[:LIVES_IN]->(c) SET c.people = coalesce(c.people, 0) + 1 RETURN n.id",
    ),
];

#[test]
fn a_write_leaves_the_same_graph_stored_and_in_memory() {
    let none = BTreeMap::new();
    let untouched = everything(&in_memory());
    let mut wrong = Vec::new();
    for &(count, statement) in WRITES {
        let mut memory = in_memory();
        let parsed = acetone_cypher::parse(statement).expect("parses");
        let bound =
            bind(statement, &parsed, &Catalogue::empty(), BindMode::Lenient).expect("binds");
        let (result, changes) = execute_write(&bound, &SingleVersion::new(&memory), &none)
            .unwrap_or_else(|e| panic!("{statement}: {e}"));
        memory.apply(&changes);
        let expected = (rows(&result, false), everything(&memory));
        assert!(expected.1 != untouched, "{statement}: changes nothing");
        if expected.0.len() != count {
            wrong.push(format!(
                "{statement}\n  in memory: {} rows, not {count}",
                expected.0.len()
            ));
        }

        let (_dir, repo) = stored();
        let result = match Session::new(&repo).run(statement) {
            Ok(Outcome::Write(result)) => rows(&result, false),
            Ok(Outcome::Read(_)) => panic!("{statement}: a write"),
            Err(e) => vec![e.to_string()],
        };
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let store = StoreBackedSource::new(&snapshot, &schema());
        let found = (result, everything(&store));
        assert!(store.take_error().is_none(), "{statement}");
        if found != expected {
            wrong.push(format!(
                "{statement}\n  in memory: {:#?}\n  stored: {:#?}\n  only in memory: {:#?}\n  only stored: {:#?}",
                expected.0,
                found.0,
                without(&expected.1, &found.1),
                without(&found.1, &expected.1),
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn without<'a>(all: &'a [String], other: &[String]) -> Vec<&'a String> {
    all.iter().filter(|line| !other.contains(line)).collect()
}

/// Every node of a graph, and every relationship with the nodes it joins.
fn everything(graph: &dyn GraphSource) -> Vec<String> {
    let mut out = Vec::new();
    for node in graph.all_nodes() {
        out.push(show_node(&node));
        for (rel, end) in graph.expand(&node.id, Direction::Out, &[]) {
            out.push(format!(
                "{} -{}-> {}",
                show_node(&node),
                show_rel(&rel),
                show_node(&end)
            ));
        }
    }
    out.sort();
    out
}

/// The graph in memory, the stored one and the loaded one list the same
/// relationships of a node, each once, and each lists them the same way each
/// time. The order itself is the source's own ([`GraphSource::expand`]): the
/// stored graph and the loaded one list the edges that come in to one node
/// differently.
#[test]
fn the_order_of_incoming_relationships_is_each_sources_own() {
    let (_dir, repo) = stored();
    let entries = schema();
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let store = StoreBackedSource::new(&snapshot, &entries);
    let loaded = loaded(&snapshot, &entries);
    let memory = in_memory();

    let listed = |graph: &dyn GraphSource, direction, types: &[String]| -> Vec<Vec<String>> {
        let mut nodes = graph.all_nodes();
        nodes.sort_by_key(show_node);
        let list = |node: &NodeValue| -> Vec<String> {
            graph
                .expand(&node.id, direction, types)
                .iter()
                .map(|(rel, end)| format!("{} {}", show_rel(rel), show_node(end)))
                .collect()
        };
        let once: Vec<_> = nodes.iter().map(list).collect();
        assert_eq!(once, nodes.iter().map(list).collect::<Vec<_>>());
        once
    };
    let sorted = |mut lists: Vec<Vec<String>>| {
        lists.iter_mut().for_each(|list| list.sort());
        lists
    };
    for direction in [Direction::Out, Direction::In, Direction::Undirected] {
        for types in [
            vec![],
            vec!["KNOWS".into()],
            vec!["IN".into(), "BOOKED".into()],
        ] {
            let expected = sorted(listed(&memory, direction, &types));
            assert!(expected.iter().any(|list| !list.is_empty()));
            for graph in [&store as &dyn GraphSource, &loaded] {
                let found = sorted(listed(graph, direction, &types));
                assert_eq!(found, expected, "{direction:?} {types:?}");
            }
        }
    }
    assert_ne!(
        listed(&store, Direction::In, &[]),
        listed(&loaded, Direction::In, &[]),
        "the two orders agree now: say so on `GraphSource::expand`"
    );
}
