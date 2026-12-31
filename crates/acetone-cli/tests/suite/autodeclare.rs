//! End-to-end relationship-type autodeclare through the shipped binary
//! (`acetone-nc91`, ADR-0060): the opt-in flag lets a CLI write coin a
//! predicate on demand, the coined type round-trips through `schema`, and
//! the default path still refuses — the criterion-3 CLI round-trip.

use crate::common::{acetone, conflicted_merge, init, ok, refused, shell, stderr, stdout};

/// A repository with an `Entity` label and two nodes, built through the CLI.
fn seeded_repo(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let repo = dir.path().join("repo");
    init(&repo);
    let declare = acetone(&repo, &["declare-label", "Entity", "--key", "id"]);
    assert!(declare.status.success(), "{}", stderr(&declare));
    for id in ["1", "2"] {
        let add = acetone(&repo, &["put-node", "Entity", id]);
        assert!(add.status.success(), "{}", stderr(&add));
    }
    repo
}

/// The one number that `query`, returned as `found`, gives.
fn found(repo: &std::path::Path, query: &str) -> i64 {
    let csv = ok(&acetone(repo, &["query", "--format", "csv", query]));
    let value = csv.lines().nth(1).expect("a row");
    value.parse().unwrap_or_else(|_| panic!("{csv}"))
}

const COIN: &str = "MATCH (a:Entity {id: 1}), (b:Entity {id: 2}) \
                    CREATE (a)-[:MENTORS]->(b)";

#[test]
fn without_the_flag_an_unknown_type_refuses_with_guidance() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let out = acetone(&repo, &["query", COIN]);
    assert!(!out.status.success(), "must refuse without --autodeclare");
    let err = stderr(&out);
    assert!(
        err.contains("unknown relationship type") && err.contains("declare-rel-type"),
        "guidance must name the declare command: {err}"
    );
}

#[test]
fn the_flag_coins_the_type_and_it_round_trips() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);

    let out = acetone(&repo, &["query", "--autodeclare", COIN]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = format!("{}{}", stdout(&out), stderr(&out));
    assert!(
        text.contains("autodeclared relationship type") && text.contains("MENTORS"),
        "the coinage must be announced: {text}"
    );

    // Round-trip: `schema` lists the coined type.
    let schema = acetone(&repo, &["schema"]);
    assert!(schema.status.success(), "{}", stderr(&schema));
    assert!(
        stdout(&schema).contains("MENTORS"),
        "schema must list the coined type: {}",
        stdout(&schema)
    );

    // And a plain query — no flag — matches through it.
    let read = acetone(
        &repo,
        &[
            "query",
            "MATCH (:Entity {id: 1})-[:MENTORS]->(b) RETURN b.id",
            "--format",
            "csv",
        ],
    );
    assert!(read.status.success(), "{}", stderr(&read));
    assert_eq!(stdout(&read), "b.id\n2\n");
}

/// A coining write that stages no data must say so honestly — the
/// summary string is coupled to the session's advisory prefix (PR #245
/// review), and this assertion is what keeps the two in step.
#[test]
fn a_coining_no_op_write_reports_the_schema_change() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let out = acetone(
        &repo,
        &[
            "query",
            "--autodeclare",
            "MATCH (a:Entity {id: 999}) CREATE (a)-[:GHOST]->(a)",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("(no data changes; schema changed)"),
        "the summary must not claim '(no changes)': {}",
        stdout(&out)
    );
}

#[test]
fn the_flag_never_coins_on_a_read() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let out = acetone(
        &repo,
        &["query", "--autodeclare", "MATCH ()-[r:NEVER]->() RETURN r"],
    );
    assert!(!out.status.success(), "a read must not coin");
    assert!(stderr(&out).contains("unknown relationship type"));
    let schema = acetone(&repo, &["schema"]);
    assert!(
        !stdout(&schema).contains("NEVER"),
        "no schema mutation on a read: {}",
        stdout(&schema)
    );
}

#[test]
fn the_shell_meta_command_toggles_coinage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let script = format!(
        ":autodeclare on\n{COIN};\n:autodeclare off\nMATCH (a:Entity {{id: 2}}), (b:Entity {{id: 1}}) CREATE (a)-[:UNSANCTIONED]->(b);\n"
    );
    let out = shell(&repo, &script);
    let text = format!("{}{}", stdout(&out), stderr(&out));
    assert!(
        text.contains("autodeclared relationship type") && text.contains("MENTORS"),
        "shell coinage must announce: {text}"
    );
    assert!(
        text.contains("unknown relationship type"),
        "after :autodeclare off the coinage must refuse again: {text}"
    );
    let schema = acetone(&repo, &["schema"]);
    assert!(stdout(&schema).contains("MENTORS"));
    assert!(!stdout(&schema).contains("UNSANCTIONED"));
}

/// acetone-3r0z.3 (ADR-0126): `put-edge` holds the rule that Cypher does.
#[test]
fn put_edge_refuses_an_undeclared_type_unless_asked_to_declare_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let put = |more: &[&str]| {
        let edge = ["put-edge", "Entity", "1", "my type", "Entity", "2"];
        acetone(&repo, &[&edge[..], more].concat())
    };
    let error = refused(&put(&[]));
    assert!(
        error.contains(
            "unknown relationship type \"my type\" (not declared in the schema): declare it \
             first, with `acetone declare-rel-type 'my type'`, or give --autodeclare"
        ),
        "{error}"
    );
    assert!(ok(&acetone(&repo, &["status"])).contains("edges: 0"));

    // stdout is the relationship alone, for a script.
    let out = put(&["--autodeclare", "--json"]);
    let edge: serde_json::Value = serde_json::from_str(&ok(&out)).expect("JSON");
    assert_eq!(edge["rel_type"], "my type");
    let note = "autodeclared relationship type \"my type\"";
    assert!(stderr(&out).contains(note), "{}", stderr(&out));
    assert!(ok(&acetone(&repo, &["schema"])).contains("my type"));
    let read = "MATCH ()-[r:`my type`]->() RETURN count(r) AS found";
    assert_eq!(found(&repo, read), 1);
    assert!(ok(&acetone(&repo, &["fsck"])).contains("fsck: clean"));

    // It is declared now, so neither run declares anything.
    assert_eq!(stderr(&put(&[])), "");
    assert_eq!(stderr(&put(&["--autodeclare"])), "");
}

/// A type can be missing from the schema because its declarations are in
/// conflict, and a new one would settle that without a word.
#[test]
fn put_edge_declares_nothing_during_a_merge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    ok(&acetone(&repo, &["commit", "-m", "base"]));
    conflicted_merge(
        &repo,
        &[],
        &[&["declare-rel-type", "R", "--type", "w:int"]],
        &[&["declare-rel-type", "R", "--type", "w:string"]],
    );
    for more in [&[][..], &["--autodeclare"]] {
        let edge = ["put-edge", "Entity", "1", "R", "Entity", "2"];
        let error = refused(&acetone(&repo, &[&edge[..], more].concat()));
        let advice = "finish the merge, then declare it if it is still not declared";
        assert!(error.contains(advice), "{error}");
        assert!(error.contains("a merge is in progress"), "{error}");
        assert!(!error.contains("declare-rel-type"), "{error}");
    }
    let conflicts = "CALL acetone.conflicts() YIELD kind RETURN count(*) AS found";
    assert_eq!(found(&repo, conflicts), 1);
}

/// `import` holds it too, for a source file and for a whole-graph export.
#[test]
fn import_refuses_an_undeclared_type_unless_asked_to_declare_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    ok(&acetone(&repo, &["commit", "-m", "seed"]));
    let source = dir.path().join("mentors.ndjson");
    std::fs::write(&source, "{\"a\":1,\"b\":2}\n{\"a\":2,\"b\":1}\n").expect("write");
    let import = |more: &[&str]| {
        let source = source.to_str().expect("path");
        let args = [
            "import", "-f", "ndjson", source, "--edge", "MENTORS", "--from", "Entity=a", "--to",
            "Entity=b",
        ];
        acetone(&repo, &[&args[..], more].concat())
    };
    let error = refused(&import(&[]));
    assert!(
        error.contains(
            "row 1 (line 1): unknown relationship type \"MENTORS\": declare it before importing, \
             with `acetone declare-rel-type MENTORS`, or import with --autodeclare"
        ),
        "{error}"
    );
    assert!(ok(&acetone(&repo, &["status"])).contains("clean"));

    let out = ok(&import(&["--autodeclare"]));
    assert!(out.contains("2 edge(s)"), "{out}");
    let note = "autodeclared relationship type \"MENTORS\"";
    assert!(out.contains(note), "{out}");
    assert!(ok(&acetone(&repo, &["status"])).contains("clean"));
    let log = ok(&acetone(&repo, &["log", "--oneline"]));
    assert_eq!(log.lines().count(), 2, "one commit has both: {log}");
    let read = "MATCH ()-[r:MENTORS]->() RETURN count(r) AS found";
    assert_eq!(found(&repo, read), 2);

    // An export from a graph that an earlier version wrote: its manifest does
    // not declare the type that a table holds.
    let export = dir.path().join("export");
    let export = export.to_str().expect("path");
    ok(&acetone(&repo, &["export", "-f", "json", "--out", export]));
    let manifest = std::path::Path::new(export).join("acetone-export.json");
    let text = std::fs::read_to_string(&manifest).expect("manifest");
    let mut json: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    json["schema"]["relationship_types"] = serde_json::json!([]);
    std::fs::write(&manifest, json.to_string()).expect("write");
    let other = tempfile::tempdir().expect("tempdir");
    let fresh = other.path().join("repo");
    init(&fresh);
    let error = refused(&acetone(&fresh, &["import", export]));
    assert!(
        error.contains("unknown relationship type \"MENTORS\""),
        "{error}"
    );
    let out = ok(&acetone(&fresh, &["import", export, "--autodeclare"]));
    assert!(out.contains(note), "{out}");
    crate::export::assert_same_roots(dir.path(), other.path());
}

/// One branch renames a type, and the other adds a relationship of the old one.
/// The merge stops with a conflict on the relationship, whichever side did the
/// rename, and each way on that it gives works (acetone-3r0z.7, ADR-0131).
#[test]
fn a_relationship_of_a_renamed_type_is_a_conflict() {
    // The rename commits, so give the branch something more to commit.
    let rename: &[&[&str]] = &[
        &["rename-rel-type", "OLD", "NEW", "-m", "rename"],
        &["put-node", "Entity", "3"],
    ];
    let add: &[&[&str]] = &[&["put-edge", "Entity", "1", "OLD", "Entity", "2"]];
    let declare: &[&[&str]] = &[&["declare-rel-type", "OLD"], &["commit", "-m", "done"]];
    let delete: &[&[&str]] = &[
        &["query", "MATCH ()-[r]->() WHERE type(r) = 'OLD' DELETE r"],
        &["commit", "-m", "done"],
    ];
    for (ours, theirs) in [(rename, add), (add, rename)] {
        for (way_on, left) in [(declare, 1), (delete, 0)] {
            let dir = tempfile::tempdir().expect("tempdir");
            let repo = seeded_repo(&dir);
            let run = |args: &[&str]| ok(&acetone(&repo, args));
            let base: &[&[&str]] = &[
                &["declare-rel-type", "OLD"],
                &["put-edge", "Entity", "2", "OLD", "Entity", "1"],
            ];
            let merged = conflicted_merge(&repo, base, ours, theirs);
            let named = "relationship \"Entity\" [1] -\"OLD\"-> \"Entity\" [2] is of a type \
                         that the merged schema no longer declares; declare it again with \
                         `acetone declare-rel-type OLD`, or delete the relationship";
            assert!(merged.contains(named), "{merged}");
            assert!(merged.contains("1 conflict(s)"), "{merged}");
            let rows = run(&[
                "query",
                "CALL acetone.conflicts() YIELD kind, label, property, base, ours, theirs, \
                 node, entity RETURN kind, label, coalesce(property, base, ours, theirs, node) \
                 IS NULL AS bare, entity.rel_type AS rtype, entity.src.key[0] AS src",
                "--format",
                "csv",
            ]);
            assert_eq!(
                rows.lines().skip(1).collect::<Vec<_>>(),
                ["rel-undeclared-type,OLD,true,OLD,1"],
                "{rows}"
            );
            let report = run(&["report", "main", "other", "--json"]);
            let report: serde_json::Value = serde_json::from_str(&report).expect("JSON");
            let end = |id: i64| serde_json::json!({"label": "Entity", "key": [id]});
            assert_eq!(
                report["conflicts"]["items"],
                serde_json::json!([{
                    "kind": "rel-undeclared-type", "rel_type": "OLD", "src": end(1),
                    "dst": end(2), "disc": null, "property": null, "base": null,
                    "ours": null, "theirs": null,
                }]),
                "{report}"
            );
            let error = refused(&acetone(&repo, &["commit", "-m", "too soon"]));
            assert!(error.contains(named), "{error}");
            let fsck = run(&["fsck"]);
            let advice = "which the schema does not declare; resolve the merge's conflicts, \
                          then declare it if it is still not declared";
            assert!(fsck.contains(advice), "{fsck}");

            for step in way_on {
                run(step);
            }
            assert!(run(&["fsck"]).contains("fsck: clean"));
            let of = |rtype: &str| {
                let read = "MATCH ()-[r]->() WHERE type(r) = 'TYPE' RETURN count(r) AS found";
                found(&repo, &read.replace("TYPE", rtype))
            };
            assert_eq!((of("OLD"), of("NEW")), (left, 1));
            if left == 1 {
                run(&["rename-rel-type", "OLD", "NEW", "-m", "again"]);
                assert_eq!((of("OLD"), of("NEW")), (0, 2));
            }
        }
    }
}

/// A command that a message suggests names the same thing when it is pasted
/// into a shell, whatever is in the name (acetone-3r0z.8).
#[cfg(unix)]
#[test]
fn a_suggested_command_survives_the_shell() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = seeded_repo(&dir);
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).expect("mkdir");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_acetone"), bin.join("acetone")).expect("link");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").expect("PATH"));
    let paste = |message: &str| {
        let from = message.find("`acetone declare-").expect("a command") + 1;
        let command = &message[from..];
        // The command ends at the last backtick: a name may hold one.
        let command = &command[..command.rfind('`').expect("its end")];
        let command = command.replace("<property>", "id");
        let out = std::process::Command::new("bash")
            .args(["-c", &command])
            .env("PATH", &path)
            .current_dir(&repo)
            .output()
            .expect("bash");
        assert!(out.status.success(), "{command}: {}", stderr(&out));
    };
    for name in [
        "plain",
        "two words",
        "$HOME `id` \"$(id)\" \\ !!",
        "it's",
        "-m",
        "caf\u{e9}",
        "e\u{1b}[31m'\\\u{202e}1",
    ] {
        let edge = ["put-edge", "--", "Entity", "1", name, "Entity", "2"];
        let error = refused(&acetone(&repo, &edge));
        assert!(
            !error.contains('\u{1b}') && !error.contains('\u{202e}'),
            "{error:?}"
        );
        paste(&error);
        ok(&acetone(&repo, &edge));

        let node = ["put-node", "--", name, "1"];
        paste(&refused(&acetone(&repo, &node)));
        ok(&acetone(&repo, &node));
    }
}
