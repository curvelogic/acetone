//! Derived maps are exactly what their source implies (Load-Bearing
//! Invariant 5): `fsck` fails when one is not, `reindex` repairs the
//! workspace, and a history rewrite repairs committed versions
//! (acetone-i0at.3).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::common::{host, map_chunks, set_workspace};
use acetone_graph::fsck::{self, Finding, FindingKind, MapId, Severity};
use acetone_graph::merge::MergeOutcome;
use acetone_graph::repo::{InitOptions, Repository};
use acetone_graph::{GraphError, Rechunk, rewrite_history};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, IndexEntry, LabelEntry};
use acetone_model::manifest::{LabelMap, Manifest, MapRoot};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_prolly::{BatchOp, ChunkParams, apply_batch, bulk_load, scan};
use acetone_store::{CommitStore, Hash, NewCommit};

const INDEX: &str = "host_region";
const NODES: i64 = 200;

fn region(name: &str) -> NodeRecord {
    let props = BTreeMap::from([("region".to_owned(), Value::String(name.into()))]);
    NodeRecord::new(["Placed".to_owned()], props)
}

/// A committed graph with one index, and one edge and one secondary label per
/// node, big enough that
/// each derived map spans several chunks.
fn seeded(dir: &Path) -> Repository {
    let repo = Repository::init(&dir.join("graph.git"), InitOptions::default()).expect("init");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::Label {
        name: "Host".into(),
        def: LabelDef::new(
            vec!["id".into()],
            [("id".to_owned(), PropertyType::Int)].into(),
            vec![],
            vec![],
        )
        .expect("label"),
    })
    .expect("declare label");
    tx.put_schema(&SchemaEntry::Index {
        name: INDEX.into(),
        def: IndexDef::new("Host", vec!["region".into()]).expect("index"),
    })
    .expect("declare index");
    tx.put_schema(&SchemaEntry::RelType {
        name: "LINK".into(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("relationship type"),
    })
    .expect("declare relationship type");
    for id in 0..NODES {
        tx.put_node(&host(id), &region(&format!("region-{}", id % 7)))
            .expect("node");
    }
    for id in 0..NODES {
        let edge = EdgeKey::new(host(id), "LINK", host((id * 7) % NODES), Value::Null);
        tx.put_edge(&edge.expect("edge key"), &EdgeRecord::default())
            .expect("edge");
    }
    tx.commit("seed", &[], None).expect("commit");
    assert!(fsck::check(&repo).expect("fsck").is_clean());
    repo
}

#[derive(Debug, Clone, Copy)]
enum Fault {
    MissingEntry,
    StaleEntry,
    UndecodableEntry,
    WrongValue,
    NonCanonicalTree,
}

const FAULTS: [(Fault, &str); 5] = [
    (Fault::MissingEntry, "entries: 1 missing;"),
    (Fault::StaleEntry, "entries: 1 stale;"),
    (Fault::UndecodableEntry, "does not decode"),
    (
        Fault::WrongValue,
        "entries: 1 with a value where none belongs;",
    ),
    (Fault::NonCanonicalTree, "not the canonical one"),
];

/// A good entry for `map` that its source does not imply.
fn stale_key(map: &MapId) -> Vec<u8> {
    let key = if *map == MapId::EdgesRev {
        let edge = EdgeKey::new(host(0), "LINK", host(1), Value::Null);
        edge.expect("edge key").encode_rev()
    } else if *map == MapId::SecondaryLabels {
        LabelEntry::new("Elsewhere", host(0)).encode()
    } else {
        let value = vec![Value::String("nowhere".into())];
        let entry = IndexEntry::new("Host", vec!["region".into()], value, host(0));
        entry.expect("index entry").encode()
    };
    key.expect("encode")
}

/// `root`, the root of `map`, with `fault` injected.
fn damage(
    repo: &Repository,
    params: ChunkParams,
    map: &MapId,
    root: &MapRoot,
    fault: Fault,
) -> MapRoot {
    let store = repo.store();
    let root = root.to_root(params).expect("root");
    let entries: Vec<(Vec<u8>, Vec<u8>)> = scan(store, &root, ..)
        .expect("scan")
        .map(|item| item.map(|(k, v)| (k.to_vec(), v.to_vec())))
        .collect::<Result<_, _>>()
        .expect("entries");
    let middle = entries[entries.len() / 2].0.clone();
    let op = match fault {
        Fault::MissingEntry => BatchOp::Delete(middle),
        Fault::StaleEntry => BatchOp::Put(stale_key(map), Vec::new()),
        Fault::UndecodableEntry => BatchOp::Put([middle, vec![0]].concat(), Vec::new()),
        Fault::WrongValue => BatchOp::Put(middle, b"x".to_vec()),
        Fault::NonCanonicalTree => {
            let other = ChunkParams::new(64, 6, 512).expect("params");
            let tree = bulk_load(store, other, entries).expect("other tree");
            return MapRoot::from_root(&tree);
        }
    };
    MapRoot::from_root(&apply_batch(store, &root, vec![op]).expect("apply"))
}

/// The healthy manifest with one derived map damaged.
fn damaged(repo: &Repository, map: &MapId, fault: Fault) -> Manifest {
    let mut manifest = repo.workspace_manifest().expect("manifest");
    let params = manifest.chunk_params;
    let slot = match map {
        MapId::EdgesRev => &mut manifest.edges_rev,
        MapId::Index(name) => manifest.indexes.get_mut(name).expect("index map"),
        MapId::SecondaryLabels => match &mut manifest.secondary_labels {
            LabelMap::Stored(root) => root,
            other => panic!("{other:?}"),
        },
        other => panic!("{other} is not a derived map"),
    };
    *slot = damage(repo, params, map, slot, fault);
    manifest
}

fn cases() -> impl Iterator<Item = (MapId, FindingKind, Fault, &'static str)> {
    let maps = [
        (MapId::EdgesRev, FindingKind::EdgeAsymmetry),
        (MapId::Index(INDEX.into()), FindingKind::IndexInconsistency),
        (MapId::SecondaryLabels, FindingKind::LabelInconsistency),
    ];
    maps.into_iter().flat_map(|(map, kind)| {
        FAULTS.map(|(fault, says)| {
            let kind = match fault {
                Fault::UndecodableEntry => FindingKind::UndecodableRecord,
                _ => kind.clone(),
            };
            (map.clone(), kind, fault, says)
        })
    })
}

/// The one fault. A map that does not decode keeps other checks from running,
/// and fsck says so too.
fn only_finding(repo: &Repository) -> Finding {
    let mut findings = fsck::check(repo).expect("fsck").findings;
    findings.retain(|f| f.kind != FindingKind::Unverified);
    assert_eq!(findings.len(), 1, "{findings:?}");
    findings.remove(0)
}

#[test]
fn every_fault_in_a_derived_map_is_an_error_and_reindex_repairs_it() {
    for (map, kind, fault, says) in cases() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = seeded(dir.path());
        let healthy = repo.workspace_manifest().expect("manifest");
        set_workspace(&repo, &damaged(&repo, &map, fault));

        let finding = only_finding(&repo);
        assert_eq!(finding.kind, kind, "{map} {fault:?}");
        assert_eq!(finding.severity, Severity::Error, "{map} {fault:?}");
        assert_eq!(finding.map, Some(map.clone()));
        assert!(finding.detail.contains(says), "{fault:?}: {finding}");

        repo.reindex().expect("reindex");
        assert_eq!(repo.workspace_manifest().expect("manifest"), healthy);
        assert!(fsck::check(&repo).expect("fsck").is_clean());
    }
}

#[test]
fn a_history_rewrite_repairs_derived_maps_in_committed_versions() {
    for (map, kind, fault, _) in cases() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = seeded(dir.path());
        let healthy = repo.workspace_manifest().expect("manifest");
        set_workspace(&repo, &damaged(&repo, &map, fault));
        let commit = |message| {
            let tx = repo.begin_write().expect("begin");
            tx.commit(message, &[], None).expect("commit")
        };
        commit("damaged");
        // reindex mends the tip, not the commit behind it.
        repo.reindex().expect("reindex");
        commit("reindexed");
        let finding = only_finding(&repo);
        assert_eq!(finding.kind, kind);
        assert!(matches!(finding.origin, fsck::Origin::Commit { .. }));

        rewrite_history(&repo, &Rechunk::new(healthy.chunk_params)).expect("migrate");
        assert!(fsck::check(&repo).expect("fsck").is_clean(), "{map}");
        assert_eq!(repo.workspace_manifest().expect("manifest"), healthy);
    }
}

/// The map of secondary labels is left out exactly when it is empty. Left out of
/// a graph that has such labels, a query would miss nodes.
#[test]
fn a_map_of_secondary_labels_wrongly_left_out_or_kept_is_an_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(dir.path());
    let healthy = repo.workspace_manifest().expect("manifest");
    let check = |bad: Manifest, healthy: &Manifest, says: &str| {
        set_workspace(&repo, &bad);
        let finding = only_finding(&repo);
        assert_eq!(finding.kind, FindingKind::LabelInconsistency);
        assert_eq!(finding.map, Some(MapId::SecondaryLabels));
        assert_eq!(finding.severity, Severity::Error);
        assert!(finding.detail.contains(says), "{finding}");
        assert!(finding.detail.contains("acetone reindex"), "{finding}");
        repo.reindex().expect("reindex");
        assert_eq!(repo.workspace_manifest().expect("manifest"), *healthy);
        assert!(fsck::check(&repo).expect("fsck").is_clean());
    };
    let left_out = Manifest {
        secondary_labels: LabelMap::Empty,
        ..healthy.clone()
    };
    check(left_out, &healthy, "200 missing");

    // With no secondary label left, the map goes.
    let mut tx = repo.begin_write().expect("begin");
    for id in 0..NODES {
        let props = region("one").properties().clone();
        tx.put_node(&host(id), &NodeRecord::new([], props))
            .expect("node");
    }
    tx.commit("no labels", &[], None).expect("commit");
    let healthy = repo.workspace_manifest().expect("manifest");
    assert_eq!(healthy.secondary_labels, LabelMap::Empty);
    let empty = acetone_prolly::empty(repo.store(), healthy.chunk_params).expect("empty");
    let kept = Manifest {
        secondary_labels: LabelMap::Stored(MapRoot::from_root(&empty)),
        ..healthy.clone()
    };
    check(kept, &healthy, "it is empty");
}

/// A version-1 manifest of the same nodes, which has no map to check and is
/// checked first, does not hide that a version-2 one wrongly lacks it.
#[test]
fn a_map_left_out_of_a_commit_is_found_beside_a_version_1_workspace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(dir.path());
    let healthy = repo.workspace_manifest().expect("manifest");
    let with = |secondary_labels| Manifest {
        secondary_labels,
        ..healthy.clone()
    };
    set_workspace(&repo, &with(LabelMap::Empty));
    let tx = repo.begin_write().expect("begin");
    tx.commit("no map", &[], None).expect("commit");
    set_workspace(&repo, &with(LabelMap::Unrecorded));
    let finding = only_finding(&repo);
    assert_eq!(finding.kind, FindingKind::LabelInconsistency);
    assert!(matches!(finding.origin, fsck::Origin::Commit { .. }));
}

#[test]
fn reindex_is_refused_during_a_merge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(dir.path());
    let write = |value: &str| {
        let mut tx = repo.begin_write().expect("begin");
        tx.put_node(&host(1), &region(value)).expect("node");
        tx.commit(value, &[], None).expect("commit");
    };
    repo.create_branch("other", None).expect("branch");
    write("ours");
    repo.checkout_branch("other").expect("checkout");
    write("theirs");
    repo.checkout_branch("main").expect("checkout");
    let outcome = repo.merge("other", "merge").expect("merge");
    assert!(matches!(outcome, MergeOutcome::Conflicts(_)));

    let before = repo.workspace_manifest().expect("manifest");
    assert!(matches!(repo.reindex(), Err(GraphError::MergeInProgress)));
    assert_eq!(repo.workspace_manifest().expect("manifest"), before);
}

#[test]
fn a_history_rewrite_names_the_commit_it_cannot_rewrite() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(dir.path());
    let mut manifest = repo.workspace_manifest().expect("manifest");
    let root = manifest.nodes.to_root(manifest.chunk_params).expect("root");
    let key = host(1).encode().expect("key");
    let op = BatchOp::Put(key, b"not a record".to_vec());
    let nodes = apply_batch(repo.store(), &root, vec![op]).expect("apply");
    manifest.nodes = MapRoot::from_root(&nodes);
    set_workspace(&repo, &manifest);
    let tx = repo.begin_write().expect("begin");
    let commit = tx.commit("undecodable", &[], None).expect("commit");

    let error = rewrite_history(&repo, &Rechunk::new(manifest.chunk_params))
        .expect_err("an index cannot be derived from a record that does not decode");
    assert!(error.to_string().contains(&commit.to_hex()), "{error}");
    let head = repo.head_commit().expect("head");
    assert_eq!(head, Some(commit), "no ref moves");
}

/// Every file under `dir`, with its contents.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            let contents = std::fs::read(&path).expect("read");
            found.insert(path, contents);
        }
    }
    found
}

#[test]
fn fsck_writes_nothing_to_the_repository() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(dir.path());
    let before = files(dir.path());
    assert!(fsck::check(&repo).expect("fsck").is_clean());
    assert!(files(dir.path()) == before, "fsck of a sound graph wrote");

    // With a forward edge gone, the reverse map fsck works out is one the
    // store does not hold.
    let mut manifest = repo.workspace_manifest().expect("manifest");
    let params = manifest.chunk_params;
    let map = MapId::EdgesFwd;
    manifest.edges_fwd = damage(
        &repo,
        params,
        &map,
        &manifest.edges_fwd,
        Fault::MissingEntry,
    );
    set_workspace(&repo, &manifest);
    let before = files(dir.path());
    only_finding(&repo);
    assert!(files(dir.path()) == before, "fsck of a damaged graph wrote");

    // Nor has it ever held the canonical tree of these nodes: one is gone,
    // and the rest are chunked under other parameters.
    let root = manifest.nodes.to_root(params).expect("root");
    let rest: Vec<(Vec<u8>, Vec<u8>)> = scan(repo.store(), &root, ..)
        .expect("scan")
        .skip(1)
        .map(|item| item.map(|(k, v)| (k.to_vec(), v.to_vec())))
        .collect::<Result<_, _>>()
        .expect("entries");
    let other = ChunkParams::new(64, 6, 512).expect("params");
    let tree = bulk_load(repo.store(), other, rest).expect("other tree");
    manifest.nodes = MapRoot::from_root(&tree);
    set_workspace(&repo, &manifest);
    let before = files(dir.path());
    let findings = fsck::check(&repo).expect("fsck").findings;
    assert!(
        findings
            .iter()
            .any(|f| { f.kind == FindingKind::HistoryIndependence && f.map == Some(MapId::Nodes) }),
        "{findings:?}"
    );
    assert!(
        files(dir.path()) == before,
        "the canonical-form check wrote"
    );
}

/// The same pair of edge maps is right under one version's chunk parameters
/// and wrong under another's, so having checked one says nothing of the other.
#[test]
fn edge_maps_are_checked_again_under_other_chunk_parameters() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(dir.path());
    let mut manifest = repo.workspace_manifest().expect("manifest");
    manifest.chunk_params = ChunkParams::new(64, 6, 512).expect("params");
    // The sound workspace is checked first. A write transaction would refuse
    // these parameters, so the commit is made in the store.
    let store = repo.store();
    let bytes = manifest.encode();
    let anchors: Vec<Hash> = map_chunks(&repo, &manifest).into_iter().collect();
    let mut new = NewCommit::new(&bytes, "", "other parameters");
    new.anchors = &anchors;
    let commit = store.create_commit(&new).expect("commit");
    store
        .overwrite_ref("refs/heads/other", &commit)
        .expect("branch");

    let report = fsck::check(&repo).expect("fsck");
    let asymmetries = report
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::EdgeAsymmetry);
    assert_eq!(asymmetries.count(), 1, "{:?}", report.findings);
}
