//! Post-merge graph validation (acetone-14c.3): a merge that is clean at the
//! map level can still break referential integrity or a schema constraint.
//! `merge_manifests` re-validates the merged graph over the changed key set
//! and surfaces any breach as a structured [`GraphViolation`] conflict — data,
//! not an error — leaving the repository untouched at the commit-graph level.

use crate::common::{assert_sound, diverge, edge, init, manifest_at, node, record};
use acetone_graph::merge::{
    Endpoint, GraphViolation, ManifestMerge, MergeConflict, MergeOutcome, merge_manifests,
};
use acetone_graph::repo::{Repository, ResolveSide};
use acetone_model::Value;
use acetone_model::graph_keys::EdgeKey;
use acetone_model::manifest::{Manifest, MapRoot};
use acetone_model::records::EdgeRecord;
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_prolly::{BatchOp, apply_batch, scan};
use acetone_store::GitStore;
use std::collections::BTreeMap;

/// Save what `edit` writes, breaches included, as earlier versions let it.
fn stage(repo: &Repository, edit: impl FnOnce(&mut acetone_graph::repo::Transaction<'_>)) {
    let mut tx = repo.begin_write().expect("begin");
    edit(&mut tx);
    tx.save_unchecked().expect("save");
}

/// Build base + two branches from edit closures, returning the three
/// manifests ready for `merge_manifests`. `ours` runs on `main`; `theirs`
/// runs on a fresh branch `other` forked at base.
fn diverged_manifests(
    repo: &Repository,
    base: impl FnOnce(&mut acetone_graph::repo::Transaction<'_>),
    ours: impl FnOnce(&mut acetone_graph::repo::Transaction<'_>),
    theirs: impl FnOnce(&mut acetone_graph::repo::Transaction<'_>),
) -> (Manifest, Manifest, Manifest) {
    let commit = |message: &str| {
        let tx = repo.begin_write().expect("begin");
        let commit = tx.commit(message, &[], None).expect("commit");
        manifest_at(repo, &commit.to_hex())
    };
    stage(repo, base);
    let base = commit("base");
    let (ours, theirs) = diverge(
        repo,
        || {
            stage(repo, ours);
            commit("ours")
        },
        || {
            stage(repo, theirs);
            commit("theirs")
        },
    );
    (base, ours, theirs)
}

fn merge(repo: &Repository, b: &Manifest, o: &Manifest, t: &Manifest) -> ManifestMerge {
    merge_manifests(repo.store(), b, o, t).expect("merge")
}

fn violations(m: ManifestMerge) -> Vec<GraphViolation> {
    match m {
        ManifestMerge::Conflicts { conflicts, .. } => conflicts
            .into_iter()
            .map(|c| match c {
                MergeConflict::Graph(v) => v,
                other => panic!("expected a graph violation, got {other:?}"),
            })
            .collect(),
        ManifestMerge::Clean(_) => panic!("expected conflicts, got a clean merge"),
    }
}

#[test]
fn ours_adds_edge_theirs_deletes_endpoint_is_a_dangling_conflict() {
    // The headline acceptance case: branch A deletes a node, branch B adds an
    // edge to it. Map-clean (different maps), but the merged graph dangles.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let (b, o, t) = diverged_manifests(
        &repo,
        |tx| {
            for id in [1, 2] {
                tx.put_node(&node(id), &record(&[])).expect("put");
            }
        },
        // ours: add edge 1 -> 2.
        |tx| {
            tx.put_edge(&edge(1, 2), &EdgeRecord::default())
                .expect("edge");
        },
        // theirs: delete node 2 (the edge's destination).
        |tx| tx.delete_node(&node(2)).expect("delete"),
    );

    let vs = violations(merge(&repo, &b, &o, &t));
    assert_eq!(vs.len(), 1, "one dangling edge, got {vs:?}");
    match &vs[0] {
        GraphViolation::DanglingEdge {
            edge: e,
            endpoint,
            role,
        } => {
            assert_eq!(*role, Endpoint::Dst);
            assert_eq!(*e, edge(1, 2).encode_fwd().expect("enc"));
            assert_eq!(*endpoint, node(2).encode().expect("enc"));
        }
        other => panic!("expected DanglingEdge, got {other:?}"),
    }
}

#[test]
fn deleting_the_edge_source_also_dangles() {
    // Symmetric: the deleted node is the edge's *source*.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let (b, o, t) = diverged_manifests(
        &repo,
        |tx| {
            for id in [1, 2] {
                tx.put_node(&node(id), &record(&[])).expect("put");
            }
        },
        |tx| {
            tx.put_edge(&edge(1, 2), &EdgeRecord::default())
                .expect("edge");
        },
        |tx| tx.delete_node(&node(1)).expect("delete"),
    );

    let vs = violations(merge(&repo, &b, &o, &t));
    assert_eq!(vs.len(), 1);
    assert!(matches!(
        &vs[0],
        GraphViolation::DanglingEdge {
            role: Endpoint::Src,
            ..
        }
    ));
}

/// Copy `m` with node `id` removed from its `nodes` map (plumbing that bypasses
/// the transaction boundary, which — ADR-0028 — refuses to leave an edge
/// dangling). Used to fabricate a pre-existing dangling edge.
fn with_node_removed(store: &GitStore, m: &Manifest, id: u8) -> Manifest {
    let nodes = apply_batch(
        store,
        &m.nodes.to_root(m.chunk_params).expect("nodes root"),
        vec![BatchOp::Delete(node(id).encode().expect("encode"))],
    )
    .expect("apply_batch");
    let mut out = m.clone();
    out.nodes = MapRoot::from_root(&nodes);
    out
}

/// Copy `m` with an unrelated node `id` added.
fn with_node_added(store: &GitStore, m: &Manifest, id: u8) -> Manifest {
    let nodes = apply_batch(
        store,
        &m.nodes.to_root(m.chunk_params).expect("nodes root"),
        vec![BatchOp::Put(
            node(id).encode().expect("encode"),
            record(&[]).encode().expect("encode record"),
        )],
    )
    .expect("apply_batch");
    let mut out = m.clone();
    out.nodes = MapRoot::from_root(&nodes);
    out
}

/// Copy `m` with `entry` spliced into its `schema` map, bypassing the
/// transaction boundary exactly as [`with_node_removed`] does — and for the
/// same reason. Since `acetone-2ck.17`, `save_in_place` refuses to install a
/// declaration the data already present contradicts, so no *transaction*
/// produces this state.
///
/// The tests below are therefore fabricated, and must not be deleted later
/// as "an impossible state". Three writers still reach it: `merge` itself,
/// which assembles a merged manifest directly and can pair one branch's
/// tightened declaration with the other's untouched data (`acetone-7qw.14`);
/// `migrate::FormatTransform`, a public trait that rewrites manifests
/// without a transaction (ADR-0066); and any repository written before the
/// check existed. `validate_merged` must cope with all three.
fn with_schema_spliced(store: &GitStore, m: &Manifest, entry: &SchemaEntry) -> Manifest {
    let schema = apply_batch(
        store,
        &m.schema.to_root(m.chunk_params).expect("schema root"),
        vec![BatchOp::Put(entry.map_key(), entry.encode_value())],
    )
    .expect("apply_batch");
    let mut out = m.clone();
    out.schema = MapRoot::from_root(&schema);
    out
}

#[test]
fn a_pre_existing_dangling_edge_is_not_attributed_to_the_merge() {
    // If base already contains a dangling edge (constructed via plumbing — the
    // write path no longer admits one) and neither side touches it, a disjoint
    // clean merge must NOT report it.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());

    // A valid base with nodes 1, 2 and edge 1 -> 2, then drop node 2 by plumbing
    // so the edge dangles in `base` and both sides.
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(1), &record(&[])).expect("put 1");
    tx.put_node(&node(2), &record(&[])).expect("put 2");
    tx.put_edge(&edge(1, 2), &EdgeRecord::default())
        .expect("edge");
    let base_commit = tx.commit("base", &[], None).expect("commit");
    let valid = manifest_at(&repo, &base_commit.to_hex());

    let b = with_node_removed(repo.store(), &valid, 2);
    let o = with_node_added(repo.store(), &b, 3); // ours: unrelated node 3
    let t = with_node_added(repo.store(), &b, 4); // theirs: unrelated node 4

    match merge(&repo, &b, &o, &t) {
        ManifestMerge::Clean(_) => {}
        ManifestMerge::Conflicts { conflicts: c, .. } => {
            panic!("pre-existing dangler must not be a merge conflict: {c:?}")
        }
    }
}

#[test]
fn cross_branch_unique_collision_is_a_conflict() {
    // Schema declares email UNIQUE on N; each side adds a different node with
    // the same email. Map-clean (distinct keys), but the merged graph breaks
    // the constraint.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let def = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        [],
        ["email".to_string()],
    )
    .expect("label def");
    let (b, o, t) = diverged_manifests(
        &repo,
        |tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "N".to_string(),
                def: def.clone(),
            })
            .expect("schema");
        },
        |tx| {
            tx.put_node(&node(1), &record(&[("email", Value::String("a@x".into()))]))
                .expect("put");
        },
        |tx| {
            tx.put_node(&node(2), &record(&[("email", Value::String("a@x".into()))]))
                .expect("put");
        },
    );

    let vs = violations(merge(&repo, &b, &o, &t));
    assert_eq!(vs.len(), 1, "one unique collision, got {vs:?}");
    match &vs[0] {
        GraphViolation::UniqueViolation {
            label,
            property,
            nodes,
            ..
        } => {
            assert_eq!(label, "N");
            assert_eq!(property, "email");
            assert_eq!(
                nodes,
                &vec![
                    node(1).encode().expect("enc"),
                    node(2).encode().expect("enc")
                ]
            );
        }
        other => panic!("expected UniqueViolation, got {other:?}"),
    }
}

#[test]
fn distinct_unique_values_merge_cleanly() {
    // Same schema, but the two added nodes carry *different* emails — no
    // collision, so the merge is clean.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let def = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        [],
        ["email".to_string()],
    )
    .expect("label def");
    let (b, o, t) = diverged_manifests(
        &repo,
        |tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "N".to_string(),
                def: def.clone(),
            })
            .expect("schema");
        },
        |tx| {
            tx.put_node(&node(1), &record(&[("email", Value::String("a@x".into()))]))
                .expect("put");
        },
        |tx| {
            tx.put_node(&node(2), &record(&[("email", Value::String("b@x".into()))]))
                .expect("put");
        },
    );

    assert!(matches!(merge(&repo, &b, &o, &t), ManifestMerge::Clean(_)));
}

#[test]
fn schema_tightening_flags_a_pre_existing_node_missing_the_new_required_property() {
    // ours adds a node without `email`; theirs tightens the schema to require
    // `email`. Merged: the schema requires it, the node lacks it -> breach.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let lax = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        [],
        [],
    )
    .expect("lax");
    let strict = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        ["email".to_string()],
        [],
    )
    .expect("strict");
    let (b, o, t) = diverged_manifests(
        &repo,
        |tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "N".to_string(),
                def: lax.clone(),
            })
            .expect("schema");
        },
        // ours: a node with no email (valid under the lax schema).
        |tx| {
            tx.put_node(&node(1), &record(&[])).expect("put");
        },
        // theirs: tighten the schema to require email.
        |tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "N".to_string(),
                def: strict.clone(),
            })
            .expect("schema");
        },
    );

    let vs = violations(merge(&repo, &b, &o, &t));
    assert_eq!(vs.len(), 1, "one missing-required, got {vs:?}");
    match &vs[0] {
        GraphViolation::MissingRequired { node: n, property } => {
            assert_eq!(*n, node(1).encode().expect("enc"));
            assert_eq!(property, "email");
        }
        other => panic!("expected MissingRequired, got {other:?}"),
    }
}

#[test]
fn a_single_merge_can_report_both_a_dangling_edge_and_a_unique_collision() {
    // Independent breaches in one merge: theirs deletes an edge endpoint while
    // ours introduces a UNIQUE collision. Both must be reported.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let def = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        [],
        ["email".to_string()],
    )
    .expect("label def");
    let (b, o, t) = diverged_manifests(
        &repo,
        |tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "N".to_string(),
                def: def.clone(),
            })
            .expect("schema");
            for id in [1, 2] {
                tx.put_node(&node(id), &record(&[])).expect("put");
            }
            // A base node holding the email that ours will collide with.
            tx.put_node(&node(5), &record(&[("email", Value::String("dup".into()))]))
                .expect("put");
        },
        // ours: add edge 1 -> 2, and a node colliding on email with node 5.
        |tx| {
            tx.put_edge(&edge(1, 2), &EdgeRecord::default())
                .expect("edge");
            tx.put_node(&node(6), &record(&[("email", Value::String("dup".into()))]))
                .expect("put");
        },
        // theirs: delete node 2 (the edge destination).
        |tx| tx.delete_node(&node(2)).expect("delete"),
    );

    let vs = violations(merge(&repo, &b, &o, &t));
    assert_eq!(vs.len(), 2, "one dangling + one unique, got {vs:?}");
    assert!(
        vs.iter()
            .any(|v| matches!(v, GraphViolation::DanglingEdge { .. })),
        "expected a dangling edge in {vs:?}"
    );
    assert!(
        vs.iter()
            .any(|v| matches!(v, GraphViolation::UniqueViolation { .. })),
        "expected a unique violation in {vs:?}"
    );
}

#[test]
fn modifying_a_node_to_drop_a_required_property_is_a_conflict() {
    // Existence breach driven by a node change (not a schema change): the
    // schema requires `email`; ours rewrites a node's record to drop it while
    // theirs edits an unrelated node, so the record merges in cleanly.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let def = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        ["email".to_string()],
        [],
    )
    .expect("label def");
    let (b, o, t) = diverged_manifests(
        &repo,
        |tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "N".to_string(),
                def: def.clone(),
            })
            .expect("schema");
            tx.put_node(&node(1), &record(&[("email", Value::String("a@x".into()))]))
                .expect("put");
            tx.put_node(&node(2), &record(&[("email", Value::String("b@x".into()))]))
                .expect("put");
        },
        // ours: overwrite node 1 with a record lacking `email` (plumbing lets
        // this through; the merge validation is what must catch it).
        |tx| {
            tx.put_node(&node(1), &record(&[])).expect("put");
        },
        // theirs: touch only node 2.
        |tx| {
            tx.put_node(&node(2), &record(&[("email", Value::String("c@x".into()))]))
                .expect("put");
        },
    );

    let vs = violations(merge(&repo, &b, &o, &t));
    assert_eq!(vs.len(), 1, "one missing-required, got {vs:?}");
    assert!(matches!(
        &vs[0],
        GraphViolation::MissingRequired { property, .. } if property == "email"
    ));
}

#[test]
fn a_pre_existing_unique_collision_is_not_attributed_to_a_disjoint_merge() {
    // base already violates a UNIQUE constraint (two nodes share the value);
    // neither side touches those nodes, so a disjoint merge must stay clean.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let def = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        [],
        ["email".to_string()],
    )
    .expect("label def");
    let (b, o, t) = diverged_manifests(
        &repo,
        // base: nodes 1 and 2 already share an email (plumbing admits it).
        |tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "N".to_string(),
                def: def.clone(),
            })
            .expect("schema");
            tx.put_node(&node(1), &record(&[("email", Value::String("dup".into()))]))
                .expect("put");
            tx.put_node(&node(2), &record(&[("email", Value::String("dup".into()))]))
                .expect("put");
        },
        |tx| {
            tx.put_node(&node(3), &record(&[("email", Value::String("x".into()))]))
                .expect("put");
        },
        |tx| {
            tx.put_node(&node(4), &record(&[("email", Value::String("y".into()))]))
                .expect("put");
        },
    );

    match merge(&repo, &b, &o, &t) {
        ManifestMerge::Clean(_) => {}
        ManifestMerge::Conflicts { conflicts: c, .. } => {
            panic!("pre-existing UNIQUE collision must not be a merge conflict: {c:?}")
        }
    }
}

#[test]
fn validation_is_deterministic() {
    // Repeating the same merge yields byte-identical violations.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let (b, o, t) = diverged_manifests(
        &repo,
        |tx| {
            for id in [1, 2] {
                tx.put_node(&node(id), &record(&[])).expect("put");
            }
        },
        |tx| {
            tx.put_edge(&edge(1, 2), &EdgeRecord::default())
                .expect("edge");
        },
        |tx| tx.delete_node(&node(2)).expect("delete"),
    );
    let first = violations(merge(&repo, &b, &o, &t));
    let again = violations(merge(&repo, &b, &o, &t));
    assert_eq!(first, again);
}

#[test]
fn a_dangling_merge_enters_merge_in_progress_without_advancing_the_branch() {
    // Through Repository::merge, a validation breach surfaces as
    // MergeOutcome::Conflicts and — since acetone-mws — enters merge-in-progress
    // (MERGE_HEAD set, the conflicts map lists the violation) so it can be
    // repaired by editing the graph, without advancing the branch.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let mut tx = repo.begin_write().expect("begin");
    for id in [1, 2] {
        tx.put_node(&node(id), &record(&[])).expect("put");
    }
    let base = tx.commit("base", &[], None).expect("commit");

    repo.create_branch("other", Some(&base.to_hex()))
        .expect("branch");
    repo.checkout_branch("other").expect("checkout");
    let mut tx = repo.begin_write().expect("begin");
    tx.delete_node(&node(2)).expect("delete");
    let theirs = tx.commit("theirs deletes 2", &[], None).expect("commit");

    repo.checkout_branch("main").expect("checkout");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_edge(&edge(1, 2), &EdgeRecord::default())
        .expect("edge");
    let ours = tx.commit("ours adds 1->2", &[], None).expect("commit");

    match repo.merge("other", "merge other").expect("merge") {
        MergeOutcome::Conflicts(conflicts) => {
            assert_eq!(conflicts.len(), 1);
            assert!(matches!(
                &conflicts[0],
                MergeConflict::Graph(GraphViolation::DanglingEdge { .. })
            ));
        }
        other => panic!("expected Conflicts, got {other:?}"),
    }
    // The branch head does not move (no merge commit), but the merge is now in
    // progress: MERGE_HEAD names theirs, the conflicts map lists the violation,
    // and the workspace holds the partial merge.
    assert_eq!(repo.head_commit().expect("head"), Some(ours));
    assert_eq!(repo.merge_head().expect("merge head"), Some(theirs));
    assert_eq!(repo.conflicts().expect("conflicts").len(), 1);
    assert!(repo.is_dirty().expect("dirty"));
}

#[test]
fn merging_an_indexed_repository_rebuilds_the_index_not_refuses_it() {
    // U9 (pre-0.1 review): a stale guard refused any merge of a repository that
    // carried a secondary index. Indexes are derived (Invariant #5), so the
    // merge rebuilds them from the merged nodes, exactly as it rebuilds edges_rev.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let def = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        [],
        [],
    )
    .expect("label def");
    let (b, o, t) = diverged_manifests(
        &repo,
        |tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "N".into(),
                def: def.clone(),
            })
            .expect("schema");
            tx.put_schema(&SchemaEntry::Index {
                name: "by_region".into(),
                def: IndexDef::new("N", vec!["region".into()]).expect("index def"),
            })
            .expect("index");
        },
        |tx| {
            tx.put_node(&node(1), &record(&[("region", Value::String("eu".into()))]))
                .expect("put");
        },
        |tx| {
            tx.put_node(&node(2), &record(&[("region", Value::String("us".into()))]))
                .expect("put");
        },
    );

    match merge(&repo, &b, &o, &t) {
        ManifestMerge::Clean(merged) => {
            let root = merged
                .indexes
                .get("by_region")
                .expect("index survives the merge")
                .to_root(merged.chunk_params)
                .expect("root");
            let count = scan(repo.store(), &root, ..).expect("scan").count();
            assert_eq!(count, 2, "the merged index has one entry per merged node");
        }
        other => panic!("an indexed merge must be clean, not refused: {other:?}"),
    }
}

#[test]
fn repository_merge_of_an_indexed_repo_commits_and_stays_fsck_clean() {
    // End-to-end through Repository::merge: a real three-way merge on an indexed
    // repository commits, and the rebuilt index is consistent with the merged
    // nodes (fsck's index-consistency check passes).
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let def = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        [],
        [],
    )
    .expect("label def");

    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::Label {
        name: "N".into(),
        def,
    })
    .expect("schema");
    tx.put_schema(&SchemaEntry::Index {
        name: "by_region".into(),
        def: IndexDef::new("N", vec!["region".into()]).expect("index def"),
    })
    .expect("index");
    let base = tx.commit("base", &[], None).expect("commit");

    repo.create_branch("other", Some(&base.to_hex()))
        .expect("branch");
    repo.checkout_branch("other").expect("checkout");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(2), &record(&[("region", Value::String("us".into()))]))
        .expect("put");
    tx.commit("theirs adds 2", &[], None).expect("commit");

    repo.checkout_branch("main").expect("checkout");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(1), &record(&[("region", Value::String("eu".into()))]))
        .expect("put");
    tx.commit("ours adds 1", &[], None).expect("commit");

    match repo.merge("other", "merge other").expect("merge") {
        MergeOutcome::Merged(_) | MergeOutcome::FastForward(_) => {}
        other => panic!("expected a completed merge, got {other:?}"),
    }
    assert_sound(&repo);
}

#[test]
fn resolving_a_cell_conflict_on_an_indexed_property_keeps_the_index_consistent() {
    // U9 regression, the riskiest path: a cell conflict on an *indexed* property.
    // Mid-merge the conflicted node has no region, so the rebuilt index must hold
    // no stale entry for it; after resolution the
    // index must gain exactly the resolved entry. fsck (index-consistency,
    // Invariant #5) must be clean at both points.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let def = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        [],
        [],
    )
    .expect("label def");

    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::Label {
        name: "N".into(),
        def,
    })
    .expect("schema");
    tx.put_schema(&SchemaEntry::Index {
        name: "by_region".into(),
        def: IndexDef::new("N", vec!["region".into()]).expect("index def"),
    })
    .expect("index");
    tx.put_node(
        &node(1),
        &record(&[("region", Value::String("base".into()))]),
    )
    .expect("put");
    let base = tx.commit("base", &[], None).expect("commit");

    repo.create_branch("other", Some(&base.to_hex()))
        .expect("branch");
    repo.checkout_branch("other").expect("checkout");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(1), &record(&[("region", Value::String("us".into()))]))
        .expect("put");
    tx.commit("theirs sets us", &[], None).expect("commit");

    repo.checkout_branch("main").expect("checkout");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(1), &record(&[("region", Value::String("eu".into()))]))
        .expect("put");
    tx.commit("ours sets eu", &[], None).expect("commit");

    // A cell conflict on node 1's region: enters merge-in-progress.
    match repo.merge("other", "merge other").expect("merge") {
        MergeOutcome::Conflicts(_) => {}
        other => panic!("expected a cell conflict, got {other:?}"),
    }
    assert!(repo.merge_head().expect("merge head").is_some());
    // Mid-merge the node is there without its region, so the index carries no
    // entry for it, and fsck's index-consistency check passes.
    let indexed = || -> Vec<Vec<u8>> {
        let manifest = repo.workspace_manifest().expect("manifest");
        let root = manifest.indexes["by_region"]
            .to_root(manifest.chunk_params)
            .expect("root");
        scan(repo.store(), &root, ..)
            .expect("scan")
            .map(|item| item.expect("entry").0.to_vec())
            .collect()
    };
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let conflicted = snapshot.get_node(&node(1)).expect("get").expect("present");
    assert!(!conflicted.properties().contains_key("region"));
    assert_eq!(indexed(), Vec::<Vec<u8>>::new());
    assert_sound(&repo);

    repo.resolve_all(ResolveSide::Ours).expect("resolve");
    let tx = repo.begin_write().expect("begin");
    tx.commit("complete", &[], None).expect("commit");

    // Post-resolution: exactly one index entry (region = eu → node 1), fsck clean.
    assert_sound(&repo);
    let entries = indexed();
    assert_eq!(
        entries.len(),
        1,
        "one resolved index entry, got {entries:?}"
    );
}

#[test]
fn schema_retyping_flags_a_node_whose_value_contradicts_the_new_type() {
    // The merge-specific type breach neither side can catch alone (ADR-0066):
    // ours writes `port` as a string (legal — the base schema declares no
    // type); theirs retypes `port` to int. Each commit is valid on its own,
    // so the write-time check in `persist` never saw a violation; only the
    // merged state breaches.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let untyped = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        [],
        [],
    )
    .expect("untyped");
    let typed = LabelDef::new(
        vec!["id".to_string()],
        BTreeMap::from([
            ("id".to_owned(), PropertyType::Int),
            ("port".to_string(), PropertyType::Int),
        ]),
        [],
        [],
    )
    .expect("typed");
    let (b, o, t) = diverged_manifests(
        &repo,
        |tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "N".to_string(),
                def: untyped.clone(),
            })
            .expect("schema");
        },
        // ours: a string port, valid under the untyped base schema.
        |tx| {
            tx.put_node(&node(1), &record(&[("port", Value::String("8080".into()))]))
                .expect("put");
        },
        // theirs: declare port an int.
        |tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "N".to_string(),
                def: typed.clone(),
            })
            .expect("schema");
        },
    );

    let vs = violations(merge(&repo, &b, &o, &t));
    assert_eq!(vs.len(), 1, "one wrong-type, got {vs:?}");
    match &vs[0] {
        GraphViolation::WrongType {
            node: n,
            property,
            declared,
            actual,
        } => {
            assert_eq!(*n, node(1).encode().expect("enc"));
            assert_eq!(property, "port");
            assert_eq!(*declared, PropertyType::Int);
            assert_eq!(*actual, PropertyType::String);
        }
        other => panic!("expected WrongType, got {other:?}"),
    }
}

#[test]
fn a_conforming_value_under_a_retyped_property_merges_cleanly() {
    // The mirror of the test above: the same retyping merge, but the node's
    // value already satisfies the new declaration. Without this, a validator
    // that flagged every retyped property regardless of value would pass the
    // test above and still be wrong.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let untyped = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        [],
        [],
    )
    .expect("untyped");
    let typed = LabelDef::new(
        vec!["id".to_string()],
        BTreeMap::from([
            ("id".to_owned(), PropertyType::Int),
            ("port".to_string(), PropertyType::Int),
        ]),
        [],
        [],
    )
    .expect("typed");
    let (b, o, t) = diverged_manifests(
        &repo,
        |tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "N".to_string(),
                def: untyped.clone(),
            })
            .expect("schema");
        },
        |tx| {
            tx.put_node(&node(1), &record(&[("port", Value::Int(8080))]))
                .expect("put");
        },
        |tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "N".to_string(),
                def: typed.clone(),
            })
            .expect("schema");
        },
    );

    assert!(matches!(merge(&repo, &b, &o, &t), ManifestMerge::Clean(_)));
}

#[test]
fn retyping_alone_flags_an_untouched_pre_existing_node() {
    // The `newly_declared` half of the responsibility rule (PR #226 review,
    // S1). Both other type tests have "ours" write the node, so `changed` is
    // true and the rule's second term is never what fires — replacing
    // `changed || newly_declared` with `changed` alone could not fail either
    // of them.
    //
    // Here the node exists in the BASE and neither side touches it; only
    // "theirs" retypes the property. The merged schema newly declares `port`
    // an int over a string the merge did not write, which is a tightening a
    // pre-existing node may not satisfy — the same shape as
    // `schema_tightening_flags_a_pre_existing_node_missing_the_new_required_property`
    // for existence.
    //
    // "theirs" installs the declaration through PLUMBING rather than a
    // commit, because `acetone-2ck.17` closed the route a transaction had:
    // `save_in_place` now refuses to declare `port: int` on a branch whose
    // own data already carries a string one. That is the correct refusal —
    // and it is precisely why this arm still needs a test. `merge` writes
    // its merged manifest directly, never through a transaction, so it can
    // still assemble one side's tightened schema over the other's untouched
    // data; and a repository written before the check carries the state
    // outright.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let untyped = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        [],
        [],
    )
    .expect("untyped");
    let typed = SchemaEntry::Label {
        name: "N".to_string(),
        def: LabelDef::new(
            vec!["id".to_string()],
            BTreeMap::from([
                ("id".to_owned(), PropertyType::Int),
                ("port".to_string(), PropertyType::Int),
            ]),
            [],
            [],
        )
        .expect("typed"),
    };
    let (b, o, t) = diverged_manifests(
        &repo,
        // Base: the schema AND the node, with a string port.
        |tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "N".to_string(),
                def: untyped.clone(),
            })
            .expect("schema");
            tx.put_node(&node(1), &record(&[("port", Value::String("8080".into()))]))
                .expect("put");
        },
        // ours: an unrelated node, so node(1) is untouched by this merge.
        |tx| {
            tx.put_node(&node(2), &record(&[])).expect("put");
        },
        // theirs: no committed change; the retype is spliced in below.
        |tx| {
            tx.put_node(&node(3), &record(&[])).expect("put");
        },
    );
    let t = with_schema_spliced(repo.store(), &t, &typed);

    let vs = violations(merge(&repo, &b, &o, &t));
    assert_eq!(
        vs.len(),
        1,
        "one wrong-type on the untouched node, got {vs:?}"
    );
    match &vs[0] {
        GraphViolation::WrongType {
            node: n, property, ..
        } => {
            assert_eq!(*n, node(1).encode().expect("enc"));
            assert_eq!(property, "port");
        }
        other => panic!("expected WrongType, got {other:?}"),
    }
}

#[test]
fn a_pre_existing_type_violation_is_not_attributed_to_a_disjoint_merge() {
    // The other half of the responsibility rule: a breach already present in
    // the base under the SAME declaration is not the merge's doing, so a
    // merge touching neither the node nor the declaration must stay clean.
    // Without this, replacing `changed || newly_declared` with a bare `true`
    // passes every other type test (PR #226 review, S1).
    //
    // The violating base is built by PLUMBING, because no write path produces
    // it. An earlier version of this test used two commits — write the string
    // under an untyped label, then declare `int` in a second, node-free
    // transaction — and noted that "declaring a type stages no nodes, so the
    // second commit installs it over the existing value". That was true, and
    // it was a bug rather than a technique: it is exactly the hole
    // `acetone-2ck.17` closed, and with the key seek trusting declarations it
    // produced a silent wrong answer. `save_in_place` now refuses the second
    // commit. The state itself remains worth testing — a repository written
    // before the check carries it, and `fsck` reports it — so it is
    // fabricated directly, as this file already does for a dangling edge.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let untyped = LabelDef::new(
        vec!["id".to_string()],
        [("id".to_owned(), PropertyType::Int)].into(),
        [],
        [],
    )
    .expect("untyped");
    let typed = SchemaEntry::Label {
        name: "N".to_string(),
        def: LabelDef::new(
            vec!["id".to_string()],
            BTreeMap::from([
                ("id".to_owned(), PropertyType::Int),
                ("port".to_string(), PropertyType::Int),
            ]),
            [],
            [],
        )
        .expect("typed"),
    };

    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::Label {
        name: "N".to_string(),
        def: untyped,
    })
    .expect("schema");
    tx.put_node(&node(1), &record(&[("port", Value::String("8080".into()))]))
        .expect("put");
    let base_commit = tx.commit("untyped node", &[], None).expect("commit");
    let base_m = with_schema_spliced(
        repo.store(),
        &manifest_at(&repo, &base_commit.to_hex()),
        &typed,
    );

    // Two disjoint, conforming additions on either side. Neither touches
    // node(1), and neither changes the declaration — both inherit it from
    // the fabricated base, so it is spliced onto both sides too.
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(2), &record(&[("port", Value::Int(80))]))
        .expect("put");
    let ours_commit = tx.commit("ours", &[], None).expect("commit");
    let ours_m = with_schema_spliced(
        repo.store(),
        &manifest_at(&repo, &ours_commit.to_hex()),
        &typed,
    );

    repo.create_branch("other", Some(&base_commit.to_hex()))
        .expect("branch");
    repo.checkout_branch("other").expect("checkout");
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(3), &record(&[("port", Value::Int(443))]))
        .expect("put");
    let theirs_commit = tx.commit("theirs", &[], None).expect("commit");
    let theirs_m = with_schema_spliced(
        repo.store(),
        &manifest_at(&repo, &theirs_commit.to_hex()),
        &typed,
    );

    // The pre-existing breach on node(1) is real — fsck reports it — but it
    // is not this merge's responsibility.
    assert!(matches!(
        merge(&repo, &base_m, &ours_m, &theirs_m),
        ManifestMerge::Clean(_)
    ));
}

/// The edge counterpart of the retype-merge case above (acetone-7qw.12):
/// one side tightens a relationship property's type while the other side's
/// data — untouched by this merge — already contradicts it. Neither side
/// is individually illegal; only the merged state breaches, surfaced as
/// `EdgeWrongType` on the same responsibility rule.
#[test]
fn a_rel_retype_merged_over_contradicting_edges_is_a_violation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let untyped_rel = SchemaEntry::RelType {
        name: "LINKS".to_string(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("untyped"),
    };
    let typed_rel = SchemaEntry::RelType {
        name: "LINKS".to_string(),
        def: RelTypeDef::new(
            None,
            BTreeMap::from([("weight".to_string(), PropertyType::Int)]),
            [],
        )
        .expect("typed"),
    };
    let edge = EdgeKey::new(node(1), "LINKS", node(2), Value::Null).expect("edge");
    let (b, o, t) = diverged_manifests(
        &repo,
        // Base: label, rel type (untyped), two nodes and the string-weighted
        // edge every later state carries untouched.
        |tx| {
            tx.put_schema(&untyped_rel).expect("rel schema");
            tx.put_node(&node(1), &record(&[])).expect("put");
            tx.put_node(&node(2), &record(&[])).expect("put");
            tx.put_edge(
                &edge,
                &EdgeRecord::new(BTreeMap::from([(
                    "weight".to_owned(),
                    Value::String("heavy".into()),
                )])),
            )
            .expect("edge");
        },
        // ours: an unrelated node.
        |tx| {
            tx.put_node(&node(3), &record(&[])).expect("put");
        },
        // theirs: no committed change; the retype is spliced in below.
        |tx| {
            tx.put_node(&node(4), &record(&[])).expect("put");
        },
    );
    let t = with_schema_spliced(repo.store(), &t, &typed_rel);

    let vs = violations(merge(&repo, &b, &o, &t));
    assert_eq!(
        vs.len(),
        1,
        "one wrong-type on the untouched edge, got {vs:?}"
    );
    match &vs[0] {
        GraphViolation::EdgeWrongType {
            edge: e, property, ..
        } => {
            assert_eq!(*e, edge.encode_fwd().expect("enc"));
            assert_eq!(property, "weight");
        }
        other => panic!("expected EdgeWrongType, got {other:?}"),
    }
}
