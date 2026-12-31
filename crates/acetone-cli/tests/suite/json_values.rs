//! One JSON form for values (ADR-0105): what export, `query`, the change
//! report and the daemon write is the same, and import reads it back.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value as Json, json};

use crate::common::{
    Daemon, acetone, acetone_with_stdin, declare_as_0_7_0, hello, init, ok, read_frame, refused,
    terminal, write_frame,
};
use crate::export::assert_same_roots;

/// A property of every kind a graph can store, and its JSON.
fn every_kind() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        ("s", "string", r#""text""#),
        ("empty_list", "list", "[]"),
        ("t", "bool", "true"),
        ("i", "int", "9223372036854775807"),
        ("whole", "float", "8.0"),
        ("large", "float", "1000000000000000.0"),
        ("huge", "float", "1e+300"),
        ("zero", "float", "-0.0"),
        ("nan", "float", r#"{"$type":"float","value":"NaN"}"#),
        ("inf", "float", r#"{"$type":"float","value":"-Infinity"}"#),
        ("b", "bytes", r#"{"$type":"bytes","hex":"00ff"}"#),
        ("d", "date", r#"{"$type":"date","days":-20000}"#),
        ("time", "time", r#"{"$type":"time","nanos":86399999999999}"#),
        (
            "dt",
            "datetime",
            r#"{"$type":"datetime","epoch_nanos":-1,"offset_minutes":-60}"#,
        ),
        (
            "dur",
            "duration",
            r#"{"$type":"duration","days":2,"months":-1,"nanos":3}"#,
        ),
        (
            "l",
            "list",
            r#"[1,2.0,null,"x",[{"$type":"date","days":1}],{"$type":"float","value":"NaN"}]"#,
        ),
    ]
}

/// `K` keyed on `on`, and the relationship type `R`, with every other property
/// typed too if `typed`.
fn declare(repo: &Path, typed: bool, key: &str) {
    init(repo);
    let types = |own: (&str, &str)| -> Json {
        let kinds = every_kind();
        let kinds = kinds.iter().map(|(name, ty, _)| (*name, *ty));
        let all = typed.then(|| kinds.chain([own])).into_iter().flatten();
        all.map(|(name, ty)| (name.to_owned(), json!(ty)))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    let mut label_types = types(("on", key));
    label_types["on"] = json!(key);
    let schema = json!({
        "labels": [{"name": "K", "key": ["on"], "types": label_types}],
        "relationship_types": [
            {"name": "R", "discriminator": "n", "types": types(("n", "float"))}
        ],
    });
    ok(&acetone_with_stdin(
        repo,
        &["schema", "apply", "-"],
        &schema.to_string(),
    ));
    ok(&acetone(repo, &["commit", "-m", "schema"]));
}

fn import_nodes(repo: &Path, format: &str, file: &Path) {
    let file = file.to_str().expect("utf-8");
    ok(&acetone(
        repo,
        &["import", "--format", format, file, "--label", "K"],
    ));
}

fn import_edges(repo: &Path, format: &str, file: &Path, disc: &str) {
    let file = file.to_str().expect("utf-8");
    ok(&acetone(
        repo,
        &[
            "import", "--format", format, file, "--edge", "R", "--from", "K=src", "--to", "K=dst",
            "--disc", disc,
        ],
    ));
}

/// A graph whose node key is a date, and whose node and relationship hold a
/// property of every kind.
fn graph(dir: &Path, typed: bool) -> PathBuf {
    let repo = dir.join("repo");
    declare(&repo, typed, "date");
    let props: String = every_kind()
        .iter()
        .map(|(name, _, json)| format!(",{name:?}:{json}"))
        .collect();
    let day = |days: i64| format!(r#"{{"$type":"date","days":{days}}}"#);
    let nodes = dir.join("k.ndjson");
    fs::write(
        &nodes,
        format!(
            "{{\"on\":{}{props}}}\n{{\"on\":{}{props}}}\n",
            day(1),
            day(2)
        ),
    )
    .expect("write");
    import_nodes(&repo, "ndjson", &nodes);
    let edges = dir.join("r.ndjson");
    fs::write(
        &edges,
        format!(
            "{{\"src\":{},\"dst\":{},\"n\":1.5{props}}}\n",
            day(1),
            day(2)
        ),
    )
    .expect("write");
    import_edges(&repo, "ndjson", &edges, "n");
    repo
}

#[test]
fn every_kind_of_value_survives_export_and_import() {
    // A CSV cell is text, so there the types must be declared.
    for (format, typed) in [
        ("json", false),
        ("ndjson", false),
        ("ndjson", true),
        ("csv", true),
    ] {
        let from = tempfile::tempdir().expect("tempdir");
        let to = tempfile::tempdir().expect("tempdir");
        let repo = graph(from.path(), typed);
        let out = from.path().join("out");
        ok(&acetone(
            &repo,
            &["export", "--format", format, "--out", out.to_str().unwrap()],
        ));
        let copy = to.path().join("repo");
        declare(&copy, typed, "date");
        import_nodes(&copy, format, &out.join(format!("nodes/K.{format}")));
        import_edges(
            &copy,
            format,
            &out.join(format!("relationships/R.{format}")),
            "disc",
        );
        assert_same_roots(from.path(), to.path());
    }
}

#[test]
fn every_surface_writes_one_form() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = graph(dir.path(), false);
    let exported = ok(&acetone(
        &repo,
        &["export", "--format", "ndjson", "--label", "K"],
    ));
    let exported: Json = serde_json::from_str(exported.lines().next().unwrap()).expect("json");
    let report: Json = serde_json::from_str(&ok(&acetone(
        &repo,
        &["report", "HEAD~2", "HEAD", "--json"],
    )))
    .expect("json");
    let diff: Json =
        serde_json::from_str(&ok(&acetone(&repo, &["diff", "HEAD~2", "HEAD", "--json"])))
            .expect("json");
    assert_eq!(diff["changes"][0]["key"], report["nodes"][0]["key"]);
    let socket = dir.path().join("s");
    let _daemon = Daemon::start(&repo, &socket, &[], &[]);
    let mut s = hello(&socket);
    for (name, _, text) in every_kind() {
        let cypher = format!("MATCH (k:K) RETURN k.{name} AS v, properties(k) AS props LIMIT 1");
        let queried = ok(&acetone(&repo, &["query", "--format", "json", &cypher]));
        // The text itself, so that a float cannot pass for an integer.
        let spaced = text.replace(':', ": ").replace(',', ", ");
        assert!(
            queried.contains(&format!("{{\"v\": {spaced}, ")),
            "{name}: {queried}"
        );
        let expected: Json = serde_json::from_str(text).expect("json");
        assert_eq!(exported[name].to_string(), expected.to_string(), "{name}");
        let after = &report["nodes"][0]["properties"][name]["after"];
        assert_eq!(after.to_string(), expected.to_string(), "{name}");
        write_frame(
            &mut s,
            &json!({"id": 1, "verb": "query", "params": {"cypher": cypher}}),
        );
        let row = read_frame(&mut s);
        for value in [&row["row"]["values"][0], &row["row"]["values"][1][name]] {
            assert_eq!(value.to_string(), expected.to_string(), "{name}");
        }
        assert_eq!(terminal(&mut s)["ok"]["rows"], 1);
    }
}

#[test]
fn a_deep_value_arrives_whole() {
    use std::io::Read;
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    declare(&repo, false, "int");
    let file = dir.path().join("deep.ndjson");
    let stored = format!("{}1{}", "[".repeat(100), "]".repeat(100));
    fs::write(&file, format!("{{\"on\":1,\"p\":{stored}}}\n")).expect("write");
    import_nodes(&repo, "ndjson", &file);
    let socket = dir.path().join("s");
    let _daemon = Daemon::start(&repo, &socket, &[], &[]);
    let mut s = hello(&socket);

    // Past the 128 levels at which a JSON parser may stop, and as deep as a
    // query can nest, with a node inside.
    for (depth, inner, text) in [(200, "1", "1"), (250, "k", stored.as_str())] {
        let cypher =
            format!("MATCH (k:K) RETURN reduce(a = {inner}, i IN range(1, {depth}) | [a]) AS deep");
        let open = "[".repeat(depth);
        let close = "]".repeat(depth);
        let whole = |out: &str| {
            assert!(!out.contains("null"), "{out}");
            assert!(
                out.contains(&open) && out.contains(text) && out.contains(&close),
                "{out}"
            );
        };
        whole(&ok(&acetone(
            &repo,
            &["query", "--format", "json", &cypher],
        )));
        write_frame(
            &mut s,
            &json!({"id": 1, "verb": "query", "params": {"cypher": cypher}}),
        );
        // `read_frame` has such a parser, so look at the text.
        let mut len = [0u8; 4];
        s.read_exact(&mut len).expect("length");
        let mut frame = vec![0u8; u32::from_be_bytes(len) as usize];
        s.read_exact(&mut frame).expect("frame");
        whole(&String::from_utf8(frame).expect("utf-8"));
        assert_eq!(terminal(&mut s)["ok"]["rows"], 1);
    }
}

#[test]
fn an_object_that_is_not_a_value_is_refused_by_import() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    declare(&repo, false, "int");
    for (value, says) in [
        (r#"{"a":1}"#, "nested objects are not supported"),
        (r#"{"$type":"map","entries":{}}"#, "is not a type of value"),
        (r#"{"$type":"date","days":"x"}"#, "not a date"),
    ] {
        let file = dir.path().join("bad.ndjson");
        fs::write(&file, format!("{{\"on\":1}}\n{{\"on\":2,\"p\":{value}}}\n")).expect("write");
        let error = refused(&acetone(
            &repo,
            &[
                "import",
                "--format",
                "ndjson",
                file.to_str().unwrap(),
                "--label",
                "K",
            ],
        ));
        assert!(
            error.contains(says) && error.contains("column \"p\""),
            "{error}"
        );
    }
}

#[test]
fn a_large_whole_float_is_never_shown_as_an_integer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    declare(&repo, false, "int");
    let query = "RETURN 1e15 AS a, toString(1e20) AS b, toFloat(toString(1e20)) = 1e20 AS c";
    let out = ok(&acetone(&repo, &["query", "--format", "csv", query]));
    assert_eq!(out, "a,b,c\n1000000000000000.0,1e20,true\n");
    // The shell writes JSON by the same rules.
    let out = ok(&acetone_with_stdin(
        &repo,
        &["shell"],
        ":format json\nRETURN 1e15 AS a;\n",
    ));
    assert!(out.contains("{\"a\": 1000000000000000.0}"), "{out}");
}

#[test]
fn the_keys_1_and_1_0_are_shown_apart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    declare_as_0_7_0(&repo, "K", &["on"], &[]);
    ok(&acetone(&repo, &["commit", "-m", "schema"]));
    let file = dir.path().join("k.ndjson");
    fs::write(&file, "{\"on\":1,\"p\":[1.0,[]]}\n{\"on\":1.0}\n").expect("write");
    import_nodes(&repo, "ndjson", &file);
    let diff = ok(&acetone(&repo, &["diff", "HEAD~1", "HEAD"]));
    assert!(diff.contains("\"K\" [1]\n"), "{diff}");
    assert!(diff.contains("\"K\" [1.0]\n"), "{diff}");
    let node = ok(&acetone(&repo, &["get-node", "K", "1"]));
    assert!(node.contains("[1.0, []]"), "{node}");
}
