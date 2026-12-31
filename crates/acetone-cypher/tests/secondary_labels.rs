//! Queries that write to nodes with a secondary label, which import can store
//! and Cypher cannot create (ADR-0130).

use std::collections::BTreeMap;

use acetone_cypher::session::{QueryError, Session};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;
use acetone_model::schema::{LabelDef, PropertyType, SchemaEntry};

fn host(id: i64) -> NodeKey {
    NodeKey::new("Host", vec![Value::Int(id)]).expect("key")
}

/// `Host` and `Audited`, both keyed, the second with a rule of each kind; and
/// three hosts, of which 1 and 2 are audited.
fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    let mut tx = repo.begin_write().expect("begin");
    let types = BTreeMap::from([
        ("n".to_owned(), PropertyType::Int),
        ("f".to_owned(), PropertyType::Float),
    ]);
    let host_def = LabelDef::new(vec!["id".into()], BTreeMap::new(), [], []);
    let audited = LabelDef::new(
        vec!["ref".into()],
        types,
        ["by".to_owned()],
        ["tag".to_owned()],
    );
    for (name, def) in [("Host", host_def), ("Audited", audited)] {
        let (name, def) = (name.to_owned(), def.expect("label"));
        tx.put_schema(&SchemaEntry::Label { name, def })
            .expect("schema");
    }
    for id in 1..=3 {
        let labels = (id < 3).then(|| "Audited".to_owned());
        let props = BTreeMap::from([
            ("by".to_owned(), Value::String("ann".into())),
            ("tag".to_owned(), Value::Int(id)),
        ]);
        tx.put_node(&host(id), &NodeRecord::new(labels, props))
            .expect("put");
    }
    tx.save().expect("save");
    (dir, repo)
}

fn run(repo: &Repository, query: &str) -> Result<(), QueryError> {
    Session::new(repo).run(query).map(drop)
}

#[test]
fn a_query_changes_a_stored_node_with_two_declared_labels() {
    let (_dir, repo) = repo();
    run(
        &repo,
        "MATCH (h:Host {id: 1}) SET h.f = 2, h.n = 3, h.ref = 7",
    )
    .expect("by its primary label");
    run(&repo, "MATCH (a:Audited {tag: 1}) SET a.tag = 9").expect("by the other");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let props = BTreeMap::from([
        ("by".to_owned(), Value::String("ann".into())),
        ("f".to_owned(), Value::Float(2.0)),
        ("n".to_owned(), Value::Int(3)),
        ("ref".to_owned(), Value::Int(7)),
        ("tag".to_owned(), Value::Int(9)),
    ]);
    let want = NodeRecord::new(["Audited".to_owned()], props);
    assert_eq!(snapshot.get_node(&host(1)).expect("read"), Some(want));
}

/// Each query marks with `^` where its error should point.
#[test]
fn a_query_is_refused_for_the_rules_of_a_secondary_label() {
    let (_dir, repo) = repo();
    let before = repo.workspace_snapshot().expect("snapshot").nodes();
    let before = before.expect("nodes");
    for (marked, says) in [
        (
            "MATCH (h:Host {id: 1}) SET ^h.n = 'x'",
            r#""n" is declared int by its label "Audited""#,
        ),
        (
            "MATCH (h:Host {id: 1}) REMOVE ^h.by",
            r#"missing required property "by", required by its label "Audited""#,
        ),
        (
            "MATCH (h:Host {id: 1}) SET ^h.tag = 2",
            r#"UNIQUE "Audited"."tag" value 2 shared by 2 nodes"#,
        ),
        (
            "MATCH (h:Host {id: 1}) SET ^h.f = 9223372036854775807",
            r#"cannot write a "Host" node with the label "Audited": property "f" is declared float"#,
        ),
        (
            "CREATE ^(:Audited {ref: 1, by: 'bob', tag: 1})",
            "shared by 2 nodes",
        ),
        // Matched by its primary label, the node takes one.
        (
            "MATCH (a:Audited {tag: 1}) SET ^a.ref = 7",
            "cannot modify key property",
        ),
        // Cypher gives no node a second label with a key, and takes no node's
        // primary label.
        ("MATCH (h:Host {id: 3}) SET ^h:Audited", "ambiguous"),
        (
            "CREATE ^(:Host:Audited {id: 4, ref: 4, by: 'x'})",
            "ambiguous",
        ),
        ("MATCH (h:Host {id: 1}) REMOVE ^h:Host", ""),
    ] {
        let at = marked.find('^').expect("a mark");
        let query = marked.replace('^', "");
        let error = run(&repo, &query).expect_err(marked);
        let place = format!("line 1, column {}: ", at + 1);
        assert!(
            error.render(&query).starts_with(&place),
            "{marked}: {error}"
        );
        assert!(error.to_string().contains(says), "{marked}: {error}");
    }
    let after = repo.workspace_snapshot().expect("snapshot").nodes();
    assert_eq!(after.expect("nodes"), before);
    run(&repo, "MATCH (h:Host {id: 3}) SET h.tag = 1, h.n = 'x'").expect("not audited");
}
