//! `SET n = {…}` and `SET n += {…}` on stored nodes with a declared key
//! (acetone-ujss.4): allowed when the map keeps the key, refused when the key
//! changes or goes, whether or not the query names the label.

use std::collections::BTreeMap;

use acetone_cypher::session::{Outcome, Session};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::schema::{LabelDef, PropertyType, SchemaEntry};
use proptest::prelude::*;

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    let mut txn = repo.begin_write().expect("begin");
    for (name, def) in [
        (
            "P",
            LabelDef::new(
                vec!["id".into()],
                [("id".to_owned(), PropertyType::Int)].into(),
                [],
                [],
            ),
        ),
        (
            "Pair",
            LabelDef::new(
                vec!["a".into(), "b".into()],
                [
                    ("a".to_owned(), PropertyType::Int),
                    ("b".to_owned(), PropertyType::Int),
                ]
                .into(),
                [],
                [],
            ),
        ),
        (
            "Single",
            LabelDef::new(
                vec!["a".into()],
                [("a".to_owned(), PropertyType::Int)].into(),
                [],
                [],
            ),
        ),
        ("Note", LabelDef::surrogate(BTreeMap::new(), [], [])),
    ] {
        txn.put_schema(&SchemaEntry::Label {
            name: name.into(),
            def: def.expect("label"),
        })
        .expect("schema");
    }
    txn.save().expect("save");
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

fn stored(repo: &Repository) -> Vec<Vec<String>> {
    run(
        repo,
        "MATCH (n:P) RETURN n.id, n.name, n.extra ORDER BY n.id",
    )
    .expect("read")
}

#[test]
fn a_map_that_keeps_the_key_is_saved() {
    for query in [
        "MATCH (n:P {id: 1}) SET n = {id: 1, name: 'new'}",
        "MATCH (n:P {id: 1}) SET n = {id: n.id, name: 'new'}",
        "MATCH (n:P {id: 1}) SET n += {id: 1, name: 'new', extra: null}",
        "MATCH (n {id: 1}) SET n = {id: 1, name: 'new'}",
        "MATCH (n:P {id: 1}) SET n = {name: 'new'}, n += {id: 1}",
        "MERGE (n:P {id: 1}) ON MATCH SET n = {id: 1, name: 'new'}",
    ] {
        let (_dir, repo) = repo();
        run(&repo, "CREATE (:P {id: 1, name: 'old', extra: true})").expect("create");
        run(&repo, query).unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(stored(&repo), [["1", "\"new\"", "null"]], "{query}");
    }
}

#[test]
fn a_map_that_changes_or_drops_the_key_is_refused() {
    for query in [
        "MATCH (n:P {id: 1}) SET n = {id: 2, name: 'new'}",
        "MATCH (n:P {id: 1}) SET n = {name: 'new'}",
        "MATCH (n:P {id: 1}) SET n = {id: null, name: 'new'}",
        "MATCH (n:P {id: 1}) SET n = null",
        "MATCH (n:P {id: 1}) SET n = {id: 1.0}",
        "MATCH (n:P {id: 1}) SET n += {id: 2}",
        "MATCH (n:P {id: 1}) SET n += {id: null}",
        "MATCH (n {id: 1}) SET n = {name: 'new'}",
        "MERGE (n:P {id: 1}) ON MATCH SET n = {id: 2}",
        // A node this statement created has its key already.
        "CREATE (n:P {id: 5}) SET n = {id: 6}",
        "CREATE (n:P {id: 5}) SET n = {name: 'new'}",
        "CREATE (n:P {id: 5}) SET n += {id: 6}",
        "MERGE (n:P {id: 5}) ON CREATE SET n = {id: 6}",
        "CREATE (n:Pair {a: 1, b: 2}) SET n = {a: 1, b: 3}",
        "CREATE (n:Note {text: 'x'}) SET n = {text: 'y'}",
    ] {
        let (_dir, repo) = repo();
        run(&repo, "CREATE (:P {id: 1, name: 'old', extra: true})").expect("create");
        let err = run(&repo, query).expect_err(query);
        assert!(
            err.contains("SET must not change the key property")
                || err.contains("without its key property"),
            "{query}: {err}"
        );
        assert_eq!(stored(&repo), [["1", "\"old\"", "true"]], "{query}");
    }
}

#[test]
fn a_key_fault_is_named_for_what_it_is() {
    let (_dir, repo) = repo();
    run(&repo, "CREATE (:P {id: 1})").expect("create");
    for (query, expected) in [
        (
            "MATCH (n:P) SET n = {name: 'x'}",
            "without its key property \"id\"",
        ),
        ("MATCH (n) REMOVE n.id", "without its key property \"id\""),
        ("MATCH (n) SET n.id = 2", "SET must not change the key"),
        // The value was never a key, and no SET changed it.
        ("CREATE (n:P {id: 0.0/0.0}) SET n.name = 'x'", "NaN"),
    ] {
        let err = run(&repo, query).expect_err(query);
        assert!(err.contains(expected), "{query}: {err}");
        assert_eq!(err.contains("map"), expected.contains("without"), "{err}");
    }
}

/// What a map says about one property: not named, null, or a value.
fn entry() -> impl Strategy<Value = Option<&'static str>> {
    prop_oneof![
        1 => Just(None),
        1 => Just(Some("null")),
        4 => prop::sample::select(vec!["1", "2", "'1'"]).prop_map(Some),
    ]
}

proptest! {
    #![proptest_config(acetone_testkit::cases(256))]

    /// Invariant 3: whatever map is written, onto a stored or a created node,
    /// each part of its key stays as it was or the statement is refused and
    /// changes nothing.
    #[test]
    fn a_whole_map_never_changes_a_key(
        composite in any::<bool>(),
        stored in any::<bool>(),
        named in any::<bool>(),
        merge in any::<bool>(),
        map in [entry(), entry(), entry()],
    ) {
        // `b` is part of Pair's key, and an ordinary property of Single.
        let (label, key) = if composite { ("Pair", 2) } else { ("Single", 1) };
        let names = ["a", "b", "c"];
        let before = ["1", "2", "'1'"];
        let written = names
            .iter()
            .zip(&map)
            .filter_map(|(name, value)| value.map(|value| format!("{name}: {value}")))
            .collect::<Vec<_>>()
            .join(", ");
        let op = if merge { "+=" } else { "=" };
        let set = format!("SET n {op} {{{written}}}");
        let create = format!("CREATE (n:{label} {{a: 1, b: 2, c: '1'}})");

        let after: Vec<&str> = before
            .iter()
            .zip(&map)
            .map(|(old, new)| new.unwrap_or(if merge { old } else { "null" }))
            .collect();
        let keeps_key = after[..key] == before[..key];

        let (_dir, repo) = repo();
        let result = if stored {
            run(&repo, &create).expect("create");
            let pattern = if named { format!("(n:{label})") } else { "(n)".into() };
            run(&repo, &format!("MATCH {pattern} {set}"))
        } else {
            run(&repo, &format!("{create} {set}"))
        };
        prop_assert_eq!(result.is_ok(), keeps_key, "{} {:?}", set, result);

        let rows = run(&repo, "MATCH (n) RETURN n.a, n.b, n.c").expect("read");
        let shown = |values: &[&str]| -> Vec<String> {
            values.iter().map(|v| v.replace('\'', "\"")).collect()
        };
        let expected = match (keeps_key, stored) {
            (true, _) => vec![shown(&after)],
            (false, true) => vec![shown(&before)],
            (false, false) => vec![],
        };
        prop_assert_eq!(rows, expected);
    }
}

#[test]
fn a_created_node_can_still_be_given_the_key_it_lacks() {
    for query in [
        "CREATE (n:P) SET n = {id: 7}",
        "CREATE (n:P) SET n += {id: 7}",
        "CREATE (n) SET n:P SET n = {id: 7}",
        // `id` was no key until the node took the label.
        "CREATE (n:Note {id: 6}) SET n:P REMOVE n:Note SET n = {id: 7}",
        "CREATE (n:P {id: 7, name: 'x'}) SET n = {id: 7}",
    ] {
        let (_dir, repo) = repo();
        run(&repo, query).unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(stored(&repo), [["7", "null", "null"]], "{query}");
    }
}

#[test]
fn naming_the_key_itself_is_still_refused_before_the_query_runs() {
    let (_dir, repo) = repo();
    for query in [
        "MATCH (n:P) SET n.id = 1",
        "MATCH (n:P) REMOVE n.id",
        "MERGE (n:P {id: 5}) ON CREATE SET n.id = 6",
    ] {
        let err = run(&repo, query).expect_err(query);
        assert!(err.contains("cannot modify key property"), "{query}: {err}");
    }
}
