//! A label declared with no key (ADR-0133): nodes bear it beside the label that
//! identifies them, and none is ever stored under it.

use std::collections::BTreeMap;

use crate::common::{
    assert_sound, diverge, labelled_record, manifest_at, node, provenance, record, temp_repo, text,
};
use acetone_graph::GraphError;
use acetone_graph::import;
use acetone_graph::import::{EndpointRef, ImportOptions, ImportRecord, VecExtractor};
use acetone_graph::merge::{
    GraphViolation, ManifestMerge, MergeConflict, MergeOutcome, merge_manifests,
};
use acetone_graph::projection::{ProjectionError, node_table, project};
use acetone_graph::repo::{Repository, Transaction};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, SchemaEntry};
use proptest::prelude::*;

/// Label `name` with the key `key`, or with none.
fn label(name: &str, key: &[&str]) -> SchemaEntry {
    let def = match key {
        [] => LabelDef::keyless(BTreeMap::new(), [], []),
        key => {
            let key: Vec<String> = key.iter().map(|name| (*name).to_owned()).collect();
            let types = key.iter().map(|name| (name.clone(), PropertyType::Int));
            LabelDef::new(key.clone(), types.collect(), [], [])
        }
    };
    SchemaEntry::Label {
        name: name.to_owned(),
        def: def.expect("label"),
    }
}

fn under(name: &str, id: i64) -> NodeKey {
    NodeKey::new(name, vec![Value::Int(id)]).expect("key")
}

fn save(
    repo: &Repository,
    stage: impl FnOnce(&mut Transaction<'_>) -> Result<(), GraphError>,
) -> Result<(), GraphError> {
    let mut tx = repo.begin_write()?;
    stage(&mut tx)?;
    tx.save().map(drop)
}

/// `N`, keyed by `id`, and `Extra`, with no key.
fn graph() -> (tempfile::TempDir, Repository) {
    let (dir, repo) = temp_repo();
    save(&repo, |tx| {
        tx.put_schema(&label("N", &["id"]))?;
        tx.put_schema(&label("Extra", &[]))
    })
    .expect("schema");
    (dir, repo)
}

#[test]
fn a_node_bears_it_but_is_not_stored_under_it() {
    let (_dir, repo) = graph();
    let index = SchemaEntry::Index {
        name: "extra_v".into(),
        def: IndexDef::new("Extra", vec!["v".into()]).expect("index"),
    };
    save(&repo, |tx| {
        tx.put_schema(&index)?;
        tx.put_node(&node(1), &labelled_record(&["Extra"], &[("v", text("x"))]))
    })
    .expect("beside its own label");
    assert_sound(&repo);

    let refused = save(&repo, |tx| tx.put_node(&under("Extra", 1), &record(&[])));
    assert_eq!(
        refused.expect_err("no key").to_string(),
        r#"cannot write a node that contradicts its label's key: "Extra" [1] is stored under "Extra", which is declared with no key to identify a node by"#
    );
}

/// The library's lookups by key say what is wrong, not how many values to give.
#[test]
fn a_lookup_by_its_key_says_that_it_has_none() {
    let (_dir, repo) = graph();
    let says = r#"label "Extra" is declared with no key, so it cannot identify a node"#;
    let error = repo.blame(&under("Extra", 1)).expect_err("blame");
    assert_eq!(error.to_string(), says);
    repo.begin_write()
        .and_then(|tx| tx.commit("schema", &[], None))
        .expect("commit");
    let error = repo.rekey(&under("Extra", 1), &under("Extra", 2), "rekey");
    assert_eq!(error.expect_err("rekey").to_string(), says);
}

/// The key can come and go while no node is stored under the label, whoever
/// bears it. While one is, it cannot go.
#[test]
fn a_key_is_given_and_taken_away_while_no_node_uses_it() {
    let (_dir, repo) = graph();
    save(&repo, |tx| {
        tx.put_node(&node(1), &labelled_record(&["Extra"], &[]))
    })
    .expect("a bearer");
    for key in [&["id"][..], &[], &["id", "at"], &[], &["id"]] {
        save(&repo, |tx| tx.put_schema(&label("Extra", key))).expect("redeclare");
        assert_sound(&repo);
    }
    save(&repo, |tx| tx.put_node(&under("Extra", 1), &record(&[]))).expect("it has a key now");
    let refused = save(&repo, |tx| tx.put_schema(&label("Extra", &[])));
    assert!(matches!(refused, Err(GraphError::LabelKeyChanged { .. })));

    // A label never declared may have nodes that an old tool stored.
    save(&repo, |tx| tx.put_node(&under("Raw", 1), &record(&[]))).expect("undeclared");
    let refused = save(&repo, |tx| tx.put_schema(&label("Raw", &[])));
    let refused = refused.expect_err("a node is stored under it");
    assert!(
        matches!(
            &refused,
            GraphError::KeyDeclarationContradicted { total: 1, .. }
        ),
        "{refused}"
    );
}

#[test]
fn an_import_gives_it_beside_another_label_only() {
    let (_dir, repo) = graph();
    let tx = repo.begin_write().expect("begin");
    tx.commit("schema", &[], None).expect("commit");
    let run = |record: ImportRecord| {
        let mut extractor = VecExtractor::new("test", vec![record]);
        let opts = ImportOptions {
            branch: None,
            message: None,
            provenance: provenance(),
            author: None,
            batch_size: None,
            schema: Vec::new(),
            autodeclare: true,
        };
        import(&repo, &mut extractor, opts)
    };
    let node_of = |label: &str, labels: &[&str]| ImportRecord::Node {
        label: label.into(),
        labels: labels.iter().map(|label| (*label).to_owned()).collect(),
        properties: BTreeMap::from([("id".to_owned(), Value::Int(1))]),
    };
    run(node_of("N", &["Extra"])).expect("import");
    let nodes = repo.workspace_snapshot().expect("snapshot").nodes();
    let want = (node(1), labelled_record(&["Extra"], &[]));
    assert_eq!(nodes.expect("nodes"), [want]);

    let end = |label: &str| EndpointRef {
        label: label.into(),
        key: vec![Value::Int(1)],
    };
    let edge = ImportRecord::Edge {
        rtype: "R".into(),
        src: end("N"),
        dst: end("Extra"),
        discriminator: Value::Null,
        properties: BTreeMap::new(),
    };
    for record in [node_of("Extra", &[]), edge] {
        let error = run(record).expect_err("no key").to_string();
        assert!(
            error.contains(r#"label "Extra" is declared with no key"#),
            "{error}"
        );
    }
}

#[test]
fn an_export_has_no_table_of_it() {
    let schema = [label("N", &["id"]), label("Extra", &[])];
    let nodes = [(node(1), labelled_record(&["Extra"], &[]))];
    let (tables, _) = project(&schema, &nodes, &[]).expect("project");
    let tables: Vec<_> = tables.iter().map(|table| table.label.as_str()).collect();
    assert_eq!(tables, ["N"]);
    assert_eq!(
        node_table(&schema, &nodes, "Extra"),
        Err(ProjectionError::KeylessLabel {
            label: "Extra".into()
        })
    );
}

/// One branch takes the key away while another adds a node that uses it.
#[test]
fn a_merge_that_would_leave_a_node_under_it_is_a_conflict() {
    let (_dir, repo) = temp_repo();
    let commit = |message: &str, stage: &dyn Fn(&mut Transaction<'_>) -> Result<(), GraphError>| {
        let mut tx = repo.begin_write().expect("begin");
        stage(&mut tx).expect("stage");
        tx.commit(message, &[], None).expect("commit");
    };
    commit("base", &|tx| tx.put_schema(&label("Extra", &["id"])));
    diverge(
        &repo,
        || commit("ours", &|tx| tx.put_schema(&label("Extra", &[]))),
        || {
            commit("theirs", &|tx| {
                tx.put_node(&under("Extra", 1), &record(&[]))
            })
        },
    );
    let outcome = repo.merge("other", "merge").expect("merge");
    let MergeOutcome::Conflicts(conflicts) = outcome else {
        panic!("{outcome:?}");
    };
    let [MergeConflict::Graph(violation)] = conflicts.as_slice() else {
        panic!("{conflicts:?}");
    };
    assert_eq!(
        violation.to_string(),
        r#"node "Extra" [1] was written under key ("id") but the merged schema declares no key; delete it, or abort the merge and give the label that key again"#
    );
    assert!(
        repo.begin_write()
            .expect("begin")
            .commit("m", &[], None)
            .is_err()
    );
    let report = acetone_graph::fsck(&repo).expect("fsck");
    let says = r#""Extra" [1] is stored under "Extra", which is declared with no key"#;
    let named = |finding: &acetone_graph::Finding| finding.detail.contains(says);
    assert!(report.findings.iter().any(named), "{:?}", report.findings);
    // Either way on works. The merge is taken again to try the second.
    save(&repo, |tx| tx.delete_node(&under("Extra", 1))).expect("delete");
    repo.begin_write().and_then(|tx| tx.save()).expect("save");
    repo.abort_merge().expect("abort");
    commit("again", &|tx| tx.put_schema(&label("Extra", &["id"])));
    let outcome = repo.merge("other", "merge").expect("merge");
    assert!(
        matches!(outcome, MergeOutcome::Merged { .. }),
        "{outcome:?}"
    );
    assert_sound(&repo);
}

/// The library can store a node under a label its branch has not declared, so
/// there may be no earlier key to go back to.
#[test]
fn a_merge_names_no_earlier_key_where_there_was_none() {
    let (_dir, repo) = temp_repo();
    let commit = |message: &str, stage: &dyn Fn(&mut Transaction<'_>) -> Result<(), GraphError>| {
        let mut tx = repo.begin_write().expect("begin");
        stage(&mut tx).expect("stage");
        tx.commit(message, &[], None).expect("commit");
    };
    commit("base", &|tx| tx.put_schema(&label("N", &["id"])));
    diverge(
        &repo,
        || commit("ours", &|tx| tx.put_schema(&label("Extra", &[]))),
        || {
            commit("theirs", &|tx| {
                tx.put_node(&under("Extra", 1), &record(&[]))
            })
        },
    );
    let outcome = repo.merge("other", "merge").expect("merge");
    let MergeOutcome::Conflicts(conflicts) = outcome else {
        panic!("{outcome:?}");
    };
    let [MergeConflict::Graph(violation)] = conflicts.as_slice() else {
        panic!("{conflicts:?}");
    };
    assert_eq!(
        violation.to_string(),
        r#"node "Extra" [1] was written under no declaration but the merged schema declares no key; delete it, or abort the merge and declare the label with a key"#
    );
    repo.abort_merge().expect("abort");
    commit("keyed", &|tx| tx.put_schema(&label("Extra", &["id"])));
    let outcome = repo.merge("other", "merge").expect("merge");
    assert!(
        matches!(outcome, MergeOutcome::Merged { .. }),
        "{outcome:?}"
    );
    assert_sound(&repo);
}

/// What one branch does: which key `Extra` has at its end, and which nodes it
/// adds, under `Extra` and under `N` bearing it.
type Side = (Option<bool>, Vec<(bool, i64)>);

fn side() -> impl Strategy<Value = Side> {
    let nodes = prop::collection::vec((any::<bool>(), 0i64..4), 0..4);
    (prop::option::of(any::<bool>()), nodes)
}

/// Do what `side` says as far as a save lets it.
fn apply(repo: &Repository, message: &str, (keyed, nodes): &Side) {
    for (own, id) in nodes {
        let bears = labelled_record(&["Extra"], &[]);
        let _ = save(repo, |tx| match own {
            true => tx.put_node(&under("Extra", *id), &record(&[])),
            false => tx.put_node(&node(*id), &bears),
        });
    }
    if let Some(keyed) = keyed {
        let key: &[&str] = if *keyed { &["id"] } else { &[] };
        let _ = save(repo, |tx| tx.put_schema(&label("Extra", key)));
    }
    let tx = repo.begin_write().expect("begin");
    match tx.commit(message, &[], None) {
        Ok(_) | Err(GraphError::NothingToCommit) => {}
        Err(other) => panic!("{other}"),
    }
}

/// Whether the schema and nodes `repo` has at `refspec` break the rule.
fn stored_under_no_key(schema: &[SchemaEntry], nodes: &[NodeKey]) -> bool {
    schema.contains(&label("Extra", &[])) && nodes.iter().any(|key| key.label() == "Extra")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Invariants 3 and 4: whatever the branches declare and write, no save and
    /// no clean merge leaves a node stored under a label with no key, and a
    /// merge comes out the same both ways round.
    #[test]
    fn no_node_is_ever_stored_under_it(
        keyed in any::<bool>(),
        base in prop::collection::vec((any::<bool>(), 0i64..4), 0..2),
        ours in side(),
        theirs in side(),
    ) {
        let (_dir, repo) = graph();
        repo.begin_write()
            .and_then(|mut tx| {
                tx.put_node(&under("N", 9), &record(&[]))?;
                tx.commit("schema", &[], None)
            })
            .expect("commit");
        apply(&repo, "key", &(Some(keyed), Vec::new()));
        apply(&repo, "base", &(None, base));
        diverge(
            &repo,
            || apply(&repo, "ours", &ours),
            || apply(&repo, "theirs", &theirs),
        );
        let sound = |refspec: &str| {
            let snapshot = repo.snapshot(refspec).expect("snapshot");
            let nodes = snapshot.nodes().expect("nodes");
            let nodes: Vec<_> = nodes.into_iter().map(|(key, _)| key).collect();
            !stored_under_no_key(&snapshot.schema_entries().expect("schema"), &nodes)
        };
        prop_assert!(sound("main") && sound("other"));

        let ids = ["main", "other"].map(|name| repo.resolve_commit(name).expect("commit"));
        let base = repo.merge_base(&ids[0], &ids[1]).expect("base").expect("related").to_hex();
        let [base, main, other] = [base.as_str(), "main", "other"].map(|r| manifest_at(&repo, r));
        let merge = |a, b| merge_manifests(repo.store(), &base, a, b).expect("merge");
        let (there, back) = (merge(&main, &other), merge(&other, &main));
        let graph_conflicts = |outcome: &ManifestMerge| match outcome {
            ManifestMerge::Clean(_) => None,
            ManifestMerge::Conflicts { conflicts, .. } => {
                Some(conflicts.iter().filter_map(|conflict| match conflict {
                    MergeConflict::Graph(violation) => Some(violation.clone()),
                    MergeConflict::Cell(_) => None,
                }).collect::<Vec<GraphViolation>>())
            }
        };
        prop_assert_eq!(graph_conflicts(&there), graph_conflicts(&back));
        if let ManifestMerge::Clean(merged) = &there {
            let ManifestMerge::Clean(other_way) = &back else { panic!("{back:?}") };
            prop_assert_eq!(merged, other_way);
            repo.merge("other", "merge").expect("merge");
            prop_assert!(sound("main"));
        }
    }
}
