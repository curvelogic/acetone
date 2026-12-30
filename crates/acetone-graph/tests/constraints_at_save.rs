//! A save holds what it writes and what it declares to the schema's
//! constraints, for every caller (ADR-0129), and answers for nothing else.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use acetone_graph::constraints::ConstraintViolation;
use acetone_graph::error::GraphError;
use acetone_graph::repo::{InitOptions, RenamePolicy, Repository, Transaction};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use proptest::prelude::*;

type Props = BTreeMap<String, Value>;

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    (dir, repo)
}

fn node(id: i64) -> NodeKey {
    NodeKey::new("N", vec![Value::Int(id)]).expect("key")
}

fn props(of: &[(&str, Value)]) -> Props {
    of.iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn record(of: &[(&str, Value)]) -> NodeRecord {
    NodeRecord::new([], props(of))
}

/// `N`, keyed by `id`, as `declared` says.
fn label(declared: Declared) -> SchemaEntry {
    let named = |name: &str, on: bool| on.then(|| name.to_owned());
    let types = declared.t.map(|ty| ("t".to_owned(), ty));
    let def = LabelDef::new(
        vec!["id".to_owned()],
        types.into_iter().collect(),
        named("a", declared.require_a),
        named("u", declared.unique_u),
    );
    SchemaEntry::Label {
        name: "N".to_owned(),
        def: def.expect("label"),
    }
}

fn index_on_u() -> SchemaEntry {
    SchemaEntry::Index {
        name: "by_u".to_owned(),
        def: IndexDef::new("N", vec!["u".to_owned()]).expect("index"),
    }
}

fn save(
    repo: &Repository,
    stage: impl FnOnce(&mut Transaction<'_>) -> Result<(), GraphError>,
) -> Result<(), GraphError> {
    let mut tx = repo.begin_write()?;
    stage(&mut tx)?;
    tx.save().map(drop)
}

fn save_unchecked(
    repo: &Repository,
    stage: impl FnOnce(&mut Transaction<'_>) -> Result<(), GraphError>,
) -> Result<(), GraphError> {
    let mut tx = repo.begin_write()?;
    stage(&mut tx)?;
    tx.save_unchecked().map(drop)
}

/// What a save was refused for: nothing if it was not.
fn refused(saved: Result<(), GraphError>) -> Vec<ConstraintViolation> {
    match saved {
        Ok(()) => Vec::new(),
        Err(GraphError::Constraints(found)) => found.0,
        Err(other) => panic!("{other}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Declared {
    require_a: bool,
    unique_u: bool,
    t: Option<PropertyType>,
}

/// One save: perhaps a declaration, and writes in order, a delete being `None`.
#[derive(Debug, Clone)]
struct Step {
    declare: Option<Declared>,
    writes: Vec<(i64, Option<Props>)>,
    unchecked: bool,
}

/// `1` and `1.0` are one value to UNIQUE. None of these is a list or NaN.
fn equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int(i), Value::Float(f)) | (Value::Float(f), Value::Int(i)) => *i as f64 == *f,
        _ => a == b,
    }
}

/// The rule, spelt out over whole states: every breach of `after`, less those
/// that this step neither wrote nor declared.
fn expected(
    before: Declared,
    after: Declared,
    nodes: &BTreeMap<i64, Props>,
    written: &BTreeSet<i64>,
    unchecked: bool,
) -> Vec<ConstraintViolation> {
    let mut found = Vec::new();
    for (id, props) in nodes {
        let wrote = written.contains(id);
        let requires = after.require_a && (wrote || !before.require_a);
        if requires && !unchecked && !props.contains_key("a") {
            found.push(ConstraintViolation::MissingRequired {
                node: node(*id),
                property: "a".to_owned(),
            });
        }
        if let (Some(declared), Some(value)) = (after.t, props.get("t")) {
            let actual = PropertyType::of(value).expect("not null");
            if actual != declared && (wrote || before.t != after.t) {
                found.push(ConstraintViolation::WrongType {
                    node: node(*id),
                    property: "t".to_owned(),
                    declared,
                    actual,
                });
            }
        }
    }
    if !after.unique_u || unchecked {
        return found;
    }
    let holders: Vec<(i64, &Value)> = nodes
        .iter()
        .filter_map(|(id, props)| Some((*id, props.get("u")?)))
        .collect();
    let mut groups: Vec<Vec<(i64, &Value)>> = Vec::new();
    for holder in holders {
        match groups.iter_mut().find(|g| equal(g[0].1, holder.1)) {
            Some(group) => group.push(holder),
            None => groups.push(vec![holder]),
        }
    }
    groups.retain(|group| {
        let charged = !before.unique_u || group.iter().any(|(id, _)| written.contains(id));
        group.len() > 1 && charged
    });
    // The values of the strategy below sort by number, then text.
    groups.sort_by_key(|group| match group[0].1 {
        Value::Int(i) => (0, *i, String::new()),
        Value::Float(f) => (0, *f as i64, String::new()),
        Value::String(s) => (1, 0, s.clone()),
        other => panic!("{other:?}"),
    });
    found.extend(groups.iter().map(|group| ConstraintViolation::Unique {
        label: "N".to_owned(),
        property: "u".to_owned(),
        value: group[0].1.clone(),
        nodes: group.iter().map(|(id, _)| node(*id)).collect(),
    }));
    found
}

fn declared() -> impl Strategy<Value = Declared> {
    let ty = prop_oneof![
        Just(None),
        Just(Some(PropertyType::Int)),
        Just(Some(PropertyType::String))
    ];
    (any::<bool>(), any::<bool>(), ty).prop_map(|(require_a, unique_u, t)| Declared {
        require_a,
        unique_u,
        t,
    })
}

fn written_props() -> impl Strategy<Value = Props> {
    let text = |s: &str| Value::String(s.to_owned());
    let a = prop::option::weighted(0.7, Just(Value::Bool(true)));
    let u = prop::option::weighted(
        0.7,
        prop_oneof![
            (0i64..3).prop_map(Value::Int),
            (0i64..3).prop_map(|i| Value::Float(i as f64)),
            Just(text("x"))
        ],
    );
    let t = prop::option::weighted(0.5, prop_oneof![Just(Value::Int(1)), Just(text("1"))]);
    (a, u, t).prop_map(|(a, u, t)| {
        [("a", a), ("u", u), ("t", t)]
            .into_iter()
            .filter_map(|(name, value)| Some((name.to_owned(), value?)))
            .collect()
    })
}

fn step() -> impl Strategy<Value = Step> {
    let write = (0i64..5, prop::option::weighted(0.85, written_props()));
    (
        prop::option::weighted(0.4, declared()),
        prop::collection::vec(write, 0..4),
        prop::bool::weighted(0.3),
    )
        .prop_map(|(declare, writes, unchecked)| Step {
            declare,
            writes,
            unchecked,
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// A save is refused for exactly the breaches it answers for, with or
    /// without an index to look values up in, and a refused save changes
    /// nothing.
    #[test]
    fn a_save_is_refused_for_what_it_wrote_or_declared(
        indexed in any::<bool>(),
        steps in prop::collection::vec(step(), 1..7),
    ) {
        let (_dir, repo) = repo();
        let mut schema = Declared::default();
        save(&repo, |tx| {
            tx.put_schema(&label(schema))?;
            if indexed {
                tx.put_schema(&index_on_u())?;
            }
            Ok(())
        })
        .expect("schema");
        let mut nodes: BTreeMap<i64, Props> = BTreeMap::new();
        for step in steps {
            let after = step.declare.unwrap_or(schema);
            let mut wanted = nodes.clone();
            for (id, props) in &step.writes {
                match props {
                    Some(props) => wanted.insert(*id, props.clone()),
                    None => wanted.remove(id),
                };
            }
            let written = step.writes.iter().map(|(id, _)| *id).collect();
            let expected = expected(schema, after, &wanted, &written, step.unchecked);
            let stage = |tx: &mut Transaction<'_>| {
                if let Some(declared) = step.declare {
                    tx.put_schema(&label(declared))?;
                }
                for (id, props) in &step.writes {
                    match props {
                        Some(props) => tx.put_node(&node(*id), &NodeRecord::new([], props.clone()))?,
                        None => tx.delete_node(&node(*id))?,
                    }
                }
                Ok(())
            };
            let saved = if step.unchecked {
                save_unchecked(&repo, stage)
            } else {
                save(&repo, stage)
            };
            prop_assert_eq!(refused(saved), expected.clone(), "{:?}", step);
            if expected.is_empty() {
                (nodes, schema) = (wanted, after);
            }
            let stored = repo.workspace_snapshot().expect("snapshot").nodes().expect("nodes");
            let model = nodes.iter().map(|(id, p)| (node(*id), NodeRecord::new([], p.clone())));
            prop_assert_eq!(stored, model.collect::<Vec<_>>());
        }
    }
}

const UNIQUE: Declared = Declared {
    require_a: false,
    unique_u: true,
    t: None,
};

/// Two nodes that share a value, which only an unchecked save can store.
fn with_a_breach(indexed: bool) -> (tempfile::TempDir, Repository) {
    let (dir, repo) = repo();
    save(&repo, |tx| {
        tx.put_schema(&label(UNIQUE))?;
        if indexed {
            tx.put_schema(&index_on_u())?;
        }
        Ok(())
    })
    .expect("schema");
    let stage = |tx: &mut Transaction<'_>| {
        tx.put_node(&node(1), &record(&[("u", Value::Int(1))]))?;
        tx.put_node(&node(2), &record(&[("u", Value::Int(1))]))
    };
    assert_eq!(refused(save(&repo, stage)).len(), 1);
    save_unchecked(&repo, stage).expect("unchecked");
    (dir, repo)
}

#[test]
fn a_breach_that_was_there_stops_only_the_writes_of_its_nodes() {
    for indexed in [false, true] {
        let (_dir, repo) = with_a_breach(indexed);
        let put = |id, u| {
            refused(save(&repo, |tx| {
                tx.put_node(&node(id), &record(&[("u", Value::Int(u))]))
            }))
        };
        assert_eq!(put(3, 3), [], "an unrelated write");
        assert_eq!(put(1, 1).len(), 1, "a node of the breach, not mended");
        assert_eq!(put(1, 7), [], "the repair");
        assert_eq!(put(3, 1).len(), 1, "the value that node 2 still holds");
    }
}

/// `commit` saves what is staged by the same rule.
#[test]
fn a_commit_judges_what_it_saves() {
    let (_dir, repo) = with_a_breach(false);
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&node(3), &record(&[("u", Value::Float(1.0))]))
        .expect("put");
    let error = tx.commit("dup", &[], None).expect_err("refused");
    let GraphError::Constraints(found) = error else {
        panic!("{error}");
    };
    assert!(
        matches!(&found.0[..], [ConstraintViolation::Unique { nodes, .. }] if nodes.len() == 3)
    );
}

/// UNIQUE is about the nodes whose primary label declares it. The index holds
/// those that bear it as a secondary one as well.
#[test]
fn a_node_with_the_label_as_a_secondary_one_does_not_collide() {
    for indexed in [false, true] {
        let (_dir, repo) = repo();
        let other = NodeKey::new("O", vec![Value::Int(1)]).expect("key");
        save(&repo, |tx| {
            tx.put_schema(&label(UNIQUE))?;
            if indexed {
                tx.put_schema(&index_on_u())?;
            }
            let bearing = NodeRecord::new(["N".to_owned()], props(&[("u", Value::Int(1))]));
            tx.put_node(&other, &bearing)
        })
        .expect("save");
        let put = |id| {
            save(&repo, |tx| {
                tx.put_node(&node(id), &record(&[("u", Value::Int(1))]))
            })
        };
        assert_eq!(refused(put(1)), [], "indexed: {indexed}");
        assert_eq!(refused(put(2)).len(), 1, "indexed: {indexed}");
    }
}

#[test]
fn an_integer_and_its_float_collide() {
    let put = |repo: &Repository, id, value| {
        refused(save(repo, |tx| {
            tx.put_node(&node(id), &record(&[("u", value)]))
        }))
    };
    for indexed in [false, true] {
        let (_dir, repo) = repo();
        save(&repo, |tx| {
            tx.put_schema(&label(UNIQUE))?;
            if indexed {
                tx.put_schema(&index_on_u())?;
            }
            Ok(())
        })
        .expect("schema");
        assert_eq!(put(&repo, 1, Value::Int(1)), []);
        assert_eq!(put(&repo, 2, Value::Float(2.0)), []);
        assert_eq!(put(&repo, 3, Value::Float(1.0)).len(), 1);
        assert_eq!(put(&repo, 3, Value::Int(2)).len(), 1);
        assert_eq!(put(&repo, 3, Value::Float(1.5)), []);
    }
}

/// A list equals more lists than an index can be asked for: `[1]` and `[1.0]`.
#[test]
fn equal_lists_collide_with_an_index_too() {
    let (_dir, repo) = repo();
    let list = |value| record(&[("u", Value::List(vec![value]))]);
    save(&repo, |tx| {
        tx.put_schema(&label(UNIQUE))?;
        tx.put_schema(&index_on_u())?;
        tx.put_node(&node(1), &list(Value::Int(1)))
    })
    .expect("save");
    let put = |value| refused(save(&repo, |tx| tx.put_node(&node(2), &list(value))));
    assert_eq!(put(Value::Float(1.0)).len(), 1);
    assert_eq!(put(Value::Float(2.0)), []);
}

/// Seeks trust a declared type, so nothing can store a breach of one.
#[test]
fn an_unchecked_save_still_enforces_declared_types() {
    let (_dir, repo) = repo();
    let t = Some(PropertyType::Int);
    let declared = Declared {
        t,
        ..Declared::default()
    };
    save(&repo, |tx| tx.put_schema(&label(declared))).expect("schema");
    let text = Value::String("1".to_owned());
    let put = save_unchecked(&repo, |tx| tx.put_node(&node(1), &record(&[("t", text)])));
    assert!(matches!(
        refused(put)[..],
        [ConstraintViolation::WrongType { .. }]
    ));
}

#[test]
fn a_save_gives_up_comparing_at_its_deadline() {
    let (_dir, repo) = with_a_breach(false);
    let before = repo.workspace_manifest().expect("manifest");
    for (deadline, in_time) in [(Some(Instant::now()), false), (None, true)] {
        let mut tx = repo.begin_write().expect("begin");
        tx.set_deadline(deadline);
        tx.put_node(&node(3), &record(&[("u", Value::Int(3))]))
            .expect("put");
        match tx.save() {
            Ok(_) => assert!(in_time),
            Err(GraphError::DeadlinePassed) => {
                assert!(!in_time);
                assert_eq!(repo.workspace_manifest().expect("manifest"), before);
            }
            Err(other) => panic!("{other}"),
        }
    }
}

fn rel_type(name: &str, by: Option<&str>) -> SchemaEntry {
    let def = RelTypeDef::new(by.map(str::to_owned), BTreeMap::new(), []).expect("rel type");
    let name = name.to_owned();
    SchemaEntry::RelType { name, def }
}

fn edge(src: i64, disc: Value) -> EdgeKey {
    EdgeKey::new(node(src), "R", node(2), disc).expect("edge")
}

#[test]
fn a_new_relationship_needs_the_discriminator_its_type_declares() {
    let (_dir, repo) = repo();
    save(&repo, |tx| {
        tx.put_schema(&label(Declared::default()))?;
        tx.put_schema(&rel_type("R", Some("by")))?;
        tx.put_node(&node(1), &record(&[]))?;
        tx.put_node(&node(2), &record(&[]))
    })
    .expect("save");
    let bare = edge(1, Value::Null);
    let missing = [ConstraintViolation::MissingDiscriminator {
        edge: bare.clone(),
        property: "by".to_owned(),
    }];
    let empty = EdgeRecord::new(BTreeMap::new());
    assert_eq!(
        refused(save(&repo, |tx| tx.put_edge(&bare, &empty))),
        missing
    );
    let given = edge(1, Value::Int(1));
    save(&repo, |tx| tx.put_edge(&given, &empty)).expect("with one");

    // One that an earlier version stored can still be written to, and moved.
    save_unchecked(&repo, |tx| tx.put_edge(&bare, &empty)).expect("unchecked");
    let changed = EdgeRecord::new(props(&[("w", Value::Int(1))]));
    save(&repo, |tx| tx.put_edge(&bare, &changed)).expect("a change to it");
    repo.begin_write()
        .and_then(|tx| tx.commit("before", &[], None))
        .expect("commit");
    repo.rekey(&node(1), &node(3), "rekey").expect("rekey");
    repo.rename_rel_type("R", "S", RenamePolicy::Refuse, "rename")
        .expect("rename");
    let edges = repo.workspace_snapshot().expect("snapshot");
    let edges = edges.edges().expect("edges");
    let moved = EdgeKey::new(node(3), "S", node(2), Value::Null).expect("edge");
    assert!(edges.contains(&(moved, changed)), "{edges:?}");
}

/// Only the last write of a relationship counts, and it is judged once, though
/// its type is declared in the same save.
#[test]
fn a_relationship_is_judged_as_the_save_leaves_it() {
    let (_dir, repo) = repo();
    save(&repo, |tx| {
        tx.put_schema(&label(Declared::default()))?;
        tx.put_schema(&rel_type("R", None))?;
        tx.put_node(&node(1), &record(&[]))?;
        tx.put_node(&node(2), &record(&[]))
    })
    .expect("save");
    let with = |w| EdgeRecord::new(props(&[("w", w)]));
    let (wrong, right) = (with(Value::Bool(true)), with(Value::Int(1)));
    let link = edge(1, Value::Null);
    let types = BTreeMap::from([("w".to_owned(), PropertyType::Int)]);
    let typed = SchemaEntry::RelType {
        name: "R".to_owned(),
        def: RelTypeDef::new(None, types, []).expect("rel type"),
    };
    let put = |records: [&EdgeRecord; 2]| {
        refused(save(&repo, |tx| {
            tx.put_schema(&typed)?;
            records
                .into_iter()
                .try_for_each(|record| tx.put_edge(&link, record))
        }))
    };
    let breach = ConstraintViolation::RelWrongType {
        edge: link.clone(),
        property: "w".to_owned(),
        declared: PropertyType::Int,
        actual: PropertyType::Bool,
    };
    assert_eq!(put([&right, &wrong]), [breach]);
    assert_eq!(put([&wrong, &right]), []);
}
