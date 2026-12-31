//! `MERGE (a)-[:R]-(b)` with no direction (acetone-ujss.5): it matches a
//! relationship either way round, and creates one from left to right.

use std::collections::BTreeMap;

use acetone_cypher::session::{Outcome, Session};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::schema::{LabelDef, PropertyType, RelTypeDef, SchemaEntry};

fn repo(setup: &str) -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&SchemaEntry::Label {
        name: "P".into(),
        def: LabelDef::new(
            vec!["id".into()],
            [("id".to_owned(), PropertyType::Int)].into(),
            [],
            [],
        )
        .expect("label"),
    })
    .expect("schema");
    txn.put_schema(&SchemaEntry::RelType {
        name: "R".into(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("type"),
    })
    .expect("schema");
    txn.save().expect("save");
    run(
        &repo,
        &format!("CREATE (a:P {{id: 1}}), (b:P {{id: 2}}) {setup}"),
    );
    (dir, repo)
}

fn run(repo: &Repository, query: &str) -> Vec<Vec<String>> {
    match Session::new(repo).run(query).expect(query) {
        Outcome::Write(r) | Outcome::Read(r) => r
            .rows
            .iter()
            .map(|row| row.iter().map(|value| value.format()).collect())
            .collect(),
    }
}

/// Every stored relationship: its ends, and whether the MERGE created or
/// matched it.
fn stored(repo: &Repository) -> Vec<Vec<String>> {
    run(
        repo,
        "MATCH (s)-[r:R]->(e) RETURN s.id, e.id, r.did ORDER BY s.id",
    )
}

const MERGE: &str = "MATCH (a:P {id: 1}), (b:P {id: 2}) MERGE (a)-[r:R]-(b) \
                     ON CREATE SET r.did = 'made' ON MATCH SET r.did = 'met' \
                     RETURN startNode(r).id, endNode(r).id";

#[test]
fn an_undirected_merge_matches_either_way_round() {
    for (setup, expected) in [
        ("CREATE (a)-[:R]->(b)", vec![["1", "2", "\"met\""]]),
        ("CREATE (b)-[:R]->(a)", vec![["2", "1", "\"met\""]]),
        (
            "CREATE (a)-[:R]->(b), (b)-[:R]->(a)",
            vec![["1", "2", "\"met\""], ["2", "1", "\"met\""]],
        ),
    ] {
        let (_dir, repo) = repo(setup);
        assert_eq!(run(&repo, MERGE).len(), expected.len(), "{setup}");
        assert_eq!(stored(&repo), expected, "{setup}");
    }
}

#[test]
fn an_undirected_merge_creates_left_to_right_once() {
    let (_dir, repo) = repo("");
    assert_eq!(run(&repo, MERGE), [["1", "2"]]);
    assert_eq!(stored(&repo), [["1", "2", "\"made\""]]);
    // Again, and from the other end: it is there now.
    run(&repo, MERGE);
    run(
        &repo,
        "MATCH (a:P {id: 1}), (b:P {id: 2}) MERGE (b)<-[:R]->(a)",
    );
    assert_eq!(stored(&repo), [["1", "2", "\"met\""]]);
}

#[test]
fn an_undirected_merge_sees_what_the_statement_created() {
    let (_dir, repo) = repo("");
    run(
        &repo,
        "MATCH (a:P {id: 1}), (b:P {id: 2}) UNWIND [1, 2] AS i \
         MERGE (a)-[:R]-(b) MERGE (b)-[:R]-(a)",
    );
    assert_eq!(stored(&repo), [["1", "2", "null"]]);
}

#[test]
fn a_parenthesised_set_target_is_the_variable() {
    let (_dir, repo) = repo("CREATE (a)-[:R]->(b)");
    run(
        &repo,
        "MATCH (n:P)-[r:R]->() SET (n).name = 'x', (r).did = 'y'",
    );
    assert_eq!(stored(&repo), [["1", "2", "\"y\""]]);
    assert_eq!(
        run(&repo, "MATCH (n:P) RETURN n.name ORDER BY n.id"),
        [["\"x\""], ["null"]]
    );
}
