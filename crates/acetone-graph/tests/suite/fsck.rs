//! Integration tests for `fsck` (spec §7, ADR-0012): over real bare git
//! repositories, a healthy graph verifies clean and every class of damage
//! — missing chunk, physically and logically corrupt chunk, garbage
//! manifest, non-commit ref, asymmetric edge maps — produces the right
//! finding, distinctly and named, never a panic.

use std::fs;
use std::path::{Path, PathBuf};

use crate::common::{annotated_tag, init, map_chunks, named_node, record};
use acetone_graph::fsck::{self, FindingKind, MapId, Origin, Severity};
use acetone_graph::repo::Repository;
use acetone_graph::{GraphError, Rechunk, rewrite_history};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::manifest::{LabelMap, MapRoot};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_prolly::{BatchOp, ChunkParams, Hash, apply_batch, empty, reachable_chunks};
use acetone_store::{ChunkStore, CommitStore, NewCommit, RefStore};

const WORKTREE_WORKSPACE_REF_NAME: &str = "refs/worktree/acetone/workspace";

/// Write `manifest` behind `refname` the way a real save does: as a (huo)
/// workspace TREE anchoring every reachable chunk — so fsck's workspace
/// anchor-completeness check (acetone-2ck.11) sees a healthy workspace.
fn write_anchored_workspace(
    repo: &Repository,
    manifest: &acetone_model::manifest::Manifest,
    refname: &str,
) {
    let store = repo.store();
    let anchors: Vec<Hash> = map_chunks(repo, manifest).into_iter().collect();
    let tree = store
        .write_workspace_tree(&manifest.encode(), &anchors)
        .expect("workspace tree");
    // The per-worktree workspace ref already exists (init writes it), so
    // take the unconditional path a save uses; branch-style refs are new.
    if refname == WORKTREE_WORKSPACE_REF_NAME {
        store.overwrite_ref(refname, &tree).expect("overwrite ref");
    } else {
        store.write_ref(refname, None, &tree).expect("ref");
    }
}

/// Insert `n` nodes and commit, so the `nodes` map is a genuine multi-level
/// tree with interior nodes and leaves to damage.
fn commit_many_nodes(repo: &Repository, n: usize) {
    let mut tx = repo.begin_write().expect("begin");
    for i in 0..n {
        tx.put_node(
            &named_node("Host", &format!("h{i:08}")),
            &NodeRecord::new([], Default::default()),
        )
        .expect("put node");
    }
    tx.commit("populate", &[], None).expect("commit");
}

/// Path of the loose object for `hash` in a bare repository.
fn loose_object_path(repo: &Repository, hash: &Hash) -> PathBuf {
    let hex = hash.to_hex();
    repo.store()
        .common_dir()
        .join("objects")
        .join(&hex[..2])
        .join(&hex[2..])
}

/// A reachable chunk of the `nodes` map that is not the map root, so
/// damaging it exercises a descent rather than the root itself.
fn a_non_root_nodes_chunk(repo: &Repository) -> Hash {
    let manifest = repo.workspace_manifest().expect("manifest");
    let root = manifest.nodes.to_root(manifest.chunk_params).expect("root");
    let chunks = reachable_chunks(repo.store(), &root).expect("reachable");
    *chunks
        .iter()
        .find(|h| **h != root.hash())
        .expect("nodes map must be multi-level for this test")
}

#[test]
fn empty_repository_is_clean() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report.is_clean(),
        "fresh repo has findings: {:?}",
        report.findings
    );
}

#[test]
fn populated_and_committed_repository_is_clean() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    commit_many_nodes(&repo, 2500);
    // Add uncommitted work too, so the workspace differs from HEAD and both
    // versions are exercised.
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(
        &named_node("Host", "extra"),
        &NodeRecord::new([], Default::default()),
    )
    .expect("put");
    tx.save().expect("save");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report.is_clean(),
        "healthy repo reported findings: {:?}",
        report.findings
    );
}

#[test]
fn deleted_chunk_is_reported_missing_and_named() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    commit_many_nodes(&repo, 2500);
    let victim = a_non_root_nodes_chunk(&repo);
    fs::remove_file(loose_object_path(&repo, &victim)).expect("remove loose object");

    let report = fsck::check(&repo).expect("fsck");
    assert!(report.has_errors());
    let missing: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::MissingChunk)
        .collect();
    assert!(
        missing.iter().any(|f| f.chunk == Some(victim)),
        "expected a MISSING finding naming {victim}, got {:?}",
        report.findings
    );
    assert!(
        report
            .findings
            .iter()
            .all(|f| f.kind == FindingKind::MissingChunk
                || (f.kind == FindingKind::Unverified && f.severity == Severity::Advisory)),
        "deletion must not manufacture corruption findings: {:?}",
        report.findings
    );
}

#[test]
fn physically_corrupted_loose_object_is_reported_corrupt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    commit_many_nodes(&repo, 2500);
    let victim = a_non_root_nodes_chunk(&repo);
    // Overwrite the loose object's on-disk bytes: they no longer
    // inflate, so the store cannot return the chunk — a corrupt signal.
    let path = loose_object_path(&repo, &victim);
    fs::remove_file(&path).expect("remove");
    fs::write(&path, b"\xff\xff\xff not a valid loose object \x00\x01\x02").expect("write garbage");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::CorruptChunk && f.chunk == Some(victim)),
        "expected a CORRUPT finding naming {victim}, got {:?}",
        report.findings
    );
}

#[test]
fn logically_corrupt_chunk_spliced_into_manifest_is_corrupt() {
    // A valid git blob that is not a valid prolly node, spliced into a
    // hand-built manifest behind a workspace ref: the blob exists, so this
    // is corruption (bad node), not absence.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();

    let garbage = store
        .put(b"a perfectly good blob, not a prolly node")
        .expect("put");
    let mut manifest = repo.workspace_manifest().expect("manifest");
    manifest.nodes = MapRoot {
        hash: garbage,
        height: 1,
    };
    let blob = store.put(&manifest.encode()).expect("put manifest");
    // Deliberately bare-blob: its damaged nodes chunk makes the reachable set uncomputable,
    // so this fixture cannot be anchored; the anchor check reports an
    // Unverified advisory for it, which the assertions tolerate.
    store
        .write_ref("refs/acetone/workspaces/logical", None, &blob)
        .expect("ref");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::CorruptChunk && f.chunk == Some(garbage)),
        "expected a CORRUPT finding naming {garbage}, got {:?}",
        report.findings
    );
}

#[test]
fn garbage_manifest_behind_workspace_ref_is_a_manifest_finding() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();
    let blob = store
        .put(b"this is not canonical manifest CBOR")
        .expect("put");
    store
        .write_ref("refs/acetone/workspaces/garbage", None, &blob)
        .expect("ref");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report.findings.iter().any(|f| {
            f.kind == FindingKind::Manifest
                && matches!(&f.origin, acetone_graph::Origin::Workspace { reference }
                    if reference == "refs/acetone/workspaces/garbage")
        }),
        "expected a Manifest finding for the garbage workspace, got {:?}",
        report.findings
    );
}

#[test]
fn fsck_runs_on_a_repo_whose_default_workspace_manifest_is_damaged() {
    // acetone-zhp: when the *default* worktree workspace is damaged,
    // `Repository::open` fail-fasts decoding it, so `fsck::check(&repo)` cannot
    // be reached — exactly the repo fsck exists for. `fsck::check_path` opens
    // only the store and reports the damage instead.
    const WORKSPACE_REF: &str = "refs/worktree/acetone/workspace";
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(
        &named_node("Host", "web1"),
        &NodeRecord::new([], Default::default()),
    )
    .expect("put");
    tx.commit("base", &[], None).expect("commit");

    // Corrupt the default workspace ref to a blob that is neither a workspace
    // tree nor a manifest.
    let store = repo.store();
    let current = store
        .read_ref(WORKSPACE_REF)
        .expect("read ref")
        .expect("workspace ref present");
    let garbage = store.put(b"not a workspace tree or manifest").expect("put");
    store
        .write_ref(WORKSPACE_REF, Some(&current), &garbage)
        .expect("overwrite workspace ref");
    let repo_path = repo.store().git_dir().to_path_buf();
    drop(repo);

    // The bug: opening a full Repository now fails-fast on the damaged manifest.
    let error = Repository::open(&repo_path).expect_err("a damaged workspace");
    assert!(matches!(error, GraphError::Manifest(_)), "{error:?}");

    // The fix: fsck::check_path still runs and reports the damage as a finding.
    let report = fsck::check_path(&repo_path).expect("fsck must run on a damaged repo");
    assert!(
        report.findings.iter().any(|f| {
            f.kind == FindingKind::Manifest
                && matches!(&f.origin, acetone_graph::Origin::Workspace { reference }
                    if reference == WORKSPACE_REF)
        }),
        "expected a Manifest finding for the damaged default workspace, got {:?}",
        report.findings
    );
}

#[test]
fn non_commit_branch_tip_is_a_commit_finding() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();
    // Point a branch at a blob, not a commit.
    let blob = store.put(b"definitely not a commit object").expect("put");
    store
        .write_ref("refs/heads/bogus", None, &blob)
        .expect("ref");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::Commit),
        "expected a Commit finding for the non-commit branch tip, got {:?}",
        report.findings
    );
}

#[test]
fn asymmetric_edge_maps_are_an_error() {
    // Hand-build a manifest whose forward edge map has an edge the reverse
    // map does not, bypassing Transaction (which maintains symmetry).
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();

    let base = repo.workspace_manifest().expect("manifest");
    let empty_fwd = base.edges_fwd.to_root(base.chunk_params).expect("root");
    let key = EdgeKey::new(
        named_node("Host", "a"),
        "LINK",
        named_node("Host", "b"),
        Value::Null,
    )
    .expect("key");
    let fwd = apply_batch(
        store,
        &empty_fwd,
        vec![BatchOp::Put(
            key.encode_fwd().expect("encode"),
            EdgeRecord::default().encode().expect("encode record"),
        )],
    )
    .expect("apply_batch");

    // Give the edge real endpoint nodes, so the only fault is the asymmetry —
    // otherwise the referential-integrity check (ADR-0028) would also, and
    // correctly, flag the edge as dangling.
    let empty_nodes = base.nodes.to_root(base.chunk_params).expect("root");
    let nodes = apply_batch(
        store,
        &empty_nodes,
        vec![
            BatchOp::Put(
                named_node("Host", "a").encode().expect("encode"),
                NodeRecord::new([], Default::default())
                    .encode()
                    .expect("encode record"),
            ),
            BatchOp::Put(
                named_node("Host", "b").encode().expect("encode"),
                NodeRecord::new([], Default::default())
                    .encode()
                    .expect("encode record"),
            ),
        ],
    )
    .expect("apply_batch nodes");

    let mut manifest = base.clone();
    manifest.edges_fwd = MapRoot::from_root(&fwd);
    manifest.nodes = MapRoot::from_root(&nodes);
    write_anchored_workspace(&repo, &manifest, "refs/acetone/workspaces/asym");

    let report = fsck::check(&repo).expect("fsck");
    // The chunks are all structurally sound, so this is the only error.
    let errors: Vec<_> = report.errors().collect();
    assert_eq!(errors.len(), 1, "{:?}", report.findings);
    assert_eq!(errors[0].kind, FindingKind::EdgeAsymmetry);
    assert_eq!(errors[0].map, Some(MapId::EdgesRev));
    assert!(errors[0].detail.contains("1 missing"), "{}", errors[0]);
}

#[test]
fn shared_root_hash_with_wrong_height_is_not_memoised_clean() {
    // The cross-version memo must key on (root hash, height), not the hash
    // alone: height lives in the manifest, not the content-addressed chunk,
    // so a manifest that pairs a known-good root hash with a WRONG height
    // must still be verified and flagged — not skipped because the hash was
    // seen. The healthy default workspace is checked first (sorts before
    // "zzz-bad") and seeds the memo; the bad workspace reuses its nodes root
    // hash with height + 1.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    commit_many_nodes(&repo, 2500);
    let base = repo.workspace_manifest().expect("manifest");
    assert!(
        base.nodes.height >= 2,
        "need a multi-level nodes tree for a real height mismatch"
    );

    let mut bad = base.clone();
    bad.nodes = MapRoot {
        hash: base.nodes.hash,
        height: base.nodes.height + 1,
    };
    let blob = repo.store().put(&bad.encode()).expect("put manifest");
    // Deliberately bare-blob: the forged height makes the reachable set
    // uncomputable, so this fixture cannot be anchored; the anchor check
    // reports an Unverified advisory for it, which the assertions tolerate.
    repo.store()
        .write_ref("refs/acetone/workspaces/zzz-bad", None, &blob)
        .expect("ref");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report.findings.iter().any(|f| {
            f.kind == FindingKind::CorruptChunk
                && f.map == Some(MapId::Nodes)
                && matches!(&f.origin, acetone_graph::Origin::Workspace { reference }
                    if reference == "refs/acetone/workspaces/zzz-bad")
        }),
        "the wrong-height root must be flagged despite sharing the hash, got {:?}",
        report.findings
    );
}

#[test]
fn a_reverse_edge_with_no_forward_edge_is_an_error() {
    // Hand-build a manifest whose reverse edge map has an edge the forward
    // map lacks — the mirror of the asymmetry test, exercising the
    // stale direction.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();

    let base = repo.workspace_manifest().expect("manifest");
    let empty_rev = base.edges_rev.to_root(base.chunk_params).expect("root");
    let key = EdgeKey::new(
        named_node("Host", "a"),
        "LINK",
        named_node("Host", "b"),
        Value::Null,
    )
    .expect("key");
    let rev = apply_batch(
        store,
        &empty_rev,
        vec![BatchOp::Put(key.encode_rev().expect("encode"), Vec::new())],
    )
    .expect("apply_batch");
    let mut manifest = base.clone();
    manifest.edges_rev = MapRoot::from_root(&rev);
    write_anchored_workspace(&repo, &manifest, "refs/acetone/workspaces/revonly");

    let report = fsck::check(&repo).expect("fsck");
    let errors: Vec<_> = report.errors().collect();
    assert_eq!(errors.len(), 1, "{:?}", report.findings);
    assert_eq!(errors[0].kind, FindingKind::EdgeAsymmetry);
    assert!(errors[0].detail.contains("1 stale"), "{}", errors[0]);
}

#[test]
fn corrupt_manifest_inside_a_commit_is_a_manifest_finding() {
    // The manifest damage must be caught in commit history too, not only
    // behind a workspace ref: hand-build a commit whose manifest blob is
    // garbage and point a branch at it.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();

    let commit = store
        .create_commit(&NewCommit::new(
            b"garbage bytes that are not a manifest",
            "summary",
            "message",
        ))
        .expect("create commit");
    store
        .write_ref("refs/heads/badmanifest", None, &commit)
        .expect("ref");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report.findings.iter().any(|f| {
            f.kind == FindingKind::Manifest
                && matches!(f.origin, acetone_graph::Origin::Commit { .. })
        }),
        "expected a Manifest finding attributed to the commit, got {:?}",
        report.findings
    );
}

#[test]
fn absent_workspace_manifest_blob_is_a_manifest_finding() {
    // A workspace ref pointing at an object the store does not have (the
    // Ok(None) branch): reported, not skipped or panicked on.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();

    let blob = store.put(b"placeholder manifest").expect("put");
    store
        .write_ref("refs/acetone/workspaces/absent", None, &blob)
        .expect("ref");
    fs::remove_file(loose_object_path(&repo, &blob)).expect("remove");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report.findings.iter().any(|f| {
            f.kind == FindingKind::Manifest
                && matches!(&f.origin, acetone_graph::Origin::Workspace { reference }
                    if reference == "refs/acetone/workspaces/absent")
                && f.detail.contains("absent")
        }),
        "expected an absent-manifest finding, got {:?}",
        report.findings
    );
}

#[test]
fn lightweight_and_annotated_tags_are_both_verified() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    commit_many_nodes(&repo, 40);
    let head = repo.head_commit().expect("head").expect("a commit");

    // A lightweight tag (ref -> commit) is walked like a branch: clean.
    repo.store()
        .write_ref("refs/tags/light", None, &head)
        .expect("tag ref");
    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report.is_clean(),
        "lightweight tag on a healthy commit must verify clean: {:?}",
        report.findings
    );

    // An annotated tag (ref -> tag object -> commit) is peeled and its
    // target's manifest verified (acetone-8t3): a healthy target is clean,
    // with no Unverified advisory.
    annotated_tag(&repo, "annotated", &head);
    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report.is_clean(),
        "an annotated tag on a healthy commit must verify clean: {:?}",
        report.findings
    );
}

#[test]
fn annotated_tag_with_absent_target_commit_is_a_commit_error() {
    // The peel path must surface a damaged target, attributed to the tag
    // ref: an annotated tag whose target commit object has been lost is a
    // Commit error naming that commit, not an advisory or silence.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    commit_many_nodes(&repo, 40);

    // A commit reachable only through the annotated tag.
    let manifest = repo.workspace_manifest().expect("manifest").encode();
    let dangling = repo
        .store()
        .create_commit(&NewCommit::new(&manifest, "s", "tag target"))
        .expect("create commit");
    annotated_tag(&repo, "gone", &dangling);
    fs::remove_file(loose_object_path(&repo, &dangling)).expect("remove commit object");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report.findings.iter().any(|f| {
            f.kind == FindingKind::Commit
                && f.detail.contains("absent")
                && matches!(&f.origin, acetone_graph::Origin::Commit { reference, commit }
                    if reference == "refs/tags/gone" && *commit == dangling)
        }),
        "expected a Commit error for the tag's absent target, got {:?}",
        report.findings
    );
}

#[test]
fn symbolic_ref_only_route_to_damage_is_walked() {
    // acetone-5lo: a symbolic ref under refs/heads/* whose (resolved) commit
    // is reachable through no direct ref must still be verified. The damage
    // here — a garbage manifest — is only reachable via the symref chain
    // refs/heads/alias -> refs/acetone/hidden/tip, so before the fix fsck
    // reported nothing at all.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();

    let commit = store
        .create_commit(&NewCommit::new(
            b"garbage bytes that are not a manifest",
            "s",
            "hidden damage",
        ))
        .expect("create commit");
    // The direct ref lives outside every namespace fsck walks directly.
    store
        .write_ref("refs/acetone/hidden/tip", None, &commit)
        .expect("hidden ref");
    store
        .set_head("refs/heads/alias", "refs/acetone/hidden/tip")
        .expect("symbolic ref");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report.findings.iter().any(|f| {
            f.kind == FindingKind::Manifest
                && matches!(&f.origin, acetone_graph::Origin::Commit { reference, .. }
                    if reference == "refs/heads/alias")
        }),
        "the symref-only route to the damaged manifest must be walked, got {:?}",
        report.findings
    );
}

#[test]
fn dangling_symbolic_ref_is_a_named_advisory() {
    // A symbolic ref whose chain ends at an absent ref has nothing to
    // verify; fsck names it (Unverified advisory) rather than staying
    // silent, and it is not an error.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    repo.store()
        .set_head("refs/heads/dangle", "refs/heads/nonexistent")
        .expect("symbolic ref");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report.advisories().any(|f| {
            f.kind == FindingKind::Unverified
                && matches!(&f.origin, acetone_graph::Origin::Ref { reference }
                    if reference == "refs/heads/dangle")
        }),
        "expected an Unverified advisory naming the dangling symref, got {:?}",
        report.findings
    );
    assert!(
        !report.has_errors(),
        "a dangling symref is not damage: {:?}",
        report.findings
    );
}

#[test]
fn shared_edge_map_pair_across_versions_is_checked_once() {
    // acetone-7fe: the reverse-edge check is memoised by the
    // (edges_fwd, edges_rev) root pair, so a history of commits sharing one
    // (asymmetric) edge-map pair produces exactly ONE error — attributed
    // to the first version that reaches it — instead of re-scanning (and
    // re-reporting) every commit.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();
    let base = repo.workspace_manifest().expect("manifest");
    let params = base.chunk_params;

    // One forward-only edge (asymmetric), endpoints present in every
    // version's nodes map so no dangling-edge error muddies the count.
    let key = EdgeKey::new(
        named_node("Host", "a"),
        "LINK",
        named_node("Host", "b"),
        Value::Null,
    )
    .expect("key");
    let fwd = apply_batch(
        store,
        &base.edges_fwd.to_root(params).expect("root"),
        vec![BatchOp::Put(
            key.encode_fwd().expect("encode"),
            EdgeRecord::default().encode().expect("encode record"),
        )],
    )
    .expect("apply_batch fwd");

    let endpoint_ops = || {
        vec![
            BatchOp::Put(
                named_node("Host", "a").encode().expect("encode"),
                NodeRecord::new([], Default::default())
                    .encode()
                    .expect("record"),
            ),
            BatchOp::Put(
                named_node("Host", "b").encode().expect("encode"),
                NodeRecord::new([], Default::default())
                    .encode()
                    .expect("record"),
            ),
        ]
    };

    // Three commits whose manifests differ (distinct nodes maps) but share
    // the same (edges_fwd, edges_rev) pair.
    let mut parent: Option<Hash> = None;
    for i in 0..3 {
        let mut ops = endpoint_ops();
        ops.push(BatchOp::Put(
            named_node("Host", &format!("extra{i}"))
                .encode()
                .expect("encode"),
            NodeRecord::new([], Default::default())
                .encode()
                .expect("record"),
        ));
        let nodes = apply_batch(store, &base.nodes.to_root(params).expect("root"), ops)
            .expect("apply_batch nodes");
        let mut manifest = base.clone();
        manifest.nodes = MapRoot::from_root(&nodes);
        manifest.edges_fwd = MapRoot::from_root(&fwd);
        let bytes = manifest.encode();
        // Anchor every reachable chunk (these single-leaf maps have
        // root == only chunk), so the fabricated history is complete
        // under the anchor-completeness check (acetone-5a8).
        let anchors: Vec<Hash> = [
            &manifest.schema,
            &manifest.nodes,
            &manifest.edges_fwd,
            &manifest.edges_rev,
        ]
        .into_iter()
        .map(|root| root.hash)
        .collect();
        let mut new = NewCommit::new(&bytes, "s", "asymmetric history");
        let parents: Vec<Hash> = parent.into_iter().collect();
        new.parents = &parents;
        new.anchors = &anchors;
        parent = Some(store.create_commit(&new).expect("create commit"));
    }
    store
        .write_ref("refs/heads/asymhist", None, &parent.expect("tip"))
        .expect("branch ref");

    let report = fsck::check(&repo).expect("fsck");
    let asymmetry: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::EdgeAsymmetry)
        .collect();
    assert_eq!(
        asymmetry.len(),
        1,
        "the shared edge pair must be checked once across the three commits, got {:?}",
        report.findings
    );
    assert_eq!(
        report.errors().count(),
        1,
        "nothing else may be wrong: {:?}",
        report.findings
    );
}

#[test]
fn commit_history_versions_are_verified() {
    // Damage a chunk that only a *historical* commit references (not the
    // current workspace), and confirm fsck still catches it by walking
    // history.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    commit_many_nodes(&repo, 2500);
    let historical_chunk = a_non_root_nodes_chunk(&repo);

    // Advance the workspace far away by replacing all nodes, and commit, so
    // the old chunk is no longer in the current workspace — only in history.
    let mut tx = repo.begin_write().expect("begin");
    for i in 0..2500 {
        tx.delete_node(&named_node("Host", &format!("h{i:08}")))
            .expect("delete");
    }
    tx.put_node(
        &named_node("Other", "x"),
        &NodeRecord::new([], Default::default()),
    )
    .expect("put");
    tx.commit("replace", &[], None).expect("commit");

    // The historical chunk is no longer reachable from the workspace.
    let current = {
        let manifest = repo.workspace_manifest().expect("manifest");
        let root = manifest.nodes.to_root(manifest.chunk_params).expect("root");
        reachable_chunks(repo.store(), &root).expect("reachable")
    };
    assert!(
        !current.contains(&historical_chunk),
        "test precondition: chunk must be gone from the workspace"
    );

    fs::remove_file(loose_object_path(&repo, &historical_chunk)).expect("remove");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report.findings.iter().any(|f| {
            f.kind == FindingKind::MissingChunk
                && f.chunk == Some(historical_chunk)
                && matches!(f.origin, acetone_graph::Origin::Commit { .. })
        }),
        "history walk must catch the damaged historical chunk, got {:?}",
        report.findings
    );
}

#[test]
fn non_canonical_map_is_a_history_independence_error() {
    // A `nodes` map whose prolly tree was built with different chunk
    // parameters than the manifest declares is structurally valid (verify_map
    // passes) but not the canonical tree for its contents — a history-
    // independence violation (Invariant #1) the spot-check must catch.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();
    let base = repo.workspace_manifest().expect("manifest");

    let ops: Vec<BatchOp> = (0..300i64)
        .map(|i| {
            let key = named_node("N", &format!("{i:08}"));
            BatchOp::Put(
                key.encode().expect("encode"),
                NodeRecord::new([], Default::default())
                    .encode()
                    .expect("rec"),
            )
        })
        .collect();

    // A smaller mean chunk size gives different content-defined boundaries.
    let alt_params = ChunkParams::new(64, 6, 512).expect("params");
    let alt_root = apply_batch(
        store,
        &empty(store, alt_params).expect("empty"),
        ops.clone(),
    )
    .expect("alt tree");
    let canonical = apply_batch(store, &empty(store, base.chunk_params).expect("empty"), ops)
        .expect("canonical tree");
    assert_ne!(
        alt_root.hash(),
        canonical.hash(),
        "the two parameter sets must produce different trees for this test"
    );

    // Point the manifest's `nodes` at the non-canonical tree, keeping its own
    // (default) chunk parameters, and expose it as a workspace.
    let mut manifest = base.clone();
    manifest.nodes = MapRoot::from_root(&alt_root);
    write_anchored_workspace(&repo, &manifest, "refs/acetone/workspaces/noncanon");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::HistoryIndependence),
        "expected a HistoryIndependence finding, got {:?}",
        report.findings
    );
    assert!(report.has_errors(), "a non-canonical map must be an error");
}

#[test]
fn a_dangling_edge_is_a_referential_integrity_error() {
    // U7 (pre-0.1 review / ADR-0028): an edge whose endpoint node is absent from
    // `nodes` is structural damage. fsck must name it as an error, not stay
    // silent. Hand-build a manifest (bypassing the write path, which now rejects
    // this): node "a" exists, "b" does not, and a symmetric edge a-[:LINK]->b.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();
    let base = repo.workspace_manifest().expect("manifest");
    let params = base.chunk_params;

    let nodes = apply_batch(
        store,
        &base.nodes.to_root(params).expect("root"),
        vec![BatchOp::Put(
            named_node("Host", "a").encode().expect("encode"),
            NodeRecord::new([], Default::default())
                .encode()
                .expect("encode record"),
        )],
    )
    .expect("apply_batch nodes");

    let key = EdgeKey::new(
        named_node("Host", "a"),
        "LINK",
        named_node("Host", "b"),
        Value::Null,
    )
    .expect("key");
    let fwd = apply_batch(
        store,
        &base.edges_fwd.to_root(params).expect("root"),
        vec![BatchOp::Put(
            key.encode_fwd().expect("encode"),
            EdgeRecord::default().encode().expect("encode record"),
        )],
    )
    .expect("apply_batch fwd");
    // Mirror into edges_rev so the only EDGE finding is the dangling edge, not an
    // asymmetry.
    let rev = apply_batch(
        store,
        &base.edges_rev.to_root(params).expect("root"),
        vec![BatchOp::Put(key.encode_rev().expect("encode"), Vec::new())],
    )
    .expect("apply_batch rev");

    let mut manifest = base.clone();
    manifest.nodes = MapRoot::from_root(&nodes);
    manifest.edges_fwd = MapRoot::from_root(&fwd);
    manifest.edges_rev = MapRoot::from_root(&rev);
    write_anchored_workspace(&repo, &manifest, "refs/acetone/workspaces/dangling");

    let report = fsck::check(&repo).expect("fsck");
    let danglers: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::DanglingEdge)
        .collect();
    assert_eq!(
        danglers.len(),
        1,
        "expected one dangling-edge error, got {:?}",
        report.findings
    );
    assert_eq!(danglers[0].severity, Severity::Error);
    assert!(
        danglers[0].detail.contains("has no target node"),
        "detail: {}",
        danglers[0].detail
    );
}

/// The workspace of `repo` with `n` relationships whose target is absent.
fn dangling_workspace(repo: &Repository, n: usize) {
    let store = repo.store();
    let mut manifest = repo.workspace_manifest().expect("manifest");
    let params = manifest.chunk_params;
    let put = |root: &MapRoot, ops| {
        let root = root.to_root(params).expect("root");
        MapRoot::from_root(&apply_batch(store, &root, ops).expect("apply_batch"))
    };
    let record = NodeRecord::new([], Default::default()).encode();
    let source = named_node("Host", "a").encode().expect("encode");
    manifest.nodes = put(
        &manifest.nodes,
        vec![BatchOp::Put(source, record.expect("record"))],
    );
    let edges: Vec<EdgeKey> = (0..n)
        .map(|i| {
            let target = named_node("Host", &format!("gone{i:03}"));
            EdgeKey::new(named_node("Host", "a"), "LINK", target, Value::Null).expect("key")
        })
        .collect();
    let record = EdgeRecord::default().encode().expect("record");
    let fwd = |e: &EdgeKey| BatchOp::Put(e.encode_fwd().expect("encode"), record.clone());
    let rev = |e: &EdgeKey| BatchOp::Put(e.encode_rev().expect("encode"), Vec::new());
    manifest.edges_fwd = put(&manifest.edges_fwd, edges.iter().map(fwd).collect());
    manifest.edges_rev = put(&manifest.edges_rev, edges.iter().map(rev).collect());
    write_anchored_workspace(repo, &manifest, WORKTREE_WORKSPACE_REF_NAME);
}

#[test]
fn many_dangling_edges_are_named_up_to_a_limit_and_counted() {
    for (n, lines) in [(20, 20), (21, 21), (45, 21)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = init(dir.path());
        dangling_workspace(&repo, n);
        let report = fsck::check(&repo).expect("fsck");
        assert_eq!(report.findings.len(), lines, "{:?}", report.findings);
        assert_eq!(report.error_count(), n);
        assert_eq!(report.advisory_count(), 0);
        let last = &report.findings[lines - 1];
        assert_eq!(last.stands_for, n.saturating_sub(20).max(1), "{last}");
        assert_eq!(last.detail.contains("more of this kind"), n > 20, "{last}");
    }
}

/// One absent chunk that every commit uses is not a line for every commit.
#[test]
fn a_fault_shared_by_many_versions_is_counted_not_repeated() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    commit_many_nodes(&repo, 2500);
    for i in 0..29 {
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(
            &named_node("Host", "h00002499"),
            &NodeRecord::new([], props("v", i)),
        )
        .expect("put");
        tx.commit("change", &[], None).expect("commit");
    }
    let manifest = repo.workspace_manifest().expect("manifest");
    let root = manifest.nodes.to_root(manifest.chunk_params).expect("root");
    let victim = {
        let mut commit = repo.store().read_ref("refs/heads/main").expect("ref");
        let mut shared: std::collections::BTreeSet<Hash> = reachable_chunks(repo.store(), &root)
            .expect("reachable")
            .into_iter()
            .collect();
        while let Some(id) = commit {
            let version = repo
                .store()
                .read_commit(&id)
                .expect("read")
                .expect("commit");
            let anchors = repo
                .store()
                .commit_anchors(&id, &mut Default::default())
                .expect("anchors")
                .unwrap_or_default();
            let anchors: Vec<Hash> = anchors.iter().collect();
            if !anchors.is_empty() {
                shared.retain(|h| anchors.contains(h));
            }
            commit = version.parents.first().copied();
        }
        *shared.iter().next().expect("a chunk every version has")
    };
    fs::remove_file(loose_object_path(&repo, &victim)).expect("remove");

    let report = fsck::check(&repo).expect("fsck");
    let missing: Vec<_> = report
        .errors()
        .filter(|f| f.kind == FindingKind::MissingChunk)
        .collect();
    assert_eq!(missing.len(), 21, "{missing:?}");
    // 30 commits and the workspace.
    assert_eq!(report.error_count(), 31);
    assert_eq!(missing[20].stands_for, 11);
    assert!(
        missing[20].detail.contains("in this and 10 more place(s)"),
        "{}",
        missing[20]
    );
}

/// Every file of the repository and what it holds.
fn contents(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    let mut pending = vec![dir.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.insert(path.clone(), fs::read(path).expect("read"));
            }
        }
    }
    files
}

/// Rebuilding a map to compare it must not leave the rebuilt chunks behind.
/// Each map here is wrong, so the chunks of the right one are not there yet.
#[test]
fn fsck_writes_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    commit_many_nodes(&repo, 2500);
    let mut manifest = repo.workspace_manifest().expect("manifest");
    // Built with other parameters than the manifest declares.
    let other = ChunkParams::new(512, 10, 8192).expect("params");
    let items: Vec<(Vec<u8>, Vec<u8>)> = {
        let root = manifest.nodes.to_root(manifest.chunk_params).expect("root");
        acetone_prolly::scan(repo.store(), &root, ..)
            .expect("scan")
            // Not the whole map, which the commit stores in the right form.
            .take(1000)
            .map(|item| item.map(|(k, v)| (k.to_vec(), v.to_vec())))
            .collect::<Result<_, _>>()
            .expect("items")
    };
    let right = acetone_prolly::build_sorted(
        &repo.store().chunk_hasher(),
        manifest.chunk_params,
        items.iter().map(|(k, v)| Ok((k, v))),
    )
    .expect("build");
    assert_eq!(repo.store().get(&right.hash()).expect("get"), None);
    let nodes = acetone_prolly::bulk_load(repo.store(), other, items).expect("build");
    manifest.nodes = MapRoot::from_root(&nodes);
    write_anchored_workspace(&repo, &manifest, WORKTREE_WORKSPACE_REF_NAME);

    let before = contents(dir.path());
    let report = fsck::check(&repo).expect("fsck");
    let kinds: Vec<_> = report.findings.iter().map(|f| f.kind.clone()).collect();
    assert_eq!(kinds, [FindingKind::HistoryIndependence], "{report:?}");
    fsck::check_path(&dir.path().join("graph.git")).expect("fsck");
    assert!(
        before == contents(dir.path()),
        "fsck changed the repository"
    );
}

/// A damaged index hides every object in its pack. fsck names the file first.
#[test]
fn a_damaged_pack_index_is_named_before_what_it_hides() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.git");
    {
        let repo = init(dir.path());
        commit_many_nodes(&repo, 200);
        repo.gc().expect("gc");
    }
    let index = fs::read_dir(path.join("objects/pack"))
        .expect("packs")
        .map(|e| e.expect("entry").path())
        .find(|p| p.extension().is_some_and(|e| e == "idx"))
        .expect("an index");
    let bytes = fs::read(&index).expect("read");
    fs::remove_file(&index).expect("remove");
    fs::write(&index, &bytes[..bytes.len() / 2]).expect("write");

    let report = fsck::check_path(&path).expect("fsck");
    let first = &report.findings[0];
    assert_eq!(first.kind, FindingKind::PackFile, "{first}");
    assert_eq!(first.severity, Severity::Error);
    assert_eq!(
        first.origin,
        Origin::File {
            path: index.clone()
        }
    );
    assert!(
        first.to_string().contains(index.to_str().unwrap()),
        "{first}"
    );
    assert!(report.findings.len() > 1, "{:?}", report.findings);

    // A pack with no index at all may be the harmless remains of a killed run.
    fs::remove_file(&index).expect("remove");
    let report = fsck::check_path(&path).expect("fsck");
    let first = &report.findings[0];
    assert_eq!(first.kind, FindingKind::Unverified, "{first}");
    assert_eq!(first.severity, Severity::Advisory);

    fs::write(&index, &bytes).expect("write");
    assert!(fsck::check_path(&path).expect("fsck").is_clean());
}

fn props(name: &str, value: i64) -> std::collections::BTreeMap<String, Value> {
    [(name.to_owned(), Value::Int(value))].into()
}

// --- declared-constraint advisories (acetone-9gw) ---------------------------

/// Declare `Service { name (key), require tier, unique ip }` and commit.
fn declare_service(repo: &Repository) {
    use acetone_model::schema::{LabelDef, PropertyType, SchemaEntry};
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::Label {
        name: "Service".into(),
        def: LabelDef::new(
            vec!["name".into()],
            [("name".to_owned(), PropertyType::String)].into(),
            ["tier".to_owned()],
            ["ip".to_owned()],
        )
        .expect("label"),
    })
    .expect("schema");
    tx.commit("declare Service", &[], None).expect("commit");
}

/// A repository holding pre-fix constraint violations (written through the
/// raw transaction API, exactly as the pre-acetone-9gw import did) gets a
/// named **advisory** — not an error: fsck must be honest about the breach
/// without bricking repositories that predate enforcement.
#[test]
fn constraint_violations_are_a_named_advisory_not_an_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    declare_service(&repo);
    {
        let mut tx = repo.begin_write().expect("begin");
        // Missing required `tier`.
        tx.put_node(
            &named_node("Service", "bare"),
            &NodeRecord::new([], Default::default()),
        )
        .expect("put");
        // Two nodes sharing a UNIQUE `ip`.
        for name in ["a", "b"] {
            tx.put_node(
                &named_node("Service", name),
                &NodeRecord::new(
                    [],
                    [
                        ("tier".to_owned(), Value::String("gold".into())),
                        ("ip".to_owned(), Value::String("10.0.0.1".into())),
                    ]
                    .into_iter()
                    .collect(),
                ),
            )
            .expect("put");
        }
        tx.save_unchecked().expect("save");
        let tx = repo.begin_write().expect("begin");
        tx.commit("pre-fix violations", &[], None).expect("commit");
    }

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        !report.has_errors(),
        "constraint breaches must not be errors: {:?}",
        report.findings
    );
    let constraint_findings: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::ConstraintViolation)
        .collect();
    // One missing-required for "bare", one UNIQUE collision for a/b —
    // deduplicated across the commit and the (identical) workspace manifest.
    assert_eq!(
        constraint_findings.len(),
        2,
        "findings: {:?}",
        report.findings
    );
    assert!(
        constraint_findings
            .iter()
            .all(|f| f.severity == Severity::Advisory)
    );
    let details: Vec<&str> = constraint_findings
        .iter()
        .map(|f| f.detail.as_str())
        .collect();
    assert!(
        details
            .iter()
            .any(|d| d.contains("\"bare\"") && d.contains("\"tier\"")),
        "{details:?}"
    );
    assert!(
        details
            .iter()
            .any(|d| d.contains("UNIQUE") && d.contains("\"a\"") && d.contains("\"b\"")),
        "{details:?}"
    );
}

/// A constrained but satisfied repository stays entirely clean — the
/// advisory pass must not cry wolf.
#[test]
fn satisfied_constraints_yield_no_findings() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    declare_service(&repo);
    {
        let mut tx = repo.begin_write().expect("begin");
        for (name, ip) in [("a", "10.0.0.1"), ("b", "10.0.0.2")] {
            tx.put_node(
                &named_node("Service", name),
                &NodeRecord::new(
                    [],
                    [
                        ("tier".to_owned(), Value::String("gold".into())),
                        ("ip".to_owned(), Value::String(ip.into())),
                    ]
                    .into_iter()
                    .collect(),
                ),
            )
            .expect("put");
        }
        tx.commit("valid data", &[], None).expect("commit");
    }
    let report = fsck::check(&repo).expect("fsck");
    assert!(report.is_clean(), "findings: {:?}", report.findings);
}

/// acetone-3r0z.3 (ADR-0126): earlier versions stored relationships of types
/// that nothing declares, so that no query could name them.
#[test]
fn undeclared_relationship_types_are_named_once_each() {
    use acetone_model::schema::{RelTypeDef, SchemaEntry};
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let declare = |name: &str| {
        let mut txn = repo.begin_write().expect("begin");
        let def = RelTypeDef::new(None, Default::default(), []).expect("rtype");
        let name = name.to_owned();
        txn.put_schema(&SchemaEntry::RelType { name, def })
            .expect("declare");
        txn.save().expect("save");
    };
    let found = || -> Vec<(bool, String)> {
        let report = fsck::check(&repo).expect("fsck");
        assert_eq!(report.error_count(), 0, "{report:?}");
        let findings = report.findings.into_iter();
        findings
            .map(|f| {
                assert_eq!(f.kind, FindingKind::ConstraintViolation);
                assert_eq!(f.map, Some(MapId::EdgesFwd));
                (matches!(f.origin, Origin::Workspace { .. }), f.detail)
            })
            .collect()
    };

    let mut txn = repo.begin_write().expect("begin");
    for name in ["a", "b"] {
        txn.put_node(
            &named_node("N", name),
            &NodeRecord::new([], Default::default()),
        )
        .expect("node");
    }
    for (src, rtype, dst) in [("a", "OLD", "b"), ("b", "OLD", "a"), ("a", "my type", "b")] {
        let key = EdgeKey::new(
            named_node("N", src),
            rtype,
            named_node("N", dst),
            Value::Null,
        )
        .expect("key");
        txn.put_edge(&key, &EdgeRecord::default()).expect("edge");
    }
    txn.save().expect("save");
    // Nothing is declared, so a query can name any type.
    assert_eq!(found(), []);

    declare("KNOWN");
    let old = "2 relationship(s) have the type \"OLD\", which the schema does not declare; ";
    let mine = "1 relationship(s) have the type \"my type\", which the schema does not declare; ";
    let of_workspace = |what: &str, name: &str| {
        let remedy = format!("declare it with `acetone declare-rel-type {name}`");
        (true, format!("{what}{remedy}"))
    };
    assert_eq!(
        found(),
        [of_workspace(old, "OLD"), of_workspace(mine, "'my type'")]
    );

    declare("my type");
    assert_eq!(found(), [of_workspace(old, "OLD")]);
    let txn = repo.begin_write().expect("begin");
    txn.commit("one left", &[], None).expect("commit");
    declare("OLD");
    let committed = "a commit cannot be corrected, only a later one";
    assert_eq!(found(), [(false, format!("{old}{committed}"))]);
}

/// While a merge is unfinished, a type can be undeclared because its two
/// declarations are in conflict, and declaring it would settle that.
#[test]
fn an_undeclared_type_in_a_merge_waits_for_the_merge() {
    use acetone_model::schema::{PropertyType, RelTypeDef, SchemaEntry};
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let declare = |ty: PropertyType| {
        let mut txn = repo.begin_write().expect("begin");
        let types = [("w".to_owned(), ty)].into();
        let def = RelTypeDef::new(None, types, []).expect("rtype");
        let name = "R".to_owned();
        txn.put_schema(&SchemaEntry::RelType { name, def })
            .expect("declare");
        txn.commit("declare", &[], None).expect("commit");
    };
    let mut txn = repo.begin_write().expect("begin");
    txn.put_node(
        &named_node("N", "a"),
        &NodeRecord::new([], Default::default()),
    )
    .expect("node");
    let key =
        EdgeKey::new(named_node("N", "a"), "R", named_node("N", "a"), Value::Null).expect("key");
    txn.put_edge(&key, &EdgeRecord::default()).expect("edge");
    let label = acetone_model::schema::LabelDef::new(
        vec!["id".into()],
        [("id".to_owned(), PropertyType::String)].into(),
        [],
        [],
    );
    txn.put_schema(&SchemaEntry::Label {
        name: "N".into(),
        def: label.expect("label"),
    })
    .expect("declare");
    txn.commit("base", &[], None).expect("commit");
    repo.create_branch("theirs", None).expect("branch");
    declare(PropertyType::Int);
    repo.checkout_branch("theirs").expect("checkout");
    declare(PropertyType::String);
    repo.checkout_branch("main").expect("checkout");
    let outcome = repo.merge("theirs", "merge").expect("merge");
    assert!(
        matches!(outcome, acetone_graph::merge::MergeOutcome::Conflicts(_)),
        "{outcome:?}"
    );
    let report = fsck::check(&repo).expect("fsck");
    let finding = report
        .findings
        .iter()
        .find(|f| matches!(f.origin, Origin::Workspace { .. }))
        .expect("the workspace's finding");
    assert!(
        finding.detail.ends_with(
            "does not declare; resolve the merge's conflicts, then declare it if it is still \
             not declared"
        ),
        "{finding}"
    );
}

/// Anchor completeness (acetone-5a8): a commit whose chunks/ tree omits
/// reachable chunks verifies clean structurally TODAY but would lose
/// them to a foreign git gc — fsck must name it as an error, and a
/// fully-anchored sibling must stay clean.
#[test]
fn unanchored_reachable_chunks_are_an_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();
    let base = repo.workspace_manifest().expect("manifest");
    let params = base.chunk_params;

    // A manifest with one extra node — its maps' chunks all exist in the
    // store, but the fabricated commit anchors NOTHING.
    let nodes = apply_batch(
        store,
        &base.nodes.to_root(params).expect("root"),
        vec![BatchOp::Put(
            named_node("Host", "unanchored").encode().expect("encode"),
            NodeRecord::new([], Default::default())
                .encode()
                .expect("record"),
        )],
    )
    .expect("apply_batch");
    let mut manifest = base.clone();
    manifest.nodes = MapRoot::from_root(&nodes);
    let bytes = manifest.encode();
    let bare = NewCommit::new(&bytes, "s", "no anchors");
    let tip = store.create_commit(&bare).expect("create commit");
    store
        .write_ref("refs/heads/bare", None, &tip)
        .expect("branch ref");

    let report = fsck::check(&repo).expect("fsck");
    let incomplete: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::AnchorIncomplete)
        .collect();
    assert_eq!(
        incomplete.len(),
        1,
        "the bare commit must be named: {:?}",
        report.findings
    );
    assert!(
        incomplete[0].detail.contains("git gc"),
        "the finding explains the hazard: {}",
        incomplete[0].detail
    );
    assert!(report.has_errors(), "anchor incompleteness is an error");
}

/// The chunk-set cache must key on EVERY map the chunk set covers —
/// conflicts included: two manifests differing only in their conflicts
/// map must not share a cached set (PR #211 review Major, both
/// polarities: a shared entry either hid an unanchored conflicts chunk
/// or flagged a complete commit).
#[test]
fn conflicts_map_participates_in_anchor_completeness() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();
    let base = repo.workspace_manifest().expect("manifest");
    let params = base.chunk_params;

    // A conflicts map with one entry (fabricated: any key/value works
    // for reachability purposes).
    let conflicts = apply_batch(
        store,
        &empty(store, params).expect("empty"),
        vec![BatchOp::Put(b"conflict-key".to_vec(), b"payload".to_vec())],
    )
    .expect("apply_batch");

    let plain_bytes = base.encode();
    let mut with_conflicts = base.clone();
    with_conflicts.conflicts = Some(MapRoot::from_root(&conflicts));
    let conflicted_bytes = with_conflicts.encode();

    // Both commits anchor the BASE maps' chunks; neither anchors the
    // conflicts chunk. Walk order: plain first (the poisoning order for
    // the false-negative polarity).
    let anchors: Vec<Hash> = [&base.schema, &base.nodes, &base.edges_fwd, &base.edges_rev]
        .into_iter()
        .map(|root| root.hash)
        .collect();
    let mut plain = NewCommit::new(&plain_bytes, "s", "plain");
    plain.anchors = &anchors;
    let plain_tip = store.create_commit(&plain).expect("create commit");
    let mut conflicted = NewCommit::new(&conflicted_bytes, "s", "conflicted");
    let parents = vec![plain_tip];
    conflicted.parents = &parents;
    conflicted.anchors = &anchors; // conflicts chunk NOT anchored
    let tip = store.create_commit(&conflicted).expect("create commit");
    store
        .write_ref("refs/heads/conflicted", None, &tip)
        .expect("branch ref");

    let report = fsck::check(&repo).expect("fsck");
    let incomplete: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::AnchorIncomplete)
        .collect();
    assert_eq!(
        incomplete.len(),
        1,
        "exactly the conflicts-carrying commit is incomplete: {:?}",
        report.findings
    );
    assert!(
        matches!(&incomplete[0].origin, fsck::Origin::Commit { commit, .. } if *commit == tip),
        "the finding names the conflicted commit"
    );
}

/// acetone-2ck.11 (+ PR #217 review): the workspace side of the
/// clean-now-gone-later class asks "is anything actually exposed?", not
/// "does this ref anchor?". A superseded legacy shared ref (bare blob,
/// pre-ADR-0014, never rewritten by any writer) is an error only when
/// its chunks are covered by NO worktree's anchors — with a remedy that
/// works (re-save + delete the superseded ref) — and goes clean once a
/// worktree anchor tree covers the same set.
#[test]
fn legacy_shared_workspace_exposure_and_coverage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();
    let base = repo.workspace_manifest().expect("manifest");
    let params = base.chunk_params;

    let nodes = apply_batch(
        store,
        &base.nodes.to_root(params).expect("root"),
        vec![BatchOp::Put(
            named_node("Host", "legacy").encode().expect("encode"),
            NodeRecord::new([], Default::default())
                .encode()
                .expect("record"),
        )],
    )
    .expect("apply_batch");
    let mut manifest = base.clone();
    manifest.nodes = MapRoot::from_root(&nodes);
    // Pre-ADR-0014 style: a shared ref naming the manifest blob itself.
    let blob = store.put(&manifest.encode()).expect("put manifest");
    store
        .write_ref("refs/acetone/workspaces/legacy", None, &blob)
        .expect("ref");

    let report = fsck::check(&repo).expect("fsck");
    let incomplete: Vec<_> = report
        .findings
        .iter()
        .filter(|f| {
            f.kind == FindingKind::AnchorIncomplete
                && matches!(&f.origin, fsck::Origin::Workspace { reference }
                    if reference == "refs/acetone/workspaces/legacy")
        })
        .collect();
    assert_eq!(incomplete.len(), 1, "{:?}", report.findings);
    assert!(
        incomplete[0].detail.contains("superseded")
            && incomplete[0].detail.contains("git update-ref -d"),
        "names the class and a remedy that works: {}",
        incomplete[0].detail
    );
    assert!(report.has_errors());

    // A STALE anchor (its worktree directory is gone) does NOT cover:
    // `acetone gc` sweeps such anchors, so a chunk kept alive only by
    // one dies at the next gc — fsck must still name the exposure (PR
    // #217 review Major, driven to real data loss).
    write_anchored_workspace(&repo, &manifest, "refs/acetone/worktree-anchors/wt-removed");
    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::AnchorIncomplete
                && matches!(&f.origin, fsck::Origin::Workspace { reference }
                    if reference == "refs/acetone/workspaces/legacy")),
        "a stale anchor must not cover the legacy ref: {:?}",
        report.findings
    );

    // A LIVE worktree's anchor does cover it: the legacy ref cannot be
    // upgraded by any writer, and its chunks genuinely survive gc while
    // the live peer anchors them (ADR-0063).
    std::fs::create_dir_all(repo.store().common_dir().join("worktrees").join("wt-live"))
        .expect("worktree dir");
    write_anchored_workspace(&repo, &manifest, "refs/acetone/worktree-anchors/wt-live");
    let report = fsck::check(&repo).expect("fsck");
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::AnchorIncomplete
                && matches!(&f.origin, fsck::Origin::Workspace { reference }
                    if reference == "refs/acetone/workspaces/legacy")),
        "a live worktree's anchors must cover the legacy ref: {:?}",
        report.findings
    );
}

/// The commonest legacy shape (PR #217 review round 3): a pre-ADR-0014
/// repository predates linked worktrees, so the only thing anchoring its
/// chunks is THIS worktree's own workspace tree — whose ref lives in the
/// common dir and is gc-enumerated. Coverage must include it, or fsck
/// claims chunks would be pruned that a real `git gc` demonstrably keeps.
#[test]
fn live_workspace_tree_covers_a_legacy_shared_ref() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();
    let base = repo.workspace_manifest().expect("manifest");
    let params = base.chunk_params;

    let nodes = apply_batch(
        store,
        &base.nodes.to_root(params).expect("root"),
        vec![BatchOp::Put(
            named_node("Host", "shared").encode().expect("encode"),
            NodeRecord::new([], Default::default())
                .encode()
                .expect("record"),
        )],
    )
    .expect("apply_batch");
    let mut manifest = base.clone();
    manifest.nodes = MapRoot::from_root(&nodes);

    // The live workspace anchors the state (as any save does)…
    write_anchored_workspace(&repo, &manifest, WORKTREE_WORKSPACE_REF_NAME);
    // …and a superseded legacy shared ref names the same manifest as a
    // bare blob. No linked worktrees exist — the ordinary legacy shape.
    let blob = store.put(&manifest.encode()).expect("put manifest");
    store
        .write_ref("refs/acetone/workspaces/legacy", None, &blob)
        .expect("ref");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::AnchorIncomplete),
        "the live workspace tree covers the legacy ref: {:?}",
        report.findings
    );
}

/// The narrowing that makes coverage sound (PR #217 review Major): a
/// LIVE workspace must anchor its own chunks — a peer worktree at the
/// same state must never mask an anchoring bug in acetone's own
/// writers, because both would lose the chunks together.
#[test]
fn live_workspace_must_anchor_its_own_chunks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();
    let base = repo.workspace_manifest().expect("manifest");
    let params = base.chunk_params;

    let nodes = apply_batch(
        store,
        &base.nodes.to_root(params).expect("root"),
        vec![BatchOp::Put(
            named_node("Host", "own").encode().expect("encode"),
            NodeRecord::new([], Default::default())
                .encode()
                .expect("record"),
        )],
    )
    .expect("apply_batch");
    let mut manifest = base.clone();
    manifest.nodes = MapRoot::from_root(&nodes);

    // A live peer worktree anchoring the FULL set…
    std::fs::create_dir_all(repo.store().common_dir().join("worktrees").join("peer"))
        .expect("worktree dir");
    write_anchored_workspace(&repo, &manifest, "refs/acetone/worktree-anchors/peer");
    // …must not excuse the live workspace anchoring NOTHING (the
    // incremental-anchoring bug class this check exists to catch).
    let tree = store
        .write_workspace_tree(&manifest.encode(), &[])
        .expect("unanchored workspace tree");
    store
        .overwrite_ref("refs/worktree/acetone/workspace", &tree)
        .expect("overwrite");

    let report = fsck::check(&repo).expect("fsck");
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::AnchorIncomplete
                && matches!(&f.origin, fsck::Origin::Workspace { reference }
                if reference == "refs/worktree/acetone/workspace")),
        "a live workspace's own anchoring gap must be reported: {:?}",
        report.findings
    );
}

/// The per-worktree workspace ref in pre-huo shape (bare blob) gets the
/// re-save remedy — which genuinely works for this ref, as the PR #217
/// reviewer probed.
#[test]
fn pre_huo_worktree_workspace_is_an_anchor_incomplete_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();
    let base = repo.workspace_manifest().expect("manifest");
    let params = base.chunk_params;

    let nodes = apply_batch(
        store,
        &base.nodes.to_root(params).expect("root"),
        vec![BatchOp::Put(
            named_node("Host", "prehuo").encode().expect("encode"),
            NodeRecord::new([], Default::default())
                .encode()
                .expect("record"),
        )],
    )
    .expect("apply_batch");
    let mut manifest = base.clone();
    manifest.nodes = MapRoot::from_root(&nodes);
    let blob = store.put(&manifest.encode()).expect("put manifest");
    store
        .overwrite_ref("refs/worktree/acetone/workspace", &blob)
        .expect("overwrite");

    let report = fsck::check(&repo).expect("fsck");
    let incomplete: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::AnchorIncomplete)
        .collect();
    assert_eq!(incomplete.len(), 1, "{:?}", report.findings);
    assert!(
        incomplete[0].detail.contains("pre-huo")
            && incomplete[0].detail.contains("saves the workspace"),
        "names the class and the working remedy: {}",
        incomplete[0].detail
    );
}

#[test]
fn a_root_one_level_too_tall_is_reported_and_repaired() {
    // Before acetone-i0at.7 a batch delete could store a root that is a
    // parent of one child. It reads back correctly, but a fresh build of the
    // same contents stops at the child, so the hashes differ. Forge that
    // shape and check both repairs the runbook gives: the next write to the
    // map, and a no-flag `migrate` for versions already committed.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let store = repo.store();
    let base = repo.workspace_manifest().expect("manifest");

    let key = named_node("N", "only").encode().expect("encode");
    let record = NodeRecord::new([], Default::default())
        .encode()
        .expect("rec");
    let put = BatchOp::Put(key.clone(), record);
    let canonical = apply_batch(
        store,
        &empty(store, base.chunk_params).expect("empty"),
        vec![put.clone()],
    )
    .expect("canonical tree");
    assert_eq!(canonical.height(), 1);

    let digest = canonical.hash();
    let mut parent = vec![1u8];
    parent.extend_from_slice(&1u32.to_be_bytes());
    parent.extend_from_slice(&u32::try_from(key.len()).expect("short key").to_be_bytes());
    parent.extend_from_slice(&key);
    parent.push(u8::try_from(digest.as_bytes().len()).expect("short digest"));
    parent.extend_from_slice(digest.as_bytes());
    let tall = acetone_prolly::Root::new(
        store.put(&parent).expect("put"),
        canonical.height() + 1,
        base.chunk_params,
    )
    .expect("root");

    let mut manifest = base.clone();
    manifest.nodes = MapRoot::from_root(&tall);
    write_anchored_workspace(&repo, &manifest, "refs/acetone/workspaces/tall");
    let report = fsck::check(&repo).expect("fsck");
    let kinds: Vec<_> = report.findings.iter().map(|f| &f.kind).collect();
    assert_eq!(kinds, [&FindingKind::HistoryIndependence]);
    assert!(report.has_errors());

    let rewritten = apply_batch(store, &tall, vec![put]).expect("write");
    assert_eq!(rewritten, canonical, "any write to the map repairs it");

    store
        .delete_ref("refs/acetone/workspaces/tall")
        .expect("drop the extra workspace");
    write_anchored_workspace(&repo, &manifest, WORKTREE_WORKSPACE_REF_NAME);
    repo.begin_write()
        .expect("begin")
        .commit("a tall tree", &[], None)
        .expect("commit");
    assert!(fsck::check(&repo).expect("fsck").has_errors());
    rewrite_history(&repo, &Rechunk::new(base.chunk_params)).expect("migrate");
    let migrated = repo.workspace_manifest().expect("manifest");
    assert_eq!(migrated.nodes, MapRoot::from_root(&canonical));
    let report = fsck::check(&repo).expect("fsck");
    assert!(!report.has_errors(), "{:?}", report.findings);
}

/// Put `nodes` in the workspace's nodes map without the checks of a save, as a
/// version before ADR-0094 could, in the storage format it had.
fn save_unchecked(repo: &Repository, nodes: &[(NodeKey, NodeRecord)]) {
    let mut manifest = repo.workspace_manifest().expect("manifest");
    let params = manifest.chunk_params;
    let root = manifest.nodes.to_root(params).expect("root");
    let ops: Vec<BatchOp> = nodes
        .iter()
        .map(|(key, record)| {
            BatchOp::Put(key.encode().expect("key"), record.encode().expect("record"))
        })
        .collect();
    let root = apply_batch(repo.store(), &root, ops).expect("apply");
    manifest.nodes = MapRoot::from_root(&root);
    manifest.secondary_labels = LabelMap::Unrecorded;
    write_anchored_workspace(repo, &manifest, WORKTREE_WORKSPACE_REF_NAME);
}

fn declare(repo: &Repository, name: &str, key: &[&str]) {
    use acetone_model::schema::{LabelDef, PropertyType, SchemaEntry};
    let mut tx = repo.begin_write().expect("begin");
    let key: Vec<String> = key.iter().map(|name| (*name).to_owned()).collect();
    let types = key.iter().map(|name| (name.clone(), PropertyType::String));
    let types = types.collect();
    tx.put_schema(&SchemaEntry::Label {
        name: name.into(),
        def: LabelDef::new(key, types, [], []).expect("label"),
    })
    .expect("schema");
    tx.save().expect("save");
}

fn key_findings(repo: &Repository) -> Vec<fsck::Finding> {
    let report = fsck::check(repo).expect("fsck");
    assert!(!report.has_errors(), "{:?}", report.findings);
    for finding in &report.findings {
        assert_eq!(finding.kind, FindingKind::ConstraintViolation);
        assert_eq!(finding.severity, Severity::Advisory);
        assert_eq!(finding.map, Some(MapId::Nodes));
    }
    report.findings
}

/// A node an earlier version let contradict its label's key is named, with what
/// is wrong and what to do (ADR-0094, acetone-dxhx.13).
#[test]
fn a_node_that_contradicts_its_labels_key_is_a_named_advisory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    declare(&repo, "Host", &["name"]);
    let two = ["1", "2"].map(|v| Value::String(v.into())).to_vec();
    let two = NodeKey::new("Host", two).expect("key");
    save_unchecked(
        &repo,
        &[
            // Sound: nothing repeated, the same value repeated, no declaration.
            (
                named_node("Host", "plain"),
                record(&[("os", Value::Int(1))]),
            ),
            (
                named_node("Host", "same"),
                record(&[("name", Value::String("same".into()))]),
            ),
            (named_node("Loose", "x"), record(&[("name", Value::Null)])),
            // Not: another value, a null, a key of another length.
            (
                named_node("Host", "other"),
                record(&[("name", Value::String("else".into()))]),
            ),
            (
                named_node("Host", "hidden"),
                record(&[("name", Value::Null)]),
            ),
            (two.clone(), record(&[])),
        ],
    );

    let findings = key_findings(&repo);
    let details: Vec<&str> = findings.iter().map(|f| f.detail.as_str()).collect();
    assert_eq!(details.len(), 3, "{details:?}");
    for (node, wrong) in [
        ("[\"other\"]", "holds \"name\" = \"else\""),
        ("[\"hidden\"]", "holds \"name\" = null"),
        (
            "[\"1\", \"2\"]",
            "has 2 key values, but the key is (\"name\")",
        ),
    ] {
        assert!(
            details
                .iter()
                .any(|d| d.contains(node) && d.contains(wrong) && d.ends_with("replace the node")),
            "{node}: {details:?}"
        );
    }

    // The advice works, and leaves the commit that holds them reported.
    let tx = repo.begin_write().expect("begin");
    tx.commit("as an earlier version left it", &[], None)
        .expect("commit");
    let mut tx = repo.begin_write().expect("begin");
    for key in [named_node("Host", "other"), named_node("Host", "hidden")] {
        tx.delete_node(&key).expect("delete");
        tx.put_node(&key, &record(&[])).expect("put");
    }
    tx.delete_node(&two).expect("delete");
    tx.save().expect("the repair is accepted");
    let findings = key_findings(&repo);
    assert_eq!(findings.len(), 3, "{findings:?}");
    for finding in &findings {
        assert!(matches!(finding.origin, fsck::Origin::Commit { .. }));
        assert!(
            finding.detail.ends_with("only a later one"),
            "{}",
            finding.detail
        );
    }
}

/// The report names 20 and counts the rest.
#[test]
fn many_nodes_that_contradict_a_key_are_counted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    declare(&repo, "Host", &["name"]);
    let nodes = |n: usize| -> Vec<_> {
        (0..n)
            .map(|i| {
                (
                    named_node("Host", &format!("h{i:02}")),
                    record(&[("name", Value::Null)]),
                )
            })
            .collect()
    };
    save_unchecked(&repo, &nodes(20));
    assert_eq!(key_findings(&repo).len(), 20);
    save_unchecked(&repo, &nodes(23));
    let findings = key_findings(&repo);
    assert_eq!(findings.len(), 21);
    assert!(findings[20].detail.starts_with("… and 3 more of this kind"));
}

/// So does the map of secondary labels: a commit that anchors all but its chunk
/// is named, beside one of the same graph that anchors it.
#[test]
fn an_unanchored_map_of_secondary_labels_is_an_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let mut tx = repo.begin_write().expect("begin");
    let labelled = NodeRecord::new(["Extra".to_owned()], Default::default());
    tx.put_node(&named_node("Host", "a"), &labelled)
        .expect("put");
    tx.commit("labelled", &[], None).expect("commit");
    let manifest = repo.workspace_manifest().expect("manifest");
    let labels = manifest.secondary_labels.root().expect("a map").hash;
    let mut anchors = map_chunks(&repo, &manifest);
    assert!(anchors.remove(&labels));
    let anchors: Vec<Hash> = anchors.into_iter().collect();
    let bytes = manifest.encode();
    let mut partial = NewCommit::new(&bytes, "s", "all but one");
    partial.anchors = &anchors;
    let store = repo.store();
    let tip = store.create_commit(&partial).expect("create commit");
    store
        .write_ref("refs/heads/partial", None, &tip)
        .expect("branch ref");

    let report = fsck::check(&repo).expect("fsck");
    let incomplete = report
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::AnchorIncomplete);
    assert_eq!(incomplete.count(), 1, "{:?}", report.findings);
}
