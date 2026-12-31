//! Reading by label gives exactly the nodes that a filter over every node
//! gives (acetone-yljb.2, ADR-0115), whatever labels they bear and in however
//! many chunks they are stored. So does reading by the map of secondary labels
//! (ADR-0139), which each write must keep right.

use std::collections::BTreeMap;

use crate::common::{assert_derived_maps_match, init, set_workspace, workspace_manifest};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::manifest::{LabelMap, Manifest};
use acetone_model::records::NodeRecord;
use proptest::prelude::*;

/// Labels that begin with one another, and ones at either end of the order.
const LABELS: [&str; 5] = ["\0", "M", "MM", "M\u{10ffff}", "Z"];

type Nodes = Vec<(NodeKey, NodeRecord)>;

fn label() -> impl Strategy<Value = String> {
    prop::sample::select(&LABELS[..]).prop_map(str::to_owned)
}

fn nodes() -> impl Strategy<Value = Nodes> {
    let node = (label(), 0i64..400, prop::collection::vec(label(), 0..3)).prop_map(
        |(label, id, others)| {
            let key = NodeKey::new(label, vec![Value::Int(id)]).expect("key");
            // Long enough for a few hundred nodes to need several chunks.
            let text = Value::String(format!("{id:040}"));
            (
                key,
                NodeRecord::new(others, BTreeMap::from([("text".to_owned(), text)])),
            )
        },
    );
    prop::collection::vec(node, 0..300)
}

/// Writes to nodes: which of those there are, or else a new one, and what to
/// put there, or nothing to delete it.
fn changes() -> impl Strategy<Value = Vec<(prop::sample::Index, (NodeKey, Option<NodeRecord>))>> {
    let labels = prop::collection::vec(label(), 0..3);
    let record = labels.prop_map(|labels| NodeRecord::new(labels, BTreeMap::new()));
    let new = (label(), 400i64..500, prop::option::of(record)).prop_map(|(label, id, record)| {
        let key = NodeKey::new(label, vec![Value::Int(id)]).expect("key");
        (key, record)
    });
    prop::collection::vec((any::<prop::sample::Index>(), new), 0..40)
}

proptest! {
    #![proptest_config(acetone_testkit::cases(48))]

    #[test]
    fn a_label_scan_agrees_with_a_filter_over_every_node(
        nodes in nodes(),
        changed in changes(),
        begun_in_version_1 in any::<bool>(),
        read_in_version_1 in any::<bool>(),
        wanted in prop::collection::vec(label(), 0..3),
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = init(dir.path());
        let mut tx = repo.begin_write().expect("begin");
        for (key, record) in &nodes {
            tx.put_node(key, record).expect("put");
        }
        tx.save().expect("save");
        assert_derived_maps_match(&repo);
        // Storage format 1 has no map of the labels. A write makes it.
        let as_version_1 = || set_workspace(&repo, &Manifest {
            secondary_labels: LabelMap::Unrecorded,
            ..workspace_manifest(&repo)
        });
        if begun_in_version_1 {
            as_version_1();
        }
        let mut tx = repo.begin_write().expect("begin");
        for (at, new) in &changed {
            // Mostly a node there is.
            let there = nodes.get(at.index(nodes.len() + 1)).map(|(key, _)| key);
            match (there, new) {
                (Some(key), (_, None)) => tx.delete_node(key).expect("delete"),
                (Some(key), (_, Some(record))) => tx.put_node(key, record).expect("put"),
                (None, (key, Some(record))) => tx.put_node(key, record).expect("put"),
                (None, (key, None)) => tx.delete_node(key).expect("delete"),
            }
        }
        tx.save().expect("save");
        assert_derived_maps_match(&repo);
        let kept = workspace_manifest(&repo);
        repo.reindex().expect("reindex");
        prop_assert_eq!(workspace_manifest(&repo), kept);
        if read_in_version_1 {
            as_version_1();
        }

        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let every = snapshot.nodes().expect("nodes");

        let bears = |(key, record): &&(NodeKey, NodeRecord), label: &String| {
            key.label() == label || record.secondary_labels().contains(label)
        };
        // A filter, with the first label's own nodes moved to the front.
        let matching = every.iter().filter(|n| wanted.iter().all(|label| bears(n, label)));
        let (mut expected, rest): (Nodes, Nodes) = matching
            .cloned()
            .partition(|(key, _)| wanted.first().is_some_and(|first| key.label() == first));
        expected.extend(rest);
        let found: Nodes = snapshot
            .nodes_bearing(&wanted)
            .expect("scan")
            .collect::<Result<_, _>>()
            .expect("read");
        prop_assert_eq!(found, expected);

        for label in LABELS {
            let own: Nodes = snapshot
                .nodes_of_label(label)
                .expect("scan")
                .collect::<Result<_, _>>()
                .expect("read");
            let expected: Nodes =
                every.iter().filter(|(key, _)| key.label() == label).cloned().collect();
            prop_assert_eq!(own, expected);

            let borne: Nodes = snapshot
                .nodes_of_secondary_label(label)
                .expect("scan")
                .collect::<Result<_, _>>()
                .expect("read");
            let only_second = |(key, record): &&(NodeKey, NodeRecord)| {
                key.label() != label && record.secondary_labels().iter().any(|l| l == label)
            };
            let expected: Nodes = every.iter().filter(only_second).cloned().collect();
            prop_assert_eq!(borne, expected);
        }
    }
}
