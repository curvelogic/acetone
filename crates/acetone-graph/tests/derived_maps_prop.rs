//! Property test for Invariant #5 over everything that moves a derived map
//! at once: node and edge writes and deletes, new and redeclared indexes,
//! schema changes, commits, and a merge with the conflicts it leaves.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use acetone_graph::fsck::{Origin, check as fsck};
use acetone_graph::merge::{MergeConflict, MergeOutcome};
use acetone_graph::repo::{InitOptions, Repository, ResolveSide, Transaction};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use common::assert_derived_maps_match;
use proptest::prelude::*;

/// What an index may be declared on. `id` is the key, whose value is in the
/// node's key and not in its record; `Extra` is only ever a second label.
const INDEXABLE: [(&str, &[&str]); 6] = [
    ("N", &["region"]),
    ("N", &["zone"]),
    ("N", &["region", "zone"]),
    ("N", &["zone", "region"]),
    ("N", &["id", "region"]),
    ("Extra", &["region"]),
];

#[derive(Debug, Clone)]
enum Op {
    PutNode {
        id: u8,
        region: Option<Option<u8>>,
        zone: Option<u8>,
        extra: bool,
    },
    /// Deletes the node's relationships too.
    DeleteNode(u8),
    PutEdge(u8, u8, u8),
    DeleteEdge(u8, u8, u8),
    /// Declare one of two indexes, or redeclare it on something else.
    DeclareIndex(u8, usize),
    /// Declare the label again, with or without a type for `region`.
    DeclareLabel {
        typed: bool,
    },
    DeclareRelType(u8),
    Save,
    Commit,
}

fn op() -> impl Strategy<Value = Op> {
    let region = prop::option::of(prop::option::of(0u8..3));
    let edge = || (0u8..5, 0u8..2, 0u8..5);
    prop_oneof![
        6 => (0u8..5, region, prop::option::of(0u8..2), any::<bool>())
            .prop_map(|(id, region, zone, extra)| Op::PutNode { id, region, zone, extra }),
        2 => (0u8..5).prop_map(Op::DeleteNode),
        4 => edge().prop_map(|(s, t, d)| Op::PutEdge(s, t, d)),
        2 => edge().prop_map(|(s, t, d)| Op::DeleteEdge(s, t, d)),
        2 => (0u8..2, 0..INDEXABLE.len()).prop_map(|(name, on)| Op::DeclareIndex(name, on)),
        1 => any::<bool>().prop_map(|typed| Op::DeclareLabel { typed }),
        1 => (0u8..2).prop_map(Op::DeclareRelType),
        1 => Just(Op::Save),
        1 => Just(Op::Commit),
    ]
}

fn node(id: u8) -> NodeKey {
    NodeKey::new("N", vec![Value::Int(i64::from(id))]).expect("node key")
}

fn edge((src, rel_type, dst): (u8, u8, u8)) -> EdgeKey {
    EdgeKey::new(node(src), format!("T{rel_type}"), node(dst), Value::Null).expect("edge key")
}

fn label(typed: bool) -> SchemaEntry {
    let types = typed.then(|| ("region".to_string(), PropertyType::String));
    SchemaEntry::Label {
        name: "N".into(),
        def: LabelDef::new(vec!["id".into()], types.into_iter().collect(), [], []).expect("label"),
    }
}

/// The nodes and edges a branch holds, so that every write is a valid one and
/// no error has to be ignored.
#[derive(Debug, Clone, Default)]
struct Model {
    nodes: BTreeSet<u8>,
    edges: BTreeSet<(u8, u8, u8)>,
}

fn stage(tx: &mut Transaction<'_>, model: &mut Model, op: &Op) {
    match op {
        Op::PutNode {
            id,
            region,
            zone,
            extra,
        } => {
            let text = |n: u8| Value::String(format!("v{n}"));
            let mut properties = BTreeMap::new();
            if let Some(region) = region {
                properties.insert("region".to_string(), region.map_or(Value::Null, text));
            }
            if let Some(zone) = zone {
                properties.insert("zone".to_string(), text(*zone));
            }
            let labels = extra.then(|| "Extra".to_string());
            tx.put_node(&node(*id), &NodeRecord::new(labels, properties))
                .expect("put node");
            model.nodes.insert(*id);
        }
        Op::DeleteNode(id) => {
            for &key in model.edges.iter().filter(|(s, _, d)| s == id || d == id) {
                tx.delete_edge(&edge(key)).expect("delete edge");
            }
            model.edges.retain(|(s, _, d)| s != id && d != id);
            tx.delete_node(&node(*id)).expect("delete node");
            model.nodes.remove(id);
        }
        Op::PutEdge(s, t, d) => {
            if model.nodes.contains(s) && model.nodes.contains(d) {
                tx.put_edge(&edge((*s, *t, *d)), &EdgeRecord::default())
                    .expect("put edge");
                model.edges.insert((*s, *t, *d));
            }
        }
        Op::DeleteEdge(s, t, d) => {
            tx.delete_edge(&edge((*s, *t, *d))).expect("delete edge");
            model.edges.remove(&(*s, *t, *d));
        }
        Op::DeclareIndex(name, on) => {
            let (label, properties) = INDEXABLE[*on];
            let properties = properties.iter().map(|p| p.to_string()).collect();
            tx.put_schema(&SchemaEntry::Index {
                name: format!("index{name}"),
                def: IndexDef::new(label, properties).expect("index"),
            })
            .expect("declare index");
        }
        Op::DeclareLabel { typed } => tx.put_schema(&label(*typed)).expect("declare label"),
        Op::DeclareRelType(t) => tx
            .put_schema(&SchemaEntry::RelType {
                name: format!("T{t}"),
                def: RelTypeDef::new(None, BTreeMap::new(), []).expect("relationship type"),
            })
            .expect("declare relationship type"),
        Op::Save | Op::Commit => unreachable!("handled by run"),
    }
}

/// fsck finds nothing but the relationship types that nothing declares, and of
/// the workspace exactly those, with how many relationships each has.
#[track_caller]
fn assert_sound(repo: &Repository) {
    let snapshot = repo.workspace_snapshot().expect("workspace");
    let schema = snapshot.schema_entries().expect("schema");
    let declared = |name: &str| {
        schema
            .iter()
            .any(|e| matches!(e, SchemaEntry::RelType { name: n, .. } if n == name))
    };
    let mut undeclared = BTreeMap::<String, usize>::new();
    for (key, _) in snapshot.edges().expect("edges") {
        if !declared(key.rtype()) {
            *undeclared.entry(key.rtype().to_owned()).or_default() += 1;
        }
    }
    let mut expected: BTreeSet<String> = undeclared
        .iter()
        .map(|(name, n)| {
            format!("{n} relationship(s) have the type {name:?}, which the schema does not declare")
        })
        .collect();
    let report = fsck(repo).expect("fsck");
    for finding in &report.findings {
        let what = finding.detail.split(';').next().expect("text");
        let of_workspace = matches!(finding.origin, Origin::Workspace { .. });
        // A commit's findings are those of an earlier step, or the workspace's.
        assert!(
            expected.remove(what)
                || !of_workspace && what.ends_with("which the schema does not declare"),
            "{finding:?}"
        );
    }
    assert!(expected.is_empty(), "not named: {expected:?}, {report:?}");
    assert_derived_maps_match(repo);
}

/// Apply `ops` to the current branch and commit, checking every saved state.
fn run(repo: &Repository, model: &mut Model, ops: &[Op]) {
    let mut tx = repo.begin_write().expect("begin");
    for op in ops {
        match op {
            Op::Save => {
                tx.save().expect("save");
            }
            // The steps may net to no change, so an empty commit is allowed.
            Op::Commit => {
                tx.commit_allow_empty("step", &[], None).expect("commit");
            }
            _ => {
                stage(&mut tx, model, op);
                continue;
            }
        }
        assert_sound(repo);
        tx = repo.begin_write().expect("begin");
    }
    tx.commit_allow_empty("end", &[], None).expect("commit");
    assert_sound(repo);
}

/// Delete the workspace's edges that have an end missing.
fn delete_edges_without_ends(repo: &Repository, tx: &mut Transaction<'_>) {
    let graph = repo.workspace_snapshot().expect("workspace");
    let gone = |node: &NodeKey| graph.get_node(node).expect("get node").is_none();
    for (key, _) in graph.edges().expect("edges") {
        if gone(key.src()) || gone(key.dst()) {
            tx.delete_edge(&key).expect("delete edge");
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    #[test]
    fn derived_maps_match_their_sources_after_anything(
        base in prop::collection::vec(op(), 0..12),
        ours in prop::collection::vec(op(), 0..10),
        theirs in prop::collection::vec(op(), 0..10),
        side in prop_oneof![Just(ResolveSide::Ours), Just(ResolveSide::Theirs)],
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default())
            .expect("init");
        let mut tx = repo.begin_write().expect("begin");
        tx.put_schema(&label(false)).expect("label");
        tx.save().expect("save");
        common::assert_sound(&repo);

        let mut model = Model::default();
        run(&repo, &mut model, &base);
        repo.create_branch("theirs", None).expect("branch");
        run(&repo, &mut model.clone(), &ours);
        repo.checkout_branch("theirs").expect("checkout");
        assert_sound(&repo);
        run(&repo, &mut model, &theirs);
        repo.checkout_branch("main").expect("checkout");

        let outcome = repo.merge("theirs", "merge").expect("merge");
        if let MergeOutcome::Conflicts(conflicts) = outcome {
            // The graph may have a relationship without its node until the
            // merge is completed, but its derived maps match even so.
            assert_derived_maps_match(&repo);
            if conflicts.iter().any(|c| matches!(c, MergeConflict::Cell(_))) {
                repo.resolve_all(side).expect("resolve");
                assert_derived_maps_match(&repo);
            }
            let mut tx = repo.begin_write().expect("begin");
            delete_edges_without_ends(&repo, &mut tx);
            tx.commit("resolved", &[], None).expect("complete the merge");
        }
        assert_sound(&repo);
    }
}
