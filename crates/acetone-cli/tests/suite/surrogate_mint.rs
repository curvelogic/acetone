//! Surrogate labels end-to-end through the shipped binary
//! (`acetone-yx1o.4`): declare via `schema apply`, create through Cypher
//! with the ULID minted, survive fsck.

use crate::common::{acetone, init, ok};

#[test]
fn surrogate_declare_create_and_fsck_through_the_binary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    let doc_path = dir.path().join("schema.json");
    std::fs::write(
        &doc_path,
        r#"{"labels": [{"name": "Note", "surrogate": true, "types": {"text": "string"}}]}"#,
    )
    .expect("write doc");
    ok(&acetone(
        &repo,
        &["schema", "apply", doc_path.to_str().unwrap()],
    ));

    // The shape the PR #246 review showed failing, now working:
    let out = ok(&acetone(
        &repo,
        &["query", "CREATE (n:Note {text: 'hi'}) RETURN n._id"],
    ));
    let id = out
        .split_whitespace()
        .map(|tok| tok.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
        .find(|tok| tok.len() == 26 && tok.chars().all(|c| c.is_ascii_alphanumeric()))
        .expect("a ULID token in the output")
        .to_string();
    assert_eq!(id.len(), 26, "ULID expected in: {out}");

    let read = ok(&acetone(
        &repo,
        &[
            "query",
            &format!("MATCH (n:Note {{_id: '{id}'}}) RETURN n.text"),
            "--format",
            "csv",
        ],
    ));
    assert_eq!(read, "n.text\nhi\n");

    let fsck = ok(&acetone(&repo, &["fsck"]));
    assert!(fsck.contains("clean"), "{fsck}");
}
