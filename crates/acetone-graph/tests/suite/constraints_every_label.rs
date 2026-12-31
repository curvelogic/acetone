//! A node answers to the constraints of every label it bears, primary or
//! secondary, wherever constraints are checked (ADR-0130).

use std::collections::BTreeMap;

use crate::common::stored_schema::store_schema_as_0_7_0;
use crate::common::{diverge, labelled_record, provenance, temp_repo, text};
use acetone_graph::constraints::ConstraintViolation;
use acetone_graph::error::GraphError;
use acetone_graph::import;
use acetone_graph::import::{ImportError, ImportOptions, ImportRecord, VecExtractor};
use acetone_graph::merge::{GraphViolation, MergeConflict, MergeOutcome};
use acetone_graph::repo::{Repository, Transaction};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, SchemaEntry};
use proptest::prelude::*;

type Props = BTreeMap<String, Value>;

fn keyed(label: &str, key: Value) -> NodeKey {
    NodeKey::new(label, vec![key]).expect("key")
}

/// Label `name`, keyed by `key`, an integer unless `types` says otherwise.
fn label(
    name: &str,
    key: &str,
    types: &[(&str, PropertyType)],
    require: &[&str],
    unique: &[&str],
) -> SchemaEntry {
    let types: Vec<_> = std::iter::once(&(key, PropertyType::Int))
        .chain(types)
        .copied()
        .collect();
    label_as_given(name, key, &types, require, unique)
}

/// The same, with only the types given.
fn label_as_given(
    name: &str,
    key: &str,
    types: &[(&str, PropertyType)],
    require: &[&str],
    unique: &[&str],
) -> SchemaEntry {
    let named = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    let types = types.iter().map(|(n, ty)| ((*n).to_owned(), *ty)).collect();
    let def = LabelDef::new(vec![key.to_owned()], types, named(require), named(unique));
    SchemaEntry::Label {
        name: name.to_owned(),
        def: def.expect("label"),
    }
}

fn index(name: &str, label: &str, property: &str) -> SchemaEntry {
    SchemaEntry::Index {
        name: name.to_owned(),
        def: IndexDef::new(label, vec![property.to_owned()]).expect("index"),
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

/// What a save was refused for: nothing if it was not.
fn refused(saved: Result<(), GraphError>) -> Vec<ConstraintViolation> {
    match saved {
        Ok(()) => Vec::new(),
        Err(GraphError::Constraints(found)) => found.0,
        Err(other) => panic!("{other}"),
    }
}

/// `M` and `N` are keyed by `id`, which no label has a rule for. `P` and `Q`
/// are keyed by `u`, so the value of `u` is in the key; `Q` is not declared at
/// first, and until it is, its nodes have no property of that name.
const LABELS: [&str; 4] = ["M", "N", "P", "Q"];

fn keyed_by_u(label: &str) -> bool {
    matches!(label, "P" | "Q")
}

#[derive(Debug, Clone, PartialEq, Default)]
struct Rules {
    require_a: bool,
    require_u: bool,
    /// Left out where `u` is the key.
    unique_u: bool,
    t: Option<PropertyType>,
    u: Option<PropertyType>,
}

type Schema = BTreeMap<&'static str, Rules>;
type Nodes = BTreeMap<Vec<u8>, (NodeKey, NodeRecord)>;

fn entry(name: &str, rules: &Rules) -> SchemaEntry {
    let by_u = keyed_by_u(name);
    let types: Vec<_> = [("t", rules.t), ("u", rules.u)]
        .into_iter()
        .filter_map(|(name, ty)| Some((name, ty?)))
        .collect();
    let require: Vec<_> = [("a", rules.require_a), ("u", rules.require_u)]
        .into_iter()
        .filter_map(|(name, on)| on.then_some(name))
        .collect();
    let unique: &[&str] = if rules.unique_u && !by_u { &["u"] } else { &[] };
    if by_u {
        label_as_given(name, "u", &types, &require, unique)
    } else {
        label(name, "id", &types, &require, unique)
    }
}

#[derive(Debug, Clone)]
struct Step {
    declare: Option<(&'static str, Rules)>,
    writes: Vec<(NodeKey, Option<NodeRecord>)>,
    unchecked: bool,
}

fn equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int(i), Value::Float(f)) | (Value::Float(f), Value::Int(i)) => *i as f64 == *f,
        _ => a == b,
    }
}

/// The rule, spelt out over whole states.
fn expected(
    before: &Schema,
    after: &Schema,
    nodes: &Nodes,
    step: &Step,
) -> Vec<ConstraintViolation> {
    let wrote = |key: &NodeKey| step.writes.iter().any(|(k, _)| k == key);
    // A declaration of `Q` names the values in its nodes' keys.
    let named =
        |key: &NodeKey| !before.contains_key(key.label()) && after.contains_key(key.label());
    let value = |key: &NodeKey, record: &NodeRecord, name: &str| {
        if name == "u" && keyed_by_u(key.label()) {
            return after
                .contains_key(key.label())
                .then(|| key.key()[0].clone());
        }
        record.properties().get(name).cloned()
    };
    let had = |label: &str, rule: &dyn Fn(&Rules) -> bool| before.get(label).is_some_and(rule);
    let bearers = |key: &NodeKey, record: &NodeRecord| {
        let mut labels = vec![key.label().to_owned()];
        labels.extend(record.secondary_labels().iter().cloned());
        labels
    };

    let mut found = Vec::new();
    for (key, record) in nodes.values() {
        for label in bearers(key, record) {
            let Some(rules) = after.get(label.as_str()) else {
                continue;
            };
            let answers = |name: &str| wrote(key) || (name == "u" && named(key));
            for (name, on, was) in [
                ("a", rules.require_a, had(&label, &|r| r.require_a)),
                ("u", rules.require_u, had(&label, &|r| r.require_u)),
            ] {
                if on
                    && value(key, record, name).is_none()
                    && !step.unchecked
                    && (answers(name) || !was)
                {
                    found.push(ConstraintViolation::MissingRequired {
                        node: key.clone(),
                        label: label.clone(),
                        property: name.to_owned(),
                    });
                }
            }
            for (name, declared, was) in [
                ("t", rules.t, had(&label, &|r| r.t == rules.t)),
                ("u", rules.u, had(&label, &|r| r.u == rules.u)),
            ] {
                let (Some(declared), Some(value)) = (declared, value(key, record, name)) else {
                    continue;
                };
                let actual = PropertyType::of(&value).expect("not null");
                if actual != declared && (answers(name) || !was) {
                    found.push(ConstraintViolation::WrongType {
                        node: key.clone(),
                        label: label.clone(),
                        property: name.to_owned(),
                        declared,
                        actual,
                    });
                }
            }
        }
    }
    for name in ["M", "N"] {
        if step.unchecked || !after.get(name).is_some_and(|r| r.unique_u) {
            continue;
        }
        let mut groups: Vec<Vec<(&NodeKey, Value)>> = Vec::new();
        for (key, record) in nodes.values() {
            if !bearers(key, record).iter().any(|label| label == name) {
                continue;
            }
            let Some(value) = value(key, record, "u") else {
                continue;
            };
            match groups.iter_mut().find(|g| equal(&g[0].1, &value)) {
                Some(group) => group.push((key, value)),
                None => groups.push(vec![(key, value)]),
            }
        }
        let was = had(name, &|r| r.unique_u);
        groups.retain(|g| g.len() > 1 && (!was || g.iter().any(|(k, _)| wrote(k) || named(k))));
        groups.sort_by_key(|group| match &group[0].1 {
            Value::Int(i) => (0, *i),
            Value::Float(f) => (0, *f as i64),
            _ => (1, 0),
        });
        found.extend(groups.iter().map(|group| ConstraintViolation::Unique {
            label: name.to_owned(),
            property: "u".to_owned(),
            value: group[0].1.clone(),
            nodes: group.iter().map(|(key, _)| (*key).clone()).collect(),
        }));
    }
    found
}

fn a_type() -> impl Strategy<Value = Option<PropertyType>> {
    prop::option::weighted(
        0.3,
        prop_oneof![Just(PropertyType::Int), Just(PropertyType::String)],
    )
}

fn declaration() -> impl Strategy<Value = (&'static str, Rules)> {
    let on = || prop::bool::weighted(0.3);
    let rules = (on(), on(), prop::bool::weighted(0.6), a_type(), a_type());
    (prop::sample::select(LABELS.to_vec()), rules).prop_map(
        |(name, (require_a, require_u, unique_u, t, u))| {
            // Usually a type for a key, which must have one.
            let u = u.or((keyed_by_u(name) && !require_u).then_some(PropertyType::Int));
            let rules = Rules {
                require_a,
                require_u,
                unique_u,
                t,
                u,
            };
            (name, rules)
        },
    )
}

fn u() -> impl Strategy<Value = Value> {
    prop_oneof![
        3 => (0i64..3).prop_map(Value::Int),
        1 => (0i64..3).prop_map(|i| Value::Float(i as f64)),
        1 => Just(text("x")),
    ]
}

fn write() -> impl Strategy<Value = (NodeKey, Option<NodeRecord>)> {
    let others = prop::sample::subsequence(LABELS.to_vec(), 0..3);
    let a = prop::option::weighted(0.7, Just(Value::Bool(true)));
    let t = prop::option::weighted(0.5, prop_oneof![Just(Value::Int(1)), Just(text("1"))]);
    let u_or_none = prop::option::weighted(0.8, u());
    let kept = prop::bool::weighted(0.85);
    (
        prop::sample::select(LABELS.to_vec()),
        0i64..3,
        u(),
        others,
        (a, t, u_or_none),
        kept,
    )
        .prop_map(|(name, id, in_key, others, (a, t, u), kept)| {
            let by_u = keyed_by_u(name);
            let key = keyed(name, if by_u { in_key } else { Value::Int(id) });
            let props: Props = [("a", a), ("t", t), ("u", u.filter(|_| !by_u))]
                .into_iter()
                .filter_map(|(name, value)| Some((name.to_owned(), value?)))
                .collect();
            let others = others.into_iter().filter(|other| *other != name);
            let record = NodeRecord::new(others.map(str::to_owned), props);
            (key, kept.then_some(record))
        })
}

fn step() -> impl Strategy<Value = Step> {
    (
        prop::option::weighted(0.5, declaration()),
        prop::collection::vec(write(), 0..4),
        prop::bool::weighted(0.3),
    )
        .prop_map(|(declare, writes, unchecked)| Step {
            declare,
            writes,
            unchecked,
        })
}

proptest! {
    #![proptest_config(acetone_testkit::cases(192))]

    /// A save is refused for exactly the breaches it answers for, of every
    /// label, with or without indexes to look values up in.
    #[test]
    fn a_save_holds_a_node_to_every_label_it_bears(
        indexed in any::<[bool; 2]>(),
        steps in prop::collection::vec(step(), 1..9),
    ) {
        let (_dir, repo) = temp_repo();
        let mut schema: Schema =
            ["M", "N", "P"].map(|name| (name, Rules::default())).into_iter().collect();
        let entries: Vec<_> = schema.iter().map(|(name, rules)| entry(name, rules)).collect();
        store_schema_as_0_7_0(&repo, &entries);
        save(&repo, |tx| {
            for (name, _) in ["M", "N"].iter().zip(indexed).filter(|(_, on)| *on) {
                tx.put_schema(&index(&format!("{name}_u"), name, "u"))?;
            }
            Ok(())
        })
        .expect("schema");
        let mut nodes = Nodes::new();
        for step in steps {
            let mut after = schema.clone();
            after.extend(step.declare.clone());
            let mut wanted = nodes.clone();
            for (key, record) in &step.writes {
                let encoded = key.encode().expect("key");
                match record {
                    Some(record) => wanted.insert(encoded, (key.clone(), record.clone())),
                    None => wanted.remove(&encoded),
                };
            }
            let expected = expected(&schema, &after, &wanted, &step);
            let mut tx = repo.begin_write().expect("begin");
            if let Some((name, rules)) = &step.declare {
                tx.put_schema(&entry(name, rules)).expect("declare");
            }
            for (key, record) in &step.writes {
                match record {
                    Some(record) => tx.put_node(key, record).expect("put"),
                    None => tx.delete_node(key).expect("delete"),
                }
            }
            let saved = if step.unchecked { tx.save_unchecked() } else { tx.save() };
            // `P` is stored with no type for its key, and stays so until a
            // declaration changes it (ADR-0136).
            let untyped = step.declare.as_ref().filter(|(name, rules)| {
                let had = schema.get(name).map(|had| entry(name, had));
                keyed_by_u(name) && rules.u.is_none() && had != Some(entry(name, rules))
            });
            if let Some((name, _)) = untyped {
                let named = matches!(&saved, Err(GraphError::UntypedKey { label, .. }) if label == name);
                prop_assert!(named, "{:?}: {:?}", saved.map(drop), step);
                continue;
            }
            prop_assert_eq!(refused(saved.map(drop)), expected.clone(), "{:?}", step);
            if expected.is_empty() {
                (nodes, schema) = (wanted, after);
            }
            let stored = repo.workspace_snapshot().expect("snapshot").nodes().expect("nodes");
            prop_assert_eq!(stored, nodes.values().cloned().collect::<Vec<_>>());
        }
    }
}

fn import_nodes(
    repo: &Repository,
    nodes: &[(NodeKey, NodeRecord)],
    batch_size: usize,
) -> Result<(), GraphError> {
    let records = nodes.iter().map(|(key, record)| {
        let name = if keyed_by_u(key.label()) { "u" } else { "id" };
        let mut properties = record.properties().clone();
        properties.insert(name.to_owned(), key.key()[0].clone());
        ImportRecord::Node {
            label: key.label().to_owned(),
            labels: record.secondary_labels().to_vec(),
            properties,
        }
    });
    let opts = ImportOptions {
        branch: None,
        message: None,
        provenance: provenance(),
        author: None,
        batch_size: Some(batch_size),
        schema: Vec::new(),
        autodeclare: false,
    };
    import(
        repo,
        &mut VecExtractor::new("test", records.collect()),
        opts,
    )
    .map(drop)
}

fn refused_import(imported: Result<(), GraphError>) -> Vec<ConstraintViolation> {
    match imported {
        Err(GraphError::Import(error)) => match error {
            ImportError::Constraints(found) => found.0,
            other => panic!("{other}"),
        },
        other => refused(other),
    }
}

/// Integers for floats, so that both checks show a shared value alike.
fn whole((key, record): (NodeKey, NodeRecord)) -> (NodeKey, NodeRecord) {
    let whole = |value: &Value| match value {
        Value::Float(f) => Value::Int(*f as i64),
        other => other.clone(),
    };
    let props = record.properties().iter();
    let props = props.map(|(name, v)| (name.clone(), whole(v))).collect();
    let labels = record.secondary_labels().iter().cloned();
    let key = keyed(key.label(), whole(&key.key()[0]));
    (key, NodeRecord::new(labels, props))
}

fn nodes_to_import() -> impl Strategy<Value = Vec<(NodeKey, NodeRecord)>> {
    // `Q` is never declared here.
    let one = write().prop_filter_map("a node of a declared label", |(key, record)| {
        (key.label() != "Q").then_some(whole((key, record?)))
    });
    prop::collection::vec(one, 0..6)
}

proptest! {
    #![proptest_config(acetone_testkit::cases(96))]

    /// An import is refused for what a save of the same nodes is refused for,
    /// however it is cut into batches.
    #[test]
    fn an_import_holds_a_node_to_every_label_it_bears(
        rules in prop::collection::vec(declaration(), 0..4),
        stored in nodes_to_import(),
        source in nodes_to_import(),
        batch_size in 1usize..4,
    ) {
        let (_a, saves) = temp_repo();
        let (_b, imports) = temp_repo();
        let mut schema: Schema =
            ["M", "N", "P"].map(|name| (name, Rules::default())).into_iter().collect();
        for (name, rules) in rules.iter().filter(|(name, _)| *name != "Q") {
            schema.insert(name, Rules { t: None, u: None, ..rules.clone() });
        }
        let schema: Vec<_> = schema.iter().map(|(name, rules)| entry(name, rules)).collect();
        for repo in [&saves, &imports] {
            store_schema_as_0_7_0(repo, &schema);
            let mut tx = repo.begin_write().expect("begin");
            for (key, record) in &stored {
                tx.put_node(key, record).expect("put");
            }
            tx.save_unchecked().expect("unchecked");
            repo.begin_write().expect("begin").commit("c", &[], None).expect("commit");
        }
        let saved = refused(save(&saves, |tx| {
            source.iter().try_for_each(|(key, record)| tx.put_node(key, record))
        }));
        let imported = refused_import(import_nodes(&imports, &source, batch_size));
        prop_assert_eq!(imported, saved);
        let nodes = |repo: &Repository| repo.workspace_snapshot().expect("snapshot").nodes();
        prop_assert_eq!(nodes(&imports).expect("nodes"), nodes(&saves).expect("nodes"));
    }
}

/// The message names a secondary label, since the key shows only the primary.
#[test]
fn a_refusal_names_the_secondary_label() {
    let (_dir, repo) = temp_repo();
    save(&repo, |tx| {
        tx.put_schema(&label(
            "Host",
            "id",
            &[("n", PropertyType::Int)],
            &["n"],
            &[],
        ))?;
        tx.put_schema(&label(
            "Audited",
            "id",
            &[("by", PropertyType::Int)],
            &["at"],
            &[],
        ))
    })
    .expect("schema");
    let put = |of: &[(&str, Value)]| {
        let saved = save(&repo, |tx| {
            tx.put_node(
                &keyed("Host", Value::Int(1)),
                &labelled_record(&["Audited"], of),
            )
        });
        saved.expect_err("refused").to_string()
    };
    let said = put(&[("n", text("x")), ("by", text("x"))]);
    for line in [
        r#"node "Host" [1] property "n" is declared int but holds a string value"#,
        r#"node "Host" [1] is missing required property "at", required by its label "Audited""#,
        r#"node "Host" [1] property "by" is declared int by its label "Audited" but holds a string value"#,
    ] {
        assert!(said.contains(line), "{said}");
    }
    assert!(put(&[]).contains(r#"is missing required property "n""#));
}

/// Two keys declared in one save: `Q`'s names a value that a node of `P`, read
/// before it, holds as a property.
#[test]
fn a_named_key_is_compared_with_every_bearer() {
    for indexed in [false, true] {
        let (_dir, repo) = temp_repo();
        let (p, q) = (keyed("P", Value::Int(5)), keyed("Q", Value::Int(1)));
        save(&repo, |tx| {
            tx.put_schema(&label("N", "id", &[], &[], &["v"]))?;
            if indexed {
                tx.put_schema(&index("n_v", "N", "v"))?;
            }
            tx.put_node(&p, &labelled_record(&["N"], &[("v", Value::Int(1))]))?;
            tx.put_node(&q, &labelled_record(&["N"], &[]))
        })
        .expect("neither key has a name yet");
        let found = refused(save(&repo, |tx| {
            tx.put_schema(&label("P", "u", &[], &[], &[]))?;
            tx.put_schema(&label("Q", "v", &[], &[], &[]))
        }));
        let [ConstraintViolation::Unique { nodes, .. }] = &found[..] else {
            panic!("indexed: {indexed}: {found:?}");
        };
        assert_eq!(nodes, &[p, q]);
    }
}

/// A record may list the primary label among the others: it is still one label.
#[test]
fn a_primary_label_listed_twice_asks_once() {
    let (_dir, repo) = temp_repo();
    save(&repo, |tx| {
        tx.put_schema(&label("Host", "id", &[], &["n"], &[]))
    })
    .expect("schema");
    let found = refused(save(&repo, |tx| {
        tx.put_node(
            &keyed("Host", Value::Int(1)),
            &labelled_record(&["Host"], &[]),
        )
    }));
    assert_eq!(found.len(), 1, "{found:?}");
}

/// An integer becomes a float where the labels agree on one, and stays where
/// any of them wants an integer.
#[test]
fn an_integer_is_stored_as_the_labels_agree() {
    use PropertyType::{Float, Int};
    let (_dir, repo) = temp_repo();
    save(&repo, |tx| {
        tx.put_schema(&label("Host", "id", &[("both", Int)], &[], &[]))?;
        tx.put_schema(&label("Plain", "id", &[], &[], &[]))?;
        tx.put_schema(&label(
            "Rated",
            "k",
            &[("both", Float), ("r", Float), ("id", Float)],
            &[],
            &[],
        ))
    })
    .expect("schema");
    let given = [("both", Value::Int(1)), ("r", Value::Int(2))];
    for (name, both) in [("Host", Value::Int(1)), ("Plain", Value::Float(1.0))] {
        // The key is the primary label's to say, though `Rated` types `id`.
        let key = keyed(name, Value::Int(1));
        save(&repo, |tx| {
            tx.put_node(&key, &labelled_record(&["Rated"], &given))
        })
        .expect("save");
        let stored = repo
            .workspace_snapshot()
            .expect("snapshot")
            .get_node(&key)
            .expect("read");
        let want = labelled_record(&["Rated"], &[("both", both), ("r", Value::Float(2.0))]);
        assert_eq!(stored, Some(want));
    }
    let inexact = labelled_record(&["Rated"], &[("r", Value::Int(i64::MAX))]);
    let error = save(&repo, |tx| {
        tx.put_node(&keyed("Host", Value::Int(2)), &inexact)
    });
    let Err(error @ GraphError::InexactFloat { .. }) = error else {
        panic!("{error:?}");
    };
    let says = r#"node "Host" [2] with the label "Rated": property "r" is declared float"#;
    assert!(error.to_string().contains(says), "{error}");
    let report = acetone_graph::fsck(&repo).expect("fsck");
    assert!(report.findings.is_empty(), "{:?}", report.findings);
}

/// `fsck` names what a secondary label finds wrong in stored data.
#[test]
fn fsck_holds_a_node_to_every_label() {
    let (_dir, repo) = temp_repo();
    save(&repo, |tx| {
        tx.put_node(
            &keyed("Host", Value::Int(1)),
            &labelled_record(&["Audited"], &[("r", Value::Int(1))]),
        )?;
        tx.put_node(
            &keyed("Host", Value::Int(2)),
            &labelled_record(&["Audited"], &[("u", Value::Int(1))]),
        )?;
        tx.put_node(
            &keyed("Disk", Value::Int(1)),
            &labelled_record(&["Audited"], &[("u", Value::Int(1))]),
        )
    })
    .expect("no rules yet");
    let mut tx = repo.begin_write().expect("begin");
    let rules = label(
        "Audited",
        "id",
        &[("r", PropertyType::Float)],
        &["u"],
        &["u"],
    );
    tx.put_schema(&rules).expect("declare");
    tx.save_unchecked().expect("unchecked");
    let report = acetone_graph::fsck(&repo).expect("fsck");
    let said: Vec<String> = report.findings.iter().map(|f| format!("{f:?}")).collect();
    for part in [
        "is missing required property",
        "shared by 2 nodes",
        "is declared float but holds the integer 1",
    ] {
        assert_eq!(
            said.iter().filter(|f| f.contains(part)).count(),
            1,
            "{part}: {said:?}"
        );
    }
    assert_eq!(said.len(), 3, "{said:?}");
}

/// What a merge finds wrong where `ours` and `theirs` were each done to `base`.
fn merged(
    base: impl Fn(&mut Transaction<'_>) -> Result<(), GraphError>,
    ours: impl Fn(&mut Transaction<'_>) -> Result<(), GraphError>,
    theirs: impl Fn(&mut Transaction<'_>) -> Result<(), GraphError>,
) -> Vec<GraphViolation> {
    let (_dir, repo) = temp_repo();
    let commit = |stage: &dyn Fn(&mut Transaction<'_>) -> Result<(), GraphError>| {
        let mut tx = repo.begin_write().expect("begin");
        stage(&mut tx).expect("stage");
        tx.commit("c", &[], None).expect("commit")
    };
    commit(&base);
    diverge(&repo, || commit(&ours), || commit(&theirs));
    let outcome = repo.merge("other", "m").expect("merge");
    let MergeOutcome::Conflicts(found) = outcome else {
        panic!("{outcome:?}");
    };
    found
        .into_iter()
        .map(|conflict| match conflict {
            MergeConflict::Graph(violation) => violation,
            other => panic!("{other:?}"),
        })
        .collect()
}

/// One branch tightens a label and the other writes a node that bears it as a
/// secondary one. Two labels that ask the same of a node make one conflict.
#[test]
fn a_merge_holds_a_node_to_every_label() {
    let int = [("t", PropertyType::Int)];
    let found = merged(
        |tx| {
            tx.put_schema(&label("Host", "id", &[], &[], &[]))?;
            tx.put_schema(&label("Seen", "id", &[], &[], &[]))?;
            tx.put_schema(&label("Audited", "id", &[], &[], &[]))?;
            tx.put_node(
                &keyed("Audited", Value::Int(1)),
                &labelled_record(&[], &[("u", Value::Int(1)), ("a", text("x"))]),
            )
        },
        |tx| {
            tx.put_schema(&label("Seen", "id", &int, &["a"], &[]))?;
            tx.put_schema(&label("Audited", "id", &int, &["a"], &["u"]))
        },
        |tx| {
            let props = [("u", Value::Int(1)), ("t", text("x"))];
            tx.put_node(
                &keyed("Host", Value::Int(7)),
                &labelled_record(&["Audited", "Seen"], &props),
            )
        },
    );
    let host = keyed("Host", Value::Int(7)).encode().expect("key");
    let own = keyed("Audited", Value::Int(1)).encode().expect("key");
    let [
        GraphViolation::MissingRequired {
            node: missing,
            property,
        },
        GraphViolation::WrongType {
            node: mistyped,
            declared: PropertyType::Int,
            ..
        },
        GraphViolation::UniqueViolation { label, nodes, .. },
    ] = &found[..]
    else {
        panic!("{found:?}");
    };
    assert_eq!((missing, property.as_str(), mistyped), (&host, "a", &host));
    assert_eq!(
        (label.as_str(), nodes),
        ("Audited", &vec![own, host.clone()])
    );
}
