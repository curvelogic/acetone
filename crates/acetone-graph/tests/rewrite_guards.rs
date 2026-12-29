//! `rekey` and `rename_rel_type` commit their own rewrite and nothing else
//! (acetone-dxhx.6): they refuse uncommitted changes and a merge in progress
//! before writing, and each impossible rekey says what is wrong with it.

use std::collections::BTreeMap;

use acetone_graph::GraphError;
use acetone_graph::merge::MergeOutcome;
use acetone_graph::repo::{InitOptions, RenamePolicy, Repository, ResolveSide};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::manifest::Manifest;
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{LabelDef, SchemaEntry};
use acetone_store::Hash;

fn new_repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
    (dir, repo)
}

fn node(key: &str) -> NodeKey {
    NodeKey::new("N", vec![Value::String(key.into())]).expect("key")
}

fn record(value: i64) -> NodeRecord {
    NodeRecord::new([], [("v".to_owned(), Value::Int(value))].into())
}

fn edge(src: &str, rtype: &str, dst: &str, disc: Value) -> EdgeKey {
    EdgeKey::new(node(src), rtype, node(dst), disc).expect("edge")
}

fn put(repo: &Repository, key: &str, value: i64) {
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(key), &record(value)).expect("put");
    tx.save().expect("save");
}

fn commit(repo: &Repository) -> Hash {
    let tx = repo.begin_write().expect("begin");
    tx.commit("work", &[], None).expect("commit")
}

/// Nodes `a` and `b` with an edge between them, committed on `main`.
fn seeded() -> (tempfile::TempDir, Repository) {
    let (dir, repo) = new_repo();
    let mut tx = repo.begin_write().expect("begin");
    for key in ["a", "b"] {
        tx.put_node(&node(key), &record(0)).expect("put");
    }
    tx.put_edge(&edge("a", "OLD", "b", Value::Null), &EdgeRecord::default())
        .expect("edge");
    tx.commit("seed", &[], None).expect("commit");
    (dir, repo)
}

/// [`seeded`], with a merge started that conflicts on `a.v`.
fn merging() -> (tempfile::TempDir, Repository) {
    let (dir, repo) = seeded();
    repo.create_branch("other", None).expect("branch");
    put(&repo, "a", 1);
    commit(&repo);
    repo.checkout_branch("other").expect("checkout");
    put(&repo, "a", 2);
    commit(&repo);
    repo.checkout_branch("main").expect("checkout");
    match repo.merge("other", "merge").expect("merge") {
        MergeOutcome::Conflicts { .. } => {}
        other => panic!("the merge must conflict: {other:?}"),
    }
    (dir, repo)
}

fn state(repo: &Repository) -> (Option<Hash>, Manifest, Option<Hash>) {
    (
        repo.head_commit().expect("head"),
        repo.workspace_snapshot().expect("snap").manifest().clone(),
        repo.merge_head().expect("merge head"),
    )
}

/// Both operations refuse with an error `expected` accepts, and change nothing.
fn assert_both_refuse(repo: &Repository, expected: fn(&GraphError) -> bool) {
    let before = state(repo);
    let rekey = repo
        .rekey(&node("a"), &node("z"), "rekey")
        .expect_err("rekey");
    assert!(expected(&rekey), "rekey: {rekey:?}");
    let rename = repo
        .rename_rel_type("OLD", "NEW", RenamePolicy::Refuse, "rename")
        .expect_err("rename");
    assert!(expected(&rename), "rename: {rename:?}");
    assert_eq!(state(repo), before);
}

fn assert_both_work(repo: &Repository) {
    repo.rekey(&node("a"), &node("z"), "rekey").expect("rekey");
    repo.rename_rel_type("OLD", "NEW", RenamePolicy::Refuse, "rename")
        .expect("rename");
    let edges = repo.workspace_snapshot().expect("snap").edges().expect("e");
    assert_eq!(edges[0].0, edge("z", "NEW", "b", Value::Null));
}

#[test]
fn both_refuse_uncommitted_changes() {
    let (_dir, repo) = seeded();
    put(&repo, "b", 9);
    assert_both_refuse(&repo, |e| matches!(e, GraphError::DirtyWorkspace));
    commit(&repo);
    assert_both_work(&repo);
}

/// With the conflict open, and with it settled but the merge not committed.
#[test]
fn both_refuse_a_merge_in_progress() {
    let (_dir, repo) = merging();
    assert_both_refuse(&repo, |e| matches!(e, GraphError::MergeInProgress));
    repo.resolve_all(ResolveSide::Theirs).expect("resolve");
    assert_both_refuse(&repo, |e| matches!(e, GraphError::MergeInProgress));
    commit(&repo);
    assert_both_work(&repo);
}

/// A rekey moves every edge at the node, one from it to itself once, and no
/// edge of a node whose key starts the same.
#[test]
fn a_rekey_moves_exactly_the_nodes_own_edges() {
    let (_dir, repo) = new_repo();
    let mut tx = repo.begin_write().expect("begin");
    for key in ["a", "ab", "b"] {
        tx.put_node(&node(key), &record(0)).expect("put");
    }
    let edges = [
        ("a", "a", 1),
        ("a", "b", 2),
        ("a", "b", 3),
        ("ab", "a", 4),
        ("ab", "b", 5),
        ("b", "a", 6),
        ("b", "ab", 7),
    ];
    let weight = |w: i64| EdgeRecord::new([("w".to_owned(), Value::Int(w))].into());
    for (src, dst, w) in edges {
        tx.put_edge(&edge(src, "R", dst, Value::Int(w)), &weight(w))
            .expect("edge");
    }
    tx.commit("seed", &[], None).expect("commit");

    repo.rekey(&node("a"), &node("z"), "rekey").expect("rekey");

    let moved = |key: &'static str| if key == "a" { "z" } else { key };
    let mut expected: Vec<_> = edges
        .iter()
        .map(|(src, dst, w)| {
            let key = edge(moved(src), "R", moved(dst), Value::Int(*w));
            (key.encode_fwd().expect("enc"), key, weight(*w))
        })
        .collect();
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    let snapshot = repo.workspace_snapshot().expect("snap");
    let found: Vec<_> = snapshot.edges().expect("edges");
    let expected: Vec<_> = expected.into_iter().map(|(_, k, r)| (k, r)).collect();
    assert_eq!(found, expected);
    let report = acetone_graph::fsck::check(&repo).expect("fsck");
    assert!(report.is_clean(), "{report:?}");
}

#[test]
fn each_impossible_rekey_says_what_is_wrong() {
    let (_dir, repo) = seeded();
    let message = |old: &NodeKey, new: &NodeKey| {
        repo.rekey(old, new, "rekey")
            .expect_err("must refuse")
            .to_string()
    };
    assert_eq!(
        message(&node("a"), &node("a")),
        r#"cannot rekey "N" ["a"] to the same key: nothing would change"#
    );
    let elsewhere = NodeKey::new("M", vec![Value::String("a".into())]).expect("key");
    assert_eq!(
        message(&node("a"), &elsewhere),
        r#"cannot rekey a "N" node to label "M": rekey keeps the label"#
    );

    let pair = |a: i64, b: i64| NodeKey::new("P", vec![Value::Int(a), Value::Int(b)]).expect("key");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::Label {
        name: "P".into(),
        def: LabelDef::new(vec!["x".into(), "y".into()], BTreeMap::new(), [], []).expect("def"),
    })
    .expect("schema");
    tx.put_node(&pair(1, 2), &record(0)).expect("put");
    tx.commit("pair", &[], None).expect("commit");
    let single = NodeKey::new("P", vec![Value::Int(1)]).expect("key");
    let expected = r#"label "P" has the key ["x", "y"], which takes 2 value(s), not 1"#;
    let other = NodeKey::new("P", vec![Value::Int(9)]).expect("key");
    assert_eq!(message(&single, &other), expected);
    assert_eq!(message(&pair(1, 2), &single), expected);
    repo.rekey(&pair(1, 2), &pair(1, 3), "rekey")
        .expect("a composite key moves whole");
}
