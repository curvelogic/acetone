//! `CALL` beside the other clauses of a query (acetone-i8z): with writes,
//! without `YIELD`, and more than once.

use acetone_cypher::bind::BindError;
use acetone_cypher::exec::QueryResult;
use acetone_cypher::session::{Outcome, QueryError, Session};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::schema::{LabelDef, PropertyType, SchemaEntry};

/// Two commits, "one" with `(:P {id: 1})` and "two" with `(:P {id: 2})` as
/// well.
fn repo() -> (tempfile::TempDir, Repository) {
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
    txn.save().expect("save");
    for (id, message) in [(1, "one"), (2, "two")] {
        run(&repo, &format!("CREATE (:P {{id: {id}}})"));
        repo.begin_write()
            .expect("begin")
            .commit(message, &[], None)
            .expect("commit");
    }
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

fn cells(result: &QueryResult) -> Vec<Vec<String>> {
    result
        .rows
        .iter()
        .map(|row| row.iter().map(|value| value.format()).collect())
        .collect()
}

#[test]
fn a_write_can_use_what_a_call_yields() {
    let (_dir, repo) = repo();
    let result = run(
        &repo,
        "CALL acetone.log() YIELD subject CREATE (n:P {id: CASE subject WHEN 'one' THEN 11 ELSE 12 END, v: subject}) RETURN n.v",
    );
    assert_eq!(cells(&result), [["\"two\""], ["\"one\""]]);
    assert_eq!(result.stats.nodes_created, 2);
    // A CALL after the write, and a node from the diff written to.
    let result = run(
        &repo,
        "MATCH (n:P {id: 1}) SET n.v = 1 WITH n \
         CALL acetone.diff('main~1', 'main') YIELD kind, node \
         SET node.kind = kind RETURN node.id, node.kind",
    );
    assert_eq!(cells(&result), [["2", "\"added\""]]);
    assert_eq!(
        cells(&run(
            &repo,
            "MATCH (n:P) WHERE n.id IN [1, 2] RETURN n.id, n.v, n.kind, size(labels(n)) \
             ORDER BY n.id"
        )),
        [["1", "1", "null", "1"], ["2", "null", "\"added\"", "1"]],
        "the diff's own label is not saved"
    );
}

#[test]
fn a_write_whose_call_fails_saves_nothing() {
    let (_dir, repo) = repo();
    let query = "CREATE (:P {id: 9}) WITH 1 AS one CALL acetone.log('nowhere') YIELD commit \
                 RETURN commit";
    let err = try_run(&repo, query).expect_err(query).to_string();
    assert!(err.contains("nowhere"), "{err}");
    assert_eq!(
        cells(&run(&repo, "MATCH (n:P) RETURN count(*)")),
        [["2"]],
        "the CREATE was not saved"
    );
}

#[test]
fn a_call_beside_other_clauses_needs_yield() {
    let (_dir, repo) = repo();
    for query in [
        "CALL acetone.log() MATCH (n) RETURN n",
        "MATCH (n) CALL acetone.log() RETURN n",
        "MATCH (n) CALL acetone.log()",
        "CALL acetone.log() YIELD subject CALL acetone.conflicts()",
        "CREATE (:P {id: 3}) CALL acetone.log()",
        "CALL acetone.log() CREATE (:P {id: 3})",
    ] {
        let Err(QueryError::Bind(err @ BindError::CallNeedsYield { .. })) = try_run(&repo, query)
        else {
            panic!("{query}: not refused");
        };
        let bare = query.rfind("CALL ").expect("a CALL") + "CALL ".len();
        assert_eq!(err.span().start, bare, "{query}");
        assert!(err.to_string().contains("YIELD"), "{err}");
    }
    let err = try_run(&repo, "MATCH (n) CALL acetone.log()")
        .expect_err("refused")
        .to_string();
    assert!(
        err.contains("`CALL acetone.log(…) YIELD commit, subject`"),
        "{err}"
    );
    // On its own it gives the procedure's columns.
    assert_eq!(
        run(&repo, "CALL acetone.log()").columns,
        ["commit", "subject"]
    );
}

#[test]
fn a_query_that_ends_in_a_call_gives_every_call_s_columns() {
    let (_dir, repo) = repo();
    for (query, columns, rows) in [
        (
            "CALL acetone.log() YIELD subject \
             CALL acetone.diff('main~1', 'main') YIELD label, kind AS change",
            vec!["subject", "label", "change"],
            vec![
                vec!["\"two\"", "\"P\"", "\"added\""],
                vec!["\"one\"", "\"P\"", "\"added\""],
            ],
        ),
        // Columns from before a WITH are left out, even if it passes them on.
        (
            "CALL acetone.log() YIELD subject WITH count(*) AS commits \
             CALL acetone.diff('main~1', 'main') YIELD kind",
            vec!["kind"],
            vec![vec!["\"added\""]],
        ),
        (
            "CALL acetone.diff('main~1', 'main') YIELD kind",
            vec!["kind"],
            vec![vec!["\"added\""]],
        ),
    ] {
        let result = run(&repo, query);
        assert_eq!(result.columns, columns, "{query}");
        assert_eq!(cells(&result), rows, "{query}");
        // `label` is an identifier, wherever it stands among the columns.
        let identifiers: Vec<bool> = columns.iter().map(|column| *column == "label").collect();
        assert_eq!(result.identifier_columns, identifiers, "{query}");
    }
}
