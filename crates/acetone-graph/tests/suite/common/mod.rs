//! What the tests share: fixtures, repositories as earlier versions stored
//! them, and the check that a repository a test has worked on is sound.

mod fixtures;
pub mod graphs;
pub mod stored;
pub mod stored_schema;

pub use fixtures::*;

use std::collections::{BTreeMap, BTreeSet};

use acetone_graph::fsck::FindingKind;
use acetone_graph::repo::{Repository, WORKTREE_WORKSPACE_REF};
use acetone_model::Value;
use acetone_model::display::format_node_key;
use acetone_model::graph_keys::{EdgeKey, GraphKeyError, IndexEntry, LabelEntry, NodeKey};
use acetone_model::keys::KeyEncodeError;
use acetone_model::manifest::{LabelMap, Manifest, MapRoot};
use acetone_model::records::NodeRecord;
use acetone_model::schema::{IndexDef, PropertyType, SchemaEntry};
use acetone_prolly::reachable_chunks;
use acetone_store::Hash;

/// Assert that fsck finds nothing wrong and the derived maps are right.
#[track_caller]
pub fn assert_sound(repo: &Repository) {
    let report = acetone_graph::fsck(repo).expect("fsck");
    // Some suites store a label with no type for its key, as 0.7.0 did.
    let faults = report.findings.iter();
    let mut faults = faults.filter(|f| f.kind != FindingKind::UntypedKey);
    assert!(faults.next().is_none(), "fsck: {:?}", report.findings);
    assert_derived_maps_match(repo);
}

/// Assert that every derived map of the workspace is the one its source maps
/// give (Invariant #5).
///
/// The maps are rebuilt here from the nodes, the forward edges and the schema,
/// without the engine's own index code, so a fault that maintenance, `reindex`
/// and fsck share still shows. Nothing is written to the repository.
#[track_caller]
pub fn assert_derived_maps_match(repo: &Repository) {
    assert_derived_maps_of(repo, &workspace_manifest(repo));
}

/// [`assert_derived_maps_match`] for any manifest with the workspace's schema.
#[track_caller]
pub fn assert_derived_maps_of(repo: &Repository, manifest: &Manifest) {
    let workspace = repo.workspace_snapshot().expect("workspace");
    assert_eq!(manifest.schema, workspace.manifest().schema);
    let scan = |root: &MapRoot| {
        let root = root.to_root(manifest.chunk_params).expect("root");
        acetone_prolly::scan(repo.store(), &root, ..)
            .expect("scan")
            .map(|item| item.expect("entry"))
            .collect::<Vec<_>>()
    };
    let nodes: Vec<(NodeKey, NodeRecord)> = scan(&manifest.nodes)
        .iter()
        .map(|(key, value)| {
            let key = NodeKey::decode(key).expect("node key");
            (key, NodeRecord::decode(value).expect("node record"))
        })
        .collect();
    let mut indexes = BTreeMap::new();
    let mut label_keys = BTreeMap::new();
    for entry in workspace.schema_entries().expect("schema") {
        match entry {
            SchemaEntry::Label { name, def } => {
                label_keys.insert(name, def.key().to_vec());
            }
            SchemaEntry::Index { name, def } => {
                indexes.insert(name, def);
            }
            SchemaEntry::RelType { .. } => {}
        }
    }

    let reverse = scan(&manifest.edges_fwd)
        .iter()
        .map(|(key, _)| EdgeKey::decode_fwd(key).expect("edge key"))
        .map(|key| key.encode_rev().expect("reverse key"))
        .collect();
    let shown = |key: &[u8]| format!("{:?}", EdgeKey::decode_rev(key));
    assert_map(
        repo,
        manifest,
        "edges_rev",
        &manifest.edges_rev,
        reverse,
        shown,
    );

    let bearers: BTreeSet<Vec<u8>> = nodes
        .iter()
        .flat_map(|(key, record)| {
            let labels = record.secondary_labels().iter();
            labels.map(|label| LabelEntry::new(label, key.clone()))
        })
        .map(|entry| entry.encode().expect("label entry"))
        .collect();
    let shown = |key: &[u8]| format!("{:?}", LabelEntry::decode(key));
    match &manifest.secondary_labels {
        // Storage format 1 has no such map.
        LabelMap::Unrecorded => {}
        LabelMap::Empty => assert!(bearers.is_empty(), "no map for {bearers:?}"),
        LabelMap::Stored(root) => {
            assert!(!bearers.is_empty(), "an empty map is not stored");
            assert_map(repo, manifest, "secondary_labels", root, bearers, shown);
        }
    }

    if manifest.secondary_labels != LabelMap::Unrecorded {
        assert_mistyped_labels(repo, manifest);
    }

    let stored: Vec<_> = manifest.indexes.keys().collect();
    let declared: Vec<_> = indexes.keys().collect();
    assert_eq!(stored, declared, "the index maps are the declared ones");
    for (name, def) in &indexes {
        let entries = nodes
            .iter()
            .filter_map(|(key, record)| index_entry(def, &label_keys, key, record))
            .collect();
        let shown = |key: &[u8]| match IndexEntry::decode(key) {
            Ok(entry) => format!("{:?} -> {}", entry.values(), format_node_key(entry.node())),
            Err(e) => format!("{e}: {key:?}"),
        };
        assert_map(
            repo,
            manifest,
            name,
            &manifest.indexes[name],
            entries,
            shown,
        );
    }
}

/// Assert that `manifest`, which has the workspace's schema, lists the labels
/// that a node contradicts, and no others (ADR-0141, ADR-0142).
#[track_caller]
pub fn assert_mistyped_labels(repo: &Repository, manifest: &Manifest) {
    let workspace = repo.workspace_snapshot().expect("workspace");
    let mut label_keys = BTreeMap::new();
    let mut label_types = BTreeMap::new();
    for entry in workspace.schema_entries().expect("schema") {
        if let SchemaEntry::Label { name, def } = entry {
            label_keys.insert(name.clone(), def.key().to_vec());
            label_types.insert(name, def.types().clone());
        }
    }
    let root = manifest.nodes.to_root(manifest.chunk_params).expect("root");
    let nodes = acetone_prolly::scan(repo.store(), &root, ..).expect("scan");
    let nodes = nodes.map(|item| {
        let (key, value) = item.expect("entry");
        let key = NodeKey::decode(&key).expect("node key");
        (key, NodeRecord::decode(&value).expect("node record"))
    });
    let mut mistyped = BTreeSet::new();
    for (key, record) in nodes {
        // Each key property has one value in the key, and no other beside it.
        if let Some(names) = label_keys.get(key.label()) {
            let values: BTreeMap<_, _> = names.iter().zip(key.key()).collect();
            let sound = names.len() == key.key().len()
                && !names.is_empty()
                && record
                    .properties()
                    .iter()
                    .all(|(name, beside)| values.get(name).is_none_or(|value| *value == beside));
            if !sound {
                mistyped.insert(key.label().to_owned());
            }
        }
        let properties = properties_of(&label_keys, &key, &record);
        let others = record.secondary_labels().iter().map(String::as_str);
        for label in others.chain([key.label()]) {
            let types = label_types.get(label).into_iter().flatten();
            for (name, declared) in types {
                let value = properties.get(name.as_str());
                // An integer is a value of a float, and a null of anything.
                if value.is_some_and(|value| match PropertyType::of(value) {
                    None => false,
                    Some(PropertyType::Int) => {
                        !matches!(declared, PropertyType::Int | PropertyType::Float)
                    }
                    Some(actual) => actual != *declared,
                }) {
                    mistyped.insert(label.to_owned());
                }
            }
        }
    }
    assert_eq!(manifest.mistyped_labels, mistyped);
}

/// The properties of `node`: a key property is in its key, and any other in its
/// record.
fn properties_of<'a>(
    label_keys: &'a BTreeMap<String, Vec<String>>,
    node: &'a NodeKey,
    record: &'a NodeRecord,
) -> BTreeMap<&'a str, &'a Value> {
    let mut properties: BTreeMap<&str, &Value> = record
        .properties()
        .iter()
        .map(|(name, value)| (name.as_str(), value))
        .collect();
    if let Some(names) = label_keys.get(node.label()) {
        properties.extend(names.iter().map(String::as_str).zip(node.key()));
    }
    properties
}

/// The entry `node` has in the index `def`, by the rules of spec §3.3: the
/// node bears the label, as its primary one or another, and has a value for
/// every property. A NaN cannot be a key, so it gives no entry.
fn index_entry(
    def: &IndexDef,
    label_keys: &BTreeMap<String, Vec<String>>,
    node: &NodeKey,
    record: &NodeRecord,
) -> Option<Vec<u8>> {
    let labels = record.secondary_labels();
    if node.label() != def.label() && !labels.iter().any(|label| label == def.label()) {
        return None;
    }
    let properties = properties_of(label_keys, node, record);
    let values = def
        .properties()
        .iter()
        .map(|name| match properties.get(name.as_str()) {
            None | Some(Value::Null) => None,
            Some(value) => Some((*value).clone()),
        })
        .collect::<Option<Vec<Value>>>()?;
    let entry = IndexEntry::new(def.label(), def.properties().to_vec(), values, node.clone());
    match entry.expect("index entry").encode() {
        Ok(key) => Some(key),
        Err(GraphKeyError::Encode(KeyEncodeError::NanNotPermitted)) => None,
        Err(e) => panic!("{} has a value no key can hold: {e}", format_node_key(node)),
    }
}

/// Assert that the stored map holds exactly `want`, each key with no value,
/// and has the root that a tree built from `want` has.
#[track_caller]
fn assert_map(
    repo: &Repository,
    manifest: &Manifest,
    name: &str,
    stored: &MapRoot,
    want: BTreeSet<Vec<u8>>,
    shown: impl Fn(&[u8]) -> String,
) {
    let params = manifest.chunk_params;
    let root = stored.to_root(params).expect("root");
    let got: BTreeSet<Vec<u8>> = acetone_prolly::scan(repo.store(), &root, ..)
        .expect("scan")
        .map(|item| item.expect("entry").0.to_vec())
        .collect();
    let list = |keys: &mut dyn Iterator<Item = &Vec<u8>>| {
        keys.map(|key| shown(key)).collect::<Vec<_>>().join("\n  ")
    };
    assert!(
        got == want,
        "{name} does not match its source\nmissing:\n  {}\nstale:\n  {}",
        list(&mut want.difference(&got)),
        list(&mut got.difference(&want)),
    );
    // The hasher keeps no chunks, so this adds nothing to the repository.
    let entries = want.into_iter().map(|key| Ok((key, [0u8; 0])));
    let rebuilt = acetone_prolly::build_sorted(&repo.store().chunk_hasher(), params, entries)
        .expect("rebuild");
    assert_eq!(
        *stored,
        MapRoot::from_root(&rebuilt),
        "{name} has the right keys, but with values or in a tree of another shape"
    );
}

/// The root of every map `manifest` has.
pub fn map_roots(manifest: &Manifest) -> Vec<MapRoot> {
    let maps = [
        &manifest.schema,
        &manifest.nodes,
        &manifest.edges_fwd,
        &manifest.edges_rev,
    ];
    maps.into_iter()
        .chain(manifest.indexes.values())
        .chain(&manifest.conflicts)
        .chain(manifest.secondary_labels.root())
        .copied()
        .collect()
}

/// Every chunk of every map `manifest` has, each once.
pub fn map_chunks(repo: &Repository, manifest: &Manifest) -> BTreeSet<Hash> {
    let roots = map_roots(manifest).into_iter();
    roots
        .flat_map(|root| {
            let root = root.to_root(manifest.chunk_params).expect("root");
            reachable_chunks(repo.store(), &root).expect("chunks")
        })
        .collect()
}

/// Make `manifest` the workspace, with every chunk of its maps anchored.
pub fn set_workspace(repo: &Repository, manifest: &Manifest) {
    let anchors: Vec<Hash> = map_chunks(repo, manifest).into_iter().collect();
    let store = repo.store();
    let tree = store
        .write_workspace_tree(&manifest.encode(), &anchors)
        .expect("workspace tree");
    store
        .overwrite_ref(WORKTREE_WORKSPACE_REF, &tree)
        .expect("workspace ref");
}
