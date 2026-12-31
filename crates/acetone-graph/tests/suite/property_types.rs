//! Declared property types enforced at the **transaction** level (ADR-0066),
//! including the case a schema-only transaction used to slip past entirely.
//!
//! A save judges what it *writes*, and also the other direction, moving the
//! declaration onto data that is already there: `Transaction::put_schema` is
//! public, so a check in the CLI would not cover it. Retyping around existing
//! data made a declaration false the moment it landed, and both seek paths
//! decide a raw string probe is exact from the declaration alone.

use crate::common::stored_schema::store_schema_as_0_7_0;
use crate::common::temp_repo;
use acetone_graph::GraphError;
use acetone_graph::constraints::ConstraintViolation;
use acetone_graph::repo::Repository;
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;
use acetone_model::schema::{LabelDef, PropertyType, SchemaEntry};
use std::collections::BTreeMap;

fn only(error: &GraphError) -> Option<&ConstraintViolation> {
    match error {
        GraphError::Constraints(found) if found.0.len() == 1 => found.0.first(),
        _ => None,
    }
}

/// `Blob` keyed by `key`, a string.
fn label(key: &str, mut types: BTreeMap<String, PropertyType>) -> SchemaEntry {
    types.insert(key.to_owned(), PropertyType::String);
    SchemaEntry::Label {
        name: "Blob".into(),
        def: LabelDef::new(vec![key.to_owned()], types, [], []).expect("label"),
    }
}

/// The reachable wrong answer this guards. Two nodes whose key values are
/// distinct when stored (`String` vs `Bytes` encodings) but equal at runtime
/// — a `Bytes` carrier renders to the same hex under `eq3`. Declaring the key
/// `string` afterwards would make a primary-key seek probe only the string
/// encoding, returning one row where a scan returns two: under-selection, on
/// node identity, in a repository built entirely through the public library.
#[test]
fn retyping_a_key_around_existing_data_is_refused() {
    let (_dir, repo) = temp_repo();
    {
        // Only an earlier version declares a key with no type (ADR-0136).
        let untyped = SchemaEntry::Label {
            name: "Blob".into(),
            def: LabelDef::new(vec!["id".into()], BTreeMap::new(), [], []).expect("label"),
        };
        store_schema_as_0_7_0(&repo, &[untyped]);
        let mut txn = repo.begin_write().expect("begin");
        txn.put_node(
            &NodeKey::new("Blob", vec![Value::String("deadbeef".into())]).expect("key"),
            &NodeRecord::new([], BTreeMap::new()),
        )
        .expect("string-keyed");
        txn.put_node(
            &NodeKey::new("Blob", vec![Value::Bytes(vec![0xde, 0xad, 0xbe, 0xef])]).expect("key"),
            &NodeRecord::new([], BTreeMap::new()),
        )
        .expect("bytes-keyed");
        txn.save().expect("save");
    }

    // A schema-only transaction: nothing is staged in the nodes map, so the
    // write-time check sees nothing at all.
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&label(
        "id",
        BTreeMap::from([("id".to_owned(), PropertyType::String)]),
    ))
    .expect("stage schema");
    let err = txn
        .save()
        .expect_err("declaring id:string over a Bytes key must be refused");
    assert!(
        matches!(only(&err), Some(ConstraintViolation::WrongType { property, declared, actual, .. })
            if property == "id" && *declared == PropertyType::String && *actual == PropertyType::Bytes),
        "expected a violation naming the key property, got: {err}"
    );
}

/// The same rule for an ordinary record property.
#[test]
fn retyping_a_record_property_around_existing_data_is_refused() {
    let (_dir, repo) = temp_repo();
    {
        let mut txn = repo.begin_write().expect("begin");
        txn.put_schema(&label("id", BTreeMap::new()))
            .expect("schema");
        txn.put_node(
            &NodeKey::new("Blob", vec![Value::String("a".into())]).expect("key"),
            &NodeRecord::new(
                [],
                BTreeMap::from([("size".to_owned(), Value::String("8".into()))]),
            ),
        )
        .expect("node");
        txn.save().expect("save");
    }
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&label(
        "id",
        BTreeMap::from([("size".to_owned(), PropertyType::Int)]),
    ))
    .expect("stage schema");
    assert!(
        matches!(
            only(&txn.save().expect_err("refused")),
            Some(ConstraintViolation::WrongType { property, .. }) if property == "size"
        ),
        "declaring size:int over a string value must be refused"
    );
}

/// Refusing the *state a transaction is in the middle of repairing* would be
/// a bad rule: a retype and its backfill must be able to land together. Nodes
/// the transaction itself rewrites are the write-time check's business.
#[test]
fn a_retype_and_its_backfill_land_in_one_transaction() {
    let (_dir, repo) = temp_repo();
    let key = NodeKey::new("Blob", vec![Value::String("a".into())]).expect("key");
    {
        let mut txn = repo.begin_write().expect("begin");
        txn.put_schema(&label("id", BTreeMap::new()))
            .expect("schema");
        txn.put_node(
            &key,
            &NodeRecord::new(
                [],
                BTreeMap::from([("size".to_owned(), Value::String("8".into()))]),
            ),
        )
        .expect("node");
        txn.save().expect("save");
    }
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&label(
        "id",
        BTreeMap::from([("size".to_owned(), PropertyType::Int)]),
    ))
    .expect("stage schema");
    txn.put_node(
        &key,
        &NodeRecord::new([], BTreeMap::from([("size".to_owned(), Value::Int(8))])),
    )
    .expect("backfill");
    txn.save()
        .expect("retype plus backfill in one transaction must succeed");

    // And the repaired value is what landed.
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let record = snapshot.get_node(&key).expect("read").expect("present");
    assert_eq!(record.properties().get("size"), Some(&Value::Int(8)));
}

/// Only the properties whose declaration actually changed are re-judged, so
/// an unrelated schema write does not re-litigate settled data — the same
/// responsibility rule the merge path uses.
///
/// What gives this teeth is a **pre-existing** breach, which a single branch
/// can no longer create — so it is reached the way one genuinely remains
/// reachable: a conflicted merge, from three ordinary commits. One branch
/// declares `size: int` over data that conforms (there is none yet); the
/// other adds a string `size` while its own schema is still untyped. The
/// merged workspace carries both.
///
/// Without the `changed` filter, that breach would block an unrelated `zone`
/// declaration — so a repository in this state, or one written before the
/// check existed, could not be maintained at all, only abandoned.
#[test]
fn an_unrelated_schema_change_does_not_re_judge_a_pre_existing_breach() {
    let (_dir, repo) = temp_repo();
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&label("id", BTreeMap::new()))
        .expect("schema");
    let base = txn.commit("untyped", &[], None).expect("commit");

    repo.create_branch("other", Some(&base.to_hex()))
        .expect("branch");
    repo.checkout_branch("other").expect("checkout");
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&label(
        "id",
        BTreeMap::from([("size".to_owned(), PropertyType::Int)]),
    ))
    .expect("schema");
    txn.commit("declare size: int", &[], None).expect("commit");

    repo.checkout_branch("main").expect("checkout");
    let mut txn = repo.begin_write().expect("begin");
    txn.put_node(
        &NodeKey::new("Blob", vec![Value::String("a".into())]).expect("key"),
        &NodeRecord::new(
            [],
            BTreeMap::from([("size".to_owned(), Value::String("8".into()))]),
        ),
    )
    .expect("node");
    txn.commit("string size", &[], None).expect("commit");
    repo.merge("other", "merge").expect("merge");

    // Declaring `zone: string` is satisfied, and unrelated to that breach.
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&label(
        "id",
        BTreeMap::from([
            ("size".to_owned(), PropertyType::Int),
            ("zone".to_owned(), PropertyType::String),
        ]),
    ))
    .expect("stage schema");
    txn.save()
        .expect("a satisfied declaration must not be blocked by an unrelated pre-existing breach");
}

// ─── Relationship property types (acetone-7qw.12) ───────────────────────────
// The edge counterparts of the checks above: declarable-but-inert until this
// unit, so each test pins one of the three enforcement points.

fn rel_type(types: BTreeMap<String, PropertyType>) -> SchemaEntry {
    SchemaEntry::RelType {
        name: "LINKS".into(),
        def: acetone_model::schema::RelTypeDef::new(None, types, []).expect("rel type"),
    }
}

fn seeded_edge_repo() -> (tempfile::TempDir, Repository) {
    let (dir, repo) = temp_repo();
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&label("id", BTreeMap::new()))
        .expect("label");
    txn.put_schema(&rel_type(BTreeMap::new()))
        .expect("rel type");
    for id in ["a", "b"] {
        txn.put_node(
            &NodeKey::new("Blob", vec![Value::String(id.into())]).expect("key"),
            &NodeRecord::new([], BTreeMap::new()),
        )
        .expect("node");
    }
    txn.save().expect("seed");
    (dir, repo)
}

fn edge_key() -> acetone_model::graph_keys::EdgeKey {
    acetone_model::graph_keys::EdgeKey::new(
        NodeKey::new("Blob", vec![Value::String("a".into())]).expect("key"),
        "LINKS",
        NodeKey::new("Blob", vec![Value::String("b".into())]).expect("key"),
        Value::Null,
    )
    .expect("edge key")
}

/// Write-time chokepoint: a staged edge record contradicting the declared
/// relationship property type is refused at save, whatever wrote it.
#[test]
fn a_wrongly_typed_edge_property_is_refused_at_save() {
    let (_dir, repo) = seeded_edge_repo();
    {
        let mut txn = repo.begin_write().expect("begin");
        txn.put_schema(&rel_type(BTreeMap::from([(
            "weight".to_owned(),
            PropertyType::Int,
        )])))
        .expect("retype");
        txn.save().expect("no edges yet: retype lands clean");
    }
    let mut txn = repo.begin_write().expect("begin");
    txn.put_edge(
        &edge_key(),
        &acetone_model::records::EdgeRecord::new(BTreeMap::from([(
            "weight".to_owned(),
            Value::String("heavy".into()),
        )])),
    )
    .expect("stage edge");
    let err = txn
        .save()
        .expect_err("a string where int is declared must be refused");
    assert!(
        matches!(only(&err), Some(ConstraintViolation::RelWrongType { property, declared, actual, .. })
            if property == "weight" && *declared == PropertyType::Int && *actual == PropertyType::String),
        "expected the edge chokepoint to refuse, got: {err}"
    );
}

/// Declare-time backfill: retyping a relationship property around existing
/// edges is refused — and the retype-plus-rewrite-in-one-transaction path
/// still lands, exactly as for labels.
#[test]
fn retyping_a_rel_property_around_existing_edges_is_refused() {
    let (_dir, repo) = seeded_edge_repo();
    {
        let mut txn = repo.begin_write().expect("begin");
        txn.put_edge(
            &edge_key(),
            &acetone_model::records::EdgeRecord::new(BTreeMap::from([(
                "weight".to_owned(),
                Value::String("heavy".into()),
            )])),
        )
        .expect("edge under no declaration");
        txn.save().expect("save");
    }
    // Schema-only transaction: must be refused by the edge backfill.
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&rel_type(BTreeMap::from([(
        "weight".to_owned(),
        PropertyType::Int,
    )])))
    .expect("stage retype");
    let err = txn
        .save()
        .expect_err("declaring weight:int over a string-valued edge must refuse");
    assert!(
        matches!(only(&err), Some(ConstraintViolation::RelWrongType { property, .. }) if property == "weight"),
        "expected the edge backfill to refuse, got: {err}"
    );
    // Retype AND repair in one transaction: allowed (the touched-edge skip).
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&rel_type(BTreeMap::from([(
        "weight".to_owned(),
        PropertyType::Int,
    )])))
    .expect("stage retype");
    txn.put_edge(
        &edge_key(),
        &acetone_model::records::EdgeRecord::new(BTreeMap::from([(
            "weight".to_owned(),
            Value::Int(9),
        )])),
    )
    .expect("stage repair");
    txn.save()
        .expect("a retype and its backfill may land in one transaction");
}

/// PR #243 review blocker 1(a): a discriminator-named property is judged
/// in BOTH positions — the record value is what a reader sees, so a
/// wrong-typed record value must refuse even though the canonical
/// discriminator lives in the edge key.
#[test]
fn a_disc_named_record_property_is_checked_in_both_positions() {
    let (_dir, repo) = temp_repo();
    {
        let mut txn = repo.begin_write().expect("begin");
        txn.put_schema(&label("id", BTreeMap::new()))
            .expect("label");
        txn.put_schema(&SchemaEntry::RelType {
            name: "LINKS".into(),
            def: acetone_model::schema::RelTypeDef::new(
                Some("seq".to_owned()),
                BTreeMap::from([("seq".to_owned(), PropertyType::Int)]),
                [],
            )
            .expect("rel type"),
        })
        .expect("rel schema");
        for id in ["a", "b"] {
            txn.put_node(
                &NodeKey::new("Blob", vec![Value::String(id.into())]).expect("key"),
                &NodeRecord::new([], BTreeMap::new()),
            )
            .expect("node");
        }
        txn.save().expect("seed");
    }
    let key = acetone_model::graph_keys::EdgeKey::new(
        NodeKey::new("Blob", vec![Value::String("a".into())]).expect("key"),
        "LINKS",
        NodeKey::new("Blob", vec![Value::String("b".into())]).expect("key"),
        Value::Int(1), // key-position disc conforms
    )
    .expect("edge key");
    let mut txn = repo.begin_write().expect("begin");
    txn.put_edge(
        &key,
        &acetone_model::records::EdgeRecord::new(BTreeMap::from([(
            "seq".to_owned(),
            Value::String("not-an-int".into()),
        )])),
    )
    .expect("stage");
    let err = txn
        .save()
        .expect_err("a wrong-typed RECORD value under the disc's name must refuse");
    assert!(
        matches!(only(&err), Some(ConstraintViolation::RelWrongType { property, .. })
            if property == "seq"),
        "expected the record-position check, got: {err}"
    );
}

/// PR #243 review blocker 1(b): changing a relationship type's
/// discriminator while edges of that type exist is refused — including
/// the wipe (`Some` → `None`) that a definition-replacing redeclare
/// performs. An edge kept from before the change refuses it (the
/// discriminator is key-positional); deleting every such edge in the same
/// transaction lands (acetone-d5is.9, see
/// `declaring_a_discriminator_while_replacing_the_stored_edges_lands`).
#[test]
fn changing_a_discriminator_over_existing_edges_is_refused() {
    let (_dir, repo) = seeded_edge_repo();
    {
        // Give LINKS a discriminator and an edge under it.
        let mut txn = repo.begin_write().expect("begin");
        txn.put_schema(&SchemaEntry::RelType {
            name: "LINKS".into(),
            def: acetone_model::schema::RelTypeDef::new(
                Some("seq".to_owned()),
                BTreeMap::new(),
                [],
            )
            .expect("rel type"),
        })
        .expect("redeclare with disc");
        txn.put_edge(
            &acetone_model::graph_keys::EdgeKey::new(
                NodeKey::new("Blob", vec![Value::String("a".into())]).expect("key"),
                "LINKS",
                NodeKey::new("Blob", vec![Value::String("b".into())]).expect("key"),
                Value::Int(1),
            )
            .expect("edge key"),
            &acetone_model::records::EdgeRecord::new(BTreeMap::new()),
        )
        .expect("edge");
        txn.save().expect("seed disc'd edge");
    }
    // The wipe a types-only redeclare performs must refuse.
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&rel_type(BTreeMap::from([(
        "weight".to_owned(),
        PropertyType::Int,
    )])))
    .expect("stage disc-wiping redeclare");
    let err = txn
        .save()
        .expect_err("dropping the discriminator over existing edges must refuse");
    assert!(
        matches!(err, GraphError::RelDiscriminatorChanged { ref rtype } if rtype == "LINKS"),
        "expected RelDiscriminatorChanged, got: {err}"
    );
}

/// PR #243 review minor 10: the delete-and-repair allowance — a violating
/// edge deleted in the same transaction as the retype must not refuse
/// (mirrors the label rule's delete case).
#[test]
fn deleting_the_violating_edge_in_the_retype_transaction_lands() {
    let (_dir, repo) = seeded_edge_repo();
    {
        let mut txn = repo.begin_write().expect("begin");
        txn.put_edge(
            &edge_key(),
            &acetone_model::records::EdgeRecord::new(BTreeMap::from([(
                "weight".to_owned(),
                Value::String("heavy".into()),
            )])),
        )
        .expect("edge under no declaration");
        txn.save().expect("save");
    }
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&rel_type(BTreeMap::from([(
        "weight".to_owned(),
        PropertyType::Int,
    )])))
    .expect("stage retype");
    txn.delete_edge(&edge_key()).expect("stage delete");
    txn.save()
        .expect("a retype and the violating edge's deletion may land together");
}

fn loose_rel(disc: Option<&str>) -> SchemaEntry {
    SchemaEntry::RelType {
        name: "LOOSE".into(),
        def: acetone_model::schema::RelTypeDef::new(disc.map(str::to_owned), BTreeMap::new(), [])
            .expect("rel type"),
    }
}

fn loose_edge() -> acetone_model::graph_keys::EdgeKey {
    acetone_model::graph_keys::EdgeKey::new(
        NodeKey::new("Blob", vec![Value::String("a".into())]).expect("key"),
        "LOOSE",
        NodeKey::new("Blob", vec![Value::String("b".into())]).expect("key"),
        Value::Null,
    )
    .expect("edge key")
}

/// `seeded_edge_repo` plus one edge of the undeclared type `LOOSE`.
fn repo_with_an_undeclared_edge() -> (tempfile::TempDir, Repository) {
    let (dir, repo) = seeded_edge_repo();
    let mut txn = repo.begin_write().expect("begin");
    txn.put_edge(
        &loose_edge(),
        &acetone_model::records::EdgeRecord::new(BTreeMap::new()),
    )
    .expect("edge");
    txn.save().expect("seed undeclared edge");
    (dir, repo)
}

/// acetone-d5is.9 (1): a type NEW to the schema declared with a
/// discriminator over edges already stored under it is a discriminator
/// change — an absent entry declares none (ADR-0082's provenance rule, at
/// declare time). Without the check the stored `Null`-keyed edge would sit
/// under a declaration it was never written for.
#[test]
fn declaring_a_new_type_with_a_discriminator_over_stored_edges_is_refused() {
    let (_dir, repo) = repo_with_an_undeclared_edge();
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&loose_rel(Some("seq")))
        .expect("stage declaration");
    let err = txn
        .save()
        .expect_err("declaring a discriminator over stored edges must refuse");
    assert!(
        matches!(err, GraphError::RelDiscriminatorChanged { ref rtype } if rtype == "LOOSE"),
        "expected RelDiscriminatorChanged, got: {err}"
    );

    // Declaring it WITHOUT a discriminator is no change and lands.
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&loose_rel(None)).expect("stage");
    txn.save()
        .expect("a disc-less declaration over stored edges lands");
}

/// The provenance rule's other half: edges the declaring transaction
/// deletes are gone, and edges it writes are written under the new
/// declaration, so neither refuses.
#[test]
fn declaring_a_discriminator_while_replacing_the_stored_edges_lands() {
    let (_dir, repo) = repo_with_an_undeclared_edge();
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&loose_rel(Some("seq")))
        .expect("stage declaration");
    txn.delete_edge(&loose_edge()).expect("stage delete");
    txn.put_edge(
        &acetone_model::graph_keys::EdgeKey::new(
            NodeKey::new("Blob", vec![Value::String("a".into())]).expect("key"),
            "LOOSE",
            NodeKey::new("Blob", vec![Value::String("b".into())]).expect("key"),
            Value::Int(1),
        )
        .expect("edge key"),
        &acetone_model::records::EdgeRecord::new(BTreeMap::new()),
    )
    .expect("stage replacement");
    txn.save()
        .expect("a declaration and the replacement of the stored edges land together");
}

/// acetone-d5is.9 (2): removing a relationship-type entry is judged the
/// same way. The only path that removes one, `rename_rel_type`, moves the
/// entry and every edge of the type together, so it still lands for a
/// discriminated type: no edge written under the old entry survives.
#[test]
fn renaming_a_discriminated_type_with_edges_still_lands() {
    let (_dir, repo) = seeded_edge_repo();
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&loose_rel(Some("seq"))).expect("declare");
    txn.put_edge(
        &acetone_model::graph_keys::EdgeKey::new(
            NodeKey::new("Blob", vec![Value::String("a".into())]).expect("key"),
            "LOOSE",
            NodeKey::new("Blob", vec![Value::String("b".into())]).expect("key"),
            Value::Int(1),
        )
        .expect("edge key"),
        &acetone_model::records::EdgeRecord::new(BTreeMap::new()),
    )
    .expect("edge");
    txn.commit("seed", &[], None).expect("commit");

    repo.rename_rel_type(
        "LOOSE",
        "TIGHT",
        acetone_graph::repo::RenamePolicy::Refuse,
        "rename",
    )
    .expect("a rename moves the entry and its edges together");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let edges = snapshot.edges().expect("edges");
    assert!(edges.iter().any(|(e, _)| e.rtype() == "TIGHT"));
    assert!(edges.iter().all(|(e, _)| e.rtype() != "LOOSE"));
}
