//! The merge-time mirror of the declare-time key stability check
//! (acetone-dxhx.7, ADR-0096).
//!
//! A label's key cannot change while nodes of it exist, but a save sees only
//! its own workspace. A branch with no such nodes may redeclare the key while
//! another writes nodes under the old one, and the merge pairs the two. Each of
//! those nodes must surface as `GraphViolation::StaleKey`, in both merge
//! directions, and block completion until repaired.

use crate::common::{diverge, init, int_record, manifest_at};
use acetone_graph::GraphError;
use acetone_graph::conflicts::WorkspaceConflict;
use acetone_graph::merge::{
    GraphViolation, ManifestMerge, MergeConflict, MergeOutcome, merge_manifests,
};
use acetone_graph::repo::{Repository, ResolveSide, Transaction};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::manifest::{Manifest, MapRoot};
use acetone_model::schema::{LabelDef, PropertyType, SchemaEntry};
use acetone_prolly::{BatchOp, apply_batch};
use proptest::prelude::*;
use std::collections::BTreeSet;

fn s_key(names: &[&str]) -> SchemaEntry {
    let types = names.iter().map(|n| ((*n).to_owned(), PropertyType::Int));
    let types = types.collect();
    let names = names.iter().map(|n| (*n).to_owned()).collect();
    SchemaEntry::Label {
        name: "S".into(),
        def: LabelDef::new(names, types, [], []).expect("label"),
    }
}

fn node(id: i64) -> NodeKey {
    NodeKey::new("S", vec![Value::Int(id)]).expect("key")
}

type Step<'a> = &'a dyn Fn(&mut Transaction<'_>);

fn commit(repo: &Repository, message: &str, step: Step<'_>) {
    let mut tx = repo.begin_write().expect("begin");
    step(&mut tx);
    tx.commit(message, &[], None).expect(message);
}

/// Commit `base` on `main`, then `ours` there and `theirs` on `other`, each a
/// list of commits. `main` is left checked out.
fn diverge_from(repo: &Repository, base: Step<'_>, ours: &[Step<'_>], theirs: &[Step<'_>]) {
    // Something to commit, so that an empty base can still be branched from.
    commit(repo, "root", &|tx| {
        tx.put_schema(&SchemaEntry::Label {
            name: "Root".into(),
            def: LabelDef::new(
                vec!["id".into()],
                [("id".to_owned(), PropertyType::Int)].into(),
                [],
                [],
            )
            .expect("label"),
        })
        .expect("root");
        base(tx);
    });
    let commit_all = |side: &str, steps: &[Step<'_>]| {
        for (i, step) in steps.iter().enumerate() {
            commit(repo, &format!("{side} {i}"), step);
        }
    };
    diverge(
        repo,
        || commit_all("ours", ours),
        || commit_all("theirs", theirs),
    );
}

fn violations_of(
    repo: &Repository,
    base: &Manifest,
    ours: &Manifest,
    theirs: &Manifest,
) -> Vec<GraphViolation> {
    match merge_manifests(repo.store(), base, ours, theirs).expect("merge") {
        ManifestMerge::Clean(_) => Vec::new(),
        ManifestMerge::Conflicts { conflicts, .. } => conflicts
            .into_iter()
            .map(|c| match c {
                MergeConflict::Graph(v) => v,
                other => panic!("expected only graph violations, got {other:?}"),
            })
            .collect(),
    }
}

/// The merge of `main` and `other`, taken in both directions, which must agree.
fn violations(repo: &Repository) -> Vec<GraphViolation> {
    let main = repo.head_commit().expect("head").expect("born");
    repo.checkout_branch("other").expect("checkout");
    let other = repo.head_commit().expect("head").expect("born");
    repo.checkout_branch("main").expect("checkout back");
    let base = repo
        .merge_base(&main, &other)
        .expect("merge base")
        .expect("related")
        .to_hex();
    let (base, main, other) = (
        manifest_at(repo, &base),
        manifest_at(repo, "main"),
        manifest_at(repo, "other"),
    );
    let there = violations_of(repo, &base, &main, &other);
    let back = violations_of(repo, &base, &other, &main);
    assert_eq!(there, back, "the direction of the merge must not matter");
    there
}

fn stale(id: i64, declared: Option<&[&str]>, minted: Option<&[&str]>) -> GraphViolation {
    let names = |key: Option<&[&str]>| key.map(|k| k.iter().map(|n| (*n).to_owned()).collect());
    GraphViolation::StaleKey {
        node: node(id).encode().expect("enc"),
        declared: names(declared),
        minted: names(minted),
    }
}

fn put(tx: &mut Transaction<'_>, id: i64, props: &[(&str, i64)]) {
    tx.put_node(&node(id), &int_record(props)).expect("put");
}

fn declare(tx: &mut Transaction<'_>, names: &[&str]) {
    tx.put_schema(&s_key(names)).expect("declare");
}

/// Nodes of other labels, whose key nobody changed, are not reported: `R` and
/// `T` sort on either side of `S`.
#[test]
fn nodes_of_other_labels_are_left_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let others = ["R", "T"];
    diverge_from(
        &repo,
        &|tx| {
            declare(tx, &["id"]);
            for name in others {
                let def = LabelDef::new(
                    vec!["id".into()],
                    [("id".to_owned(), PropertyType::Int)].into(),
                    [],
                    [],
                );
                tx.put_schema(&SchemaEntry::Label {
                    name: name.into(),
                    def: def.expect("label"),
                })
                .expect("declare");
            }
        },
        &[&|tx| {
            put(tx, 7, &[]);
            for name in others {
                let key = NodeKey::new(name, vec![Value::Int(7)]).expect("key");
                tx.put_node(&key, &int_record(&[])).expect("put");
            }
        }],
        &[&|tx| declare(tx, &["name"])],
    );
    assert_eq!(
        violations(&repo),
        vec![stale(7, Some(&["name"]), Some(&["id"]))]
    );
}

/// One branch redeclares an empty label's key while the other adds nodes under
/// the old one. The redeclaring branch's own nodes are not reported. The second
/// key has another number of names, the third shares one with the first.
#[test]
fn nodes_written_under_the_old_key_are_reported() {
    for new_key in [&["name"][..], &["a", "b"], &["id", "name"]] {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = init(dir.path());
        let own = NodeKey::new("S", new_key.iter().map(|_| Value::Int(3)).collect()).expect("key");
        diverge_from(
            &repo,
            &|tx| declare(tx, &["id"]),
            &[&|tx| {
                put(tx, 7, &[("name", 1)]);
                put(tx, 8, &[]);
            }],
            &[&|tx| {
                declare(tx, new_key);
                tx.put_node(&own, &int_record(&[])).expect("own");
            }],
        );
        let found = violations(&repo);
        assert_eq!(
            found,
            vec![
                stale(7, Some(new_key), Some(&["id"])),
                stale(8, Some(new_key), Some(&["id"])),
            ]
        );
        let line = found[0].to_string();
        assert!(
            line.contains("node \"S\" [7] was written under key (\"id\")")
                && line.contains("create it again once the merge is committed"),
            "{line}"
        );
    }
}

/// The merge is entered, listed and refused at commit, and both ways to repair
/// it that the manual gives complete it.
#[test]
fn a_stale_key_blocks_completion_until_repaired() {
    for same_key_value in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = init(dir.path());
        diverge_from(
            &repo,
            &|tx| declare(tx, &["id"]),
            &[&|tx| put(tx, 7, &[])],
            &[&|tx| declare(tx, &["name"])],
        );
        let expected = stale(7, Some(&["name"]), Some(&["id"]));
        match repo.merge("other", "merge other").expect("merge") {
            MergeOutcome::Conflicts(cs) => {
                assert_eq!(cs, vec![MergeConflict::Graph(expected.clone())]);
            }
            other => panic!("expected conflicts, got {other:?}"),
        }
        assert_eq!(
            repo.conflicts().expect("conflicts"),
            vec![WorkspaceConflict::Graph(expected.clone())]
        );
        let commit = || repo.begin_write().expect("begin").commit("m", &[], None);
        let err = commit().expect_err("completion must refuse");
        assert!(
            matches!(&err, GraphError::MergeViolations(vs) if vs == &vec![expected.clone()]),
            "{err:?}"
        );

        let mut tx = repo.begin_write().expect("begin");
        tx.delete_node(&node(7)).expect("delete");
        if same_key_value {
            // The same key value under the new name: only after the merge, as
            // nothing tells the new node from the old one until then.
            tx.commit("merge", &[], None).expect("completes");
            let mut tx = repo.begin_write().expect("begin");
            put(&mut tx, 7, &[("id", 7)]);
            tx.commit("again", &[], None).expect("commit");
        } else {
            put(&mut tx, 1, &[("id", 7)]);
            tx.commit("merge", &[], None).expect("completes");
        }
        assert_eq!(repo.merge_head().expect("merge head"), None);
    }
}

/// `id` renamed to `code` on one branch the only way it can be: delete the
/// nodes, redeclare, write them back. Both sides then hold node 7, and the
/// merge must not ask for that work again. It must still report a node the
/// other branch added, and one it gave a value that contradicts the new key.
#[test]
fn nodes_the_redeclaring_branch_moved_itself_are_not_stale() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    diverge_from(
        &repo,
        &|tx| {
            declare(tx, &["id"]);
            for id in [6, 7, 8] {
                put(tx, id, &[]);
            }
        },
        &[&|tx| {
            put(tx, 7, &[("size", 1)]);
            put(tx, 8, &[("code", 5)]);
            put(tx, 9, &[]);
        }],
        &[
            &|tx| {
                for id in [6, 7, 8] {
                    tx.delete_node(&node(id)).expect("delete");
                }
            },
            &|tx| declare(tx, &["code"]),
            &|tx| {
                for id in [6, 7, 8] {
                    put(tx, id, &[]);
                }
            },
        ],
    );
    assert_eq!(
        violations(&repo),
        vec![
            stale(8, Some(&["code"]), Some(&["id"])),
            stale(9, Some(&["code"]), Some(&["id"])),
        ]
    );
}

/// A node that one branch deleted, so as to redeclare its label, and the other
/// changed is a cell conflict first. Keeping the changed one keeps a node
/// written under the old key.
#[test]
fn a_node_kept_by_resolving_a_conflict_is_reported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    diverge_from(
        &repo,
        &|tx| {
            declare(tx, &["id"]);
            put(tx, 7, &[]);
        },
        &[&|tx| put(tx, 7, &[("size", 1)])],
        &[
            &|tx| {
                tx.delete_node(&node(7)).expect("delete");
            },
            &|tx| declare(tx, &["name"]),
        ],
    );
    repo.merge("other", "merge").expect("merge");
    repo.resolve_all(ResolveSide::Ours).expect("resolve");
    assert_eq!(
        repo.conflicts().expect("conflicts"),
        vec![WorkspaceConflict::Graph(stale(
            7,
            Some(&["name"]),
            Some(&["id"])
        ))]
    );
}

/// Both branches moved the same node to a key of their own, so the declaration
/// conflicts. Settling on one of the two keys leaves nothing to report, as that
/// branch moved the node to it. No branch moved it to a third key.
#[test]
fn a_key_changed_on_both_branches_is_judged_by_the_one_chosen() {
    for (chosen, clean) in [("a", true), ("b", true), ("c", false)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = init(dir.path());
        let delete: Step<'_> = &|tx| {
            tx.delete_node(&node(7)).expect("delete");
        };
        let write: Step<'_> = &|tx| put(tx, 7, &[]);
        diverge_from(
            &repo,
            &|tx| {
                declare(tx, &["id"]);
                put(tx, 7, &[]);
            },
            &[delete, &|tx| declare(tx, &["a"]), write],
            &[delete, &|tx| declare(tx, &["b"]), write],
        );
        repo.merge("other", "merge").expect("merge");
        let mut tx = repo.begin_write().expect("begin");
        declare(&mut tx, &[chosen]);
        tx.save().expect("settle the declaration");
        let found = repo.conflicts().expect("conflicts");
        if clean {
            assert_eq!(found, vec![], "{chosen}");
        } else {
            let first = stale(7, Some(&[chosen]), Some(&["a"]));
            assert_eq!(found, vec![WorkspaceConflict::Graph(first)], "{chosen}");
        }
    }
}

/// Two branches that each add a node under their own key, with the same key
/// value, mean two nodes. The merge has one, so it is reported.
#[test]
fn a_node_added_on_both_branches_under_different_keys_is_reported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    diverge_from(
        &repo,
        &|tx| declare(tx, &["id"]),
        &[&|tx| put(tx, 7, &[])],
        &[&|tx| {
            declare(tx, &["name"]);
            put(tx, 7, &[]);
        }],
    );
    assert_eq!(
        violations(&repo),
        vec![stale(7, Some(&["name"]), Some(&["id"]))]
    );
}

/// A branch that never declared the label (possible through the library) wrote
/// nodes whose key values have no names. The merge is then a first declaration
/// over them, judged as ADR-0094 judges one: only a contradiction is reported.
#[test]
fn a_first_declaration_reports_only_nodes_that_contradict_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let pair = NodeKey::new("S", vec![Value::Int(1), Value::Int(2)]).expect("key");
    diverge_from(
        &repo,
        &|_| {},
        &[&|tx| {
            put(tx, 5, &[("other", 1)]);
            put(tx, 6, &[("id", 6)]);
            put(tx, 7, &[("id", 1)]);
            tx.put_node(&pair, &int_record(&[])).expect("pair");
        }],
        &[&|tx| declare(tx, &["id"])],
    );
    let found: BTreeSet<Vec<u8>> = violations(&repo)
        .into_iter()
        .map(|v| match v {
            GraphViolation::StaleKey {
                node,
                declared,
                minted,
            } => {
                assert_eq!(declared, Some(vec!["id".to_owned()]));
                assert_eq!(minted, None);
                node
            }
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    let expected: BTreeSet<Vec<u8>> = [node(7), pair]
        .iter()
        .map(|key| key.encode().expect("enc"))
        .collect();
    assert_eq!(found, expected);
}

/// One side drops the label and the other adds a node to it. No operation
/// removes a declaration, so the side is made by hand. Nodes that both sides
/// hold are the dropping side's own doing.
#[test]
fn a_node_added_under_a_dropped_label_is_reported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    diverge_from(
        &repo,
        &|tx| {
            declare(tx, &["id"]);
            put(tx, 1, &[]);
        },
        &[&|tx| {
            put(tx, 1, &[("size", 1)]);
            put(tx, 7, &[]);
        }],
        &[],
    );
    let (base, ours) = (manifest_at(&repo, "other"), manifest_at(&repo, "main"));
    let schema = base.schema.to_root(base.chunk_params).expect("root");
    let key = s_key(&["id"]).map_key();
    let schema =
        apply_batch(repo.store(), &schema, vec![BatchOp::Delete(key)]).expect("drop the label");
    let mut theirs = base.clone();
    theirs.schema = MapRoot::from_root(&schema);

    let expected = vec![stale(7, None, Some(&["id"]))];
    assert_eq!(violations_of(&repo, &base, &ours, &theirs), expected);
    assert_eq!(violations_of(&repo, &base, &theirs, &ours), expected);
    let line = expected[0].to_string();
    assert!(
        line.contains("declares no key; declare the label"),
        "{line}"
    );
}

/// Every other change to a label leaves its key alone, and is no conflict.
#[test]
fn an_unchanged_key_merges_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    diverge_from(
        &repo,
        &|tx| declare(tx, &["id"]),
        &[&|tx| put(tx, 7, &[])],
        &[&|tx| {
            tx.put_schema(&SchemaEntry::Label {
                name: "S".into(),
                def: LabelDef::new(
                    vec!["id".into()],
                    [("id".to_owned(), PropertyType::Int)].into(),
                    [],
                    ["u".into()],
                )
                .expect("label"),
            })
            .expect("constrain");
            put(tx, 8, &[]);
        }],
    );
    assert_eq!(violations(&repo), vec![]);
}

proptest! {
    #![proptest_config(acetone_testkit::cases(12))]

    /// Invariant #4: whatever each side adds, the merge reports exactly the
    /// nodes written under the old key, in key order, each once, the same way
    /// every time and in both directions.
    #[test]
    fn exactly_the_nodes_under_the_old_key_are_reported(
        old in prop::collection::btree_set(0i64..12, 1..6),
        new in prop::collection::btree_set(0i64..12, 0..6),
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = init(dir.path());
        diverge_from(
            &repo,
            &|tx| declare(tx, &["id"]),
            &[&|tx| old.iter().for_each(|id| put(tx, *id, &[]))],
            &[&|tx| {
                declare(tx, &["name"]);
                new.iter().for_each(|id| put(tx, *id, &[]));
            }],
        );
        let expected: Vec<GraphViolation> = old
            .iter()
            .map(|id| stale(*id, Some(&["name"]), Some(&["id"])))
            .collect();
        prop_assert_eq!(violations(&repo), expected.clone());
        prop_assert_eq!(violations(&repo), expected);
    }
}
