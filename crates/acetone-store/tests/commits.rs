//! CommitStore contract tests: create/read round trip including trailers,
//! parent chains and chunk anchors, input validation, and corrupt-object
//! handling (every decode failure must be a typed error, never a panic).

mod common;

use acetone_store::{
    AnchorCache, ChunkStore, CommitStore, GitStore, Hash, Identity, NewCommit, RefStore,
    RewriteCommit, Signature, StoreError,
};
use common::{git, git_stdin, new_capped_store, new_store, repo_path};

fn trailer(token: &str, value: &str) -> (String, String) {
    (token.to_owned(), value.to_owned())
}

#[test]
fn commit_round_trip_with_trailers() {
    let (_dir, store) = new_store();
    let manifest = b"format: acetone-v0\nnodes: 0000\n".as_slice();
    let trailers = vec![
        trailer("Acetone-Source", "s3://bucket/dump.csv"),
        trailer("Acetone-Extractor", "csv-import 1.2.0"),
        trailer("Acetone-Source-Hash", "deadbeef"),
    ];
    let mut new = NewCommit::new(
        manifest,
        "# Import\n\n42 nodes.\n",
        "import: initial load\n\nLoaded the initial dataset.",
    );
    new.trailers = &trailers;
    let id = store.create_commit(&new).expect("create_commit");

    let commit = store
        .read_commit(&id)
        .expect("read_commit")
        .expect("present");
    assert_eq!(commit.id, id);
    assert_eq!(commit.manifest.as_ref(), manifest);
    assert!(commit.parents.is_empty());
    assert!(commit.message.starts_with("import: initial load"));
    assert!(commit.message.contains("Loaded the initial dataset."));
    assert_eq!(commit.trailers, trailers);
}

#[test]
fn commit_round_trip_without_trailers() {
    let (_dir, store) = new_store();
    let id = store
        .create_commit(&NewCommit::new(b"m", "s", "plain commit"))
        .expect("create_commit");
    let commit = store.read_commit(&id).expect("read").expect("present");
    assert_eq!(commit.message.trim_end(), "plain commit");
    assert!(commit.trailers.is_empty());
}

#[test]
fn parent_chain_round_trips() {
    let (_dir, store) = new_store();
    let commit_with = |message, parents: &[Hash]| {
        let mut new = NewCommit::new(b"m", "s", message);
        new.parents = parents;
        store.create_commit(&new)
    };
    let c1 = commit_with("one", &[]).expect("c1");
    let c2 = commit_with("two", &[c1]).expect("c2");
    let c3 = commit_with("merge", &[c2, c1]).expect("c3");

    assert_eq!(
        store
            .read_commit(&c2)
            .expect("read")
            .expect("present")
            .parents,
        vec![c1]
    );
    assert_eq!(
        store
            .read_commit(&c3)
            .expect("read")
            .expect("present")
            .parents,
        vec![c2, c1],
        "parent order must be preserved"
    );
}

#[test]
fn anchored_commit_round_trips_and_reads_ignore_the_anchor_tree() {
    let (dir, store) = new_store();
    let chunks: Vec<Hash> = (0..300u32)
        .map(|i| store.put(format!("chunk-{i}").as_bytes()).expect("put"))
        .collect();
    let manifest = b"manifest referencing chunks by content".as_slice();
    let mut new = NewCommit::new(manifest, "summary", "anchored commit");
    new.anchors = &chunks;
    let id = store.create_commit(&new).expect("create_commit");

    // The commit names every chunk.
    let listed = git(
        &repo_path(&dir),
        &[
            "ls-tree",
            "-r",
            "--format=%(objectname)",
            &format!("{id}:.acetone/chunks"),
        ],
    );
    let mut listed: Vec<&str> = listed.lines().collect();
    listed.sort_unstable();
    let mut expected: Vec<String> = chunks.iter().map(Hash::to_hex).collect();
    expected.sort_unstable();
    assert_eq!(listed, expected);

    // read_commit returns exactly the same view as for an unanchored
    // commit: the chunks/ tree is a reachability artefact, not payload.
    let commit = store.read_commit(&id).expect("read").expect("present");
    assert_eq!(commit.manifest.as_ref(), manifest);
    assert!(commit.parents.is_empty());
}

#[test]
fn commit_and_workspace_trees_namespace_machine_entries_under_acetone() {
    // ADR-0023: the manifest and chunk-anchor tree live under a reserved
    // `.acetone/` directory; `README.md` stays at the commit-tree root so
    // hosting UIs auto-render it. Entry order is git-canonical.
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let chunks: Vec<Hash> = (0..3u32)
        .map(|i| store.put(format!("chunk-{i}").as_bytes()).expect("put"))
        .collect();
    let manifest = b"manifest referencing chunks".as_slice();
    let mut new = NewCommit::new(manifest, "# summary\n", "commit");
    new.anchors = &chunks;
    let id = store.create_commit(&new).expect("create_commit");

    // Commit-tree root: `.acetone/` (a directory) then `README.md`.
    let root = git(
        &repo,
        &["ls-tree", "--name-only", &format!("{id}^{{tree}}")],
    );
    let root_names: Vec<&str> = root.lines().collect();
    assert_eq!(root_names, vec![".acetone", "README.md"]);

    // `.acetone/` holds the chunk-anchor tree then the manifest blob.
    let inner = git(
        &repo,
        &["ls-tree", "--name-only", &format!("{id}:.acetone")],
    );
    let inner_names: Vec<&str> = inner.lines().collect();
    assert_eq!(inner_names, vec!["chunks", "manifest"]);

    // Round-trip still resolves the manifest through the reserved directory.
    let commit = store.read_commit(&id).expect("read").expect("present");
    assert_eq!(commit.manifest.as_ref(), manifest);

    // The workspace tree uses the same `.acetone/` shape (no root README) and
    // resolves the manifest the same way.
    let ws_tree = store
        .write_workspace_tree(manifest, &chunks)
        .expect("workspace tree");
    let ws_root = git(&repo, &["ls-tree", "--name-only", &ws_tree.to_hex()]);
    assert_eq!(ws_root.lines().collect::<Vec<_>>(), vec![".acetone"]);
    let ws_inner = git(
        &repo,
        &[
            "ls-tree",
            "--name-only",
            &format!("{}:.acetone", ws_tree.to_hex()),
        ],
    );
    assert_eq!(
        ws_inner.lines().collect::<Vec<_>>(),
        vec!["chunks", "manifest"]
    );
    let manifest_hash = store
        .workspace_manifest_hash(&ws_tree)
        .expect("workspace manifest hash");
    assert_eq!(
        store
            .get(&manifest_hash)
            .expect("get")
            .expect("present")
            .as_ref(),
        manifest
    );
}

#[test]
fn read_commit_exposes_author_and_committer() {
    // Faithful history rewrite (acetone-hsg) needs the stored identities and
    // timestamps, so read_commit must surface them.
    let (_dir, store) = new_store();
    let mut new = NewCommit::new(b"m", "s", "authored");
    new.author = Signature {
        name: "Ada Lovelace".into(),
        email: "ada@example.com".into(),
    };
    let id = store.create_commit(&new).expect("create");
    let commit = store.read_commit(&id).expect("read").expect("present");
    // The author is the caller's; the committer stays acetone's neutral
    // identity (acetone-gid). Both share one clock reading (UTC, offset 0).
    assert_eq!(commit.author.name, "Ada Lovelace");
    assert_eq!(commit.author.email, "ada@example.com");
    let neutral = Signature::default();
    assert_eq!(commit.committer.name, neutral.name);
    assert_eq!(commit.committer.email, neutral.email);
    assert_eq!(commit.committer.time_seconds, commit.author.time_seconds);
    assert_eq!(commit.author.time_offset_seconds, 0);
    assert!(commit.author.time_seconds > 0, "a real epoch timestamp");
}

#[test]
fn an_injected_committer_is_refused_like_an_author() {
    let (_dir, store) = new_store();
    let mut new = NewCommit::new(b"m", "s", "msg");
    new.committer = Signature {
        name: "x".into(),
        email: "a@b>\ncommitter forged <f@f".into(),
    };
    assert!(matches!(
        store.create_commit(&new),
        Err(StoreError::InvalidSignature { .. })
    ));
}

#[test]
fn signature_parse_accepts_git_author_form() {
    let sig = Signature::parse("  Ada Lovelace <ada@example.com> ").expect("parses");
    assert_eq!(sig.name, "Ada Lovelace");
    assert_eq!(sig.email, "ada@example.com");
    // git permits an empty email.
    let sig = Signature::parse("Ada <>").expect("empty email");
    assert_eq!(sig.email, "");
}

#[test]
fn signature_parse_refuses_malformed_and_injected_identities() {
    for text in [
        "",
        "Ada",
        "Ada ada@example.com",
        "Ada <ada@example.com",
        "<ada@example.com>",
        "   <ada@example.com>",
        "Ada <ada@example.com> trailing",
        "Ada <a@b>\ncommitter Eve <eve@x>",
        "Ada <a@b\n>",
        "Ada <a<b>",
        "Ad\u{7}a <a@b>",
    ] {
        match Signature::parse(text) {
            Err(StoreError::InvalidSignature { .. }) => {}
            other => panic!("expected InvalidSignature for {text:?}, got {other:?}"),
        }
    }
}

#[test]
fn signature_validate_matches_the_write_path() {
    // validate() is the same rule create_commit applies: anything it refuses
    // the write refuses too, and vice versa.
    let (_dir, store) = new_store();
    for sig in [
        Signature::default(),
        Signature {
            name: "ok".into(),
            email: "".into(),
        },
        Signature {
            name: " ".into(),
            email: "a@b".into(),
        },
        Signature {
            name: "ok".into(),
            email: "a@b>".into(),
        },
        Signature {
            name: "o\tk".into(),
            email: "a@b".into(),
        },
    ] {
        let mut new = NewCommit::new(b"m", "s", "msg");
        new.author = sig.clone();
        assert_eq!(
            sig.validate().is_ok(),
            store.create_commit(&new).is_ok(),
            "{sig:?}"
        );
    }
}

#[test]
fn rewrite_commit_preserves_identity_message_and_changes_the_tree() {
    // The migrate primitive: a transformed manifest with preserved authorship,
    // timestamps (incl. a non-UTC offset) and message written verbatim.
    let (_dir, store) = new_store();
    let author = Identity {
        name: "Grace Hopper".into(),
        email: "grace@example.com".into(),
        time_seconds: 1_000_000_000,
        time_offset_seconds: -5 * 3600, // UTC-5, a real non-zero offset
    };
    let committer = Identity {
        name: "acetone migrate".into(),
        email: "migrate@acetone.invalid".into(),
        time_seconds: 1_700_000_000,
        time_offset_seconds: 90 * 60, // UTC+1:30
    };
    let message = "subject line\n\nbody paragraph.\n\nAcetone-Source: s3://x\n";
    let mut spec = RewriteCommit::new(
        b"new-manifest-bytes",
        "new summary",
        message,
        &author,
        &committer,
    );
    let parent = store
        .create_commit(&NewCommit::new(b"p", "s", "parent"))
        .expect("parent");
    let parents = [parent];
    spec.parents = &parents;

    let id = store.rewrite_commit(&spec).expect("rewrite");
    let commit = store.read_commit(&id).expect("read").expect("present");

    // Transformed manifest is in the tree; identities and timestamps preserved
    // exactly; parents preserved; message stored verbatim (trailer parsed).
    assert_eq!(commit.manifest.as_ref(), b"new-manifest-bytes");
    assert_eq!(commit.author, author);
    assert_eq!(commit.committer, committer);
    assert_eq!(commit.parents, vec![parent]);
    assert!(commit.message.starts_with("subject line"));
    assert_eq!(
        commit.trailers,
        vec![("Acetone-Source".to_owned(), "s3://x".to_owned())]
    );

    // The commit is git-valid and the summary rendered at the tree root.
    let repo = repo_path(&_dir);
    git(&repo, &["fsck", "--strict"]);
}

#[test]
fn rewrite_commit_rejects_empty_message() {
    let (_dir, store) = new_store();
    let id = Identity {
        name: "x".into(),
        email: "x@example.com".into(),
        time_seconds: 1,
        time_offset_seconds: 0,
    };
    let spec = RewriteCommit::new(b"m", "s", "   \n", &id, &id);
    assert!(matches!(
        store.rewrite_commit(&spec),
        Err(StoreError::Corrupt { .. })
    ));
}

#[test]
fn anchors_are_deduplicated_and_order_insensitive() {
    // The anchor tree is derived data: the same anchor *set* must produce
    // the same commit tree regardless of input order or duplicates.
    let (dir, store) = new_store();
    let chunks: Vec<Hash> = (0..50u32)
        .map(|i| store.put(format!("chunk-{i}").as_bytes()).expect("put"))
        .collect();
    let mut reversed_with_dups: Vec<Hash> = chunks.iter().rev().copied().collect();
    reversed_with_dups.extend_from_slice(&chunks[..10]);

    let commit_with = |anchors: &[Hash]| {
        let mut new = NewCommit::new(b"m", "s", "anchored");
        new.anchors = anchors;
        store.create_commit(&new).expect("create_commit")
    };
    let a = commit_with(&chunks);
    let b = commit_with(&reversed_with_dups);
    // Commits may differ (timestamps), but their trees must be identical.
    let tree_a = git(&repo_path(&dir), &["rev-parse", &format!("{a}^{{tree}}")]);
    let tree_b = git(&repo_path(&dir), &["rev-parse", &format!("{b}^{{tree}}")]);
    assert_eq!(tree_a, tree_b);
}

#[test]
fn anchoring_a_missing_object_is_rejected() {
    let (_dir, store) = new_store();
    let absent = Hash::from_hex("0123456789abcdef0123456789abcdef01234567").expect("hash");
    let anchors = [absent];
    let mut new = NewCommit::new(b"m", "s", "msg");
    new.anchors = &anchors;
    match store.create_commit(&new) {
        Err(StoreError::InvalidAnchor { hash, .. }) => assert_eq!(hash, absent),
        other => panic!("expected InvalidAnchor, got {other:?}"),
    }
}

#[test]
fn anchoring_a_non_blob_is_rejected() {
    let (dir, store) = new_store();
    let tree_hex = git_stdin(&repo_path(&dir), &["mktree"], b"");
    let tree_hash = Hash::from_hex(tree_hex.trim()).expect("hash");
    let anchors = [tree_hash];
    let mut new = NewCommit::new(b"m", "s", "msg");
    new.anchors = &anchors;
    match store.create_commit(&new) {
        Err(StoreError::InvalidAnchor { hash, .. }) => assert_eq!(hash, tree_hash),
        other => panic!("expected InvalidAnchor, got {other:?}"),
    }
}

#[test]
fn create_commit_is_idempotent_apart_from_time() {
    // Two commits with identical inputs may differ only through the
    // timestamp: they share one tree.
    let (dir, store) = new_store();
    let new = NewCommit::new(b"same manifest", "same summary", "same message");
    let c1 = store.create_commit(&new).expect("c1");
    let c2 = store.create_commit(&new).expect("c2");
    let tree = |id: Hash| git(&repo_path(&dir), &["rev-parse", &format!("{id}^{{tree}}")]);
    assert_eq!(tree(c1), tree(c2));
}

#[test]
fn read_absent_commit_is_none() {
    let (_dir, store) = new_store();
    let absent = Hash::from_hex("0123456789abcdef0123456789abcdef01234567").expect("hash");
    assert!(store.read_commit(&absent).expect("read").is_none());
}

#[test]
fn invalid_trailers_are_rejected() {
    let (_dir, store) = new_store();
    let bad = [
        trailer("", "value"),
        trailer("Has Space", "value"),
        trailer("Has:Colon", "value"),
        trailer("-leading-dash", "value"),
        trailer("Token", ""),
        trailer("Token", "multi\nline"),
        trailer("Token", " padded "),
        trailer("Token", "control\u{7}char"),
    ];
    for pair in bad {
        let trailers = vec![pair.clone()];
        let mut new = NewCommit::new(b"m", "s", "msg");
        new.trailers = &trailers;
        match store.create_commit(&new) {
            Err(StoreError::InvalidTrailer { .. }) => {}
            other => panic!("expected InvalidTrailer for {pair:?}, got {other:?}"),
        }
    }
}

#[test]
fn empty_message_is_rejected() {
    let (_dir, store) = new_store();
    for message in ["", "   \n\n"] {
        let result = store.create_commit(&NewCommit::new(b"m", "s", message));
        assert!(
            matches!(result, Err(StoreError::EmptyMessage)),
            "{result:?}"
        );
    }
}

#[test]
fn invalid_signatures_are_rejected() {
    let (_dir, store) = new_store();
    let bad = [
        Signature {
            name: "".into(),
            email: "a@b".into(),
        },
        Signature {
            name: "evil <injector>".into(),
            email: "a@b".into(),
        },
        Signature {
            name: "ok".into(),
            email: "a@b>\n<forged".into(),
        },
    ];
    for sig in bad {
        let mut new = NewCommit::new(b"m", "s", "msg");
        new.author = sig.clone();
        match store.create_commit(&new) {
            Err(StoreError::InvalidSignature { .. }) => {}
            other => panic!("expected InvalidSignature for {sig:?}, got {other:?}"),
        }
    }
}

#[test]
fn oversized_manifest_is_rejected_on_create() {
    let (_dir, store) = new_capped_store(1024);
    let manifest = vec![0u8; 2048];
    let result = store.create_commit(&NewCommit::new(&manifest, "s", "msg"));
    assert!(matches!(result, Err(StoreError::ObjectTooLarge { .. })));
}

#[test]
fn read_commit_on_blob_is_wrong_kind_error() {
    let (_dir, store) = new_store();
    let blob = store
        .put(b"garbage bytes where a commit is expected")
        .expect("put");
    match store.read_commit(&blob) {
        Err(StoreError::WrongObjectKind { expected, .. }) => assert_eq!(expected, "commit"),
        other => panic!("expected WrongObjectKind, got {other:?}"),
    }
}

#[test]
fn syntactically_broken_commit_object_is_error_not_panic() {
    // `hash-object --literally` lets us store an object of type commit
    // whose payload is garbage — exactly what a hostile repository can
    // contain. Decoding must fail cleanly.
    let (dir, store) = new_store();
    let hex = git_stdin(
        &repo_path(&dir),
        &[
            "hash-object",
            "-w",
            "-t",
            "commit",
            "--literally",
            "--stdin",
        ],
        b"this is not a commit at all\n",
    );
    let hash = Hash::from_hex(hex.trim()).expect("hash");
    match store.read_commit(&hash) {
        Err(StoreError::Corrupt { context, .. }) => assert_eq!(context, "commit object"),
        other => panic!("expected Corrupt, got {other:?}"),
    }
}

#[test]
fn commit_whose_tree_lacks_manifest_is_corrupt() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    // An empty tree, then a real commit over it — valid git, invalid acetone.
    let tree = git_stdin(&repo, &["mktree"], b"");
    let commit = git_stdin(
        &repo,
        &["commit-tree", tree.trim(), "-m", "no manifest here"],
        b"",
    );
    let hash = Hash::from_hex(commit.trim()).expect("hash");
    match store.read_commit(&hash) {
        Err(StoreError::Corrupt { context, reason }) => {
            assert_eq!(context, "commit tree");
            // No `.acetone/` directory at all (ADR-0023).
            assert!(reason.contains(".acetone"), "reason: {reason}");
        }
        other => panic!("expected Corrupt, got {other:?}"),
    }
}

#[test]
fn commit_with_missing_manifest_blob_is_corrupt() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    // A `.acetone/manifest` entry pointing at an object that does not exist.
    let bogus = "0123456789abcdef0123456789abcdef01234567";
    let acetone = git_stdin(
        &repo,
        &["mktree", "--missing"],
        format!("100644 blob {bogus}\tmanifest\n").as_bytes(),
    );
    let tree = git_stdin(
        &repo,
        &["mktree"],
        format!("040000 tree {a}\t.acetone\n", a = acetone.trim()).as_bytes(),
    );
    let commit = git_stdin(
        &repo,
        &["commit-tree", tree.trim(), "-m", "dangling manifest"],
        b"",
    );
    let hash = Hash::from_hex(commit.trim()).expect("hash");
    match store.read_commit(&hash) {
        Err(StoreError::Corrupt { context, .. }) => assert_eq!(context, "commit manifest"),
        other => panic!("expected Corrupt, got {other:?}"),
    }
}

#[test]
fn readers_ignore_unknown_tree_entries() {
    // Forward compatibility: a future version may add entries at the commit
    // tree root *or* within `.acetone/` (ADR-0023); today's reader must not
    // choke on them, and must still find `.acetone/manifest`.
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let manifest = b"manifest bytes".as_slice();
    let manifest_hex = git_stdin(&repo, &["hash-object", "-w", "--stdin"], manifest);
    let extra_hex = git_stdin(&repo, &["hash-object", "-w", "--stdin"], b"from the future");
    let extra = extra_hex.trim();
    // `.acetone/` with unknown siblings around the manifest ("aa" < "manifest"
    // < "zz").
    let acetone = git_stdin(
        &repo,
        &["mktree"],
        format!(
            "100644 blob {extra}\taa-inner-extra\n100644 blob {m}\tmanifest\n100644 blob {extra}\tzz-inner-extra\n",
            m = manifest_hex.trim(),
        )
        .as_bytes(),
    );
    // Root with unknown siblings around `.acetone/` (".acetone" < "future" <
    // "zz").
    let tree = git_stdin(
        &repo,
        &["mktree"],
        format!(
            "040000 tree {a}\t.acetone\n100644 blob {extra}\tfuture-metadata\n100644 blob {extra}\tzz-trailing-entry\n",
            a = acetone.trim(),
        )
        .as_bytes(),
    );
    let commit = git_stdin(
        &repo,
        &["commit-tree", tree.trim(), "-m", "commit from the future"],
        b"",
    );
    let hash = Hash::from_hex(commit.trim()).expect("hash");
    let read = store.read_commit(&hash).expect("read").expect("present");
    assert_eq!(read.manifest.as_ref(), manifest);
}

#[test]
fn oversized_manifest_in_hostile_commit_is_rejected_on_read() {
    // A commit created under a permissive cap, read under a strict one:
    // the manifest blob's size must be checked before materialisation.
    let (dir, writer) = new_store();
    let manifest = vec![0u8; 512 * 1024];
    let id = writer
        .create_commit(&NewCommit::new(&manifest, "s", "big manifest"))
        .expect("create");
    drop(writer);

    let capped =
        GitStore::open_with(&repo_path(&dir), common::capped_options(4096)).expect("open capped");
    assert!(matches!(
        capped.read_commit(&id),
        Err(StoreError::ObjectTooLarge { .. })
    ));
}

#[test]
fn peel_tag_follows_annotated_tags_to_the_commit() {
    // acetone-8t3: the tag-object read path. An annotated tag peels to its
    // target commit; a nested tag (tag of a tag) peels all the way; a
    // non-tag object peels to itself (git `^{}` identity semantics); an
    // absent id also peels to itself — the caller reads the result and gets
    // ordinary absence handling.
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let commit = store
        .create_commit(&NewCommit::new(b"manifest", "s", "tagged"))
        .expect("create commit");

    git(
        &repo,
        &["tag", "-a", "inner", "-m", "annotated", &commit.to_hex()],
    );
    let inner = store
        .read_ref("refs/tags/inner")
        .expect("read tag ref")
        .expect("tag ref present");
    assert_ne!(inner, commit, "an annotated tag ref names a tag object");
    assert_eq!(store.peel_tag(&inner).expect("peel"), commit);

    // Nesting: tag the tag object itself; peeling still reaches the commit.
    git(
        &repo,
        &["tag", "-a", "outer", "-m", "nested", &inner.to_hex()],
    );
    let outer = store
        .read_ref("refs/tags/outer")
        .expect("read tag ref")
        .expect("tag ref present");
    assert_eq!(store.peel_tag(&outer).expect("peel nested"), commit);

    // Identity on a non-tag object.
    assert_eq!(store.peel_tag(&commit).expect("peel commit"), commit);

    // Identity on an absent id.
    let absent = Hash::from_hex("0123456789abcdef0123456789abcdef01234567").expect("hash");
    assert_eq!(store.peel_tag(&absent).expect("peel absent"), absent);
}

/// acetone-2ck.11: `workspace_anchors` reports the anchor SHAPE — and an
/// object that is neither blob nor tree (here a commit) is corrupt, never
/// silently anchorless.
#[test]
fn workspace_anchors_distinguishes_shapes_and_rejects_commits() {
    use acetone_store::WorkspaceAnchors;
    let (_dir, store) = new_store();
    let manifest = b"not really a manifest, shape is what matters";
    // Bare blob: pre-huo.
    let blob = store.put(manifest).expect("put");
    assert!(matches!(
        store.workspace_anchors(&blob).expect("blob shape"),
        WorkspaceAnchors::PreHuoBlob
    ));
    // Anchored tree: the huo shape, carrying its chunk set.
    let anchors = vec![blob];
    let tree = store
        .write_workspace_tree(manifest, &anchors)
        .expect("workspace tree");
    match store.workspace_anchors(&tree).expect("tree shape") {
        WorkspaceAnchors::Anchored(set) => {
            assert!(set.contains(&blob), "anchored set names the chunk")
        }
        other => panic!("expected Anchored, got {other:?}"),
    }
    // A commit object behind a workspace ref is corrupt — loud, not
    // silently anchorless.
    let commit = store
        .create_commit(&NewCommit::new(manifest, "s", "not a workspace"))
        .expect("commit");
    assert!(matches!(
        store.workspace_anchors(&commit),
        Err(StoreError::Corrupt { .. })
    ));
}

/// A workspace tree whose `.acetone` has no `chunks/` entry is its own
/// shape — nonconforming, not "pre-huo" (PR #217 review finding 2): real
/// writers always anchor, so the two need distinct diagnoses.
#[test]
fn workspace_tree_without_chunks_entry_is_tree_unanchored() {
    use acetone_store::WorkspaceAnchors;
    let (_dir, store) = new_store();
    // write_workspace_tree omits the chunks/ entry when there are no
    // anchors — the only way this shape arises from acetone itself.
    let tree = store
        .write_workspace_tree(b"manifest bytes", &[])
        .expect("workspace tree");
    assert!(matches!(
        store.workspace_anchors(&tree).expect("shape"),
        WorkspaceAnchors::TreeUnanchored
    ));
}

/// Changing an anchor tree gives the tree that building it afresh gives, and
/// refuses to work on one that does not hold what is to go.
#[test]
fn a_changed_anchor_tree_equals_one_built_afresh() {
    let (_dir, store) = new_store();
    let chunks: Vec<Hash> = (0..600u32)
        .map(|n| store.put(&n.to_be_bytes()).expect("put"))
        .collect();
    let build = |chunks: &[Hash]| store.write_anchor_tree(chunks).expect("build");
    let base = build(&chunks[..400]).expect("anchors");

    let change = |removed: &[Hash], added: &[Hash]| {
        store
            .change_anchor_tree(base, removed, added)
            .expect("change")
    };
    assert_eq!(change(&[], &[]), Some(base));
    assert_eq!(change(&[], &chunks[400..]), build(&chunks));
    assert_eq!(change(&chunks[..399], &[]), build(&chunks[399..400]));
    assert_eq!(
        change(&chunks[..100], &chunks[300..500]),
        build(&chunks[100..500])
    );
    // Nothing left, or something to remove that is not there.
    assert_eq!(change(&chunks[..400], &[]), None);
    assert_eq!(change(&chunks[399..401], &[]), None);

    // What is added must be a chunk in the store.
    let absent = Hash::from_hex(&"ab".repeat(20)).expect("hash");
    let tree = store.write_workspace_tree(b"m", &chunks).expect("tree");
    for bad in [absent, tree] {
        assert!(matches!(
            store.change_anchor_tree(base, &[], &[bad]),
            Err(StoreError::InvalidAnchor { .. })
        ));
    }

    // And back from a version.
    let (_, found) = store
        .version_anchors(&tree)
        .expect("read")
        .expect("anchors");
    assert_eq!(Some(found), build(&chunks));
    assert_eq!(store.version_anchors(&chunks[0]).expect("read"), None);
}

/// A walk over history passes one cache, so a part of the anchor tree that two
/// commits share is read once. Removing it in between shows that.
#[test]
fn commits_that_share_anchors_share_the_reads() {
    let (dir, store) = new_store();
    let shared = store.put(b"shared chunk").expect("put");
    let mut commits = Vec::new();
    for body in ["one", "two"] {
        let own = store.put(body.as_bytes()).expect("put");
        let mut anchors = [shared, own];
        anchors.sort();
        let mut new = NewCommit::new(body.as_bytes(), "s", body);
        new.anchors = &anchors;
        commits.push((store.create_commit(&new).expect("commit"), anchors));
    }
    let mut cache = AnchorCache::default();
    let read = |id: &Hash, cache: &mut AnchorCache| -> Result<Vec<Hash>, StoreError> {
        let set = store.commit_anchors(id, cache)?.expect("anchors");
        let mut hashes: Vec<Hash> = set.iter().collect();
        hashes.sort();
        Ok(hashes)
    };
    assert_eq!(read(&commits[0].0, &mut cache).expect("read"), commits[0].1);

    let hex = shared.to_hex();
    let repo = repo_path(&dir);
    let at = format!("{}:.acetone/chunks/{}", commits[0].0.to_hex(), &hex[..2]);
    let shard = git(&repo, &["rev-parse", &at]);
    let shard = shard.trim();
    let object = repo.join("objects").join(&shard[..2]).join(&shard[2..]);
    std::fs::remove_file(object).expect("remove shard");

    assert_eq!(read(&commits[1].0, &mut cache).expect("read"), commits[1].1);
    read(&commits[1].0, &mut AnchorCache::default()).expect_err("not in a new cache");
}
