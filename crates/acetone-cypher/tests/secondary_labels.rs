//! Queries that write to nodes with a secondary label: one with a key, which
//! import can store and Cypher cannot create (ADR-0130), and one with none,
//! which Cypher gives and takes away (ADR-0133).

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
        ("ref".to_owned(), PropertyType::Int),
        ("n".to_owned(), PropertyType::Int),
        ("f".to_owned(), PropertyType::Float),
    ]);
    let host_def = LabelDef::new(
        vec!["id".into()],
        [("id".to_owned(), PropertyType::Int)].into(),
        [],
        [],
    );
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

/// `Extra` and `Tagged`, with no key and a rule each, beside the graph of
/// [`repo`].
fn with_keyless() -> (tempfile::TempDir, Repository) {
    let (dir, repo) = repo();
    let mut tx = repo.begin_write().expect("begin");
    let types = BTreeMap::from([("f".to_owned(), PropertyType::Float)]);
    let extra = LabelDef::keyless(types, ["by".to_owned()], []).expect("label");
    let tagged = LabelDef::keyless(BTreeMap::new(), [], ["tag".to_owned()]).expect("label");
    for (name, def) in [("Extra", extra), ("Tagged", tagged)] {
        let name = name.to_owned();
        tx.put_schema(&SchemaEntry::Label { name, def })
            .expect("schema");
    }
    tx.save().expect("save");
    (dir, repo)
}

/// The labels beside `Host` of host `id`.
fn others(repo: &Repository, id: i64) -> Vec<String> {
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let record = snapshot.get_node(&host(id)).expect("read").expect("a node");
    record.secondary_labels().to_vec()
}

#[test]
fn a_query_gives_and_takes_a_label_with_no_key() {
    let (_dir, repo) = with_keyless();
    for (query, id, want) in [
        ("CREATE (:Host:Extra {id: 4, by: 'x'})", 4, &["Extra"][..]),
        // Wherever the label with the key stands.
        (
            "CREATE (:Tagged:Extra:Host {id: 5, by: 'x'})",
            5,
            &["Extra", "Tagged"],
        ),
        ("MERGE (:Extra:Host {id: 6, by: 'x'})", 6, &["Extra"]),
        ("MERGE (:Extra:Host {id: 6, by: 'x'})", 6, &["Extra"]),
        ("MATCH (h:Host {id: 3}) SET h:Extra", 3, &["Extra"]),
        (
            "MATCH (h:Extra) WHERE h.id = 3 SET h:Tagged",
            3,
            &["Extra", "Tagged"],
        ),
        ("MATCH (h:Host {id: 3}) REMOVE h:Extra", 3, &["Tagged"]),
        (
            "MERGE (h:Host {id: 7}) ON CREATE SET h:Tagged",
            7,
            &["Tagged"],
        ),
        // Beside a second label that has a key, as import can store it.
        (
            "MATCH (h:Host {id: 1}) SET h:Extra",
            1,
            &["Extra", "Audited"],
        ),
        ("MATCH (h:Host {id: 1}) REMOVE h:Extra", 1, &["Audited"]),
    ] {
        run(&repo, query).unwrap_or_else(|error| panic!("{query}: {error}"));
        assert_eq!(others(&repo, id), want, "{query}");
    }
    let nodes = repo.workspace_snapshot().expect("snapshot").nodes();
    assert_eq!(nodes.expect("nodes").len(), 7, "no node was made twice");
}

#[test]
fn a_query_is_refused_for_the_rules_of_a_label_with_no_key() {
    let (_dir, repo) = with_keyless();
    let before = repo.workspace_snapshot().expect("snapshot").nodes();
    let before = before.expect("nodes");
    let no_key = r#""Extra" is declared with no key, for nodes that another label identifies"#;
    for (query, says) in [
        ("CREATE (:Extra {id: 4, by: 'x'})", no_key),
        ("MERGE (:Extra {id: 4, by: 'x'})", no_key),
        ("CREATE (:Nope:Extra {id: 4})", r#"unknown label "Nope""#),
        (
            "CREATE (:Host:Extra {id: 4})",
            r#"missing required property "by", required by its label "Extra""#,
        ),
        (
            "MATCH (h:Host {id: 3}) SET h:Extra, h.f = 'x'",
            r#""f" is declared float by its label "Extra""#,
        ),
        (
            "MATCH (h:Host) SET h:Tagged, h.tag = 1",
            r#"UNIQUE "Tagged"."tag" value 1 shared by 3 nodes"#,
        ),
    ] {
        let error = run(&repo, query).expect_err(query);
        assert!(error.to_string().contains(says), "{query}: {error}");
    }
    let after = repo.workspace_snapshot().expect("snapshot").nodes();
    assert_eq!(after.expect("nodes"), before);
}

/// Two nodes have the key `Audited {ref: 1}`: one as its own, and host 1 as
/// that of its other label. Every way to look the key up finds both.
#[test]
fn a_key_lookup_finds_the_nodes_of_a_secondary_label_too() {
    let (_dir, repo) = repo();
    let mut tx = repo.begin_write().expect("begin");
    let by = |rest: &[(&str, i64)]| {
        let rest = rest.iter().map(|(p, v)| ((*p).to_owned(), Value::Int(*v)));
        rest.chain([("by".to_owned(), Value::String("ann".into()))])
            .collect::<BTreeMap<_, _>>()
    };
    let audited = NodeKey::new("Audited", vec![Value::Int(1)]).expect("key");
    tx.put_node(&audited, &NodeRecord::new([], by(&[("tag", 8)])))
        .expect("put");
    let host_1 = NodeRecord::new(["Audited".to_owned()], by(&[("tag", 1), ("ref", 1)]));
    tx.put_node(&host(1), &host_1).expect("put");
    tx.commit("two with one key", &[], None).expect("commit");

    let tags = |query: &str| {
        let found = Session::new(&repo).run(query).expect(query);
        format!("{:?}", found.result().rows)
    };
    let all = tags("MATCH (a:Audited) WHERE a.ref + 0 = 1 RETURN a.tag AS t ORDER BY t");
    assert!(all.contains("Int(1)") && all.contains("Int(8)"), "{all}");
    for query in [
        "MATCH (a:Audited {ref: 1}) RETURN a.tag AS t ORDER BY t",
        "MATCH (a:Audited) WHERE a.ref IN [1, 5] RETURN a.tag AS t ORDER BY t",
        "UNWIND [1.0, 6] AS r MATCH (a:Audited {ref: r}) RETURN a.tag AS t ORDER BY t",
        "MATCH (a:Audited {ref: 1}) AT 'HEAD' RETURN a.tag AS t ORDER BY t",
    ] {
        assert_eq!(tags(query), all, "{query}");
    }
    // A write reaches both, and a `MERGE` finds what a `MATCH` does.
    run(&repo, "MATCH (a:Audited {ref: 1}) SET a.n = 5").expect("set");
    run(&repo, "MERGE (a:Audited {ref: 1}) SET a.f = 2").expect("merge");
    let both = tags("MATCH (a:Audited) WHERE a.n = 5 AND a.f = 2 RETURN a.tag AS t ORDER BY t");
    assert_eq!(both, all);
}
