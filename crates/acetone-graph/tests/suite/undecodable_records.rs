//! Every entry of every map decodes, or `fsck` says which does not
//! (acetone-i0at.2). The chunks here are all sound; only their contents are
//! not what the map holds.

use std::collections::BTreeMap;
use std::path::Path;

use crate::common::{host, link, set_workspace as save};
use acetone_graph::GraphError;
use acetone_graph::conflicts::build_conflicts_map;
use acetone_graph::fsck::{self, Finding, FindingKind, MapId};
use acetone_graph::merge::{CellConflict, ConflictMap, MergeConflict};
use acetone_graph::repo::{InitOptions, Repository, Snapshot};
use acetone_model::Value;
use acetone_model::graph_keys::{LabelEntry, NodeKey};
use acetone_model::keys::encode_key;
use acetone_model::manifest::{LabelMap, Manifest, MapRoot};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_prolly::{BatchOp, apply_batch};

const INDEX: &str = "host_region";

fn props(name: &str, value: Value) -> BTreeMap<String, Value> {
    BTreeMap::from([(name.to_owned(), value)])
}

/// Two hosts, a relationship between them, an index, and a relationship type
/// with a declared property type.
fn seeded(dir: &Path) -> Repository {
    let repo = Repository::init(&dir.join("graph.git"), InitOptions::default()).expect("init");
    let mut tx = repo.begin_write().expect("begin");
    let key = vec!["id".to_owned()];
    let id = BTreeMap::from([("id".to_owned(), PropertyType::Int)]);
    let weight = BTreeMap::from([("weight".to_owned(), PropertyType::Int)]);
    for entry in [
        SchemaEntry::Label {
            name: "Host".into(),
            def: LabelDef::new(key, id, vec![], vec![]).expect("label"),
        },
        SchemaEntry::RelType {
            name: "LINK".into(),
            def: RelTypeDef::new(None, weight, vec![]).expect("relationship type"),
        },
        SchemaEntry::Index {
            name: INDEX.into(),
            def: IndexDef::new("Host", vec!["region".into()]).expect("index"),
        },
    ] {
        tx.put_schema(&entry).expect("declare");
    }
    for id in 0..2 {
        let record = NodeRecord::new([], props("region", Value::String("eu".into())));
        tx.put_node(&host(id), &record).expect("node");
    }
    tx.put_edge(&link(0, 1), &EdgeRecord::default())
        .expect("edge");
    tx.commit("seed", &[], None).expect("commit");
    assert!(fsck::check(&repo).expect("fsck").is_clean());
    repo
}

/// `root` (or an empty map) with `entries` put into it.
fn with_entries(
    repo: &Repository,
    manifest: &Manifest,
    root: Option<&MapRoot>,
    entries: Vec<(Vec<u8>, Vec<u8>)>,
) -> MapRoot {
    let store = repo.store();
    let base = match root {
        Some(root) => root.to_root(manifest.chunk_params).expect("root"),
        None => acetone_prolly::empty(store, manifest.chunk_params).expect("empty"),
    };
    let ops = entries.into_iter().map(|(k, v)| BatchOp::Put(k, v));
    MapRoot::from_root(&apply_batch(store, &base, ops).expect("apply_batch"))
}

fn errors(repo: &Repository) -> Vec<Finding> {
    fsck::check(repo).expect("fsck").errors().cloned().collect()
}

const GARBAGE: &[u8] = b"\xff not an entry";

/// `manifest` with one bad entry added to the map `id`: a key that does not
/// decode, or (`bad_value`) a good key whose value does not.
fn damaged(repo: &Repository, mut manifest: Manifest, id: &MapId, bad_value: bool) -> Manifest {
    let base = manifest.clone();
    let put = |root, entry| with_entries(repo, &base, root, vec![entry]);
    let value = GARBAGE.to_vec();
    match id {
        MapId::Nodes if bad_value => {
            let key = host(1).encode().expect("key");
            manifest.nodes = put(Some(&base.nodes), (key, value));
        }
        MapId::Nodes => {
            let record = NodeRecord::new([], BTreeMap::new());
            let entry = (value, record.encode().expect("record"));
            manifest.nodes = put(Some(&base.nodes), entry);
        }
        MapId::EdgesFwd if bad_value => {
            let key = link(0, 1).encode_fwd().expect("key");
            manifest.edges_fwd = put(Some(&base.edges_fwd), (key, value));
        }
        MapId::EdgesFwd => {
            let entry = (value, EdgeRecord::default().encode().expect("record"));
            manifest.edges_fwd = put(Some(&base.edges_fwd), entry);
        }
        MapId::Schema if bad_value => {
            let key = SchemaEntry::rel_type_key("LINK");
            manifest.schema = put(Some(&base.schema), (key, value));
        }
        MapId::Schema => manifest.schema = put(Some(&base.schema), (value, vec![])),
        MapId::EdgesRev => manifest.edges_rev = put(Some(&base.edges_rev), (value, vec![])),
        MapId::Index(name) => {
            let root = put(Some(&base.indexes[name]), (value, vec![]));
            manifest.indexes.insert(name.clone(), root);
        }
        MapId::SecondaryLabels => {
            let root = put(base.secondary_labels.root(), (value, vec![]));
            manifest.secondary_labels = LabelMap::Stored(root);
        }
        MapId::Conflicts => {
            manifest.conflicts = Some(put(base.conflicts.as_ref(), (value, vec![])));
        }
    }
    manifest
}

#[test]
fn an_undecodable_entry_in_any_map_is_one_error_naming_the_map() {
    let cases = [
        (MapId::Nodes, false, "node key 0xff206e6f74"),
        (MapId::Nodes, true, "the record of node "),
        (MapId::EdgesFwd, false, "relationship key 0xff206e6f74"),
        (MapId::EdgesFwd, true, "the record of relationship "),
        (MapId::Schema, false, "schema entry 0xff206e6f74"),
        (
            MapId::Schema,
            true,
            "the schema entry of relationship type \"LINK\" does not decode",
        ),
        (MapId::EdgesRev, false, "reverse edge entry 0xff206e6f74"),
        (
            MapId::Index(INDEX.into()),
            false,
            "index entry 0xff206e6f74",
        ),
        (
            MapId::SecondaryLabels,
            false,
            "secondary label entry 0xff206e6f74",
        ),
        (MapId::Conflicts, false, "conflict entry 0xff206e6f74"),
    ];
    for (id, bad_value, detail) in cases {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = seeded(dir.path());
        let manifest = repo.workspace_manifest().expect("manifest");
        save(&repo, &damaged(&repo, manifest, &id, bad_value));

        let errors = errors(&repo);
        assert_eq!(errors.len(), 1, "{id} (value: {bad_value}): {errors:?}");
        let error = &errors[0];
        assert_eq!(error.kind, FindingKind::UndecodableRecord, "{error}");
        assert_eq!(error.map.as_ref(), Some(&id), "{error}");
        assert!(error.detail.starts_with(detail), "{error}");
        assert!(error.detail.contains("does not decode"), "{error}");

        // Only the workspace is damaged, so dropping it is the way back.
        if id == MapId::Conflicts {
            repo.abort_merge().expect("abort");
        } else {
            repo.discard_workspace().expect("discard");
        }
        assert!(fsck::check(&repo).expect("fsck").is_clean(), "{id}");
    }
}

/// A conflict entry holds the key of the record in conflict. One that does not
/// decode is an error even when the entry around it is well formed.
#[test]
fn a_conflict_entry_holding_an_undecodable_key_is_an_error() {
    let label = SchemaEntry::Label {
        name: "Host".into(),
        def: LabelDef::new(
            vec!["id".into()],
            [("id".to_owned(), PropertyType::Int)].into(),
            vec![],
            vec![],
        )
        .expect("label"),
    };
    let unknown_kind = [Value::String("view".into()), Value::String("v".into())];
    let node = host(1).encode().expect("key");
    let edge = link(0, 1).encode_fwd().expect("key");
    let cases: [(ConflictMap, Vec<u8>, bool); 9] = [
        (ConflictMap::Schema, label.map_key(), true),
        (ConflictMap::Nodes, node.clone(), true),
        (ConflictMap::Edges, edge, true),
        (ConflictMap::Schema, GARBAGE.to_vec(), false),
        (ConflictMap::Nodes, GARBAGE.to_vec(), false),
        (ConflictMap::Edges, GARBAGE.to_vec(), false),
        // Good keys, but not of what the entry says it holds.
        (ConflictMap::Edges, node.clone(), false),
        (ConflictMap::Schema, node, false),
        (
            ConflictMap::Schema,
            encode_key(&unknown_kind).expect("key"),
            false,
        ),
    ];
    for (map, key, decodes) in cases {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = seeded(dir.path());
        let mut manifest = repo.workspace_manifest().expect("manifest");
        let conflict = MergeConflict::Cell(CellConflict {
            map,
            key: key.clone(),
            property: None,
            base: None,
            ours: None,
            theirs: None,
        });
        let root = build_conflicts_map(repo.store(), manifest.chunk_params, &[conflict]);
        manifest.conflicts = Some(MapRoot::from_root(&root.expect("conflicts map")));
        save(&repo, &manifest);

        let errors = errors(&repo);
        if decodes {
            assert!(errors.is_empty(), "{map:?} {key:x?}: {errors:?}");
            continue;
        }
        assert_eq!(errors.len(), 1, "{map:?} {key:x?}: {errors:?}");
        assert_eq!(errors[0].kind, FindingKind::UndecodableRecord);
        assert_eq!(errors[0].map, Some(MapId::Conflicts));
        assert!(errors[0].detail.starts_with("conflict entry 0x"));
    }
}

/// A map that cannot be decoded hides no fault in another one: each derived map
/// is decoded even when the map it comes from is damaged too.
#[test]
fn damage_in_every_map_is_reported_for_every_map() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(dir.path());
    let ids = [
        MapId::Index(INDEX.into()),
        MapId::Conflicts,
        MapId::Schema,
        MapId::Nodes,
        MapId::EdgesFwd,
        MapId::EdgesRev,
    ];
    let mut manifest = repo.workspace_manifest().expect("manifest");
    for id in &ids {
        manifest = damaged(&repo, manifest, id, false);
    }
    save(&repo, &manifest);

    let errors = errors(&repo);
    assert_eq!(errors.len(), ids.len(), "{errors:?}");
    for id in &ids {
        let found = errors.iter().filter(|e| e.map.as_ref() == Some(id));
        assert_eq!(found.count(), 1, "{id}: {errors:?}");
    }
}

#[test]
fn many_undecodable_entries_are_named_up_to_a_limit_and_counted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(dir.path());
    let mut manifest = repo.workspace_manifest().expect("manifest");
    let bad = (10..35).map(|id| (host(id).encode().expect("key"), GARBAGE.to_vec()));
    manifest.nodes = with_entries(&repo, &manifest, Some(&manifest.nodes), bad.collect());
    save(&repo, &manifest);

    let errors = errors(&repo);
    assert_eq!(errors.len(), 21, "{errors:?}");
    assert!(errors[20].detail.contains("5 more"), "{}", errors[20]);
    assert_eq!(fsck::check(&repo).expect("fsck").error_count(), 25);
}

/// A check that needs a damaged map is named as not done, for each map.
#[test]
fn what_damage_keeps_from_being_checked_is_named() {
    let nodes = "relationship end nodes, indexes, secondary labels, node constraints and keys, \
                 mistyped labels";
    let schema = "indexes, node constraints and keys, mistyped labels, relationship types";
    let edges = "reverse edges, relationship end nodes, relationship types";
    let index = format!("index {INDEX:?}");
    let cases = [
        (MapId::Nodes, Some(nodes)),
        (MapId::Schema, Some(schema)),
        (MapId::EdgesFwd, Some(edges)),
        (MapId::EdgesRev, Some("reverse edges")),
        (MapId::Index(INDEX.into()), Some(&index)),
        (MapId::SecondaryLabels, Some("secondary labels")),
        // Nothing else reads the conflicts.
        (MapId::Conflicts, None),
    ];
    for (id, skipped) in cases {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = seeded(dir.path());
        let manifest = repo.workspace_manifest().expect("manifest");
        save(&repo, &damaged(&repo, manifest, &id, false));

        let report = fsck::check(&repo).expect("fsck");
        let named: Vec<&str> = report
            .advisories()
            .filter(|f| f.kind == FindingKind::Unverified)
            .map(|f| f.detail.as_str())
            .collect();
        let expected: Vec<String> = skipped
            .iter()
            .map(|what| format!("not checked, because of damage to a map they need: {what}"))
            .collect();
        assert_eq!(named, expected, "{id}");
    }
}

/// Two versions with the same schema and nodes but different relationships are
/// both checked for relationship property types.
#[test]
fn relationship_types_are_checked_when_only_the_relationships_change() -> Result<(), GraphError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(dir.path());
    let mut manifest = repo.workspace_manifest()?;
    // The committed version is sound. The workspace, checked first, breaches
    // the declared type; then the other way round.
    let record = EdgeRecord::new(props("weight", Value::String("heavy".into())));
    let key = link(0, 1).encode_fwd().expect("key");
    let entry = (key, record.encode().expect("record"));
    let good = manifest.clone();
    manifest.edges_fwd = with_entries(&repo, &good, Some(&good.edges_fwd), vec![entry]);
    save(&repo, &manifest);
    let found = |repo: &Repository| -> Result<usize, GraphError> {
        let report = fsck::check(repo)?;
        let kind = FindingKind::ConstraintViolation;
        Ok(report.advisories().filter(|f| f.kind == kind).count())
    };
    assert_eq!(found(&repo)?, 1, "breach in the first version checked");

    // Commit it as it stands, then make the workspace sound again.
    repo.begin_write()?.commit("breach", &[], None)?;
    save(&repo, &good);
    assert_eq!(found(&repo)?, 1, "breach in a later version checked");
    Ok(())
}

/// `labels` as a record's secondary labels, then properties that do not decode.
fn unreadable_past_its_labels(labels: &[&str]) -> Vec<u8> {
    let labels = labels.iter().map(|label| (*label).to_owned());
    let mut bytes = NodeRecord::new(labels, BTreeMap::new())
        .encode()
        .expect("record");
    assert_eq!(bytes.pop(), Some(0xa0), "the empty property map comes last");
    bytes.extend_from_slice(GARBAGE);
    bytes
}

/// How many nodes a read decodes, counted by spoiling the properties of each in
/// turn: the read fails for those it decodes and for no others. `host` declares
/// the label `Host` anew. In storage format 2 (`mapped`) a map says which nodes
/// bear a label, and nothing of a spoiled record can be read; in version 1 the
/// labels in it still can.
fn nodes_decoded(
    mapped: bool,
    host: Option<LabelDef>,
    nodes: &[(NodeKey, Vec<&str>)],
    read: impl Fn(&Repository, &Snapshot<'_>) -> Result<(), GraphError>,
) -> usize {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded(dir.path());
    let manifest = repo.workspace_manifest().expect("manifest");
    let entries = nodes.iter().map(|(key, labels)| {
        let labels = labels.iter().map(|label| (*label).to_owned());
        let record = NodeRecord::new(labels, BTreeMap::new());
        (key.encode().expect("key"), record.encode().expect("record"))
    });
    let mut whole = manifest.clone();
    if let Some(def) = host {
        let name = "Host".to_owned();
        let entry = SchemaEntry::Label { name, def };
        let entry = (entry.map_key(), entry.encode_value());
        whole.schema = with_entries(&repo, &manifest, Some(&manifest.schema), vec![entry]);
    }
    whole.nodes = with_entries(&repo, &manifest, Some(&manifest.nodes), entries.collect());
    let labelled = nodes.iter().flat_map(|(key, labels)| {
        let entries = labels.iter().map(|l| LabelEntry::new(*l, key.clone()));
        entries.map(|entry| (entry.encode().expect("entry"), Vec::new()))
    });
    let labels = with_entries(&repo, &manifest, None, labelled.collect());
    whole.secondary_labels = match mapped {
        true if nodes.iter().any(|(_, l)| !l.is_empty()) => LabelMap::Stored(labels),
        true => LabelMap::Empty,
        false => LabelMap::Unrecorded,
    };
    save(&repo, &whole);
    read(&repo, &repo.workspace_snapshot().expect("snapshot")).expect("every node is sound");

    nodes
        .iter()
        .filter(|(key, labels)| {
            let spoiled = (
                key.encode().expect("key"),
                if mapped {
                    GARBAGE.to_vec()
                } else {
                    unreadable_past_its_labels(labels)
                },
            );
            let mut manifest = whole.clone();
            manifest.nodes = with_entries(&repo, &whole, Some(&whole.nodes), vec![spoiled]);
            save(&repo, &manifest);
            read(&repo, &repo.workspace_snapshot().expect("snapshot")).is_err()
        })
        .count()
}

/// Reading a label decodes the nodes that bear it and no others
/// (acetone-yljb.2, ADR-0115, ADR-0139).
#[test]
fn reading_a_label_decodes_only_the_nodes_that_bear_it() {
    let node = |label: &str, id| NodeKey::new(label, vec![Value::Int(id)]).expect("key");
    let nodes = [
        (node("A", 1), vec![]),
        (node("A", 2), vec!["M"]),
        (node("M", 1), vec![]),
        (node("M", 2), vec!["Z"]),
        // A label that `M` is the beginning of.
        (node("MM", 1), vec![]),
        (node("Z", 1), vec!["A", "M"]),
        (node("Z", 2), vec!["A"]),
    ];
    for mapped in [true, false] {
        let bearing = |labels: &[&str], most: usize| {
            let labels: Vec<String> = labels.iter().map(|l| (*l).to_owned()).collect();
            nodes_decoded(mapped, None, &nodes, move |_, snapshot| {
                for node in snapshot.nodes_bearing(&labels)?.take(most) {
                    node?;
                }
                Ok(())
            })
        };
        assert_eq!(bearing(&["M"], usize::MAX), 4);
        assert_eq!(bearing(&["Missing"], usize::MAX), 0);
        assert_eq!(bearing(&[], usize::MAX), nodes.len());
        // Those with the label as their primary one come first.
        assert_eq!(bearing(&["M"], 2), 2);

        let of_label = nodes_decoded(mapped, None, &nodes, |_, snapshot| {
            snapshot.nodes_of_label("M")?.try_for_each(|n| n.map(drop))
        });
        assert_eq!(of_label, 2);
    }
}

/// Whether a node has its required and typed properties is asked of that node
/// alone; UNIQUE reads its label as well (acetone-7qw.15).
#[test]
fn checking_one_write_reads_other_nodes_only_for_unique() {
    let nodes = [
        (host(10), vec![]),
        (
            NodeKey::new("Other", vec![Value::Int(1)]).expect("key"),
            vec![],
        ),
    ];
    // `region` has an index to look its values up in, and `zone` has none.
    let named = |name: &str| vec![name.to_owned()];
    for (unique, decoded) in [(vec![], 0), (named("region"), 0), (named("zone"), 1)] {
        let types = BTreeMap::from([
            ("id".to_owned(), PropertyType::Int),
            ("region".to_owned(), PropertyType::String),
        ]);
        let required = vec!["region".to_owned()];
        let def = LabelDef::new(vec!["id".to_owned()], types, required, unique).expect("label");
        let read = |repo: &Repository, _: &Snapshot<'_>| {
            let mut given = props("region", Value::String("us".into()));
            given.extend(props("zone", Value::Int(1)));
            let record = NodeRecord::new([], given);
            let mut tx = repo.begin_write()?;
            tx.put_node(&host(11), &record)?;
            tx.save().map(drop)
        };
        assert_eq!(nodes_decoded(false, Some(def), &nodes, read), decoded);
    }
}
