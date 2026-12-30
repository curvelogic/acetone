//! One coercion table for CSV, JSON and the plumbing commands (ADR-0101):
//! what each declared type takes, at its limits, and the errors that name
//! the row, the column and the value.

use std::path::{Path, PathBuf};

use crate::common::{acetone, init, stderr, stdout};

fn ok(repo: &Path, args: &[&str]) -> String {
    let out = acetone(repo, args);
    assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    stdout(&out)
}

fn refused(repo: &Path, args: &[&str]) -> String {
    let out = acetone(repo, args);
    assert!(!out.status.success(), "{args:?} passed: {}", stdout(&out));
    stderr(&out)
}

/// A repository with a label of every scalar type, keyed `id`, and `Plain`,
/// which declares no types.
fn repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = dir.path().join("repo");
    init(&repo);
    ok(
        &repo,
        &[
            "declare-label",
            "T",
            "--key",
            "id",
            "--type",
            "id:int",
            "--type",
            "f:float",
            "--type",
            "b:bool",
            "--type",
            "s:string",
        ],
    );
    ok(&repo, &["declare-label", "Plain", "--key", "id"]);
    ok(&repo, &["commit", "-m", "schema"]);
    (dir, repo)
}

fn import(repo: &Path, format: &str, label: &str, text: &str) -> Result<String, String> {
    let source = repo.with_file_name("source");
    std::fs::write(&source, text).expect("write");
    let source = source.to_str().expect("path");
    let out = acetone(repo, &["import", "-f", format, source, "--label", label]);
    if out.status.success() {
        Ok(stdout(&out))
    } else {
        Err(stderr(&out))
    }
}

#[test]
fn json_integers_past_64_bits_are_refused_not_merged() {
    let (_dir, repo) = repo();
    let json = r#"[{"id":1},{"id":9223372036854775808},{"id":9223372036854775809}]"#;
    let message = import(&repo, "json", "Plain", json).expect_err("too large");
    assert!(
        message.contains("row 2: column \"id\": 9223372036854775808 does not fit a 64-bit integer"),
        "{message}"
    );
    let ndjson = "{\"id\":1}\n\n{\"id\":2,\"xs\":[1,-9223372036854775809]}\n";
    let message = import(&repo, "ndjson", "Plain", ndjson).expect_err("too small");
    assert!(
        message.contains("row 2 (line 3): column \"xs\": -9223372036854775809 does not fit"),
        "{message}"
    );
    assert!(ok(&repo, &["status"]).contains("nodes: 0"));

    // Both limits fit, and a number written as a float is one at any size.
    let limits = r#"[{"id":9223372036854775807,"x":1e19},{"id":-9223372036854775808,"x":-0}]"#;
    import(&repo, "json", "Plain", limits).expect("limits");
    let rows = ok(
        &repo,
        &[
            "query",
            "-f",
            "csv",
            "MATCH (n:Plain) WHERE n.id > 0 OR n.x = 0 RETURN n.id ORDER BY n.id",
        ],
    );
    assert!(
        rows.contains("-9223372036854775808\n9223372036854775807"),
        "{rows}"
    );
    let message = import(&repo, "json", "Plain", r#"[{"id":1,"x":1e999}]"#).expect_err("infinite");
    assert!(
        message.contains("row 1: column \"x\": 1e999 does not fit a 64-bit float"),
        "{message}"
    );
}

#[test]
fn an_import_error_names_the_row_the_column_and_the_value() {
    let (_dir, repo) = repo();
    for (rows, expected) in [
        // The first row spans two lines.
        (
            "id,s\n1,\"a\nb\"\nx,c\n",
            "row 2 (line 4): column \"id\": \"x\" is not a valid int",
        ),
        // Line ends of two characters, and blank lines, before the row.
        ("id\r\n1\r\nx\r\n", "row 2 (line 3): column \"id\": \"x\""),
        ("id\n1\n\n\nx\n", "row 2 (line 5): column \"id\": \"x\""),
        (
            "\r\nid\r\n\r\nx\r\n",
            "row 1 (line 4): column \"id\": \"x\"",
        ),
        (
            "id,s\r\n1,\"a\r\n\r\nb\"\r\n\r\nx,c",
            "row 2 (line 6): column \"id\": \"x\"",
        ),
        (
            "id\n9223372036854775808\n",
            "row 1 (line 2): column \"id\": 9223372036854775808 does not fit a 64-bit integer",
        ),
        (
            "id,f\n1,1e999\n",
            "row 1 (line 2): column \"f\": 1e999 does not fit a 64-bit float",
        ),
        (
            "id,f\n1,9007199254740993\n",
            "row 1 (line 2): column \"f\": 9007199254740993 cannot be held exactly as a float",
        ),
        (
            "id,b\n1,yes\n",
            "row 1 (line 2): column \"b\": \"yes\" is not a valid bool",
        ),
        (
            "s\nx\n",
            "row 1 (line 2): record for \"T\" is missing key property \"id\"",
        ),
    ] {
        let message = import(&repo, "csv", "T", rows).expect_err(rows);
        assert!(message.contains(expected), "{rows:?}: {message}");
    }
    let message = import(&repo, "json", "T", r#"[{"id":1,"s":3}]"#).expect_err("kind");
    assert!(
        message.contains("row 1: column \"s\": cannot coerce int to string"),
        "{message}"
    );
    let message = import(&repo, "json", "T", r#"[{"id":null}]"#).expect_err("null key");
    assert!(
        message.contains("row 1: column \"id\": null is not permitted in a node key"),
        "{message}"
    );
    assert!(ok(&repo, &["status"]).contains("nodes: 0"));
}

#[test]
fn an_edge_error_names_the_source_file_s_own_column() {
    let (dir, repo) = repo();
    import(&repo, "csv", "T", "id\n1\n2\n").expect("nodes");
    let source = dir.path().join("edges.csv");
    let run = |text: &str| {
        std::fs::write(&source, text).expect("write");
        refused(
            &repo,
            &[
                "import",
                "-f",
                "csv",
                source.to_str().expect("path"),
                "--edge",
                "R",
                "--from",
                "T=a",
                "--to",
                "T=b",
            ],
        )
    };
    let message = run("a,b\n1,2\n1,two\n");
    assert!(
        message.contains("row 2 (line 3): column \"b\": \"two\" is not a valid int"),
        "{message}"
    );
    let message = run("a,b\n1.5,2\n");
    assert!(
        message.contains("row 1 (line 2): column \"a\": \"1.5\" is not a valid int"),
        "{message}"
    );
    let message = run("a\n1\n");
    assert!(
        message.contains("row 1 (line 2): edge row is missing endpoint key field \"b\""),
        "{message}"
    );
}

#[test]
fn csv_json_and_put_node_give_the_same_values() {
    let export = |repo: &Path| ok(repo, &["export", "-f", "json", "--label", "T"]);

    let (_a, csv) = repo();
    let rows = "id,f,b,s\n-9223372036854775808,-0,true,8\n7,1e23,false,007\n";
    import(&csv, "csv", "T", rows).expect("csv");
    let (_b, json) = repo();
    let rows = r#"[
        {"id":-9223372036854775808,"f":-0,"b":true,"s":"8"},
        {"id":7,"f":1e23,"b":false,"s":"007"}]"#;
    import(&json, "json", "T", rows).expect("json");
    let (_c, put) = repo();
    for (id, f, b, s) in [
        ("-9223372036854775808", "f=-0", "b=true", "s=8"),
        ("7", "f=1e23", "b=false", "s=007"),
    ] {
        ok(
            &put,
            &[
                "put-node", "T", "--prop", f, "--prop", b, "--prop", s, "--", id,
            ],
        );
    }
    assert_eq!(export(&csv), export(&json));
    assert_eq!(export(&csv), export(&put));

    // What a float column exports as CSV, it takes back.
    let text = ok(&csv, &["export", "-f", "csv", "--label", "T"]);
    let table: String = text.lines().take(3).map(|l| format!("{l}\n")).collect();
    let (_d, again) = repo();
    import(&again, "csv", "T", &table).expect("re-import");
    assert_eq!(export(&csv), export(&again));
}

#[test]
fn put_node_refuses_what_import_refuses() {
    let (_dir, repo) = repo();
    let over = "9223372036854775808";
    for args in [
        ["T", "1", "--prop", "f=1e999"],
        ["T", "1", "--prop", "f=9007199254740993"],
        ["T", "1", "--prop", "b=yes"],
        ["Plain", "1", "--prop", "n=9223372036854775808"],
        ["T", over, "--prop", "s=x"],
        ["Plain", over, "--prop", "s=x"],
    ] {
        let args: Vec<&str> = ["put-node"].into_iter().chain(args).collect();
        refused(&repo, &args);
    }
    let message = refused(
        &repo,
        &["put-node", "Plain", "1", "--prop", "n=9223372036854775808"],
    );
    assert!(
        message.contains("9223372036854775808 does not fit a 64-bit integer")
            && message.contains("declare the property a string"),
        "{message}"
    );
    assert!(ok(&repo, &["status"]).contains("nodes: 0"));
    ok(
        &repo,
        &["put-node", "T", "1", "--prop", "s=9223372036854775808"],
    );
}

#[test]
fn a_float_key_finds_a_node_stored_under_an_integer() {
    let (_dir, repo) = repo();
    // Integers written before the key was declared a float.
    ok(&repo, &["declare-label", "F", "--key", "k"]);
    ok(&repo, &["query", "CREATE (:F {k: 8}), (:F {k: 9})"]);
    let large = "9007199254740993";
    let absent = "9007199254740995";
    ok(&repo, &["query", &format!("CREATE (:F {{k: {large}}})")]);
    ok(
        &repo,
        &["declare-label", "F", "--key", "k", "--type", "k:float"],
    );
    ok(&repo, &["get-node", "F", "8"]);
    ok(&repo, &["get-node", "F", "8.0"]);
    // The same node, not a second one beside it.
    ok(&repo, &["put-node", "F", "8", "--prop", "x=1"]);
    // An integer that no float holds is found, but not added.
    assert!(ok(&repo, &["get-node", "F", large]).contains(large));
    ok(&repo, &["put-node", "F", large, "--prop", "x=1"]);
    assert!(ok(&repo, &["status"]).contains("nodes: 3"));
    ok(&repo, &["declare-rel-type", "R"]);
    ok(&repo, &["put-edge", "F", large, "R", "F", "8"]);
    let message = refused(&repo, &["put-node", "F", absent]);
    assert!(message.contains("cannot be held exactly"), "{message}");
    ok(&repo, &["commit", "-m", "floats"]);
    // The repair that `fsck` advises.
    assert!(ok(&repo, &["fsck"]).contains("rekey it to the float"));
    assert!(ok(&repo, &["rekey", "F", "9", "9", "-m", "float"]).contains("[9] -> \"F\" [9.0]"));
    let error = refused(&repo, &["rekey", "F", "9", "9", "-m", "again"]);
    assert!(error.contains("the same"), "{error}");
    ok(&repo, &["rekey", "F", large, "3.5", "-m", "rekey"]);
    ok(&repo, &["get-node", "F", "3.5"]);
    ok(&repo, &["query", "MATCH (n:F {k: 8}) DETACH DELETE n"]);
    ok(&repo, &["commit", "-m", "delete"]);
    // History finds what the workspace no longer has.
    assert!(ok(&repo, &["blame", "F", "8"]).contains("delete"));
    assert!(ok(&repo, &["blame", "F", large]).contains("rekey"));
    // But not for a new node under the float: it has no history yet.
    ok(&repo, &["put-node", "F", "8"]);
    assert!(ok(&repo, &["blame", "F", "8"]).contains("no committed history"));
    ok(&repo, &["put-node", "F", "2.5"]);
    ok(&repo, &["get-node", "F", "2.5"]);
}

#[test]
fn put_edge_names_the_relationship_it_wrote() {
    let (_dir, repo) = repo();
    let doc = repo.with_file_name("schema.json");
    let by = |types: &str| {
        let text = format!(
            r#"{{"relationship_types": [{{"name": "BY", "discriminator": "by"{types}}}]}}"#
        );
        std::fs::write(&doc, text).expect("write");
        ok(&repo, &["schema", "apply", doc.to_str().expect("path")]);
    };
    let put = |by: &str| {
        let ends = ["put-edge", "Plain", "a", "BY", "Plain", "a"];
        ok(&repo, &[&ends[..], &["--disc", by]].concat())
    };
    ok(&repo, &["put-node", "Plain", "a"]);
    by("");
    assert!(put("7").contains("[7]"));
    // Declared over the integer there, which stays; a new one is a float.
    by(r#", "types": {"by": "float"}"#);
    for given in ["7", "7.0"] {
        assert!(put(given).contains("[7]"), "{given}");
    }
    assert!(put("8").contains("[8.0]"));
}
