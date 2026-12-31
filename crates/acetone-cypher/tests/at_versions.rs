//! `MATCH … AT` reads another version as that version's own query would,
//! whatever the schema it was committed with (ADR-0128).

use std::collections::BTreeMap;

use acetone_cypher::session::{Outcome, Session};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};

fn label(name: &str, key: &str) -> SchemaEntry {
    let ty = match key {
        "name" => PropertyType::String,
        _ => PropertyType::Int,
    };
    let types = BTreeMap::from([(key.to_owned(), ty)]);
    SchemaEntry::Label {
        name: name.into(),
        def: LabelDef::new(vec![key.into()], types, [], []).expect("label"),
    }
}

fn index(label: &str) -> SchemaEntry {
    SchemaEntry::Index {
        name: "by_v".into(),
        def: IndexDef::new(label, vec!["v".into()]).expect("index"),
    }
}

/// `old` keys `P` on `name` and indexes `Q`; `main` keys `P` on `id` and has an
/// index of the same name over `P`. Each has a relationship from its `P` to its
/// `Q`.
fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    let commit = |schema: &[SchemaEntry], queries: &[&str]| {
        let mut txn = repo.begin_write().expect("begin");
        for entry in schema {
            txn.put_schema(entry).expect("schema");
        }
        txn.save().expect("save");
        for query in queries {
            rows(&repo, query);
        }
        let txn = repo.begin_write().expect("begin");
        txn.commit("version", &[], None).expect("commit");
    };
    let r = SchemaEntry::RelType {
        name: "R".into(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("type"),
    };
    commit(&[label("Q", "id"), r], &[]);
    repo.create_branch("old", None).expect("branch");
    commit(
        &[label("P", "id"), index("P")],
        &["CREATE (:P {id: 1, name: 'new', v: 1})-[:R]->(:Q {id: 1, v: 1})"],
    );
    repo.checkout_branch("old").expect("checkout");
    commit(
        &[label("P", "name"), index("Q")],
        &[
            "CREATE (:P {name: 'a', id: 1, v: 1})-[:R]->(:Q {id: 1, v: 1})",
            "CREATE (:P {name: 'b', id: 1, v: 2}), (:P {name: 'c', id: 2, v: 1})",
        ],
    );
    repo.checkout_branch("main").expect("checkout");
    (dir, repo)
}

fn rows(repo: &Repository, query: &str) -> Vec<String> {
    let outcome = Session::new(repo)
        .run(query)
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    let (Outcome::Read(result) | Outcome::Write(result)) = outcome;
    let row = |row: &Vec<acetone_cypher::exec::value::Value>| {
        let values: Vec<String> = row.iter().map(|value| value.format()).collect();
        values.join(" ")
    };
    result.rows.iter().map(row).collect()
}

#[test]
fn an_older_version_answers_whatever_its_keys_and_indexes_were() {
    let (_dir, repo) = repo();
    let ordered = "RETURN n.name ORDER BY n.name";
    for (find, expected) in [
        // The key of `P` in the workspace, and an ordinary property there.
        ("MATCH (n:P {id: 1}) AT 'old'", vec!["\"a\"", "\"b\""]),
        // The other way about.
        ("MATCH (n:P {name: 'b'}) AT 'old'", vec!["\"b\""]),
        // Both versions have an index `by_v`: this one is of `P` here, and of
        // `Q` there.
        ("MATCH (n:P {v: 1}) AT 'old'", vec!["\"a\"", "\"c\""]),
        ("MATCH (n:P) AT 'old' WHERE n.v >= 2", vec!["\"b\""]),
        ("MATCH (n:P)-[:R]->(:Q {v: 1}) AT 'old'", vec!["\"a\""]),
        ("MATCH (n:P {v: 1})", vec!["\"new\""]),
    ] {
        assert_eq!(
            rows(&repo, &format!("{find} {ordered}")),
            expected,
            "{find}"
        );
        // A write reads the older version in the same way.
        let write = format!("{find} WITH n CREATE (:Q {{id: 10 + n.id * 10 + n.v}}) {ordered}");
        assert_eq!(rows(&repo, &write), expected, "{write}");
        rows(&repo, "MATCH (q:Q) WHERE q.id <> 1 DELETE q");
    }
}

#[test]
fn each_clause_reads_the_version_it_names() {
    let (_dir, repo) = repo();
    let query = "MATCH (a:P {v: 1}) AT 'old' MATCH (b:P {v: 1}) AT 'main' \
                 MATCH (c:P {v: 2}) AT 'old' MATCH (d:P {v: 1}) \
                 RETURN a.name, b.name, c.name, d.name ORDER BY a.name";
    assert_eq!(
        rows(&repo, query),
        ["\"a\" \"new\" \"b\" \"new\"", "\"c\" \"new\" \"b\" \"new\""]
    );
}
