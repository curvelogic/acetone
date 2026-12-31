//! The size limits on keys and values (ADR-0137): what is refused, by each path
//! that writes, and that larger entries stored before stay readable.

use acetone_graph::merge::MergeOutcome;
use acetone_graph::migrate::{Rechunk, rewrite_history};
use acetone_graph::repo::{RenamePolicy, Repository, ResolveSide};
use acetone_graph::{GraphError, LargeEntry, TooLarge};
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_model::{MAX_ENTRY_KEY_BYTES as KEY, MAX_ENTRY_VALUE_BYTES as VALUE, Value};

use crate::common::stored::store_as_0_7_0;
use crate::common::*;

const MIB: usize = 1024 * 1024;

fn long(bytes: usize) -> Value {
    Value::String("x".repeat(bytes))
}

fn doc(id: &str) -> NodeKey {
    named_node("Doc", id)
}

fn cites(from: &str, to: &str, by: Value) -> EdgeKey {
    EdgeKey::new(doc(from), "CITES", doc(to), by).expect("edge key")
}

fn doc_label() -> SchemaEntry {
    let types = [("id".to_owned(), PropertyType::String)].into();
    SchemaEntry::Label {
        name: "Doc".into(),
        def: LabelDef::new(vec!["id".into()], types, [], []).expect("label"),
    }
}

fn index(name: &str, properties: &[&str]) -> SchemaEntry {
    let properties = properties.iter().map(|p| (*p).to_owned()).collect();
    SchemaEntry::Index {
        name: name.into(),
        def: IndexDef::new("Doc", properties).expect("index"),
    }
}

/// `Doc` is keyed by `id`, `CITES` told apart by `by`, and `title` indexed.
/// `a` and `b` are committed.
fn repo() -> (tempfile::TempDir, Repository) {
    let (dir, repo) = temp_repo();
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&doc_label()).expect("label");
    tx.put_schema(&SchemaEntry::RelType {
        name: "CITES".into(),
        def: RelTypeDef::new(Some("by".into()), Default::default(), []).expect("type"),
    })
    .expect("type");
    tx.put_schema(&index("titles", &["title"])).expect("index");
    for id in ["a", "b"] {
        tx.put_node(&doc(id), &record(&[])).expect("put");
    }
    tx.commit("start", &[], None).expect("commit");
    (dir, repo)
}

/// The longest text for which `size` is within `limit`.
fn longest(limit: usize, size: impl Fn(&str) -> usize) -> String {
    let (mut fits, mut over) = (0, limit + 1);
    while over - fits > 1 {
        let middle = fits + (over - fits) / 2;
        if size(&"x".repeat(middle)) <= limit {
            fits = middle;
        } else {
            over = middle;
        }
    }
    "x".repeat(fits)
}

fn body(text: &str) -> NodeRecord {
    record(&[("body", Value::String(text.into())), ("n", Value::Int(1))])
}

#[track_caller]
fn refused<T: std::fmt::Debug>(result: Result<T, GraphError>) -> TooLarge {
    match result {
        Err(GraphError::TooLarge(refusal)) => *refusal,
        other => panic!("not refused for its size: {other:?}"),
    }
}

/// Save what `stage` stages, which must be refused, leaving the graph as it was.
#[track_caller]
fn refused_save(
    repo: &Repository,
    stage: impl FnOnce(&mut acetone_graph::Transaction<'_>),
) -> TooLarge {
    let before = workspace_manifest(repo);
    let mut tx = repo.begin_write().expect("begin");
    stage(&mut tx);
    let refusal = refused(tx.save());
    assert_eq!(workspace_manifest(repo), before);
    refusal
}

#[track_caller]
fn save(repo: &Repository, stage: impl FnOnce(&mut acetone_graph::Transaction<'_>)) {
    let mut tx = repo.begin_write().expect("begin");
    stage(&mut tx);
    tx.save().expect("save");
}

#[track_caller]
fn commit(repo: &Repository, id: &str, record: &NodeRecord) {
    let mut tx = repo.begin_write().expect("begin");
    tx.put_node(&doc(id), record).expect("put");
    tx.commit("change", &[], None).expect("commit");
}

#[test]
fn two_entries_at_both_limits_are_stored_side_by_side() {
    let (_dir, repo) = repo();
    let text = longest(VALUE, |s| body(s).encode().expect("record").len());
    let large = body(&text);
    assert_eq!(large.encode().expect("record").len(), VALUE, "at the limit");
    // Each as long as the other, and next to it.
    let id = longest(KEY, |s| doc(s).encode().expect("key").len());
    let ids = ["y", "z"].map(|end| format!("{}{end}", &id[1..]));
    save(&repo, |tx| {
        for id in &ids {
            tx.put_node(&doc(id), &large).expect("put");
        }
    });
    let mut tx = repo.begin_write().expect("begin");
    for id in &ids {
        // The key of a relationship holds two node keys, so one of these is short.
        let key = cites("a", "b", Value::String(id[KEY / 8..].into()));
        let edge = EdgeRecord::new(props(&[("body", long(VALUE - 64))]));
        tx.put_edge(&key, &edge).expect("put edge");
    }
    tx.commit("at the limit", &[], None).expect("commit");
    let repo = Repository::open(repo.store().common_dir()).expect("open");
    let snapshot = repo.snapshot("main").expect("snapshot");
    for id in &ids {
        assert_eq!(
            snapshot.get_node(&doc(id)).expect("get"),
            Some(large.clone())
        );
    }
    assert_eq!(snapshot.edges().expect("edges").len(), 2);
    assert_sound(&repo);

    // One more byte in the value, and one more step in the key.
    let refusal = refused_save(&repo, |tx| {
        tx.put_node(&doc("a"), &body(&format!("{text}x")))
            .expect("put");
    });
    assert_eq!((refusal.size, refusal.limit), (VALUE + 1, VALUE));
    assert_eq!(refusal.entry, LargeEntry::Node(doc("a")));
    assert_eq!(refusal.property.as_deref(), Some("body"));
    let over = doc(&format!("{id}x"));
    let refusal = refused_save(&repo, |tx| tx.put_node(&over, &record(&[])).expect("put"));
    assert_eq!(refusal.size, over.encode().expect("key").len());
    assert_eq!(refusal.limit, KEY);
    assert_eq!(refusal.entry, LargeEntry::NodeKey(over));
    assert_eq!(refusal.property.as_deref(), Some("id"));
}

#[test]
fn every_kind_of_entry_is_limited_and_its_property_named() {
    let (_dir, repo) = repo();
    let named = |refusal: &TooLarge| refusal.property.clone().unwrap_or_default();

    // A relationship's properties.
    let refusal = refused_save(&repo, |tx| {
        let record = EdgeRecord::new(props(&[("n", Value::Int(1)), ("why", long(VALUE))]));
        tx.put_edge(&cites("a", "b", Value::Int(1)), &record)
            .expect("put");
    });
    assert_eq!(
        refusal.entry,
        LargeEntry::Relationship(cites("a", "b", Value::Int(1)))
    );
    assert_eq!(named(&refusal), "why");

    // Its key: by its discriminator, and by two nodes that are each within the
    // limit.
    let key = cites("a", "b", long(KEY));
    let refusal = refused_save(&repo, |tx| {
        tx.put_edge(&key, &EdgeRecord::new(props(&[])))
            .expect("put");
    });
    assert_eq!(refusal.entry, LargeEntry::RelationshipKey(key));
    assert_eq!(named(&refusal), "by");
    let half = "h".repeat(KEY / 2);
    save(&repo, |tx| {
        tx.put_node(&doc(&half), &record(&[])).expect("put")
    });
    let refusal = refused_save(&repo, |tx| {
        let key = cites(&half, &half, Value::Int(1));
        tx.put_edge(&key, &EdgeRecord::new(props(&[])))
            .expect("put");
    });
    assert_eq!(named(&refusal), "id");

    // An index entry, though the record is within its limit.
    let title = record(&[("title", long(KEY))]);
    let refusal = refused_save(&repo, |tx| tx.put_node(&doc("a"), &title).expect("put"));
    let entry = LargeEntry::IndexEntry {
        index: "titles".into(),
        node: doc("a"),
    };
    assert_eq!(refusal.entry, entry);
    assert_eq!((named(&refusal).as_str(), refusal.limit), ("title", KEY));
    // An index declared over one stored already.
    let summary = record(&[("summary", long(KEY))]);
    save(&repo, |tx| tx.put_node(&doc("a"), &summary).expect("put"));
    let refusal = refused_save(&repo, |tx| {
        tx.put_schema(&index("summaries", &["summary"]))
            .expect("index");
    });
    assert_eq!(named(&refusal), "summary");

    // Labels count with the properties.
    let label = "L".repeat(VALUE);
    let refusal = refused_save(&repo, |tx| {
        let record = labelled_record(&[&label], &[("n", Value::Int(1))]);
        tx.put_node(&doc("a"), &record).expect("put");
    });
    assert_eq!(refusal.property, None);

    // The entry that lists the node under a label holds the label and the key.
    let refusal = refused_save(&repo, |tx| {
        let record = labelled_record(&[&half, "short"], &[]);
        tx.put_node(&doc(&half), &record).expect("put");
    });
    let entry = LargeEntry::SecondaryLabel {
        label: half.clone(),
        node: doc(&half),
    };
    assert_eq!((&refusal.entry, refusal.limit), (&entry, KEY));
    let message = refusal.to_string();
    assert!(message.starts_with("secondary label \"hhhh"), "{message}");
    assert!(message.len() < 500, "{message}");

    // A declaration, and its name.
    let name = "T".repeat(KEY);
    let refusal = refused_save(&repo, |tx| {
        let def = RelTypeDef::new(None, Default::default(), []).expect("type");
        let name = name.clone();
        tx.put_schema(&SchemaEntry::RelType { name, def })
            .expect("type");
    });
    assert_eq!(refusal.entry, LargeEntry::DeclaredName(name));
    let refusal = refused_save(&repo, |tx| {
        tx.put_schema(&index("long", &[&"p".repeat(VALUE)]))
            .expect("index");
    });
    assert_eq!(refusal.entry, LargeEntry::Declaration("long".into()));
}

/// The message is short however long the key, and says what to do about it.
#[test]
fn a_refusal_is_short_and_names_the_property() {
    let (_dir, repo) = repo();
    let refusal = refused_save(&repo, |tx| {
        tx.put_node(
            &doc("a"),
            &record(&[("body", long(VALUE)), ("n", Value::Int(1))]),
        )
        .expect("put");
    });
    assert_eq!(
        refusal.to_string(),
        "node \"Doc\" [\"a\"] is too large to store: its labels and properties together take \
         8388624 bytes, and the limit is 8388608 (8 MiB). The largest part is property \"body\""
    );
    let refusal = refused_save(&repo, |tx| {
        tx.put_node(&doc(&"\u{1b}é".repeat(KEY)), &record(&[]))
            .expect("put");
    });
    let message = refusal.to_string();
    assert!(message.len() < 400, "{message}");
    assert!(!message.contains('\u{1b}'), "{message}");
    assert!(
        message.ends_with("The largest part is property \"id\""),
        "{message}"
    );
}

/// Only what a save leaves counts.
#[test]
fn a_large_write_that_a_later_one_replaces_is_not_refused() {
    let (_dir, repo) = repo();
    save(&repo, |tx| {
        tx.put_node(&doc("a"), &record(&[("body", long(VALUE))]))
            .expect("put");
        tx.put_node(&doc("a"), &record(&[])).expect("put");
        tx.put_node(&doc("c"), &record(&[("body", long(VALUE))]))
            .expect("put");
        tx.delete_node(&doc("c")).expect("delete");
    });
}

#[track_caller]
fn migrate(repo: &Repository) {
    let params = workspace_manifest(repo).chunk_params;
    rewrite_history(repo, &Rechunk::new(params)).expect("migrate");
}

/// `large` is over the limit, with a key that is too, a relationship and an
/// index entry: as an earlier version stored them.
fn repo_with_large() -> (tempfile::TempDir, Repository, NodeKey, NodeRecord) {
    let (dir, repo) = repo();
    let large = doc(&"k".repeat(KEY));
    let stored = record(&[("body", long(VALUE)), ("title", long(KEY))]);
    let edge = EdgeKey::new(large.clone(), "CITES", doc("a"), Value::Int(1)).expect("edge key");
    let why = w_record(1);
    store_as_0_7_0(&repo, &[(large.clone(), stored.clone())], &[(edge, why)]);
    // Neither has a limit. The first adds the index entry, to that commit too.
    migrate(&repo);
    let tx = repo.begin_write().expect("begin");
    tx.reindex().expect("reindex");
    (dir, repo, large, stored)
}

#[test]
fn larger_entries_stored_before_can_be_read_copied_and_mended() {
    let (_dir, repo, large, stored) = repo_with_large();
    let read = |refspec: &str| {
        let snapshot = repo.snapshot(refspec).expect("snapshot");
        snapshot.get_node(&large).expect("get")
    };
    assert_eq!(read("main"), Some(stored.clone()));

    // Other writes go on, beside it and of the same value.
    commit(&repo, "a", &int_record(&[("n", 1)]));
    save(&repo, |tx| tx.put_node(&large, &stored).expect("put"));

    // A merge takes it as it is, from either side.
    diverge(
        &repo,
        || commit(&repo, "b", &int_record(&[("n", 1)])),
        || {
            commit(&repo, "a", &int_record(&[("n", 2)]));
            let mut tx = repo.begin_write().expect("begin");
            tx.delete_node(&doc("b")).expect("delete");
            tx.put_node(&doc("b"), &int_record(&[("m", 1)]))
                .expect("put");
            tx.commit("theirs", &[], None).expect("commit");
        },
    );
    repo.merge("other", "merge").expect("merge");
    assert_eq!(read("main"), Some(stored.clone()));

    // Changing it is a new write of all of it, unless that makes it small.
    // Its key and its index entry stay as they are.
    let mut changed = stored.properties().clone();
    changed.insert("n".into(), Value::Int(1));
    let changed = NodeRecord::new([], changed);
    let refusal = refused_save(&repo, |tx| tx.put_node(&large, &changed).expect("put"));
    assert_eq!(refusal.property.as_deref(), Some("body"));
    let mended = record(&[("n", Value::Int(1)), ("title", long(KEY))]);
    commit(&repo, "a", &record(&[]));
    save(&repo, |tx| tx.put_node(&large, &mended).expect("put"));
    // Moving its relationship to another key writes it anew.
    let tx = repo.begin_write().expect("begin");
    tx.commit("mended", &[], None).expect("commit");
    let refusal = refused(repo.rename_rel_type("CITES", "NAMES", RenamePolicy::Refuse, "rename"));
    assert!(
        matches!(refusal.entry, LargeEntry::RelationshipKey(_)),
        "{refusal}"
    );
    assert_sound(&repo);
}

/// A label that takes a node's entry in the map of secondary labels to the limit
/// is stored, and one byte more is refused, unless the node bore it before.
#[test]
fn a_secondary_label_is_limited_with_the_nodes_key() {
    let (_dir, repo) = repo();
    let key = doc(&"k".repeat(KEY / 2));
    let size = |label: &str| {
        let entry = acetone_model::graph_keys::LabelEntry::new(label, key.clone());
        entry.encode().expect("entry").len()
    };
    let fits = longest(KEY, size);
    let over = format!("{fits}x");
    let labelled = |label: &str, n| labelled_record(&[label], &[("n", Value::Int(n))]);
    save(&repo, |tx| {
        tx.put_node(&key, &labelled(&fits, 1)).expect("put");
    });
    assert_sound(&repo);
    let refusal = refused_save(&repo, |tx| {
        tx.put_node(&key, &labelled(&over, 1)).expect("put");
    });
    assert_eq!(refusal.size, size(&over));
    // Only what the save leaves counts.
    save(&repo, |tx| {
        tx.put_node(&key, &labelled(&over, 1)).expect("put");
        tx.put_node(&key, &labelled(&fits, 2)).expect("put");
    });

    // An empty label takes ten bytes, under a key that leaves one fewer.
    let leaves_nine = (0..9)
        .map(|n| {
            let values = |id: &str| {
                [
                    vec![Value::String(id.to_owned())],
                    vec![Value::Bool(true); n],
                ]
                .concat()
            };
            let key = |id: &str| NodeKey::new("Free", values(id)).expect("key");
            let size = |id: &str| key(id).encode().expect("key").len();
            let key = key(&longest(KEY - 9, size));
            (key.encode().expect("key").len(), key)
        })
        .find(|(size, _)| *size == KEY - 9);
    let (_, key_of_free) = leaves_nine.expect("a key of that size");
    let refusal = refused_save(&repo, |tx| {
        tx.put_node(&key_of_free, &labelled_record(&[""], &[]))
            .expect("put");
    });
    assert_eq!(refusal.size, KEY + 1);

    // As an earlier version stored it, the label stays through other writes,
    // merges and a migration.
    let edges = [];
    store_as_0_7_0(&repo, &[(key.clone(), labelled(&over, 3))], &edges);
    migrate(&repo);
    assert_sound(&repo);
    save(&repo, |tx| {
        tx.put_node(&key, &labelled(&over, 4)).expect("put");
    });
    commit(&repo, "a", &int_record(&[("n", 1)]));
    diverge(
        &repo,
        || {
            let mut tx = repo.begin_write().expect("begin");
            tx.put_node(&key, &labelled(&fits, 5)).expect("put");
            tx.commit("ours", &[], None).expect("commit");
        },
        || {
            let mut tx = repo.begin_write().expect("begin");
            tx.put_node(&key, &labelled(&over, 6)).expect("put");
            tx.commit("theirs", &[], None).expect("commit");
        },
    );
    // Only the other side has it now, and its record is taken.
    let outcome = repo.merge("other", "merge").expect("merge");
    assert!(matches!(outcome, MergeOutcome::Conflicts(_)));
    repo.resolve_all(ResolveSide::Theirs).expect("resolve");
    save(&repo, |tx| {
        tx.put_node(&key, &labelled(&over, 7)).expect("put");
    });
    let tx = repo.begin_write().expect("begin");
    tx.commit("merged", &[], None).expect("commit");
    assert_sound(&repo);
}

/// Taking a side writes what that side stored.
#[test]
fn a_side_of_a_conflict_is_taken_whatever_its_size() {
    for side in [ResolveSide::Ours, ResolveSide::Theirs] {
        let (_dir, repo) = repo();
        let as_stored = |fill: &str| record(&[("body", Value::String(fill.repeat(VALUE)))]);
        diverge(
            &repo,
            || store_as_0_7_0(&repo, &[(doc("a"), as_stored("o"))], &[]),
            || store_as_0_7_0(&repo, &[(doc("a"), as_stored("t"))], &[]),
        );
        repo.merge("other", "merge").expect("merge");
        assert_eq!(repo.resolve_all(side).expect("resolve"), 1);
        let fill = match side {
            ResolveSide::Ours => "o",
            ResolveSide::Theirs => "t",
        };
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        assert_eq!(
            snapshot.get_node(&doc("a")).expect("get"),
            Some(as_stored(fill))
        );
    }
}

#[test]
fn a_merge_refuses_a_record_that_is_too_large_once_merged() {
    let (_dir, repo) = repo();
    let part = |name: &str| record(&[(name, long(5 * MIB))]);
    diverge(
        &repo,
        || commit(&repo, "a", &part("ours")),
        || commit(&repo, "a", &record(&[("theirs", long(5 * MIB + 1))])),
    );
    let before = workspace_manifest(&repo);
    for (here, there) in [("main", "other"), ("other", "main")] {
        repo.checkout_branch(here).expect("checkout");
        let refusal = refused(repo.merge(there, "merge"));
        assert_eq!(refusal.entry, LargeEntry::Node(doc("a")));
        assert_eq!(refusal.property.as_deref(), Some("theirs"));
        assert!(refusal.size > 10 * MIB, "{}", refusal.size);
        assert_eq!(repo.merge_head().expect("merge head"), None);
    }
    repo.checkout_branch("main").expect("checkout");
    assert_eq!(workspace_manifest(&repo), before);
    // Shortening it on one branch lets the merge through.
    commit(&repo, "a", &record(&[("ours", long(MIB))]));
    repo.merge("other", "merge").expect("merge");
    assert_sound(&repo);
}

/// Each branch gave a small property another value, in a node that was too large
/// before either.
#[test]
fn a_conflict_on_a_node_that_was_too_large_before_can_be_resolved() {
    let (_dir, repo) = repo();
    let as_stored = |n: i64| record(&[("body", long(VALUE)), ("n", Value::Int(n))]);
    store_as_0_7_0(&repo, &[(doc("a"), as_stored(0))], &[]);
    diverge(
        &repo,
        || store_as_0_7_0(&repo, &[(doc("a"), as_stored(1))], &[]),
        || store_as_0_7_0(&repo, &[(doc("a"), as_stored(2))], &[]),
    );
    repo.merge("other", "merge").expect("merge");
    assert_eq!(repo.conflicts().expect("conflicts").len(), 1);
    assert_eq!(repo.resolve_all(ResolveSide::Theirs).expect("resolve"), 1);
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    assert_eq!(
        snapshot.get_node(&doc("a")).expect("get"),
        Some(as_stored(2))
    );
}

/// Taking a side leaves what the merge took from the other, so the node is like
/// neither. It is no larger than the larger of them.
#[test]
fn a_side_is_taken_beside_the_others_change_to_a_node_that_was_too_large() {
    let as_stored = |m: i64, n: i64| {
        record(&[
            ("body", long(VALUE)),
            ("m", Value::Int(m)),
            ("n", Value::Int(n)),
        ])
    };
    // Taking theirs keeps our `m`, and the node is as large as ours was: 500
    // takes two bytes more than 0.
    for (side, m, n) in [(ResolveSide::Ours, 500, 1), (ResolveSide::Theirs, 500, 2)] {
        let (_dir, repo) = repo();
        store_as_0_7_0(&repo, &[(doc("a"), as_stored(0, 0))], &[]);
        diverge(
            &repo,
            || store_as_0_7_0(&repo, &[(doc("a"), as_stored(500, 1))], &[]),
            || store_as_0_7_0(&repo, &[(doc("a"), as_stored(0, 2))], &[]),
        );
        repo.merge("other", "merge").expect("merge");
        assert_eq!(repo.resolve_all(side).expect("resolve"), 1);
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        let node = snapshot.get_node(&doc("a")).expect("get");
        assert_eq!(node, Some(as_stored(m, n)));
    }
}

/// Only taking a side has a merge's rule. Another write, of the same size too,
/// must bring the node within the limit.
#[test]
fn a_change_to_a_node_that_was_too_large_is_refused_during_a_merge() {
    let (_dir, repo) = repo();
    let as_stored = |n: i64| record(&[("body", long(VALUE)), ("n", Value::Int(n))]);
    diverge(
        &repo,
        || store_as_0_7_0(&repo, &[(doc("a"), as_stored(1))], &[]),
        || store_as_0_7_0(&repo, &[(doc("a"), as_stored(2))], &[]),
    );
    repo.merge("other", "merge").expect("merge");
    let refusal = refused_save(&repo, |tx| {
        tx.put_node(&doc("a"), &as_stored(3)).expect("put");
    });
    assert_eq!(refusal.property.as_deref(), Some("body"));

    // Written again within the limit, it is stored and the conflict is over.
    let shorter = record(&[("body", long(1)), ("n", Value::Int(3))]);
    save(&repo, |tx| tx.put_node(&doc("a"), &shorter).expect("put"));
    assert!(repo.conflicts().expect("conflicts").is_empty());
}

/// But a merge does not make one larger still.
#[test]
fn a_merge_refuses_to_add_to_a_node_that_was_too_large_before() {
    let (_dir, repo) = repo();
    let with = |name: &str| record(&[("body", long(VALUE)), (name, Value::Int(1))]);
    diverge(
        &repo,
        || store_as_0_7_0(&repo, &[(doc("a"), with("ours"))], &[]),
        || store_as_0_7_0(&repo, &[(doc("a"), with("theirs"))], &[]),
    );
    let refusal = refused(repo.merge("other", "merge"));
    assert_eq!(refusal.property.as_deref(), Some("body"));
}

/// A merged record that is just what one side holds is no new one.
#[test]
fn a_merged_record_that_a_side_holds_is_kept_whatever_its_size() {
    let (_dir, repo) = repo();
    let more = record(&[
        ("body", long(VALUE)),
        ("m", Value::Int(1)),
        ("n", Value::Int(1)),
    ]);
    let less = record(&[("body", long(VALUE)), ("n", Value::Int(1))]);
    diverge(
        &repo,
        || store_as_0_7_0(&repo, &[(doc("a"), less)], &[]),
        || store_as_0_7_0(&repo, &[(doc("a"), more.clone())], &[]),
    );
    repo.merge("other", "merge").expect("merge");
    let snapshot = repo.snapshot("main").expect("snapshot");
    assert_eq!(snapshot.get_node(&doc("a")).expect("get"), Some(more));
}

/// A side's value may be too large beside what the merge took from the other.
#[test]
fn a_side_is_refused_where_it_makes_a_record_too_large() {
    let (_dir, repo) = repo();
    diverge(
        &repo,
        || commit(&repo, "a", &record(&[("both", long(5 * MIB))])),
        || {
            let theirs = record(&[("both", long(1)), ("theirs", long(4 * MIB))]);
            commit(&repo, "a", &theirs);
        },
    );
    repo.merge("other", "merge").expect("merge");
    let refusal = refused(repo.resolve_all(ResolveSide::Ours));
    assert_eq!(refusal.property.as_deref(), Some("both"));
    assert_eq!(repo.conflicts().expect("conflicts").len(), 1);
    assert_eq!(repo.resolve_all(ResolveSide::Theirs).expect("resolve"), 1);
}

/// One branch declares the index and the other writes the value.
#[test]
fn a_merge_refuses_an_index_entry_that_is_too_large() {
    let (_dir, repo) = repo();
    diverge(
        &repo,
        || {
            let mut tx = repo.begin_write().expect("begin");
            tx.put_schema(&index("summaries", &["summary"]))
                .expect("index");
            tx.commit("index", &[], None).expect("commit");
        },
        || commit(&repo, "a", &record(&[("summary", long(KEY))])),
    );
    let refusal = refused(repo.merge("other", "merge"));
    assert_eq!(refusal.property.as_deref(), Some("summary"));
    assert!(
        matches!(refusal.entry, LargeEntry::IndexEntry { .. }),
        "{refusal}"
    );
}

/// Two common ancestors put together are no graph that anyone keeps.
#[test]
fn ancestors_that_are_too_large_together_do_not_stop_a_merge() {
    let (_dir, repo) = repo();
    diverge(
        &repo,
        || commit(&repo, "a", &record(&[("ours", long(5 * MIB))])),
        || commit(&repo, "a", &record(&[("theirs", long(5 * MIB))])),
    );
    // Each branch shortens its own, and merges the other as it was.
    for (branch, was) in [("main", "main-was"), ("other", "other-was")] {
        repo.create_branch(was, Some(branch)).expect("branch");
    }
    for (branch, name, there) in [
        ("main", "ours", "other-was"),
        ("other", "theirs", "main-was"),
    ] {
        repo.checkout_branch(branch).expect("checkout");
        commit(&repo, "a", &record(&[(name, Value::Int(1))]));
        repo.merge(there, "cross").expect("merge");
    }
    repo.checkout_branch("main").expect("checkout");
    repo.merge("other", "merge").expect("merge");
}
