//! Merging two branches that have merged each other (ADR-0107,
//! acetone-dxhx.16). Such a merge has two lowest common ancestors. Whatever
//! the branches settled differently must be a conflict, and what they did not
//! must merge as it would over one ancestor.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::common::{assert_sound, edge, init, int_record, node};
use acetone_graph::conflicts::WorkspaceConflict;
use acetone_graph::merge::{CellConflict, ConflictMap, MergeConflict, MergeOutcome};
use acetone_graph::repo::{InitOptions, Repository, ResolveSide, Transaction};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_model::values::encode_value;
use acetone_store::{ChunkStore, CommitStore, Hash, NewCommit};
use proptest::prelude::*;

type Edit<'a> = &'a dyn Fn(&mut Transaction<'_>);

fn commit(repo: &Repository, branch: &str, edit: Edit<'_>) -> Hash {
    // The first commit makes the branch.
    if repo.head_commit().expect("head").is_some() {
        repo.checkout_branch(branch).expect("checkout");
    }
    let mut tx = repo.begin_write().expect("begin");
    edit(&mut tx);
    tx.commit("edit", &[], None).expect("commit")
}

/// Merge `other` into `branch`, whatever conflicts it meets, and commit the
/// graph `settle` makes of it. Conflicts are taken from `ours` first.
fn cross(repo: &Repository, branch: &str, other: &str, settle: Edit<'_>) {
    repo.checkout_branch(branch).expect("checkout");
    let outcome = repo.merge(other, "cross").expect("merge");
    let mut tx = match outcome {
        MergeOutcome::Conflicts(conflicts) => {
            if matches!(conflicts[0], MergeConflict::Cell(_)) {
                repo.resolve_all(ResolveSide::Ours).expect("resolve");
            }
            repo.begin_write().expect("begin")
        }
        MergeOutcome::Merged(_) => repo.begin_write().expect("begin"),
        other => panic!("{other:?}"),
    };
    settle(&mut tx);
    // A clean merge that nothing is settled on has nothing more to commit.
    tx.commit_allow_empty("cross", &[], None).expect("commit");
}

struct CrissCross {
    dir: tempfile::TempDir,
    repo: Repository,
}

/// `main` and `side` both start at `root`, make one change each, merge the
/// other's change and settle it their own way.
fn criss_cross(
    root: Edit<'_>,
    a: Edit<'_>,
    b: Edit<'_>,
    settle_main: Edit<'_>,
    settle_side: Edit<'_>,
) -> CrissCross {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let root = commit(&repo, "main", root).to_hex();
    repo.create_branch("side", Some(&root)).expect("branch");
    let a = commit(&repo, "main", a).to_hex();
    let b = commit(&repo, "side", b).to_hex();
    repo.create_branch("a", Some(&a)).expect("branch");
    repo.create_branch("b", Some(&b)).expect("branch");
    cross(&repo, "main", "b", settle_main);
    cross(&repo, "side", "a", settle_side);
    CrissCross { dir, repo }
}

impl CrissCross {
    fn path(&self) -> std::path::PathBuf {
        self.dir.path().join("graph.git")
    }

    /// Merge one branch into the other. The conflicts, which must be the same
    /// as those `conflicts()` reads back.
    fn merge(&self, into: &str, from: &str) -> Vec<CellConflict> {
        self.repo.checkout_branch(into).expect("checkout");
        let conflicts = match self.repo.merge(from, "again").expect("merge") {
            MergeOutcome::Conflicts(conflicts) => conflicts,
            MergeOutcome::Merged(_) => return Vec::new(),
            other => panic!("{other:?}"),
        };
        let cells: Vec<CellConflict> = conflicts
            .into_iter()
            .map(|conflict| match conflict {
                MergeConflict::Cell(cell) => cell,
                other => panic!("{other:?}"),
            })
            .collect();
        let listed: Vec<_> = self.repo.conflicts().expect("conflicts");
        let expected: Vec<_> = cells
            .iter()
            .map(|cell| WorkspaceConflict::Cell {
                map: cell.map,
                key: cell.key.clone(),
                property: cell.property.clone(),
            })
            .collect();
        assert_eq!(listed, expected);
        cells
    }

    fn value(&self, id: i64, property: &str) -> Option<i64> {
        let snapshot = self.repo.workspace_snapshot().expect("snapshot");
        let record = snapshot.get_node(&node(id)).expect("read")?;
        match record.properties().get(property) {
            Some(Value::Int(value)) => Some(*value),
            None => None,
            other => panic!("{other:?}"),
        }
    }

    /// Settle what is left by taking `side`, and complete the merge.
    fn finish(&self, side: ResolveSide) {
        self.repo.resolve_all(side).expect("resolve");
        assert_eq!(self.repo.conflicts().expect("conflicts"), []);
        let tx = self.repo.begin_write().expect("begin");
        tx.commit("settled", &[], None).expect("commit");
        assert_sound(&self.repo);
    }
}

fn encoded(value: i64) -> Option<Vec<u8>> {
    Some(encode_value(&Value::Int(value)).expect("encode"))
}

fn put(id: i64, properties: &'static [(&'static str, i64)]) -> impl Fn(&mut Transaction<'_>) {
    move |tx| {
        tx.put_node(&node(id), &int_record(properties))
            .expect("put")
    }
}

/// Declare `N`, keyed by `id`, with these required and UNIQUE properties.
fn declare(
    exists: &'static [&'static str],
    unique: &'static [&'static str],
) -> impl Fn(&mut Transaction<'_>) {
    let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    move |tx| {
        let def = LabelDef::new(
            vec!["id".into()],
            [("id".to_owned(), PropertyType::Int)].into(),
            names(exists),
            names(unique),
        )
        .expect("definition");
        let name = "N".to_owned();
        tx.put_schema(&SchemaEntry::Label { name, def })
            .expect("declare");
    }
}

fn nothing(_: &mut Transaction<'_>) {}

#[test]
fn a_property_settled_differently_is_a_conflict() {
    let made = criss_cross(
        &put(1, &[("v", 10)]),
        &put(1, &[("v", 20)]),
        &put(1, &[("v", 30)]),
        &nothing,
        &nothing,
    );
    let expected = |ours, theirs| CellConflict {
        map: ConflictMap::Nodes,
        key: node(1).encode().expect("key"),
        property: Some("v".into()),
        base: None,
        ours: encoded(ours),
        theirs: encoded(theirs),
    };
    assert_eq!(made.merge("side", "main"), [expected(30, 20)]);
    made.repo.abort_merge().expect("abort");
    assert_eq!(made.merge("main", "side"), [expected(20, 30)]);
    made.finish(ResolveSide::Theirs);
    assert_eq!(made.value(1, "v"), Some(30));
}

#[test]
fn a_property_settled_alike_is_clean() {
    let made = criss_cross(
        &put(1, &[("v", 10)]),
        &put(1, &[("v", 20)]),
        &put(1, &[("v", 30)]),
        &put(1, &[("v", 25)]),
        &put(1, &[("v", 25)]),
    );
    commit(&made.repo, "side", &put(2, &[]));
    assert_eq!(made.merge("main", "side"), []);
    assert_eq!(made.value(1, "v"), Some(25));
}

/// The ancestors do not disagree: only A changed the value. Over B, which still
/// holds the old one, a later change would look like two.
#[test]
fn a_change_made_after_the_crossing_merges_cleanly() {
    for later in ["main", "side"] {
        let made = criss_cross(
            &put(1, &[("v", 10)]),
            &put(1, &[("v", 20)]),
            &put(2, &[("v", 30)]),
            &nothing,
            &nothing,
        );
        commit(&made.repo, later, &put(1, &[("v", 25)]));
        assert_eq!(made.merge("main", "side"), []);
        assert_eq!(made.value(1, "v"), Some(25));
        assert_eq!(made.value(2, "v"), Some(30));
        assert_sound(&made.repo);
    }
}

#[test]
fn a_property_one_branch_dropped_and_the_other_kept_is_a_conflict() {
    let made = criss_cross(
        &put(1, &[("v", 10), ("w", 1)]),
        &put(1, &[("v", 20), ("w", 1)]),
        &put(1, &[("v", 30), ("w", 1)]),
        &put(1, &[("w", 1)]),
        &nothing,
    );
    let conflicts = made.merge("main", "side");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].property.as_deref(), Some("v"));
    assert_eq!(conflicts[0].ours, None);
    assert_eq!(conflicts[0].theirs, encoded(30));
    assert_eq!(made.value(1, "w"), Some(1), "what is agreed is kept");
}

#[test]
fn a_node_one_branch_deleted_and_the_other_kept_is_a_conflict() {
    let delete: Edit<'_> = &|tx| tx.delete_node(&node(1)).expect("delete");
    let made = criss_cross(
        &|tx| {
            put(1, &[("v", 10)])(tx);
            put(2, &[])(tx);
        },
        delete,
        &put(1, &[("v", 30)]),
        &nothing,
        &nothing,
    );
    let conflicts = made.merge("main", "side");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].key, node(1).encode().expect("key"));
    assert_eq!(conflicts[0].property, None);
    assert_eq!(conflicts[0].ours, None);
    assert!(conflicts[0].theirs.is_some());
    assert_eq!(made.value(1, "v"), None);
    made.finish(ResolveSide::Theirs);
    assert_eq!(made.value(1, "v"), Some(30));
}

/// Whether the node exists was in dispute, and both branches kept it: only what
/// they differ on is asked.
#[test]
fn a_disputed_node_both_kept_conflicts_on_what_differs() {
    let made = criss_cross(
        &|tx| {
            put(1, &[("v", 10), ("w", 1)])(tx);
            put(2, &[])(tx);
        },
        &|tx| tx.delete_node(&node(1)).expect("delete"),
        &put(1, &[("v", 30), ("w", 1)]),
        &put(1, &[("v", 40), ("w", 1)]),
        &nothing,
    );
    let conflicts = made.merge("main", "side");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].property.as_deref(), Some("v"));
    assert_eq!(made.value(1, "w"), Some(1));
}

/// Labels cannot conflict by themselves, so there the whole node does.
#[test]
fn a_disputed_node_with_different_labels_conflicts_whole() {
    let labelled = |label: &'static str| {
        move |tx: &mut Transaction<'_>| {
            let record = NodeRecord::new([label.to_owned()], BTreeMap::new());
            tx.put_node(&node(1), &record).expect("put");
        }
    };
    let made = criss_cross(
        &|tx| {
            put(1, &[])(tx);
            put(2, &[])(tx);
        },
        &|tx| tx.delete_node(&node(1)).expect("delete"),
        &put(1, &[("v", 30)]),
        &labelled("X"),
        &labelled("Y"),
    );
    let conflicts = made.merge("main", "side");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].property, None);
    assert!(conflicts[0].ours.is_some() && conflicts[0].theirs.is_some());
    made.finish(ResolveSide::Theirs);
    let snapshot = made.repo.workspace_snapshot().expect("snapshot");
    let kept = snapshot.get_node(&node(1)).expect("read").expect("node");
    assert_eq!(kept.secondary_labels(), ["Y"]);
}

/// Neither ancestor's maps clash, but together they leave an edge without its
/// end. One branch gave up the edge, the other brought the node back.
#[test]
fn a_dangling_edge_repaired_differently_is_a_conflict() {
    let made = criss_cross(
        &|tx| {
            put(1, &[])(tx);
            put(2, &[])(tx);
        },
        &put_edge(&[("v", 7)]),
        &|tx| tx.delete_node(&node(2)).expect("delete"),
        &|tx| tx.delete_edge(&edge(1, 2)).expect("delete"),
        &put(2, &[]),
    );
    // The merged ancestors hold 7, but it was never agreed.
    let tip = |branch: &str| made.repo.resolve_commit(branch).expect("tip");
    let base = made.repo.conflict_base(&tip("main"), &tip("side"));
    let base = base.expect("base").expect("one");
    assert_eq!(base.edge_property(&edge(1, 2), "v").expect("read"), None);
    let conflicts = made.merge("main", "side");
    let maps: Vec<_> = conflicts
        .iter()
        .map(|c| (c.map, c.ours.is_some()))
        .collect();
    assert_eq!(
        maps,
        [(ConflictMap::Nodes, false), (ConflictMap::Edges, false)]
    );
    made.finish(ResolveSide::Theirs);
    let snapshot = made.repo.workspace_snapshot().expect("snapshot");
    assert_eq!(snapshot.edge_count().expect("count"), 1);
}

/// Each ancestor adds a node with the same UNIQUE value. Each branch gives way
/// with a different one of them: neither value may go unnoticed.
#[test]
fn a_unique_clash_repaired_differently_is_a_conflict() {
    let made = criss_cross(
        &declare(&[], &["v"]),
        &put(1, &[("v", 7)]),
        &put(2, &[("v", 7)]),
        &put(1, &[("v", 8)]),
        &put(2, &[("v", 9)]),
    );
    let conflicts = made.merge("main", "side");
    let of: Vec<_> = conflicts
        .iter()
        .map(|c| (c.key.clone(), c.property.as_deref()))
        .collect();
    let key = |id| node(id).encode().expect("key");
    assert_eq!(of, [(key(1), Some("v")), (key(2), Some("v"))]);
    // The merged ancestors hold 7 for both, but it was never agreed.
    assert!(conflicts.iter().all(|c| c.base.is_none()), "{conflicts:?}");
    let tip = |branch: &str| made.repo.resolve_commit(branch).expect("tip");
    let base = made.repo.conflict_base(&tip("main"), &tip("side"));
    let base = base.expect("base").expect("one");
    assert_eq!(base.node_property(&node(1), "v").expect("read"), None);
}

/// A declaration in dispute does not put every node under it in dispute.
#[test]
fn a_disputed_declaration_leaves_its_nodes_alone() {
    let made = criss_cross(
        &|tx| {
            declare(&[], &[])(tx);
            put(1, &[("v", 1), ("w", 1)])(tx);
        },
        &declare(&["v"], &[]),
        &declare(&["w"], &[]),
        &nothing,
        &nothing,
    );
    commit(&made.repo, "side", &put(1, &[("v", 2), ("w", 1)]));
    let conflicts = made.merge("main", "side");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].map, ConflictMap::Schema);
    assert_eq!(made.value(1, "v"), Some(2));
}

/// Nor every relationship of a type whose declaration is.
#[test]
fn a_disputed_type_leaves_its_relationships_alone() {
    let declare_type = |property: &'static str| {
        move |tx: &mut Transaction<'_>| {
            let types = [(property.to_owned(), PropertyType::Int)].into();
            let def = RelTypeDef::new(None, types, []).expect("type");
            let name = edge(1, 2).rtype().to_owned();
            tx.put_schema(&SchemaEntry::RelType { name, def })
                .expect("declare");
        }
    };
    let link = |v: i64| {
        move |tx: &mut Transaction<'_>| {
            let record = EdgeRecord::new([("v".to_owned(), Value::Int(v))].into());
            tx.put_edge(&edge(1, 2), &record).expect("edge");
        }
    };
    let made = criss_cross(
        &|tx| {
            put(1, &[])(tx);
            put(2, &[])(tx);
        },
        &|tx| {
            declare_type("v")(tx);
            link(1)(tx);
        },
        &declare_type("w"),
        &nothing,
        &nothing,
    );
    commit(&made.repo, "side", &link(2));
    let conflicts = made.merge("main", "side");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].map, ConflictMap::Schema);
}

/// `rounds` crossings, one on top of another. In each, both branches first
/// change a node of their own.
fn ladder(rounds: i64, root: Edit<'_>, a: Edit<'_>, b: Edit<'_>) -> CrissCross {
    let made = criss_cross(root, a, b, &nothing, &nothing);
    for round in 1..rounds {
        for (branch, id) in [("main", 11), ("side", 12)] {
            let own = int_record(&[("round", round)]);
            commit(&made.repo, branch, &|tx| {
                tx.put_node(&node(id), &own).expect("put");
            });
            let tip = made.repo.head_commit().expect("head").expect("tip");
            let at = format!("{branch}{round}");
            made.repo
                .create_branch(&at, Some(&tip.to_hex()))
                .expect("branch");
        }
        cross(&made.repo, "main", &format!("side{round}"), &nothing);
        cross(&made.repo, "side", &format!("main{round}"), &nothing);
    }
    made
}

#[test]
fn a_ladder_of_crossings_reports_only_what_is_disputed() {
    let root = put(1, &[("v", 10)]);
    let made = ladder(5, &root, &put(1, &[("v", 20)]), &put(1, &[("v", 30)]));
    commit(&made.repo, "side", &put(12, &[("round", 9)]));
    let conflicts = made.merge("main", "side");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].key, node(1).encode().expect("key"));
    assert_eq!(made.value(12, "round"), Some(9));

    let made = ladder(5, &root, &put(2, &[]), &put(3, &[]));
    commit(&made.repo, "side", &put(12, &[("round", 9)]));
    assert_eq!(made.merge("main", "side"), []);
    assert_eq!(made.value(12, "round"), Some(9));
}

/// Three common ancestors: two disagree on `v`, and the third never touched it.
/// Merging the third must not settle what the first two dispute, wherever its
/// place in the order, which its extra node varies.
#[test]
fn a_third_ancestor_does_not_settle_a_dispute() {
    let mut places = BTreeSet::new();
    for extra in 2..14 {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("graph.git");
        let repo = Repository::init(&path, InitOptions::default()).expect("init");
        let root = commit(&repo, "main", &put(1, &[("v", 10)]));
        let on = |branch: &str, from: &Hash, edit: Edit<'_>| {
            repo.create_branch(branch, Some(&from.to_hex()))
                .expect("branch");
            commit(&repo, branch, edit)
        };
        let ancestors = [
            on("a", &root, &put(1, &[("v", 20)])),
            on("b", &root, &put(1, &[("v", 30)])),
            on("c", &root, &put(extra, &[])),
        ];
        let address = |commit: &Hash| {
            let snapshot = repo.snapshot(&commit.to_hex()).expect("snapshot");
            let manifest = snapshot.manifest().encode();
            repo.store().put(&manifest).expect("address")
        };
        let third = address(&ancestors[2]);
        places.insert(ancestors.iter().filter(|a| address(a) < third).count());

        // Two merges of all three, one without `v` and one that kept 30.
        let crossing = |branch: &str, properties: &'static [(&'static str, i64)]| {
            let graph = on(
                &format!("{branch}-graph"),
                &ancestors[2],
                &put(1, properties),
            );
            let snapshot = repo.snapshot(&graph.to_hex()).expect("snapshot");
            let manifest = snapshot.manifest().encode();
            let mut crossing = NewCommit::new(&manifest, "", "cross");
            crossing.parents = &ancestors;
            let id = repo.store().create_commit(&crossing).expect("commit");
            repo.create_branch(branch, Some(&id.to_hex()))
                .expect("branch");
        };
        crossing("dropped", &[]);
        crossing("kept", &[("v", 30)]);

        let made = CrissCross { dir, repo };
        for (into, from) in [("dropped", "kept"), ("kept", "dropped")] {
            let conflicts = made.merge(into, from);
            assert_eq!(conflicts.len(), 1, "extra node {extra}: {conflicts:?}");
            assert_eq!(conflicts[0].property.as_deref(), Some("v"));
            made.repo.abort_merge().expect("abort");
        }
    }
    assert_eq!(places, BTreeSet::from([0, 1, 2]), "it came first and last");
}

/// Past the number of ancestors a merge will merge, a difference is still
/// reported, never settled in silence. The history is far deeper than the
/// limit, so it also shows that depth costs neither the stack nor the time.
#[test]
fn a_ladder_past_the_limit_still_reports_what_is_disputed() {
    let made = criss_cross(
        &put(1, &[("v", 10)]),
        &put(1, &[("v", 20)]),
        &put(1, &[("v", 30)]),
        &nothing,
        &nothing,
    );
    let store = made.repo.store();
    let manifest = |branch: &str| {
        let snapshot = made.repo.snapshot(branch).expect("snapshot");
        snapshot.manifest().encode()
    };
    let graphs = [manifest("main"), manifest("side")];
    let mut tips = ["main", "side"].map(|b| made.repo.resolve_commit(b).expect("tip"));
    for _ in 0..1_000 {
        let [main, side] = tips;
        let write = |graph: &[u8], parents: &[Hash]| {
            let mut commit = NewCommit::new(graph, "", "cross");
            commit.parents = parents;
            store.create_commit(&commit).expect("commit")
        };
        tips = [
            write(&graphs[0], &[main, side]),
            write(&graphs[1], &[side, main]),
        ];
    }
    for (name, tip) in ["deep-main", "deep-side"].into_iter().zip(tips) {
        made.repo
            .create_branch(name, Some(&tip.to_hex()))
            .expect("branch");
    }
    let conflicts = made.merge("deep-main", "deep-side");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].ours, encoded(20));
    assert_eq!(conflicts[0].theirs, encoded(30));
}

/// An edge from 1 to 2 with these properties.
fn put_edge(properties: &'static [(&'static str, i64)]) -> impl Fn(&mut Transaction<'_>) {
    move |tx| {
        let properties = properties
            .iter()
            .map(|(name, value)| ((*name).to_owned(), Value::Int(*value)))
            .collect();
        tx.put_edge(&edge(1, 2), &EdgeRecord::new(properties))
            .expect("put");
    }
}

/// The same for a relationship's properties.
#[test]
fn the_base_shown_for_a_relationship_is_the_merged_ancestors() {
    let made = criss_cross(
        &|tx| {
            put(1, &[])(tx);
            put(2, &[])(tx);
            put_edge(&[("v", 10), ("w", 1)])(tx);
        },
        &put_edge(&[("v", 20), ("w", 2)]),
        &put_edge(&[("v", 30), ("w", 1)]),
        &nothing,
        &nothing,
    );
    let tip = |branch: &str| made.repo.resolve_commit(branch).expect("tip");
    let base = made
        .repo
        .conflict_base(&tip("main"), &tip("side"))
        .expect("base")
        .expect("one");
    let of = |edge: &EdgeKey, property| base.edge_property(edge, property).expect("read");
    assert_eq!(of(&edge(1, 2), "v"), None, "the ancestors disagree");
    assert_eq!(of(&edge(1, 2), "w"), Some(Value::Int(2)), "only A changed");
    assert_eq!(of(&edge(1, 2), "x"), None, "no such property");
    assert_eq!(of(&edge(2, 1), "w"), None, "no such relationship");
}

/// `conflict_base` gives what the merged ancestors hold, `None` where they
/// disagree, and adds nothing to the repository.
#[test]
fn the_base_shown_is_the_merged_ancestors() {
    let made = criss_cross(
        &put(1, &[("v", 10), ("w", 1)]),
        &put(1, &[("v", 20), ("w", 2)]),
        &put(1, &[("v", 30), ("w", 1)]),
        &nothing,
        &nothing,
    );
    commit(&made.repo, "main", &put(1, &[("v", 20), ("w", 3)]));
    commit(&made.repo, "side", &put(1, &[("v", 30), ("w", 4)]));
    let tip = |branch: &str| made.repo.resolve_commit(branch).expect("tip");
    let objects = || count_files(&made.path().join("objects"));
    let before = objects();
    let base = made
        .repo
        .conflict_base(&tip("main"), &tip("side"))
        .expect("base")
        .expect("one");
    let of = |property| base.node_property(&node(1), property).expect("read");
    assert_eq!(of("v"), None, "the ancestors disagree");
    assert_eq!(of("w"), Some(Value::Int(2)), "only A changed it");
    assert_eq!(objects(), before, "reading writes nothing");

    let conflicts = made.merge("main", "side");
    let shown: Vec<_> = conflicts
        .iter()
        .map(|c| (c.property.as_deref(), c.base.clone()))
        .collect();
    assert_eq!(shown, [(Some("v"), None), (Some("w"), encoded(2))]);
}

fn count_files(dir: &Path) -> usize {
    let entries = std::fs::read_dir(dir).expect("read dir");
    entries
        .map(|entry| {
            let path = entry.expect("entry").path();
            if path.is_dir() { count_files(&path) } else { 1 }
        })
        .sum()
}

// --- against a model ---------------------------------------------------------

/// Three nodes that always exist, each with up to two properties.
type Cells = [Option<i64>; 6];

fn write(cells: Cells) -> impl Fn(&mut Transaction<'_>) {
    move |tx| {
        for (id, pair) in (0..).zip(cells.chunks(2)) {
            let given = ["v", "w"].into_iter().zip(pair);
            let given: Vec<_> = given.filter_map(|(n, v)| v.map(|v| (n, v))).collect();
            tx.put_node(&node(id), &int_record(&given)).expect("put");
        }
    }
}

/// `Ok` is a settled value, `Err` a dispute.
fn three_way(
    base: Result<Option<i64>, ()>,
    ours: Option<i64>,
    theirs: Option<i64>,
) -> Result<Option<i64>, ()> {
    match base {
        _ if ours == theirs => Ok(ours),
        Ok(base) if base == ours => Ok(theirs),
        Ok(base) if base == theirs => Ok(ours),
        _ => Err(()),
    }
}

fn cells() -> impl Strategy<Value = Cells> {
    prop::array::uniform6(prop::option::weighted(0.8, 0..3i64))
}

proptest! {
    #![proptest_config(acetone_testkit::cases(48))]

    /// A criss-cross merge conflicts on exactly the values that a merge over
    /// the merged ancestors does, and takes every other one from it. So none
    /// that the branches settled differently is lost. It is the same whichever
    /// branch merges the other.
    #[test]
    fn a_criss_cross_loses_nothing(
        root in cells(), a in cells(), b in cells(), main in cells(), side in cells(),
    ) {
        let made = criss_cross(
            &write(root),
            &|tx| { write(a)(tx); put(8, &[])(tx); },
            &|tx| { write(b)(tx); put(9, &[])(tx); },
            &write(main),
            &write(side),
        );
        for (into, from, ours, theirs) in
            [("main", "side", main, side), ("side", "main", side, main)]
        {
            let mut disputed = BTreeSet::new();
            let mut settled = BTreeMap::new();
            for cell in 0..6 {
                let place = (cell as i64 / 2, ["v", "w"][cell % 2]);
                let base = three_way(Ok(root[cell]), a[cell], b[cell]);
                match three_way(base, ours[cell], theirs[cell]) {
                    Ok(value) => { settled.insert(place, value); }
                    Err(()) => { disputed.insert(place); }
                }
            }
            let conflicts = made.merge(into, from);
            let reported: BTreeSet<_> = conflicts
                .iter()
                .map(|c| {
                    let key = NodeKey::decode(&c.key).expect("key");
                    let Value::Int(id) = key.key()[0] else { panic!("{key:?}") };
                    let property = if c.property.as_deref() == Some("v") { "v" } else { "w" };
                    (id, property)
                })
                .collect();
            prop_assert_eq!(&reported, &disputed);
            for ((id, property), value) in settled {
                prop_assert_eq!(made.value(id, property), value);
            }
            if conflicts.is_empty() {
                // Merged: the other direction would only fast-forward.
                break;
            }
            made.repo.abort_merge().expect("abort");
        }
    }
}
