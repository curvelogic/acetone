//! A relationship type cannot be declared with a required property, and one
//! that an earlier version stored is still read (ADR-0120).

#[path = "common/stored_schema.rs"]
mod stored_schema;

use std::collections::BTreeMap;

use acetone_graph::GraphError;
use acetone_graph::repo::{InitOptions, RenamePolicy, Repository};
use acetone_model::schema::{RelTypeDef, SchemaEntry};
use stored_schema::store_schema_as_0_7_0;

fn rel_type(name: &str, required: &[&str]) -> SchemaEntry {
    let required = required.iter().map(|p| (*p).to_owned());
    SchemaEntry::RelType {
        name: name.to_owned(),
        def: RelTypeDef::new(None, BTreeMap::new(), required).expect("rel type"),
    }
}

fn entries(repo: &Repository) -> Vec<SchemaEntry> {
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    snapshot.schema_entries().expect("schema")
}

#[test]
fn a_required_property_is_refused_and_named() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(dir.path(), InitOptions::default()).expect("init");
    let mut tx = repo.begin_write().expect("begin");
    let refused = tx.put_schema(&rel_type("R", &["since", "by"]));
    match refused.expect_err("refused") {
        GraphError::RequiredOnRelType { name, properties } => {
            assert_eq!(name, "R");
            assert_eq!(properties, ["by", "since"]);
        }
        other => panic!("another error: {other}"),
    }
    // Nothing was staged, and the transaction takes the type without it.
    assert!(!tx.is_dirty());
    tx.put_schema(&rel_type("R", &[])).expect("allowed");
    tx.save().expect("save");
    assert_eq!(entries(&repo), [rel_type("R", &[])]);
}

#[test]
fn a_stored_one_is_read_renamed_and_can_be_taken_away() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(dir.path(), InitOptions::default()).expect("init");
    store_schema_as_0_7_0(&repo, &[rel_type("R", &["since"])]);
    assert_eq!(entries(&repo), [rel_type("R", &["since"])]);
    let tx = repo.begin_write().expect("begin");
    tx.commit("as 0.7.0 stored it", &[], None).expect("commit");

    repo.rename_rel_type("R", "S", RenamePolicy::Refuse, "rename")
        .expect("rename");
    assert_eq!(entries(&repo), [rel_type("S", &["since"])]);

    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&rel_type("S", &[])).expect("allowed");
    tx.save().expect("save");
    assert_eq!(entries(&repo), [rel_type("S", &[])]);
}
