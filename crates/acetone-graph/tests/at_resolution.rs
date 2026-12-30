//! Integration tests for refspec resolution (`Repository::resolve_commit`,
//! acetone-lqq): tag short names resolve like branch short names, annotated
//! tags peel to their target commit, and the form of a refspec decides what
//! it means before any ref is looked up (ADR-0085): a full hash, `HEAD` and
//! `refs/…` each mean one thing, and a short name that is both a tag and a
//! branch is refused as ambiguous.

use std::path::Path;

use acetone_graph::GraphError;
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;
use acetone_prolly::Hash;
use acetone_store::{CommitStore, NewCommit, RefStore, StoreError};

fn init_repo(dir: &Path) -> Repository {
    Repository::init(&dir.join("graph.git"), InitOptions::default()).expect("init")
}

fn node(label: &str, key: &str) -> NodeKey {
    NodeKey::new(label, vec![Value::String(key.to_owned())]).expect("valid")
}

/// Insert one node and commit; returns the new head commit.
fn commit_one(repo: &Repository, key: &str) -> Hash {
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node("Host", key), &NodeRecord::new([], Default::default()))
        .expect("put node");
    tx.commit(&format!("add {key}"), &[], None).expect("commit");
    repo.head_commit().expect("head").expect("a commit")
}

/// Create an annotated tag `name` on `target` (a commit or tag object hash)
/// with the system git binary (tests may shell out to git; library code
/// never does).
fn git_tag_annotated(repo: &Repository, name: &str, target: &Hash) {
    let git_dir = repo.store().common_dir().to_owned();
    let status = std::process::Command::new("git")
        .args(["-c", "user.name=at-test", "-c", "user.email=at@test"])
        .arg("-C")
        .arg(&git_dir)
        .args(["tag", "-a", name, "-m", "annotated tag"])
        .arg(target.to_hex())
        .status()
        .expect("run git tag");
    assert!(status.success(), "git tag -a failed");
}

/// The tag object hash a tag ref points at.
fn tag_object(repo: &Repository, name: &str) -> Hash {
    repo.store()
        .read_ref(&format!("refs/tags/{name}"))
        .expect("read tag ref")
        .expect("tag ref present")
}

#[test]
fn a_lightweight_tag_short_name_resolves_to_its_commit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let head = commit_one(&repo, "a");

    repo.store()
        .write_ref("refs/tags/v1", None, &head)
        .expect("tag ref");
    assert_eq!(
        repo.resolve_commit("v1").expect("short tag name"),
        head,
        "a lightweight tag must resolve by its short name"
    );
    // The full path keeps working.
    assert_eq!(
        repo.resolve_commit("refs/tags/v1").expect("full path"),
        head
    );
}

#[test]
fn an_annotated_tag_peels_to_its_target_commit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let head = commit_one(&repo, "a");

    git_tag_annotated(&repo, "v2", &head);
    assert_ne!(
        tag_object(&repo, "v2"),
        head,
        "an annotated tag ref names a tag object, not the commit"
    );
    // Short name: expanded to refs/tags/v2 AND peeled to the commit.
    assert_eq!(repo.resolve_commit("v2").expect("short annotated"), head);
    // Full path: the originally reported failure — must peel, not error
    // with "object … is a tag, expected a commit".
    assert_eq!(
        repo.resolve_commit("refs/tags/v2").expect("full annotated"),
        head
    );
}

#[test]
fn a_nested_annotated_tag_chain_peels_all_the_way_down() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let head = commit_one(&repo, "a");

    git_tag_annotated(&repo, "inner", &head);
    let inner = tag_object(&repo, "inner");
    git_tag_annotated(&repo, "outer", &inner);
    assert_eq!(repo.resolve_commit("outer").expect("nested"), head);
}

#[test]
fn a_name_that_is_both_tag_and_branch_is_refused() {
    // Git warns and takes the tag; acetone refuses (ADR-0085). The full ref
    // paths keep both reachable.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let first = commit_one(&repo, "a");
    repo.create_branch("release", None).expect("branch");
    let second = commit_one(&repo, "b");
    repo.store()
        .write_ref("refs/tags/release", None, &second)
        .expect("tag ref");

    match repo.resolve_commit("release") {
        Err(GraphError::AmbiguousRefspec {
            refspec,
            tag,
            branch,
        }) => {
            assert_eq!(refspec, "release");
            assert_eq!(tag, "refs/tags/release");
            assert_eq!(branch, "refs/heads/release");
        }
        other => panic!("a name that is both must be refused: {other:?}"),
    }
    assert_eq!(
        repo.resolve_commit("refs/heads/release")
            .expect("branch path"),
        first,
        "the branch stays reachable by its full ref path"
    );
    assert_eq!(
        repo.resolve_commit("refs/tags/release").expect("tag path"),
        second
    );
}

#[test]
fn a_hex_address_of_a_tag_object_resolves_to_its_commit() {
    // `--at <hash-of-annotated-tag-object>` peels too, as git does.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let head = commit_one(&repo, "a");
    git_tag_annotated(&repo, "v3", &head);
    let tag = tag_object(&repo, "v3");

    assert_eq!(repo.resolve_commit(&tag.to_hex()).expect("hex tag"), head);
}

#[test]
fn an_over_deep_tag_chain_is_a_typed_error_not_a_panic() {
    // A chain deeper than the peel cap must surface as a typed corrupt-store
    // error — never a panic, and never a silent fall-through to some other
    // resolution arm.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let head = commit_one(&repo, "a");

    git_tag_annotated(&repo, "chain-0", &head);
    let mut prev = tag_object(&repo, "chain-0");
    // MAX_TAG_PEEL_DEPTH is 32: 33 tag objects in a row exceed it.
    for i in 1..33 {
        let name = format!("chain-{i}");
        git_tag_annotated(&repo, &name, &prev);
        prev = tag_object(&repo, &name);
    }

    let err = repo.resolve_commit("chain-32").expect_err("too deep");
    assert!(
        matches!(err, GraphError::Store(StoreError::Corrupt { .. })),
        "expected a typed corrupt-chain error, got {err:?}"
    );
}

#[test]
fn branch_short_names_and_absent_names_are_unchanged() {
    // The pre-existing arms still hold: a branch short name resolves, and a
    // name that is nothing at all is an UnresolvedRefspec.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let head = commit_one(&repo, "a");

    assert_eq!(repo.resolve_commit("main").expect("branch"), head);
    let err = repo.resolve_commit("no-such-name").expect_err("absent");
    assert!(
        matches!(err, GraphError::UnresolvedRefspec { ref refspec } if refspec == "no-such-name"),
        "expected UnresolvedRefspec, got {err:?}"
    );
}

/// Git ancestry syntax (acetone-bvq): `~N` walks first parents, `^N` picks
/// a merge's N-th parent, `HEAD` names the current head, and operators
/// chain left-to-right — making spec §5.2's `acetone.diff('main~1', …)`
/// example real.
#[test]
fn ancestry_refspecs_walk_the_commit_graph() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let c1 = commit_one(&repo, "a");
    let c2 = commit_one(&repo, "b");
    let c3 = commit_one(&repo, "c");

    // ~N is the N-th first-parent ancestor; bare ~ is ~1; ~0 is identity.
    assert_eq!(repo.resolve_commit("main~1").expect("~1"), c2);
    assert_eq!(repo.resolve_commit("main~2").expect("~2"), c1);
    assert_eq!(repo.resolve_commit("main~").expect("bare ~"), c2);
    assert_eq!(repo.resolve_commit("main~0").expect("~0"), c3);

    // ^ on a linear commit is the first parent; operators chain.
    assert_eq!(repo.resolve_commit("main^").expect("^"), c2);
    assert_eq!(repo.resolve_commit("main^^").expect("^^"), c1);
    assert_eq!(repo.resolve_commit("main~1^").expect("~1^"), c1);

    // HEAD names the current head, and takes suffixes.
    assert_eq!(repo.resolve_commit("HEAD").expect("HEAD"), c3);
    assert_eq!(repo.resolve_commit("HEAD^").expect("HEAD^"), c2);

    // A hex base takes suffixes too.
    let hex = format!("{}~1", c3.to_hex());
    assert_eq!(repo.resolve_commit(&hex).expect("hex~1"), c2);

    // Walking past the root is an unresolved refspec naming the input.
    match repo.resolve_commit("main~99") {
        Err(GraphError::UnresolvedRefspec { refspec }) => {
            assert_eq!(refspec, "main~99");
        }
        other => panic!("over-deep ancestry must refuse: {other:?}"),
    }
    // As is a parent a commit does not have.
    match repo.resolve_commit("main^2") {
        Err(GraphError::UnresolvedRefspec { .. }) => {}
        other => panic!("^2 on a single-parent commit must refuse: {other:?}"),
    }
}

/// `^2` picks a merge commit's second parent (theirs), as git does.
#[test]
fn caret_two_names_a_merges_second_parent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let base = commit_one(&repo, "base");
    repo.create_branch("other", Some(&base.to_hex()))
        .expect("branch");
    repo.checkout_branch("other").expect("checkout");
    let theirs = commit_one(&repo, "theirs");
    repo.checkout_branch("main").expect("checkout main");
    let ours = commit_one(&repo, "ours");
    match repo.merge("other", "merge other").expect("merge") {
        acetone_graph::merge::MergeOutcome::Merged(_) => {}
        other => panic!("expected a merge commit: {other:?}"),
    }

    assert_eq!(repo.resolve_commit("main^1").expect("^1"), ours);
    assert_eq!(repo.resolve_commit("main^2").expect("^2"), theirs);
    // ^0 is the merge commit itself.
    assert_eq!(
        repo.resolve_commit("main^0").expect("^0"),
        repo.head_commit().expect("head").expect("commit")
    );
}

/// Hostile suffixes — multibyte characters in the operator position,
/// trailing garbage, huge counts — are refused typed, never a panic
/// (params.at hands this parser untrusted peer data).
#[test]
fn hostile_ancestry_suffixes_refuse_without_panicking() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    // TWO commits, so a leading `~`/`^` walk SUCCEEDS and the parser
    // genuinely reaches the hostile character on its next iteration — with
    // one parentless commit the walk fails first and the multibyte inputs
    // never touch the slice (PR #284 review F1: the single-commit version
    // of this test passed against the panicking code).
    commit_one(&repo, "a");
    commit_one(&repo, "b");

    for hostile in [
        "main~٣x",                   // multibyte in the operator position (panicked pre-fix)
        "main~0٣x",                  // ~0 identity first: reaches iteration 2 in any repo
        "main~é",                    // multibyte immediately after ~
        "main~1x",                   // trailing garbage after digits
        "main~+1",                   // sign is not a digit
        "main~99999999999999999999", // usize overflow
        "~1",                        // empty base
        "^",                         // empty base, bare operator
        "main~^~^~^99",
    ] {
        match repo.resolve_commit(hostile) {
            Err(GraphError::UnresolvedRefspec { .. }) => {}
            other => panic!("{hostile:?} must refuse typed: {other:?}"),
        }
    }
}

/// A full hash is that commit, `HEAD` and `@` are the current head, and
/// `refs/…` is that exact path, whatever refs exist (ADR-0085). The refs are
/// written through the store, as plain git or an earlier acetone would have.
#[test]
fn the_form_of_a_refspec_decides_its_meaning_before_any_ref() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let first = commit_one(&repo, "a");
    let second = commit_one(&repo, "b");
    let head = commit_one(&repo, "c");

    for prefix in ["refs/tags/", "refs/heads/"] {
        let named_as_hash = format!("{prefix}{}", first.to_hex());
        for full in [
            named_as_hash.as_str(),
            &format!("{prefix}HEAD"),
            &format!("{prefix}@"),
            &format!("{prefix}refs/heads/absent"),
        ] {
            repo.store().write_ref(full, None, &second).expect("ref");
            // Each stays reachable by its full path.
            assert_eq!(repo.resolve_commit(full).expect(full), second);
        }
    }
    assert_eq!(repo.resolve_commit(&first.to_hex()).expect("hash"), first);
    assert_eq!(
        repo.resolve_commit(&format!("{}~1", second.to_hex()))
            .expect("hash~1"),
        first
    );
    assert_eq!(repo.resolve_commit("HEAD").expect("HEAD"), head);
    assert_eq!(repo.resolve_commit("@").expect("@"), head);
    assert_eq!(repo.resolve_commit("HEAD~1").expect("HEAD~1"), second);
    assert_eq!(repo.resolve_commit("@^^").expect("@^^"), first);
    assert!(matches!(
        repo.resolve_commit("refs/heads/absent"),
        Err(GraphError::UnresolvedRefspec { .. })
    ));
}

/// A full hash that names nothing here does not fall back to a ref of that
/// name.
#[test]
fn an_absent_hash_is_unresolved_even_when_a_ref_has_its_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let head = commit_one(&repo, "a");
    for absent in ["0".repeat(40), "A".repeat(40), "b".repeat(64)] {
        repo.store()
            .write_ref(&format!("refs/tags/{absent}"), None, &head)
            .expect("ref");
        match repo.resolve_commit(&absent) {
            Err(GraphError::UnresolvedRefspec { refspec }) => assert_eq!(refspec, absent),
            other => panic!("{absent} must not resolve: {other:?}"),
        }
    }
}

#[test]
fn head_is_unresolved_on_an_unborn_branch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    for word in ["HEAD", "@"] {
        assert!(matches!(
            repo.resolve_commit(word),
            Err(GraphError::UnresolvedRefspec { .. })
        ));
    }
}

/// An ambiguous name is refused with its suffix too, and through a merge.
#[test]
fn an_ambiguous_name_is_refused_wherever_a_refspec_is_taken() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    commit_one(&repo, "a");
    commit_one(&repo, "b");
    repo.create_branch("both", None).expect("branch");
    repo.create_tag("both", None, None).expect("tag");

    assert!(matches!(
        repo.resolve_commit("both~1"),
        Err(GraphError::AmbiguousRefspec { .. })
    ));
    assert!(matches!(
        repo.merge("both", "m"),
        Err(GraphError::AmbiguousRefspec { .. })
    ));
}

#[test]
fn new_branches_and_tags_refuse_names_that_mean_something_else() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let head = commit_one(&repo, "a");
    let hash = head.to_hex();
    for name in [
        hash.as_str(),
        &"0".repeat(40),
        &"F".repeat(64),
        "HEAD",
        "@",
        "MERGE_HEAD",
        "-x",
        "--delete",
        "refs/heads/x",
    ] {
        match repo.create_branch(name, None) {
            Err(GraphError::ReservedName { kind: "branch", .. }) => {}
            other => panic!("branch {name:?}: {other:?}"),
        }
        match repo.create_tag(name, None, None) {
            Err(GraphError::ReservedName { kind: "tag", .. }) => {}
            other => panic!("tag {name:?}: {other:?}"),
        }
    }
    assert_eq!(repo.branches().expect("branches").len(), 1);
    assert_eq!(repo.tags().expect("tags"), vec![]);
}

#[test]
fn a_name_beneath_or_above_an_existing_one_is_a_typed_conflict() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    commit_one(&repo, "a");
    repo.create_branch("x", None).expect("x");
    repo.create_branch("deep/er", None).expect("deep/er");
    repo.create_tag("t/u", None, None).expect("t/u");
    for (name, taken) in [("x/y", "x"), ("deep", "deep/er")] {
        match repo.create_branch(name, None) {
            Err(GraphError::NameConflict { existing, .. }) => assert_eq!(existing, taken),
            other => panic!("{name}: {other:?}"),
        }
    }
    assert!(matches!(
        repo.create_tag("t", None, None),
        Err(GraphError::NameConflict { kind: "tag", .. })
    ));
    // Branches and tags are separate namespaces.
    repo.create_tag("x/y", None, None).expect("tag x/y");
}

/// A ref that already has a refused name keeps working by its short name
/// where the command takes a branch or tag name, and can be renamed.
#[test]
fn an_existing_ref_with_a_refused_name_can_be_renamed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let first = commit_one(&repo, "a");
    commit_one(&repo, "b");
    for name in ["HEAD", "-x", &first.to_hex()] {
        let old = format!("refs/heads/{name}");
        repo.store().write_ref(&old, None, &first).expect("ref");
        assert!(matches!(
            repo.create_branch(name, None),
            Err(GraphError::BranchExists { .. })
        ));
        assert_eq!(
            repo.create_branch("renamed", Some(&old)).expect("new"),
            first
        );
        repo.checkout_branch(name).expect("checkout by short name");
        repo.checkout_branch("renamed").expect("checkout");
        assert_eq!(repo.delete_branch(name).expect("delete old"), first);
        repo.checkout_branch("main").expect("back");
        repo.delete_branch("renamed").expect("tidy");
    }
}

/// acetone-rrbj.7: what a short hash means comes after every other reading.
#[test]
fn a_short_hash_resolves_after_names() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let first = commit_one(&repo, "a");
    let second = commit_one(&repo, "b");
    let short = second.to_hex()[..12].to_owned();
    assert_eq!(repo.resolve_commit(&short).expect("short"), second);
    assert_eq!(
        repo.resolve_commit(&format!("{short}~1")).expect("parent"),
        first
    );
    // A branch of that name wins, and so does a tag.
    repo.create_branch(&short, Some(&first.to_hex()))
        .expect("branch");
    assert_eq!(repo.resolve_commit(&short).expect("branch"), first);
    repo.delete_branch(&short).expect("delete");
    repo.create_tag(&short, Some(&first.to_hex()), None)
        .expect("tag");
    assert_eq!(repo.resolve_commit(&short).expect("tag"), first);
}

#[test]
fn a_short_hash_of_two_commits_is_ambiguous() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(dir.path());
    let mut seen = std::collections::HashMap::new();
    // Four digits are 65,536 values, so a few hundred commits hold a pair.
    let (one, two) = (0..)
        .find_map(|n: u32| {
            let message = format!("commit {n}");
            let commit = repo
                .store()
                .create_commit(&NewCommit::new(b"manifest", "", &message))
                .expect("commit");
            seen.insert(commit.to_hex()[..4].to_owned(), commit)
                .map(|earlier| (earlier, commit))
        })
        .expect("a pair");
    let prefix = &one.to_hex()[..4];
    for refspec in [prefix.to_owned(), format!("{prefix}~0")] {
        let error = repo.resolve_commit(&refspec).expect_err("ambiguous");
        let GraphError::AmbiguousHash {
            prefix: given,
            commits,
        } = &error
        else {
            panic!("{error:?}");
        };
        assert_eq!(given, prefix);
        let mut both = [one, two];
        both.sort();
        assert_eq!(*commits, both);
        let text = error.to_string();
        assert!(
            text.contains(&one.to_hex()) && text.contains(&two.to_hex()),
            "{text}"
        );
    }
    let longer = (5..)
        .map(|digits| one.to_hex()[..digits].to_owned())
        .find(|prefix| !two.to_hex().starts_with(prefix))
        .expect("they differ");
    assert_eq!(repo.resolve_commit(&longer).expect("one"), one);
}
