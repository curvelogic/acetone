//! Property test for `Repository::diff` (spec §7): between any two versions it
//! gives exactly the nodes and edges that differ, in key order, each with its
//! record before and after.

use std::collections::BTreeSet;

use crate::common::graphs::{Graph, Record, Records, commit_change, edits, graph, init_indexed};
use acetone_graph::diff::ChangeKind;
use proptest::prelude::*;

type Change = (ChangeKind, Vec<u8>, Option<Record>, Option<Record>);

fn model(from: &Records, to: &Records) -> Vec<Change> {
    let keys: BTreeSet<&Vec<u8>> = from.keys().chain(to.keys()).collect();
    keys.into_iter()
        .filter_map(|key| {
            let (before, after) = (from.get(key), to.get(key));
            let kind = match (before, after) {
                _ if before == after => return None,
                (None, _) => ChangeKind::Added,
                (_, None) => ChangeKind::Removed,
                _ => ChangeKind::Modified,
            };
            Some((kind, key.clone(), before.cloned(), after.cloned()))
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    #[test]
    fn a_diff_is_what_differs(base in graph(), edits in edits()) {
        let edited = base.edited(&edits);
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = init_indexed(dir.path());
        commit_change(&repo, &Graph::default(), &base, "base");
        commit_change(&repo, &base, &edited, "edited");

        let (base, edited) = (base.contents(), edited.contents());
        for (from, to, old, new) in [
            ("main~1", "main", &base, &edited),
            ("main", "main~1", &edited, &base),
            ("main", "main", &edited, &edited),
        ] {
            let diff = repo.diff(from, to).expect("diff");
            let nodes: Vec<Change> = diff
                .nodes
                .iter()
                .map(|change| {
                    let key = change.key.encode().expect("encode");
                    let record = |r: &Option<_>| r.as_ref().map(Record::of_node);
                    (change.kind, key, record(&change.before), record(&change.after))
                })
                .collect();
            let edges: Vec<Change> = diff
                .edges
                .iter()
                .map(|change| {
                    let key = change.key.encode_fwd().expect("encode");
                    let record = |r: &Option<_>| r.as_ref().map(Record::of_edge);
                    (change.kind, key, record(&change.before), record(&change.after))
                })
                .collect();
            prop_assert_eq!(nodes, model(&old.nodes, &new.nodes));
            prop_assert_eq!(edges, model(&old.edges, &new.edges));
        }
    }
}
