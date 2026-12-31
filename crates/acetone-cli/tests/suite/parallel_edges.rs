//! Parallel edges end-to-end through the shipped binary
//! (`acetone-z093.5`): declare a discriminated type via `schema apply`,
//! create parallel edges through Cypher, read them back, survive fsck.

use crate::common::{acetone, init, ok, stderr, stdout};

#[test]
fn discriminated_type_parallel_edges_through_the_binary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    ok(&acetone(&repo, &["declare-label", "Doc", "--key", "id"]));
    for id in ["1", "2"] {
        ok(&acetone(&repo, &["put-node", "Doc", id]));
    }
    let doc_path = dir.path().join("schema.json");
    std::fs::write(
        &doc_path,
        r#"{"relationship_types": [
            {"name": "CITES", "discriminator": "run", "types": {"run": "string"}}
        ]}"#,
    )
    .expect("write doc");
    ok(&acetone(
        &repo,
        &["schema", "apply", doc_path.to_str().unwrap()],
    ));

    for run in ["r1", "r2"] {
        ok(&acetone(
            &repo,
            &[
                "query",
                &format!(
                    "MATCH (a:Doc {{id: 1}}), (b:Doc {{id: 2}}) \
                     CREATE (a)-[:CITES {{run: '{run}'}}]->(b)"
                ),
            ],
        ));
    }
    let count = ok(&acetone(
        &repo,
        &["query", "MATCH ()-[r:CITES]->() RETURN count(r)"],
    ));
    assert!(count.contains('2'), "two parallel edges: {count}");
    let sel = ok(&acetone(
        &repo,
        &[
            "query",
            "MATCH ()-[r:CITES]->() WHERE r.run = 'r1' RETURN r.run",
        ],
    ));
    assert!(sel.contains("r1") && sel.contains("1 row"), "{sel}");
    assert!(ok(&acetone(&repo, &["fsck"])).contains("clean"));
}

/// acetone-7qw.26 (ADR-0082): the merge-time mirror of the declare-time
/// discriminator stability check, through the shipped binary. A branch
/// with no CITES edges declares a discriminator (legal there); main writes
/// a CITES edge under the undiscriminated declaration; merging pairs them.
/// The edge surfaces as a `rel-stale-discriminator` conflict row, blocks
/// completion, and deleting it lets the merge commit.
#[test]
fn a_merged_discriminator_over_the_other_branchs_edges_is_a_conflict() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    ok(&acetone(&repo, &["declare-label", "Doc", "--key", "id"]));
    ok(&acetone(&repo, &["declare-rel-type", "CITES"]));
    for id in ["1", "2"] {
        ok(&acetone(&repo, &["put-node", "Doc", id]));
    }
    ok(&acetone(&repo, &["commit", "-m", "base"]));
    ok(&acetone(&repo, &["branch", "disc"]));
    // main: an edge under the undiscriminated declaration (a Null key).
    ok(&acetone(
        &repo,
        &[
            "query",
            "MATCH (a:Doc {id: 1}), (b:Doc {id: 2}) CREATE (a)-[:CITES {run: 'r1'}]->(b)",
        ],
    ));
    ok(&acetone(&repo, &["commit", "-m", "edge"]));
    // disc: no CITES edges here, so declaring the discriminator is legal.
    ok(&acetone(&repo, &["checkout", "disc"]));
    let doc_path = dir.path().join("schema.json");
    std::fs::write(
        &doc_path,
        r#"{"relationship_types": [{"name": "CITES", "discriminator": "run"}]}"#,
    )
    .expect("write doc");
    ok(&acetone(
        &repo,
        &["schema", "apply", doc_path.to_str().unwrap()],
    ));
    ok(&acetone(&repo, &["commit", "-m", "declare disc"]));
    ok(&acetone(&repo, &["checkout", "main"]));
    let merge = acetone(&repo, &["merge", "disc", "-m", "merge"]);
    assert!(
        !merge.status.success(),
        "the merge must not land cleanly: {}{}",
        stdout(&merge),
        stderr(&merge)
    );

    let rows = ok(&acetone(
        &repo,
        &[
            "query",
            "CALL acetone.conflicts() YIELD kind, label, property, base, ours \
             WHERE kind = 'rel-stale-discriminator' RETURN label, property, base, ours",
            "--format",
            "csv",
        ],
    ));
    assert!(
        rows.contains("CITES") && rows.contains("run"),
        "one row naming the type and the declared discriminator: {rows}"
    );
    assert_eq!(rows.lines().count(), 2, "header + one row: {rows}");

    let refused = acetone(&repo, &["commit", "-m", "finish"]);
    assert!(!refused.status.success(), "completion must refuse");
    assert!(
        stderr(&refused).contains("no discriminator"),
        "the refusal names the stale edge: {}",
        stderr(&refused)
    );

    // Repair: delete the stale edge, then the merge completes.
    ok(&acetone(
        &repo,
        &["query", "MATCH ()-[r:CITES]->() DELETE r"],
    ));
    ok(&acetone(&repo, &["commit", "-m", "finish"]));
    assert!(ok(&acetone(&repo, &["fsck"])).contains("clean"));
}

/// A conflict on a relationship carries the value on each side, and names that
/// one of the parallel relationships (acetone-6jxh). `acetone.conflicts` and
/// the report agree, with the forms that a node's values have.
#[test]
fn a_relationship_conflict_carries_its_three_values() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    let query = |cypher: &str| ok(&acetone(&repo, &["query", cypher]));
    ok(&acetone(&repo, &["declare-label", "Doc", "--key", "id"]));
    let schema = dir.path().join("schema.json");
    std::fs::write(
        &schema,
        r#"{"relationship_types": [{"name": "CITES", "discriminator": "run"}]}"#,
    )
    .expect("write");
    ok(&acetone(
        &repo,
        &["schema", "apply", schema.to_str().unwrap()],
    ));
    query(
        "CREATE (a:Doc {id: 1}), (b:Doc {id: 2}), \
         (a)-[:CITES {run: 'r1', rate: 2.0, page: 1}]->(b), \
         (a)-[:CITES {run: 'r2', rate: 7.0}]->(b), \
         (a)-[:CITES {run: 'r3', page: 1}]->(b)",
    );
    ok(&acetone(&repo, &["commit", "-m", "base"]));
    ok(&acetone(&repo, &["branch", "side"]));
    let set = |run: &str, what: &str| {
        let cypher = format!("MATCH ()-[r:CITES {{run: '{run}'}}]->() {what}");
        query(&cypher)
    };
    set("r1", "SET r.rate = 1.0 / 0.0, r.page = 5, r.note = 'here'");
    set("r3", "DELETE r");
    ok(&acetone(&repo, &["commit", "-m", "ours"]));
    ok(&acetone(&repo, &["checkout", "side"]));
    set("r1", "SET r.rate = 3.0, r.note = 'there' REMOVE r.page");
    set("r3", "SET r.page = 3");
    ok(&acetone(&repo, &["commit", "-m", "theirs"]));
    ok(&acetone(&repo, &["checkout", "main"]));
    assert!(!acetone(&repo, &["merge", "side"]).status.success());

    let out = ok(&acetone(&repo, &["report", "main", "side", "--json"]));
    let report: serde_json::Value = serde_json::from_str(&out).expect("json");
    let null = serde_json::Value::Null;
    let infinity = serde_json::json!({"$type": "float", "value": "Infinity"});
    let expected = [
        (
            "r1",
            serde_json::json!("note"),
            [null.clone(), "here".into(), "there".into()],
        ),
        (
            "r1",
            serde_json::json!("page"),
            [1.into(), 5.into(), null.clone()],
        ),
        (
            "r1",
            serde_json::json!("rate"),
            [2.0.into(), infinity, 3.0.into()],
        ),
        // Deleted on one side and changed on the other: no one property.
        (
            "r3",
            null.clone(),
            [null.clone(), null.clone(), null.clone()],
        ),
    ];
    let items = report["conflicts"]["items"].as_array().expect("items");
    let found: Vec<_> = items
        .iter()
        .map(|item| {
            assert_eq!(item["kind"], "cell", "{item}");
            assert_eq!(item["rel_type"], "CITES", "{item}");
            let sides = ["base", "ours", "theirs"].map(|side| item[side].clone());
            (
                item["disc"].as_str().expect("disc"),
                item["property"].clone(),
                sides,
            )
        })
        .collect();
    assert_eq!(found, expected, "{report}");

    let rows = ok(&acetone(
        &repo,
        &[
            "query",
            "CALL acetone.conflicts() YIELD entity, property, base, ours, theirs \
             WHERE property = 'rate' \
             RETURN entity.disc AS run, base, ours, theirs",
            "--format",
            "csv",
        ],
    ));
    assert_eq!(rows.lines().nth(1), Some("r1,2.0,Infinity,3.0"), "{rows}");
    let markdown = ok(&acetone(&repo, &["report", "main", "side"]));
    let conflicts = markdown.split("onflicts").last().expect("a section");
    for value in ["2.0", "Infinity", "3.0"] {
        assert!(conflicts.contains(value), "{value}: {markdown}");
    }
}

/// `acetone.diff` names a changed relationship, and a changed node, in the
/// shape that `acetone.conflicts` and the report have (acetone-6jxh).
#[test]
fn a_diff_names_what_changed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    ok(&acetone(&repo, &["declare-label", "Doc", "--key", "id"]));
    let schema = dir.path().join("schema.json");
    std::fs::write(
        &schema,
        r#"{"relationship_types": [{"name": "CITES", "discriminator": "run"}]}"#,
    )
    .expect("write");
    ok(&acetone(
        &repo,
        &["schema", "apply", schema.to_str().unwrap()],
    ));
    ok(&acetone(&repo, &["query", "CREATE (:Doc {id: 1})"]));
    ok(&acetone(&repo, &["commit", "-m", "one"]));
    ok(&acetone(
        &repo,
        &[
            "query",
            "MATCH (a:Doc {id: 1}) CREATE (a)-[:CITES {run: 'r1'}]->(:Doc {id: 2})",
        ],
    ));
    ok(&acetone(&repo, &["commit", "-m", "two"]));
    let rows = ok(&acetone(
        &repo,
        &[
            "query",
            "CALL acetone.diff('main~1', 'main') YIELD kind, node, entity \
             RETURN kind, node IS NULL AS no_node, entity",
            "--format",
            "json",
        ],
    ));
    let found: Vec<serde_json::Value> = serde_json::from_str(&rows).expect("json");
    let doc = |id: i64| serde_json::json!({"label": "Doc", "key": [id]});
    let cites = serde_json::json!(
        {"rel_type": "CITES", "src": doc(1), "dst": doc(2), "disc": "r1"}
    );
    assert_eq!(
        found,
        [
            serde_json::json!({"kind": "added", "no_node": false, "entity": doc(2)}),
            serde_json::json!({"kind": "added", "no_node": true, "entity": cites}),
        ]
    );
}

/// acetone-d5is.13: `import --edge` into a discriminated type without
/// `--disc` is refused before touching the graph, instead of collapsing
/// the rows onto one relationship with the default discriminator; with
/// `--disc` the rows land as parallel relationships.
#[test]
fn edge_import_without_disc_into_a_discriminated_type_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    ok(&acetone(
        &repo,
        &["declare-label", "Service", "--key", "name"],
    ));
    let doc = dir.path().join("schema.json");
    std::fs::write(
        &doc,
        r#"{"relationship_types": [{"name": "DEPENDS_ON", "discriminator": "source"}]}"#,
    )
    .expect("write doc");
    ok(&acetone(&repo, &["schema", "apply", doc.to_str().unwrap()]));
    ok(&acetone(
        &repo,
        &[
            "query",
            "CREATE (:Service {name: 'api'}), (:Service {name: 'db'})",
        ],
    ));
    ok(&acetone(&repo, &["commit", "-m", "schema"]));
    let csv = dir.path().join("deps.csv");
    std::fs::write(&csv, "from,to,source\napi,db,scanner\napi,db,manifest\n").expect("csv");
    let import = |extra: &[&str]| {
        let mut args = vec![
            "import",
            "-f",
            "csv",
            csv.to_str().unwrap(),
            "--edge",
            "DEPENDS_ON",
            "--from",
            "Service=from",
            "--to",
            "Service=to",
        ];
        args.extend_from_slice(extra);
        acetone(&repo, &args)
    };

    let out = import(&[]);
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(
        stderr(&out).contains("must supply a non-null value (name its source field with --disc)"),
        "{}",
        stderr(&out)
    );
    let count = ok(&acetone(
        &repo,
        &["query", "MATCH ()-[r:DEPENDS_ON]->() RETURN count(r)"],
    ));
    assert!(count.contains("│ 0 "), "graph untouched: {count}");

    ok(&import(&["--disc", "source"]));
    let rows = ok(&acetone(
        &repo,
        &[
            "query",
            "-f",
            "csv",
            "MATCH ()-[r:DEPENDS_ON]->() RETURN r.source ORDER BY r.source",
        ],
    ));
    assert_eq!(rows, "r.source\nmanifest\nscanner\n");
}

/// A repository with nodes 1 and 2, and these relationship types: `CITES`,
/// whose discriminator `run` is a string; `COPIES`, whose discriminator `n`
/// has no declared type; `DATED`, whose discriminator is a date; and `PLAIN`,
/// which has none.
fn repo_for_put_edge() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    ok(&acetone(&repo, &["declare-label", "Doc", "--key", "id"]));
    for id in ["1", "2"] {
        ok(&acetone(&repo, &["put-node", "Doc", id]));
    }
    let doc = dir.path().join("schema.json");
    std::fs::write(
        &doc,
        r#"{"relationship_types": [
            {"name": "CITES", "discriminator": "run", "types": {"run": "string"}},
            {"name": "COPIES", "discriminator": "n"},
            {"name": "DATED", "discriminator": "on", "types": {"on": "date"}},
            {"name": "PLAIN"}
        ]}"#,
    )
    .expect("write doc");
    ok(&acetone(&repo, &["schema", "apply", doc.to_str().unwrap()]));
    (dir, repo)
}

/// acetone-d5is.16: `put-edge` holds the rule that Cypher and `import` hold.
#[test]
fn put_edge_takes_the_discriminator_its_type_declares() {
    let (_dir, repo) = repo_for_put_edge();
    let put = |rtype: &str, disc: &[&str]| {
        let mut args = vec!["put-edge", "Doc", "1", rtype, "Doc", "2"];
        args.extend(disc);
        acetone(&repo, &args)
    };
    let refused = |rtype: &str, disc: &[&str], why: &str| {
        let out = put(rtype, disc);
        assert!(!out.status.success(), "{rtype} {disc:?}: {}", stdout(&out));
        assert!(stderr(&out).contains(why), "{}", stderr(&out));
    };
    refused("CITES", &[], "declares discriminator property \"run\"");
    refused("PLAIN", &["--disc", "x"], "declares no discriminator");
    refused("UNDECLARED", &["--disc", "x"], "unknown relationship type");
    refused(
        "UNDECLARED",
        &["--disc", "x", "--autodeclare"],
        "declares no discriminator",
    );
    refused(
        "DATED",
        &["--disc", "'2026-01-02'"],
        "cannot form relationship identity",
    );

    refused("COPIES", &["--disc", "null"], "cannot be null");
    refused("COPIES", &["--disc", "[1]"], "discriminator");
    refused("COPIES", &["--disc", "x"], "quote strings");
    refused("CITES", &["--disc", "7"], "cannot coerce int to string");

    let out = ok(&put("CITES", &["--disc", "'7'"]));
    assert_eq!(
        out,
        "put edge \"Doc\" [1] -\"CITES\"-> \"Doc\" [2] [\"7\"]\n"
    );
    // A negative number is not taken for an option.
    let out = ok(&put("COPIES", &["--disc", "-7"]));
    assert_eq!(out, "put edge \"Doc\" [1] -\"COPIES\"-> \"Doc\" [2] [-7]\n");
    // Another value is another relationship; the same value is the same one.
    ok(&put("CITES", &["--disc", "'8'"]));
    ok(&put("CITES", &["--disc", "'8'"]));
    let count = ok(&acetone(
        &repo,
        &[
            "query",
            "MATCH ()-[r:CITES]->() RETURN count(r) AS c",
            "--format",
            "json",
        ],
    ));
    assert!(count.contains('2'), "{count}");
    let out = ok(&put("PLAIN", &[]));
    assert_eq!(out, "put edge \"Doc\" [1] -\"PLAIN\"-> \"Doc\" [2]\n");
    assert!(ok(&acetone(&repo, &["fsck"])).contains("clean"));
}

/// acetone-d5is.17: a relationship stored without its discriminator, as
/// earlier versions let `put-edge` and `import` do, is named by `fsck`, and the
/// manual's repair mends the workspace but not the commit.
#[test]
fn fsck_names_a_relationship_without_its_discriminator() {
    use acetone_core::model::Value;
    use acetone_core::model::graph_keys::{EdgeKey, NodeKey};
    use acetone_core::model::records::EdgeRecord;

    let (_dir, repo) = repo_for_put_edge();
    ok(&acetone(
        &repo,
        &[
            "put-edge", "Doc", "2", "CITES", "Doc", "1", "--disc", "'sound'",
        ],
    ));
    ok(&acetone(
        &repo,
        &["put-edge", "Doc", "1", "PLAIN", "Doc", "2"],
    ));
    assert!(ok(&acetone(&repo, &["fsck"])).contains("clean"));
    {
        let library = acetone_core::graph::repo::Repository::open(&repo).expect("open");
        let doc = |id| NodeKey::new("Doc", vec![Value::Int(id)]).expect("key");
        let mut txn = library.begin_write().expect("begin");
        for rtype in ["CITES", "COPIES"] {
            let key = EdgeKey::new(doc(1), rtype, doc(2), Value::Null).expect("edge");
            let seen = [("seen".to_owned(), Value::String("May".into()))];
            txn.put_edge(&key, &EdgeRecord::new(seen.into()))
                .expect("put");
        }
        txn.save_unchecked().expect("save");
    }
    let advisories = |out: &str| -> Vec<String> {
        let lines = out.lines().filter(|l| l.starts_with("[advisory]"));
        lines.map(str::to_owned).collect()
    };
    let out = ok(&acetone(&repo, &["fsck"]));
    let found = advisories(&out);
    assert_eq!(found.len(), 2, "{out}");
    assert!(
        found[0].starts_with("[advisory] workspace refs/worktree/acetone/workspace / edges_fwd: "),
        "{out}"
    );
    assert!(
        found[0].contains(
            "relationship \"Doc\" [1] -\"CITES\"-> \"Doc\" [2] has no value for \"run\", the \
             discriminator its type declares; delete it and create it again with one"
        ),
        "{out}"
    );
    assert!(found[1].contains("has no value for \"n\""), "{out}");
    ok(&acetone(&repo, &["commit", "-m", "without"]));

    for (rtype, name) in [("CITES", "run"), ("COPIES", "n")] {
        let repair = format!(
            "MATCH (a:Doc {{id: 1}})-[r:{rtype}]->(b:Doc {{id: 2}}) WHERE r.{name} IS NULL \
             CREATE (a)-[:{rtype} {{{name}: 'x', seen: r.seen}}]->(b) DELETE r"
        );
        let out = ok(&acetone(&repo, &["query", &repair]));
        assert!(
            out.contains("1 relationship created, 1 relationship deleted"),
            "{out}"
        );
    }
    let kept = ok(&acetone(
        &repo,
        &[
            "query",
            "MATCH ()-[r]->() WHERE r.seen = 'May' RETURN type(r), r.run, r.n",
        ],
    ));
    assert!(kept.contains("2 rows"), "{kept}");
    let out = ok(&acetone(&repo, &["fsck"]));
    let found = advisories(&out);
    assert_eq!(found.len(), 2, "the commit keeps them: {out}");
    for line in &found {
        assert!(line.starts_with("[advisory] commit"), "{out}");
        assert!(
            line.contains("a commit cannot be corrected, only a later one"),
            "{out}"
        );
    }
}

/// An import without `--disc` left the discriminator's value in the record,
/// where a query shows the key's null instead. `fsck` gives the value, so that
/// the repair can keep it.
#[test]
fn fsck_gives_a_discriminator_that_only_the_record_holds() {
    use acetone_core::model::Value;
    use acetone_core::model::graph_keys::{EdgeKey, NodeKey};
    use acetone_core::model::records::EdgeRecord;

    let (_dir, repo) = repo_for_put_edge();
    {
        let library = acetone_core::graph::repo::Repository::open(&repo).expect("open");
        let doc = |id| NodeKey::new("Doc", vec![Value::Int(id)]).expect("key");
        let mut txn = library.begin_write().expect("begin");
        for (src, dst, run) in [
            (1, 2, Value::String("kept \u{202e}".into())),
            (2, 1, Value::Null),
        ] {
            let key = EdgeKey::new(doc(src), "CITES", doc(dst), Value::Null).expect("edge");
            let record = EdgeRecord::new([("run".to_owned(), run)].into());
            txn.put_edge(&key, &record).expect("put");
        }
        txn.save_unchecked().expect("save");
    }
    let shown = ok(&acetone(
        &repo,
        &[
            "query",
            "MATCH ()-[r:CITES]->() WHERE r.run IS NULL RETURN count(r) AS nulls",
        ],
    ));
    assert!(
        shown.contains("2 "),
        "a query cannot see the value: {shown}"
    );
    let with_value = "\"Doc\" [1] -\"CITES\"-> \"Doc\" [2] has no value for \"run\", the \
                      discriminator its type declares (it holds \"kept \\u{202e}\" as a \
                      property, which a query shows as null); ";
    let without = "\"Doc\" [2] -\"CITES\"-> \"Doc\" [1] has no value for \"run\", the \
                   discriminator its type declares; ";
    let out = ok(&acetone(&repo, &["fsck"]));
    let remedy = "delete it and create it again with";
    assert!(
        out.contains(&format!("{with_value}{remedy} that value\n")),
        "{out}"
    );
    assert!(out.contains(&format!("{without}{remedy} one\n")), "{out}");

    // Once committed, the commit is named with the value too.
    ok(&acetone(&repo, &["commit", "-m", "hidden"]));
    ok(&acetone(
        &repo,
        &["query", "MATCH ()-[r:CITES]->() DELETE r"],
    ));
    let out = ok(&acetone(&repo, &["fsck"]));
    let remedy = "a commit cannot be corrected, only a later one";
    assert!(out.contains(&format!("{with_value}{remedy}")), "{out}");
    assert!(out.contains(&format!("{without}{remedy}")), "{out}");
}

/// acetone-d5is.14: the refusal to change a discriminator in use names a
/// procedure that works. It used to say `migrate`, which cannot do it.
#[test]
fn the_refusal_to_change_a_discriminator_says_what_to_do() {
    let (dir, repo) = repo_for_put_edge();
    ok(&acetone(
        &repo,
        &["put-edge", "Doc", "1", "CITES", "Doc", "2", "--disc", "'a'"],
    ));
    let doc = dir.path().join("changed.json");
    std::fs::write(
        &doc,
        r#"{"relationship_types": [{"name": "CITES", "discriminator": "page"}]}"#,
    )
    .expect("write doc");
    let apply = ["schema", "apply", doc.to_str().unwrap()];
    for args in [&apply[..], &["declare-rel-type", "CITES"]] {
        let out = acetone(&repo, args);
        assert!(!out.status.success(), "{}", stdout(&out));
        let err = stderr(&out);
        assert!(
            err.contains(
                "Delete the relationships, change the declaration with `schema apply`, and \
                 create them again"
            ),
            "{err}"
        );
        assert!(!err.contains("migrate"), "{err}");
    }
    ok(&acetone(
        &repo,
        &["query", "MATCH ()-[r:CITES]->() DELETE r"],
    ));
    ok(&acetone(&repo, &apply));
    ok(&acetone(
        &repo,
        &["put-edge", "Doc", "1", "CITES", "Doc", "2", "--disc", "3"],
    ));
}
