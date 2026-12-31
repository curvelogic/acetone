//! Integration tests for the import orchestration (spec §7, ADR-0021):
//! schema-driven transform, bulk upsert, provenance trailers, no-op detection
//! and `--branch` isolation. Uses an in-memory mock extractor; the built-in
//! CSV/JSON extractors are tested in `acetone-cli`.

use std::collections::BTreeMap;

use crate::common::{init, provenance};
use acetone_graph::import::{
    EndpointRef, ImportError, ImportOptions, ImportOutcome, ImportRecord, Provenance,
    SourceExtractor, VecExtractor,
};
use acetone_graph::repo::Repository;
use acetone_graph::{GraphError, import};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_store::StoreError;

/// A canned extractor returning a fixed record list.
struct Mock {
    name: String,
    records: Vec<ImportRecord>,
}

impl SourceExtractor for Mock {
    fn name(&self) -> &str {
        &self.name
    }
    fn next_record(&mut self) -> Result<Option<ImportRecord>, ImportError> {
        if self.records.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.records.remove(0)))
    }
}

/// An extractor that always fails.
struct Failing;

impl SourceExtractor for Failing {
    fn name(&self) -> &str {
        "failing"
    }
    fn next_record(&mut self) -> Result<Option<ImportRecord>, ImportError> {
        Err(ImportError::Extract("boom".into()))
    }
}

/// Declare a `Host { name (key), cores: int }` label and commit it, so imports
/// have a schema to bind against and a non-unborn branch to build on.
fn declare_host(repo: &Repository) {
    let mut tx = repo.begin_write().expect("begin");
    let types = BTreeMap::from([
        ("name".to_owned(), PropertyType::String),
        ("cores".to_owned(), PropertyType::Int),
    ]);
    tx.put_schema(&SchemaEntry::Label {
        name: "Host".into(),
        def: LabelDef::new(vec!["name".into()], types, [], []).expect("label"),
    })
    .expect("schema");
    tx.commit("declare Host", &[], None).expect("commit schema");
}

/// Declare a `Service { name (key), require tier, unique ip }` label and
/// commit it — a label carrying both constraint kinds (acetone-9gw).
fn declare_service(repo: &Repository) {
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::Label {
        name: "Service".into(),
        def: LabelDef::new(
            vec!["name".into()],
            [("name".to_owned(), PropertyType::String)].into(),
            ["tier".to_owned()],
            ["ip".to_owned()],
        )
        .expect("label"),
    })
    .expect("schema");
    tx.commit("declare Service", &[], None)
        .expect("commit schema");
}

fn opts(branch: Option<&str>) -> ImportOptions {
    ImportOptions {
        branch: branch.map(str::to_owned),
        message: None,
        provenance: provenance(),
        author: None,
        batch_size: BATCH_SIZE.get(),
        schema: Vec::new(),
        autodeclare: false,
    }
}

fn node_record(label: &str, props: &[(&str, Value)]) -> ImportRecord {
    ImportRecord::Node {
        label: label.into(),
        labels: Vec::new(),
        properties: props
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    }
}

fn imports_nodes_with_provenance_trailers() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);

    // Note `cores` arrives as a string, as a CSV row would; it must coerce to
    // the declared Int type.
    let mut mock = Mock {
        name: "csv".into(),
        records: vec![
            node_record(
                "Host",
                &[
                    ("name", Value::String("web1".into())),
                    ("cores", Value::String("8".into())),
                ],
            ),
            node_record(
                "Host",
                &[
                    ("name", Value::String("db1".into())),
                    ("cores", Value::String("16".into())),
                ],
            ),
        ],
    };

    let outcome = import(&repo, &mut mock, opts(None)).expect("import");
    match outcome {
        ImportOutcome::Committed { nodes, edges, .. } => {
            assert_eq!(nodes, 2);
            assert_eq!(edges, 0);
        }
        other => panic!("expected Committed, got {other:?}"),
    }

    // The commit carries all three provenance trailers.
    let head = repo.log(None).expect("log");
    let trailers = &head[0].trailers;
    assert!(trailers.contains(&("Acetone-Source".into(), "hosts.csv".into())));
    assert!(trailers.contains(&("Acetone-Extractor".into(), "csv".into())));
    assert!(trailers.contains(&("Acetone-Source-Hash".into(), "deadbeef".into())));

    // The node persisted with a typed key and typed, key-free record.
    let snapshot = repo.workspace_snapshot().expect("snap");
    let web = NodeKey::new("Host", vec![Value::String("web1".into())]).expect("key");
    let rec = snapshot.get_node(&web).expect("get").expect("present");
    assert_eq!(rec.properties().get("cores"), Some(&Value::Int(8)));
    // The key property is not duplicated into the record (Invariant #3).
    assert!(rec.properties().get("name").is_none());
}

fn unchanged_reimport_is_a_detected_noop() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);

    let records = vec![node_record(
        "Host",
        &[
            ("name", Value::String("web1".into())),
            ("cores", Value::Int(8)),
        ],
    )];
    let mut first = Mock {
        name: "csv".into(),
        records: records.clone(),
    };
    let committed = import(&repo, &mut first, opts(None)).expect("first import");
    assert!(matches!(committed, ImportOutcome::Committed { .. }));
    let head_after_first = repo.head_commit().expect("head");

    // Re-importing the identical source makes no change: no commit.
    let mut again = Mock {
        name: "csv".into(),
        records,
    };
    let outcome = import(&repo, &mut again, opts(None)).expect("reimport");
    assert_eq!(outcome, ImportOutcome::NoChange { repeated: 0 });
    assert_eq!(repo.head_commit().expect("head"), head_after_first);
}

fn imports_edges_maintaining_both_edge_maps() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);
    // Also need the relationship type declared.
    {
        let mut tx = repo.begin_write().expect("begin");
        tx.put_schema(&SchemaEntry::RelType {
            name: "PEERS_WITH".into(),
            def: RelTypeDef::new(None, BTreeMap::new(), []).expect("rtype"),
        })
        .expect("schema");
        tx.commit("declare rel", &[], None).expect("commit");
    }

    let mut mock = Mock {
        name: "csv".into(),
        records: vec![
            node_record("Host", &[("name", Value::String("web1".into()))]),
            node_record("Host", &[("name", Value::String("db1".into()))]),
            ImportRecord::Edge {
                rtype: "PEERS_WITH".into(),
                src: EndpointRef {
                    label: "Host".into(),
                    key: vec![Value::String("web1".into())],
                },
                dst: EndpointRef {
                    label: "Host".into(),
                    key: vec![Value::String("db1".into())],
                },
                discriminator: Value::Null,
                properties: BTreeMap::new(),
            },
        ],
    };

    let outcome = import(&repo, &mut mock, opts(None)).expect("import");
    assert!(matches!(
        outcome,
        ImportOutcome::Committed {
            nodes: 2,
            edges: 1,
            ..
        }
    ));

    let snapshot = repo.workspace_snapshot().expect("snap");
    let web = NodeKey::new("Host", vec![Value::String("web1".into())]).expect("k");
    let db = NodeKey::new("Host", vec![Value::String("db1".into())]).expect("k");
    let expected = EdgeKey::new(web, "PEERS_WITH", db, Value::Null).expect("edge");
    let fwd: Vec<EdgeKey> = snapshot
        .edges()
        .expect("edges")
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(fwd, vec![expected.clone()]);
    assert_eq!(snapshot.reverse_edge_keys().expect("rev"), vec![expected]);
}

fn branch_import_isolates_and_returns_to_original() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);
    let main_head = repo.head_commit().expect("head");

    let mut mock = Mock {
        name: "csv".into(),
        records: vec![node_record(
            "Host",
            &[
                ("name", Value::String("web1".into())),
                ("cores", Value::Int(8)),
            ],
        )],
    };
    let outcome = import(&repo, &mut mock, opts(Some("ingest"))).expect("import");
    assert!(matches!(outcome, ImportOutcome::Committed { .. }));

    // We are back on main, and main is untouched.
    assert_eq!(
        repo.current_branch().expect("branch"),
        Some("refs/heads/main".into())
    );
    assert_eq!(repo.head_commit().expect("head"), main_head);
    assert!(!repo.is_dirty().expect("clean"));

    // The import landed on `ingest`.
    let branches = repo.branches().expect("branches");
    let ingest = branches
        .iter()
        .find(|(n, _)| n == "ingest")
        .expect("ingest branch");
    assert_ne!(Some(ingest.1), main_head);
    let web = NodeKey::new("Host", vec![Value::String("web1".into())]).expect("k");
    let on_ingest = repo
        .snapshot("ingest")
        .expect("snap")
        .get_node(&web)
        .expect("get");
    assert!(on_ingest.is_some());
    // …and not on main.
    assert!(
        repo.workspace_snapshot()
            .expect("snap")
            .get_node(&web)
            .expect("get")
            .is_none()
    );
}

fn dirty_workspace_is_refused() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);
    // Stage an uncommitted node → dirty workspace.
    {
        let mut tx = repo.begin_write().expect("begin");
        let web = NodeKey::new("Host", vec![Value::String("staged".into())]).expect("k");
        tx.put_node(
            &web,
            &acetone_model::records::NodeRecord::new([], BTreeMap::new()),
        )
        .expect("node");
        tx.save().expect("save");
    }
    assert!(repo.is_dirty().expect("dirty"));

    let mut mock = Mock {
        name: "csv".into(),
        records: vec![node_record(
            "Host",
            &[("name", Value::String("web1".into()))],
        )],
    };
    match import(&repo, &mut mock, opts(None)) {
        Err(GraphError::DirtyWorkspace) => {}
        other => panic!("expected DirtyWorkspace, got {other:?}"),
    }
}

fn extractor_failure_leaves_repo_untouched() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);
    let head = repo.head_commit().expect("head");

    match import(&repo, &mut Failing, opts(None)) {
        Err(GraphError::Import(ImportError::Extract(_))) => {}
        other => panic!("expected extract error, got {other:?}"),
    }
    assert_eq!(repo.head_commit().expect("head"), head);
    assert!(!repo.is_dirty().expect("clean"));
}

fn invalid_provenance_fails_before_staging_leaving_workspace_clean() {
    // A source string unsuitable as a trailer value (trailing whitespace) is
    // rejected up front, so the workspace is never advanced — even under a
    // branch import, which must not strand the caller (reviewer MAJOR finding).
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);
    let head = repo.head_commit().expect("head");

    let mut mock = Mock {
        name: "csv".into(),
        records: vec![node_record(
            "Host",
            &[("name", Value::String("web1".into()))],
        )],
    };
    let bad = ImportOptions {
        branch: Some("ingest".into()),
        message: None,
        provenance: Provenance {
            source: "hosts.csv ".into(), // trailing space → invalid trailer value
            extractor: "csv".into(),
            source_hash: "deadbeef".into(),
        },
        author: None,
        batch_size: None,
        schema: Vec::new(),
        autodeclare: false,
    };
    let error = import(&repo, &mut mock, bad).expect_err("refused");
    assert!(
        matches!(error, GraphError::Store(StoreError::InvalidTrailer { .. })),
        "{error:?}"
    );
    // Workspace untouched, still on the original branch.
    assert!(!repo.is_dirty().expect("clean"));
    assert_eq!(repo.head_commit().expect("head"), head);
    assert_eq!(
        repo.current_branch().expect("branch"),
        Some("refs/heads/main".into())
    );
    // No `ingest` branch was created.
    assert!(
        !repo
            .branches()
            .expect("branches")
            .iter()
            .any(|(n, _)| n == "ingest")
    );
}

fn branch_equal_to_current_is_rejected() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);

    let mut mock = Mock {
        name: "csv".into(),
        records: vec![node_record(
            "Host",
            &[("name", Value::String("web1".into()))],
        )],
    };
    match import(&repo, &mut mock, opts(Some("main"))) {
        Err(GraphError::Import(ImportError::Config(_))) => {}
        other => panic!("expected Config error, got {other:?}"),
    }
    // Nothing committed.
    assert!(!repo.is_dirty().expect("clean"));
}

fn unknown_label_is_a_mapping_error() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);

    let mut mock = Mock {
        name: "csv".into(),
        records: vec![node_record("Ghost", &[("name", Value::String("x".into()))])],
    };
    match import(&repo, &mut mock, opts(None)) {
        Err(GraphError::Import(ImportError::Mapping(_))) => {}
        other => panic!("expected mapping error, got {other:?}"),
    }
}

fn importing_an_edge_to_a_missing_node_is_rejected_and_leaves_no_commit() {
    // U6 (pre-0.1 review / ADR-0028): import must not commit a dangling edge.
    // web1 exists; db1 is never imported, so the PEERS_WITH edge has no target.
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);
    {
        let mut tx = repo.begin_write().expect("begin");
        tx.put_schema(&SchemaEntry::RelType {
            name: "PEERS_WITH".into(),
            def: RelTypeDef::new(None, BTreeMap::new(), []).expect("rtype"),
        })
        .expect("schema");
        tx.commit("declare rel", &[], None).expect("commit");
    }
    let head_before = repo.head_commit().expect("head");

    let mut mock = Mock {
        name: "csv".into(),
        records: vec![
            node_record("Host", &[("name", Value::String("web1".into()))]),
            ImportRecord::Edge {
                rtype: "PEERS_WITH".into(),
                src: EndpointRef {
                    label: "Host".into(),
                    key: vec![Value::String("web1".into())],
                },
                dst: EndpointRef {
                    label: "Host".into(),
                    key: vec![Value::String("db1".into())], // never imported
                },
                discriminator: Value::Null,
                properties: BTreeMap::new(),
            },
        ],
    };

    match import(&repo, &mut mock, opts(None)) {
        Err(GraphError::DanglingEdge { role, .. }) => assert_eq!(role, "target"),
        other => panic!("expected DanglingEdge (target), got {other:?}"),
    }
    // No commit was written, and the workspace is left clean.
    assert_eq!(repo.head_commit().expect("head"), head_before);
    assert!(!repo.is_dirty().expect("dirty"));
    assert!(
        repo.workspace_snapshot()
            .expect("snap")
            .edges()
            .expect("edges")
            .is_empty(),
        "no edge should have been persisted"
    );
}

// --- declared-constraint enforcement (acetone-9gw) --------------------------

/// A record violating a `--require` constraint must fail the whole import
/// atomically: no commit, clean workspace, nothing persisted — matching what
/// the Cypher write path would have rejected.
fn require_violating_import_fails_atomically() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_service(&repo);
    let head = repo.head_commit().expect("head");

    let mut mock = Mock {
        name: "csv".into(),
        records: vec![
            // Valid row first: atomicity means it must not land either.
            node_record(
                "Service",
                &[
                    ("name", Value::String("ok".into())),
                    ("tier", Value::String("gold".into())),
                ],
            ),
            // No `tier` — violates the existence constraint.
            node_record("Service", &[("name", Value::String("bad".into()))]),
        ],
    };
    match import(&repo, &mut mock, opts(None)) {
        Err(GraphError::Import(ImportError::Constraints(v))) => {
            let msg = v.to_string();
            assert!(msg.contains("\"Service\""), "names the label: {msg}");
            assert!(msg.contains("\"bad\""), "names the violating key: {msg}");
            assert!(msg.contains("\"tier\""), "names the property: {msg}");
        }
        other => panic!("expected Constraints error, got {other:?}"),
    }
    // Nothing committed, workspace clean, neither node persisted.
    assert_eq!(repo.head_commit().expect("head"), head);
    assert!(!repo.is_dirty().expect("dirty"));
    let snap = repo.workspace_snapshot().expect("snap");
    let ok = NodeKey::new("Service", vec![Value::String("ok".into())]).expect("k");
    assert!(
        snap.get_node(&ok).expect("get").is_none(),
        "atomic: valid row must not land"
    );
}

/// Import must enforce UNIQUE against committed data — this proves the bead's
/// "likely applies to UNIQUE (untested)" suspicion either way.
fn unique_violating_import_against_base_fails_atomically() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_service(&repo);
    // Base data: a committed service holding ip 10.0.0.1.
    let mut first = Mock {
        name: "csv".into(),
        records: vec![node_record(
            "Service",
            &[
                ("name", Value::String("a".into())),
                ("tier", Value::String("gold".into())),
                ("ip", Value::String("10.0.0.1".into())),
            ],
        )],
    };
    import(&repo, &mut first, opts(None)).expect("seed import");
    let head = repo.head_commit().expect("head");

    // A different node claiming the same unique ip must be rejected.
    let mut second = Mock {
        name: "csv".into(),
        records: vec![node_record(
            "Service",
            &[
                ("name", Value::String("b".into())),
                ("tier", Value::String("gold".into())),
                ("ip", Value::String("10.0.0.1".into())),
            ],
        )],
    };
    match import(&repo, &mut second, opts(None)) {
        Err(GraphError::Import(ImportError::Constraints(v))) => {
            let msg = v.to_string();
            assert!(msg.contains("UNIQUE"), "{msg}");
            assert!(msg.contains("\"ip\""), "{msg}");
            assert!(
                msg.contains("\"a\"") && msg.contains("\"b\""),
                "names both nodes: {msg}"
            );
        }
        other => panic!("expected Constraints error, got {other:?}"),
    }
    assert_eq!(repo.head_commit().expect("head"), head);
    assert!(!repo.is_dirty().expect("dirty"));
}

/// Two rows inside one import colliding on a UNIQUE property must also fail —
/// the write path's known same-statement gap must not be replicated here.
fn unique_collision_between_two_imported_rows_fails() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_service(&repo);
    let head = repo.head_commit().expect("head");

    let mut mock = Mock {
        name: "csv".into(),
        records: vec![
            node_record(
                "Service",
                &[
                    ("name", Value::String("a".into())),
                    ("tier", Value::String("gold".into())),
                    ("ip", Value::String("10.0.0.9".into())),
                ],
            ),
            node_record(
                "Service",
                &[
                    ("name", Value::String("b".into())),
                    ("tier", Value::String("gold".into())),
                    ("ip", Value::String("10.0.0.9".into())),
                ],
            ),
        ],
    };
    match import(&repo, &mut mock, opts(None)) {
        Err(GraphError::Import(ImportError::Constraints(_))) => {}
        other => panic!("expected Constraints error, got {other:?}"),
    }
    assert_eq!(repo.head_commit().expect("head"), head);
    assert!(!repo.is_dirty().expect("dirty"));
}

/// Valid data against a constrained label still imports; re-importing the
/// same key with the same unique value is not a self-collision.
fn valid_import_against_constrained_label_commits() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_service(&repo);

    let records = vec![
        node_record(
            "Service",
            &[
                ("name", Value::String("a".into())),
                ("tier", Value::String("gold".into())),
                ("ip", Value::String("10.0.0.1".into())),
            ],
        ),
        node_record(
            "Service",
            &[
                ("name", Value::String("b".into())),
                ("tier", Value::String("bronze".into())),
                ("ip", Value::String("10.0.0.2".into())),
            ],
        ),
    ];
    let mut mock = Mock {
        name: "csv".into(),
        records: records.clone(),
    };
    let outcome = import(&repo, &mut mock, opts(None)).expect("valid import");
    assert!(matches!(outcome, ImportOutcome::Committed { nodes: 2, .. }));

    // An authoritative re-import of the same rows must not see its own base
    // records as UNIQUE collisions (same key, same value = same node).
    let mut again = Mock {
        name: "csv".into(),
        records,
    };
    let outcome = import(&repo, &mut again, opts(None)).expect("reimport");
    assert_eq!(outcome, ImportOutcome::NoChange { repeated: 0 });
}

/// Within one import the last record for a key wins (put_node replace
/// semantics), so constraints are judged against the surviving record.
fn last_record_for_a_key_wins_before_constraint_checks() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_service(&repo);

    let mut mock = Mock {
        name: "csv".into(),
        records: vec![
            // First row for `a` is missing tier…
            node_record("Service", &[("name", Value::String("a".into()))]),
            // …but the last row for the same key satisfies the constraint.
            node_record(
                "Service",
                &[
                    ("name", Value::String("a".into())),
                    ("tier", Value::String("gold".into())),
                ],
            ),
        ],
    };
    let outcome = import(&repo, &mut mock, opts(None)).expect("import");
    assert!(matches!(outcome, ImportOutcome::Committed { .. }));
}

/// A violating `--branch` import must restore the caller's branch and leave
/// nothing committed anywhere.
fn violating_branch_import_restores_original_branch() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_service(&repo);
    let head = repo.head_commit().expect("head");

    let mut mock = Mock {
        name: "csv".into(),
        records: vec![node_record(
            "Service",
            &[("name", Value::String("bad".into()))],
        )],
    };
    match import(&repo, &mut mock, opts(Some("ingest"))) {
        Err(GraphError::Import(ImportError::Constraints(_))) => {}
        other => panic!("expected Constraints error, got {other:?}"),
    }
    assert_eq!(
        repo.current_branch().expect("branch"),
        Some("refs/heads/main".into())
    );
    assert_eq!(repo.head_commit().expect("head"), head);
    assert!(!repo.is_dirty().expect("dirty"));
}

/// Violation reporting is deterministic (sorted by node key) and bounded:
/// many violations render as the first 20 plus a remainder count.
fn violation_report_is_sorted_and_bounded() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_service(&repo);

    // 25 violating rows, deliberately supplied in reverse key order.
    let records: Vec<ImportRecord> = (0..25)
        .rev()
        .map(|i| node_record("Service", &[("name", Value::String(format!("svc-{i:02}")))]))
        .collect();
    let mut mock = Mock {
        name: "csv".into(),
        records,
    };
    match import(&repo, &mut mock, opts(None)) {
        Err(GraphError::Import(ImportError::Constraints(v))) => {
            let msg = v.to_string();
            // Bounded: first 20 shown, remainder counted.
            assert!(
                msg.contains("25 constraint violations"),
                "total count: {msg}"
            );
            assert!(msg.contains("5 more"), "remainder: {msg}");
            assert!(msg.contains("svc-00"), "{msg}");
            assert!(msg.contains("svc-19"), "{msg}");
            assert!(!msg.contains("svc-20"), "bounded at 20: {msg}");
            // Sorted ascending by key despite reverse input order.
            let p0 = msg.find("svc-00").expect("svc-00");
            let p19 = msg.find("svc-19").expect("svc-19");
            assert!(p0 < p19, "sorted: {msg}");
        }
        other => panic!("expected Constraints error, got {other:?}"),
    }
}

/// A pre-existing violation in base data that the import does not touch must
/// not fail the import (fsck's advisory owns pre-fix damage, not import).
fn untouched_pre_existing_violation_does_not_fail_import() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_service(&repo);
    // Plant a pre-fix-style violation via the raw transaction API (what the
    // pre-fix import used to do): a Service with no tier, committed.
    {
        let mut tx = repo.begin_write().expect("begin");
        let bad = NodeKey::new("Service", vec![Value::String("legacy".into())]).expect("k");
        tx.put_node(
            &bad,
            &acetone_model::records::NodeRecord::new([], BTreeMap::new()),
        )
        .expect("node");
        tx.save_unchecked().expect("save");
        let tx = repo.begin_write().expect("begin");
        tx.commit("legacy damage", &[], None).expect("commit");
    }

    // An import of unrelated, valid rows still succeeds.
    let mut mock = Mock {
        name: "csv".into(),
        records: vec![node_record(
            "Service",
            &[
                ("name", Value::String("new".into())),
                ("tier", Value::String("gold".into())),
            ],
        )],
    };
    let outcome = import(&repo, &mut mock, opts(None)).expect("import");
    assert!(matches!(outcome, ImportOutcome::Committed { .. }));
}

// --- Streaming import (ADR-0062, acetone-6g5.7) -----------------------------

/// An extractor that yields some records and then fails mid-stream.
struct FailAfter {
    records: Vec<ImportRecord>,
}
impl SourceExtractor for FailAfter {
    fn name(&self) -> &str {
        "failing"
    }
    fn next_record(&mut self) -> Result<Option<ImportRecord>, ImportError> {
        if self.records.is_empty() {
            return Err(ImportError::Extract("stream broke mid-source".into()));
        }
        Ok(Some(self.records.remove(0)))
    }
}

fn peers_edge(src: &str, dst: &str) -> ImportRecord {
    ImportRecord::Edge {
        rtype: "PEERS_WITH".into(),
        src: EndpointRef {
            label: "Host".into(),
            key: vec![Value::String(src.into())],
        },
        dst: EndpointRef {
            label: "Host".into(),
            key: vec![Value::String(dst.into())],
        },
        discriminator: Value::Null,
        properties: BTreeMap::new(),
    }
}

fn declare_peers(repo: &Repository) {
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::RelType {
        name: "PEERS_WITH".into(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("rtype"),
    })
    .expect("schema");
    tx.commit("declare rel", &[], None).expect("commit");
}

/// The final graph depends on neither the batch size nor the order of the
/// source: the same records give byte-identical manifests (history
/// independence, Load-Bearing Invariant #1; derived maps, #5). There are
/// enough of them for every map, the index's included, to span several chunks.
#[test]
fn batch_size_and_source_order_do_not_change_the_manifest() {
    const HOSTS: i64 = 2_000;
    // Coprime with HOSTS, so multiplying by it visits every host once.
    let imported = |stride: i64, batch_size: usize| {
        let at = |i: i64| format!("h{:04}", (i * stride).rem_euclid(HOSTS));
        let host = |i: i64| {
            let cores = Value::Int((i * stride).rem_euclid(HOSTS) % 7);
            node_record("Host", &[("name", Value::String(at(i))), ("cores", cores)])
        };
        let mut source: Vec<ImportRecord> = (0..HOSTS).map(host).collect();
        // A few records come twice, in different batches.
        source.extend((0..HOSTS).step_by(97).map(host));
        source.extend((0..HOSTS).map(|i| {
            let src = (i * stride).rem_euclid(HOSTS);
            peers_edge(&at(i), &format!("h{:04}", (src * 3 + 1) % HOSTS))
        }));

        let dir = tempfile::tempdir().expect("tmp");
        let repo = init(dir.path());
        declare_host(&repo);
        declare_peers(&repo);
        let mut tx = repo.begin_write().expect("begin");
        tx.put_schema(&SchemaEntry::Index {
            name: "by_cores".into(),
            def: IndexDef::new("Host", vec!["cores".into()]).expect("index"),
        })
        .expect("schema");
        tx.commit("declare index", &[], None).expect("commit");
        let options = ImportOptions {
            batch_size: Some(batch_size),
            ..opts(None)
        };
        let mut extractor = VecExtractor::new("csv", source);
        match import(&repo, &mut extractor, options).expect("import") {
            ImportOutcome::Committed { nodes, edges, .. } => {
                assert_eq!((nodes, edges), (HOSTS as usize, HOSTS as usize));
            }
            other => panic!("expected Committed, got {other:?}"),
        }
        repo.workspace_manifest().expect("manifest")
    };

    let whole = imported(1, usize::MAX);
    let indexed = &whole.indexes["by_cores"];
    for map in [&whole.nodes, &whole.edges_fwd, &whole.edges_rev, indexed] {
        assert!(map.height > 1, "one chunk holds a whole map: {map:?}");
    }
    for (stride, batch_size) in [(1, 211), (1_201, 64), (-1, 997)] {
        let other = imported(stride, batch_size);
        assert_eq!(whole, other, "stride {stride}, batches of {batch_size}");
        assert_eq!(whole.encode(), other.encode());
    }
}

/// An edge whose endpoint only arrives in a later batch violates the
/// extractor contract (nodes before the edges that reference them) and
/// fails at that batch's transaction boundary — leaving the workspace
/// clean, not partially imported.
fn forward_reference_across_batches_errors_and_cleans_up() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);
    declare_peers(&repo);
    let head = repo.head_commit().expect("head");

    let mut mock = Mock {
        name: "csv".into(),
        records: vec![
            peers_edge("h00", "h01"),
            node_record("Host", &[("name", Value::String("h00".into()))]),
            node_record("Host", &[("name", Value::String("h01".into()))]),
        ],
    };
    let options = ImportOptions {
        batch_size: Some(1),
        ..opts(None)
    };
    let error = import(&repo, &mut mock, options).expect_err("refused");
    assert!(
        matches!(&error, GraphError::DanglingEdge { endpoint, .. } if endpoint.contains("h00")),
        "{error:?}"
    );
    assert!(!repo.is_dirty().expect("dirty"));
    assert_eq!(repo.head_commit().expect("head"), head);
}

/// UNIQUE is enforced across batches: a value already claimed in an
/// earlier batch collides, while a re-imported key un-claims its old
/// value first (replace semantics).
fn unique_constraints_hold_across_batches() {
    // Collision across batches.
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_service(&repo);
    let mut mock = Mock {
        name: "csv".into(),
        records: vec![
            node_record(
                "Service",
                &[
                    ("name", Value::String("a".into())),
                    ("tier", Value::String("gold".into())),
                    ("ip", Value::String("10.0.0.1".into())),
                ],
            ),
            node_record(
                "Service",
                &[
                    ("name", Value::String("b".into())),
                    ("tier", Value::String("gold".into())),
                    ("ip", Value::String("10.0.0.1".into())),
                ],
            ),
        ],
    };
    let options = ImportOptions {
        batch_size: Some(1),
        ..opts(None)
    };
    match import(&repo, &mut mock, options) {
        Err(GraphError::Import(ImportError::Constraints(v))) => {
            assert!(v.to_string().contains("UNIQUE \"Service\".\"ip\""), "{v}");
        }
        other => panic!("expected Constraints error, got {other:?}"),
    }
    assert!(!repo.is_dirty().expect("dirty"));

    // Replace un-claims: the same key re-imported with a new value frees
    // the old one for another key in a later batch.
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_service(&repo);
    let mut mock = Mock {
        name: "csv".into(),
        records: vec![
            node_record(
                "Service",
                &[
                    ("name", Value::String("a".into())),
                    ("tier", Value::String("gold".into())),
                    ("ip", Value::String("10.0.0.1".into())),
                ],
            ),
            node_record(
                "Service",
                &[
                    ("name", Value::String("a".into())),
                    ("tier", Value::String("gold".into())),
                    ("ip", Value::String("10.0.0.2".into())),
                ],
            ),
            node_record(
                "Service",
                &[
                    ("name", Value::String("b".into())),
                    ("tier", Value::String("gold".into())),
                    ("ip", Value::String("10.0.0.1".into())),
                ],
            ),
        ],
    };
    let options = ImportOptions {
        batch_size: Some(1),
        ..opts(None)
    };
    let outcome = import(&repo, &mut mock, options).expect("replace un-claims");
    assert!(matches!(outcome, ImportOutcome::Committed { .. }));
}

/// A mid-stream extractor failure after earlier batches have saved resets
/// the workspace: nothing committed, nothing left staged.
fn mid_stream_failure_resets_the_workspace() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);
    let head = repo.head_commit().expect("head");

    let mut failing = FailAfter {
        records: vec![
            node_record("Host", &[("name", Value::String("h00".into()))]),
            node_record("Host", &[("name", Value::String("h01".into()))]),
        ],
    };
    let options = ImportOptions {
        batch_size: Some(1),
        ..opts(None)
    };
    match import(&repo, &mut failing, options) {
        Err(GraphError::Import(ImportError::Extract(_))) => {}
        other => panic!("expected Extract error, got {other:?}"),
    }
    assert!(!repo.is_dirty().expect("dirty"));
    assert_eq!(repo.head_commit().expect("head"), head);
}

/// An import that *shrinks* a pre-existing UNIQUE breach (replacing one
/// colliding node's value) must succeed: the residual breach involves no
/// imported record and stays fsck's business (PR #205 review finding 3).
fn import_shrinking_a_pre_existing_breach_succeeds() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_service(&repo);
    // Plant a 3-owner breach on ip="X" via the raw transaction API.
    {
        let mut tx = repo.begin_write().expect("begin");
        for name in ["a", "b", "c"] {
            let key = NodeKey::new("Service", vec![Value::String(name.into())]).expect("k");
            let props = BTreeMap::from([
                ("tier".to_owned(), Value::String("gold".into())),
                ("ip".to_owned(), Value::String("X".into())),
            ]);
            tx.put_node(&key, &acetone_model::records::NodeRecord::new([], props))
                .expect("node");
        }
        tx.save_unchecked().expect("save");
        let tx = repo.begin_write().expect("begin");
        tx.commit("legacy damage", &[], None).expect("commit");
    }

    // Re-import `a` with a fresh ip: the breach shrinks to {b, c}, no
    // imported record collides — the import must commit.
    let mut mock = Mock {
        name: "csv".into(),
        records: vec![node_record(
            "Service",
            &[
                ("name", Value::String("a".into())),
                ("tier", Value::String("gold".into())),
                ("ip", Value::String("Y".into())),
            ],
        )],
    };
    let outcome = import(&repo, &mut mock, opts(None)).expect("shrinking import");
    assert!(matches!(outcome, ImportOutcome::Committed { .. }));

    // But joining the breach still fails, naming the imported key.
    let mut mock = Mock {
        name: "csv".into(),
        records: vec![node_record(
            "Service",
            &[
                ("name", Value::String("d".into())),
                ("tier", Value::String("gold".into())),
                ("ip", Value::String("X".into())),
            ],
        )],
    };
    match import(&repo, &mut mock, opts(None)) {
        Err(GraphError::Import(ImportError::Constraints(v))) => {
            let msg = v.to_string();
            assert!(msg.contains("\"d\""), "{msg}");
        }
        other => panic!("expected Constraints error, got {other:?}"),
    }
}

/// The library-convenience `VecExtractor` drives a whole import.
fn vec_extractor_imports() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);
    let mut extractor = VecExtractor::new(
        "vec",
        vec![node_record(
            "Host",
            &[("name", Value::String("web1".into()))],
        )],
    );
    let outcome = import(&repo, &mut extractor, opts(None)).expect("import");
    assert!(matches!(outcome, ImportOutcome::Committed { nodes: 1, .. }));
}

/// A failed `--branch` import removes the side branch it created.
fn failed_branch_import_removes_created_branch() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);
    let head = repo.head_commit().expect("head");

    let mut failing = FailAfter {
        records: vec![node_record(
            "Host",
            &[("name", Value::String("h00".into()))],
        )],
    };
    let options = ImportOptions {
        branch: Some("ingest".into()),
        batch_size: Some(1),
        ..opts(None)
    };
    let error = import(&repo, &mut failing, options).expect_err("refused");
    assert!(
        matches!(
            &error,
            GraphError::Import(ImportError::Extract(why)) if why == "stream broke mid-source"
        ),
        "{error:?}"
    );
    assert_eq!(
        repo.current_branch().expect("branch"),
        Some("refs/heads/main".into())
    );
    assert!(!repo.is_dirty().expect("dirty"));
    assert_eq!(repo.head_commit().expect("head"), head);
    assert!(
        !repo
            .branches()
            .expect("branches")
            .iter()
            .any(|(name, _)| name == "ingest"),
        "side branch must be cleaned up"
    );
}

/// Declare `Host`, two hosts, and relationship types `SEEN` (discriminator
/// `source`, typed int) and `PLAIN` (none), then commit.
fn parallel_fixture(repo: &Repository) {
    declare_host(repo);
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::RelType {
        name: "SEEN".into(),
        def: RelTypeDef::new(
            Some("source".into()),
            BTreeMap::from([("source".to_owned(), PropertyType::Int)]),
            [],
        )
        .expect("rtype"),
    })
    .expect("schema");
    tx.put_schema(&SchemaEntry::RelType {
        name: "DATED".into(),
        def: RelTypeDef::new(
            Some("on".into()),
            BTreeMap::from([("on".to_owned(), PropertyType::Date)]),
            [],
        )
        .expect("rtype"),
    })
    .expect("schema");
    tx.put_schema(&SchemaEntry::RelType {
        name: "PLAIN".into(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("rtype"),
    })
    .expect("schema");
    tx.commit("declare", &[], None).expect("commit");
    let mut seed = Mock {
        name: "seed".into(),
        records: vec![
            node_record("Host", &[("name", Value::String("a".into()))]),
            node_record("Host", &[("name", Value::String("b".into()))]),
        ],
    };
    import(repo, &mut seed, opts(None)).expect("seed");
}

fn host_edge(rtype: &str, disc: Value, props: &[(&str, Value)]) -> ImportRecord {
    let host = |n: &str| EndpointRef {
        label: "Host".into(),
        key: vec![Value::String(n.into())],
    };
    ImportRecord::Edge {
        rtype: rtype.into(),
        src: host("a"),
        dst: host("b"),
        discriminator: disc,
        properties: props
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    }
}

/// acetone-d5is.13: an edge import holds the discriminator to the rule the
/// Cypher write path enforces (spec §2). Rows of a discriminated type
/// with no discriminator are refused rather than collapsed onto the
/// default identity; a discriminator on a type that declares none is
/// refused; the declared name may not also arrive as an ordinary field.
/// Each refusal leaves the graph untouched.
fn edge_import_enforces_the_declared_discriminator() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    parallel_fixture(&repo);
    let head = repo.head_commit().expect("head");

    let refused = |records: Vec<ImportRecord>, needle: &str| {
        let mut mock = Mock {
            name: "rows".into(),
            records,
        };
        let err = import(&repo, &mut mock, opts(None)).expect_err("refused");
        assert!(
            matches!(err, GraphError::Import(ImportError::Mapping(_))),
            "{err:?}"
        );
        assert!(err.to_string().contains(needle), "{err}");
        assert_eq!(repo.head_commit().expect("head"), head);
        assert!(
            repo.workspace_snapshot()
                .expect("snap")
                .edges()
                .expect("edges")
                .is_empty()
        );
    };

    // Two rows of one pair, no discriminator: the bug collapsed them.
    refused(
        vec![
            host_edge("SEEN", Value::Null, &[("seen", Value::Int(1))]),
            host_edge("SEEN", Value::Null, &[("seen", Value::Int(2))]),
        ],
        "declares discriminator property \"source\": every imported relationship must supply a non-null value",
    );
    // The declared name as an ordinary field beside a --disc value.
    refused(
        vec![host_edge(
            "SEEN",
            Value::Int(1),
            &[("source", Value::Int(2))],
        )],
        "also an ordinary field",
    );
    // A discriminator on a type that declares none.
    refused(
        vec![host_edge("PLAIN", Value::String("x".into()), &[])],
        "declares no discriminator",
    );
    // A type that is not declared at all takes no relationship.
    refused(
        vec![
            host_edge("PLAIN", Value::Null, &[]),
            host_edge("UNDECLARED", Value::Null, &[]),
        ],
        "unknown relationship type \"UNDECLARED\": declare it before importing",
    );
    // A deferred-type discriminator (here a date, as a library extractor
    // may supply) cannot form identity, as on the Cypher path.
    refused(
        vec![host_edge(
            "DATED",
            Value::Date(acetone_model::Date { days: 20_000 }),
            &[],
        )],
        "has a date value, which cannot form relationship identity",
    );

    // The well-formed shape: two parallel relationships, the
    // discriminator coerced to its declared type ("1" -> 1).
    let mut ok = Mock {
        name: "rows".into(),
        records: vec![
            host_edge("SEEN", Value::String("1".into()), &[]),
            host_edge("SEEN", Value::Int(2), &[]),
        ],
    };
    import(&repo, &mut ok, opts(None)).expect("import");
    let discs: Vec<Value> = repo
        .workspace_snapshot()
        .expect("snap")
        .edges()
        .expect("edges")
        .into_iter()
        .map(|(k, _)| k.disc().clone())
        .collect();
    assert_eq!(discs, vec![Value::Int(1), Value::Int(2)]);
}

/// acetone-3r0z.3 (ADR-0126): asked to, an import declares the types that the
/// source uses and the schema lacks, in its own commit, and says which.
fn an_import_declares_types_only_when_asked() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    parallel_fixture(&repo);
    let schema = |repo: &Repository| {
        let snapshot = repo.workspace_snapshot().expect("snapshot");
        snapshot.schema_entries().expect("schema")
    };
    let before = schema(&repo);
    let head = repo.head_commit().expect("head");
    let asked = ImportOptions {
        autodeclare: true,
        ..opts(None)
    };
    let rows = |last: Value| Mock {
        name: "rows".into(),
        records: vec![
            host_edge("ZOO", Value::Null, &[]),
            host_edge("PLAIN", Value::Null, &[]),
            host_edge("ANT", Value::Null, &[]),
            host_edge("ZOO", last, &[]),
        ],
    };

    // A later row fails: nothing stays, the declarations included.
    let mut bad = rows(Value::Int(1));
    let err = import(&repo, &mut bad, asked.clone()).expect_err("a type without one");
    assert!(
        err.to_string().contains("declares no discriminator"),
        "{err}"
    );
    assert_eq!(repo.head_commit().expect("head"), head);
    assert_eq!(schema(&repo), before);
    assert!(!repo.is_dirty().expect("dirty"));

    let outcome = import(&repo, &mut rows(Value::Null), asked.clone()).expect("import");
    let ImportOutcome::Committed {
        edges,
        autodeclared,
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(edges, 3);
    assert_eq!(autodeclared, ["ANT", "ZOO"]);
    let mut expected = before;
    expected.extend(["ANT", "ZOO"].map(|name| SchemaEntry::RelType {
        name: name.into(),
        def: RelTypeDef::new(None, BTreeMap::new(), []).expect("rtype"),
    }));
    expected.sort_by_key(SchemaEntry::map_key);
    assert_eq!(schema(&repo), expected);
    assert!(!repo.is_dirty().expect("dirty"));

    // They are declared now, so a second import has nothing to add.
    assert_eq!(
        import(&repo, &mut rows(Value::Null), asked).expect("import"),
        ImportOutcome::NoChange { repeated: 1 }
    );
}

/// An empty string is a discriminator value like any other — as for a
/// Cypher discriminator or a node key — so a blank CSV cell imports as
/// `""`, and two blank rows for one pair are one identity, last row wins,
/// exactly as two node rows with one key are (PR #307 review B1, rebutted:
/// refusing `""` here alone would diverge from the Cypher write path).
fn an_empty_discriminator_is_a_value() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    parallel_fixture(&repo);
    let mut tx = repo.begin_write().expect("begin");
    tx.put_schema(&SchemaEntry::RelType {
        name: "NOTED".into(),
        def: RelTypeDef::new(Some("by".into()), BTreeMap::new(), []).expect("rtype"),
    })
    .expect("schema");
    tx.commit("declare NOTED", &[], None).expect("commit");
    let mut blanks = Mock {
        name: "rows".into(),
        records: vec![
            host_edge(
                "NOTED",
                Value::String(String::new()),
                &[("n", Value::Int(1))],
            ),
            host_edge(
                "NOTED",
                Value::String(String::new()),
                &[("n", Value::Int(2))],
            ),
        ],
    };
    import(&repo, &mut blanks, opts(None)).expect("blank discriminators import");
    let noted: Vec<_> = repo
        .workspace_snapshot()
        .expect("snap")
        .edges()
        .expect("edges")
        .into_iter()
        .filter(|(k, _)| k.rtype() == "NOTED")
        .collect();
    assert_eq!(noted.len(), 1, "one identity: {noted:?}");
    assert_eq!(noted[0].0.disc(), &Value::String(String::new()));
    assert_eq!(noted[0].1.properties().get("n"), Some(&Value::Int(2)));
}

/// A source may pass through states that break a constraint: only the state
/// it leaves counts (ADR-0110).
fn a_source_is_judged_by_the_state_it_leaves() {
    let service = |name: &str, ip: Option<&str>, tier: Option<&str>| {
        let mut props = vec![("name", Value::String(name.into()))];
        props.extend(ip.map(|ip| ("ip", Value::String(ip.into()))));
        props.extend(tier.map(|tier| ("tier", Value::String(tier.into()))));
        node_record("Service", &props)
    };
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_service(&repo);
    let gold = Some("gold");
    let base = vec![
        service("a", Some("1"), gold),
        service("b", Some("2"), gold),
        service("c", Some("3"), gold),
    ];
    import(&repo, &mut VecExtractor::new("t", base), opts(None)).expect("base");

    // Three nodes pass their UNIQUE values round, with other rows between, and
    // a row without its required property is put right much later.
    let mut source = vec![service("a", Some("2"), gold), service("late", None, None)];
    source.extend((0..5).map(|i| service(&format!("x{i}"), None, gold)));
    source.push(service("b", Some("3"), gold));
    source.extend((5..10).map(|i| service(&format!("x{i}"), None, gold)));
    source.extend([service("c", Some("1"), gold), service("late", None, gold)]);
    let outcome = import(&repo, &mut VecExtractor::new("t", source), opts(None)).expect("import");
    assert!(matches!(
        outcome,
        ImportOutcome::Committed {
            nodes: 14,
            edges: 0,
            repeated: 1,
            ..
        }
    ));

    // The other way round, a later row breaks what an earlier one had right.
    let mut source = vec![service("late", None, gold)];
    source.extend((0..5).map(|i| service(&format!("x{i}"), None, gold)));
    source.push(service("late", None, None));
    let refused = import(&repo, &mut VecExtractor::new("t", source), opts(None));
    let error = refused.expect_err("a required property is missing");
    assert!(error.to_string().contains("\"late\""), "{error}");
    assert!(!repo.is_dirty().expect("dirty"));
}

/// The report lists every violation, in an order that the source does not set.
fn a_violation_reads_the_same_at_every_batch_size() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_service(&repo);
    let service = |name: &str, ip: &str, tier: bool| {
        let mut props = vec![
            ("name", Value::String(name.into())),
            ("ip", Value::String(ip.into())),
        ];
        props.extend(tier.then(|| ("tier", Value::String("gold".into()))));
        node_record("Service", &props)
    };
    let source = vec![
        service("d", "9", true),
        service("c", "9", true),
        service("z", "8", false),
        service("b", "1", true),
        service("a", "1", false),
    ];
    let refused = import(&repo, &mut VecExtractor::new("t", source), opts(None));
    let Err(GraphError::Import(ImportError::Constraints(violations))) = refused else {
        panic!("expected violations, got {refused:?}");
    };
    let text = violations.to_string();
    let places: Vec<usize> = ["[\"a\"]", "[\"z\"]", "\"1\"", "\"9\""]
        .iter()
        .map(|part| {
            text.find(part)
                .unwrap_or_else(|| panic!("{part} in {text}"))
        })
        .collect();
    assert_eq!(violations.0.len(), 4, "{text}");
    assert!(places.is_sorted(), "{text}");
}

/// A record that repeats the key of an earlier one is counted, for nodes and
/// for relationships, whether or not the graph held the key before.
fn repeated_keys_are_counted() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = init(dir.path());
    declare_host(&repo);
    declare_peers(&repo);
    let host = |name: &str, cores| {
        let name = ("name", Value::String(name.into()));
        node_record("Host", &[name, ("cores", Value::Int(cores))])
    };
    let source = vec![
        host("a", 1),
        host("b", 1),
        host("a", 2),
        host("a", 3),
        peers_edge("a", "b"),
        peers_edge("b", "a"),
        peers_edge("a", "b"),
    ];
    let outcome = import(
        &repo,
        &mut VecExtractor::new("t", source.clone()),
        opts(None),
    );
    assert!(matches!(
        outcome.expect("import"),
        ImportOutcome::Committed {
            nodes: 2,
            edges: 2,
            repeated: 3,
            ..
        }
    ));
    let key = NodeKey::new("Host", vec![Value::String("a".into())]).expect("key");
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let node = snapshot.get_node(&key).expect("get").expect("node");
    assert_eq!(node.properties().get("cores"), Some(&Value::Int(3)));

    let again = import(&repo, &mut VecExtractor::new("t", source), opts(None));
    assert_eq!(
        again.expect("import"),
        ImportOutcome::NoChange { repeated: 3 }
    );
}

thread_local! {
    /// The batch size that [`opts`] gives, set by the test that runs.
    static BATCH_SIZE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Run each test at batch sizes 1 and 3, and with the whole source in one.
macro_rules! at_every_batch_size {
    ($($name:ident,)*) => {
        $(mod $name {
            #[test]
            fn batch_of_1() {
                super::BATCH_SIZE.set(Some(1));
                super::$name();
            }

            #[test]
            fn batch_of_3() {
                super::BATCH_SIZE.set(Some(3));
                super::$name();
            }

            #[test]
            fn one_batch() {
                super::BATCH_SIZE.set(Some(usize::MAX));
                super::$name();
            }
        })*
    };
}

at_every_batch_size! {
    an_import_declares_types_only_when_asked,
    imports_nodes_with_provenance_trailers,
    unchanged_reimport_is_a_detected_noop,
    imports_edges_maintaining_both_edge_maps,
    branch_import_isolates_and_returns_to_original,
    dirty_workspace_is_refused,
    extractor_failure_leaves_repo_untouched,
    invalid_provenance_fails_before_staging_leaving_workspace_clean,
    branch_equal_to_current_is_rejected,
    unknown_label_is_a_mapping_error,
    importing_an_edge_to_a_missing_node_is_rejected_and_leaves_no_commit,
    require_violating_import_fails_atomically,
    unique_violating_import_against_base_fails_atomically,
    unique_collision_between_two_imported_rows_fails,
    valid_import_against_constrained_label_commits,
    last_record_for_a_key_wins_before_constraint_checks,
    violating_branch_import_restores_original_branch,
    violation_report_is_sorted_and_bounded,
    untouched_pre_existing_violation_does_not_fail_import,
    forward_reference_across_batches_errors_and_cleans_up,
    unique_constraints_hold_across_batches,
    mid_stream_failure_resets_the_workspace,
    import_shrinking_a_pre_existing_breach_succeeds,
    vec_extractor_imports,
    failed_branch_import_removes_created_branch,
    edge_import_enforces_the_declared_discriminator,
    an_empty_discriminator_is_a_value,
    a_source_is_judged_by_the_state_it_leaves,
    a_violation_reads_the_same_at_every_batch_size,
    repeated_keys_are_counted,
}
