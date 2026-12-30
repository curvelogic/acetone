//! Snapshot corpus for user-facing Cypher diagnostics.
//!
//! Each input is rendered exactly as the CLI surfaces it to a user (parse
//! error via `ParseError::render`, binder error via `BindError::render`) and
//! captured with `insta`. The point is a single reviewable file of every
//! diagnostic, so the 0.1.1 error-message beads land as visible snapshot
//! diffs (`cargo insta review`) rather than silent rewordings.
//!
//! The baseline captures the current output — terse messages and missing
//! suggestions still to be improved by later beads — so that those changes
//! are reviewed diffs, not invisible ones. (The redundant `at bytes …`
//! suffix has been removed in favour of the `line/column` location.)

use acetone_cypher::bind::{BindMode, Catalogue, bind};
use acetone_cypher::parse;
use acetone_cypher::session::Session;
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::schema::{LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use std::collections::BTreeMap;

/// Render the diagnostic a user would see for a read query: parse, then bind
/// in lenient mode (the CLI's mode when no schema is declared). Returns the
/// exact rendered string, or a marker when the input unexpectedly succeeds.
fn diagnose(query: &str) -> String {
    let parsed = match parse(query) {
        Ok(p) => p,
        Err(e) => return e.render(query),
    };
    match bind(query, &parsed, &Catalogue::empty(), BindMode::Lenient) {
        Ok(_) => "(*no diagnostic: parses and binds cleanly*)".to_string(),
        Err(e) => e.render(query),
    }
}

/// A small catalogue for the strict-mode "did you mean" cases: a shaped `Host`
/// label and a `RUNS` relationship type give the label/property/rel-type
/// suggestions something to match against.
fn suggestion_catalogue() -> Catalogue {
    let mut types = BTreeMap::new();
    types.insert("hostname".to_string(), PropertyType::String);
    let label = LabelDef::new(vec!["hostname".to_string()], types, [], []).unwrap();
    Catalogue::from_entries([
        SchemaEntry::Label {
            name: "Host".into(),
            def: label,
        },
        SchemaEntry::RelType {
            name: "RUNS".into(),
            def: RelTypeDef::new(None, BTreeMap::new(), []).unwrap(),
        },
    ])
}

/// As [`diagnose`], but binds in strict mode against [`suggestion_catalogue`],
/// so unknown labels, relationship types and properties are hard errors that
/// carry near-match suggestions.
fn diagnose_strict(query: &str) -> String {
    let parsed = match parse(query) {
        Ok(p) => p,
        Err(e) => return e.render(query),
    };
    match bind(query, &parsed, &suggestion_catalogue(), BindMode::Strict) {
        Ok(_) => "(*no diagnostic: parses and binds cleanly*)".to_string(),
        Err(e) => e.render(query),
    }
}

/// Inputs whose diagnostics we pin. Grouped by the layer they exercise; the
/// parser set seeds from `corpus.rs`'s INVALID list, the binder set covers the
/// name/scope/aggregation failures reachable without a declared schema.
const DIAGNOSTICS: &[(&str, &str)] = &[
    // --- lexer ---
    ("lex/unterminated-string", "RETURN 'unterminated"),
    ("lex/unterminated-block-comment", "RETURN /* open"),
    // --- parser ---
    ("parse/unclosed-node-pattern", "MATCH (n:Host RETURN n"),
    (
        "parse/expression-expected",
        "MATCH (n:Host) WHERE n.x > RETURN n",
    ),
    ("parse/unknown-leading-keyword", "MATCHX (n) RETURN n"),
    ("parse/incomplete-match", "MATCH (n)"),
    ("parse/bare-return", "RETURN"),
    ("parse/double-return", "MATCH (n) RETURN n RETURN n"),
    ("parse/where-without-predicate", "MATCH (n) WHERE RETURN n"),
    ("parse/incomplete-return-expr", "MATCH (n) RETURN"),
    (
        "parse/integer-out-of-range",
        "RETURN 9223372036854775808 AS literal",
    ),
    ("parse/at-bare-refspec", "MATCH (n) AT 3db804f9 RETURN n"),
    // An unsupported construct is named, not mis-diagnosed as a clause-
    // structure problem ("no clause may follow RETURN").
    (
        "parse/map-projection",
        "MATCH (s:Host) RETURN s{.name, .tier}",
    ),
    ("parse/union", "MATCH (n) RETURN n UNION MATCH (m) RETURN m"),
    ("parse/foreach", "FOREACH (x IN [1] | CREATE (:N))"),
    ("parse/load-csv", "LOAD CSV FROM 'f' AS row RETURN row"),
    ("parse/call-subquery", "CALL { RETURN 1 AS x } RETURN x"),
    (
        "parse/exists-subquery",
        "MATCH (n) WHERE EXISTS { (n)-->() } RETURN n",
    ),
    (
        "parse/count-subquery",
        "MATCH (n) RETURN COUNT { (n)-->() }",
    ),
    (
        "parse/collect-subquery",
        "MATCH (n) RETURN COLLECT { MATCH (n)-->(m) RETURN m }",
    ),
    (
        "parse/shortest-path",
        "MATCH p = shortestPath((a)-[*]-(b)) RETURN p",
    ),
    (
        "parse/limit-before-skip",
        "MATCH (n) RETURN n LIMIT 1 SKIP 2",
    ),
    (
        "parse/with-where-before-limit",
        "MATCH (n) WITH n WHERE n.x = 1 LIMIT 1 RETURN n",
    ),
    (
        "parse/where-after-return",
        "MATCH (n) RETURN n WHERE n.x = 1",
    ),
    ("parse/set-an-expression", "MATCH (n) SET (n.m).x = 1"),
    // --- binder ---
    (
        "bind/exists-function",
        "MATCH (n) WHERE exists(n.x) RETURN n",
    ),
    (
        "bind/shortest-path-function",
        "MATCH (a), (b) RETURN shortestPath((a)-[*]-(b))",
    ),
    (
        "bind/all-shortest-paths-function",
        "MATCH (a), (b) RETURN allShortestPaths((a)-[*]-(b))",
    ),
    ("bind/create-undirected", "CREATE (:A)-[:R]-(:B)"),
    ("bind/merge-variable-length", "MERGE (:A)-[:R*2]->(:B)"),
    (
        "bind/unknown-procedure",
        "MATCH (n) CALL nope() YIELD x RETURN x",
    ),
    (
        "bind/procedure-arguments",
        "MATCH (n) CALL acetone.log(1, 2, 3) YIELD commit RETURN commit",
    ),
    (
        "bind/unknown-yield-column",
        "CALL acetone.log() YIELD commit, nope RETURN commit",
    ),
    (
        "bind/yield-already-bound",
        "MATCH (n) CALL acetone.log() YIELD commit AS n RETURN n",
    ),
    ("bind/undefined-variable", "MATCH (n) RETURN m"),
    (
        "bind/undefined-in-where",
        "MATCH (n) WHERE m.x > 1 RETURN n",
    ),
    (
        "bind/order-by-undefined",
        "MATCH (n) RETURN n.x ORDER BY nope",
    ),
    // A bare `[LINK]` is a variable, not a type: CREATE has no type at all.
    ("bind/create-rel-missing-type", "CREATE (:A)-[]->(:B)"),
    // Two types on one created relationship: identity would be ambiguous.
    ("bind/create-rel-multiple-types", "CREATE (:A)-[:X|Y]->(:B)"),
    // Unknown function: a near typo gets a "did you mean", nonsense does not.
    // (Function resolution is schema-independent, so it fires in lenient mode.)
    ("bind/unknown-function-typo", "RETURN toUppr('a')"),
    ("bind/unknown-function-nonsense", "RETURN frobnicate(1)"),
];

/// Strict-mode inputs whose diagnostics we pin: unknown labels, relationship
/// types and properties, each with a near typo (suggested) and nonsense (not).
const STRICT_DIAGNOSTICS: &[(&str, &str)] = &[
    ("bind/unknown-label-typo", "MATCH (n:Hst) RETURN n"),
    ("bind/unknown-label-nonsense", "MATCH (n:Zzzzzz) RETURN n"),
    (
        "bind/unknown-rel-type-typo",
        "MATCH (h:Host)-[:RUNZ]->(x:Host) RETURN h",
    ),
    (
        "bind/unknown-rel-type-nonsense",
        "MATCH (h:Host)-[:ZZZZZZ]->(x:Host) RETURN h",
    ),
    // Open shape (ADR-0070): undeclared properties on a typed label BIND
    // CLEANLY — the typo signal is a session advisory, not a bind error.
    // These entries document the absence deliberately.
    (
        "bind/ambiguous-aggregation (acetone-1qj)",
        "MATCH (n)--(m) RETURN n.x + count(m)",
    ),
    (
        "bind/undeclared-property-typo-is-not-an-error (ADR-0070)",
        "MATCH (h:Host {hstname: 'a'}) RETURN h",
    ),
    (
        "bind/undeclared-property-nonsense-is-not-an-error (ADR-0070)",
        "MATCH (h:Host {zzzzzzz: 1}) RETURN h",
    ),
];

/// Statements refused while they run or while their changes are saved, against
/// a graph holding `(:Host {hostname: 'a'})-[:RUNS]->(:Host {hostname: 'b'})`.
const STORED_DIAGNOSTICS: &[(&str, &str)] = &[
    // --- run ---
    ("run/type-error", "MATCH (h:Host) RETURN h.hostname - 1"),
    ("run/division-by-zero", "RETURN 1 / 0"),
    ("run/negative-limit", "MATCH (h:Host) RETURN h LIMIT -1"),
    ("run/delete-connected", "MATCH (h:Host) DELETE h"),
    ("run/merge-null", "MERGE (:Host {hostname: 'c', os: null})"),
    (
        "run/map-property",
        "CREATE (h:Host {hostname: 'c'}) SET h.tags = [{a: 1}]",
    ),
    (
        "run/procedure-failure",
        "MATCH (h:Host) CALL acetone.log('no-such-ref') YIELD commit RETURN commit",
    ),
    // --- save ---
    ("save/duplicate-key", "CREATE (:Host {hostname: 'a'})"),
    (
        "save/duplicate-key-in-statement",
        "CREATE (:Host {hostname: 'c'}) CREATE (:Host {hostname: 'c'})",
    ),
    ("save/missing-key", "CREATE (:Host {os: 'x'})"),
    ("save/no-label", "CREATE (n {hostname: 'c'})"),
    ("save/key-changed", "MATCH (n) SET n.hostname = 'z'"),
    ("save/wrong-type", "CREATE (:Host {hostname: 1})"),
    (
        "save/duplicate-relationship",
        "MATCH (a {hostname: 'a'}), (b {hostname: 'b'}) CREATE (a)-[:RUNS]->(b)",
    ),
];

#[test]
fn run_and_save_diagnostics_snapshot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    let mut txn = repo.begin_write().expect("begin");
    let mut types = BTreeMap::new();
    types.insert("hostname".to_string(), PropertyType::String);
    txn.put_schema(&SchemaEntry::Label {
        name: "Host".into(),
        def: LabelDef::new(vec!["hostname".into()], types, [], []).expect("label"),
    })
    .expect("schema");
    txn.put_schema(&SchemaEntry::RelType {
        name: "RUNS".into(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("type"),
    })
    .expect("schema");
    txn.save().expect("save");
    Session::new(&repo)
        .run("CREATE (:Host {hostname: 'a'})-[:RUNS]->(:Host {hostname: 'b'})")
        .expect("create");
    let mut out = String::new();
    for (label, query) in STORED_DIAGNOSTICS {
        let error = match Session::new(&repo).run(query) {
            Ok(_) => "(*no diagnostic*)".to_string(),
            Err(e) => e.render(query),
        };
        out.push_str(&format!(
            "### {label}\ninput:  {query}\nerror:  {error}\n\n"
        ));
    }
    insta::assert_snapshot!("run_and_save_diagnostics", out);
}

#[test]
fn cypher_diagnostics_snapshot() {
    let mut out = String::new();
    for (label, query) in DIAGNOSTICS {
        out.push_str("### ");
        out.push_str(label);
        out.push('\n');
        out.push_str("input:  ");
        out.push_str(query);
        out.push('\n');
        out.push_str("error:  ");
        out.push_str(&diagnose(query));
        out.push_str("\n\n");
    }
    for (label, query) in STRICT_DIAGNOSTICS {
        out.push_str("### ");
        out.push_str(label);
        out.push_str(" (strict)\n");
        out.push_str("input:  ");
        out.push_str(query);
        out.push('\n');
        out.push_str("error:  ");
        out.push_str(&diagnose_strict(query));
        out.push_str("\n\n");
    }
    insta::assert_snapshot!("cypher_diagnostics", out);
}
