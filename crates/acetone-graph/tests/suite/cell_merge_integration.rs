//! End-to-end cell-wise (per-property) merge through `Repository::merge`
//! (ADR-0035, acetone-clm). The unit-level per-property/label three-way merge
//! is proven in `crate::cell_merge`; this file drives the whole pipeline —
//! prolly whole-record conflict → cell-wise refinement → partial merged record
//! written back → per-property conflicts persisted → per-property resolution
//! that preserves the auto-merged properties — and re-checks that derived maps
//! are consistent (Invariant #5).

use crate::common::{assert_sound, diverge, init, labelled_record, node, text};
use acetone_graph::merge::MergeOutcome;
use acetone_graph::repo::{Repository, ResolveSide};
use acetone_model::Value;
use acetone_model::graph_keys::EdgeKey;
use acetone_model::records::EdgeRecord;
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, SchemaEntry};
use acetone_prolly::scan;
use std::collections::BTreeMap;

/// Fork base → `other` (theirs) and `main` (ours), running each edit closure,
/// then merge `other` into `main`. Returns the [`MergeOutcome`].
fn diverge_and_merge(
    repo: &Repository,
    base: impl FnOnce(&mut acetone_graph::repo::Transaction<'_>),
    ours: impl FnOnce(&mut acetone_graph::repo::Transaction<'_>),
    theirs: impl FnOnce(&mut acetone_graph::repo::Transaction<'_>),
) -> MergeOutcome {
    let mut tx = repo.begin_write().expect("begin");
    base(&mut tx);
    tx.commit("base", &[], None).expect("commit");
    diverge(
        repo,
        || {
            let mut tx = repo.begin_write().expect("begin");
            ours(&mut tx);
            tx.commit("ours", &[], None).expect("commit");
        },
        || {
            let mut tx = repo.begin_write().expect("begin");
            theirs(&mut tx);
            tx.commit("theirs", &[], None).expect("commit");
        },
    );
    repo.merge("other", "merge other").expect("merge")
}

/// The workspace node's property value, or `None` when the node or property is
/// absent.
fn prop(repo: &Repository, id: u8, name: &str) -> Option<Value> {
    let snap = repo.workspace_snapshot().expect("snapshot");
    snap.get_node(&node(id))
        .expect("get")
        .and_then(|r| r.properties().get(name).cloned())
}

#[test]
fn divergent_properties_on_one_node_auto_merge() {
    // The flagship case (exit criterion 4): import sets os_version on a node
    // while a human sets owner on the *same* node. Different properties, so the
    // merge is clean — no conflict — and both edits land.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());

    let outcome = diverge_and_merge(
        &repo,
        |tx| {
            tx.put_node(&node(1), &labelled_record(&[], &[("name", text("web"))]))
                .expect("put");
        },
        |tx| {
            tx.put_node(
                &node(1),
                &labelled_record(&[], &[("name", text("web")), ("owner", text("ops-team"))]),
            )
            .expect("put");
        },
        |tx| {
            tx.put_node(
                &node(1),
                &labelled_record(&[], &[("name", text("web")), ("os_version", text("12"))]),
            )
            .expect("put");
        },
    );

    assert!(
        matches!(
            outcome,
            MergeOutcome::Merged(_) | MergeOutcome::FastForward(_)
        ),
        "divergent-property edits must merge cleanly, got {outcome:?}"
    );
    assert_eq!(prop(&repo, 1, "owner"), Some(text("ops-team")));
    assert_eq!(prop(&repo, 1, "os_version"), Some(text("12")));
    assert_eq!(prop(&repo, 1, "name"), Some(text("web")));
    assert_sound(&repo);
}

#[test]
fn a_partial_conflict_keeps_auto_merged_properties_and_resolves_the_rest() {
    // One node, two properties edited: `owner` diverges (a genuine per-property
    // conflict), `os_version` is one-sided (auto-merged). Mid-merge the node is
    // present with the auto-merged `os_version`, the conflicted `owner` is
    // withheld, and resolving `--all-ours` restores it without disturbing the
    // auto-merged property.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());

    let outcome = diverge_and_merge(
        &repo,
        |tx| {
            tx.put_node(&node(1), &labelled_record(&[], &[("owner", text("base"))]))
                .expect("put");
        },
        |tx| {
            tx.put_node(
                &node(1),
                &labelled_record(
                    &[],
                    &[("owner", text("ops-team")), ("os_version", text("12"))],
                ),
            )
            .expect("put");
        },
        |tx| {
            tx.put_node(&node(1), &labelled_record(&[], &[("owner", text("ci"))]))
                .expect("put");
        },
    );
    match outcome {
        MergeOutcome::Conflicts(c) => {
            assert_eq!(c.len(), 1, "exactly the owner property conflicts");
        }
        other => panic!("expected one property conflict, got {other:?}"),
    }

    // Mid-merge: the one-sided property is already merged in; the conflicted
    // one is withheld.
    assert_eq!(prop(&repo, 1, "os_version"), Some(text("12")));
    assert_eq!(prop(&repo, 1, "owner"), None);

    assert_eq!(repo.resolve_all(ResolveSide::Ours).expect("resolve"), 1);
    // Ours' owner is restored; the auto-merged os_version is untouched.
    assert_eq!(prop(&repo, 1, "owner"), Some(text("ops-team")));
    assert_eq!(prop(&repo, 1, "os_version"), Some(text("12")));

    let tx = repo.begin_write().expect("begin");
    tx.commit("complete", &[], None).expect("commit");
    assert!(repo.merge_head().expect("merge head").is_none());
    assert_sound(&repo);
}

#[test]
fn resolve_theirs_picks_the_other_side_for_the_conflicted_property() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let outcome = diverge_and_merge(
        &repo,
        |tx| {
            tx.put_node(&node(1), &labelled_record(&[], &[("owner", text("base"))]))
                .expect("put");
        },
        |tx| {
            tx.put_node(
                &node(1),
                &labelled_record(&[], &[("owner", text("ops-team")), ("note", text("kept"))]),
            )
            .expect("put");
        },
        |tx| {
            tx.put_node(&node(1), &labelled_record(&[], &[("owner", text("ci"))]))
                .expect("put");
        },
    );
    assert!(matches!(outcome, MergeOutcome::Conflicts(_)));
    repo.resolve_all(ResolveSide::Theirs).expect("resolve");
    // Theirs deleted `note` relative to ours' add, but `note` is a one-sided
    // add (auto-merged), so it survives; only the conflicted `owner` follows
    // theirs.
    assert_eq!(prop(&repo, 1, "owner"), Some(text("ci")));
    assert_eq!(prop(&repo, 1, "note"), Some(text("kept")));
}

#[test]
fn a_property_deleted_on_one_side_and_changed_on_the_other_conflicts() {
    // Property-level delete-vs-modify: ours removes `owner`, theirs changes it.
    // The node's existence is not disputed, so the node survives; only `owner`
    // is a per-property conflict.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let outcome = diverge_and_merge(
        &repo,
        |tx| {
            tx.put_node(
                &node(1),
                &labelled_record(&[], &[("owner", text("base")), ("keep", text("k"))]),
            )
            .expect("put");
        },
        |tx| {
            // ours deletes `owner` (keeps only `keep`).
            tx.put_node(&node(1), &labelled_record(&[], &[("keep", text("k"))]))
                .expect("put");
        },
        |tx| {
            tx.put_node(
                &node(1),
                &labelled_record(&[], &[("owner", text("changed")), ("keep", text("k"))]),
            )
            .expect("put");
        },
    );
    match outcome {
        MergeOutcome::Conflicts(c) => assert_eq!(c.len(), 1),
        other => panic!("expected a property conflict, got {other:?}"),
    }
    // The node lives; `keep` is untouched, `owner` is withheld pending resolve.
    assert_eq!(prop(&repo, 1, "keep"), Some(text("k")));
    assert_eq!(prop(&repo, 1, "owner"), None);
}

#[test]
fn secondary_labels_merge_set_wise_through_a_repository_merge() {
    // ours adds label B, theirs adds label C, to the same node — set-wise
    // union, no conflict.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let outcome = diverge_and_merge(
        &repo,
        |tx| {
            tx.put_node(&node(1), &labelled_record(&["A"], &[("v", Value::Int(0))]))
                .expect("put");
        },
        |tx| {
            tx.put_node(
                &node(1),
                &labelled_record(&["A", "B"], &[("v", Value::Int(0))]),
            )
            .expect("put");
        },
        |tx| {
            tx.put_node(
                &node(1),
                &labelled_record(&["A", "C"], &[("v", Value::Int(0))]),
            )
            .expect("put");
        },
    );
    assert!(
        matches!(
            outcome,
            MergeOutcome::Merged(_) | MergeOutcome::FastForward(_)
        ),
        "set-wise label edits must merge cleanly, got {outcome:?}"
    );
    let snap = repo.workspace_snapshot().expect("snapshot");
    let labels = snap
        .get_node(&node(1))
        .expect("get")
        .expect("node present")
        .secondary_labels()
        .to_vec();
    assert_eq!(
        labels,
        vec!["A".to_string(), "B".to_string(), "C".to_string()]
    );
}

#[test]
fn edge_property_divergence_auto_merges() {
    // Edges carry the same cell-wise machinery: two branches set different
    // properties on the same edge → clean merge.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let e = EdgeKey::new(node(1), "R", node(2), Value::Null).expect("edge");
    let e2 = e.clone();
    let e3 = e.clone();

    let outcome = diverge_and_merge(
        &repo,
        |tx| {
            tx.put_node(&node(1), &labelled_record(&[], &[]))
                .expect("put");
            tx.put_node(&node(2), &labelled_record(&[], &[]))
                .expect("put");
            tx.put_edge(
                &e,
                &EdgeRecord::new(BTreeMap::from([("since".to_string(), Value::Int(2020))])),
            )
            .expect("edge");
        },
        |tx| {
            tx.put_edge(
                &e2,
                &EdgeRecord::new(BTreeMap::from([
                    ("since".to_string(), Value::Int(2020)),
                    ("weight".to_string(), Value::Int(5)),
                ])),
            )
            .expect("edge");
        },
        |tx| {
            tx.put_edge(
                &e3,
                &EdgeRecord::new(BTreeMap::from([
                    ("since".to_string(), Value::Int(2020)),
                    ("colour".to_string(), text("red")),
                ])),
            )
            .expect("edge");
        },
    );
    assert!(
        matches!(
            outcome,
            MergeOutcome::Merged(_) | MergeOutcome::FastForward(_)
        ),
        "divergent edge properties must merge cleanly, got {outcome:?}"
    );
    assert_sound(&repo);
}

#[test]
fn a_cell_merged_indexed_property_stays_index_consistent() {
    // A one-sided change to an *indexed* property auto-merges (no conflict);
    // the derived index must be rebuilt to match the merged node exactly
    // (Invariant #5: merge == reindex). fsck's index-consistency check is the
    // independent oracle.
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
    // Base node with region=base and owner=x, alongside the schema.
    tx.put_node(
        &node(1),
        &labelled_record(&[], &[("region", text("base")), ("owner", text("x"))]),
    )
    .expect("put");
    let base = tx.commit("base", &[], None).expect("commit");

    repo.create_branch("other", Some(&base.to_hex()))
        .expect("branch");
    repo.checkout_branch("other").expect("checkout");
    // theirs changes owner (a *different*, non-indexed property).
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(
        &node(1),
        &labelled_record(&[], &[("region", text("base")), ("owner", text("g"))]),
    )
    .expect("put");
    tx.commit("theirs owner", &[], None).expect("commit");

    repo.checkout_branch("main").expect("checkout");
    // ours changes the indexed region.
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(
        &node(1),
        &labelled_record(&[], &[("region", text("eu")), ("owner", text("x"))]),
    )
    .expect("put");
    tx.commit("ours region", &[], None).expect("commit");

    match repo.merge("other", "merge other").expect("merge") {
        MergeOutcome::Merged(_) | MergeOutcome::FastForward(_) => {}
        other => panic!("a divergent-property merge must be clean, got {other:?}"),
    }
    // The merged node holds ours' indexed value and theirs' owner.
    assert_eq!(prop(&repo, 1, "region"), Some(text("eu")));
    assert_eq!(prop(&repo, 1, "owner"), Some(text("g")));

    // Index consistency: exactly one entry, region=eu → node 1, and fsck clean.
    assert_sound(&repo);
    let manifest = repo.workspace_manifest().expect("manifest");
    let root = manifest
        .indexes
        .get("by_region")
        .expect("index present")
        .to_root(manifest.chunk_params)
        .expect("root");
    let count = scan(repo.store(), &root, ..).expect("scan").count();
    assert_eq!(count, 1, "one index entry for the single merged node");
}
