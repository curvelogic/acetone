//! Reading by label gives exactly the nodes that a filter over every node
//! gives (acetone-yljb.2, ADR-0111), whatever labels they bear and in however
//! many chunks they are stored.

use std::collections::BTreeMap;

use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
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

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn a_label_scan_agrees_with_a_filter_over_every_node(
        nodes in nodes(),
        wanted in prop::collection::vec(label(), 0..3),
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default())
            .expect("init");
        let mut tx = repo.begin_write().expect("begin");
        for (key, record) in &nodes {
            tx.put_node(key, record).expect("put");
        }
        tx.save().expect("save");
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
        }
    }
}
