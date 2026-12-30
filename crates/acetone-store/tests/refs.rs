//! RefStore contract tests: compare-and-swap semantics, hostile ref-name
//! rejection, and behaviour under concurrent writers.

mod common;

use acetone_store::{ChunkStore, CommitStore, GitStore, NewCommit, RefStore, StoreError};
use common::{git, new_store, repo_path};

const REF: &str = "refs/acetone/workspaces/default";

#[test]
fn read_absent_ref_is_none() {
    let (_dir, store) = new_store();
    assert!(store.read_ref(REF).expect("read_ref").is_none());
}

#[test]
fn named_head_pointer_reads_sets_and_peels_like_git_head() {
    // ADR-0050: the head plumbing takes the pointer ref name, so a co-tenant
    // graph can drive its own `refs/acetone/<graph>/HEAD` instead of git HEAD.
    let (_dir, store) = new_store();
    const PTR: &str = "refs/acetone/g/HEAD";
    const BRANCH: &str = "refs/heads/acetone/g/main";

    // The git HEAD fast path is unaffected: a fresh store's HEAD is the unborn
    // default branch (Some, not detached).
    assert!(
        store.read_head("HEAD").expect("read HEAD").is_some(),
        "git HEAD still reads via the fast path"
    );

    // Point the private pointer at an unborn branch: read_head returns the
    // branch name (like an unborn git HEAD), but there is no commit yet.
    store.set_head(PTR, BRANCH).expect("set head pointer");
    assert_eq!(
        store.read_head(PTR).expect("read pointer").as_deref(),
        Some(BRANCH),
        "the pointer's symbolic target is the current branch, even unborn"
    );
    assert!(
        store.head_commit_id(PTR).expect("peel unborn").is_none(),
        "an unborn pointer has no commit"
    );

    // Give the branch a commit: the pointer now peels to it, and still reads
    // its (now born) branch as the current branch.
    let commit = store
        .create_commit(&NewCommit::new(b"m", "s", "commit on the graph branch"))
        .expect("create_commit");
    store
        .write_ref(BRANCH, None, &commit)
        .expect("create branch");
    assert_eq!(
        store.read_head(PTR).expect("read pointer").as_deref(),
        Some(BRANCH),
        "a born branch is still the current branch"
    );
    assert_eq!(
        store.head_commit_id(PTR).expect("peel"),
        Some(commit),
        "the pointer follows its symref to the branch tip commit"
    );

    // An object-valued pointer (a detached graph head) reads as no branch,
    // mirroring a detached git HEAD.
    const DETACHED: &str = "refs/acetone/g/detached";
    store
        .write_ref(DETACHED, None, &commit)
        .expect("object-valued ref");
    assert!(
        store.read_head(DETACHED).expect("read detached").is_none(),
        "a detached (object-valued) pointer has no current branch"
    );

    // An absent pointer is simply no current branch, not an error.
    assert!(
        store
            .read_head("refs/acetone/absent/HEAD")
            .expect("read absent")
            .is_none()
    );

    // A pointer that is neither bare `HEAD` nor under `refs/` is rejected at the
    // validation door, not silently treated as absent.
    assert!(matches!(
        store.read_head("bogus-pointer"),
        Err(StoreError::InvalidRefName { .. })
    ));
    assert!(matches!(
        store.set_head("bogus-pointer", BRANCH),
        Err(StoreError::InvalidRefName { .. })
    ));
}

#[test]
fn create_update_read_round_trip() {
    let (_dir, store) = new_store();
    let v1 = store.put(b"v1").expect("put");
    let v2 = store.put(b"v2").expect("put");

    // Create: expected = None.
    store.write_ref(REF, None, &v1).expect("create");
    assert_eq!(store.read_ref(REF).expect("read"), Some(v1));

    // Update: expected = current.
    store.write_ref(REF, Some(&v1), &v2).expect("update");
    assert_eq!(store.read_ref(REF).expect("read"), Some(v2));
}

#[test]
fn create_fails_if_ref_exists() {
    let (_dir, store) = new_store();
    let v1 = store.put(b"v1").expect("put");
    let v2 = store.put(b"v2").expect("put");
    store.write_ref(REF, None, &v1).expect("create");
    match store.write_ref(REF, None, &v2) {
        Err(StoreError::CasFailed { name }) => assert_eq!(name, REF),
        other => panic!("expected CasFailed, got {other:?}"),
    }
    assert_eq!(store.read_ref(REF).expect("read"), Some(v1));
}

#[test]
fn create_fails_if_ref_exists_even_with_the_same_value() {
    // acetone-0ej: gix's MustNotExist treats a value-equal edit as a no-op
    // success. A create (expected = None) of a ref that already exists must
    // fail even when it already holds the same target — the caller relies on
    // the error to detect a lost create race.
    let (_dir, store) = new_store();
    let v1 = store.put(b"v1").expect("put");
    store.write_ref(REF, None, &v1).expect("create");
    match store.write_ref(REF, None, &v1) {
        Err(StoreError::CasFailed { name }) => assert_eq!(name, REF),
        other => panic!("expected CasFailed on a value-equal create, got {other:?}"),
    }
}

#[test]
fn stale_expected_value_is_rejected() {
    let (_dir, store) = new_store();
    let v1 = store.put(b"v1").expect("put");
    let v2 = store.put(b"v2").expect("put");
    let v3 = store.put(b"v3").expect("put");

    store.write_ref(REF, None, &v1).expect("create");
    store.write_ref(REF, Some(&v1), &v2).expect("update");

    // A writer still holding v1 must lose.
    match store.write_ref(REF, Some(&v1), &v3) {
        Err(StoreError::CasFailed { name }) => assert_eq!(name, REF),
        other => panic!("expected CasFailed, got {other:?}"),
    }
    assert_eq!(store.read_ref(REF).expect("read"), Some(v2));
}

#[test]
fn update_of_absent_ref_is_rejected() {
    let (_dir, store) = new_store();
    let v1 = store.put(b"v1").expect("put");
    match store.write_ref(REF, Some(&v1), &v1) {
        Err(StoreError::CasFailed { name }) => assert_eq!(name, REF),
        other => panic!("expected CasFailed, got {other:?}"),
    }
}

#[test]
fn concurrent_writer_simulation_two_handles() {
    // Two independent store handles on the same repository: the slower
    // writer's CAS must fail against the faster writer's update.
    let (dir, store_a) = new_store();
    let store_b = GitStore::open(&repo_path(&dir)).expect("open second handle");

    let v1 = store_a.put(b"v1").expect("put");
    let v2 = store_a.put(b"v2").expect("put");
    let v3 = store_b.put(b"v3").expect("put");

    store_a.write_ref(REF, None, &v1).expect("create");

    // Both handles read v1; A wins the race.
    let seen_by_b = store_b.read_ref(REF).expect("read").expect("present");
    store_a.write_ref(REF, Some(&v1), &v2).expect("A updates");
    match store_b.write_ref(REF, Some(&seen_by_b), &v3) {
        Err(StoreError::CasFailed { .. }) => {}
        other => panic!("expected CasFailed for stale writer, got {other:?}"),
    }
    assert_eq!(store_b.read_ref(REF).expect("read"), Some(v2));
}

#[test]
fn racing_creators_exactly_one_wins() {
    // N threads race to create the same ref, each with its own store
    // handle and its own target value. CAS create must admit exactly one.
    let (dir, setup) = new_store();
    let candidates: Vec<_> = (0..8u32)
        .map(|i| setup.put(format!("candidate-{i}").as_bytes()).expect("put"))
        .collect();
    drop(setup);
    let path = repo_path(&dir);

    let outcomes: Vec<Result<(), StoreError>> = std::thread::scope(|scope| {
        let handles: Vec<_> = candidates
            .iter()
            .map(|hash| {
                let path = path.clone();
                scope.spawn(move || {
                    let store = GitStore::open(&path).expect("open per-thread");
                    store.write_ref(REF, None, hash)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });

    let winners = outcomes.iter().filter(|o| o.is_ok()).count();
    assert_eq!(
        winners, 1,
        "exactly one racing creator must win: {outcomes:?}"
    );

    // The ref's final value is the winner's candidate.
    let store = GitStore::open(&path).expect("reopen");
    let final_value = store.read_ref(REF).expect("read").expect("present");
    let winner_index = outcomes.iter().position(|o| o.is_ok()).expect("a winner");
    assert_eq!(final_value, candidates[winner_index]);
}

#[test]
fn invalid_ref_names_are_rejected() {
    let (_dir, store) = new_store();
    let hash = store.put(b"x").expect("put");

    let hostile = [
        "",
        "foo",                           // not under refs/
        "HEAD",                          // valid for git, outside refs/
        "refs",                          // no component
        "refs/",                         // empty component
        "refs//x",                       // empty component
        "refs/acetone/../../etc/passwd", // path traversal
        "refs/acetone/.hidden",          // component starts with '.'
        "refs/acetone/x..y",             // double dot
        "refs/acetone/x.lock",           // reserved suffix
        "refs/acetone/x/",               // trailing slash
        "refs/acetone/x y",              // space
        "refs/acetone/x~1",              // revision syntax
        "refs/acetone/x^y",              // revision syntax
        "refs/acetone/x:y",              // refspec syntax
        "refs/acetone/x[y",              // pattern syntax
        "refs/acetone/x\\y",             // backslash
        "refs/acetone/x\u{7}y",          // control character
        "refs/acetone/@{upstream}",      // reflog syntax
        "refs/acetone/x.",               // trailing dot
    ];
    for name in hostile {
        match store.write_ref(name, None, &hash) {
            Err(StoreError::InvalidRefName { .. }) => {}
            other => panic!("expected InvalidRefName for {name:?}, got {other:?}"),
        }
        match store.read_ref(name) {
            Err(StoreError::InvalidRefName { .. }) => {}
            other => panic!("expected InvalidRefName for {name:?} on read, got {other:?}"),
        }
    }
}

#[test]
fn symbolic_ref_is_error_not_value() {
    // A hostile or foreign tool can plant a symbolic ref where acetone
    // expects a direct one; reading it must be a typed error, not a panic
    // or a bogus hash.
    let (dir, store) = new_store();
    let v1 = store.put(b"v1").expect("put");
    store
        .write_ref("refs/acetone/workspaces/real", None, &v1)
        .expect("create");
    git(
        &repo_path(&dir),
        &[
            "symbolic-ref",
            "refs/acetone/workspaces/default",
            "refs/acetone/workspaces/real",
        ],
    );
    match store.read_ref(REF) {
        Err(StoreError::SymbolicRef { name }) => assert_eq!(name, REF),
        other => panic!("expected SymbolicRef, got {other:?}"),
    }
}

#[test]
fn symbolic_refs_are_listed_separately_and_resolve() {
    // acetone-5lo: `list_refs` keeps its direct-refs-only contract (branch
    // listing must not double-list a branch through an alias), and
    // `list_symbolic_refs` + `resolve_symref` surface what it skips, so fsck
    // can walk symbolic workspaces/branches/tags instead of missing them.
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let v1 = store.put(b"v1").expect("put");
    store
        .write_ref("refs/acetone/workspaces/real", None, &v1)
        .expect("create");
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/acetone/workspaces/alias",
            "refs/acetone/workspaces/real",
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/acetone/workspaces/alias2",
            "refs/acetone/workspaces/alias",
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/acetone/workspaces/dangle",
            "refs/acetone/workspaces/nope",
        ],
    );

    // Direct listing is unchanged: only the direct ref appears.
    let direct = store
        .list_refs("refs/acetone/workspaces/")
        .expect("list_refs");
    assert_eq!(
        direct,
        vec![("refs/acetone/workspaces/real".to_owned(), v1)],
        "list_refs must keep listing only direct refs"
    );

    // The symbolic refs are enumerable, with their immediate targets, in
    // name order.
    let symbolic = store
        .list_symbolic_refs("refs/acetone/workspaces/")
        .expect("list_symbolic_refs");
    assert_eq!(
        symbolic,
        vec![
            (
                "refs/acetone/workspaces/alias".to_owned(),
                "refs/acetone/workspaces/real".to_owned()
            ),
            (
                "refs/acetone/workspaces/alias2".to_owned(),
                "refs/acetone/workspaces/alias".to_owned()
            ),
            (
                "refs/acetone/workspaces/dangle".to_owned(),
                "refs/acetone/workspaces/nope".to_owned()
            ),
        ]
    );

    // Resolution follows chains of any (bounded) length to the object.
    assert_eq!(
        store
            .resolve_symref("refs/acetone/workspaces/alias")
            .expect("resolve"),
        Some(v1)
    );
    assert_eq!(
        store
            .resolve_symref("refs/acetone/workspaces/alias2")
            .expect("resolve chain"),
        Some(v1)
    );
    // A direct ref resolves to its own target (identity on non-symrefs).
    assert_eq!(
        store
            .resolve_symref("refs/acetone/workspaces/real")
            .expect("resolve direct"),
        Some(v1)
    );
    // A dangling symref and an absent ref both resolve to nothing.
    assert_eq!(
        store
            .resolve_symref("refs/acetone/workspaces/dangle")
            .expect("resolve dangling"),
        None
    );
    assert_eq!(
        store
            .resolve_symref("refs/acetone/workspaces/absent")
            .expect("resolve absent"),
        None
    );
}

#[test]
fn symbolic_ref_cycle_is_a_typed_error_not_a_hang() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    git(
        &repo,
        &["symbolic-ref", "refs/heads/cyc-a", "refs/heads/cyc-b"],
    );
    git(
        &repo,
        &["symbolic-ref", "refs/heads/cyc-b", "refs/heads/cyc-a"],
    );
    match store.resolve_symref("refs/heads/cyc-a") {
        Err(StoreError::Corrupt { .. }) => {}
        other => panic!("expected Corrupt for a symref cycle, got {other:?}"),
    }
}

// --- Batched atomic ref swings (acetone-ejj) ------------------------------

/// Store a small blob to use as a ref target.
fn blob(store: &GitStore, data: &[u8]) -> acetone_store::Hash {
    store.put(data).expect("put blob")
}

#[test]
fn write_refs_atomic_swings_all_refs_together() {
    use acetone_store::RefSwing;
    let (_dir, store) = new_store();
    let a = blob(&store, b"a");
    let b = blob(&store, b"b");
    store.write_ref("refs/heads/one", None, &a).expect("one");
    store.write_ref("refs/heads/two", None, &a).expect("two");

    store
        .write_refs_atomic(&[
            RefSwing {
                name: "refs/heads/one".into(),
                expected: Some(a),
                new: b,
            },
            RefSwing {
                name: "refs/heads/two".into(),
                expected: Some(a),
                new: b,
            },
            // A create in the same batch.
            RefSwing {
                name: "refs/heads/three".into(),
                expected: None,
                new: b,
            },
        ])
        .expect("batched swing");

    assert_eq!(store.read_ref("refs/heads/one").expect("read"), Some(b));
    assert_eq!(store.read_ref("refs/heads/two").expect("read"), Some(b));
    assert_eq!(store.read_ref("refs/heads/three").expect("read"), Some(b));

    // An empty batch is a no-op.
    store.write_refs_atomic(&[]).expect("empty batch");
}

#[test]
fn write_refs_atomic_moves_nothing_when_a_precondition_fails() {
    use acetone_store::RefSwing;
    let (_dir, store) = new_store();
    let a = blob(&store, b"a");
    let b = blob(&store, b"b");
    let c = blob(&store, b"c");
    store.write_ref("refs/heads/one", None, &a).expect("one");
    store.write_ref("refs/heads/two", None, &b).expect("two");

    // `two`'s expectation is stale: the whole batch must fail and NEITHER
    // ref may move — all-or-nothing.
    match store.write_refs_atomic(&[
        RefSwing {
            name: "refs/heads/one".into(),
            expected: Some(a),
            new: c,
        },
        RefSwing {
            name: "refs/heads/two".into(),
            expected: Some(a), // actually holds b
            new: c,
        },
    ]) {
        Err(StoreError::CasFailed { name }) => assert_eq!(name, "refs/heads/two"),
        other => panic!("expected CasFailed, got {other:?}"),
    }
    assert_eq!(store.read_ref("refs/heads/one").expect("read"), Some(a));
    assert_eq!(store.read_ref("refs/heads/two").expect("read"), Some(b));
}

#[test]
fn write_refs_atomic_names_the_absent_ref_that_should_exist() {
    use acetone_store::RefSwing;
    let (_dir, store) = new_store();
    let a = blob(&store, b"a");
    let b = blob(&store, b"b");
    store.write_ref("refs/heads/one", None, &a).expect("one");

    let swing = |name: &str| RefSwing {
        name: name.into(),
        expected: Some(a),
        new: b,
    };
    match store.write_refs_atomic(&[swing("refs/heads/one"), swing("refs/heads/gone")]) {
        Err(StoreError::CasFailed { name }) => assert_eq!(name, "refs/heads/gone"),
        other => panic!("expected CasFailed, got {other:?}"),
    }
    assert_eq!(store.read_ref("refs/heads/one").expect("read"), Some(a));
}

#[test]
fn a_damaged_ref_file_is_not_repeated_in_full_in_the_error() {
    let (dir, store) = new_store();
    std::fs::write(
        repo_path(&dir).join("refs/heads/damaged"),
        "x".repeat(1 << 20),
    )
    .expect("ref file");

    let message = store
        .read_ref("refs/heads/damaged")
        .expect_err("not a ref")
        .to_string();
    assert!(message.len() < 4096, "{} bytes", message.len());
    assert!(message.contains("refs/heads/damaged"), "{message}");
}

#[test]
fn a_ref_that_cannot_be_locked_is_a_backend_error_that_gives_the_reason() {
    // Another process holds `one`'s own lock file: trouble, not a lost
    // compare-and-swap, and the message must say what is in the way rather
    // than only that the edit failed.
    let (dir, store) = new_store();
    let a = blob(&store, b"a");
    let b = blob(&store, b"b");
    store.write_ref("refs/heads/one", None, &a).expect("one");
    std::fs::write(repo_path(&dir).join("refs/heads/one.lock"), b"").expect("lock file");

    let error = store
        .write_ref("refs/heads/one", Some(&a), &b)
        .expect_err("the ref is locked");
    assert!(matches!(error, StoreError::Backend { .. }), "{error:?}");
    let message = error.to_string();
    assert!(message.contains("one.lock"), "{message}");
    assert_eq!(store.read_ref("refs/heads/one").expect("read"), Some(a));
}

#[test]
fn write_refs_atomic_create_fails_when_the_ref_exists_even_value_equal() {
    use acetone_store::RefSwing;
    let (_dir, store) = new_store();
    let a = blob(&store, b"a");
    store.write_ref("refs/heads/one", None, &a).expect("one");

    // Creating `one` again — even at the value it already holds — must fail
    // (the create-CAS contract), and the other create must not be applied.
    match store.write_refs_atomic(&[
        RefSwing {
            name: "refs/heads/new".into(),
            expected: None,
            new: a,
        },
        RefSwing {
            name: "refs/heads/one".into(),
            expected: None,
            new: a,
        },
    ]) {
        Err(StoreError::CasFailed { name }) => assert_eq!(name, "refs/heads/one"),
        other => panic!("expected CasFailed, got {other:?}"),
    }
    assert!(store.read_ref("refs/heads/new").expect("read").is_none());
}

#[test]
fn write_refs_atomic_rejects_invalid_names_before_taking_locks() {
    use acetone_store::RefSwing;
    let (_dir, store) = new_store();
    let a = blob(&store, b"a");
    match store.write_refs_atomic(&[RefSwing {
        name: "HEAD".into(), // not under refs/
        expected: None,
        new: a,
    }]) {
        Err(StoreError::InvalidRefName { .. }) => {}
        other => panic!("expected InvalidRefName, got {other:?}"),
    }
}

/// `any_worktree_has_ref` sees a per-worktree ref that exists ONLY in a
/// linked worktree, from the main worktree's store handle — the gix proxy
/// direction (acetone-zavr.9; PR #289 review F4 pinned this against gix
/// upgrades; the main-from-linked direction is pinned at the graph level).
#[test]
fn any_worktree_has_ref_sees_a_linked_worktrees_private_ref() {
    let (dir, store) = new_store();
    let path = repo_path(&dir);
    const WT_REF: &str = "refs/worktree/acetone/workspace";

    // A commit so `git worktree add` has a committish.
    let value = store.put(b"payload").expect("put");
    let commit = store
        .create_commit(&NewCommit::new(b"m", "readme", "seed"))
        .expect("commit");
    git(&path, &["update-ref", "refs/heads/main", &commit.to_hex()]);

    // Absent everywhere: false.
    assert!(!store.any_worktree_has_ref(&[WT_REF]).expect("scan"));

    // Written ONLY in a linked worktree (via that worktree's own store).
    let wt = dir.path().join("wt");
    git(
        &path,
        &[
            "worktree",
            "add",
            "--detach",
            wt.to_str().unwrap(),
            &commit.to_hex(),
        ],
    );
    let wt_store = GitStore::open(&wt).expect("open worktree store");
    wt_store
        .write_ref(WT_REF, None, &value)
        .expect("write per-worktree ref");

    // The MAIN store handle sees it through the proxy scan…
    assert!(
        store.any_worktree_has_ref(&[WT_REF]).expect("scan"),
        "the proxy arm must see a linked worktree's private ref"
    );
    // …even after the checkout directory is deleted (the admin dir holds
    // the refs; a stale worktree must not blind or break the scan).
    std::fs::remove_dir_all(&wt).expect("delete checkout");
    assert!(
        store
            .any_worktree_has_ref(&[WT_REF])
            .expect("scan survives"),
        "a deleted checkout neither errors nor hides the ref"
    );
}

/// A branch that is itself a symbolic ref is refused, not taken for unborn:
/// an unborn branch may be written from nothing, over the real one's history.
#[test]
fn a_head_on_a_symbolic_branch_is_not_unborn() {
    let (dir, store) = new_store();
    let path = dir.path().join("repo.git");
    let value = store
        .create_commit(&NewCommit::new(b"m", "readme", "seed"))
        .expect("commit");
    store
        .write_ref("refs/heads/real", None, &value)
        .expect("write");
    git(&path, &["symbolic-ref", "HEAD", "refs/heads/real"]);
    assert_eq!(store.head_commit_id("HEAD").expect("head"), Some(value));
    git(
        &path,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/real"],
    );
    git(&path, &["symbolic-ref", "HEAD", "refs/heads/alias"]);
    assert!(store.head_commit_id("HEAD").is_err());
    git(&path, &["symbolic-ref", "HEAD", "refs/heads/unborn"]);
    assert_eq!(store.head_commit_id("HEAD").expect("head"), None);
}
