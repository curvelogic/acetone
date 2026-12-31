//! Touching what the query has already deleted (acetone-2w0), and what a
//! write reports it changed (acetone-in0).

use std::collections::BTreeMap;

use acetone_cypher::exec::write::WriteSummary;
use acetone_cypher::exec::{ExecError, QueryResult};
use acetone_cypher::session::{Outcome, QueryError, Session};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::schema::{LabelDef, PropertyType, RelTypeDef, SchemaEntry};

/// `(:P {id: 1, v: 5})-[:R {w: 7}]->(:P {id: 2})`, stored.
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
    run(&repo, "CREATE (:P {id: 1, v: 5})-[:R {w: 7}]->(:P {id: 2})");
    (dir, repo)
}

/// [`repo`], committed, so that `AT 'HEAD'` reads it.
fn committed() -> (tempfile::TempDir, Repository) {
    let (dir, repo) = repo();
    repo.begin_write()
        .expect("begin")
        .commit("one", &[], None)
        .expect("commit");
    (dir, repo)
}

fn try_run(repo: &Repository, query: &str) -> Result<QueryResult, QueryError> {
    Session::new(repo).run(query).map(|outcome| match outcome {
        Outcome::Write(result) | Outcome::Read(result) => result,
    })
}

fn run(repo: &Repository, query: &str) -> QueryResult {
    try_run(repo, query).expect(query)
}

fn cells(repo: &Repository, query: &str) -> Vec<Vec<String>> {
    run(repo, query)
        .rows
        .iter()
        .map(|row| row.iter().map(|value| value.format()).collect())
        .collect()
}

const NODE: &str = "MATCH (n {id: 1}) DETACH DELETE n ";
const REL: &str = "MATCH (a:P {id: 1})-[r:R]->(b:P) DELETE r ";
const PATH: &str = "MATCH p = (n:P {id: 1})-[r:R]->(b:P) DETACH DELETE n ";

#[test]
fn a_deleted_entity_cannot_be_written_to_or_read() {
    let (_dir, repo) = repo();
    for (delete, rest, entity, place) in [
        (NODE, "SET n.v = 1", "node", "n.v"),
        (NODE, "SET n = {id: 1}", "node", "n = "),
        (NODE, "SET n += {v: 1}", "node", "n += "),
        (NODE, "SET n:Q", "node", "n:Q"),
        (NODE, "REMOVE n.v", "node", "n.v"),
        (NODE, "REMOVE n:Q", "node", "n:Q"),
        (REL, "SET r.w = 1", "relationship", "r.w"),
        (REL, "SET r = {w: 1}", "relationship", "r = "),
        (REL, "SET r += {w: 1}", "relationship", "r += "),
        (REL, "REMOVE r.w", "relationship", "r.w"),
        // What it held, read in any way.
        (NODE, "RETURN n.v", "node", "n.v"),
        (NODE, "RETURN n['v']", "node", "n['v']"),
        (NODE, "RETURN [n][0].v", "node", "[n][0].v"),
        (NODE, "RETURN 1 AS x ORDER BY n.v", "node", "n.v"),
        (NODE, "WITH n AS m WHERE m.v = 5 RETURN 1", "node", "m.v"),
        (NODE, "RETURN max(n.v) + 1", "node", "n.v"),
        (NODE, "RETURN n, n.v + count(*)", "node", "n.v"),
        (NODE, "RETURN n:P", "node", "n:P"),
        (NODE, "RETURN labels(n)", "node", "labels(n)"),
        (NODE, "RETURN keys(n)", "node", "keys(n)"),
        (NODE, "RETURN PROPERTIES(n)", "node", "PROPERTIES(n)"),
        (NODE, "CREATE (:P {id: 3, v: n.v})", "node", "n.v"),
        (REL, "RETURN r.w", "relationship", "r.w"),
        (REL, "RETURN keys(r)", "relationship", "keys(r)"),
        (
            REL,
            "MATCH (m) WITH m, r SET m = r",
            "relationship",
            "m = r",
        ),
        (REL, "SET a += r", "relationship", "a += r"),
        (NODE, "MATCH (m:P {id: 2}) SET m += n", "node", "m += n"),
        (PATH, "RETURN nodes(p)[0].v", "node", "nodes(p)[0].v"),
        (PATH, "RETURN r.w", "relationship", "r.w"),
        (PATH, "RETURN startNode(r)", "node", "startNode(r)"),
        (
            "MATCH ()-[r:R]->(n) DETACH DELETE n ",
            "RETURN endNode(r)",
            "node",
            "endNode(r)",
        ),
        // A relationship may not lead to or from it.
        (PATH, "CREATE (n)-[:R]->(b)", "node", "(n)-[:R]"),
        (PATH, "CREATE (b)-[:R]->(n)", "node", "(n)"),
        (PATH, "MERGE (n)-[:R]->(b)", "node", "(n)-[:R]"),
    ] {
        let query = format!("{delete}{rest}");
        let Err(QueryError::Exec(err)) = try_run(&repo, &query) else {
            panic!("{query}: not refused as it ran");
        };
        assert!(
            matches!(&err, ExecError::DeletedEntity { entity: e, .. } if *e == entity),
            "{query}: {err}"
        );
        let expected = delete.len() + rest.find(place).expect(place);
        assert_eq!(err.span().start, expected, "{query}");
    }
    // None of them saved anything.
    assert_eq!(
        cells(&repo, "MATCH (n:P)-[r:R]->(b:P) RETURN n.v, r.w, b.id"),
        [["5", "7", "2"]]
    );
}

#[test]
fn what_is_not_deleted_can_still_be_read_and_written() {
    for (query, expected) in [
        // Taken before the DELETE, as the error advises.
        (
            "MATCH (n:P {id: 1}) WITH n, n.v AS v DETACH DELETE n RETURN v",
            vec!["5"],
        ),
        // A deleted relationship keeps its type (TCK Return2 [14]) and the
        // ends that are left.
        (
            "MATCH (:P)-[r:R]->() DELETE r RETURN type(r), startNode(r).v",
            vec!["\"R\"", "5"],
        ),
        (
            "MATCH (n:P {id: 1})-[r:R]->(b) DETACH DELETE n RETURN b.id, endNode(r).id",
            vec!["2", "2"],
        ),
        (
            "MATCH (n:P {id: 1})-[r:R]->(b) DELETE r SET n.v = 6, b.v = 8 RETURN n.v + b.v",
            vec!["14"],
        ),
        (
            "MATCH (n:P {id: 1}) DETACH DELETE n CREATE (m:P {id: 1, v: 9}) RETURN m.v",
            vec!["9"],
        ),
        (
            "MATCH (n:P {id: 1}) DETACH DELETE n DELETE n RETURN n IS NULL, count(*)",
            vec!["false", "1"],
        ),
        // Null is not deleted.
        (
            "OPTIONAL MATCH (n:P {id: 99}) DELETE n SET n.v = 1 RETURN n.v",
            vec!["null"],
        ),
    ] {
        let (_dir, repo) = repo();
        assert_eq!(cells(&repo, query), [expected], "{query}");
    }
}

#[test]
fn an_older_version_keeps_what_the_query_deletes() {
    let (_dir, repo) = committed();
    assert_eq!(
        cells(
            &repo,
            "MATCH (n:P {id: 1}) DETACH DELETE n WITH 1 AS one \
             MATCH (old:P) AT 'HEAD' WHERE old.v = 5 RETURN count(*)",
        ),
        [["1"]]
    );
}

#[test]
fn an_older_version_keeps_its_values_when_the_node_is_written_to() {
    let old = "MATCH (n:P {id: 1})-[r:R]->() \
               MATCH p = (o:P {id: 1})-[s:R]->() AT 'HEAD' ";
    for (rest, expected) in [
        // In the same clause, while the two versions still agree.
        ("SET n.v = 6, n.was = o.v RETURN n.was", vec!["5"]),
        ("SET r.w = 8, r.was = s.w RETURN r.was", vec!["7"]),
        ("SET n.v = 6, n.was = nodes(p)[0].v RETURN n.was", vec!["5"]),
        // And after it, under any name.
        ("SET n.v = 6 RETURN o.v, nodes(p)[0].v", vec!["5", "5"]),
        ("REMOVE n.v RETURN n.v, o.v", vec!["null", "5"]),
        (
            "WITH n, o AS q, [o] AS qs UNWIND qs AS u SET n.v = 6 RETURN q.v, u.v",
            vec!["5", "5"],
        ),
        (
            "MERGE (m:P {id: 1}) ON MATCH SET m.v = 6 RETURN n.v, o.v",
            vec!["6", "5"],
        ),
        // It can be read though the node is deleted now, and a node that is
        // deleted now cannot, wherever the query reads it.
        (
            "DETACH DELETE n RETURN o.v, s.w, keys(o)[0]",
            vec!["5", "7", "\"id\""],
        ),
        (
            "DETACH DELETE n WITH 1 AS one MATCH (q:P {id: 1})-[t:R]->(u) AT 'HEAD' \
             WHERE q.v = 5 AND startNode(t).v = 5 RETURN q.v, u.id",
            vec!["5", "2"],
        ),
        // A node read as it is now stays that, though a pattern names it AT an
        // older version, or an older one decides which it is.
        (
            "MATCH (m:P {id: 1}) MATCH (n)-[:R]->(:P {id: 2}) AT 'HEAD' \
             SET m.v = 6 SET n.was = n.v RETURN n.was",
            vec!["6"],
        ),
        (
            "MATCH (m:P {id: 1}) MATCH (n) AT 'HEAD' \
             SET m.v = 6 SET n.was = n.v RETURN n.was",
            vec!["6"],
        ),
        (
            "MATCH (m:P {id: 1}) OPTIONAL MATCH (n)-->(:Q) AT 'HEAD' WITH m, n \
             SET m.v = 6 SET n.was = n.v RETURN n.was",
            vec!["6"],
        ),
        (
            "WITH n, o, CASE WHEN o.v = 5 THEN n END AS m, coalesce(o, n) AS q \
             SET n.v = 6 RETURN m.v, q.v",
            vec!["6", "5"],
        ),
        // Written through, it is the node as it is now, and stays so.
        ("SET o.x = 1 SET n.v = 9 RETURN o.v", vec!["9"]),
        ("SET o.x = 1, o.y = o.x RETURN o.y, n.y", vec!["1", "1"]),
    ] {
        let (_dir, repo) = committed();
        let query = format!("{old}{rest}");
        assert_eq!(cells(&repo, &query), [expected], "{query}");
    }
}

#[test]
fn a_write_through_an_older_version_keeps_what_changed_since() {
    let (_dir, repo) = committed();
    run(&repo, "MATCH (n:P {id: 1})-[r:R]->() SET n.v = 6, r.w = 8");
    let query = "MATCH (o:P {id: 1})-[s:R]->() AT 'HEAD' SET o.x = 1, s.x = 1 \
                 RETURN o.v, o.x, s.w, s.x";
    assert_eq!(cells(&repo, query), [["6", "1", "8", "1"]]);
    let query = "MATCH (n:P {id: 1})-[r:R]->() RETURN n.v, r.w";
    assert_eq!(cells(&repo, query), [["6", "8"]]);
    let query = "MATCH ()-[s:R]->() AT 'HEAD' WITH s, s AS t SET s.x = 1 SET t.y = 2 \
                 RETURN s.w, s.x, s.y";
    assert_eq!(cells(&repo, query), [["8", "1", "2"]]);
}

#[test]
fn a_deleted_node_cannot_be_read_by_a_match_of_an_older_version() {
    let (_dir, repo) = committed();
    let query = "MATCH (n:P {id: 1}) DETACH DELETE n WITH n \
                 MATCH (o:P) AT 'HEAD' WHERE n.v = 5 RETURN count(*)";
    assert!(matches!(
        try_run(&repo, query),
        Err(QueryError::Exec(ExecError::DeletedEntity { .. }))
    ));
}

#[test]
fn an_assignment_sees_the_one_before_it_under_any_name() {
    let (_dir, repo) = repo();
    assert_eq!(
        cells(
            &repo,
            "MATCH (a:P {id: 1}), (b:P {id: 1}), p = (:P {id: 1})-[r:R]->() MATCH ()-[s:R]->() \
             SET a.v = 1, b.w = b.v, a.x = nodes(p)[0].v, r.w = 2, a.y = s.w, \
                 a.z = relationships(p)[0].w \
             RETURN a.w, a.x, a.y, a.z, b.z",
        ),
        [["1", "1", "2", "2", "2"]]
    );
}

#[test]
fn a_write_counts_what_it_sets_and_what_it_removes() {
    for (query, set, removed) in [
        ("MATCH (n:P {id: 1}) SET n.v = 6", 1, 0),
        ("MATCH (n:P {id: 1}) SET n.x = 1 REMOVE n.v", 1, 1),
        ("MATCH (n:P {id: 1}) REMOVE n.none", 0, 0),
        ("MATCH (n:P {id: 1}) SET n.v = null, n.none = null", 0, 1),
        ("MATCH (n) WHERE n.id = 1 SET n = {id: 1, x: 2}", 2, 1),
        (
            "MATCH (n) WHERE n.id = 1 SET n = {id: 1, v: null, x: null}",
            1,
            1,
        ),
        (
            "MATCH (n:P {id: 1}) SET n += {v: null, x: 1, y: null}",
            1,
            1,
        ),
        ("MATCH ()-[r:R]->() SET r.x = 1 REMOVE r.w, r.none", 1, 1),
        ("MATCH ()-[r:R]->() SET r = {x: 1}", 1, 1),
        ("MATCH ()-[r:R]->() SET r += {w: null, x: null}", 0, 1),
    ] {
        let (_dir, repo) = repo();
        let expected = WriteSummary {
            properties_set: set,
            properties_removed: removed,
            ..WriteSummary::default()
        };
        assert_eq!(run(&repo, query).stats, expected, "{query}");
    }
}
