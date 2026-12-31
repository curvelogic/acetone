//! A query stores an integer as the float a property declares (ADR-0116), and
//! still finds one that is stored.

use std::collections::BTreeMap;

use acetone_cypher::session::{Outcome, Session};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use stored_schema::store_schema_as_0_7_0;

/// Definitions as an earlier version stored them.
#[path = "../../acetone-graph/tests/suite/common/stored_schema.rs"]
mod stored_schema;

/// `P` is keyed on `id`; `x` is unique, with an index if asked. `BY` has the
/// discriminator `by`, and `R` a property `w`. The key, `x`, `y`, `by` and `w`
/// are floats if `typed`.
fn declare(repo: &Repository, typed: bool, indexed: bool) {
    let types = |names: &[&str]| -> BTreeMap<String, PropertyType> {
        let names = names.iter().filter(|_| typed);
        names
            .map(|name| ((*name).to_owned(), PropertyType::Float))
            .collect()
    };
    let def = LabelDef::new(
        vec!["id".into()],
        types(&["id", "x", "y"]),
        [],
        ["x".into()],
    );
    let mut entries = vec![SchemaEntry::Label {
        name: "P".into(),
        def: def.expect("label"),
    }];
    for (name, disc, typed) in [("BY", Some("by"), "by"), ("R", None, "w")] {
        let def = RelTypeDef::new(disc.map(str::to_owned), types(&[typed]), vec![]);
        entries.push(SchemaEntry::RelType {
            name: name.into(),
            def: def.expect("type"),
        });
    }
    if indexed {
        entries.push(SchemaEntry::Index {
            name: "p_x".into(),
            def: IndexDef::new("P", vec!["x".into()]).expect("index"),
        });
    }
    // Only an earlier version declares a key with no type.
    store_schema_as_0_7_0(repo, &entries[..1]);
    let mut txn = repo.begin_write().expect("begin");
    for entry in &entries[1..] {
        txn.put_schema(entry).expect("schema");
    }
    txn.save().expect("save");
}

fn repo(typed: bool, indexed: bool) -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    declare(&repo, typed, indexed);
    (dir, repo)
}

/// A repository whose floats were declared over the integers there: node 1
/// with `x` 5, and `BY` 7 from it to itself.
fn old_repo(indexed: bool) -> (tempfile::TempDir, Repository) {
    let (dir, repo) = repo(false, indexed);
    run(&repo, "CREATE (n:P {id: 1, x: 5})-[:BY {by: 7}]->(n)").expect("create");
    declare(&repo, true, indexed);
    (dir, repo)
}

fn run(repo: &Repository, query: &str) -> Result<Vec<Vec<String>>, String> {
    let outcome = Session::new(repo).run(query).map_err(|e| e.to_string())?;
    let (Outcome::Write(result) | Outcome::Read(result)) = outcome;
    let row = |row: &Vec<acetone_cypher::exec::Value>| row.iter().map(|v| v.format()).collect();
    Ok(result.rows.iter().map(row).collect())
}

type Stored = (Vec<(NodeKey, NodeRecord)>, Vec<(EdgeKey, EdgeRecord)>);

fn stored(repo: &Repository) -> Stored {
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    (
        snapshot.nodes().expect("nodes"),
        snapshot.edges().expect("edges"),
    )
}

fn ids(repo: &Repository) -> Vec<Value> {
    stored(repo)
        .0
        .iter()
        .map(|(key, _)| key.key()[0].clone())
        .collect()
}

fn discs(repo: &Repository) -> Vec<Value> {
    stored(repo)
        .1
        .iter()
        .map(|(key, _)| key.disc().clone())
        .collect()
}

#[test]
fn every_clause_stores_the_float() {
    for query in [
        "CREATE (n:P {id: 1, x: 2})-[:R {w: 3}]->(n)",
        "CREATE (n:P {id: 1})-[r:R]->(n) SET n.x = 2, r.w = 3",
        "CREATE (n:P {id: 1})-[r:R]->(n) SET n = {id: 1, x: 2}, r = {w: 3}",
        "CREATE (n:P {id: 1})-[r:R]->(n) SET n += {id: 1.0, x: 2}, r += {w: 3}",
        "MERGE (n:P {id: 1}) ON CREATE SET n.x = 2 MERGE (n)-[r:R]->(n) ON CREATE SET r.w = 3",
    ] {
        let (_dir, repo) = repo(true, false);
        run(&repo, query).unwrap_or_else(|e| panic!("{query}: {e}"));
        let (nodes, edges) = stored(&repo);
        assert_eq!(ids(&repo), [Value::Float(1.0)], "{query}");
        assert_eq!(nodes[0].1.properties()["x"], Value::Float(2.0), "{query}");
        assert_eq!(edges[0].1.properties()["w"], Value::Float(3.0), "{query}");
        // Writing the key again, as either number, is no change of it.
        for id in ["1", "1.0"] {
            run(&repo, &format!("MATCH (n:P) SET n = {{id: {id}, y: 1}}")).expect(query);
        }
        let shown = run(&repo, "MATCH (n:P {id: 1}) RETURN n.id, n.x, n.y").expect("read");
        assert_eq!(shown, [["1.0", "null", "1.0"]], "{query}");
        assert_eq!(
            run(&repo, "MERGE (n:P {id: 1}) RETURN n.y").expect(query),
            [["1.0"]]
        );
        assert_eq!(ids(&repo).len(), 1);
    }
}

#[test]
fn a_second_node_or_relationship_under_the_other_number_is_refused() {
    let (_dir, new) = repo(true, false);
    run(&new, "CREATE (n:P {id: 1})-[:BY {by: 7}]->(n)").expect("create");
    assert_eq!(discs(&new), [Value::Float(7.0)]);
    let (_dir, old) = old_repo(false);
    for repo in [&new, &old] {
        let before = stored(repo);
        for number in ["1", "1.0"] {
            let query = format!("CREATE (:P {{id: {number}}})");
            let error = run(repo, &query).expect_err("the same key");
            assert!(error.contains("conflicts with an existing node"), "{error}");
        }
        for number in ["7", "7.0"] {
            let query = format!("MATCH (n:P) CREATE (n)-[:BY {{by: {number}}}]->(n)");
            let error = run(repo, &query).expect_err("the same relationship");
            assert!(error.contains("same identity"), "{error}");
        }
        let error = run(repo, "CREATE (:P {id: 2}), (:P {id: 2.0})").expect_err("twice");
        assert!(error.contains("twice in the same statement"), "{error}");
        assert_eq!(stored(repo), before);
    }
}

/// The other number is looked for between the same two nodes, the same way
/// round.
#[test]
fn a_relationship_under_the_other_number_is_told_from_its_reverse() {
    let (_dir, repo) = repo(false, false);
    run(&repo, "CREATE (:P {id: 1})-[:BY {by: 8}]->(:P {id: 2})").expect("create");
    declare(&repo, true, false);
    let create = |from: i64, to: i64, by: &str| {
        let ends = format!("MATCH (a:P {{id: {from}}}), (b:P {{id: {to}}})");
        run(&repo, &format!("{ends} CREATE (a)-[:BY {{by: {by}}}]->(b)"))
    };
    create(1, 2, "8").expect_err("the same relationship");
    create(2, 1, "8").expect("the reverse is another");
}

#[test]
fn a_change_keeps_the_key_an_earlier_version_stored() {
    let (_dir, repo) = old_repo(false);
    for (at, change) in [
        "SET n.y = 0, r.note = 0",
        "SET n += {id: 1, y: 1}, r += {by: 7, note: 1}",
        "SET n += {id: 1.0, y: 2}, r += {by: 7.0, note: 2}",
    ]
    .into_iter()
    .enumerate()
    {
        run(
            &repo,
            &format!("MATCH (n:P {{id: 1.0}})-[r:BY]->(n) {change}"),
        )
        .expect(change);
        let (nodes, edges) = stored(&repo);
        assert_eq!(
            (ids(&repo), discs(&repo)),
            (vec![Value::Int(1)], vec![Value::Int(7)])
        );
        assert_eq!(nodes[0].1.properties()["y"], Value::Float(at as f64));
        // The property is put right by the way.
        assert_eq!(nodes[0].1.properties()["x"], Value::Float(5.0));
        assert_eq!(edges[0].1.properties()["note"], Value::Int(at as i64));
    }
    for change in ["n.id = 2", "r.by = 8", "n.id = 1.5"] {
        let query = format!("MATCH (n:P)-[r:BY]->(n) SET {change}");
        run(&repo, &query).expect_err("a key does not change");
    }
}

#[test]
fn a_node_whose_key_no_float_equals_can_still_be_written() {
    let (_dir, repo) = repo(false, false);
    run(
        &repo,
        "CREATE (n:P {id: 9007199254740993})-[:BY {by: 9007199254740993}]->(n)",
    )
    .expect("create");
    declare(&repo, true, false);
    run(&repo, "MATCH (n:P)-[r:BY]->(n) SET n.y = 1, r.note = 1").expect("set");
    assert_eq!(ids(&repo), [Value::Int(9_007_199_254_740_993)]);
    for query in [
        "CREATE (:P {id: 9007199254740995})",
        "MATCH (n:P) SET n.y = 9007199254740995",
        "MATCH (n:P) CREATE (n)-[:BY {by: 9007199254740995}]->(n)",
        "MATCH (n:P) CREATE (n)-[:R {w: 9007199254740995}]->(n)",
    ] {
        let error = run(&repo, query).expect_err("no float equals it");
        assert!(
            error.contains("cannot be held exactly as a float"),
            "{error}"
        );
        assert!(error.contains("is declared float"), "{error}");
    }
}

#[test]
fn deleting_and_creating_in_one_statement_stores_the_float() {
    let (_dir, repo) = old_repo(false);
    run(
        &repo,
        "MATCH (n:P)-[r:BY]->(n) DELETE r CREATE (n)-[:BY {by: 7}]->(n)",
    )
    .expect("edge");
    assert_eq!(
        (ids(&repo), discs(&repo)),
        (vec![Value::Int(1)], vec![Value::Float(7.0)])
    );
    run(
        &repo,
        "MATCH (n:P) DETACH DELETE n CREATE (m:P {id: 1})-[:BY {by: 7}]->(m)",
    )
    .expect("node");
    assert_eq!(
        (ids(&repo), discs(&repo)),
        (vec![Value::Float(1.0)], vec![Value::Float(7.0)])
    );
}

#[test]
fn unique_compares_with_the_integer_an_earlier_version_stored() {
    for indexed in [false, true] {
        let (_dir, repo) = old_repo(indexed);
        for x in ["5", "5.0"] {
            let query = format!("CREATE (:P {{id: 2, x: {x}}})");
            let error = run(&repo, &query).expect_err("taken");
            assert!(error.contains("UNIQUE"), "indexed {indexed}: {error}");
        }
        run(&repo, "MATCH (n:P) SET n.x = 5").expect("its own value");
        run(&repo, "CREATE (:P {id: 2, x: 5.5})").expect("another");
    }
}

#[test]
fn blame_finds_a_float_key_by_either_number() {
    let commit = |repo: &Repository| {
        let txn = repo.begin_write().expect("begin");
        txn.commit("made", &[], None).expect("commit");
    };
    let (_dir, new) = repo(true, false);
    run(&new, "CREATE (:P {id: 1})").expect("create");
    let (_dir, old) = old_repo(false);
    let (_dir, any) = repo(false, false);
    run(&any, "CREATE (:P {id: 1})").expect("create");
    // Another label's float key says nothing of this one's.
    let def = LabelDef::new(
        vec!["id".into()],
        [("id".into(), PropertyType::Float)].into(),
        [],
        [],
    );
    let other = SchemaEntry::Label {
        name: "Q".into(),
        def: def.expect("label"),
    };
    let mut txn = any.begin_write().expect("begin");
    txn.put_schema(&other).expect("schema");
    txn.save().expect("save");
    for (repo, key, float_finds) in [(&new, "1.0", true), (&old, "1", true), (&any, "1", false)] {
        commit(repo);
        let blame = |key: &str| {
            let query =
                format!("CALL acetone.blame('P', {key}) YIELD key, subject RETURN key, subject");
            run(repo, &query).expect("blame")
        };
        let found = vec![vec![format!("{key:?}"), "\"made\"".to_owned()]];
        assert_eq!(blame(key), found);
        let other = if key == "1" { "1.0" } else { "1" };
        assert_eq!(blame(other), if float_finds { found } else { vec![] });
        assert!(blame("2").is_empty());
    }
}

#[test]
fn an_undeclared_key_does_not_change_its_kind_of_number() {
    let (_dir, repo) = repo(false, false);
    run(&repo, "CREATE (n:P {id: 1})-[:BY {by: 7}]->(n)").expect("create");
    for change in ["n.id = 1.0", "r.by = 7.0"] {
        let query = format!("MATCH (n:P)-[r:BY]->(n) SET {change}");
        run(&repo, &query).expect_err("a key does not change");
    }
    run(&repo, "CREATE (:P {id: 1.0})").expect("another node");
    assert_eq!(ids(&repo), [Value::Int(1), Value::Float(1.0)]);
}

#[test]
fn blame_follows_the_node_that_is_there_after_a_repair() {
    let (_dir, repo) = old_repo(false);
    let commit = |message: &str| {
        let txn = repo.begin_write().expect("begin");
        txn.commit(message, &[], None).expect("commit");
    };
    commit("made");
    let key = |id| NodeKey::new("P", vec![id]).expect("key");
    let (old, new) = (key(Value::Int(1)), key(Value::Float(1.0)));
    repo.rekey(&old, &new, "repaired").expect("rekey");
    run(&repo, "MATCH (n:P) SET n.y = 1").expect("set");
    commit("changed");
    for key in ["1", "1.0"] {
        let query =
            format!("CALL acetone.blame('P', {key}) YIELD key, subject RETURN key, subject");
        let row = |subject: &str| vec!["\"1.0\"".to_owned(), format!("{subject:?}")];
        assert_eq!(
            run(&repo, &query).expect("blame"),
            [row("changed"), row("repaired")]
        );
    }
}

#[test]
fn blame_tells_apart_two_nodes_of_one_number() {
    let (_dir, repo) = repo(false, false);
    run(&repo, "CREATE (:P {id: 1}), (:P {id: 1.0})").expect("create");
    declare(&repo, true, false);
    let txn = repo.begin_write().expect("begin");
    txn.commit("made", &[], None).expect("commit");
    for key in ["1", "1.0"] {
        let query = format!("CALL acetone.blame('P', {key}) YIELD key RETURN key");
        assert_eq!(run(&repo, &query).expect("blame"), [[format!("{key:?}")]]);
    }
}
