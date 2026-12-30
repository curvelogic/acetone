//! Import into a `KEY SURROGATE` label through the shipped binary (ADR-0124).

use std::fs;

use crate::common::{acetone, acetone_with_stdin, init, ok};

#[test]
fn import_mints_a_missing_id_and_keeps_a_given_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    let schema = r#"{"labels": [{"name": "Note", "surrogate": true}]}"#;
    ok(&acetone_with_stdin(
        &repo,
        &["schema", "apply", "-"],
        schema,
    ));
    ok(&acetone(&repo, &["commit", "-m", "schema"]));

    let import = |format: &str, source: &str| {
        let file = dir.path().join("source");
        fs::write(&file, source).expect("write");
        let file = file.to_str().expect("path");
        let args = ["import", "-f", format, file, "--label", "Note"];
        ok(&acetone(&repo, &args))
    };
    // No such column; an empty cell beside a full one; null.
    let minted = "\n2 row(s) had no _id, so each made a new node; importing them again makes \
                  new nodes again\n";
    let said = import("csv", "text\na\nb\n");
    assert!(said.contains("imported 2 node(s)"), "{said}");
    assert!(said.contains(minted), "{said}");
    let said = import("csv", "_id,text\nn1,c\n,d\n");
    assert!(said.contains("imported 2 node(s)"), "{said}");
    assert!(said.contains("\n1 row(s) had no _id"), "{said}");
    let said = import("json", r#"[{"_id": null, "text": "e"}, {"text": "f"}]"#);
    assert!(said.contains(minted), "{said}");
    // The same `_id` is the same node, and nothing is said of minting.
    let said = import("csv", "_id,text\nn1,C\n");
    assert!(!said.contains("_id"), "{said}");

    let query = "MATCH (n:Note) RETURN n.text, n._id ORDER BY n.text";
    let rows = ok(&acetone(&repo, &["query", "-f", "csv", query]));
    let rows: Vec<_> = rows
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(','))
        .collect();
    let texts: Vec<_> = rows.iter().map(|(text, _)| *text).collect();
    assert_eq!(texts, ["C", "a", "b", "d", "e", "f"]);
    assert_eq!(rows[0].1, "n1");
    assert!(rows[1..].iter().all(|(_, id)| id.len() == 26), "{rows:?}");

    // What was minted is in an export, which so reads back as no change.
    let export = dir.path().join("notes.csv");
    let export = export.to_str().expect("path");
    let args = ["export", "-f", "csv", "--label", "Note", "-o", export];
    ok(&acetone(&repo, &args));
    let args = ["import", "-f", "csv", export, "--label", "Note"];
    let said = ok(&acetone(&repo, &args));
    assert!(said.contains("no graph changes"), "{said}");
    assert!(ok(&acetone(&repo, &["fsck"])).contains("clean"));
}
