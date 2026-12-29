//! Derived maps are exactly what their source implies (Load-Bearing
//! Invariant 5): `fsck` fails when one is not, `reindex` repairs the
//! workspace, and a history rewrite repairs committed versions
//! (acetone-i0at.3).

use std::collections::BTreeMap;
use std::path::Path;

use acetone_graph::fsck::{self, Finding, FindingKind, MapId, Severity};
use acetone_graph::merge::MergeOutcome;
use acetone_graph::repo::{InitOptions, Repository, WORKTREE_WORKSPACE_REF};
use acetone_graph::{GraphError, Rechunk, rewrite_history};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, IndexEntry, NodeKey};
use acetone_model::manifest::{Manifest, MapRoot};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, SchemaEntry};
use acetone_prolly::{BatchOp, ChunkParams, apply_batch, bulk_load, reachable_chunks, scan};

const INDEX: &str = "host_region";
const NODES: i64 = 200;

fn host(id: i64) -> NodeKey {
    NodeKey::new("Host", vec![Value::Int(id)]).expect("node key")
}

fn region(name: &str) -> NodeRecord {
    let props = BTreeMap::from([("region".to_owned(), Value::String(name.into()))]);
    NodeRecord::new([], props)
}

/// A committed graph with one index and one edge per node, big enough that
/// each derived map spans several chunks.
fn seeded(dir: &Path) -> Repository {
    let repo = Repository::init(&dir.join("g.git"), InitOptions::default()).expect("init");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::Label {
        name: "Host".into(),
        def: LabelDef::new(vec!["id".into()], BTreeMap::new(), vec![], vec![]).expect("label"),
    })
    .expect("declare label");
    tx.put_schema(&SchemaEntry::Index {
        name: INDEX.into(),
        def: IndexDef::new("Host", vec!["region".into()]).expect("index"),
    })
    .expect("declare index");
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
        other => panic!("{other} is not a derived map"),
    };
    *slot = damage(repo, params, map, slot, fault);
    manifest
}

fn set_workspace(repo: &Repository, manifest: &Manifest) {
    let mut anchors = Vec::new();
    let maps = [
        &manifest.schema,
        &manifest.nodes,
        &manifest.edges_fwd,
        &manifest.edges_rev,
    ];
    for map in maps.into_iter().chain(manifest.indexes.values()) {
        let root = map.to_root(manifest.chunk_params).expect("root");
        anchors.extend(reachable_chunks(repo.store(), &root).expect("chunks"));
    }
    anchors.sort();
    anchors.dedup();
    let store = repo.store();
    let tree = store
        .write_workspace_tree(&manifest.encode(), &anchors)
        .expect("workspace tree");
    store
        .overwrite_ref(WORKTREE_WORKSPACE_REF, &tree)
        .expect("workspace ref");
}

fn cases() -> impl Iterator<Item = (MapId, FindingKind, Fault, &'static str)> {
    let maps = [
        (MapId::EdgesRev, FindingKind::EdgeAsymmetry),
        (MapId::Index(INDEX.into()), FindingKind::IndexInconsistency),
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

fn only_finding(repo: &Repository) -> Finding {
    let mut findings = fsck::check(repo).expect("fsck").findings;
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
