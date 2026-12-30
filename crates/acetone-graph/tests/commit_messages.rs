//! A message a commit cannot carry (empty, or setting one of the
//! `Acetone-…` trailers that record provenance) is refused before anything
//! changes, by every operation that takes one (ADR-0091).

use std::collections::BTreeMap;
use std::path::Path;

use acetone_graph::GraphError;
use acetone_graph::import::{ImportError, ImportOptions, ImportRecord, Provenance};
use acetone_graph::repo::{InitOptions, RenamePolicy, Repository, Transaction};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_store::{Hash, StoreError};

const REFUSED: [&str; 3] = ["", " \n", "subject\n\nAcetone-Source: elsewhere"];

fn init(dir: &Path) -> Repository {
    Repository::init(&dir.join("g.git"), InitOptions::default()).expect("init")
}

fn node(id: i64) -> NodeKey {
    NodeKey::new("N", vec![Value::Int(id)]).expect("valid key")
}

fn put(tx: &mut Transaction<'_>, id: i64) {
    tx.put_node(&node(id), &NodeRecord::new([], BTreeMap::new()))
        .expect("put");
}

fn commit_node(repo: &Repository, id: i64) -> Hash {
    let mut tx = repo.begin_write().expect("begin");
    put(&mut tx, id);
    tx.commit(&format!("add {id}"), &[], None).expect("commit")
}

/// `operation` refuses each of [`REFUSED`] and leaves the branch, the
/// workspace, the branches and the merge state as they were.
fn refuses_and_changes_nothing<T: std::fmt::Debug>(
    repo: &Repository,
    operation: impl Fn(&str) -> Result<T, GraphError>,
) {
    let state = || {
        (
            repo.head_commit().expect("head"),
            repo.workspace_manifest().expect("workspace"),
            repo.branches().expect("branches"),
            repo.merge_head().expect("merge head"),
        )
    };
    let before = state();
    for message in REFUSED {
        let err = operation(message).expect_err("refused");
        assert!(
            matches!(
                err,
                GraphError::Store(StoreError::InvalidTrailer { .. } | StoreError::EmptyMessage)
            ),
            "{message:?}: {err:?}"
        );
        assert_eq!(state(), before, "{message:?}");
        assert!(!repo.is_dirty().expect("dirty"), "{message:?}");
    }
}

#[test]
fn commit_checks_the_message_before_applying_staged_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    commit_node(&repo, 1);
    let staged = || {
        let mut tx = repo.begin_write().expect("begin");
        put(&mut tx, 2);
        tx
    };
    refuses_and_changes_nothing(&repo, |message| staged().commit(message, &[], None));
    refuses_and_changes_nothing(&repo, |message| {
        staged().commit_allow_empty(message, &[], None)
    });

    // So is a trailer git could not store.
    let bad = [("Reviewed-by".to_owned(), "two\nlines".to_owned())];
    staged().commit("fine", &bad, None).expect_err("refused");
    assert!(!repo.is_dirty().expect("dirty"));
}

#[test]
fn merge_checks_the_message_before_merging() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let base = commit_node(&repo, 1);
    repo.create_branch("other", Some(&base.to_hex()))
        .expect("branch");
    repo.checkout_branch("other").expect("checkout");
    commit_node(&repo, 3);
    repo.checkout_branch("main").expect("checkout");
    commit_node(&repo, 2);

    refuses_and_changes_nothing(&repo, |message| repo.merge("other", message));

    // With a message it can carry, the same merge goes through.
    repo.merge("other", "merge other").expect("merge");
    assert!(
        repo.workspace_snapshot()
            .expect("w")
            .get_node(&node(3))
            .expect("get")
            .is_some()
    );
}

#[test]
fn rekey_and_rename_check_the_message_before_rewriting() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let mut tx = repo.begin_write().expect("begin");
    put(&mut tx, 1);
    put(&mut tx, 2);
    let edge = EdgeKey::new(node(1), "OLD", node(2), Value::Null).expect("edge key");
    tx.put_edge(&edge, &EdgeRecord::new(BTreeMap::new()))
        .expect("put edge");
    tx.commit("graph", &[], None).expect("commit");

    refuses_and_changes_nothing(&repo, |message| repo.rekey(&node(1), &node(9), message));
    refuses_and_changes_nothing(&repo, |message| {
        repo.rename_rel_type("OLD", "NEW", RenamePolicy::Refuse, message)
    });
}

/// An extractor that must never be pulled.
struct NeverPulled;

impl acetone_graph::import::SourceExtractor for NeverPulled {
    fn name(&self) -> &str {
        "never"
    }
    fn next_record(&mut self) -> Result<Option<ImportRecord>, ImportError> {
        panic!("the source was pulled before the message was checked")
    }
}

#[test]
fn import_checks_the_message_before_pulling_or_branching() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    commit_node(&repo, 1);
    let before = repo.branches().expect("branches");
    let opts = ImportOptions {
        branch: Some("imported".into()),
        message: Some(" ".into()),
        provenance: Provenance {
            source: "test".into(),
            extractor: "never".into(),
            source_hash: "00".into(),
        },
        author: None,
        batch_size: None,
        schema: Vec::new(),
        autodeclare: false,
    };
    acetone_graph::import::run(&repo, &mut NeverPulled, opts).expect_err("refused");
    assert_eq!(repo.branches().expect("branches"), before);
    assert!(!repo.is_dirty().expect("dirty"));
}
