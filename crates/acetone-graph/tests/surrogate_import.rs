//! Nodes of a `KEY SURROGATE` label through import and merge (spec §2,
//! ADR-0124): a row without an `_id` is a new node, and one with an `_id` is
//! that node.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use acetone_graph::import;
use acetone_graph::import::{
    EndpointRef, ImportOptions, ImportOutcome, ImportRecord, Provenance, VecExtractor,
};
use acetone_graph::merge::MergeOutcome;
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value;
use acetone_model::schema::{LabelDef, RelTypeDef, SchemaEntry};
use proptest::prelude::*;

/// `_id` -> the rest of the node.
type Notes = BTreeMap<String, BTreeMap<String, Value>>;

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&SchemaEntry::Label {
        name: "Note".into(),
        def: LabelDef::surrogate(BTreeMap::new(), [], ["serial".to_owned()]).expect("label"),
    })
    .expect("label");
    txn.put_schema(&SchemaEntry::RelType {
        name: "NEXT".into(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("type"),
    })
    .expect("type");
    txn.commit("schema", &[], None).expect("commit");
    (dir, repo)
}

fn text(value: &str) -> Value {
    Value::String(value.into())
}

fn note(id: Option<Value>, serial: &str) -> ImportRecord {
    let mut properties = BTreeMap::from([("serial".to_owned(), text(serial))]);
    properties.extend(id.map(|id| ("_id".to_owned(), id)));
    ImportRecord::Node {
        label: "Note".into(),
        labels: Vec::new(),
        properties,
    }
}

fn run(
    repo: &Repository,
    records: Vec<ImportRecord>,
    batch_size: Option<usize>,
) -> Result<ImportOutcome, acetone_graph::GraphError> {
    let provenance = Provenance {
        source: "notes".into(),
        extractor: "test".into(),
        source_hash: "00".into(),
    };
    let opts = ImportOptions {
        branch: None,
        message: None,
        provenance,
        author: None,
        batch_size,
        schema: Vec::new(),
        autodeclare: false,
    };
    import(repo, &mut VecExtractor::new("test", records), opts)
}

/// How many nodes the import wrote, and to how many it gave an `_id`.
fn counts(outcome: ImportOutcome) -> (usize, usize) {
    match outcome {
        ImportOutcome::Committed { nodes, minted, .. } => (nodes, minted),
        ImportOutcome::NoChange { .. } => (0, 0),
    }
}

fn notes(repo: &Repository) -> Notes {
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let nodes = snapshot.nodes().expect("nodes");
    nodes
        .into_iter()
        .map(|(key, record)| match key.key() {
            [Value::String(id)] => (id.clone(), record.properties().clone()),
            other => panic!("a Note is keyed by its text _id, got {other:?}"),
        })
        .collect()
}

#[test]
fn a_row_without_an_id_is_a_new_node_each_time() {
    let (_dir, repo) = repo();
    let source = || vec![note(None, "a"), note(Some(Value::Null), "b")];
    assert_eq!(counts(run(&repo, source(), None).expect("import")), (2, 2));
    let first = notes(&repo);
    assert_eq!(first.len(), 2);
    for (id, record) in &first {
        assert_eq!(id.len(), 26, "a ULID: {id}");
        assert!(!record.contains_key("_id"), "the key alone holds it");
    }

    // The same rows again are new nodes, so their UNIQUE values are taken.
    let error = run(&repo, source(), None).expect_err("serial is unique");
    assert!(
        error.to_string().contains("2 constraint violations"),
        "{error}"
    );
    assert_eq!(notes(&repo), first);
    let more = vec![note(None, "c"), note(None, "d")];
    assert_eq!(counts(run(&repo, more, None).expect("import")), (2, 2));
    assert_eq!(notes(&repo).len(), 4);
    common::assert_sound(&repo);
}

#[test]
fn a_row_with_an_id_is_that_node() {
    let (_dir, repo) = repo();
    let link = |to: &str| ImportRecord::Edge {
        rtype: "NEXT".into(),
        src: EndpointRef {
            label: "Note".into(),
            key: vec![text("n1")],
        },
        dst: EndpointRef {
            label: "Note".into(),
            key: vec![text(to)],
        },
        discriminator: Value::Null,
        properties: BTreeMap::new(),
    };
    let source = || {
        let mut rows = ["n1", "n2"].map(|id| note(Some(text(id)), id)).to_vec();
        rows.push(link("n2"));
        rows
    };
    assert_eq!(counts(run(&repo, source(), None).expect("import")), (2, 0));
    assert!(notes(&repo).keys().eq(["n1", "n2"]));
    let again = run(&repo, source(), None).expect("import");
    assert_eq!(again, ImportOutcome::NoChange { repeated: 0 });
    common::assert_sound(&repo);
}

#[test]
fn nodes_minted_on_two_branches_both_survive_a_merge() {
    let (_dir, repo) = repo();
    repo.create_branch("other", None).expect("branch");
    run(&repo, vec![note(None, "ours")], None).expect("import");
    let ours = notes(&repo);
    repo.checkout_branch("other").expect("checkout");
    run(&repo, vec![note(None, "theirs")], None).expect("import");
    let theirs = notes(&repo);
    repo.checkout_branch("main").expect("checkout");

    let outcome = repo.merge("other", "merge").expect("merge");
    assert!(matches!(outcome, MergeOutcome::Merged(_)), "{outcome:?}");
    let both: Notes = ours.into_iter().chain(theirs).collect();
    assert_eq!(both.len(), 2);
    assert_eq!(notes(&repo), both);
    common::assert_sound(&repo);
}

#[test]
fn one_id_given_on_two_branches_is_one_node() {
    let (_dir, repo) = repo();
    repo.create_branch("other", None).expect("branch");
    run(&repo, vec![note(Some(text("n1")), "ours")], None).expect("import");
    repo.checkout_branch("other").expect("checkout");
    run(&repo, vec![note(Some(text("n1")), "theirs")], None).expect("import");
    repo.checkout_branch("main").expect("checkout");

    let outcome = repo.merge("other", "merge").expect("merge");
    assert!(
        matches!(outcome, MergeOutcome::Conflicts { .. }),
        "{outcome:?}"
    );
    assert_eq!(notes(&repo).len(), 1);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    /// Whatever the batch size, a row without an `_id` makes one new node and a
    /// row with one makes that node. And only the minting is random: the nodes
    /// that came of it, imported with their `_id`s, give the same maps.
    #[test]
    fn minted_ids_are_ordinary_keys(
        ids in prop::collection::vec(prop::option::of(0u8..6), 1..24),
        batch in 1usize..9,
    ) {
        let (_dir, repo_a) = repo();
        let rows = ids.iter().enumerate().map(|(i, id)| {
            note(id.map(|id| text(&format!("n{id}"))), &i.to_string())
        });
        let outcome = run(&repo_a, rows.collect(), Some(batch)).expect("import");
        let given: BTreeSet<u8> = ids.iter().flatten().copied().collect();
        let minted = ids.iter().filter(|id| id.is_none()).count();
        prop_assert_eq!(counts(outcome), (given.len() + minted, minted));
        let made = notes(&repo_a);
        prop_assert_eq!(made.len(), given.len() + minted);

        let (_dir, repo_b) = repo();
        let rows = made.iter().rev().map(|(id, record)| match &record["serial"] {
            Value::String(serial) => note(Some(text(id)), serial),
            other => panic!("a serial is text, got {other:?}"),
        });
        run(&repo_b, rows.collect(), None).expect("import");
        let root = |repo: &Repository| repo.workspace_manifest().expect("manifest");
        prop_assert_eq!(root(&repo_a), root(&repo_b));
    }
}
