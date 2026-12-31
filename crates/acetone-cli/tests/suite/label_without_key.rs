//! Labels declared with no key (ADR-0133), through the shipped binary: the
//! commands, the shell, a schema document, and export and import.

use std::fs;

use serde_json::{Value as Json, json};

use crate::common::{acetone, acetone_with_stdin, init, ok, refused, shell, stdout};

fn empty() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    (dir, repo)
}

#[test]
fn it_is_declared_and_given_to_a_node() {
    let (_dir, repo) = empty();
    let run = |args: &[&str]| ok(&acetone(&repo, args));
    run(&[
        "declare-label",
        "Host",
        "--key",
        "name",
        "--type",
        "name:string",
    ]);
    let said = run(&[
        "declare-label",
        "Audited",
        "--no-key",
        "--type",
        "by:string",
    ]);
    assert_eq!(
        said.trim(),
        r#"declared label "Audited" with no key types ("by": string)"#
    );
    assert!(run(&["schema"]).contains(r#""Audited"  no key  types ("by": string)"#));

    run(&["query", "CREATE (:Host:Audited {name: 'db1', by: 'ann'})"]);
    let found = run(&[
        "query",
        "MATCH (n:Audited) RETURN labels(n) AS l, n.name AS name",
    ]);
    assert!(found.contains("[Host, Audited]"), "{found}");

    let no_key = r#"label "Audited" is declared with no key, so it cannot identify a node"#;
    for args in [
        &["put-node", "Audited", "1"][..],
        &["get-node", "Audited", "1"],
        &["rekey", "Audited", "1", "2", "-m", "rekey"],
    ] {
        let error = refused(&acetone(&repo, args));
        assert!(error.contains(no_key), "{args:?}: {error}");
    }
    let error = refused(&acetone(
        &repo,
        &["export", "--format", "csv", "--label", "Audited"],
    ));
    assert!(error.contains("so it has no table"), "{error}");
}

/// Leaving the key out is as likely a slip as a choice, so it must be said.
#[test]
fn it_must_be_asked_for() {
    let (_dir, repo) = empty();
    for args in [
        &["declare-label", "Audited"][..],
        &[
            "declare-label",
            "Audited",
            "--no-key",
            "--key",
            "id",
            "--type",
            "id:int",
        ],
    ] {
        let error = refused(&acetone(&repo, args));
        assert!(error.contains("--key"), "{error}");
        assert!(error.contains("--no-key"), "{error}");
        assert!(error.contains("<--key <KEY>|--no-key>"), "{error}");
    }
    let apply = |entry: &str| {
        let doc = format!(r#"{{"labels": [{entry}]}}"#);
        acetone_with_stdin(&repo, &["schema", "apply", "-"], &doc)
    };
    let error = refused(&apply(r#"{"name": "Audited"}"#));
    assert!(
        error.contains(r#"label "Audited" needs a "key" field; for a label with no key, give []"#),
        "{error}"
    );
    for line in [
        ":declare-label Audited",
        ":declare-label Audited --no-key --key id --type id:int",
        ":declare-label Audited --no-key id",
    ] {
        let out = shell(&repo, &format!("{line}\n:schema\n:quit\n"));
        let all = stdout(&out) + &crate::common::stderr(&out);
        assert!(
            all.contains("(--key <prop>... | --no-key)"),
            "{line}: {all}"
        );
        assert!(!all.contains(r#""Audited""#), "{line}: {all}");
    }
    let out = shell(&repo, ":declare-label Audited --no-key\n:schema\n:quit\n");
    assert!(stdout(&out).contains(r#""Audited"  no key"#));
}

#[test]
fn a_schema_document_carries_it() {
    let (_dir, repo) = empty();
    let schema = || ok(&acetone(&repo, &["schema", "--json"]));
    ok(&acetone(
        &repo,
        &["declare-label", "Tag", "--key", "id", "--type", "id:int"],
    ));
    let doc = r#"{"labels": [{"name": "Tag", "key": []}]}"#;
    let apply = |doc: &str| ok(&acetone_with_stdin(&repo, &["schema", "apply", "-"], doc));
    assert!(apply(doc).contains(r#"label "Tag": change (drops key ("id"), types ("id"))"#));
    let first = schema();
    let entry: Json = serde_json::from_str(&first).expect("json");
    assert_eq!(entry["labels"][0]["key"], json!([]));
    assert!(apply(&first).contains("nothing to apply"));
}

/// An export holds the declaration and each node's labels, and imports again.
#[test]
fn it_goes_through_export_and_import() {
    let (dir, repo) = empty();
    for args in [
        &["declare-label", "Host", "--key", "id", "--type", "id:int"][..],
        &["declare-label", "Audited", "--no-key", "--require", "by"],
        &[
            "query",
            "CREATE (:Host:Audited {id: 1, by: 'x'}), (:Host {id: 2})",
        ],
        &["commit", "-m", "graph"],
    ] {
        ok(&acetone(&repo, args));
    }
    for format in ["json", "ndjson", "csv"] {
        let out = dir.path().join(format);
        let path = out.to_str().expect("path");
        ok(&acetone(
            &repo,
            &["export", "--format", format, "--out", path],
        ));
        let tables = fs::read_dir(&out).expect("dir").count();
        assert_eq!(tables, 2, "one table, and what describes it");
        let (_to, target) = empty();
        ok(&acetone(&target, &["import", path]));
        let all = |repo: &std::path::Path| {
            let query = "MATCH (n) RETURN n.id AS id, labels(n) AS l, n.by AS b ORDER BY id";
            ok(&acetone(repo, &["schema"])) + &ok(&acetone(repo, &["query", query]))
        };
        assert_eq!(all(&target), all(&repo), "{format}");
    }
}
