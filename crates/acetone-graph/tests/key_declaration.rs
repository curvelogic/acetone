//! A node's record and its label's key agree (ADR-0094, acetone-dxhx.5): a key
//! declared over stored nodes is judged against them and rebuilds the indexes
//! it changes, and a write that would disagree is refused.

use std::collections::BTreeMap;

use acetone_graph::GraphError;
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;
use acetone_model::schema::{IndexDef, LabelDef, SchemaEntry};
use proptest::prelude::*;

fn node(key: i64) -> NodeKey {
    NodeKey::new("L", vec![Value::Int(key)]).expect("key")
}

fn record(secondary: &[&str], props: &[(&str, Value)]) -> NodeRecord {
    NodeRecord::new(
        secondary.iter().map(|l| (*l).to_owned()),
        props
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect::<BTreeMap<_, _>>(),
    )
}

fn label(key: &[&str]) -> SchemaEntry {
    SchemaEntry::Label {
        name: "L".into(),
        def: LabelDef::new(
            key.iter().map(|k| (*k).to_owned()).collect::<Vec<_>>(),
            BTreeMap::new(),
            [],
            [],
        )
        .expect("label"),
    }
}

fn index(name: &str, label: &str, properties: &[&str]) -> SchemaEntry {
    SchemaEntry::Index {
        name: name.into(),
        def: IndexDef::new(
            label,
            properties
                .iter()
                .map(|p| (*p).to_owned())
                .collect::<Vec<_>>(),
        )
        .expect("index"),
    }
}

fn new_repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
    (dir, repo)
}

fn save(repo: &Repository, schema: &[SchemaEntry], nodes: &[(NodeKey, NodeRecord)]) {
    try_save(repo, schema, nodes).expect("save");
}

fn try_save(
    repo: &Repository,
    schema: &[SchemaEntry],
    nodes: &[(NodeKey, NodeRecord)],
) -> Result<(), GraphError> {
    let mut tx = repo.begin_write().expect("begin");
    for entry in schema {
        tx.put_schema(entry).expect("schema");
    }
    for (key, record) in nodes {
        tx.put_node(key, record).expect("put");
    }
    tx.save().map(|_| ())
}

fn manifest(repo: &Repository) -> acetone_model::manifest::Manifest {
    repo.workspace_snapshot().expect("snap").manifest().clone()
}

/// The workspace's derived maps are what a rebuild gives (Invariant 5).
fn assert_indexes_match_a_rebuild(repo: &Repository) {
    let saved = manifest(repo).indexes;
    repo.reindex().expect("reindex");
    assert_eq!(saved, manifest(repo).indexes);
}

#[test]
fn a_declaration_the_records_contradict_is_refused_and_lists_them() {
    let (_dir, repo) = new_repo();
    let nodes: Vec<_> = (0..25)
        .map(|k| (node(k), record(&[], &[("p", Value::Int(k + 1))])))
        .chain([
            (node(100), record(&[], &[])),
            (node(101), record(&[], &[("p", Value::Int(101))])),
            (node(102), record(&[], &[("p", Value::Null)])),
        ])
        .collect();
    save(&repo, &[], &nodes);
    let before = manifest(&repo);

    let refused = try_save(&repo, &[label(&["p"])], &[]).expect_err("must refuse");
    let message = refused.to_string();
    match refused {
        GraphError::KeyDeclarationContradicted {
            label,
            nodes,
            total,
        } => {
            assert_eq!(label, "L");
            assert_eq!(total, 26, "a repeated value is no contradiction, a null is");
            assert_eq!(nodes.len(), 20);
            assert_eq!(nodes[0], r#""L" [0] holds "p" = 1 beside it"#);
        }
        other => panic!("wrong refusal: {other:?}"),
    }
    assert!(message.contains("… and 6 more"), "{message}");
    assert_eq!(manifest(&repo), before, "a refused save changes nothing");

    // The way on that the message names.
    save(&repo, &[label(&["id"])], &[]);

    // A null alone is enough: reads would take it over the key's value.
    let (_dir, repo) = new_repo();
    save(&repo, &[], &[(node(1), record(&[], &[("p", Value::Null)]))]);
    match try_save(&repo, &[label(&["p"])], &[]) {
        Err(GraphError::KeyDeclarationContradicted { nodes, .. }) => {
            assert_eq!(nodes, [r#""L" [1] holds "p" = null beside it"#]);
        }
        other => panic!("a null for a key property must refuse: {other:?}"),
    }

    // A key of another length is a contradiction too.
    let (_dir, repo) = new_repo();
    save(&repo, &[], &[(node(1), record(&[], &[]))]);
    match try_save(&repo, &[label(&["a", "b"])], &[]) {
        Err(GraphError::KeyDeclarationContradicted { nodes, .. }) => {
            assert_eq!(
                nodes,
                [r#""L" [1] has 1 key value, but the key is ("a", "b")"#]
            );
        }
        other => panic!("a composite key over single ones must refuse: {other:?}"),
    }
}

/// The repair may come in the same save as the declaration.
#[test]
fn a_declaration_may_bring_its_own_repair() {
    let (_dir, repo) = new_repo();
    save(
        &repo,
        &[index("ix", "L", &["p"])],
        &[
            (node(1), record(&[], &[("p", Value::Int(5))])),
            (node(2), record(&[], &[])),
            (node(3), record(&[], &[("p", Value::Int(7))])),
        ],
    );
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&label(&["p"])).expect("schema");
    tx.put_node(&node(1), &record(&[], &[])).expect("put");
    tx.delete_node(&node(3)).expect("delete");
    tx.save().expect("save");
    assert_indexes_match_a_rebuild(&repo);
}

/// The nodes draw the property from their key from now on, so every index on
/// it is rebuilt, one on a secondary label included.
#[test]
fn a_first_declaration_rebuilds_the_indexes_it_changes() {
    let (_dir, repo) = new_repo();
    save(
        &repo,
        &[
            index("own", "L", &["p"]),
            index("composite", "L", &["q", "p"]),
            index("secondary", "M", &["p"]),
            index("other", "L", &["q"]),
        ],
        &[(node(1), record(&["M"], &[("q", Value::Int(9))]))],
    );
    let before = manifest(&repo).indexes;
    save(&repo, &[label(&["p"])], &[]);
    let after = manifest(&repo).indexes;
    for name in ["own", "composite", "secondary"] {
        assert_ne!(before[name], after[name], "{name} gains the node");
    }
    assert_eq!(before["other"], after["other"]);
    assert_indexes_match_a_rebuild(&repo);
}

#[test]
fn a_write_that_contradicts_a_declared_key_is_refused() {
    let (_dir, repo) = new_repo();
    save(&repo, &[label(&["p"])], &[]);
    let bad = [(node(1), record(&[], &[("p", Value::Int(5))]))];
    match try_save(&repo, &[], &bad) {
        Err(GraphError::NodeContradictsKey(why)) => assert!(why.contains(r#""p" = 5"#), "{why}"),
        other => panic!("a contradicting record must refuse: {other:?}"),
    }
    let pair = NodeKey::new("L", vec![Value::Int(1), Value::Int(2)]).expect("key");
    match try_save(&repo, &[], &[(pair, record(&[], &[]))]) {
        Err(GraphError::NodeContradictsKey(why)) => assert!(why.contains("2 key values"), "{why}"),
        other => panic!("a key of the wrong length must refuse: {other:?}"),
    }
    match try_save(&repo, &[], &[(node(1), record(&[], &[("p", Value::Null)]))]) {
        Err(GraphError::NodeContradictsKey(why)) => assert!(why.contains(r#""p" = null"#), "{why}"),
        other => panic!("a null for a key property must refuse: {other:?}"),
    }
    let same = [(node(5), record(&[], &[("p", Value::Int(5))]))];
    save(&repo, &[], &same);
}

/// A rekey drops a repeat of the old key from the record, so the node reads as
/// its new key, and keeps everything else.
#[test]
fn a_rekey_drops_what_the_record_repeats_of_the_old_key() {
    let (_dir, repo) = new_repo();
    let props = |p: i64| [("p", Value::Int(p)), ("q", Value::Int(9))];
    save(
        &repo,
        &[label(&["p"]), index("ix", "L", &["p"])],
        &[(node(1), record(&["M"], &props(1)))],
    );
    let tx = repo.begin_write().expect("begin");
    tx.commit("seed", &[], None).expect("commit");
    repo.rekey(&node(1), &node(2), "rekey").expect("rekey");
    let snapshot = repo.workspace_snapshot().expect("snap");
    assert_eq!(snapshot.get_node(&node(1)).expect("get"), None);
    assert_eq!(
        snapshot.get_node(&node(2)).expect("get"),
        Some(record(&["M"], &[("q", Value::Int(9))]))
    );
    assert_indexes_match_a_rebuild(&repo);
}

/// What a stored node holds for `p`: nothing, null, or a number.
type Held = Option<Option<i64>>;

fn held(value: Held) -> NodeRecord {
    match value {
        None => record(&["M"], &[("q", Value::Int(1))]),
        Some(None) => record(&["M"], &[("p", Value::Null)]),
        Some(Some(p)) => record(&[], &[("p", Value::Int(p)), ("q", Value::Int(2))]),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// A declaration is accepted exactly when no surviving node contradicts
    /// it, and then every index is what a rebuild gives (Invariant 5).
    #[test]
    fn a_declaration_is_judged_and_leaves_true_indexes(
        stored in prop::collection::btree_map(0i64..4, prop::option::of(prop::option::of(0i64..4)), 0..4),
        edits in prop::collection::btree_map(
            0i64..4,
            prop::option::of(prop::option::of(prop::option::of(0i64..4))),
            0..3,
        ),
    ) {
        let (_dir, repo) = new_repo();
        let nodes: Vec<_> = stored.iter().map(|(k, v)| (node(*k), held(*v))).collect();
        save(
            &repo,
            &[index("l", "L", &["p"]), index("m", "M", &["p", "q"])],
            &nodes,
        );

        let mut end: BTreeMap<i64, Held> = stored;
        let mut tx = repo.begin_write().expect("begin");
        tx.put_schema(&label(&["p"])).expect("schema");
        for (k, edit) in &edits {
            match edit {
                Some(value) => {
                    tx.put_node(&node(*k), &held(*value)).expect("put");
                    end.insert(*k, *value);
                }
                None => {
                    tx.delete_node(&node(*k)).expect("delete");
                    end.remove(k);
                }
            }
        }
        let agrees = end
            .iter()
            .all(|(k, v)| v.is_none_or(|held| held == Some(*k)));
        let saved = tx.save();
        prop_assert_eq!(saved.is_ok(), agrees, "{:?}", saved.err());
        assert_indexes_match_a_rebuild(&repo);
    }
}
