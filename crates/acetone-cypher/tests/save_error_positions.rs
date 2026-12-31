//! An error found while a query's changes are saved points at the clause or
//! item that wrote what is refused (acetone-ujss.7).

use std::collections::BTreeMap;

use acetone_cypher::exec::{QueryLimits, Value};
use acetone_cypher::session::{QueryError, Session};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_model::{MAX_ENTRY_KEY_BYTES, MAX_ENTRY_VALUE_BYTES};

/// `L` is keyed by `k`, needs `need`, declares `n` an int and `f` a float, and
/// has `u` (with an index) and `w` unique. `M` is keyed by `k`. `BY` has the
/// discriminator `by`, and `T` an int `n`. Stored: `L` 1 and 2, `M` 1, and a
/// `BY` and a `T` from `L` 1 to `L` 2.
fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    let mut txn = repo.begin_write().expect("begin");
    let types = |names: &[(&str, PropertyType)]| -> BTreeMap<String, PropertyType> {
        names.iter().map(|(n, t)| ((*n).to_owned(), *t)).collect()
    };
    let l = LabelDef::new(
        vec!["k".into()],
        types(&[
            ("k", PropertyType::Int),
            ("n", PropertyType::Int),
            ("f", PropertyType::Float),
        ]),
        ["need".to_owned()],
        ["u".to_owned(), "w".to_owned()],
    );
    let m = LabelDef::new(
        vec!["k".into()],
        [("k".to_owned(), PropertyType::Int)].into(),
        [],
        [],
    );
    for (name, def) in [("L", l), ("M", m)] {
        let (name, def) = (name.to_owned(), def.expect("label"));
        txn.put_schema(&SchemaEntry::Label { name, def })
            .expect("schema");
    }
    let by = RelTypeDef::new(Some("by".into()), BTreeMap::new(), []);
    let t = RelTypeDef::new(
        None,
        types(&[("n", PropertyType::Int), ("f", PropertyType::Float)]),
        [],
    );
    for (name, def) in [("BY", by), ("T", t)] {
        let (name, def) = (name.to_owned(), def.expect("type"));
        txn.put_schema(&SchemaEntry::RelType { name, def })
            .expect("schema");
    }
    txn.put_schema(&SchemaEntry::Index {
        name: "l_u".into(),
        def: IndexDef::new("L", vec!["u".into()]).expect("index"),
    })
    .expect("schema");
    txn.save().expect("save");
    Session::new(&repo)
        .run(
            "CREATE (a:L {k: 1, need: 1, u: 1, w: 1})-[:BY {by: 1}]->(b:L {k: 2, need: 1}), \
             (a)-[:T]->(b), (:M {k: 1})",
        )
        .expect("create");
    (dir, repo)
}

/// Each query marks with `^` where its error should point.
#[test]
fn a_save_error_points_at_what_wrote_the_element() {
    for (marked, says) in [
        // A created node, and which of several.
        (
            "CREATE (:M {k: 5}), ^(:M {k: 1})",
            "conflicts with an existing node",
        ),
        (
            "CREATE (:M {k: 5}) CREATE ^(:M {k: 5})",
            "twice in the same statement",
        ),
        (
            "MATCH (m:M) MERGE (m)-[:T]->^(:L {k: 1, need: 1, u: 4})",
            "conflicts with an existing node",
        ),
        ("CREATE (:M {k: 5}), ^(:M {v: 1})", "missing key property"),
        (
            "CREATE ^(:L {k: 5}) CREATE (:M {k: 5})",
            "missing required property",
        ),
        ("CREATE ^(m {k: 1})", "has no labels"),
        ("CREATE ^(:M {k: [1]}), (:M {k: 5})", "key tuple"),
        // The item that wrote the property, not the last one to run.
        (
            "MATCH (l:L {k: 1}) SET ^l.n = 'x', l.z = 1 SET l.y = 1",
            "is declared int",
        ),
        (
            "MATCH (l:L {k: 1}) SET l.z = 1, ^l += {n: 'x', a: 1}, l.b = 1",
            "is declared int",
        ),
        (
            "MATCH (l:L {k: 1}) SET l.n = 'x', l += {n: 1}, ^l = {k: 1, need: 1, n: 'y'}, l.z = 1",
            "is declared int",
        ),
        (
            "MATCH (l:L {k: 1}) SET l.n = 'x' SET ^l.n = 'y'",
            "is declared int",
        ),
        (
            "CREATE (l:L {k: 5, need: 1, n: 1}) SET l.z = 1, ^l.n = 'x', l.a = 2",
            "is declared int",
        ),
        (
            "CREATE ^(l:L {k: 5, need: 1, n: 'x'}) SET l.z = 1",
            "is declared int",
        ),
        (
            "MERGE (l:L {k: 5}) ON CREATE SET l.need = 1, ^l.n = 'x', l.a = 2",
            "is declared int",
        ),
        (
            "MATCH (l:L {k: 1}) SET l.z = 1, ^l.f = 9007199254740993, l.a = 1",
            "float",
        ),
        (
            "MATCH (l:L {k: 1}) REMOVE l.z, ^l.need SET l.a = 1",
            "missing required property",
        ),
        (
            "MATCH (l:L {k: 1}) SET l.z = 1, ^l.need = null, l.a = 1",
            "missing required property",
        ),
        (
            "MATCH (l:L {k: 1}) SET l.a = 1, ^l = {k: 1} SET l.b = 1",
            "missing required property",
        ),
        (
            "MATCH (l {k: 1, need: 1}) SET l.a = 1, ^l.k = 7, l.b = 1",
            "must not change the key",
        ),
        (
            "MATCH (l {k: 1, need: 1}) SET l.a = 1, ^l = {need: 1}, l.b = 1",
            "without its key property",
        ),
        (
            "MATCH (l {k: 1, need: 1}) REMOVE ^l.k SET l.b = 1",
            "without its key property",
        ),
        (
            "CREATE (m:M {k: 5}) WITH [m][0] AS m SET m.a = 1, ^m.k = 6, m.b = 1",
            "must not change the key",
        ),
        // UNIQUE: by index, by a scan, and within the statement.
        (
            "MATCH (l:L {k: 2}) SET l.a = 1, ^l.u = 1, l.b = 1",
            "UNIQUE",
        ),
        (
            "MATCH (l:L {k: 2}) SET l.a = 1, ^l.w = 1, l.b = 1",
            "UNIQUE",
        ),
        (
            "CREATE (:L {k: 5, need: 1, w: 9}), ^(:L {k: 6, need: 1, w: 9})",
            "UNIQUE",
        ),
        (
            "CREATE (:L {k: 5, need: 1, w: 9}), ^(:L {k: 6, need: 1, w: 1}), (:L {k: 7, need: 1})",
            "UNIQUE",
        ),
        // Labels.
        (
            "MATCH (m:M) SET m.a = 1, ^m:L, m.b = 1",
            "more than one label",
        ),
        (
            "MATCH (m:M) SET m.a = 1 REMOVE ^m:M SET m.b = 1",
            "has no labels",
        ),
        (
            "MATCH (m:M) SET m.need = 1 REMOVE ^m:M SET m.b = 1 SET ^m:L SET m.c = 1",
            "must not change the key",
        ),
        // Relationships.
        (
            "MATCH (a:L {k: 1}), (b:L {k: 2}) CREATE (a)-[:T]->(:L {k: 5, need: 1}), (a)^-[:T]->(b)",
            "conflicts with an existing relationship",
        ),
        (
            "MATCH (a:L {k: 1}), (m:M) CREATE (a)-[:T]->(m) CREATE (a)^-[:T]->(m)",
            "conflicts with an existing relationship",
        ),
        (
            "MATCH (a:L {k: 1}), (m:M) CREATE (a)^-[:BY]->(m), (a)-[:T]->(m)",
            "must supply it",
        ),
        (
            "MATCH (a:L {k: 1}), (m:M) CREATE (a)-[t:T]->(m) SET t.a = 1, ^t.n = 'x', t.b = 1",
            "is declared int",
        ),
        (
            "MATCH (a:L {k: 1}), (m:M) CREATE (a)^-[:T {f: 9007199254740993}]->(m)",
            "float",
        ),
        (
            "MATCH ()-[t:T]->() SET t.a = 1, ^t.n = 'x', t.b = 1",
            "is declared int",
        ),
        (
            "MATCH ()-[t:T]->() SET t.a = 1, ^t = {n: 'x'}, t.b = 1",
            "is declared int",
        ),
        (
            "MATCH ()-[b:BY]->() SET b.a = 1, ^b.by = 2, b.b = 1",
            "cannot modify or remove discriminator",
        ),
        (
            "MATCH ()-[b:BY]->() SET b.a = 1 REMOVE ^b.by SET b.b = 1",
            "cannot modify or remove discriminator",
        ),
        (
            "MATCH ()-[t:T]->() SET t.a = 1, ^t.f = 9007199254740993, t.b = 1",
            "float",
        ),
        // On a later line.
        (
            "MATCH (l:L {k: 1})\nSET l.a = 'é',\n    ^l.n = 'x'",
            "is declared int",
        ),
    ] {
        let query = marked.replace('^', "");
        // The last mark, where an earlier one shows what it is not.
        let column = marked.rfind('^').expect("a mark") - (marked.matches('^').count() - 1);
        let (_dir, repo) = repo();
        let error = Session::new(&repo).run(&query).expect_err(&query);
        assert!(error.to_string().contains(says), "{query}: {error}");
        let QueryError::Persist(refused) = &error else {
            panic!("{query}: {error:?}");
        };
        let span = refused.span.unwrap_or_else(|| panic!("{query}: no place"));
        assert_eq!(&query[span.start..], &query[column..], "{marked}: {error}");
        let (line, col) = span.line_col(&query);
        let place = format!("line {line}, column {col}: ");
        assert!(error.render(&query).starts_with(&place), "{query}");
    }
}

/// The refusal is as short for very many nodes as for a few.
#[test]
fn a_value_that_many_nodes_share_is_refused_in_few_words() {
    let (_dir, repo) = repo();
    let query = "UNWIND range(1, 2000) AS i CREATE (:L {k: 10 + i, need: 1, w: 0})";
    let error = Session::new(&repo).run(query).expect_err("one value");
    let error = error.to_string();
    assert!(error.contains("shared by 2000 nodes"), "{error}");
    assert!(error.ends_with(", … and 1980 more"), "{error}");
}

/// An entry over the size limits (ADR-0137) is refused where it was written.
#[test]
fn a_size_refusal_points_at_what_wrote_the_largest_part() {
    let texts: BTreeMap<String, Value> = [
        ("key", MAX_ENTRY_KEY_BYTES),
        ("value", MAX_ENTRY_VALUE_BYTES),
    ]
    .map(|(name, bytes)| (name.to_owned(), Value::String("x".repeat(bytes))))
    .into();
    for (marked, says) in [
        (
            "CREATE (:M {k: 5}), ^(:M {k: 6, long: $value})",
            "The largest part is property \"long\"",
        ),
        (
            "MATCH (l:L {k: 1}) SET l.a = 1, ^l.long = $value, l.b = 1",
            "The largest part is property \"long\"",
        ),
        (
            "MATCH (l:L {k: 1}) SET l.a = 1, ^l.u = $key, l.b = 1",
            "in index \"l_u\" is too large",
        ),
        (
            "MATCH ()-[t:T]->() SET t.a = 1, ^t.long = $value, t.b = 1",
            "its properties together take",
        ),
        (
            "MATCH (a:L {k: 1}), (m:M) CREATE (a)-[:T]->(m), (a)^-[:BY {by: $key}]->(m)",
            "The largest part is property \"by\"",
        ),
    ] {
        let query = marked.replace('^', "");
        let (_dir, repo) = repo();
        let error = Session::new(&repo)
            .run_with(&query, &texts, &QueryLimits::default())
            .expect_err(&query);
        let text = error.to_string();
        assert!(text.contains(says) && text.len() < 500, "{query}: {text}");
        let QueryError::Persist(refused) = &error else {
            panic!("{query}: not placed: {text}");
        };
        let span = refused.span.unwrap_or_else(|| panic!("{query}: no place"));
        assert_eq!(span.start, marked.find('^').expect("a mark"), "{marked}");
    }
}
