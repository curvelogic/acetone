//! A relationship type with a required property is refused wherever a schema
//! comes in, and one that an earlier version stored is shown for what it is
//! (ADR-0121).

#[path = "../../../acetone-graph/tests/suite/common/stored_schema.rs"]
mod stored_schema;

use std::collections::BTreeMap;
use std::path::Path;

use acetone_graph::repo::Repository;
use acetone_model::schema::{PropertyType, RelTypeDef, SchemaEntry};
use stored_schema::store_schema_as_0_7_0;

use crate::common::{acetone, acetone_with_stdin, init, ok, refused, stderr};

const REQUIRED: &str = r#"{"labels": [{"name": "Host", "key": ["name"], "types": {"name": "string"}}],
    "relationship_types": [{"name": "SEEN", "required": ["at"]}]}"#;
const REFUSAL: &str = r#"cannot declare relationship type "SEEN" with required properties ["at"]"#;

/// A repository whose `SEEN` requires `at`, as 0.7.0 stored it.
fn stored(repo: &Path) {
    init(repo);
    let def = RelTypeDef::new(
        Some("at".into()),
        BTreeMap::from([("at".to_owned(), PropertyType::Int)]),
        ["at".to_owned()],
    );
    let entry = SchemaEntry::RelType {
        name: "SEEN".into(),
        def: def.expect("rel type"),
    };
    store_schema_as_0_7_0(&Repository::open(repo).expect("open"), &[entry]);
}

#[test]
fn schema_apply_refuses_it_and_applies_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    for args in [
        &["schema", "apply", "-"][..],
        &["schema", "apply", "-", "--dry-run"],
    ] {
        let error = refused(&acetone_with_stdin(&repo, args, REQUIRED));
        assert!(error.contains(REFUSAL), "{error}");
        assert!(error.contains(r#"leave out "required""#), "{error}");
    }
    let schema = ok(&acetone(&repo, &["schema"]));
    assert_eq!(schema, "(no schema declared)\n");
}

#[test]
fn a_stored_one_is_marked_and_its_own_document_changes_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    stored(&repo);
    let schema = ok(&acetone(&repo, &["schema"]));
    assert!(
        schema.contains(r#"required ("at") (not enforced)"#),
        "{schema}"
    );

    let out = acetone(&repo, &["schema", "--json"]);
    let document = ok(&out);
    let note = stderr(&out);
    assert!(
        note.contains(r#"relationship type "SEEN" are not enforced"#),
        "{note}"
    );
    let apply = |document: &str| acetone_with_stdin(&repo, &["schema", "apply", "-"], document);
    let same = ok(&apply(&document));
    assert!(same.contains("(nothing to apply)"), "{same}");

    // Another change to it must leave the requirement out, and may then land.
    let retyped = document.replace(r#""int""#, r#""string""#);
    assert_ne!(retyped, document);
    let error = refused(&apply(&retyped));
    assert!(error.contains(REFUSAL), "{error}");
    let without = document.replace(r#""required""#, r#""gone""#);
    let mut without: serde_json::Value = serde_json::from_str(&without).expect("JSON");
    let entry = without["relationship_types"][0].as_object_mut();
    entry.expect("entry").remove("gone");
    let plan = ok(&apply(&without.to_string()));
    assert!(plan.contains(r#"change (drops required ("at"))"#), "{plan}");

    // Now nothing is marked, and no note is written.
    let schema = ok(&acetone(&repo, &["schema"]));
    assert!(!schema.contains("required"), "{schema}");
    assert_eq!(stderr(&acetone(&repo, &["schema", "--json"])), "");
}

/// An export carries the stored definition. A repository that has it takes the
/// export; an empty one refuses it, and has nothing of it.
#[test]
fn an_import_of_an_export_refuses_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    stored(&repo);
    ok(&acetone(&repo, &["commit", "-m", "as 0.7.0 stored it"]));
    let out = dir.path().join("out");
    let out = out.to_str().expect("path");
    ok(&acetone(&repo, &["export", "-f", "json", "-o", out]));
    ok(&acetone(&repo, &["import", out]));

    let empty = dir.path().join("empty");
    init(&empty);
    let error = refused(&acetone(&empty, &["import", out]));
    assert!(error.contains(REFUSAL), "{error}");
    let schema = ok(&acetone(&empty, &["schema"]));
    assert_eq!(schema, "(no schema declared)\n");
}
