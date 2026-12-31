//! The labels that a node contradicts, by a type they declare (ADR-0141) or by
//! their key (ADR-0142): every way of making a version records them, so that a
//! lookup knows which declared types and stored keys to rely on.
//!
//! No transaction stores such a node, so the tests put them in the map
//! themselves, as earlier versions could.

use std::collections::BTreeSet;
use std::time::Instant;

use crate::common::stored_schema::store_schema_as_0_7_0;
use crate::common::{
    assert_derived_maps_match, labelled_record, manifest_at, set_workspace, temp_repo,
    workspace_manifest,
};
use acetone_graph::fsck::{self, FindingKind};
use acetone_graph::merge::{MergeConflict, MergeOutcome};
use acetone_graph::repo::{Repository, ResolveSide, Transaction};
use acetone_graph::{FormatTransform, GraphError, Rechunk, rewrite_history};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::manifest::{LabelMap, Manifest, MapRoot};
use acetone_model::records::NodeRecord;
use acetone_model::schema::{LabelDef, PropertyType, SchemaEntry};
use acetone_prolly::{BatchOp, ChunkParams, apply_batch};
use acetone_store::GitStore;
use proptest::prelude::*;

/// `name`, with a text key `id` and `types` for others.
fn label(name: &str, types: &[(&str, PropertyType)]) -> SchemaEntry {
    let types = types.iter().map(|(name, ty)| ((*name).to_owned(), *ty));
    let types = types.chain([("id".to_owned(), PropertyType::String)]);
    SchemaEntry::Label {
        name: name.into(),
        def: LabelDef::new(vec!["id".into()], types.collect(), [], []).expect("label"),
    }
}

fn text(value: &str) -> Value {
    Value::String(value.into())
}

fn bytes(value: u8) -> Value {
    Value::Bytes(vec![value])
}

fn key(label: &str, id: Value) -> NodeKey {
    NodeKey::new(label, vec![id]).expect("key")
}

fn write(repo: &Repository, work: impl FnOnce(&mut Transaction<'_>)) -> Result<(), GraphError> {
    let mut tx = repo.begin_write().expect("begin");
    work(&mut tx);
    tx.save().map(drop)
}

/// Put `entries` in the workspace's nodes as they are, in storage format 1.
fn put_raw(repo: &Repository, entries: Vec<(Vec<u8>, Vec<u8>)>) {
    let manifest = workspace_manifest(repo);
    let nodes = manifest.nodes.to_root(manifest.chunk_params).expect("root");
    let ops = entries.into_iter().map(|(k, v)| BatchOp::Put(k, v));
    let nodes = apply_batch(repo.store(), &nodes, ops).expect("batch");
    set_workspace(
        repo,
        &Manifest {
            nodes: MapRoot::from_root(&nodes),
            ..in_version_1(manifest)
        },
    );
}

fn in_version_1(manifest: Manifest) -> Manifest {
    Manifest {
        mistyped_labels: BTreeSet::new(),
        secondary_labels: LabelMap::Unrecorded,
        ..manifest
    }
}

fn put_nodes_raw(repo: &Repository, nodes: &[(NodeKey, NodeRecord)]) {
    let entries = nodes.iter().map(|(key, record)| {
        let record = record.encode().expect("record");
        (key.encode().expect("key"), record)
    });
    put_raw(repo, entries.collect());
}

/// Labels `A`, `B` and `C`, each with a sound node. In storage format 1, a node
/// of `A` has a key that contradicts it, and another node of `A` a property that
/// contradicts `B`, its secondary label.
fn graph() -> (tempfile::TempDir, Repository) {
    let (dir, repo) = temp_repo();
    write(&repo, |tx| {
        for name in ["A", "C"] {
            tx.put_schema(&label(name, &[])).expect("declare");
        }
        let b = label("B", &[("p", PropertyType::String)]);
        tx.put_schema(&b).expect("declare");
        for name in ["A", "B", "C"] {
            let record = labelled_record(&[], &[("p", text("p"))]);
            tx.put_node(&key(name, text("sound")), &record)
                .expect("put");
        }
    })
    .expect("save");
    put_nodes_raw(
        &repo,
        &[
            (key("A", bytes(1)), labelled_record(&[], &[])),
            (
                key("A", text("b")),
                labelled_record(&["B"], &[("p", bytes(2))]),
            ),
        ],
    );
    (dir, repo)
}

fn mistyped(repo: &Repository) -> Vec<String> {
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let labels = snapshot.mistyped_labels(None).expect("read");
    labels.into_iter().collect()
}

/// Both versions name the same labels: format 1 by reading every node, and
/// format 2 because the first write recorded them.
#[test]
fn a_version_1_graph_is_judged_when_read_and_at_its_first_write() {
    let (_dir, repo) = graph();
    assert_eq!(mistyped(&repo), ["A", "B"]);
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let passed = Some(Instant::now());
    assert!(matches!(
        snapshot.mistyped_labels(passed),
        Err(GraphError::DeadlinePassed)
    ));

    let unrelated = |tx: &mut Transaction<'_>| {
        tx.put_node(&key("C", text("new")), &labelled_record(&[], &[]))
            .expect("put");
    };
    write(&repo, unrelated).expect("a breach of another node stops nothing");
    assert_ne!(
        workspace_manifest(&repo).secondary_labels,
        LabelMap::Unrecorded
    );
    assert_derived_maps_match(&repo);
    assert_eq!(mistyped(&repo), ["A", "B"]);
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let recorded = snapshot.mistyped_labels(passed).expect("no node is read");
    assert_eq!(recorded.len(), 2);

    // The same graph made at once, by the way of an empty commit.
    let (_dir, other) = graph();
    put_nodes_raw(
        &other,
        &[(key("C", text("new")), labelled_record(&[], &[]))],
    );
    let tx = other.begin_write().expect("begin");
    tx.commit_allow_empty("empty", &[], None).expect("commit");
    assert_eq!(manifest_at(&other, "main"), workspace_manifest(&repo));
    // What a query reads is the workspace, so that has it as well.
    assert_eq!(workspace_manifest(&other), workspace_manifest(&repo));
    assert!(!other.is_dirty().expect("dirty"));
    let snapshot = other.workspace_snapshot().expect("snapshot");
    assert_eq!(snapshot.mistyped_labels(passed).expect("recorded").len(), 2);
}

/// Each remedy that the manual gives takes a label off the list, and it goes only
/// when no node is left that contradicts it.
#[test]
fn a_label_is_named_until_the_last_node_that_contradicts_it_is_mended() {
    let (_dir, repo) = graph();
    put_nodes_raw(&repo, &[(key("A", bytes(3)), labelled_record(&[], &[]))]);
    let step = |work: &dyn Fn(&mut Transaction<'_>), want: &[&str]| {
        write(&repo, work).expect("save");
        assert_derived_maps_match(&repo);
        assert_eq!(mistyped(&repo), want);
    };
    let delete = |id| move |tx: &mut Transaction<'_>| tx.delete_node(&key("A", bytes(id))).unwrap();
    step(&delete(1), &["A", "B"]);
    step(&delete(3), &["B"]);
    // Declared as what it holds.
    step(
        &|tx| {
            // The sound node of B must agree with the new type.
            let record = labelled_record(&[], &[("p", bytes(9))]);
            tx.put_node(&key("B", text("sound")), &record).unwrap();
            let b = label("B", &[("p", PropertyType::Bytes)]);
            tx.put_schema(&b).unwrap();
        },
        &[],
    );
    assert!(workspace_manifest(&repo).mistyped_labels.is_empty());
}

/// A node may not say otherwise than its key: with a value beside it, a null, or
/// a key of another length. That is so of its primary label alone, whether or not
/// the label declares a type.
#[test]
fn a_label_is_named_for_a_node_that_contradicts_its_key() {
    let two = NodeKey::new("A", vec![text("k"), text("k")]).expect("key");
    let one = |label| key(label, text("k"));
    let beside = |other: &[&str], id| labelled_record(other, &[("id", id)]);
    for (node, want) in [
        ((one("A"), beside(&["B"], text("other"))), &["A"][..]),
        ((one("A"), beside(&[], Value::Null)), &["A"]),
        ((two, labelled_record(&["B"], &[])), &["A"]),
        ((one("U"), beside(&[], Value::Int(1))), &["U"]),
        ((one("A"), beside(&["B"], text("k"))), &[]),
        ((one("Undeclared"), beside(&["B"], text("other"))), &[]),
    ] {
        let (_dir, repo) = temp_repo();
        write(&repo, |tx| {
            for name in ["A", "B"] {
                tx.put_schema(&label(name, &[])).expect("declare");
            }
        })
        .expect("save");
        let untyped = LabelDef::new(vec!["id".into()], [].into(), [], []).expect("label");
        store_schema_as_0_7_0(
            &repo,
            &[SchemaEntry::Label {
                name: "U".into(),
                def: untyped,
            }],
        );
        put_nodes_raw(&repo, std::slice::from_ref(&node));
        assert_eq!(mistyped(&repo), want, "{node:?}");
        let new = (key("B", text("new")), labelled_record(&[], &[]));
        write(&repo, |tx| tx.put_node(&new.0, &new.1).expect("put")).expect("save");
        assert_eq!(mistyped(&repo), want, "{node:?}");
        assert_derived_maps_match(&repo);
        let report = fsck::check(&repo).expect("fsck");
        assert!(!report.has_errors(), "{:?}", report.findings);

        write(&repo, |tx| tx.delete_node(&node.0).expect("delete")).expect("mend");
        assert_eq!(mistyped(&repo), [""; 0], "{node:?}");
        assert_derived_maps_match(&repo);
    }
}

#[test]
fn judging_the_nodes_again_keeps_to_the_deadline() {
    let (_dir, repo) = graph();
    write(&repo, |tx| {
        tx.delete_node(&key("C", text("sound"))).expect("delete");
    })
    .expect("save");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&key("C", text("new")), &labelled_record(&[], &[]))
        .expect("put");
    tx.set_deadline(Some(Instant::now()));
    assert!(matches!(tx.save(), Err(GraphError::DeadlinePassed)));
}

/// What is damaged stops neither a read nor a write of something else.
#[test]
fn a_damaged_record_is_judged_by_its_key() {
    let (_dir, repo) = graph();
    put_raw(
        &repo,
        vec![
            (key("C", bytes(1)).encode().expect("key"), vec![0xff]),
            (vec![0xff], vec![0xff]),
        ],
    );
    assert_eq!(mistyped(&repo), ["A", "B", "C"]);
    write(&repo, |tx| {
        tx.put_node(&key("C", text("new")), &labelled_record(&[], &[]))
            .expect("put");
    })
    .expect("save");
    assert_eq!(mistyped(&repo), ["A", "B", "C"]);
}

/// A transform that stores a value of another type, and does not say so.
struct Contradict;

impl FormatTransform for Contradict {
    fn transform(&self, store: &GitStore, old: &Manifest) -> Result<Manifest, GraphError> {
        let nodes = old.nodes.to_root(old.chunk_params)?;
        let node = (
            key("C", bytes(1)).encode()?,
            labelled_record(&[], &[]).encode()?,
        );
        let nodes = apply_batch(store, &nodes, [BatchOp::Put(node.0, node.1)])?;
        Ok(Manifest {
            nodes: MapRoot::from_root(&nodes),
            ..old.clone()
        })
    }

    fn describe(&self) -> String {
        "contradict".to_owned()
    }
}

#[test]
fn a_history_rewrite_judges_what_its_transform_made() {
    let (_dir, repo) = temp_repo();
    write(&repo, |tx| {
        tx.put_schema(&label("C", &[])).expect("declare");
    })
    .expect("save");
    let tx = repo.begin_write().expect("begin");
    tx.commit("sound", &[], None).expect("commit");
    rewrite_history(&repo, &Contradict).expect("rewrite");
    assert_eq!(
        manifest_at(&repo, "main").mistyped_labels,
        ["C".into()].into()
    );
    assert_eq!(mistyped(&repo), ["C"]);

    // And one that only changes the chunks keeps the list.
    let params = ChunkParams::new(64, 4, 1024).expect("parameters");
    rewrite_history(&repo, &Rechunk::new(params)).expect("rechunk");
    assert_eq!(mistyped(&repo), ["C"]);
    assert_derived_maps_match(&repo);
}

/// fsck names a wrong list whichever way it is wrong, in version 2 alone, and
/// reindex mends it.
#[test]
fn a_wrong_list_is_an_error_that_reindex_repairs() {
    let (_dir, repo) = graph();
    let faults = || -> Vec<String> {
        let report = fsck::check(&repo).expect("fsck");
        let errors = report.errors();
        let errors: Vec<_> = errors.collect();
        assert!(
            errors
                .iter()
                .all(|e| e.kind == FindingKind::MistypedInconsistency)
        );
        errors.iter().map(|e| e.detail.clone()).collect()
    };
    assert_eq!(faults(), [""; 0], "version 1 has no list");
    write(&repo, |tx| {
        tx.delete_node(&key("C", text("sound"))).expect("delete");
    })
    .expect("save");
    assert_eq!(faults(), [""; 0]);
    let right = workspace_manifest(&repo);
    for (stored, want) in [
        (&[][..], "missing: \"A\" and 1 more;"),
        (&["A"], "missing: \"B\";"),
        (&["A", "B", "C"], "not mistyped: \"C\";"),
        (&["A", "Z"], "missing: \"B\"; not mistyped: \"Z\";"),
    ] {
        let wrong = Manifest {
            mistyped_labels: stored.iter().map(|l| (*l).to_owned()).collect(),
            ..right.clone()
        };
        set_workspace(&repo, &wrong);
        let found = faults();
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains(want), "{found:?}");
        assert!(found[0].contains("reindex"), "{found:?}");
        let tx = repo.begin_write().expect("begin");
        tx.reindex().expect("reindex");
        assert_eq!(workspace_manifest(&repo), right);
    }
}

// Any history of a graph that has such nodes.

#[derive(Debug, Clone)]
enum Op {
    /// Store a node as it is, in storage format 1.
    Raw(Node),
    /// Write a node, which a save refuses if it contradicts a type or its key.
    Put(Node),
    Delete(u8, u8),
    /// Declare a label, with or without a type for `p`: text or bytes.
    Declare(u8, Option<bool>),
    /// Go back to storage format 1.
    Version1,
    Commit,
}

/// Its label, its key, `p`, its secondary label, and a key beside its own.
type Node = (u8, u8, Option<bool>, Option<u8>, Option<u8>);

const LABELS: [&str; 3] = ["A", "B", "Cc"];

fn id(id: u8) -> Value {
    match id {
        3 => bytes(3),
        id => text(&id.to_string()),
    }
}

/// Of the five keys, one is not text, and the last has a value too many.
fn node_key(label: u8, at: u8) -> NodeKey {
    let values = match at {
        4 => vec![id(0), id(1)],
        at => vec![id(at)],
    };
    NodeKey::new(LABELS[usize::from(label)], values).expect("key")
}

fn node((label, at, p, other, beside): Node) -> (NodeKey, NodeRecord) {
    let p = p.map(|as_text| ("p", if as_text { text("x") } else { bytes(0xab) }));
    let beside = beside.map(|at| ("id", id(at)));
    let other = other.map(|label| LABELS[usize::from(label)]);
    let properties: Vec<_> = p.into_iter().chain(beside).collect();
    let record = labelled_record(other.as_slice(), &properties);
    (node_key(label, at), record)
}

fn op() -> impl Strategy<Value = Op> {
    let node = || {
        let p = prop::option::of(any::<bool>());
        let beside = prop::option::weighted(0.3, 0u8..4);
        (0u8..3, 0u8..5, p, prop::option::of(0u8..3), beside)
    };
    prop_oneof![
        3 => node().prop_map(Op::Raw),
        4 => node().prop_map(Op::Put),
        3 => (0u8..3, 0u8..5).prop_map(|(label, id)| Op::Delete(label, id)),
        3 => (0u8..3, prop::option::of(any::<bool>())).prop_map(|(l, p)| Op::Declare(l, p)),
        1 => Just(Op::Version1),
        1 => Just(Op::Commit),
    ]
}

fn declaration(name: u8, p: Option<bool>) -> SchemaEntry {
    let ty = |as_text| match as_text {
        true => PropertyType::String,
        false => PropertyType::Bytes,
    };
    let types = p.map(|as_text| ("p", ty(as_text)));
    label(LABELS[usize::from(name)], types.as_slice())
}

fn run(repo: &Repository, ops: &[Op]) {
    for op in ops {
        let done = match op {
            Op::Raw(raw) => {
                put_nodes_raw(repo, &[node(*raw)]);
                Ok(())
            }
            Op::Version1 => {
                set_workspace(repo, &in_version_1(workspace_manifest(repo)));
                Ok(())
            }
            Op::Put(put) => {
                let (key, record) = node(*put);
                write(repo, |tx| tx.put_node(&key, &record).expect("put"))
            }
            Op::Delete(label, id) => write(repo, |tx| {
                tx.delete_node(&node_key(*label, *id)).expect("delete");
            }),
            Op::Declare(name, p) => write(repo, |tx| {
                tx.put_schema(&declaration(*name, *p)).expect("declare");
            }),
            Op::Commit => {
                let tx = repo.begin_write().expect("begin");
                tx.commit_allow_empty("step", &[], None).map(drop)
            }
        };
        assert!(
            matches!(
                done,
                Ok(()) | Err(GraphError::Constraints(_) | GraphError::NodeContradictsKey(_))
            ),
            "{op:?}: {done:?}"
        );
        assert_judged(repo);
    }
    let tx = repo.begin_write().expect("begin");
    tx.commit_allow_empty("end", &[], None).expect("commit");
    assert_judged(repo);
}

/// The list is right, in the workspace and by fsck's word in every commit. A
/// version-1 workspace is judged as the same graph in version 2 records.
#[track_caller]
fn assert_judged(repo: &Repository) {
    assert_derived_maps_match(repo);
    let report = fsck::check(repo).expect("fsck");
    let errors: Vec<_> = report.errors().collect();
    assert!(errors.is_empty(), "{errors:?}");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let manifest = snapshot.manifest();
    if manifest.secondary_labels == LabelMap::Unrecorded {
        let read = Manifest {
            mistyped_labels: snapshot.mistyped_labels(None).expect("read"),
            secondary_labels: LabelMap::Empty,
            ..manifest.clone()
        };
        crate::common::assert_mistyped_labels(repo, &read);
    }
}

proptest! {
    #![proptest_config(acetone_testkit::cases(48))]
    #[test]
    fn the_list_is_what_the_nodes_and_the_schema_give_after_anything(
        base in prop::collection::vec(op(), 0..10),
        ours in prop::collection::vec(op(), 0..6),
        theirs in prop::collection::vec(op(), 0..6),
        after in prop::collection::vec(op(), 0..4),
        side in prop_oneof![Just(ResolveSide::Ours), Just(ResolveSide::Theirs)],
    ) {
        let (_dir, repo) = temp_repo();
        write(&repo, |tx| {
            for name in 0..3 {
                tx.put_schema(&declaration(name, None)).expect("declare");
            }
        })
        .expect("save");
        run(&repo, &base);
        repo.create_branch("theirs", None).expect("branch");
        run(&repo, &ours);
        repo.checkout_branch("theirs").expect("checkout");
        run(&repo, &theirs);
        repo.checkout_branch("main").expect("checkout");
        if let MergeOutcome::Conflicts(conflicts) = repo.merge("theirs", "merge").expect("merge") {
            assert_derived_maps_match(&repo);
            if conflicts.iter().any(|c| matches!(c, MergeConflict::Cell(_))) {
                // A side that contradicts the merged schema is refused.
                let taken = repo.resolve_all(side);
                prop_assert!(
                    matches!(
                        taken,
                        Ok(_) | Err(
                            GraphError::Constraints(_)
                                | GraphError::NodeContradictsKey(_)
                                | GraphError::KeyDeclarationContradicted { .. }
                        )
                    ),
                    "{taken:?}"
                );
                assert_derived_maps_match(&repo);
            }
            let tx = repo.begin_write().expect("begin");
            if tx.commit("merged", &[], None).is_err() {
                repo.abort_merge().expect("abort");
            }
        }
        assert_judged(&repo);
        run(&repo, &after);
    }
}
