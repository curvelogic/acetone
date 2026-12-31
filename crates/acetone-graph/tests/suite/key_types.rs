//! Every key property has a type (ADR-0136, acetone-5ji3.3): a label that is
//! declared or changed must give one, a label that an earlier version stored
//! works as it did, and `fsck` says how to repair it.

use std::collections::BTreeSet;

use crate::common::stored_schema::store_schema_as_0_7_0;
use crate::common::{assert_sound, git, init, record, temp_repo, text};
use acetone_graph::GraphError;
use acetone_graph::fsck::{self, FindingKind, Origin, Severity};
use acetone_graph::merge::MergeOutcome;
use acetone_graph::repo::{Repository, ResolveSide, Transaction};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::schema::{LabelDef, PropertyType, SchemaEntry};
use proptest::prelude::*;

/// The label `L`.
fn label(key: &[&str], types: &[(&str, PropertyType)], unique: &[&str]) -> SchemaEntry {
    label_named("L", key, types, unique)
}

fn label_named(
    name: &str,
    key: &[&str],
    types: &[(&str, PropertyType)],
    unique: &[&str],
) -> SchemaEntry {
    let owned = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    let types = types.iter().map(|(n, ty)| ((*n).to_owned(), *ty)).collect();
    SchemaEntry::Label {
        name: name.to_owned(),
        def: LabelDef::new(owned(key), types, [], owned(unique)).expect("label"),
    }
}

fn node(key: &[Value]) -> NodeKey {
    NodeKey::new("L", key.to_vec()).expect("key")
}

fn int(value: i64) -> Value {
    Value::Int(value)
}

fn float(value: f64) -> Value {
    Value::Float(value)
}

fn save(
    repo: &Repository,
    stage: impl FnOnce(&mut Transaction<'_>) -> Result<(), GraphError>,
) -> Result<(), GraphError> {
    let mut tx = repo.begin_write()?;
    stage(&mut tx)?;
    tx.save().map(drop)
}

fn declare(repo: &Repository, entry: &SchemaEntry) -> Result<(), GraphError> {
    save(repo, |tx| tx.put_schema(entry))
}

/// `L` keyed by `k`, with no type for it, and a node with each of `keys`.
fn old_graph(keys: &[Value]) -> (tempfile::TempDir, Repository) {
    let (dir, repo) = temp_repo();
    store_schema_as_0_7_0(&repo, &[label(&["k"], &[], &[])]);
    save(&repo, |tx| {
        keys.iter()
            .try_for_each(|key| tx.put_node(&node(std::slice::from_ref(key)), &record(&[])))
    })
    .expect("nodes");
    (dir, repo)
}

fn commit(repo: &Repository, message: &str) {
    let tx = repo.begin_write().expect("begin");
    tx.commit(message, &[], None).expect("commit");
}

fn schema(repo: &Repository) -> Vec<SchemaEntry> {
    let workspace = repo.workspace_snapshot().expect("snapshot");
    workspace.schema_entries().expect("schema")
}

fn untyped_keys(repo: &Repository) -> Vec<fsck::Finding> {
    let report = fsck::check(repo).expect("fsck");
    assert!(!report.has_errors(), "{:?}", report.findings);
    let found = report.findings.into_iter();
    let found: Vec<_> = found
        .filter(|f| f.kind == FindingKind::UntypedKey)
        .collect();
    assert!(found.iter().all(|f| f.severity == Severity::Advisory));
    found
}

#[test]
fn a_new_label_must_type_every_property_of_its_key() {
    use PropertyType::{Int, String};
    let (_dir, repo) = temp_repo();
    let all = "; types are bool, int, float, string, bytes, date, time, datetime, duration, list)";
    for (types, says) in [
        (
            &[][..],
            format!(
                "label \"L\" needs a type for every property of its key: declare what \"a\" holds; \
                 declare what \"b\" holds (`--type 'a:<type>'`, or \"types\" in a schema \
                 document{all}"
            ),
        ),
        (
            &[("a", Int), ("x", Int)],
            format!(
                "label \"L\" needs a type for every property of its key: declare what \"b\" holds \
                 (`--type 'b:<type>'`, or \"types\" in a schema document{all}"
            ),
        ),
    ] {
        let refused = declare(&repo, &label(&["a", "b"], types, &[])).expect_err("refused");
        assert_eq!(refused.to_string(), says);
        assert_eq!(schema(&repo), []);
    }
    // Nor by a save that leaves the constraints unjudged, or by a commit.
    let untyped = label(&["a"], &[], &[]);
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&untyped).expect("staged");
    let refused = tx.save_unchecked().map(drop).expect_err("unchecked");
    assert!(
        matches!(refused, GraphError::UntypedKey { .. }),
        "{refused}"
    );
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&untyped).expect("staged");
    let refused = tx.commit("no", &[], None).map(drop).expect_err("commit");
    assert!(
        matches!(refused, GraphError::UntypedKey { .. }),
        "{refused}"
    );
    declare(
        &repo,
        &label(&["a", "b"], &[("a", Int), ("b", String)], &[]),
    )
    .expect("typed");
    // A label with no key has none to type.
    let keyless = LabelDef::keyless(Default::default(), [], []).expect("keyless");
    let (name, def) = ("Tag".to_owned(), keyless);
    declare(&repo, &SchemaEntry::Label { name, def }).expect("keyless");
}

#[test]
fn a_stored_label_works_until_its_declaration_changes() {
    let (_dir, repo) = old_graph(&[int(1), int(2)]);
    let old = label(&["k"], &[], &[]);
    // Written to, declared again as it is, and beside a new label.
    save(&repo, |tx| {
        tx.put_schema(&old)?;
        tx.put_schema(&label_named("M", &["k"], &[("k", PropertyType::Int)], &[]))?;
        tx.put_node(&node(&[int(3)]), &record(&[]))
    })
    .expect("as before");
    commit(&repo, "old");

    let changed = label(&["k"], &[("x", PropertyType::Int)], &["u"]);
    let refused = declare(&repo, &changed).expect_err("changed");
    assert_eq!(
        refused.to_string(),
        "label \"L\" needs a type for every property of its key: declare \"k\" int, which takes \
         every value stored (`--type k:int`, or \"types\" in a schema document)"
    );
    assert!(schema(&repo).contains(&old));
    let types = [("k", PropertyType::Int), ("x", PropertyType::Int)];
    declare(&repo, &label(&["k"], &types, &["u"])).expect("typed");
    // Nor can the type be taken away again.
    let refused = declare(&repo, &old).expect_err("untyped again");
    assert!(
        matches!(refused, GraphError::UntypedKey { .. }),
        "{refused}"
    );
    // Typing it moves no node.
    let nodes = |repo: &Repository| repo.workspace_manifest().expect("manifest").nodes;
    let head = repo.snapshot("main").expect("head");
    assert_eq!(nodes(&repo), head.manifest().nodes);
    assert_sound(&repo);
}

#[test]
fn the_error_names_a_type_that_takes_what_is_stored() {
    use PropertyType::{Date, Float, Int, String};
    let date = Value::Date(acetone_model::Date { days: 3 });
    // No float equals it.
    let inexact = int((1 << 53) + 1);
    for (keys, held, suggested) in [
        (vec![], vec![], None),
        (vec![int(1), int(2)], vec![Int], Some(Int)),
        (vec![inexact.clone()], vec![Int], Some(Int)),
        (vec![float(1.0)], vec![Float], Some(Float)),
        (vec![int(1), float(2.5)], vec![Float, Int], Some(Float)),
        (vec![inexact, float(2.5)], vec![Float, Int], None),
        (vec![text("a")], vec![String], Some(String)),
        (vec![text("1"), int(1)], vec![Int, String], None),
        (vec![date.clone()], vec![Date], Some(Date)),
        (vec![date, float(1.0), int(3)], vec![Date, Float, Int], None),
    ] {
        let (_dir, repo) = old_graph(&keys);
        let refused = declare(&repo, &label(&["k"], &[], &["u"])).expect_err("untyped");
        let message = refused.to_string();
        let GraphError::UntypedKey {
            label: named,
            columns,
        } = refused
        else {
            panic!("{message}");
        };
        assert_eq!((named.as_str(), columns.len()), ("L", 1));
        assert_eq!(columns[0].property, "k");
        assert_eq!((&columns[0].held, columns[0].suggested), (&held, suggested));
        match suggested {
            // What it suggests is then taken.
            Some(ty) => {
                assert!(
                    message.contains(&format!("--type k:{}`", ty.as_str())),
                    "{message}"
                );
                declare(&repo, &label(&["k"], &[("k", ty)], &["u"])).expect("as suggested");
            }
            None if held.is_empty() => assert!(message.contains("declare what \"k\" holds")),
            None => {
                let names: Vec<_> = held.iter().map(|ty| ty.as_str()).collect();
                let says = format!(
                    "no one type takes the stored values of \"k\", which are {}: rekey nodes until \
                     one does",
                    names.join(" and ")
                );
                assert!(message.ends_with(&says), "{message}");
            }
        }
    }
}

/// The type suggested is of the property's own place in the key, and takes the
/// nodes that the same transaction writes and not those that it deletes.
#[test]
fn a_suggestion_reads_the_key_as_the_save_leaves_it() {
    let (_dir, repo) = temp_repo();
    let old = label(&["a", "b", "c d"], &[("b", PropertyType::Int)], &[]);
    store_schema_as_0_7_0(&repo, &[old]);
    save(&repo, |tx| {
        tx.put_node(&node(&[int(1), int(2), int(3)]), &record(&[]))
    })
    .expect("node");
    let changed = label(&["a", "b", "c d"], &[("b", PropertyType::Int)], &["u"]);
    let refused = save(&repo, |tx| {
        tx.put_schema(&changed)?;
        tx.delete_node(&node(&[int(1), int(2), int(3)]))?;
        tx.put_node(&node(&[text("x"), int(2), float(0.5)]), &record(&[]))
    })
    .expect_err("untyped");
    assert_eq!(
        refused.to_string(),
        "label \"L\" needs a type for every property of its key: declare \"a\" string, which \
         takes every value stored; declare \"c d\" float, which takes every value stored \
         (`--type a:string`, or \"types\" in a schema document)"
    );
}

/// `1` and `1.0` are two nodes where the key has no type, and would have one
/// key as floats.
#[test]
fn a_key_is_not_made_float_over_two_nodes_that_it_would_make_one() {
    let as_float = label(&["k"], &[("k", PropertyType::Float)], &[]);
    let (_dir, repo) = old_graph(&[int(1), float(1.0), int(2), float(3.0)]);
    let refused = declare(&repo, &as_float).expect_err("two are one");
    assert_eq!(
        refused.to_string(),
        "cannot declare the key of label \"L\" float: these are different nodes now, and would \
         have one key: \"L\" [1] and \"L\" [1.0]. Delete or rekey all but one of each first"
    );
    // In one transaction with the repair, and then nothing is left to say.
    save(&repo, |tx| {
        tx.put_schema(&as_float)?;
        tx.delete_node(&node(&[int(1)]))
    })
    .expect("one of the two is gone");
    // Not judged again at each later change.
    declare(&repo, &label(&["k"], &[("k", PropertyType::Float)], &["u"])).expect("changed");

    // Many are counted.
    let keys: Vec<_> = (0..25).flat_map(|i| [int(i), float(i as f64)]).collect();
    let (_dir, repo) = old_graph(&keys);
    let refused = declare(&repo, &as_float).expect_err("two are one");
    assert!(
        refused.to_string().contains("; and 5 more. Delete"),
        "{refused}"
    );
    let GraphError::KeysBecomeEqual { nodes, total, .. } = refused else {
        panic!("{refused}");
    };
    assert_eq!((nodes.len(), total), (20, 25));
    assert!(nodes.iter().all(|same| same.len() == 2), "{nodes:?}");

    // In a key of several properties, all of them must be equal.
    let types = [("a", PropertyType::Float), ("b", PropertyType::Float)];
    for (b, one) in [(float(2.0), true), (float(2.5), false)] {
        let (_dir, repo) = temp_repo();
        store_schema_as_0_7_0(&repo, &[label(&["a", "b"], &types[..1], &[])]);
        save(&repo, |tx| {
            tx.put_node(&node(&[float(1.0), int(2)]), &record(&[]))?;
            tx.put_node(&node(&[float(1.0), b.clone()]), &record(&[]))
        })
        .expect("nodes");
        let declared = declare(&repo, &label(&["a", "b"], &types, &[]));
        assert_eq!(declared.is_err(), one, "{b:?}: {declared:?}");
    }

    // Two nodes that each have an integer are still named once.
    let (_dir, repo) = temp_repo();
    store_schema_as_0_7_0(&repo, &[label(&["a", "b"], &[], &[])]);
    save(&repo, |tx| {
        tx.put_node(&node(&[int(1), float(2.0)]), &record(&[]))?;
        tx.put_node(&node(&[float(1.0), int(2)]), &record(&[]))
    })
    .expect("nodes");
    let refused = declare(&repo, &label(&["a", "b"], &types, &[])).expect_err("two are one");
    let GraphError::KeysBecomeEqual { nodes, total, .. } = refused else {
        panic!("{refused}");
    };
    assert_eq!((nodes.len(), total), (1, 1), "{nodes:?}");
}

/// What merging and resolving write is what a branch already has.
#[test]
fn a_merge_keeps_a_stored_label_that_has_no_type_for_its_key() {
    let (_dir, repo) = old_graph(&[int(1)]);
    commit(&repo, "base");
    repo.create_branch("other", None).expect("branch");
    let theirs = label(&["k"], &[], &["w"]);
    store_schema_as_0_7_0(&repo, &[label(&["k"], &[], &["u"])]);
    commit(&repo, "ours");
    repo.checkout_branch("other").expect("checkout");
    store_schema_as_0_7_0(&repo, std::slice::from_ref(&theirs));
    save(&repo, |tx| tx.put_node(&node(&[text("t")]), &record(&[]))).expect("node");
    commit(&repo, "theirs");
    repo.checkout_branch("main").expect("checkout");
    let merged = repo.merge("other", "merge").expect("merge");
    assert!(matches!(merged, MergeOutcome::Conflicts(_)), "{merged:?}");
    assert_eq!(repo.resolve_all(ResolveSide::Theirs).expect("resolve"), 1);
    commit(&repo, "merged");
    assert_eq!(schema(&repo), [theirs]);
}

/// A merge can put `1` and `1.0` under a key that one branch made `float`. Each
/// branch was right by itself, so taking a side is not refused; `fsck` names the
/// integer.
#[test]
fn a_merge_may_bring_two_equal_keys_together() {
    let (_dir, repo) = old_graph(&[int(1)]);
    commit(&repo, "base");
    repo.create_branch("other", None).expect("branch");
    store_schema_as_0_7_0(&repo, &[label(&["k"], &[], &["u"])]);
    save(&repo, |tx| tx.put_node(&node(&[float(1.0)]), &record(&[]))).expect("node");
    commit(&repo, "ours");
    repo.checkout_branch("other").expect("checkout");
    declare(&repo, &label(&["k"], &[("k", PropertyType::Float)], &[])).expect("typed");
    commit(&repo, "theirs");
    repo.checkout_branch("main").expect("checkout");
    let merged = repo.merge("other", "merge").expect("merge");
    assert!(matches!(merged, MergeOutcome::Conflicts(_)), "{merged:?}");
    assert_eq!(repo.resolve_all(ResolveSide::Theirs).expect("resolve"), 1);
    commit(&repo, "merged");
    let report = fsck::check(&repo).expect("fsck");
    let named = |f: &fsck::Finding| {
        f.detail
            .contains("\"L\" [1] property \"k\" is declared float")
    };
    assert!(report.findings.iter().any(named), "{:?}", report.findings);
    // The key was float already, so another change to the label is not refused.
    let changed = label(&["k"], &[("k", PropertyType::Float)], &["w"]);
    declare(&repo, &changed).expect("changed");
}

/// An integer that no float equals is no float's twin, however near.
#[test]
fn a_float_near_an_integer_is_another_node() {
    let near = 1i64 << 53;
    let (_dir, repo) = old_graph(&[int(near + 1), float(near as f64)]);
    let declared = declare(&repo, &label(&["k"], &[("k", PropertyType::Float)], &[]));
    assert!(declared.is_ok(), "{declared:?}");
}

/// An earlier version could store a key with fewer values than the label
/// declares; `fsck` names it, and it does not stop the types from being given.
#[test]
fn a_key_that_is_too_short_is_judged_by_what_it_has() {
    let types = [("a", PropertyType::Float), ("b", PropertyType::Float)];
    for (keys, equal) in [
        (vec![int(1)], false),
        (vec![int(1), float(2.0)], false),
        (vec![int(1), float(1.0)], true),
    ] {
        let (_dir, repo) = old_graph(&keys);
        store_schema_as_0_7_0(&repo, &[label(&["a", "b"], &[], &[])]);
        let untyped = declare(&repo, &label(&["a", "b"], &[], &["u"]));
        assert!(
            matches!(untyped, Err(GraphError::UntypedKey { .. })),
            "{untyped:?}"
        );
        let declared = declare(&repo, &label(&["a", "b"], &types, &[]));
        let refused = matches!(declared, Err(GraphError::KeysBecomeEqual { .. }));
        assert_eq!(refused, equal, "{keys:?}: {declared:?}");
        assert_eq!(declared.is_ok(), !equal, "{keys:?}: {declared:?}");
    }
}

/// Nodes that a merge left equal in a float property do not stop another from
/// becoming float; nodes that the change makes equal do.
#[test]
fn only_what_the_change_makes_equal_is_refused() {
    let types = [("a", PropertyType::Float), ("b", PropertyType::Float)];
    for (b, one) in [(int(2), false), (float(2.0), true)] {
        let (_dir, repo) = temp_repo();
        store_schema_as_0_7_0(&repo, &[label(&["a", "b"], &[], &[])]);
        save(&repo, |tx| {
            tx.put_node(&node(&[int(1), int(2)]), &record(&[]))?;
            tx.put_node(&node(&[float(1.0), b.clone()]), &record(&[]))
        })
        .expect("nodes");
        store_schema_as_0_7_0(&repo, &[label(&["a", "b"], &types[..1], &[])]);
        let declared = declare(&repo, &label(&["a", "b"], &types, &[]));
        assert_eq!(declared.is_err(), one, "{b:?}: {declared:?}");
    }
}

#[test]
fn fsck_names_an_untyped_key_where_it_can_be_repaired() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = init(dir.path());
    let old = label(
        &["a", "b"],
        &[("a", PropertyType::Int), ("x", PropertyType::String)],
        &["u"],
    );
    store_schema_as_0_7_0(&repo, &[old]);
    save(&repo, |tx| {
        tx.put_node(&node(&[int(1), text("b")]), &record(&[]))
    })
    .expect("node");
    commit(&repo, "old");
    git(&dir.path().join("graph.git"), &["tag", "then"]);
    repo.create_branch("other", None).expect("branch");

    // The branches have what the workspace has, so it is said once.
    let command = "acetone declare-label L --key a --key b --type b:string --type a:int \
                   --type x:string --unique u";
    let found = untyped_keys(&repo);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(matches!(found[0].origin, Origin::Workspace { .. }));
    assert_eq!(
        found[0].detail,
        format!("label \"L\" gives no type to \"b\" in its key; declare it with `{command}`")
    );

    // Repaired here, it is left on the other branch, and in history and at a
    // tag, which cannot be repaired and are not named.
    let types = [
        ("a", PropertyType::Int),
        ("b", PropertyType::String),
        ("x", PropertyType::String),
    ];
    declare(&repo, &label(&["a", "b"], &types, &["u"])).expect("typed");
    commit(&repo, "typed");
    let found = untyped_keys(&repo);
    assert_eq!(found.len(), 1, "{found:?}");
    let Origin::Commit { reference, .. } = &found[0].origin else {
        panic!("{found:?}");
    };
    assert_eq!(reference, "refs/heads/other");
    assert_eq!(
        found[0].detail,
        format!(
            "label \"L\" gives no type to \"b\" in its key; check that branch out, then declare it \
             with `{command}`"
        )
    );
    repo.checkout_branch("other").expect("checkout");
    declare(&repo, &label(&["a", "b"], &types, &["u"])).expect("typed");
    commit(&repo, "typed there");
    assert_eq!(untyped_keys(&repo), []);

    // A detached HEAD is no branch to repair.
    let graph = dir.path().join("graph.git");
    git(&graph, &["update-ref", "--no-deref", "HEAD", "then"]);
    assert_eq!(untyped_keys(&repo), []);
}

#[test]
fn fsck_says_what_else_an_untyped_key_needs() {
    let (_dir, repo) = old_graph(&[int(1), text("a")]);
    let details = |repo: &Repository| -> Vec<String> {
        untyped_keys(repo).into_iter().map(|f| f.detail).collect()
    };
    assert_eq!(
        details(&repo),
        [
            "label \"L\" gives no type to \"k\" in its key; no one type takes the stored values of \
          \"k\", which are int and string: rekey nodes until one does, then declare it with \
          `acetone declare-label L --key k --type 'k:<type>'`"
        ]
    );
    save(&repo, |tx| tx.delete_node(&node(&[int(1)]))).expect("delete");
    assert!(
        details(&repo)[0].contains("; declare it with `"),
        "{:?}",
        details(&repo)
    );
    assert!(
        details(&repo)[0].contains("--type k:string`"),
        "{:?}",
        details(&repo)
    );
}

proptest! {
    #![proptest_config(acetone_testkit::cases(64))]

    /// A long key is refused exactly when two nodes would have one key, however
    /// the integers and floats are spread over it.
    #[test]
    fn a_long_key_is_judged_whole(
        keys in prop::collection::vec(prop::collection::vec(0usize..3, 6), 1..4),
        flips in prop::collection::vec(0usize..3, 6),
    ) {
        let (_dir, repo) = temp_repo();
        let names = ["a", "b", "c", "d", "e", "f"];
        store_schema_as_0_7_0(&repo, &[label(&names, &[], &[])]);
        // 1, 1.0 and 2, and one node more with other numbers of the same worth.
        let value = |pick: &usize| [int(1), float(1.0), int(2)][*pick].clone();
        let worth = |key: &Vec<usize>| key.iter().map(|pick| *pick / 2).collect::<Vec<_>>();
        let mut stored: BTreeSet<Vec<usize>> = keys.iter().cloned().collect();
        let first = keys[0].iter().zip(&flips);
        stored.insert(first.map(|(pick, flip)| if *pick < 2 && *flip < 2 { *flip } else { *pick }).collect());
        save(&repo, |tx| {
            stored.iter().try_for_each(|key| {
                let key: Vec<Value> = key.iter().map(value).collect();
                tx.put_node(&node(&key), &record(&[]))
            })
        })
        .expect("nodes");
        let worths: BTreeSet<_> = stored.iter().map(worth).collect();
        let types = names.map(|name| (name, PropertyType::Float));
        match declare(&repo, &label(&names, &types, &[])) {
            Ok(()) => prop_assert_eq!(worths.len(), stored.len()),
            Err(GraphError::KeysBecomeEqual { nodes, .. }) => {
                prop_assert!(worths.len() < stored.len());
                let extra: usize = nodes.iter().map(|same| same.len() - 1).sum();
                prop_assert_eq!(extra, stored.len() - worths.len());
            }
            Err(other) => panic!("{other}"),
        }
    }
}

fn number() -> impl Strategy<Value = Value> {
    prop_oneof![
        3 => (-2i64..3).prop_map(Value::Int),
        3 => (-4i64..6).prop_map(|half| Value::Float(half as f64 / 2.0)),
        1 => (0i64..3).prop_map(|i| Value::Int((1 << 53) + i)),
        1 => (0i64..3).prop_map(|i| Value::Float((1i64 << 53) as f64 + i as f64)),
        1 => Just(Value::Float(-0.0)),
    ]
}

proptest! {
    #![proptest_config(acetone_testkit::cases(64))]

    /// Once a key has a type, no two of its nodes have equal keys, whatever an
    /// earlier version stored. The refusals say which type does and which nodes
    /// stand in the way: doing as they say always ends in one.
    #[test]
    fn the_advice_ends_in_a_typed_key_with_one_node_for_a_value(
        keys in prop::collection::vec(number(), 0..8),
    ) {
        let (_dir, repo) = old_graph(&keys);
        let mut ty = None;
        for _ in 0..20 {
            let types: Vec<_> = ty.map(|ty| ("k", ty)).into_iter().collect();
            match declare(&repo, &label(&["k"], &types, &["u"])) {
                Ok(()) => break,
                Err(GraphError::UntypedKey { columns, .. }) => {
                    ty = columns[0].suggested;
                    if ty.is_none() {
                        // Only an integer no float equals leaves numbers without one.
                        let workspace = repo.workspace_snapshot().expect("snapshot");
                        let nodes = workspace.nodes().expect("nodes");
                        let ints: Vec<_> = nodes
                            .iter()
                            .filter(|(key, _)| matches!(key.key()[0], Value::Int(_)))
                            .collect();
                        prop_assert_eq!(ints.is_empty(), nodes.is_empty());
                        save(&repo, |tx| ints.iter().try_for_each(|(key, _)| tx.delete_node(key)))
                            .expect("delete");
                        ty = Some(PropertyType::Float);
                    }
                }
                Err(GraphError::KeysBecomeEqual { nodes, .. }) => save(&repo, |tx| {
                    nodes.iter().flat_map(|same| &same[1..]).try_for_each(|key| tx.delete_node(key))
                })
                .expect("delete"),
                Err(other) => panic!("{other}"),
            }
        }
        let stored = schema(&repo);
        let typed = matches!(&stored[..], [SchemaEntry::Label { def, .. }] if def.types().contains_key("k"));
        prop_assert!(typed, "{:?}", stored);
        let nodes = repo.workspace_snapshot().expect("snapshot").nodes().expect("nodes");
        for (at, (one, _)) in nodes.iter().enumerate() {
            for (other, _) in &nodes[at + 1..] {
                let equal = match (&one.key()[0], &other.key()[0]) {
                    (Value::Int(i), Value::Float(f)) | (Value::Float(f), Value::Int(i)) => {
                        *f == *i as f64 && *f as i64 == *i
                    }
                    (Value::Float(a), Value::Float(b)) => a == b,
                    (a, b) => a == b,
                };
                prop_assert!(!equal, "{:?} and {:?}", one, other);
            }
        }
    }
}
