//! A float declaration stores floats (ADR-0116): an integer written to one
//! becomes the float, and one that an earlier version stored is still found.

mod common;
#[path = "common/stored.rs"]
mod stored;

use std::collections::BTreeMap;

use acetone_graph::GraphError;
use acetone_graph::constraints::{ConstraintViolation, check_nodes};
use acetone_graph::fsck;
use acetone_graph::import::{
    self, EndpointRef, ImportError, ImportOptions, ImportOutcome, ImportRecord, Provenance,
    VecExtractor,
};
use acetone_graph::merge::MergeOutcome;
use acetone_graph::repo::{InitOptions, RenamePolicy, Repository, ResolveSide, Transaction};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::IndexDef;
use acetone_model::schema::{LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use common::{assert_derived_maps_match, assert_sound};
use proptest::collection::btree_map;
use proptest::prelude::*;
use stored::store_as_0_7_0;

const PAST: i64 = (1 << 53) + 1;

fn int(i: i64) -> Value {
    Value::Int(i)
}

fn float(f: f64) -> Value {
    Value::Float(f)
}

fn node(label: &str, key: &[Value]) -> NodeKey {
    NodeKey::new(label, key.to_vec()).expect("key")
}

/// A node of `N`, which is keyed on the float `id`.
fn n(id: Value) -> NodeKey {
    node("N", &[id])
}

/// A relationship of `rtype` between nodes of `N`.
fn edge(from: Value, rtype: &str, to: Value, disc: Value) -> EdgeKey {
    EdgeKey::new(n(from), rtype, n(to), disc).expect("edge")
}

fn props(pairs: &[(&str, Value)]) -> BTreeMap<String, Value> {
    let owned = |(name, value): &(&str, Value)| ((*name).to_owned(), value.clone());
    pairs.iter().map(owned).collect()
}

fn record(pairs: &[(&str, Value)]) -> NodeRecord {
    NodeRecord::new([], props(pairs))
}

fn floats(names: &[&str]) -> BTreeMap<String, PropertyType> {
    let float = |name: &&str| ((*name).to_owned(), PropertyType::Float);
    names.iter().map(float).collect()
}

fn owned(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn label(name: &str, key: &[&str], typed: &[&str], unique: &[&str]) -> SchemaEntry {
    let def = LabelDef::new(owned(key), floats(typed), [], owned(unique)).expect("label");
    let name = name.to_owned();
    SchemaEntry::Label { name, def }
}

fn rel_type(name: &str, disc: Option<&str>, typed: &[&str]) -> SchemaEntry {
    let def = RelTypeDef::new(disc.map(str::to_owned), floats(typed), vec![]).expect("rel type");
    let name = name.to_owned();
    SchemaEntry::RelType { name, def }
}

/// `N` has the float key `id`, the float `x` and the undeclared, unique `u`;
/// `Pair` the float key `a, b`; `Any` an undeclared key. `R` has the float
/// `w`, and `D` and `E` the float discriminator `d`.
fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
    let mut tx = repo.begin_write().expect("begin");
    for entry in [
        label("N", &["id"], &["id", "x"], &["u"]),
        label("Pair", &["a", "b"], &["a", "b"], &[]),
        label("Any", &["id"], &[], &[]),
        rel_type("R", None, &["w"]),
        rel_type("D", Some("d"), &["d"]),
        rel_type("E", Some("d"), &["d"]),
    ] {
        tx.put_schema(&entry).expect("schema");
    }
    tx.commit("schema", &[], None).expect("commit");
    (dir, repo)
}

fn write(
    repo: &Repository,
    stage: impl FnOnce(&mut Transaction<'_>) -> Result<(), GraphError>,
) -> Result<(), GraphError> {
    let mut tx = repo.begin_write()?;
    stage(&mut tx)?;
    tx.save()?;
    Ok(())
}

fn nodes(repo: &Repository) -> Vec<(NodeKey, BTreeMap<String, Value>)> {
    let nodes = repo.workspace_snapshot().expect("snapshot").nodes();
    let nodes = nodes.expect("nodes").into_iter();
    nodes.map(|(k, r)| (k, r.properties().clone())).collect()
}

fn keys(repo: &Repository) -> Vec<NodeKey> {
    nodes(repo).into_iter().map(|(key, _)| key).collect()
}

fn edges(repo: &Repository) -> Vec<(EdgeKey, BTreeMap<String, Value>)> {
    let edges = repo.workspace_snapshot().expect("snapshot").edges();
    let edges = edges.expect("edges").into_iter();
    edges.map(|(k, r)| (k, r.properties().clone())).collect()
}

fn edge_keys(repo: &Repository) -> Vec<EdgeKey> {
    edges(repo).into_iter().map(|(key, _)| key).collect()
}

/// What `fsck` says of the workspace, and nothing of a commit.
fn findings(repo: &Repository) -> Vec<String> {
    let report = fsck::check(repo).expect("fsck");
    assert!(!report.has_errors(), "{report:?}");
    let all = report.findings.iter();
    all.map(ToString::to_string)
        .filter(|finding| finding.contains("workspace"))
        .collect()
}

#[test]
fn an_integer_is_stored_as_the_float_everywhere() {
    let (_dir, repo) = repo();
    write(&repo, |tx| {
        tx.put_node(&n(int(1)), &record(&[("x", int(2)), ("other", int(3))]))?;
        tx.put_node(&n(float(2.5)), &record(&[]))?;
        tx.put_node(&node("Any", &[int(1)]), &record(&[]))?;
        tx.put_node(&node("Any", &[float(1.0)]), &record(&[]))?;
        let weight = EdgeRecord::new(props(&[("w", int(4)), ("other", int(5))]));
        tx.put_edge(&edge(int(1), "R", float(2.5), Value::Null), &weight)?;
        let none = EdgeRecord::new(BTreeMap::new());
        tx.put_edge(&edge(float(2.5), "D", int(1), int(7)), &none)
    })
    .expect("save");

    assert_eq!(
        nodes(&repo),
        [
            // An undeclared key keeps the two apart.
            (node("Any", &[int(1)]), props(&[])),
            (node("Any", &[float(1.0)]), props(&[])),
            (
                n(float(1.0)),
                props(&[("x", float(2.0)), ("other", int(3))])
            ),
            (n(float(2.5)), props(&[])),
        ]
    );
    assert_eq!(
        edges(&repo),
        [
            (
                edge(float(1.0), "R", float(2.5), Value::Null),
                props(&[("w", float(4.0)), ("other", int(5))])
            ),
            (edge(float(2.5), "D", float(1.0), float(7.0)), props(&[])),
        ]
    );
    assert_eq!(findings(&repo), Vec::<String>::new());
    assert_sound(&repo);
}

#[test]
fn either_number_names_the_node_written_and_the_relationship() {
    let (_dir, repo) = repo();
    let none = EdgeRecord::new(BTreeMap::new());
    write(&repo, |tx| {
        tx.put_node(&n(int(1)), &record(&[("x", int(1))]))?;
        tx.put_node(&n(float(1.0)), &record(&[("x", int(2))]))?;
        tx.put_edge(&edge(int(1), "D", int(1), int(7)), &none)?;
        tx.put_edge(&edge(float(1.0), "D", int(1), float(7.0)), &none)
    })
    .expect("save");
    assert_eq!(nodes(&repo), [(n(float(1.0)), props(&[("x", float(2.0))]))]);
    let one = [edge(float(1.0), "D", float(1.0), float(7.0))];
    assert_eq!(edge_keys(&repo), one);

    // In one transaction and in the next, deleting it by the integer works.
    for again in [false, true] {
        write(&repo, |tx| {
            if again {
                tx.put_node(&n(int(1)), &record(&[]))?;
                tx.put_edge(&one[0], &none)?;
            }
            tx.delete_edge(&edge(int(1), "D", int(1), int(7)))?;
            tx.delete_node(&n(int(1)))
        })
        .expect("save");
        assert_eq!((keys(&repo), edge_keys(&repo)), (vec![], vec![]));
        assert_sound(&repo);
    }
}

#[test]
fn an_integer_that_no_float_equals_is_refused_with_its_place() {
    let (_dir, repo) = repo();
    let none = || EdgeRecord::new(BTreeMap::new());
    write(&repo, |tx| tx.put_node(&n(int(1)), &record(&[]))).expect("save");
    let loop_of = |rtype, disc| edge(int(1), rtype, int(1), disc);
    let node_key = write(&repo, |tx| tx.put_node(&n(int(PAST)), &record(&[])));
    let property = write(&repo, |tx| {
        tx.put_node(&n(int(1)), &record(&[("x", int(PAST))]))
    });
    let disc = write(&repo, |tx| tx.put_edge(&loop_of("D", int(PAST)), &none()));
    let weight = EdgeRecord::new(props(&[("w", int(PAST))]));
    let of_edge = write(&repo, |tx| tx.put_edge(&loop_of("R", Value::Null), &weight));
    for (result, place, property) in [
        (node_key, "node \"N\" [9007199254740993]", "id"),
        (property, "node \"N\" [1.0]", "x"),
        (disc, "relationship ", "d"),
        (of_edge, "relationship ", "w"),
    ] {
        let error = result.expect_err("refused").to_string();
        assert!(error.contains(place), "{error}");
        assert!(
            error.contains(&format!("{property:?} is declared float")),
            "{error}"
        );
        assert!(
            error.contains("9007199254740993 cannot be held exactly"),
            "{error}"
        );
    }
    // Deleting what cannot be there is still nothing.
    write(&repo, |tx| {
        tx.delete_node(&n(int(PAST)))?;
        tx.delete_edge(&loop_of("D", int(PAST)))
    })
    .expect("save");
}

/// The nodes and relationships that 0.7.0 stored with integers: `N` 1 with a
/// loop under `D` 7, and `N` past what a float holds.
fn old_repo() -> (tempfile::TempDir, Repository) {
    let (dir, repo) = repo();
    let loop_edge = edge(int(1), "D", int(1), int(7));
    store_as_0_7_0(
        &repo,
        &[
            (n(int(1)), record(&[("x", int(2)), ("u", int(9))])),
            (n(int(PAST)), record(&[])),
        ],
        &[(loop_edge, EdgeRecord::new(props(&[("note", int(1))])))],
    );
    (dir, repo)
}

#[test]
fn a_write_reaches_the_integer_an_earlier_version_stored() {
    for id in [int(1), float(1.0)] {
        for disc in [int(7), float(7.0)] {
            let (_dir, repo) = old_repo();
            write(&repo, |tx| {
                tx.put_node(&n(id.clone()), &record(&[("x", int(3))]))?;
                let note = EdgeRecord::new(props(&[("note", int(2))]));
                tx.put_edge(&edge(id.clone(), "D", id.clone(), disc.clone()), &note)
            })
            .expect("save");
            assert_eq!(keys(&repo), [n(int(1)), n(int(PAST))]);
            assert_eq!(nodes(&repo)[0].1, props(&[("x", float(3.0))]));
            let stored = edge(int(1), "D", int(1), int(7));
            assert_eq!(edges(&repo), [(stored, props(&[("note", int(2))]))]);
            assert_derived_maps_match(&repo);

            write(&repo, |tx| {
                tx.delete_edge(&edge(id.clone(), "D", id.clone(), disc.clone()))?;
                tx.delete_node(&n(id.clone()))?;
                tx.delete_node(&n(int(PAST)))
            })
            .expect("save");
            assert_eq!((keys(&repo), edge_keys(&repo)), (vec![], vec![]));
        }
    }
}

#[test]
fn deleting_the_integer_makes_way_for_the_float() {
    for put_first in [false, true] {
        for id in [int(1), float(1.0)] {
            // Staging the integer first is writing to the node that is there,
            // which then goes.
            if put_first && id == int(1) {
                continue;
            }
            let (_dir, repo) = old_repo();
            let old = edge(int(1), "D", int(1), int(7));
            let new = edge(id.clone(), "D", id.clone(), id.clone());
            write(&repo, |tx| {
                if put_first {
                    tx.put_node(&n(id.clone()), &record(&[]))?;
                }
                tx.delete_edge(&old)?;
                tx.delete_node(&n(int(1)))?;
                if !put_first {
                    tx.put_node(&n(id.clone()), &record(&[]))?;
                }
                tx.put_edge(&new, &EdgeRecord::new(BTreeMap::new()))
            })
            .expect("save");
            assert_eq!(keys(&repo), [n(int(PAST)), n(float(1.0))]);
            let one = [edge(float(1.0), "D", float(1.0), float(1.0))];
            assert_eq!(edge_keys(&repo), one, "put first: {put_first}");
            assert_derived_maps_match(&repo);
        }
    }
}

#[test]
fn deleting_and_making_a_relationship_stores_the_float() {
    let (_dir, repo) = old_repo();
    let none = EdgeRecord::new(BTreeMap::new());
    write(&repo, |tx| {
        tx.put_edge(&edge(float(1.0), "D", int(1), float(7.0)), &none)?;
        tx.delete_edge(&edge(int(1), "D", int(1), int(7)))
    })
    .expect("save");
    assert_eq!(edge_keys(&repo), [edge(int(1), "D", int(1), float(7.0))]);
    assert_derived_maps_match(&repo);
}

#[test]
fn a_composite_key_is_found_by_any_mixture() {
    let (_dir, repo) = repo();
    let stored = node("Pair", &[int(1), float(2.0)]);
    store_as_0_7_0(&repo, &[(stored.clone(), record(&[]))], &[]);
    for a in [int(1), float(1.0)] {
        for b in [int(2), float(2.0)] {
            let key = node("Pair", &[a.clone(), b]);
            write(&repo, |tx| tx.put_node(&key, &record(&[]))).expect("save");
            assert_eq!(keys(&repo), std::slice::from_ref(&stored));
        }
    }
}

#[test]
fn a_key_of_many_floats_is_found_as_all_of_either_number() {
    let names = ["a", "b", "c", "d", "e"];
    for (stored, given) in [(int(1), float(1.0)), (float(1.0), int(1)), (int(1), int(1))] {
        let (_dir, repo) = repo();
        write(&repo, |tx| {
            tx.put_schema(&label("Five", &names, &names, &[]))
        })
        .expect("schema");
        let stored = node("Five", &vec![stored; 5]);
        store_as_0_7_0(&repo, &[(stored.clone(), record(&[]))], &[]);
        let given = node("Five", &vec![given; 5]);
        write(&repo, |tx| tx.put_node(&given, &record(&[]))).expect("save");
        assert_eq!(keys(&repo), [stored]);
    }
}

#[test]
fn a_record_may_repeat_the_key_as_either_number() {
    for repeated in [int(1), float(1.0)] {
        let (_dir, repo) = repo();
        let twice = record(&[("id", repeated)]);
        write(&repo, |tx| tx.put_node(&n(int(1)), &twice)).expect("save");
        assert_eq!(
            nodes(&repo),
            [(n(float(1.0)), props(&[("id", float(1.0))]))]
        );
    }
    let (_dir, repo) = repo();
    let other = record(&[("id", int(2))]);
    let error = write(&repo, |tx| tx.put_node(&n(int(1)), &other)).expect_err("refused");
    assert!(
        matches!(error, GraphError::NodeContradictsKey(_)),
        "{error}"
    );
}

#[test]
fn rekey_moves_an_integer_to_its_float() {
    for new in [int(1), float(1.0)] {
        let (_dir, repo) = old_repo();
        let given = repo.rekey(&n(int(1)), &n(new.clone()), "rekey");
        if new == int(1) {
            let error = given.expect_err("the same key");
            assert!(matches!(error, GraphError::RekeySameKey { .. }), "{error}");
            continue;
        }
        given.expect("rekey");
        assert_eq!(keys(&repo), [n(int(PAST)), n(float(1.0))]);
        assert_eq!(
            nodes(&repo)[1].1,
            props(&[("x", float(2.0)), ("u", int(9))])
        );
        // A move keeps the discriminator.
        assert_eq!(
            edge_keys(&repo),
            [edge(float(1.0), "D", float(1.0), int(7))]
        );
        assert_derived_maps_match(&repo);
    }
}

#[test]
fn rekey_gives_the_float_and_refuses_a_key_that_is_taken() {
    let (_dir, repo) = old_repo();
    write(&repo, |tx| tx.put_node(&n(int(2)), &record(&[]))).expect("save");
    write(&repo, |tx| tx.delete_node(&n(int(PAST)))).expect("save");
    repo.begin_write()
        .and_then(|tx| tx.commit("two", &[], None))
        .expect("commit");
    // The integer 1 is the float 1.0.
    let error = repo
        .rekey(&n(float(2.0)), &n(float(1.0)), "m")
        .expect_err("taken");
    assert!(matches!(error, GraphError::RekeyConflict { .. }), "{error}");
    let error = repo
        .rekey(&n(float(2.0)), &n(int(2)), "m")
        .expect_err("same");
    assert!(matches!(error, GraphError::RekeySameKey { .. }), "{error}");
    let error = repo
        .rekey(&n(float(2.0)), &n(int(PAST)), "m")
        .expect_err("inexact");
    assert!(matches!(error, GraphError::InexactFloat { .. }), "{error}");
    repo.rekey(&n(float(2.0)), &n(int(3)), "m").expect("rekey");
    assert_eq!(keys(&repo), [n(int(1)), n(float(3.0))]);
}

#[test]
fn moving_parallel_relationships_never_joins_them() {
    let (_dir, repo) = repo();
    let two = [int(7), float(7.0)];
    let of = |id: Value, rtype: &str| two.clone().map(|d| edge(id.clone(), rtype, id.clone(), d));
    let none = || EdgeRecord::new(BTreeMap::new());
    let stored = of(float(1.0), "D").map(|key| (key, none()));
    store_as_0_7_0(&repo, &[(n(float(1.0)), record(&[]))], &stored);
    repo.rekey(&n(float(1.0)), &n(int(2)), "rekey")
        .expect("rekey");
    assert_eq!(edge_keys(&repo), of(float(2.0), "D"));
    repo.rename_rel_type("D", "E", RenamePolicy::Merge, "rename")
        .expect("rename");
    assert_eq!(edge_keys(&repo), of(float(2.0), "E"));
    assert_derived_maps_match(&repo);
}

#[test]
fn a_type_declared_with_the_write_applies_to_it() {
    let (_dir, repo) = repo();
    write(&repo, |tx| {
        tx.put_node(&node("New", &[int(1)]), &record(&[]))?;
        tx.put_schema(&label("New", &["id"], &["id"], &[]))
    })
    .expect("save");
    assert_eq!(keys(&repo), [node("New", &[float(1.0)])]);
}

fn import(
    repo: &Repository,
    batch: usize,
    records: Vec<ImportRecord>,
) -> Result<ImportOutcome, GraphError> {
    let options = ImportOptions {
        branch: None,
        message: None,
        provenance: Provenance {
            source: "s".to_owned(),
            extractor: "e".to_owned(),
            source_hash: "0".to_owned(),
        },
        author: None,
        batch_size: Some(batch),
        schema: Vec::new(),
        autodeclare: false,
    };
    import::run(repo, &mut VecExtractor::new("e", records), options)
}

fn row(id: Value, rest: &[(&str, Value)]) -> ImportRecord {
    let mut properties = props(rest);
    properties.insert("id".to_owned(), id);
    ImportRecord::Node {
        label: "N".to_owned(),
        labels: Vec::new(),
        properties,
    }
}

#[test]
fn import_updates_the_node_stored_under_the_integer() {
    for batch in [1, 100] {
        let (_dir, repo) = old_repo();
        let end = || EndpointRef {
            label: "N".to_owned(),
            key: vec![int(1)],
        };
        let rel = ImportRecord::Edge {
            rtype: "D".to_owned(),
            src: end(),
            dst: end(),
            discriminator: int(7),
            properties: props(&[("note", int(3))]),
        };
        // `u` is unique, and this is the node that has it.
        let rows = vec![row(int(1), &[("u", int(9))]), rel];
        let outcome = import(&repo, batch, rows).expect("import");
        assert!(
            matches!(
                outcome,
                ImportOutcome::Committed {
                    nodes: 1,
                    edges: 1,
                    repeated: 0,
                    ..
                }
            ),
            "{outcome:?}"
        );
        assert_eq!(keys(&repo), [n(int(1)), n(int(PAST))]);
        let stored = edge(int(1), "D", int(1), int(7));
        assert_eq!(edges(&repo), [(stored, props(&[("note", int(3))]))]);
    }
}

#[test]
fn unique_takes_an_integer_and_its_float_as_one_value() {
    let def = LabelDef::new(owned(&["id"]), BTreeMap::new(), [], owned(&["u"])).expect("label");
    let list = |value| Value::List(vec![value]);
    let past = float(PAST as f64);
    for (a, b, collide) in [
        (int(1), float(1.0), true),
        (float(0.0), float(-0.0), true),
        (list(int(1)), list(float(1.0)), true),
        (int(1), float(1.5), false),
        (int(PAST), past, false),
        (float(f64::NAN), float(f64::NAN), false),
        (list(float(f64::NAN)), list(float(f64::NAN)), false),
        (int(1), Value::String("1".to_owned()), false),
    ] {
        let case = format!("{a:?} and {b:?}");
        let violated = |found: &[ConstraintViolation]| match found {
            [] => None,
            [ConstraintViolation::Unique { value, nodes, .. }] => {
                Some((value.clone(), nodes.len()))
            }
            other => panic!("{case}: {other:?}"),
        };
        let expected = collide.then(|| (a.clone(), 2));

        // Declared over nodes that are there, and checked by `fsck`'s check.
        let (_dir, repo) = repo();
        let any = |id| node("Any", &[int(id)]);
        write(&repo, |tx| {
            tx.put_node(&any(1), &record(&[("u", a.clone())]))?;
            tx.put_node(&any(2), &record(&[("u", b.clone())]))
        })
        .expect("save");
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let refused = |saved: Result<(), GraphError>| match saved {
            Ok(()) => None,
            Err(GraphError::Constraints(found)) => violated(&found.0),
            Err(other) => panic!("{case}: {other}"),
        };
        let declared = write(&repo, |tx| {
            let (name, def) = ("Any".to_owned(), def.clone());
            tx.put_schema(&SchemaEntry::Label { name, def })
        });
        assert_eq!(refused(declared), expected, "{case}");
        let labels = BTreeMap::from([("Any".to_owned(), def.clone())]);
        let all = snapshot.nodes().expect("nodes").into_iter();
        let all = all
            .map(|(k, r)| (k.encode().expect("key"), (k, r)))
            .collect();
        let found = check_nodes(&labels, &all, None).expect("check");
        assert_eq!(violated(&found), expected, "{case}");

        // One write beside a stored node.
        write(&repo, |tx| {
            tx.put_node(&n(int(1)), &record(&[("u", a.clone())]))
        })
        .expect("save");
        let second = write(&repo, |tx| {
            tx.put_node(&n(float(3.0)), &record(&[("u", b.clone())]))
        });
        assert_eq!(refused(second), expected, "{case}");
        write(&repo, |tx| tx.delete_node(&n(float(3.0)))).expect("delete");

        // Import: against a stored node, and two rows together.
        repo.begin_write()
            .and_then(|tx| tx.commit("a", &[], None))
            .expect("commit");
        let [stored, together] = [
            vec![row(int(2), &[("u", b.clone())])],
            vec![
                row(int(1), &[]),
                row(int(2), &[("u", b.clone())]),
                row(int(3), &[("u", a.clone())]),
            ],
        ]
        .map(|rows| match import(&repo, 1, rows) {
            Ok(_) => None,
            Err(GraphError::Import(ImportError::Constraints(found))) => violated(&found.0),
            Err(other) => panic!("{case}: {other}"),
        });
        assert_eq!(stored, expected, "{case}");
        assert_eq!(together.is_some(), collide, "{case}: {together:?}");
    }
}

#[test]
fn fsck_lists_the_integers_with_a_remedy() {
    let (_dir, repo) = old_repo();
    let found = findings(&repo);
    let one = |parts: &[&str]| {
        let matching = found
            .iter()
            .filter(|f| parts.iter().all(|part| f.contains(part)));
        assert_eq!(matching.count(), 1, "{parts:?}: {found:#?}");
    };
    one(&["\"N\" [1] ", "\"id\"", "the integer 1", "rekey it"]);
    one(&["\"N\" [1] ", "\"x\"", "the integer 2", "set it again"]);
    one(&["\"N\" [9007199254740993] ", "\"id\"", "no float equals it"]);
    one(&[
        "relationship",
        "\"d\"",
        "the integer 7",
        "delete it and create it again",
    ]);
    assert_eq!(found.len(), 4, "{found:#?}");
    // Put right in the workspace, they are still in the commit.
    write(&repo, |tx| {
        tx.delete_edge(&edge(int(1), "D", int(1), int(7)))?;
        tx.delete_node(&n(int(1)))?;
        tx.delete_node(&n(int(PAST)))
    })
    .expect("save");
    assert_eq!(findings(&repo), Vec::<String>::new());
    let report = fsck::check(&repo).expect("fsck");
    let committed = |f: &&fsck::Finding| f.to_string().contains("a commit cannot be corrected");
    assert_eq!(report.findings.iter().filter(committed).count(), 4);
}

/// `main` and `other`, from the state now committed, each given its nodes.
fn diverge(
    repo: &Repository,
    ours: &[(NodeKey, NodeRecord)],
    theirs: &[(NodeKey, NodeRecord)],
) -> MergeOutcome {
    let put = |nodes: &[(NodeKey, NodeRecord)]| {
        let mut tx = repo.begin_write().expect("begin");
        for (key, record) in nodes {
            tx.put_node(key, record).expect("put");
        }
        tx.commit("side", &[], None).expect("commit");
    };
    repo.create_branch("other", None).expect("branch");
    put(ours);
    repo.checkout_branch("other").expect("checkout");
    put(theirs);
    repo.checkout_branch("main").expect("checkout");
    repo.merge("other", "merge").expect("merge")
}

#[test]
fn a_merge_reports_an_integer_and_its_float_under_unique() {
    for swap in [false, true] {
        let (_dir, repo) = repo();
        let mut sides = [
            [(n(int(1)), record(&[("u", int(5))]))],
            [(n(int(2)), record(&[("u", float(5.0))]))],
        ];
        if swap {
            sides.reverse();
        }
        let outcome = diverge(&repo, &sides[0], &sides[1]);
        let MergeOutcome::Conflicts(conflicts) = outcome else {
            panic!("expected a violation: {outcome:?}");
        };
        let text = format!("{conflicts:?}");
        assert_eq!(conflicts.len(), 1, "{text}");
        assert!(text.contains("UniqueViolation"), "{text}");
    }
}

/// During a merge, a write by the other number settles the conflict on the node
/// that is stored, and taking a side keeps the key that the branches have.
#[test]
fn a_conflict_on_a_node_stored_under_an_integer_is_settled() {
    for side in [None, Some(ResolveSide::Theirs)] {
        let (_dir, repo) = old_repo();
        let with = |x| [(n(float(1.0)), record(&[("x", int(x))]))];
        let outcome = diverge(&repo, &with(3), &with(4));
        assert!(
            matches!(&outcome, MergeOutcome::Conflicts(c) if c.len() == 1),
            "{outcome:?}"
        );
        let expected = match side {
            None => {
                // By leaving it out, which only the name says.
                write(&repo, |tx| {
                    tx.put_node(&n(float(1.0)), &record(&[("x", Value::Null)]))
                })
                .expect("save");
                props(&[])
            }
            Some(side) => {
                assert_eq!(repo.resolve_all(side).expect("resolve"), 1);
                props(&[("x", float(4.0))])
            }
        };
        assert!(repo.conflicts().expect("conflicts").is_empty());
        assert_eq!(nodes(&repo)[0], (n(int(1)), expected));
        assert_derived_maps_match(&repo);
    }
}

/// Taking a side stores what that branch has, an integer too.
#[test]
fn taking_a_side_keeps_the_integer_of_an_earlier_version() {
    let (_dir, repo) = repo();
    write(&repo, |tx| tx.put_node(&n(int(1)), &record(&[]))).expect("save");
    let old = n(int(1));
    let store = |x| store_as_0_7_0(&repo, &[(old.clone(), record(&[("x", int(x))]))], &[]);
    store(1);
    repo.create_branch("other", None).expect("branch");
    store(2);
    repo.checkout_branch("other").expect("checkout");
    write(&repo, |tx| tx.delete_node(&old)).expect("delete");
    repo.begin_write()
        .and_then(|tx| tx.commit("d", &[], None))
        .expect("commit");
    repo.checkout_branch("main").expect("checkout");
    let outcome = repo.merge("other", "merge").expect("merge");
    assert!(matches!(outcome, MergeOutcome::Conflicts(_)), "{outcome:?}");
    repo.resolve_all(ResolveSide::Ours).expect("resolve");
    let kept = nodes(&repo);
    assert!(kept.contains(&(old, props(&[("x", int(2))]))), "{kept:?}");
}

#[test]
fn a_key_with_no_declared_type_is_type_exact_beside_a_float() {
    let (_dir, repo) = repo();
    write(&repo, |tx| {
        tx.put_schema(&label("Mix", &["a", "b"], &["a"], &[]))?;
        tx.put_schema(&rel_type("M", Some("m"), &["w"]))?;
        for b in [int(1), float(1.0)] {
            tx.put_node(&node("Mix", &[int(1), b]), &record(&[]))?;
        }
        tx.put_node(&n(int(1)), &record(&[]))
    })
    .expect("save");
    // Each by a write of its own, for the second to find the first stored.
    for disc in [int(7), float(7.0)] {
        let edge = edge(int(1), "M", int(1), disc);
        write(&repo, |tx| tx.put_edge(&edge, &EdgeRecord::default())).expect("save");
    }
    let mixes: Vec<_> = keys(&repo)
        .into_iter()
        .filter(|k| k.label() == "Mix")
        .collect();
    assert_eq!(
        mixes,
        [int(1), float(1.0)].map(|b| node("Mix", &[float(1.0), b]))
    );
    assert_eq!(
        edge_keys(&repo),
        [int(7), float(7.0)].map(|disc| edge(float(1.0), "M", float(1.0), disc))
    );
    let differs = record(&[("b", float(1.0))]);
    let error = write(&repo, |tx| {
        tx.put_node(&node("Mix", &[int(1), int(1)]), &differs)
    })
    .expect_err("the record contradicts the key");
    assert!(
        matches!(error, GraphError::NodeContradictsKey(_)),
        "{error}"
    );
}

#[test]
fn a_relationship_type_alone_may_declare_a_float() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
    let any = |id| node("Any", &[int(id)]);
    let edge = EdgeKey::new(any(1), "R", any(1), Value::Null).expect("edge");
    write(&repo, |tx| {
        tx.put_schema(&label("Any", &["id"], &[], &[]))?;
        tx.put_schema(&rel_type("R", None, &["w"]))?;
        tx.put_node(&any(1), &record(&[]))?;
        tx.put_edge(&edge, &EdgeRecord::new(props(&[("w", int(1))])))
    })
    .expect("save");
    assert_eq!(edges(&repo), [(edge, props(&[("w", float(1.0))]))]);
}

#[test]
fn fsck_lists_a_repeated_key_once() {
    let (_dir, repo) = repo();
    store_as_0_7_0(
        &repo,
        &[(n(int(1)), record(&[("id", int(1))]))],
        &[(
            edge(int(1), "D", int(1), int(7)),
            EdgeRecord::new(props(&[("d", int(7))])),
        )],
    );
    let found = findings(&repo);
    let floats = found.iter().filter(|f| f.contains("declared float"));
    assert_eq!(floats.count(), 2, "{found:#?}");
}

/// `i` as an integer, or as the float equal to it.
fn number(i: i64, as_float: bool) -> Value {
    if as_float { float(i as f64) } else { int(i) }
}

/// A put, with the value it gives, or a delete.
type Op = Option<i64>;
/// Which node, or which relationship: its ends and its discriminator.
type EdgeId = (i64, i64, i64);
/// One save: an operation for some nodes and some relationships, and the
/// number each names them by (node, or source, target and discriminator).
type Save = (BTreeMap<i64, (Op, bool)>, BTreeMap<EdgeId, (Op, [bool; 3])>);

fn a_save() -> impl Strategy<Value = Save> {
    let op = || prop_oneof![3 => (0i64..4).prop_map(Some), 1 => Just(None)];
    let node = (op(), any::<bool>());
    let edge = (op(), any::<[bool; 3]>());
    (
        btree_map(0i64..3, node, 0..4),
        btree_map((0i64..3, 0i64..3, 0i64..2), edge, 0..6),
    )
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, failure_persistence: None, ..ProptestConfig::default() })]

    /// Each number names one node and one relationship, whichever way each
    /// write gives it. A stored integer stays one until it is deleted, what is
    /// new is a float, and the derived maps follow.
    #[test]
    fn a_number_names_one_thing_however_it_is_written(
        old_nodes in btree_map(0i64..3, any::<bool>(), 0..4),
        old_edges in btree_map((0i64..3, 0i64..3, 0i64..2), any::<bool>(), 0..6),
        saves in proptest::collection::vec(a_save(), 1..4),
    ) {
        let (_dir, repo) = repo();
        // The model: whether each is stored as a float, and the value it has.
        let mut nodes_now: BTreeMap<i64, (bool, Value)> =
            old_nodes.into_iter().map(|(id, f)| (id, (f, int(0)))).collect();
        let mut edges_now: BTreeMap<EdgeId, (bool, i64)> = old_edges
            .into_iter()
            .filter(|((from, to, _), _)| nodes_now.contains_key(from) && nodes_now.contains_key(to))
            .map(|(id, f)| (id, (f, 0)))
            .collect();
        let expected = |nodes_now: &BTreeMap<i64, (bool, Value)>,
                        edges_now: &BTreeMap<EdgeId, (bool, i64)>| {
            let end = |id: &i64| number(*id, nodes_now[id].0);
            // In the order of the encoded keys, as they are stored.
            let nodes: BTreeMap<_, _> = nodes_now
                .iter()
                .map(|(id, (_, x))| {
                    let key = n(end(id));
                    (key.encode().expect("key"), (key, props(&[("x", x.clone())])))
                })
                .collect();
            let edges: BTreeMap<_, _> = edges_now
                .iter()
                .map(|((from, to, d), (f, note))| {
                    let key = edge(end(from), "D", end(to), number(*d, *f));
                    (key.encode_fwd().expect("key"), (key, props(&[("note", int(*note))])))
                })
                .collect();
            (nodes.into_values().collect::<Vec<_>>(), edges.into_values().collect::<Vec<_>>())
        };
        let (start_nodes, start_edges) = expected(&nodes_now, &edges_now);
        // Nothing to store is nothing to commit.
        if !start_nodes.is_empty() {
            store_as_0_7_0(
                &repo,
                &start_nodes.into_iter().map(|(k, p)| (k, NodeRecord::new([], p))).collect::<Vec<_>>(),
                &start_edges.into_iter().map(|(k, p)| (k, EdgeRecord::new(p))).collect::<Vec<_>>(),
            );
        }
        let def = IndexDef::new("N", vec!["x".into()]).expect("index");
        write(&repo, |tx| tx.put_schema(&SchemaEntry::Index { name: "n_x".into(), def }))
            .expect("index");

        for (node_ops, mut edge_ops) in saves {
            let stays = |id: &i64| match node_ops.get(id) {
                Some((op, _)) => op.is_some(),
                None => nodes_now.contains_key(id),
            };
            // A relationship goes with its end, and is not put without one.
            for id in edges_now.keys() {
                if !(stays(&id.0) && stays(&id.1)) {
                    edge_ops.entry(*id).or_insert((None, [true; 3])).0 = None;
                }
            }
            edge_ops.retain(|id, (op, _)| op.is_none() || (stays(&id.0) && stays(&id.1)));
            write(&repo, |tx| {
                for (id, (op, as_float)) in &node_ops {
                    let key = n(number(*id, *as_float));
                    match op {
                        Some(x) => tx.put_node(&key, &record(&[("x", int(*x))]))?,
                        None => tx.delete_node(&key)?,
                    }
                }
                for ((from, to, d), (op, [f, t, by])) in &edge_ops {
                    let key = edge(number(*from, *f), "D", number(*to, *t), number(*d, *by));
                    match op {
                        Some(note) => {
                            let note = EdgeRecord::new(props(&[("note", int(*note))]));
                            tx.put_edge(&key, &note)?;
                        }
                        None => tx.delete_edge(&key)?,
                    }
                }
                Ok(())
            })
            .expect("save");
            for (id, (op, _)) in node_ops {
                match op {
                    Some(x) => {
                        let as_float = nodes_now.get(&id).is_none_or(|(f, _)| *f);
                        nodes_now.insert(id, (as_float, float(x as f64)));
                    }
                    None => drop(nodes_now.remove(&id)),
                }
            }
            for (id, (op, _)) in edge_ops {
                match op {
                    Some(note) => {
                        let as_float = edges_now.get(&id).is_none_or(|(f, _)| *f);
                        edges_now.insert(id, (as_float, note));
                    }
                    None => drop(edges_now.remove(&id)),
                }
            }
            let (want_nodes, want_edges) = expected(&nodes_now, &edges_now);
            prop_assert_eq!(nodes(&repo), want_nodes);
            prop_assert_eq!(edges(&repo), want_edges);
            assert_derived_maps_match(&repo);
        }
    }
}
