//! A merge that would leave a relationship of a type that nothing declares
//! (acetone-3r0z.7, ADR-0131).
//!
//! One branch renames a type, which removes the old declaration, and the other
//! writes relationships of the old name. Each of those must surface as
//! `GraphViolation::UndeclaredType`, in both merge directions, and nothing else.

use crate::common::{diverge, init, manifest_at, node};
use acetone_graph::merge::{GraphViolation, ManifestMerge, MergeConflict, merge_manifests};
use acetone_graph::repo::{RenamePolicy, Repository};
use acetone_model::Value;
use acetone_model::graph_keys::EdgeKey;
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

fn edge(rtype: &str, dst: u8) -> EdgeKey {
    EdgeKey::new(node(0), rtype, node(dst), Value::Null).expect("edge")
}

fn declaration(name: &str) -> SchemaEntry {
    SchemaEntry::RelType {
        name: name.into(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("rel type"),
    }
}

/// Commit the relationships `of(rtype, dst)`, and `declare` those types.
fn write(repo: &Repository, declare: &[&str], edges: &[(&str, &BTreeSet<u8>)]) {
    let mut tx = repo.begin_write().expect("begin");
    for name in declare {
        tx.put_schema(&declaration(name)).expect("declare");
    }
    for (rtype, dsts) in edges {
        for dst in *dsts {
            tx.put_edge(&edge(rtype, *dst), &EdgeRecord::default())
                .expect("edge");
        }
    }
    tx.commit("write", &[], None).expect("commit");
}

fn rename_old(repo: &Repository) {
    repo.rename_rel_type("OLD", "NEW", RenamePolicy::Refuse, "rename")
        .expect("rename");
}

/// What merging `main` and `other` reports, the same in both directions.
fn undeclared(repo: &Repository, base: &str) -> Vec<Vec<u8>> {
    let at = |rev: &str| manifest_at(repo, rev);
    let merge = |ours: &str, theirs: &str| {
        let merged = merge_manifests(repo.store(), &at(base), &at(ours), &at(theirs));
        match merged.expect("merge") {
            ManifestMerge::Clean(_) => Vec::new(),
            ManifestMerge::Conflicts { conflicts, .. } => conflicts
                .into_iter()
                .map(|c| match c {
                    MergeConflict::Graph(GraphViolation::UndeclaredType { edge }) => edge,
                    other => panic!("unexpected conflict {other:?}"),
                })
                .collect(),
        }
    };
    let there = merge("main", "other");
    assert_eq!(
        there,
        merge("other", "main"),
        "the direction must not matter"
    );
    there
}

/// A repository with ten nodes and the types `OLD` and `KEPT` declared.
fn seeded(repo: &Repository) {
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::Label {
        name: "N".into(),
        def: LabelDef::new(
            vec!["id".into()],
            [("id".to_owned(), PropertyType::Int)].into(),
            [],
            [],
        )
        .expect("label"),
    })
    .expect("label");
    for id in 0..=9 {
        tx.put_node(&node(id), &NodeRecord::new([], BTreeMap::new()))
            .expect("node");
    }
    for name in ["OLD", "KEPT"] {
        tx.put_schema(&declaration(name)).expect("declare");
    }
    tx.commit("seed", &[], None).expect("commit");
}

/// A relationship that was undeclared before the merge is not the merge's doing:
/// neither one whose own side never declared the type, nor one that the side
/// without the declaration holds too.
#[test]
fn what_was_undeclared_before_is_not_reported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    seeded(&repo);
    let base = repo.head_commit().expect("head").expect("born").to_hex();
    let one = BTreeSet::from([1]);
    let both = BTreeSet::from([1, 2]);
    diverge(
        &repo,
        || {
            rename_old(&repo);
            // The library takes any type.
            write(&repo, &[], &[("OLD", &one), ("NEVER", &one)]);
        },
        || write(&repo, &[], &[("OLD", &both)]),
    );
    assert_eq!(
        undeclared(&repo, &base),
        [edge("OLD", 2).encode_fwd().expect("key")]
    );
}

/// A type with a discriminator that the other branch renames is reported once,
/// as a stale discriminator (ADR-0082).
#[test]
fn a_discriminated_type_keeps_its_own_conflict() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    seeded(&repo);
    let mut tx = repo.begin_write().expect("begin");
    let def = RelTypeDef::new(Some("run".into()), BTreeMap::new(), []).expect("rel type");
    let name = "OLD".to_owned();
    tx.put_schema(&SchemaEntry::RelType { name, def })
        .expect("declare");
    let base = tx.commit("base", &[], None).expect("commit").to_hex();
    let stranded = EdgeKey::new(node(0), "OLD", node(1), Value::Int(1)).expect("edge");
    diverge(
        &repo,
        || rename_old(&repo),
        || {
            let mut tx = repo.begin_write().expect("begin");
            tx.put_edge(&stranded, &EdgeRecord::default())
                .expect("edge");
            tx.commit("add", &[], None).expect("commit");
        },
    );
    let at = |rev: &str| manifest_at(&repo, rev);
    let merged = merge_manifests(repo.store(), &at(&base), &at("main"), &at("other"));
    let ManifestMerge::Conflicts { conflicts, .. } = merged.expect("merge") else {
        panic!("the merge must conflict");
    };
    assert_eq!(
        conflicts,
        [MergeConflict::Graph(GraphViolation::StaleDiscriminator {
            edge: stranded.encode_fwd().expect("key"),
            declared: None,
            minted: Some("run".into()),
        })]
    );
}

proptest! {
    #![proptest_config(acetone_testkit::cases(24))]

    /// Exactly the relationships that the other branch added under the old name
    /// are reported, in key order, each once. Those of the base were moved, and
    /// those of other types are left alone.
    #[test]
    fn exactly_the_stranded_relationships_are_reported(
        before in proptest::collection::btree_set(1u8..=9, 0..5),
        added in proptest::collection::btree_set(1u8..=9, 0..5),
        kept in proptest::collection::btree_set(1u8..=9, 0..5),
        declared_again in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = init(dir.path());
        seeded(&repo);
        write(&repo, &["BASE"], &[("OLD", &before)]);
        let base = repo.head_commit().expect("head").expect("born").to_hex();
        diverge(
            &repo,
            || {
                rename_old(&repo);
                if declared_again {
                    write(&repo, &["OLD"], &[]);
                }
            },
            || write(&repo, &["OTHER"], &[("OLD", &added), ("KEPT", &kept), ("OTHER", &kept)]),
        );
        let mut expected: Vec<Vec<u8>> = added
            .difference(&before)
            .filter(|_| !declared_again)
            .map(|dst| edge("OLD", *dst).encode_fwd().expect("key"))
            .collect();
        expected.sort();
        prop_assert_eq!(undeclared(&repo, &base), expected);
    }
}
