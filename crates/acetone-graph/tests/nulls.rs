//! Null is no value (ADR-0061, ADR-0112): writing it leaves the property out,
//! and one that an earlier version stored reads as absent.

mod common;

use std::collections::BTreeMap;

use acetone_graph::GraphError;
use acetone_graph::cell_merge::merge_properties;
use acetone_graph::constraints::{
    ConstraintViolation, NodeSet, check_label, check_nodes, check_upsert,
};
use acetone_graph::import::{
    self, EndpointRef, ImportError, ImportOptions, ImportOutcome, ImportRecord, Provenance,
    VecExtractor,
};
use acetone_graph::merge::MergeOutcome;
use acetone_graph::projection::{edge_tables, node_table};
use acetone_graph::repo::{
    InitOptions, RenamePolicy, Repository, ResolveSide, WORKTREE_WORKSPACE_REF,
};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::manifest::{Manifest, MapRoot};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, RelTypeDef, SchemaEntry};
use acetone_prolly::{BatchOp, apply_batch, reachable_chunks};
use common::assert_sound;
use proptest::prelude::*;

type Props = BTreeMap<String, Value>;

fn props(pairs: &[(&str, Value)]) -> Props {
    let owned = |(name, value): &(&str, Value)| ((*name).to_owned(), value.clone());
    pairs.iter().map(owned).collect()
}

fn node(id: i64) -> NodeKey {
    NodeKey::new("N", vec![Value::Int(id)]).expect("key")
}

fn edge(from: i64, rtype: &str, to: i64) -> EdgeKey {
    EdgeKey::new(node(from), rtype, node(to), Value::Null).expect("edge")
}

fn record(pairs: &[(&str, Value)]) -> NodeRecord {
    NodeRecord::new([], props(pairs))
}

fn label(require: &[&str], unique: &[&str]) -> LabelDef {
    let own = |names: &[&str]| -> Vec<String> { names.iter().map(|n| (*n).to_owned()).collect() };
    LabelDef::new(own(&["id"]), BTreeMap::new(), own(require), own(unique)).expect("label")
}

/// A committed repository that declares `N` so, and relationship type `R`.
fn repo_with(def: LabelDef) -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
    let mut tx = repo.begin_write().expect("begin");
    let name = "N".to_owned();
    tx.put_schema(&SchemaEntry::Label { name, def })
        .expect("label");
    let def = RelTypeDef::new(None, BTreeMap::new(), vec![]).expect("rel type");
    let name = "R".to_owned();
    tx.put_schema(&SchemaEntry::RelType { name, def })
        .expect("rel type");
    tx.commit("schema", &[], None).expect("commit");
    (dir, repo)
}

/// Store `nodes` and `edges` as they are, nulls included, as 0.7.0 did, and
/// commit them.
fn store_as_0_7_0(
    repo: &Repository,
    nodes: &[(NodeKey, NodeRecord)],
    edges: &[(EdgeKey, EdgeRecord)],
) {
    let store = repo.store();
    let mut manifest = manifest(repo);
    let params = manifest.chunk_params;
    let put = |root: &MapRoot, entries: Vec<(Vec<u8>, Vec<u8>)>| {
        let ops = entries.into_iter().map(|(k, v)| BatchOp::Put(k, v));
        let root = root.to_root(params).expect("root");
        MapRoot::from_root(&apply_batch(store, &root, ops).expect("apply"))
    };
    manifest.nodes = put(
        &manifest.nodes,
        nodes
            .iter()
            .map(|(k, r)| (k.encode().expect("key"), r.encode().expect("record")))
            .collect(),
    );
    manifest.edges_fwd = put(
        &manifest.edges_fwd,
        edges
            .iter()
            .map(|(k, r)| (k.encode_fwd().expect("key"), r.encode().expect("record")))
            .collect(),
    );
    manifest.edges_rev = put(
        &manifest.edges_rev,
        edges
            .iter()
            .map(|(k, _)| (k.encode_rev().expect("key"), Vec::new()))
            .collect(),
    );
    let mut anchors = Vec::new();
    for root in [
        &manifest.schema,
        &manifest.nodes,
        &manifest.edges_fwd,
        &manifest.edges_rev,
    ] {
        let root = root.to_root(params).expect("root");
        anchors.extend(reachable_chunks(store, &root).expect("reachable"));
    }
    let tree = store
        .write_workspace_tree(&manifest.encode(), &anchors)
        .expect("tree");
    store
        .overwrite_ref(WORKTREE_WORKSPACE_REF, &tree)
        .expect("ref");
    let tx = repo.begin_write().expect("begin");
    tx.commit("as 0.7.0 stored it", &[], None).expect("commit");
}

fn manifest(repo: &Repository) -> Manifest {
    repo.workspace_snapshot()
        .expect("snapshot")
        .manifest()
        .clone()
}

fn held(repo: &Repository, id: i64) -> Props {
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let record = snapshot.get_node(&node(id)).expect("get").expect("node");
    record.properties().clone()
}

fn put(repo: &Repository, id: i64, pairs: &[(&str, Value)]) {
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(id), &record(pairs)).expect("put");
    tx.commit("put", &[], None).expect("commit");
}

fn run_import(repo: &Repository, records: Vec<ImportRecord>) -> Result<ImportOutcome, GraphError> {
    let provenance = Provenance {
        source: "test".to_owned(),
        extractor: "test".to_owned(),
        source_hash: "0".to_owned(),
    };
    import::run(
        repo,
        &mut VecExtractor::new("test", records),
        ImportOptions {
            branch: None,
            message: None,
            provenance,
            author: None,
            batch_size: None,
            schema: Vec::new(),
        },
    )
}

fn row(pairs: &[(&str, Value)]) -> ImportRecord {
    ImportRecord::Node {
        label: "N".to_owned(),
        labels: Vec::new(),
        properties: props(pairs),
    }
}

fn link(from: i64, to: i64, pairs: &[(&str, Value)]) -> ImportRecord {
    let end = |id| EndpointRef {
        label: "N".to_owned(),
        key: vec![Value::Int(id)],
    };
    ImportRecord::Edge {
        rtype: "R".to_owned(),
        src: end(from),
        dst: end(to),
        discriminator: Value::Null,
        properties: props(pairs),
    }
}

/// So few names and values that three of them often meet.
fn few_props() -> impl Strategy<Value = Props> {
    let value = prop_oneof![Just(Value::Null), (0i64..2).prop_map(Value::Int)];
    prop::collection::btree_map("[ab]", value, 0..3)
}

fn without_nulls(given: &Props) -> Props {
    let mut given = given.clone();
    given.retain(|_, value| *value != Value::Null);
    given
}

fn some_props() -> impl Strategy<Value = Props> {
    let value = prop_oneof![
        Just(Value::Null),
        any::<i64>().prop_map(Value::Int),
        Just(Value::List(vec![Value::Null])),
    ];
    prop::collection::btree_map("[a-d]", value, 0..4)
}

proptest! {
    /// A merge of records is the same with a null as without the property,
    /// wherever the null is.
    #[test]
    fn a_record_merge_takes_a_null_for_absent(
        base in few_props(),
        ours in few_props(),
        theirs in few_props(),
    ) {
        let with = merge_properties(&base, &ours, &theirs).expect("merge");
        let [base, ours, theirs] = [&base, &ours, &theirs].map(without_nulls);
        let without = merge_properties(&base, &ours, &theirs).expect("merge");
        prop_assert_eq!(with, without);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// A graph written with nulls has the roots of one written without them,
    /// by a transaction and by import. A null in a list is a value of the list.
    #[test]
    fn a_null_and_an_absent_property_make_the_same_graph(
        first in some_props(),
        second in some_props(),
        linked in some_props(),
    ) {
        let write = |given: [Props; 3]| {
            let (dir, repo) = repo_with(label(&[], &[]));
            let [first, second, linked] = given;
            let mut tx = repo.begin_write().expect("begin");
            tx.put_node(&node(1), &NodeRecord::new([], first)).expect("put");
            tx.put_node(&node(2), &NodeRecord::new([], second)).expect("put");
            tx.put_edge(&edge(1, "R", 2), &EdgeRecord::new(linked)).expect("put");
            tx.save().expect("save");
            (dir, manifest(&repo))
        };
        let import = |given: [Props; 3]| {
            let (dir, repo) = repo_with(label(&[], &[]));
            let [first, second, linked] = given;
            let with_key = |id, mut given: Props| {
                given.insert("id".to_owned(), Value::Int(id));
                let (label, labels) = ("N".to_owned(), Vec::new());
                ImportRecord::Node { label, labels, properties: given }
            };
            let mut relationship = link(1, 2, &[]);
            if let ImportRecord::Edge { properties, .. } = &mut relationship {
                *properties = linked;
            }
            let records = vec![with_key(1, first), with_key(2, second), relationship];
            run_import(&repo, records).expect("import");
            (dir, manifest(&repo))
        };
        let given = [first, second, linked];
        let bare = given.each_ref().map(without_nulls);
        let (_dir, expected) = write(bare.clone());
        prop_assert_eq!(&write(given.clone()).1, &expected);
        prop_assert_eq!(&import(given).1, &expected);
        prop_assert_eq!(&import(bare).1, &expected);
    }
}

#[test]
fn a_null_does_not_satisfy_require_in_an_import() {
    let (_dir, repo) = repo_with(label(&["tier"], &[]));
    let id = ("id", Value::Int(1));
    let err = run_import(&repo, vec![row(&[id.clone(), ("tier", Value::Null)])]);
    match err {
        Err(GraphError::Import(ImportError::Constraints(violations))) => assert_eq!(
            violations.0,
            [ConstraintViolation::MissingRequired {
                node: node(1),
                property: "tier".to_owned(),
            }]
        ),
        other => panic!("a null for a required property must refuse: {other:?}"),
    }
    run_import(&repo, vec![row(&[id, ("tier", Value::Int(1))])]).expect("a value will do");
}

#[test]
fn a_null_field_is_no_second_discriminator() {
    let (_dir, repo) = repo_with(label(&[], &[]));
    let mut tx = repo.begin_write().expect("begin");
    let by = Some("by".to_owned());
    let def = RelTypeDef::new(by, BTreeMap::new(), vec![]).expect("rel type");
    let name = "R".to_owned();
    tx.put_schema(&SchemaEntry::RelType { name, def })
        .expect("rel type");
    tx.commit("discriminator", &[], None).expect("commit");
    let given = |by: Value| {
        let mut record = link(1, 1, &[("by", by)]);
        if let ImportRecord::Edge { discriminator, .. } = &mut record {
            *discriminator = Value::Int(7);
        }
        vec![row(&[("id", Value::Int(1))]), record]
    };
    let error = run_import(&repo, given(Value::Int(7))).expect_err("said twice");
    assert!(error.to_string().contains("ordinary field"), "{error}");
    run_import(&repo, given(Value::Null)).expect("said once");
}

#[test]
fn two_nulls_do_not_collide_under_unique() {
    let (_dir, repo) = repo_with(label(&[], &["ip"]));
    let null = ("ip", Value::Null);
    let rows = [1, 2].map(|id| row(&[("id", Value::Int(id)), null.clone()]));
    run_import(&repo, rows.to_vec()).expect("import");

    // And neither do two that 0.7.0 stored, whatever asks.
    let (_dir, repo) = repo_with(label(&[], &["ip"]));
    let stored = [1, 2].map(|id| (node(id), record(std::slice::from_ref(&null))));
    store_as_0_7_0(&repo, &stored, &[]);
    run_import(&repo, vec![row(&[("id", Value::Int(3))])]).expect("import beside them");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let def = label(&[], &["ip"]);
    assert_eq!(check_label(&snapshot, "N", &def).expect("check"), []);
    let upsert = check_upsert(&snapshot, &node(4), &record(std::slice::from_ref(&null)));
    assert_eq!(upsert.expect("check"), []);
    let all: NodeSet = stored
        .iter()
        .map(|(k, r)| (k.encode().expect("key"), (k.clone(), r.clone())))
        .collect();
    let labels = BTreeMap::from([("N".to_owned(), def)]);
    assert_eq!(check_nodes(&labels, &all, None).expect("check"), []);
}

#[test]
fn requiring_a_property_lists_the_nodes_that_store_a_null_for_it() {
    let (_dir, repo) = repo_with(label(&[], &[]));
    let stored = [
        (node(1), record(&[("tier", Value::Null)])),
        (node(2), record(&[("tier", Value::Int(1))])),
        (node(3), record(&[])),
    ];
    store_as_0_7_0(&repo, &stored, &[]);
    let missing = |id| ConstraintViolation::MissingRequired {
        node: node(id),
        property: "tier".to_owned(),
    };
    let def = label(&["tier"], &[]);
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let found = check_label(&snapshot, "N", &def).expect("check");
    assert_eq!(found, [missing(1), missing(3)]);
    let one = check_upsert(&snapshot, &node(1), &stored[0].1).expect("check");
    assert_eq!(one, [], "the stored declaration does not require it");

    // `fsck` and a whole-graph check say the same of a graph that has it.
    let labels = BTreeMap::from([("N".to_owned(), def.clone())]);
    let all: NodeSet = stored
        .iter()
        .map(|(k, r)| (k.encode().expect("key"), (k.clone(), r.clone())))
        .collect();
    let found = check_nodes(&labels, &all, None).expect("check");
    assert_eq!(found, [missing(1), missing(3)]);

    // An ordinary write repairs it.
    put(&repo, 1, &[("tier", Value::Int(2))]);
    put(&repo, 3, &[("tier", Value::Int(2))]);
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    assert_eq!(check_label(&snapshot, "N", &def).expect("check"), []);
}

#[test]
fn a_put_of_a_null_for_a_required_property_is_a_violation() {
    let (_dir, repo) = repo_with(label(&["tier"], &[]));
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let found = check_upsert(&snapshot, &node(1), &record(&[("tier", Value::Null)]));
    assert_eq!(found.expect("check").len(), 1);
}

/// `main` and `other`, from the state now committed, each changed as given.
fn diverge(repo: &Repository, ours: impl FnOnce(), theirs: impl FnOnce()) -> MergeOutcome {
    repo.create_branch("other", None).expect("branch");
    ours();
    repo.checkout_branch("other").expect("checkout");
    theirs();
    repo.checkout_branch("main").expect("checkout");
    repo.merge("other", "merge").expect("merge")
}

#[test]
fn a_merge_refuses_a_stored_null_under_a_new_require() {
    let (_dir, repo) = repo_with(label(&[], &["ip"]));
    let outcome = diverge(
        &repo,
        || {
            let mut tx = repo.begin_write().expect("begin");
            let (name, def) = ("N".to_owned(), label(&["tier"], &["ip"]));
            tx.put_schema(&SchemaEntry::Label { name, def })
                .expect("label");
            tx.commit("require tier", &[], None).expect("commit");
        },
        || {
            let both = [("ip", Value::Null), ("tier", Value::Null)];
            let whole = [("ip", Value::Null), ("tier", Value::Int(1))];
            let stored = [(node(1), record(&both)), (node(2), record(&whole))];
            store_as_0_7_0(&repo, &stored, &[]);
        },
    );
    let MergeOutcome::Conflicts(conflicts) = outcome else {
        panic!("expected a violation: {outcome:?}");
    };
    // One: the null `tier`, and not the two null `ip`s.
    let text = format!("{conflicts:?}");
    assert_eq!(conflicts.len(), 1, "{text}");
    assert!(
        text.contains("MissingRequired") && text.contains("tier"),
        "{text}"
    );
}

#[test]
fn a_merge_reads_a_stored_null_as_absent() {
    let (_dir, repo) = repo_with(label(&[], &[]));
    put(&repo, 1, &[("a", Value::Int(1))]);
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(2), &record(&[])).expect("put");
    tx.put_edge(&edge(1, "R", 2), &EdgeRecord::default())
        .expect("put");
    tx.commit("edge", &[], None).expect("commit");
    let outcome = diverge(
        &repo,
        // Ours only stored a null where there was nothing.
        || {
            let ours = record(&[
                ("a", Value::Int(1)),
                ("b", Value::Null),
                ("c", Value::Int(3)),
            ]);
            let link = EdgeRecord::new(props(&[("b", Value::Null), ("c", Value::Int(3))]));
            store_as_0_7_0(&repo, &[(node(1), ours)], &[(edge(1, "R", 2), link)]);
        },
        || {
            let mut tx = repo.begin_write().expect("begin");
            tx.put_node(
                &node(1),
                &record(&[("a", Value::Int(1)), ("b", Value::Int(2))]),
            )
            .expect("put");
            let link = EdgeRecord::new(props(&[("b", Value::Int(2))]));
            tx.put_edge(&edge(1, "R", 2), &link).expect("put");
            tx.commit("theirs", &[], None).expect("commit");
        },
    );
    assert!(matches!(outcome, MergeOutcome::Merged(_)), "{outcome:?}");
    let whole = props(&[
        ("a", Value::Int(1)),
        ("b", Value::Int(2)),
        ("c", Value::Int(3)),
    ]);
    assert_eq!(held(&repo, 1), whole);
    assert_sound(&repo);
}

#[test]
fn a_null_resolves_a_conflict_by_removing_the_property() {
    let (_dir, repo) = repo_with(label(&[], &[]));
    let set = |value| {
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&node(1), &record(&[("a", Value::Int(value))]))
            .expect("put");
        tx.put_node(&node(2), &record(&[])).expect("put");
        let link = EdgeRecord::new(props(&[("a", Value::Int(value))]));
        tx.put_edge(&edge(1, "R", 2), &link).expect("put");
        tx.commit("set", &[], None).expect("commit");
    };
    set(1);
    let outcome = diverge(&repo, || set(2), || set(3));
    let MergeOutcome::Conflicts(conflicts) = outcome else {
        panic!("expected conflicts: {outcome:?}");
    };
    assert_eq!(conflicts.len(), 2);
    let null = [("a", Value::Null)];
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(1), &record(&null)).expect("put");
    tx.save().expect("save");
    assert_eq!(repo.conflicts().expect("conflicts").len(), 1);
    let mut tx = repo.begin_write().expect("begin");
    tx.put_edge(&edge(1, "R", 2), &EdgeRecord::new(props(&null)))
        .expect("put");
    tx.commit("finish", &[], None).expect("commit");
    assert_eq!(held(&repo, 1), props(&[]));
    assert_sound(&repo);
}

#[test]
fn rekey_and_rename_read_a_stored_null_as_absent() {
    let (_dir, repo) = repo_with(label(&[], &[]));
    let stored = [
        // A null beside the key says nothing against it.
        (
            node(1),
            record(&[("id", Value::Null), ("a", Value::Int(1))]),
        ),
        (node(2), record(&[])),
    ];
    let link = |b: Value, c: Value| EdgeRecord::new(props(&[("b", b), ("c", c)]));
    let edges = [
        (edge(1, "R", 2), link(Value::Null, Value::Int(3))),
        (edge(1, "OLD", 2), link(Value::Int(2), Value::Null)),
    ];
    store_as_0_7_0(&repo, &stored, &edges);
    repo.rename_rel_type("OLD", "R", RenamePolicy::Merge, "rename")
        .expect("a null does not disagree with a value");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let merged = snapshot.edges().expect("edges");
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].1, link(Value::Int(2), Value::Int(3)));
    repo.rekey(&node(1), &node(9), "rekey").expect("rekey");
    assert_eq!(held(&repo, 9), props(&[("a", Value::Int(1))]));
}

/// An index has no entry for a stored null, whether it is built whole or kept
/// up by a write (Invariant 5).
#[test]
fn an_index_leaves_stored_nulls_out() {
    let (_dir, repo) = repo_with(label(&[], &[]));
    let stored = [
        (node(1), record(&[("a", Value::Null), ("b", Value::Int(1))])),
        (
            node(2),
            record(&[("a", Value::Int(2)), ("b", Value::Int(2))]),
        ),
        (node(3), record(&[("a", Value::Int(3)), ("b", Value::Null)])),
    ];
    store_as_0_7_0(&repo, &stored, &[]);
    let mut tx = repo.begin_write().expect("begin");
    for (name, on) in [("one", &["a"][..]), ("two", &["a", "b"])] {
        let on = on.iter().map(|p| (*p).to_owned()).collect();
        let def = IndexDef::new("N", on).expect("index");
        let name = name.to_owned();
        tx.put_schema(&SchemaEntry::Index { name, def })
            .expect("declare");
    }
    tx.save().expect("save");
    let indexed = |name: &str| -> Vec<NodeKey> {
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let entries = snapshot.index_entries(name).expect("entries");
        entries.iter().map(|entry| entry.node().clone()).collect()
    };
    let as_a_rebuild = || {
        let saved = manifest(&repo).indexes;
        repo.reindex().expect("reindex");
        assert_eq!(saved, manifest(&repo).indexes);
    };
    assert_eq!(indexed("one"), [node(2), node(3)]);
    assert_eq!(indexed("two"), [node(2)]);
    as_a_rebuild();
    // A write over a stored null, and one beside it.
    put(&repo, 1, &[("a", Value::Int(1)), ("b", Value::Int(1))]);
    assert_eq!(indexed("one"), [node(1), node(2), node(3)]);
    assert_eq!(indexed("two"), [node(1), node(2)]);
    as_a_rebuild();
}

#[test]
fn taking_a_side_that_stored_a_null_leaves_the_property_out() {
    for side in [ResolveSide::Ours, ResolveSide::Theirs] {
        let (_dir, repo) = repo_with(label(&[], &[]));
        let given = |value: Value| {
            let nodes = [
                (node(1), record(&[("a", value.clone())])),
                (node(2), record(&[])),
            ];
            let link = EdgeRecord::new(props(&[("a", value)]));
            (nodes, [(edge(1, "R", 2), link)])
        };
        let store = |value| {
            let (nodes, edges) = given(value);
            store_as_0_7_0(&repo, &nodes, &edges);
        };
        store(Value::Int(1));
        let null_is_ours = matches!(side, ResolveSide::Ours);
        let (ours, theirs) = if null_is_ours {
            (Value::Null, Value::Int(3))
        } else {
            (Value::Int(3), Value::Null)
        };
        let outcome = diverge(&repo, || store(ours), || store(theirs));
        assert!(
            matches!(&outcome, MergeOutcome::Conflicts(c) if c.len() == 2),
            "{outcome:?}"
        );
        assert_eq!(repo.resolve_all(side).expect("resolve"), 2);
        assert_eq!(held(&repo, 1), props(&[]));
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let edges = snapshot.edges().expect("edges");
        assert_eq!(edges[0].1, EdgeRecord::default());
    }
}

/// ADR-0094's rule stands for the nulls that are stored.
#[test]
fn a_stored_null_beside_the_key_is_named() {
    let (_dir, repo) = repo_with(label(&[], &[]));
    let late = NodeKey::new("Late", vec![Value::Int(1)]).expect("key");
    let holds = record(&[("id", Value::Null)]);
    store_as_0_7_0(&repo, &[(node(1), holds.clone()), (late, holds)], &[]);
    let mut tx = repo.begin_write().expect("begin");
    let (name, def) = ("Late".to_owned(), label(&[], &[]));
    tx.put_schema(&SchemaEntry::Label { name, def })
        .expect("label");
    match tx.save() {
        Err(GraphError::KeyDeclarationContradicted { nodes, .. }) => {
            assert_eq!(nodes, [r#""Late" [1] holds "id" = null beside it"#]);
        }
        other => panic!("a null for a key property must refuse: {other:?}"),
    }
    let found = acetone_graph::fsck::check(&repo).expect("fsck");
    let text = format!("{found:?}");
    assert!(text.contains(r#"holds \"id\" = null"#), "{text}");
}

#[test]
fn a_projection_leaves_stored_nulls_out() {
    let (_dir, repo) = repo_with(label(&[], &[]));
    let stored = [
        (node(1), record(&[("a", Value::Null), ("b", Value::Int(1))])),
        (node(2), record(&[("a", Value::Null)])),
    ];
    let edges = [(
        edge(1, "R", 2),
        EdgeRecord::new(props(&[("a", Value::Null)])),
    )];
    store_as_0_7_0(&repo, &stored, &edges);
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let schema = snapshot.schema_entries().expect("schema");
    let nodes = snapshot.nodes().expect("nodes");
    let table = node_table(&schema, &nodes, "N").expect("table").table;
    assert_eq!(table.columns, ["id", "b"]);
    assert_eq!(table.rows[1], props(&[("id", Value::Int(2))]));
    let edges = snapshot.edges().expect("edges");
    let tables = edge_tables(&schema, &edges, "R").expect("tables");
    assert_eq!(tables[0].table.columns, ["src", "dst"]);
    assert_eq!(tables[0].table.rows[0].len(), 2);
}
