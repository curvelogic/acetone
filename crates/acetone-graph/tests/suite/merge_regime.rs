//! Property test for merges (Invariants #1, #4 and #5): the merge of any two
//! small edits of any graph is the one that a model of the rules gives.
//!
//! The model is a merge of plain maps, written here from the rules (spec §6,
//! ADR-0035, ADR-0016) and sharing no code with the engine. What it gives is
//! compared in full: the merged records, each conflict and each dangling edge,
//! and the root of every map, derived ones included, against one built from
//! nothing.
//!
//! No label or relationship type declares a constraint, so the rest of the
//! merge's validation is not covered: see `merge_validation.rs`.

use std::collections::{BTreeMap, BTreeSet};

use crate::common::graphs::{
    Contents, Graph, Record, Records, assert_holds, commit_change, commit_sides, graph,
    init_indexed, sides,
};
use acetone_graph::merge::{
    CellConflict, ConflictMap, Endpoint, GraphViolation, ManifestMerge, MergeConflict,
    merge_manifests,
};
use acetone_model::Value;
use acetone_model::graph_keys::EdgeKey;
use acetone_model::manifest::Manifest;
use acetone_model::values::encode_value;
use proptest::prelude::*;

/// Merge one map, adding what conflicts to `conflicts`, in key order.
fn merge_records(
    map: ConflictMap,
    [base, ours, theirs]: [&Records; 3],
    conflicts: &mut Vec<MergeConflict>,
) -> Records {
    let keys: BTreeSet<&Vec<u8>> = [base, ours, theirs]
        .into_iter()
        .flatten()
        .map(|e| e.0)
        .collect();
    let mut merged = Records::new();
    for key in keys {
        let mut conflict = |property: Option<&String>, [base, ours, theirs]: [_; 3]| {
            conflicts.push(MergeConflict::Cell(CellConflict {
                map,
                key: key.clone(),
                property: property.cloned(),
                base,
                ours,
                theirs,
            }));
        };
        let (b, o, t) = (base.get(key), ours.get(key), theirs.get(key));
        let record = match (o, t) {
            _ if o == t || t == b => o.cloned(),
            _ if o == b => t.cloned(),
            (Some(o), Some(t)) => {
                let nothing = Record::default();
                let b = b.unwrap_or(&nothing);
                let (properties, clashes) = merge_properties(b, o, t);
                for (name, values) in clashes {
                    let encoded = |v: Option<&Value>| v.map(|v| encode_value(v).expect("encode"));
                    conflict(Some(name), values.map(encoded));
                }
                let labels = merge_labels(b, o, t);
                Some(Record { labels, properties })
            }
            // Deleted on one side and changed on the other.
            _ => {
                let encoded = |record: Option<&Record>| {
                    let encoded = record.map(|record| match map {
                        ConflictMap::Nodes => record.node_record().encode(),
                        _ => record.edge_record().encode(),
                    });
                    encoded.map(|bytes| bytes.expect("encode"))
                };
                conflict(None, [b, o, t].map(encoded));
                None
            }
        };
        merged.extend(record.map(|record| (key.clone(), record)));
    }
    merged
}

type Clash<'a> = (&'a String, [Option<&'a Value>; 3]);

/// The merged properties, and those that both sides changed, each its own way.
fn merge_properties<'a>(
    base: &'a Record,
    ours: &'a Record,
    theirs: &'a Record,
) -> (BTreeMap<String, Value>, Vec<Clash<'a>>) {
    let sides = [base, ours, theirs];
    let names: BTreeSet<&String> = sides.iter().flat_map(|r| r.properties.keys()).collect();
    let mut merged = BTreeMap::new();
    let mut clashes = Vec::new();
    for name in names {
        let values = sides.map(|record| record.properties.get(name));
        let [b, o, t] = values;
        let value = if o == b {
            t
        } else if t == b || o == t {
            o
        } else {
            clashes.push((name, values));
            None
        };
        merged.extend(value.map(|value| (name.clone(), value.clone())));
    }
    (merged, clashes)
}

/// The labels both sides have, and those that either added.
fn merge_labels(base: &Record, ours: &Record, theirs: &Record) -> BTreeSet<String> {
    let (ours, theirs) = (&ours.labels, &theirs.labels);
    let either = ours | theirs;
    &(ours & theirs) | &(&either - &base.labels)
}

/// The merge as the rules give it. Edges are looked at for missing ends only
/// where no record is in conflict, as otherwise nodes are missing for now.
fn model(base: &Contents, ours: &Contents, theirs: &Contents) -> (Contents, Vec<MergeConflict>) {
    let mut conflicts = Vec::new();
    let nodes = [&base.nodes, &ours.nodes, &theirs.nodes];
    let edges = [&base.edges, &ours.edges, &theirs.edges];
    let merged = Contents {
        nodes: merge_records(ConflictMap::Nodes, nodes, &mut conflicts),
        edges: merge_records(ConflictMap::Edges, edges, &mut conflicts),
    };
    if conflicts.is_empty() {
        for edge in merged.edges.keys() {
            let key = EdgeKey::decode_fwd(edge).expect("edge key");
            for (role, end) in [(Endpoint::Src, key.src()), (Endpoint::Dst, key.dst())] {
                let endpoint = end.encode().expect("encode");
                if !merged.nodes.contains_key(&endpoint) {
                    conflicts.push(MergeConflict::Graph(GraphViolation::DanglingEdge {
                        edge: edge.clone(),
                        endpoint,
                        role,
                    }));
                }
            }
        }
    }
    (merged, conflicts)
}

fn outcome(merge: ManifestMerge) -> (Manifest, Vec<MergeConflict>) {
    match merge {
        ManifestMerge::Clean(merged) => (*merged, Vec::new()),
        ManifestMerge::Conflicts { merged, conflicts } => {
            assert!(!conflicts.is_empty(), "conflicts, but none given");
            (*merged, conflicts)
        }
    }
}

fn swapped(conflict: MergeConflict) -> MergeConflict {
    match conflict {
        MergeConflict::Cell(cell) => MergeConflict::Cell(CellConflict {
            ours: cell.theirs,
            theirs: cell.ours,
            ..cell
        }),
        graph => graph,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(80))]
    #[test]
    fn a_merge_is_what_the_rules_give(base in graph(), (ours, theirs) in sides()) {
        let (ours, theirs) = (base.edited(&ours), base.edited(&theirs));
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = init_indexed(dir.path());
        let (b, o, t) = commit_sides(&repo, &base, &ours, &theirs);
        let merge = |ours, theirs| outcome(merge_manifests(repo.store(), &b, ours, theirs).expect("merge"));

        let (merged, conflicts) = merge(&o, &t);
        let (want, want_conflicts) = model(&base.contents(), &ours.contents(), &theirs.contents());
        prop_assert_eq!(&conflicts, &want_conflicts);
        assert_holds(&repo, &merged, &want);

        // The same again, and the same with the sides swapped (Invariant #4).
        prop_assert_eq!(&(merged.clone(), conflicts.clone()), &merge(&o, &t));
        let (other, other_conflicts) = merge(&t, &o);
        prop_assert_eq!(merged, other);
        let swapped: Vec<_> = other_conflicts.into_iter().map(swapped).collect();
        prop_assert_eq!(conflicts, swapped);
    }
}

/// The property above says little of an outcome that the strategy rarely gives.
#[test]
fn the_generated_merges_cover_every_outcome() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    let mut runner = TestRunner::deterministic();
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    for _ in 0..400 {
        let case = (graph(), sides()).new_tree(&mut runner);
        let (base, (ours, theirs)) = case.expect("case").current();
        let sides = [base.clone(), base.edited(&ours), base.edited(&theirs)];
        let [b, o, t] = sides.each_ref().map(Graph::contents);
        let (_, conflicts) = model(&b, &o, &t);
        let mut kinds: BTreeSet<&str> = conflicts
            .iter()
            .map(|conflict| match conflict {
                MergeConflict::Graph(_) => "dangling edge",
                MergeConflict::Cell(cell) => match (cell.map, &cell.property) {
                    (ConflictMap::Nodes, Some(_)) => "node property",
                    (ConflictMap::Nodes, None) => "whole node",
                    (_, Some(_)) => "edge property",
                    (_, None) => "whole edge",
                },
            })
            .collect();
        if conflicts.is_empty() && o != b && t != b && o != t {
            kinds.insert("clean");
        }
        if merges_a_record(ConflictMap::Nodes, [&b.nodes, &o.nodes, &t.nodes]) {
            kinds.insert("merged node");
        }
        if merges_a_record(ConflictMap::Edges, [&b.edges, &o.edges, &t.edges]) {
            kinds.insert("merged edge");
        }
        if adds_a_record_twice([&b.nodes, &o.nodes, &t.nodes]) {
            kinds.insert("node added twice");
        }
        if adds_a_record_twice([&b.edges, &o.edges, &t.edges]) {
            kinds.insert("edge added twice");
        }
        for kind in kinds {
            *seen.entry(kind).or_default() += 1;
        }
    }
    for kind in [
        "clean",
        "dangling edge",
        "node property",
        "edge property",
        "whole node",
        "whole edge",
        "merged node",
        "merged edge",
        "node added twice",
        "edge added twice",
    ] {
        let times = seen.get(kind).copied().unwrap_or(0);
        assert!(times >= 20, "{kind}: {seen:?}");
    }
}

/// Whether both sides changed a record, each its own way, and nothing in it
/// conflicts.
fn merges_a_record(map: ConflictMap, [base, ours, theirs]: [&Records; 3]) -> bool {
    base.iter().any(|(key, record)| {
        let changed = |side: &Records| side.get(key).filter(|r| *r != record).cloned();
        let (Some(o), Some(t)) = (changed(ours), changed(theirs)) else {
            return false;
        };
        let only = |record: &Record| Records::from([(key.clone(), record.clone())]);
        let mut conflicts = Vec::new();
        merge_records(map, [&only(record), &only(&o), &only(&t)], &mut conflicts);
        o != t && conflicts.is_empty()
    })
}

/// Whether both sides added a record under one key, each its own.
fn adds_a_record_twice([base, ours, theirs]: [&Records; 3]) -> bool {
    ours.iter().any(|(key, record)| {
        !base.contains_key(key) && theirs.get(key).is_some_and(|other| other != record)
    })
}

/// Most of them, that is: a few are nearly empty.
#[test]
fn the_generated_graphs_are_trees_of_several_levels() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    let mut runner = TestRunner::deterministic();
    let mut heights = Vec::new();
    for _ in 0..20 {
        let graph = graph().new_tree(&mut runner).expect("case").current();
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = init_indexed(dir.path());
        let manifest = commit_change(&repo, &Graph::default(), &graph, "graph");
        heights.push((manifest.nodes.height, manifest.edges_fwd.height));
    }
    let tall = heights.iter().filter(|(n, e)| *n >= 3 && *e >= 2).count();
    assert!(tall >= 10, "{heights:?}");
}
