//! Writing to what a query read from another version, through `MATCH … AT` or
//! a history procedure (acetone-ujss.9). What the workspace no longer has is
//! refused, or for `DELETE` left alone, and never brought back.

use std::collections::BTreeMap;

use acetone_cypher::exec::write::WriteSummary;
use acetone_cypher::exec::{ExecError, QueryResult};
use acetone_cypher::session::{Outcome, QueryError, Session};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::schema::{LabelDef, PropertyType, RelTypeDef, SchemaEntry};

/// The commit `HEAD~1` has `(1)-[:R {w: 7}]->(2)`, `(1)-[:R]->(3)` and the lone
/// `(9 {v: 5})`. `HEAD` and the workspace have lost 9 and the first
/// relationship, and their node 1 has another `v`.
fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    let mut txn = repo.begin_write().expect("begin");
    for label in ["P", "Q"] {
        txn.put_schema(&SchemaEntry::Label {
            name: label.into(),
            def: LabelDef::new(
                vec!["id".into()],
                [("id".to_owned(), PropertyType::Int)].into(),
                [],
                [],
            )
            .expect("label"),
        })
        .expect("schema");
    }
    txn.put_schema(&SchemaEntry::RelType {
        name: "R".into(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("type"),
    })
    .expect("schema");
    txn.save().expect("save");
    run(
        &repo,
        "CREATE (a:P {id: 1, v: 5})-[:R {w: 7}]->(:P {id: 2}), (a)-[:R]->(:P {id: 3}), \
         (:P {id: 9, v: 5})",
    );
    let commit = |message| {
        let txn = repo.begin_write().expect("begin");
        txn.commit(message, &[], None).expect("commit");
    };
    commit("one");
    run(&repo, "MATCH (n:P {id: 9}) DELETE n");
    run(&repo, "MATCH (:P {id: 1})-[r:R]->(:P {id: 2}) DELETE r");
    run(&repo, "MATCH (n:P {id: 1}) SET n.v = 6");
    commit("two");
    (dir, repo)
}

fn try_run(repo: &Repository, query: &str) -> Result<QueryResult, QueryError> {
    Session::new(repo).run(query).map(|outcome| match outcome {
        Outcome::Write(result) | Outcome::Read(result) => result,
    })
}

fn run(repo: &Repository, query: &str) -> QueryResult {
    try_run(repo, query).unwrap_or_else(|e| panic!("{query}: {e}"))
}

/// Everything in the workspace, as text.
fn graph(repo: &Repository) -> String {
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    format!("{:?} {:?}", snapshot.nodes(), snapshot.edges())
}

const NODE: &str = "MATCH (n:P {id: 9}) AT 'HEAD~1' ";
const DIFF: &str = "CALL acetone.diff('HEAD~1', 'HEAD') YIELD node AS n WITH n WHERE n.id = 9 ";
const REL: &str = "MATCH (a:P {id: 1})-[r:R]->(b:P {id: 2}) AT 'HEAD~1' ";

#[test]
fn what_the_workspace_no_longer_has_cannot_be_written_to() {
    let node = "node \"P\" [9]";
    let rel = "relationship \"P\" [1] -\"R\"-> \"P\" [2]";
    for (read, write, entity, place) in [
        (NODE, "SET n.v = 1", node, "n.v"),
        (NODE, "SET n = {id: 9}", node, "n = "),
        (NODE, "SET n += {v: 1}", node, "n += "),
        (NODE, "SET n:Q", node, "n:Q"),
        (NODE, "REMOVE n.v", node, "n.v"),
        (NODE, "REMOVE n:Q", node, "n:Q"),
        (DIFF, "SET n.v = 1", node, "n.v"),
        (DIFF, "CREATE (n)-[:R]->(:P {id: 10})", node, "(n)-"),
        (NODE, "CREATE (n)-[:R]->(:P {id: 10})", node, "(n)-"),
        (NODE, "CREATE (:P {id: 10})-[:R]->(n)", node, "(n)"),
        (NODE, "MERGE (n)-[:R]->(m:P {id: 10})", node, "(n)-"),
        (REL, "SET r.w = 1", rel, "r.w"),
        (REL, "SET r = {w: 1}", rel, "r = "),
        (REL, "SET r += {w: 1}", rel, "r += "),
        (REL, "REMOVE r.w", rel, "r.w"),
    ] {
        let (_dir, repo) = repo();
        let before = graph(&repo);
        let query = format!("{read}{write}");
        match try_run(&repo, &query) {
            Err(QueryError::Exec(ExecError::AbsentEntity { entity: e, span })) => {
                assert_eq!(e, entity, "{query}");
                let at = read.len() + write.find(place).expect("place");
                assert_eq!(span.start, at, "{query}");
            }
            other => panic!("{query}: {other:?}"),
        }
        assert_eq!(graph(&repo), before, "{query}");
    }
}

#[test]
fn deleting_what_the_workspace_no_longer_has_counts_nothing() {
    for query in [
        format!("{NODE}DELETE n"),
        format!("{NODE}DETACH DELETE n"),
        format!("{DIFF}DELETE n"),
        format!("{DIFF}DETACH DELETE n"),
        format!("{REL}DELETE r"),
        "MATCH p = (:P {id: 9}) AT 'HEAD~1' DELETE p".to_owned(),
    ] {
        let (_dir, repo) = repo();
        let before = graph(&repo);
        assert_eq!(run(&repo, &query).stats, WriteSummary::default(), "{query}");
        assert_eq!(graph(&repo), before, "{query}");
    }
}

/// What the workspace still has is written to as it is now.
#[test]
fn what_the_workspace_still_has_can_be_written_to() {
    let (_dir, repo) = repo();
    let set = "MATCH (a:P {id: 1})-[r:R]->(b:P {id: 3}) AT 'HEAD~1' SET a.w = a.v, r.w = 1";
    assert_eq!(run(&repo, set).stats.properties_set, 2);
    let now = "MATCH (a:P {id: 1})-[r:R]->() RETURN a.v, a.w, r.w";
    let cells: Vec<String> = run(&repo, now).rows[0].iter().map(|v| v.format()).collect();
    assert_eq!(cells, ["6", "5", "1"]);
    let delete = "MATCH (a:P {id: 1})-[r:R]->(b:P {id: 3}) AT 'HEAD~1' DELETE r, b";
    let stats = run(&repo, delete).stats;
    assert_eq!((stats.relationships_deleted, stats.nodes_deleted), (1, 1));
    let join = "MATCH (a:P {id: 1}), (b:P {id: 2}) AT 'HEAD~1' CREATE (a)-[:R {w: 8}]->(b)";
    assert_eq!(run(&repo, join).stats.relationships_created, 1);
}

/// `acetone.diff` gives a node a label that says how it changed. That is not
/// one of the node's own.
#[test]
fn a_changed_node_from_a_diff_is_written_to_as_it_is() {
    let (_dir, repo) = repo();
    let changed = "CALL acetone.diff('HEAD~1', 'HEAD') YIELD node AS n WITH n WHERE n:_Modified ";
    run(&repo, &format!("{changed}SET n.seen = n.v"));
    let row = &run(&repo, "MATCH (n:P {id: 1}) RETURN labels(n), n.v, n.seen").rows[0];
    let cells: Vec<String> = row.iter().map(|v| v.format()).collect();
    assert_eq!(cells, ["[\"P\"]", "6", "6"]);
    let deleted = run(&repo, &format!("{changed}DETACH DELETE n")).stats;
    assert_eq!(
        (deleted.nodes_deleted, deleted.relationships_deleted),
        (1, 1)
    );
}
