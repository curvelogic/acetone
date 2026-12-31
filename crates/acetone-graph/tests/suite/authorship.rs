//! Caller-supplied authorship through the library (acetone-gid, ADR-0079):
//! `Transaction::commit`, `Repository::merge_with_author` and
//! `Repository::create_tag_with_tagger` stamp the given identity, the
//! committer stays acetone's neutral signature, `None` means the neutral
//! signature (the library never reads an ambient identity), and an identity
//! git cannot store faithfully is refused with a typed error before
//! anything is written.

use std::collections::BTreeMap;

use crate::common::{diverge, init, node, v_record};
use acetone_graph::GraphError;
use acetone_graph::merge::MergeOutcome;
use acetone_graph::repo::Repository;
use acetone_model::records::NodeRecord;
use acetone_store::{CommitStore, Hash, RefStore, Signature, StoreError};

/// The neutral identity, spelt out: `Signature::default()` would agree with a
/// library that took it from its surroundings.
const NEUTRAL: (&str, &str) = ("acetone", "acetone@acetone.invalid");

fn commit_node(repo: &Repository, id: u8, author: Option<Signature>) -> Hash {
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(id), &v_record(1)).expect("put");
    tx.commit(&format!("add {id}"), &[], author)
        .expect("commit")
}

fn ada() -> Signature {
    Signature {
        name: "Ada Lovelace".into(),
        email: "ada@example.com".into(),
    }
}

/// The header-injection attempt each surface must refuse: a `>` and a
/// newline would let the email forge a further object header.
fn forged() -> Signature {
    Signature {
        name: "Eve".into(),
        email: "eve@example.com>\ncommitter Mallory <m@example.com".into(),
    }
}

fn assert_neutral_committer(repo: &Repository, id: &Hash) {
    let commit = repo.store().read_commit(id).expect("read").expect("commit");
    assert_eq!(commit.committer.name, NEUTRAL.0);
    assert_eq!(commit.committer.email, NEUTRAL.1);
}

#[test]
fn commit_records_the_caller_author_and_a_neutral_committer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let id = commit_node(&repo, 1, Some(ada()));
    let commit = repo
        .store()
        .read_commit(&id)
        .expect("read")
        .expect("commit");
    assert_eq!(commit.author.name, "Ada Lovelace");
    assert_eq!(commit.author.email, "ada@example.com");
    assert_neutral_committer(&repo, &id);
}

#[test]
fn commit_without_an_author_is_neutral() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let id = commit_node(&repo, 1, None);
    let commit = repo
        .store()
        .read_commit(&id)
        .expect("read")
        .expect("commit");
    assert_eq!(commit.author.name, NEUTRAL.0);
    assert_eq!(commit.author.email, NEUTRAL.1);
    assert_neutral_committer(&repo, &id);
}

/// The library never reads an ambient identity. The two tests that expect the
/// neutral signature run again in a process whose environment and git
/// configuration name someone else.
#[test]
fn an_ambient_identity_is_never_read() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = dir.path().join("gitconfig");
    std::fs::write(
        &config,
        "[user]\n\tname = Ambient\n\temail = ambient@example.com\n",
    )
    .expect("write");
    let mut child = std::process::Command::new(std::env::current_exe().expect("this binary"));
    child
        .args(["--exact", "--test-threads=1"])
        .arg("authorship::commit_without_an_author_is_neutral")
        .arg("authorship::plain_merge_stays_neutral")
        .env("GIT_CONFIG_GLOBAL", &config);
    for who in ["GIT_AUTHOR", "GIT_COMMITTER"] {
        child
            .env(format!("{who}_NAME"), "Ambient")
            .env(format!("{who}_EMAIL"), "ambient@example.com");
    }
    let out = child.output().expect("run");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("2 passed"), "both tests ran: {text}");
}

#[test]
fn commit_refuses_an_injected_author_before_applying_anything() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let head = commit_node(&repo, 1, None);
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(2), &NodeRecord::new([], BTreeMap::new()))
        .expect("put");
    let err = tx.commit("evil", &[], Some(forged())).expect_err("refused");
    assert!(
        matches!(err, GraphError::Store(StoreError::InvalidSignature { .. })),
        "{err:?}"
    );
    assert_eq!(repo.head_commit().expect("head"), Some(head));
    assert!(
        !repo.is_dirty().expect("dirty"),
        "staged writes not applied"
    );
}

/// main and `other` diverge from a common base, so merging `other` into
/// main is a clean three-way merge that writes a merge commit.
fn diverged(repo: &Repository) {
    commit_node(repo, 1, None);
    diverge(
        repo,
        || commit_node(repo, 2, None),
        || commit_node(repo, 3, None),
    );
}

#[test]
fn clean_merge_commit_records_the_caller_author() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    diverged(&repo);
    let merged = match repo
        .merge_with_author("other", "merge other", Some(ada()))
        .expect("merge")
    {
        MergeOutcome::Merged(h) => h,
        other => panic!("expected Merged, got {other:?}"),
    };
    let commit = repo
        .store()
        .read_commit(&merged)
        .expect("read")
        .expect("commit");
    assert_eq!(commit.parents.len(), 2);
    assert_eq!(commit.author.name, "Ada Lovelace");
    assert_eq!(commit.author.email, "ada@example.com");
    assert_neutral_committer(&repo, &merged);
}

#[test]
fn plain_merge_stays_neutral() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    diverged(&repo);
    let MergeOutcome::Merged(merged) = repo.merge("other", "m").expect("merge") else {
        panic!("expected Merged");
    };
    let commit = repo.store().read_commit(&merged).expect("r").expect("c");
    assert_eq!(commit.author.name, NEUTRAL.0);
}

#[test]
fn merge_refuses_an_injected_author_before_merging() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    diverged(&repo);
    let head = repo.head_commit().expect("head");
    let err = repo
        .merge_with_author("other", "m", Some(forged()))
        .expect_err("refused");
    assert!(
        matches!(err, GraphError::Store(StoreError::InvalidSignature { .. })),
        "{err:?}"
    );
    assert_eq!(repo.head_commit().expect("head"), head);
    assert!(repo.merge_head().expect("merge head").is_none());
}

#[test]
fn annotated_tag_records_the_caller_tagger() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    commit_node(&repo, 1, None);
    repo.create_tag_with_tagger("v1", None, Some("audited"), Some(ada()))
        .expect("tag");
    let tag_id = repo
        .store()
        .read_ref("refs/tags/v1")
        .expect("read")
        .expect("tag ref");
    let tag = repo.store().read_tag(&tag_id).expect("read").expect("tag");
    let tagger = tag.tagger.expect("tagger");
    assert_eq!(tagger.name, "Ada Lovelace");
    assert_eq!(tagger.email, "ada@example.com");
}

#[test]
fn tag_refuses_an_injected_tagger_and_writes_no_ref() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    commit_node(&repo, 1, None);
    let err = repo
        .create_tag_with_tagger("v1", None, None, Some(forged()))
        .expect_err("refused");
    assert!(
        matches!(err, GraphError::Store(StoreError::InvalidSignature { .. })),
        "{err:?}"
    );
    assert!(
        repo.store()
            .read_ref("refs/tags/v1")
            .expect("read")
            .is_none()
    );
}

/// An extractor that must never be pulled: reaching it means the import got
/// past the up-front author check.
struct NeverPulled;

impl acetone_graph::import::SourceExtractor for NeverPulled {
    fn name(&self) -> &str {
        "never"
    }
    fn next_record(
        &mut self,
    ) -> Result<Option<acetone_graph::import::ImportRecord>, acetone_graph::import::ImportError>
    {
        panic!("the source was pulled before the author was validated")
    }
}

#[test]
fn import_refuses_an_injected_author_before_pulling_or_branching() {
    use acetone_graph::import::{ImportOptions, Provenance};
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let head = commit_node(&repo, 1, None);
    let branches_before = repo.branches().expect("branches");
    let opts = ImportOptions {
        branch: Some("imported".into()),
        message: None,
        provenance: Provenance {
            source: "test".into(),
            extractor: "never".into(),
            source_hash: "00".into(),
        },
        author: Some(forged()),
        batch_size: None,
        schema: Vec::new(),
        autodeclare: false,
    };
    let err = acetone_graph::import::run(&repo, &mut NeverPulled, opts).expect_err("refused");
    assert!(
        matches!(err, GraphError::Store(StoreError::InvalidSignature { .. })),
        "{err:?}"
    );
    assert_eq!(repo.head_commit().expect("head"), Some(head));
    assert_eq!(
        repo.branches().expect("branches"),
        branches_before,
        "no branch made"
    );
    assert!(!repo.is_dirty().expect("dirty"), "nothing staged");
}
