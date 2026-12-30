//! Writing null to a property leaves it out, whichever clause writes it
//! (ADR-0112).

use std::collections::BTreeMap;

use acetone_cypher::session::{Outcome, Session};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value;
use acetone_model::schema::{LabelDef, RelTypeDef, SchemaEntry};

/// `P` is keyed on `id`, and `Strict` too, with `tier` required and `ip` unique.
/// `BY` has the discriminator `by`.
fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    let mut txn = repo.begin_write().expect("begin");
    let key = || vec!["id".to_owned()];
    let strict = LabelDef::new(
        key(),
        BTreeMap::new(),
        ["tier".to_owned()],
        ["ip".to_owned()],
    );
    for (name, def) in [
        ("P", LabelDef::new(key(), BTreeMap::new(), [], [])),
        ("Strict", strict),
    ] {
        let (name, def) = (name.to_owned(), def.expect("label"));
        txn.put_schema(&SchemaEntry::Label { name, def })
            .expect("label");
    }
    for (name, by) in [("R", None), ("BY", Some("by".to_owned()))] {
        let def = RelTypeDef::new(by, BTreeMap::new(), vec![]).expect("type");
        let name = name.to_owned();
        txn.put_schema(&SchemaEntry::RelType { name, def })
            .expect("type");
    }
    txn.commit("schema", &[], None).expect("commit");
    (dir, repo)
}

fn run(repo: &Repository, query: &str) -> Result<Vec<Vec<String>>, String> {
    let outcome = Session::new(repo).run(query).map_err(|e| e.to_string())?;
    Ok(match outcome {
        Outcome::Write(r) | Outcome::Read(r) => r
            .rows
            .iter()
            .map(|row| row.iter().map(|value| value.format()).collect())
            .collect(),
    })
}

/// The property names that the workspace stores, on nodes and relationships.
fn stored(repo: &Repository) -> (Vec<Vec<String>>, Vec<Vec<String>>) {
    let names = |properties: &BTreeMap<String, Value>| properties.keys().cloned().collect();
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    (
        snapshot
            .nodes()
            .expect("nodes")
            .iter()
            .map(|(_, record)| names(record.properties()))
            .collect(),
        snapshot
            .edges()
            .expect("edges")
            .iter()
            .map(|(_, record)| names(record.properties()))
            .collect(),
    )
}

#[test]
fn every_clause_leaves_a_null_property_out() {
    let owned = |names: &[&str]| -> Vec<String> { names.iter().map(|n| (*n).into()).collect() };
    for query in [
        "CREATE (:P {id: 1, a: null, b: 2})-[:R {a: null, b: 2}]->(:P {id: 2})",
        "CREATE (n:P {id: 1, a: 5, b: 2})-[r:R {a: 5, b: 2}]->(:P {id: 2}) SET n.a = null, r.a = null",
        "CREATE (n:P {id: 1})-[r:R]->(:P {id: 2}) SET n = {id: 1, a: null, b: 2}, r = {a: null, b: 2}",
        "CREATE (n:P {id: 1})-[r:R]->(:P {id: 2}) SET n += {a: null, b: 2}, r += {a: null, b: 2}",
        "MERGE (n:P {id: 1, a: null, b: 2}) MERGE (m:P {id: 2}) MERGE (n)-[:R {a: null, b: 2}]->(m)",
        "MERGE (n:P {id: 1}) ON CREATE SET n.a = null, n.b = 2 MERGE (m:P {id: 2}) \
         MERGE (n)-[r:R]->(m) ON CREATE SET r.a = null, r.b = 2",
    ] {
        let (_dir, repo) = repo();
        run(&repo, query).unwrap_or_else(|e| panic!("{query}: {e}"));
        let expected = (vec![owned(&["b"]), owned(&[])], vec![owned(&["b"])]);
        assert_eq!(stored(&repo), expected, "{query}");
    }
}

/// The rest of the statement sees what will be stored, and a later one the same.
#[test]
fn a_null_is_absent_within_the_statement_that_writes_it() {
    let look = "RETURN keys(n) AS n, properties(r) = {b: 2} AS r, 'a' IN keys(n) AS a";
    let expected = [["[\"id\"]", "true", "false"]];
    for write in [
        "CREATE (n:P {id: 1, a: null})-[r:R {a: null, b: 2}]->(:P {id: 2})",
        "MERGE (n:P {id: 1, a: null}) MERGE (m:P {id: 2}) MERGE (n)-[r:R {a: null, b: 2}]->(m)",
    ] {
        let (_dir, repo) = repo();
        let rows =
            run(&repo, &format!("{write} {look}")).unwrap_or_else(|e| panic!("{write}: {e}"));
        assert_eq!(rows, expected, "{write}");
        let rows = run(&repo, &format!("MATCH (n:P {{id: 1}})-[r]->() {look}")).expect("read");
        assert_eq!(rows, expected, "{write}");
    }
}

#[test]
fn a_null_does_not_satisfy_require_and_two_do_not_collide() {
    let (_dir, repo) = repo();
    for query in [
        "CREATE (:Strict {id: 1, tier: null})",
        "MERGE (:Strict {id: 1, tier: null})",
        "MERGE (n:Strict {id: 1}) ON CREATE SET n.tier = null",
        "CREATE (n:Strict {id: 1, tier: 1}) SET n.tier = null",
    ] {
        let error = run(&repo, query).expect_err(query);
        assert!(error.contains("missing required property"), "{error}");
    }
    run(
        &repo,
        "CREATE (:Strict {id: 1, tier: 1, ip: null}), (:Strict {id: 2, tier: 1, ip: null})",
    )
    .expect("in one statement");
    run(&repo, "CREATE (:Strict {id: 3, tier: 1, ip: null})").expect("beside stored nodes");
}

#[test]
fn a_key_or_discriminator_cannot_be_null() {
    let (_dir, repo) = repo();
    run(&repo, "CREATE (:P {id: 1}), (:P {id: 2})").expect("create");
    for (query, says) in [
        (
            "CREATE (:P {id: null})",
            "node \"P\" is missing key property \"id\" (null counts as absent)",
        ),
        (
            "MERGE (:P {id: null})",
            "node \"P\" is missing key property \"id\" (null counts as absent)",
        ),
        (
            "MATCH (a:P {id: 1}), (b:P {id: 2}) CREATE (a)-[:BY {by: null}]->(b)",
            "must supply a non-null value",
        ),
    ] {
        let error = run(&repo, query).expect_err(query);
        assert!(error.contains(says), "{query}: {error}");
    }
}
