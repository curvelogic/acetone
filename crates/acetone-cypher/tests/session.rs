//! Integration tests for the library query entry point (ADR-0039, `acetone-vf6`):
//! the `Session` runs reads, writes, `query_at` and `CALL acetone.*` end-to-end
//! against a real on-disk repository — the glue a library consumer no longer has
//! to re-implement.

use std::collections::BTreeMap;

use acetone_cypher::exec::value::Value as RtValue;
use acetone_cypher::exec::{ExecError, QueryLimits, QueryResult, ResourceLimit};
use acetone_cypher::session::{Outcome, QueryError, Session};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value as MV;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;
use acetone_model::schema::{LabelDef, PropertyType, SchemaEntry};

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    (dir, repo)
}

/// Seed a `Host` label keyed on `id` plus one node, committed to a branch so
/// there is a past version to query.
fn seed(repo: &Repository) {
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&SchemaEntry::Label {
        name: "Host".into(),
        def: LabelDef::new(
            vec!["id".into()],
            [("id".to_owned(), PropertyType::Int)].into(),
            [],
            [],
        )
        .expect("label"),
    })
    .expect("schema");
    txn.put_node(
        &NodeKey::new("Host", vec![MV::Int(1)]).expect("key"),
        &NodeRecord::new(
            [],
            BTreeMap::from([("name".to_owned(), MV::String("web".into()))]),
        ),
    )
    .expect("node");
    txn.save().expect("save");
}

/// Commit the current workspace state as a named version, returning its hex id.
fn commit(repo: &Repository, message: &str) -> String {
    repo.begin_write()
        .expect("begin")
        .commit(message, &[], None)
        .expect("commit")
        .to_hex()
}

#[test]
fn run_reads_the_workspace() {
    let (_d, repo) = repo();
    seed(&repo);
    let outcome = Session::new(&repo)
        .run("MATCH (h:Host {id: 1}) RETURN h.name")
        .expect("run");
    match outcome {
        Outcome::Read(result) => {
            assert_eq!(result.columns, vec!["h.name".to_string()]);
            assert_eq!(result.rows.len(), 1);
            assert!(matches!(&result.rows[0][0], RtValue::String(s) if s == "web"));
        }
        Outcome::Write(_) => panic!("a MATCH is not a write"),
    }
}

#[test]
fn run_writes_and_advances_the_workspace() {
    let (_d, repo) = repo();
    seed(&repo);
    let session = Session::new(&repo);

    let outcome = session
        .run("MATCH (h:Host {id: 1}) SET h.name = 'db' RETURN h.id")
        .expect("write");
    match outcome {
        Outcome::Write(result) => assert_eq!(result.stats.properties_set, 1),
        Outcome::Read(_) => panic!("a SET is a write"),
    }

    // The workspace advanced: a fresh read sees the new value, and the store
    // holds it.
    let after = session
        .run("MATCH (h:Host {id: 1}) RETURN h.name")
        .expect("read back");
    assert!(matches!(&after.result().rows[0][0], RtValue::String(s) if s == "db"));
    let record = repo
        .workspace_snapshot()
        .expect("snap")
        .get_node(&NodeKey::new("Host", vec![MV::Int(1)]).expect("key"))
        .expect("read")
        .expect("present");
    assert_eq!(
        record.properties().get("name"),
        Some(&MV::String("db".into()))
    );
}

#[test]
fn query_at_reads_a_past_version_read_only() {
    let (_d, repo) = repo();
    seed(&repo);
    let session = Session::new(&repo);
    // Commit the seed so there is a named past version, then mutate the workspace.
    let commit = commit(&repo, "seed");
    session
        .run("MATCH (h:Host {id: 1}) SET h.name = 'changed' RETURN h.id")
        .expect("mutate");

    // The workspace sees the change; the past commit still shows the old value.
    let now = session
        .run("MATCH (h:Host {id: 1}) RETURN h.name")
        .expect("now");
    assert!(matches!(&now.result().rows[0][0], RtValue::String(s) if s == "changed"));

    let past = session
        .query_at("MATCH (h:Host {id: 1}) RETURN h.name", &commit)
        .expect("query_at");
    assert!(matches!(&past.rows[0][0], RtValue::String(s) if s == "web"));
}

#[test]
fn query_at_rejects_a_write() {
    let (_d, repo) = repo();
    seed(&repo);
    let commit = commit(&repo, "seed");
    let err = Session::new(&repo)
        .query_at(
            "MATCH (h:Host {id: 1}) SET h.name = 'x' RETURN h.id",
            &commit,
        )
        .expect_err("write with a version pin must be rejected");
    assert!(matches!(err, QueryError::WriteAtVersion), "{err:?}");
}

#[test]
fn call_acetone_log_runs_through_the_session_procedures() {
    let (_d, repo) = repo();
    seed(&repo);
    commit(&repo, "first commit");
    let result = Session::new(&repo)
        .run("CALL acetone.log() YIELD commit, subject RETURN subject")
        .expect("call log");
    let subjects: Vec<&str> = result
        .result()
        .rows
        .iter()
        .filter_map(|row| match &row[0] {
            RtValue::String(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        subjects.contains(&"first commit"),
        "acetone.log should surface the commit subject, got {subjects:?}"
    );
}

/// `CALL acetone.conflicts` through the session, in a merge with a property in
/// conflict and a node that we deleted and they changed.
#[test]
fn call_acetone_conflicts_runs_through_the_session_procedures() {
    const CALL: &str = "CALL acetone.conflicts() \
         YIELD kind, label, key, property, base, ours, theirs, node \
         RETURN kind, label, key, property, base, ours, theirs, \
                labels(node), node.id, node.name \
         ORDER BY key";
    let (_d, repo) = repo();
    seed(&repo);
    let session = Session::new(&repo);
    let run = |cypher: &str| session.run(cypher).expect(cypher).result().rows.clone();
    run("CREATE (:Host {id: 2, name: 'db'})");
    let base = commit(&repo, "base");
    repo.create_branch("theirs", Some(&base)).expect("branch");

    run("MATCH (h:Host {id: 1}) SET h.name = 'web-ours'");
    run("MATCH (h:Host {id: 2}) DELETE h");
    commit(&repo, "ours");
    repo.checkout_branch("theirs").expect("checkout");
    run("MATCH (h:Host {id: 1}) SET h.name = 'web-theirs'");
    run("MATCH (h:Host {id: 2}) SET h.name = 'db-theirs'");
    commit(&repo, "theirs");
    repo.checkout_branch("main").expect("checkout");
    assert!(run(CALL).is_empty(), "no merge is in progress");

    let merged = repo.merge("theirs", "merge").expect("merge");
    assert!(
        matches!(merged, acetone_graph::merge::MergeOutcome::Conflicts(_)),
        "{merged:?}"
    );
    let text = |s: &str| RtValue::String(s.into());
    let labels = || RtValue::List(vec![text("_Conflict"), text("Host")]);
    // Values are compared as they print: `Value` has no equality.
    assert_eq!(
        format!("{:#?}", run(CALL)),
        format!(
            "{:#?}",
            [
                // The node as we have it, and the property's three sides.
                vec![
                    text("cell"),
                    text("Host"),
                    text("\"Host\" [1]"),
                    text("name"),
                    text("web"),
                    text("web-ours"),
                    text("web-theirs"),
                    labels(),
                    RtValue::Int(1),
                    text("web-ours"),
                ],
                // The whole node conflicts, so there is no property to show. We
                // have no such node, so it is as they have it.
                vec![
                    text("cell"),
                    text("Host"),
                    text("\"Host\" [2]"),
                    RtValue::Null,
                    RtValue::Null,
                    RtValue::Null,
                    RtValue::Null,
                    labels(),
                    RtValue::Int(2),
                    text("db-theirs"),
                ],
            ]
        )
    );
}

#[test]
fn call_acetone_diff_runs_through_the_session_procedures() {
    let (_d, repo) = repo();
    seed(&repo);
    let session = Session::new(&repo);
    let base = commit(&repo, "base");
    session
        .run("MATCH (h:Host {id: 1}) SET h.name = 'db' RETURN h.id")
        .expect("mutate");
    let head = commit(&repo, "head");

    let result = session
        .run(&format!(
            "CALL acetone.diff('{}', '{}') YIELD kind, label, key RETURN kind, label",
            base, head
        ))
        .expect("call diff");
    // The one changed node appears as a 'modified' Host.
    assert!(
        result.result().rows.iter().any(|row| matches!(
            (&row[0], &row[1]),
            (RtValue::String(k), RtValue::String(l)) if k == "modified" && l == "Host"
        )),
        "acetone.diff should report the modified Host, got {:?}",
        result.result().rows
    );
}

#[test]
fn call_acetone_diff_renders_a_removed_node_from_the_from_schema() {
    // acetone-v8g: a deletion's virtual node is rendered from the *before*
    // record with the `from` version's schema — the `_Removed` change label
    // is present and the key value is re-exposed under its declared name.
    let (_d, repo) = repo();
    seed(&repo);
    let session = Session::new(&repo);
    let base = commit(&repo, "base");
    {
        let mut txn = repo.begin_write().expect("begin");
        txn.delete_node(&NodeKey::new("Host", vec![MV::Int(1)]).expect("key"))
            .expect("delete");
        txn.save().expect("save");
    }
    let head = commit(&repo, "head");

    let result = session
        .run(&format!(
            "CALL acetone.diff('{base}', '{head}') YIELD kind, node \
             WHERE kind = 'removed' \
             RETURN node.id, node.name, '_Removed' IN labels(node)"
        ))
        .expect("call diff");
    let rows = &result.result().rows;
    assert_eq!(rows.len(), 1, "one removed node expected, got {rows:?}");
    assert!(
        matches!(&rows[0][0], RtValue::Int(1)),
        "the key value comes from the from-side schema: {rows:?}"
    );
    assert!(
        matches!(&rows[0][1], RtValue::String(s) if s == "web"),
        "the before-record's properties are rendered: {rows:?}"
    );
    assert!(
        matches!(&rows[0][2], RtValue::Bool(true)),
        "the _Removed change label is queryable: {rows:?}"
    );
}

#[test]
fn call_acetone_diff_in_a_schemaless_repository_renders_record_properties_only() {
    // acetone-v8g: without a declared schema there are no key names to
    // re-expose — `node.id` is null — but the node itself is still rendered
    // with its record properties.
    let (_d, repo) = repo();
    // A deliberately empty base version (acetone-k78: plain commit refuses
    // no-change commits, so opt in).
    let base = repo
        .begin_write()
        .expect("begin")
        .commit_allow_empty("empty base", &[], None)
        .expect("commit")
        .to_hex();
    {
        let mut txn = repo.begin_write().expect("begin");
        txn.put_node(
            &NodeKey::new("Thing", vec![MV::Int(7)]).expect("key"),
            &NodeRecord::new([], BTreeMap::from([("v".to_owned(), MV::Int(42))])),
        )
        .expect("node");
        txn.save().expect("save");
    }
    let head = commit(&repo, "add thing");

    let result = Session::new(&repo)
        .run(&format!(
            "CALL acetone.diff('{base}', '{head}') YIELD kind, node \
             WHERE kind = 'added' \
             RETURN node.id, node.v, node IS NOT NULL"
        ))
        .expect("call diff");
    let rows = &result.result().rows;
    assert_eq!(rows.len(), 1, "one added node expected, got {rows:?}");
    assert!(
        matches!(&rows[0][0], RtValue::Null),
        "no schema names the key property, so node.id is null: {rows:?}"
    );
    assert!(
        matches!(&rows[0][1], RtValue::Int(42)),
        "record properties are still rendered: {rows:?}"
    );
    assert!(
        matches!(&rows[0][2], RtValue::Bool(true)),
        "the node column itself is present: {rows:?}"
    );
}

#[test]
fn call_acetone_diff_yields_a_null_node_column_for_edge_changes() {
    // acetone-v8g: virtual relationships for edge changes are a follow-up —
    // an edge-change row must surface with a null `node` column, not a
    // fabricated node and not a missing row.
    use acetone_model::graph_keys::EdgeKey;
    use acetone_model::records::EdgeRecord;

    let (_d, repo) = repo();
    seed(&repo);
    {
        let mut txn = repo.begin_write().expect("begin");
        txn.put_node(
            &NodeKey::new("Host", vec![MV::Int(2)]).expect("key"),
            &NodeRecord::new([], BTreeMap::new()),
        )
        .expect("node");
        txn.save().expect("save");
    }
    let base = commit(&repo, "base");
    {
        let mut txn = repo.begin_write().expect("begin");
        let edge = EdgeKey::new(
            NodeKey::new("Host", vec![MV::Int(1)]).expect("key"),
            "LINKS",
            NodeKey::new("Host", vec![MV::Int(2)]).expect("key"),
            MV::Null,
        )
        .expect("edge");
        txn.put_edge(&edge, &EdgeRecord::default()).expect("edge");
        txn.save().expect("save");
    }
    let head = commit(&repo, "add edge");

    let result = Session::new(&repo)
        .run(&format!(
            "CALL acetone.diff('{base}', '{head}') YIELD kind, label, node \
             WHERE label = 'LINKS' \
             RETURN kind, node IS NULL"
        ))
        .expect("call diff");
    let rows = &result.result().rows;
    assert_eq!(rows.len(), 1, "one edge change expected, got {rows:?}");
    assert!(
        matches!(&rows[0][0], RtValue::String(s) if s == "added"),
        "the edge change kind is reported: {rows:?}"
    );
    assert!(
        matches!(&rows[0][1], RtValue::Bool(true)),
        "an edge-change row's node column is null: {rows:?}"
    );
}

#[test]
fn query_error_renders_with_line_and_column() {
    let (_d, repo) = repo();
    seed(&repo);
    let cypher = "MATCH (h:Host {id: 1}) RETURN"; // dangling RETURN → parse error
    let err = Session::new(&repo).run(cypher).expect_err("parse error");
    let rendered = err.render(cypher);
    assert!(
        rendered.contains("line") || rendered.contains('^') || rendered.contains("1 |"),
        "a parse error should render a caret diagnostic, got: {rendered}"
    );
}

#[test]
fn a_schema_free_repository_binds_leniently() {
    // A repository with raw data but no declared schema stays queryable under
    // openCypher's permissive read semantics (the Lenient bind mode).
    let (_d, repo) = repo();
    {
        let mut txn = repo.begin_write().expect("begin");
        // Node with a keyless label — no schema entry at all.
        txn.put_node(
            &NodeKey::new("Thing", vec![MV::Int(7)]).expect("key"),
            &NodeRecord::new([], BTreeMap::from([("v".to_owned(), MV::Int(42))])),
        )
        .expect("node");
        txn.save().expect("save");
    }
    // An unknown label under Strict binding would error; Lenient returns rows.
    let outcome = Session::new(&repo)
        .run("MATCH (t:Thing) RETURN t.v")
        .expect("lenient read");
    assert_eq!(outcome.result().rows.len(), 1);
    assert!(matches!(&outcome.result().rows[0][0], RtValue::Int(42)));
}

#[test]
fn run_with_honours_an_explicit_governor_budget() {
    let (_d, repo) = repo();
    seed(&repo);
    // A zero-ish budget makes even a trivial query exceed the cap — proving the
    // limits are threaded through, not ignored.
    let tight = QueryLimits::default().with_max_work_units(1);
    let err = Session::new(&repo)
        .run_with("MATCH (h:Host) RETURN h", &BTreeMap::new(), &tight)
        .expect_err("a 1-unit budget must be exceeded");
    assert!(
        matches!(
            err,
            QueryError::Exec(ExecError::ResourceExceeded {
                limit: ResourceLimit::WorkUnits,
                ..
            })
        ),
        "{err:?}"
    );
}

#[test]
fn run_with_binds_query_parameters() {
    let (_d, repo) = repo();
    seed(&repo);
    // A `$name` parameter is threaded through to the executor and drives the pin.
    let params = BTreeMap::from([("wanted".to_string(), RtValue::Int(1))]);
    let outcome = Session::new(&repo)
        .run_with(
            "MATCH (h:Host {id: $wanted}) RETURN h.name",
            &params,
            &QueryLimits::default(),
        )
        .expect("parameterised read");
    assert_eq!(outcome.result().rows.len(), 1);
    assert!(matches!(&outcome.result().rows[0][0], RtValue::String(s) if s == "web"));
}

#[test]
fn over_deep_parameters_are_refused_at_ingestion() {
    // An embedder can hand the session a value deeper than anything the
    // language can construct; both parameter doors must refuse it with the
    // executor's typed depth error, never walk it (acetone-19x follow-up).
    // 400 levels is past the 256 cap while still safe for ordinary drop glue.
    let (_d, repo) = repo();
    seed(&repo);
    let commit = commit(&repo, "seed");
    let mut deep = RtValue::Int(0);
    for _ in 0..400 {
        deep = RtValue::List(vec![deep]);
    }
    let params = BTreeMap::from([("p".to_string(), deep)]);
    let session = Session::new(&repo);
    let err = session
        .run_with("RETURN $p", &params, &QueryLimits::default())
        .expect_err("run_with must refuse an over-deep parameter");
    assert!(
        matches!(
            err,
            QueryError::Exec(acetone_cypher::exec::ExecError::ResourceExceeded {
                limit: acetone_cypher::exec::ResourceLimit::ValueDepth,
                ..
            })
        ),
        "unexpected error: {err:?}"
    );
    let err = session
        .query_at_with("RETURN $p", &commit, &params, &QueryLimits::default())
        .expect_err("query_at_with must refuse an over-deep parameter");
    assert!(
        matches!(
            err,
            QueryError::Exec(acetone_cypher::exec::ExecError::ResourceExceeded {
                limit: acetone_cypher::exec::ResourceLimit::ValueDepth,
                ..
            })
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn call_acetone_blame_runs_through_the_session_procedures() {
    let (_d, repo) = repo();
    seed(&repo);
    let first = commit(&repo, "create host");
    let result = Session::new(&repo)
        .run("CALL acetone.blame('Host', 1) YIELD label, key, commit RETURN commit")
        .expect("call blame");
    let commits: Vec<&str> = result
        .result()
        .rows
        .iter()
        .filter_map(|row| match &row[0] {
            RtValue::String(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        commits.contains(&first.as_str()),
        "acetone.blame should name the commit that last touched Host/1, got {commits:?}"
    );
}

// --- Index-backed UNIQUE + in-statement uniqueness (acetone-ryg) ------------

/// Declare `Service { name (key), unique ip }`, optionally with a
/// declared index over `ip`.
fn declare_service(repo: &Repository, with_index: bool) {
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&SchemaEntry::Label {
        name: "Service".into(),
        def: LabelDef::new(
            vec!["name".into()],
            [("name".to_owned(), PropertyType::String)].into(),
            [],
            ["ip".to_owned()],
        )
        .expect("label"),
    })
    .expect("schema");
    if with_index {
        txn.put_schema(&SchemaEntry::Index {
            name: "service_ip".into(),
            def: acetone_model::schema::IndexDef::new("Service", vec!["ip".into()]).expect("idx"),
        })
        .expect("index");
    }
    txn.save().expect("save");
}

/// Two NEW nodes colliding on a unique value within ONE statement must be
/// rejected — neither is in the base, so only an in-statement check can
/// catch it (acetone-ryg).
#[test]
fn in_statement_unique_collision_is_rejected() {
    for with_index in [false, true] {
        let (_d, repo) = repo();
        declare_service(&repo, with_index);
        let session = Session::new(&repo);
        let err = session
            .run("CREATE (:Service {name: 'a', ip: 'X'}), (:Service {name: 'b', ip: 'X'})")
            .expect_err("in-statement collision must be rejected");
        assert!(
            err.to_string().contains("ip"),
            "with_index={with_index}: {err}"
        );
        // Nothing persisted.
        let outcome = session
            .run("MATCH (s:Service) RETURN count(s)")
            .expect("count");
        match outcome {
            Outcome::Read(result) => {
                assert!(matches!(&result.rows[0][0], RtValue::Int(0)));
            }
            Outcome::Write(_) => panic!("read"),
        }
    }
}

/// A unique value freed by a SET in the same statement may be claimed by
/// a new node: the old owner's superseded record must not count as a
/// live collision (acetone-ryg).
#[test]
fn in_statement_value_move_is_accepted() {
    for with_index in [false, true] {
        let (_d, repo) = repo();
        declare_service(&repo, with_index);
        let session = Session::new(&repo);
        session
            .run("CREATE (:Service {name: 'a', ip: 'X'})")
            .expect("seed");
        session
            .run(
                "MATCH (a:Service {name: 'a'}) SET a.ip = 'Y' \
                 CREATE (:Service {name: 'b', ip: 'X'})",
            )
            .unwrap_or_else(|e| {
                panic!("value move must be accepted (with_index={with_index}): {e}")
            });
    }
}

/// A genuine collision against a stored node is rejected identically with
/// and without a declared index backing the check (semantic parity).
#[test]
fn stored_unique_collision_parity_with_and_without_index() {
    for with_index in [false, true] {
        let (_d, repo) = repo();
        declare_service(&repo, with_index);
        let session = Session::new(&repo);
        session
            .run("CREATE (:Service {name: 'a', ip: 'X'})")
            .expect("seed");
        let err = session
            .run("CREATE (:Service {name: 'b', ip: 'X'})")
            .expect_err("stored collision must be rejected");
        assert!(
            err.to_string().contains("ip"),
            "with_index={with_index}: {err}"
        );
        // 1 and 1.0 are one value, in a list too (ADR-0116).
        for (stored, given) in [("1", "1.0"), ("2.0", "2"), ("[3, 4]", "[3.0, 4]")] {
            let create = |name: &str, ip| {
                session.run(&format!("CREATE (:Service {{name: '{name}', ip: {ip}}})"))
            };
            create(&format!("has {given}"), stored).expect("the first");
            let err = create("d", given).expect_err("the same value");
            assert!(
                err.to_string().contains("UNIQUE"),
                "with_index={with_index}: {err}"
            );
        }
    }
}

/// Signed zeros are one value under openCypher equality: an in-statement
/// pair of -0.0 and 0.0 claimants must collide (the stored paths already
/// treated them as equal — PR #208 review Blocker), and NaN — which
/// equals nothing — must never collide with itself in one statement.
#[test]
fn in_statement_claims_use_opencypher_value_equality() {
    for with_index in [false, true] {
        let (_d, repo) = repo();
        declare_service(&repo, with_index);
        let session = Session::new(&repo);
        // -0.0 and 0.0 collide.
        let err = session
            .run("CREATE (:Service {name: 'a', ip: -0.0}), (:Service {name: 'b', ip: 0.0})")
            .expect_err("signed zeros are one unique value");
        assert!(
            err.to_string().contains("ip"),
            "with_index={with_index}: {err}"
        );
        // Nested in a list, likewise.
        let err = session
            .run("CREATE (:Service {name: 'c', ip: [-0.0]}), (:Service {name: 'd', ip: [0.0]})")
            .expect_err("nested signed zeros are one unique value");
        assert!(
            err.to_string().contains("ip"),
            "with_index={with_index}: {err}"
        );
        // NaN equals nothing: two NaN claimants in one statement are fine.
        session
            .run(
                "CREATE (:Service {name: 'e', ip: 0.0/0.0}), \
                 (:Service {name: 'f', ip: 0.0/0.0})",
            )
            .unwrap_or_else(|e| panic!("NaN never collides (with_index={with_index}): {e}"));
    }
}

/// acetone-2ck.8: aggregate slots are keyed by expression identity, so a
/// CASE branch `eval` skips can never desync a downstream aggregate onto
/// the skipped one's value (the old cursor-sequential slots returned
/// min's value for max here).
#[test]
fn aggregate_in_a_skipped_case_branch_does_not_desync_slots() {
    let (_dir, repo) = repo();
    {
        let mut txn = repo.begin_write().expect("begin");
        txn.put_schema(&SchemaEntry::Label {
            name: "Num".into(),
            def: LabelDef::new(
                vec!["id".into()],
                [("id".to_owned(), PropertyType::Int)].into(),
                [],
                [],
            )
            .expect("label"),
        })
        .expect("schema");
        for (id, v) in [(1, 3), (2, 7), (3, 5)] {
            txn.put_node(
                &NodeKey::new("Num", vec![MV::Int(id)]).expect("key"),
                &NodeRecord::new([], BTreeMap::from([("num".to_owned(), MV::Int(v))])),
            )
            .expect("node");
        }
        txn.save().expect("save");
    }
    let session = Session::new(&repo);
    let read = |q: &str| match session.run(q).expect("query") {
        Outcome::Read(result) => match &result.rows[0][0] {
            RtValue::Int(i) => *i,
            other => panic!("integer expected, got {other:?}"),
        },
        Outcome::Write(_) => panic!("read expected"),
    };

    // The original repro: the untaken WHEN holds min; the addend is max.
    assert_eq!(
        read("MATCH (n:Num) RETURN CASE WHEN false THEN min(n.num) ELSE 0 END + max(n.num)"),
        7,
        "downstream aggregate must not consume the skipped branch's slot"
    );
    // Taken branch still works.
    assert_eq!(
        read("MATCH (n:Num) RETURN CASE WHEN true THEN min(n.num) ELSE 0 END + max(n.num)"),
        10
    );
    // Nested CASE with the inner one skipped.
    assert_eq!(
        read(
            "MATCH (n:Num) RETURN CASE WHEN true THEN \
             CASE WHEN false THEN sum(n.num) ELSE min(n.num) END \
             ELSE avg(n.num) END + max(n.num)"
        ),
        10
    );
    // Chain-duplicated aggregates: identical text, distinct nodes, one
    // in a skipped branch.
    assert_eq!(
        read(
            "MATCH (n:Num) RETURN \
             CASE WHEN false THEN min(n.num) ELSE min(n.num) END + min(n.num) + max(n.num)"
        ),
        13
    );
    // Simple-form CASE (operand match) skipping candidates.
    assert_eq!(
        read(
            "MATCH (n:Num) RETURN CASE 2 WHEN 1 THEN min(n.num) WHEN 2 THEN max(n.num) \
             ELSE sum(n.num) END"
        ),
        7
    );
}

/// acetone-2ck.3: `WHERE n:Undeclared` must stay false/null per the TCK
/// (never an error), but in a schema-backed session a typo'd label in
/// expression position now carries an advisory instead of silently
/// filtering everything.
#[test]
fn undeclared_expression_label_carries_an_advisory() {
    let (_dir, repo) = repo();
    seed(&repo);
    let session = Session::new(&repo);
    let run = |q: &str| match session.run(q).expect("query") {
        Outcome::Read(result) => result,
        Outcome::Write(_) => panic!("read expected"),
    };

    // Typo'd label in expression position: zero rows, one advisory.
    let result = run("MATCH (h:Host) WHERE h:Hots RETURN h.name");
    assert!(result.rows.is_empty(), "predicate is false for every node");
    assert_eq!(result.advisories.len(), 1, "{:?}", result.advisories);
    assert!(
        result.advisories[0].contains("\"Hots\"") && result.advisories[0].contains("typo"),
        "names the label: {}",
        result.advisories[0]
    );

    // A declared label in the same position: no advisory.
    let result = run("MATCH (h:Host) WHERE h:Host RETURN h.name");
    assert_eq!(result.rows.len(), 1);
    assert!(result.advisories.is_empty(), "{:?}", result.advisories);

    // Expression positions beyond WHERE are covered too (the binder
    // sees them all): CASE.
    let result = run("MATCH (h:Host) RETURN CASE WHEN h:Hsot THEN 1 ELSE 0 END");
    assert_eq!(result.advisories.len(), 1, "{:?}", result.advisories);

    // The message claims only non-declaration — pre-schema nodes may
    // carry labels the catalogue never saw, so it must not assert the
    // predicate matches nothing (PR #216 review).
    assert!(
        !result.advisories[0].contains("false for every"),
        "no matches-nothing overclaim: {}",
        result.advisories[0]
    );
    assert!(
        !result.advisories[0].contains("  "),
        "no literal whitespace runs: {}",
        result.advisories[0]
    );

    // Writes carry the advisory too: a typo'd guard silently no-ops
    // otherwise (PR #216 review).
    let result = match session
        .run("MATCH (h:Host) WHERE h:Hots SET h.flag = 1")
        .expect("write")
    {
        Outcome::Write(result) => result,
        Outcome::Read(_) => panic!("SET is a write"),
    };
    assert_eq!(result.stats.properties_set, 0);
    // The other is that no type is declared for `flag`.
    let label = result.advisories.iter().filter(|a| a.contains("\"Hots\""));
    assert_eq!(label.count(), 1, "{:?}", result.advisories);
    assert_eq!(result.advisories.len(), 2, "{:?}", result.advisories);
}

/// A declared REL TYPE tested in expression position (`r:LINKS` is a
/// rel-type test at eval time) must not draw the undeclared-label
/// advisory (PR #216 review Major 1).
#[test]
fn declared_rel_type_in_expression_position_is_not_advised() {
    let (_dir, repo) = repo();
    {
        let mut txn = repo.begin_write().expect("begin");
        txn.put_schema(&SchemaEntry::Label {
            name: "Host".into(),
            def: LabelDef::new(
                vec!["id".into()],
                [("id".to_owned(), PropertyType::Int)].into(),
                [],
                [],
            )
            .expect("label"),
        })
        .expect("schema");
        txn.put_schema(&SchemaEntry::RelType {
            name: "LINKS".into(),
            def: acetone_model::schema::RelTypeDef::new(None, BTreeMap::new(), []).expect("rel"),
        })
        .expect("schema");
        for id in [1, 2] {
            txn.put_node(
                &NodeKey::new("Host", vec![MV::Int(id)]).expect("key"),
                &NodeRecord::new([], BTreeMap::new()),
            )
            .expect("node");
        }
        txn.put_edge(
            &acetone_model::graph_keys::EdgeKey::new(
                NodeKey::new("Host", vec![MV::Int(1)]).expect("key"),
                "LINKS",
                NodeKey::new("Host", vec![MV::Int(2)]).expect("key"),
                MV::Null,
            )
            .expect("edge key"),
            &acetone_model::records::EdgeRecord::new(BTreeMap::new()),
        )
        .expect("edge");
        txn.save().expect("save");
    }
    let session = Session::new(&repo);
    let result = match session
        .run("MATCH (a:Host)-[r]->(b:Host) WHERE r:LINKS RETURN a.id")
        .expect("query")
    {
        Outcome::Read(result) => result,
        Outcome::Write(_) => panic!("read expected"),
    };
    assert_eq!(result.rows.len(), 1);
    assert!(result.advisories.is_empty(), "{:?}", result.advisories);
}

/// ADR-0070 (acetone-7qw.17): declared types do not close a label's shape —
/// an undeclared property in a map literal, `SET` or `REMOVE` binds and
/// executes, and in a Strict schema-backed session carries a typo advisory
/// instead. Mirrors `undeclared_expression_label_carries_an_advisory`, which
/// exists because PR #216's review found bugs in exactly this kind of
/// wiring; PR #241's review demanded the same for this advisory (major 3).
#[test]
fn undeclared_shape_property_carries_an_advisory() {
    let (_dir, repo) = repo();
    {
        // A typed label with the full declaration menu: key, a typed
        // property, `--require` and UNIQUE — the last two are DECLARED
        // properties and must never be flagged (PR #241 review major 1).
        let mut txn = repo.begin_write().expect("begin");
        txn.put_schema(&SchemaEntry::Label {
            name: "Svc".into(),
            def: LabelDef::new(
                vec!["name".into()],
                BTreeMap::from([
                    ("name".to_owned(), PropertyType::String),
                    ("os".to_owned(), PropertyType::String),
                ]),
                ["ip".to_owned()],
                ["serial".to_owned()],
            )
            .expect("label"),
        })
        .expect("schema");
        txn.save().expect("save");
    }
    let session = Session::new(&repo);

    // WRITE path: schema-mandated (`ip`, `serial`) and typed (`os`)
    // properties are silent; the genuinely undeclared `rack` advises.
    let result = match session
        .run("CREATE (:Svc {name: 'a', os: 'linux', ip: '10.0.0.1', serial: 'S1', rack: 'r1'})")
        .expect("write")
    {
        Outcome::Write(result) => result,
        Outcome::Read(_) => panic!("CREATE is a write"),
    };
    assert_eq!(result.stats.nodes_created, 1, "open shape: the write lands");
    assert_eq!(result.advisories.len(), 1, "{:?}", result.advisories);
    assert!(
        result.advisories[0].contains("\"Svc\"") && result.advisories[0].contains("\"rack\""),
        "names the pair: {}",
        result.advisories[0]
    );
    assert!(
        !result.advisories[0].contains("\"ip\"") && !result.advisories[0].contains("\"serial\""),
        "required/UNIQUE properties are declared, not typos: {}",
        result.advisories[0]
    );

    // READ path: the old hard error is now zero rows plus the advisory,
    // with a did-you-mean against the declared set.
    let result = match session
        .run("MATCH (s:Svc {oss: 'linux'}) RETURN s")
        .expect("read")
    {
        Outcome::Read(result) => result,
        Outcome::Write(_) => panic!("MATCH is a read"),
    };
    assert!(result.rows.is_empty(), "matches nothing, never errors");
    assert_eq!(result.advisories.len(), 1, "{:?}", result.advisories);
    assert!(
        result.advisories[0].contains("did you mean \"os\""),
        "suggestion travels with the advisory: {}",
        result.advisories[0]
    );

    // SET and REMOVE are symmetric with map literals (the old asymmetry).
    let result = match session.run("MATCH (s:Svc) SET s.oz = 'x'").expect("write") {
        Outcome::Write(result) => result,
        Outcome::Read(_) => panic!("SET is a write"),
    };
    assert_eq!(result.advisories.len(), 1, "{:?}", result.advisories);
    let result = match session.run("MATCH (s:Svc) REMOVE s.oz").expect("write") {
        Outcome::Write(result) => result,
        Outcome::Read(_) => panic!("REMOVE is a write"),
    };
    assert_eq!(result.advisories.len(), 1, "{:?}", result.advisories);

    // Fully-declared usage is silent — the advisory earns its keep by
    // staying quiet on disciplined queries.
    let result = match session
        .run("MATCH (s:Svc {name: 'a'}) SET s.os = 'bsd'")
        .expect("write")
    {
        Outcome::Write(result) => result,
        Outcome::Read(_) => panic!("SET is a write"),
    };
    assert!(result.advisories.is_empty(), "{:?}", result.advisories);
}

/// The caller's check sees a write's whole result before it is saved, and can
/// stop it. A read is not checked.
#[test]
fn a_write_whose_result_is_refused_is_not_saved() {
    let (_dir, repo) = repo();
    seed(&repo);
    let session = Session::new(&repo).autodeclare(true);
    let run = |cypher: &str, check: &dyn Fn(&QueryResult) -> Result<(), String>| {
        session.run_checked(cypher, &BTreeMap::new(), &QueryLimits::default(), check)
    };
    let write = "MATCH (h:Host {id: 1}) CREATE (h)-[:NEAR]->(o:Host {id: 2}) RETURN o.id";
    let manifest = || repo.workspace_manifest().expect("manifest");
    let before = manifest();
    let seen = std::cell::RefCell::new(None);
    let err = run(write, &|result| {
        *seen.borrow_mut() = Some(result.clone());
        Err("cannot be sent".into())
    })
    .expect_err("refused");
    assert!(matches!(err, QueryError::Refused(_)), "{err:?}");
    assert_eq!(err.render(write), "cannot be sent");
    assert_eq!(manifest(), before);

    let saved = run(write, &|_| Ok(())).expect("saved");
    assert!(saved.is_write());
    let seen = seen.into_inner().expect("a result");
    assert_eq!(seen.rows.len(), saved.result().rows.len());
    assert_eq!(seen.advisories, saved.result().advisories);
    assert_eq!(seen.advisories.len(), 1, "{:?}", seen.advisories);
    assert_eq!(seen.stats.nodes_created, 1);

    let read = run("MATCH (h:Host) RETURN h.id", &|_| Err("a read".into()));
    assert_eq!(read.expect("a read").result().rows.len(), 2);
}
