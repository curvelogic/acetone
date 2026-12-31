//! Repositories, keys and records that many tests build, and the steps they
//! repeat.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use acetone_graph::import::Provenance;
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::manifest::Manifest;
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_store::Hash;

/// Create a repository at `graph.git` in `dir`.
#[track_caller]
pub fn init(dir: &Path) -> Repository {
    Repository::init(&dir.join("graph.git"), InitOptions::default()).expect("init")
}

/// [`init`] in a temporary directory, which goes when the first value does.
#[track_caller]
pub fn temp_repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    (dir, repo)
}

/// The key of the node with label `N` and an integer key.
pub fn node(id: impl Into<i64>) -> NodeKey {
    NodeKey::new("N", vec![Value::Int(id.into())]).expect("node key")
}

/// The key of a node with a string key.
pub fn named_node(label: &str, key: &str) -> NodeKey {
    NodeKey::new(label, vec![Value::String(key.to_owned())]).expect("node key")
}

/// The key of the node with label `Host` and an integer key.
pub fn host(id: i64) -> NodeKey {
    NodeKey::new("Host", vec![Value::Int(id)]).expect("node key")
}

/// The key of the `R` relationship from one [`node`] to another.
pub fn edge(from: impl Into<i64>, to: impl Into<i64>) -> EdgeKey {
    EdgeKey::new(node(from), "R", node(to), Value::Null).expect("edge key")
}

/// The key of the `LINK` relationship from one [`host`] to another.
pub fn link(from: i64, to: i64) -> EdgeKey {
    EdgeKey::new(host(from), "LINK", host(to), Value::Null).expect("edge key")
}

pub fn text(value: &str) -> Value {
    Value::String(value.to_owned())
}

pub fn props(pairs: &[(&str, Value)]) -> BTreeMap<String, Value> {
    let owned = |(name, value): &(&str, Value)| ((*name).to_owned(), value.clone());
    pairs.iter().map(owned).collect()
}

/// A node record with these properties and no secondary label.
pub fn record(pairs: &[(&str, Value)]) -> NodeRecord {
    labelled_record(&[], pairs)
}

pub fn labelled_record(secondary: &[&str], pairs: &[(&str, Value)]) -> NodeRecord {
    let labels = secondary.iter().map(|label| (*label).to_owned());
    NodeRecord::new(labels, props(pairs))
}

/// [`record`] for properties that are all integers.
pub fn int_record(pairs: &[(&str, i64)]) -> NodeRecord {
    let owned = |(name, value): &(&str, i64)| ((*name).to_owned(), Value::Int(*value));
    NodeRecord::new([], pairs.iter().map(owned).collect::<BTreeMap<_, _>>())
}

/// A node record whose one property is the integer `v`.
pub fn v_record(v: i64) -> NodeRecord {
    int_record(&[("v", v)])
}

/// A relationship record whose one property is the integer `w`.
pub fn w_record(w: i64) -> EdgeRecord {
    EdgeRecord::new(props(&[("w", Value::Int(w))]))
}

pub fn provenance() -> Provenance {
    Provenance {
        source: "hosts.csv".into(),
        extractor: "csv".into(),
        source_hash: "deadbeef".into(),
    }
}

/// Commit [`v_record`]`(v)` at [`node`]`(id)`.
#[track_caller]
pub fn commit_node(repo: &Repository, id: u8, v: i64, message: &str) -> Hash {
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(id), &v_record(v)).expect("put");
    tx.commit(message, &[], None).expect("commit")
}

/// Commit a `Host` node with a string key and no properties.
#[track_caller]
pub fn commit_host(repo: &Repository, key: &str) -> Hash {
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&named_node("Host", key), &record(&[]))
        .expect("put node");
    tx.commit(&format!("add {key}"), &[], None).expect("commit")
}

/// Do `ours` on `main` and `theirs` on a new branch, `other`, from the same
/// commit. `main` is checked out before and after.
#[track_caller]
pub fn diverge<O, T>(
    repo: &Repository,
    ours: impl FnOnce() -> O,
    theirs: impl FnOnce() -> T,
) -> (O, T) {
    repo.create_branch("other", None).expect("branch");
    let ours = ours();
    repo.checkout_branch("other").expect("checkout other");
    let theirs = theirs();
    repo.checkout_branch("main").expect("checkout main");
    (ours, theirs)
}

/// The manifest of the version `refspec` names.
#[track_caller]
pub fn manifest_at(repo: &Repository, refspec: &str) -> Manifest {
    repo.snapshot(refspec).expect("snapshot").manifest().clone()
}

/// [`manifest_at`], encoded.
#[track_caller]
pub fn manifest_bytes(repo: &Repository, refspec: &str) -> Vec<u8> {
    manifest_at(repo, refspec).encode()
}

#[track_caller]
pub fn workspace_manifest(repo: &Repository) -> Manifest {
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    snapshot.manifest().clone()
}

/// Create an annotated tag on `target` with git.
#[track_caller]
pub fn annotated_tag(repo: &Repository, name: &str, target: &Hash) {
    let message = "annotated tag";
    git(
        repo.store().common_dir(),
        &["tag", "-a", name, "-m", message, &target.to_hex()],
    );
}

/// Run `git` in `dir`, which must succeed, and return what it printed, trimmed.
/// The identity is fixed, so nothing depends on who runs the test.
#[track_caller]
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env("GIT_AUTHOR_NAME", "Code Dev")
        .env("GIT_AUTHOR_EMAIL", "dev@example.invalid")
        .env("GIT_COMMITTER_NAME", "Code Dev")
        .env("GIT_COMMITTER_EMAIL", "dev@example.invalid")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).expect("git prints UTF-8");
    text.trim().to_owned()
}
