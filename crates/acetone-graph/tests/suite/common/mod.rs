//! What the tests share: fixtures, repositories as earlier versions stored
//! them, and the check that a repository a test has worked on is sound.

mod fixtures;
pub mod graphs;
pub mod stored;
pub mod stored_schema;

pub use fixtures::*;

use std::collections::{BTreeMap, BTreeSet};

use acetone_graph::fsck::FindingKind;
use acetone_graph::repo::Repository;
use acetone_model::Value;
use acetone_model::display::format_node_key;
use acetone_model::graph_keys::{EdgeKey, GraphKeyError, IndexEntry, NodeKey};
use acetone_model::keys::KeyEncodeError;
use acetone_model::manifest::{Manifest, MapRoot};
use acetone_model::records::NodeRecord;
use acetone_model::schema::{IndexDef, SchemaEntry};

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
    // A key property is in the node's key, and any other in its record.
    let mut properties: BTreeMap<&str, &Value> = record
        .properties()
        .iter()
        .map(|(name, value)| (name.as_str(), value))
        .collect();
    if let Some(names) = label_keys.get(node.label()) {
        properties.extend(names.iter().map(String::as_str).zip(node.key()));
    }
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
