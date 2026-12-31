//! A whole-graph export describes itself, and `import <dir>` rebuilds the
//! graph from it alone (ADR-0111).

use std::fs;
use std::path::{Path, PathBuf};

use acetone_core::graph::Repository;
use acetone_core::model::records::NodeRecord;
use serde_json::{Value as Json, json};

use crate::common::{
    Daemon, acetone, acetone_with_stdin, declare_as_0_7_0, hello, init, ok, read_frame, refused,
    stderr, verb, write_frame,
};
use crate::export::assert_same_roots;

const SCHEMA: &str = r#"{
    "labels": [
        {"name": "Host", "key": ["site", "name"], "types": {"site": "string", "name": "string", "cores": "int"},
         "required": ["cores"], "unique": ["serial"]},
        {"name": "Team", "key": ["name"]},
        {"name": "Note", "surrogate": true},
        {"name": "Unused", "key": ["id"], "types": {"id": "int"}}
    ],
    "relationship_types": [
        {"name": "OWNS", "types": {"since": "date"}},
        {"name": "SEEN", "discriminator": "at", "types": {"at": "int"}},
        {"name": "NEVER"}
    ],
    "indexes": [{"name": "host-cores", "label": "Host", "properties": ["cores"]}]
}"#;

/// Composite keys, secondary labels, a surrogate key, parallel relationships,
/// a type between several pairs of labels, and properties with the names that
/// an export gives its own columns.
const GRAPH: [&str; 5] = [
    "CREATE (:Host {site: 'x', name: 'a', cores: 8, serial: 's1', labels: 'mine'}), \
     (:Host {site: 'x', name: 'b', cores: 2, load: 1.0, tags: ['p', 'q']}), \
     (:Host {site: 'y', name: 'a', cores: 1, serial: ''}), \
     (:Team {name: 'ops'}), (:Team {name: 7}), (:Note {text: 'n'})",
    "MATCH (t:Team {name: 'ops'}), (h:Host) CREATE (t)-[:OWNS {src: 1, `dst.site`: 2, dst: 3}]->(h)",
    "MATCH (t:Team {name: 'ops'}), (u:Team {name: 7}), (n:Note) \
     CREATE (t)-[:OWNS]->(u), (u)-[:OWNS {note: ''}]->(t), (u)-[:OWNS]->(n)",
    "MATCH (a:Host {site: 'x', name: 'a'}), (b:Host {site: 'x', name: 'b'}) \
     CREATE (a)-[:SEEN {at: 1}]->(b), (a)-[:SEEN {at: 2, disc: true}]->(b), (b)-[:SEEN {at: 1}]->(b)",
    "MATCH (t:Team {name: 7}) SET t.big = 9007199254740993",
];

/// Give the last node of each label that is `Host`, `Team` or `P` other
/// labels. Only the library can: Cypher has no way to write them.
fn add_labels(repo: &Path) {
    let repo = Repository::open(repo).expect("open");
    let nodes = repo.workspace_snapshot().expect("snapshot").nodes();
    let nodes = nodes.expect("nodes");
    let mut txn = repo.begin_write().expect("begin");
    for (label, more) in [("Host", "Spare"), ("Team", "Spare"), ("P", "Q,\"1")] {
        if let Some((key, record)) = nodes.iter().rfind(|(key, _)| key.label() == label) {
            let labels = [more.to_owned(), "Old".to_owned()];
            let record = NodeRecord::new(labels, record.properties().clone());
            txn.put_node(key, &record).expect("put");
        }
    }
    txn.save().expect("save");
}

/// A repository in a directory of its own, with `schema` and `queries` run,
/// other labels put on some nodes, and all of it committed. A `Team` whose key
/// has no type is as an earlier version declared it (ADR-0136).
fn graph(schema: &str, queries: &[&str]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    if schema.contains(r#"{"name": "Team", "key": ["name"]}"#) {
        declare_as_0_7_0(&repo, "Team", &["name"], &[]);
    }
    ok(&acetone_with_stdin(
        &repo,
        &["schema", "apply", "-"],
        schema,
    ));
    for query in queries {
        ok(&acetone(&repo, &["query", query]));
    }
    add_labels(&repo);
    ok(&acetone(&repo, &["commit", "-m", "graph"]));
    (dir, repo)
}

fn empty() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    (dir, repo)
}

fn export(repo: &Path, format: &str, out: &Path) -> String {
    let out = out.to_str().expect("path");
    ok(&acetone(repo, &["export", "-f", format, "-o", out]))
}

fn import(repo: &Path, from: &Path, more: &[&str]) -> std::process::Output {
    let mut args = vec!["import", from.to_str().expect("path")];
    args.extend(more);
    acetone(repo, &args)
}

fn manifest(out: &Path) -> Json {
    let text = fs::read_to_string(out.join("acetone-export.json")).expect("manifest");
    serde_json::from_str(&text).expect("JSON")
}

/// Export a small graph, put `change` on its manifest, and give the refusal of
/// its import. Nothing of it may stay.
fn refusal(change: impl FnOnce(&mut Json, &Path)) -> String {
    let (dir, repo) = graph(SCHEMA, &GRAPH);
    let out = dir.path().join("out");
    export(&repo, "json", &out);
    let mut doc = manifest(&out);
    change(&mut doc, &out);
    fs::write(out.join("acetone-export.json"), doc.to_string()).expect("write");
    let (_to, target) = empty();
    let error = refused(&import(&target, &out, &[]));
    let status = ok(&acetone(&target, &["status"]));
    assert!(
        status.contains("nodes: 0, edges: 0, schema entries: 0"),
        "{status}"
    );
    error
}

#[test]
fn an_export_rebuilds_the_graph_in_an_empty_repository() {
    let (from, repo) = graph(SCHEMA, &GRAPH);
    for format in ["json", "ndjson"] {
        for batch in ["1", "1000"] {
            let out = from.path().join(format!("{format}-{batch}"));
            export(&repo, format, &out);
            let (to, target) = empty();
            let said = ok(&import(&target, &out, &["--batch-size", batch]));
            assert!(
                said.starts_with("imported 6 node(s) and 9 edge(s)"),
                "{said}"
            );
            assert_same_roots(from.path(), to.path());
            // The label that had no type for its key still has none.
            let fsck = ok(&acetone(&target, &["fsck"]));
            assert!(
                fsck.contains(r#"label "Team" gives no type to "name" in its key"#)
                    && fsck.contains("0 error(s), 1 advisory(ies)"),
                "{fsck}"
            );
            // One commit, and a second import changes nothing.
            let log = ok(&acetone(&target, &["log", "--json"]));
            let log: Json = serde_json::from_str(&log).expect("JSON");
            assert_eq!(log.as_array().map(Vec::len), Some(1), "{log}");
            let said = ok(&import(&target, &out, &[]));
            assert!(
                said.starts_with("import produced no graph changes"),
                "{said}"
            );
        }
    }
}

#[test]
fn a_csv_export_rebuilds_a_graph_whose_types_are_declared() {
    let schema = r#"{
        "labels": [{"name": "P", "key": ["x", "y"], "types": {"x": "int", "y": "float", "on": "date"}}],
        "relationship_types": [{"name": "R", "discriminator": "k", "types": {"k": "int"}}]
    }"#;
    let (from, repo) = graph(
        schema,
        &["CREATE (a:P {x: 1, y: 1.0, s: ''}), (b:P {x: 1, y: 2.5}), \
             (a)-[:R {k: 1}]->(b), (a)-[:R {k: 2, s: 'x'}]->(b)"],
    );
    let out = from.path().join("out");
    export(&repo, "csv", &out);
    let (to, target) = empty();
    ok(&import(&target, &out, &[]));
    assert_same_roots(from.path(), to.path());
}

#[test]
fn the_manifest_says_what_each_column_is() {
    let (dir, repo) = graph(SCHEMA, &GRAPH);
    let out = dir.path().join("out");
    let said = export(&repo, "json", &out);
    assert!(
        said.contains("exported 0 edge(s)"),
        "a type without any: {said}"
    );
    assert!(said.ends_with("acetone-export.json\n"), "{said}");
    let doc = manifest(&out);
    assert_eq!(doc["acetone_export"], 1);
    assert_eq!(doc["format"], "json");
    let schema = ok(&acetone(&repo, &["schema", "--json"]));
    assert_eq!(
        doc["schema"],
        serde_json::from_str::<Json>(&schema).expect("JSON")
    );
    assert_eq!(
        doc["nodes"][0],
        json!({"file": "nodes/Host.json", "label": "Host", "labels": "_labels"})
    );
    let relationships = doc["relationships"].as_array().expect("list");
    assert_eq!(relationships.len(), 4, "{doc:#}");
    assert_eq!(
        relationships[0],
        json!({"file": "relationships/OWNS/Team/Host.json", "type": "OWNS",
               "from": {"label": "Team", "columns": ["_src"]},
               "to": {"label": "Host", "columns": ["_dst.site", "dst.name"]}})
    );
    assert_eq!(
        relationships[3],
        json!({"file": "relationships/SEEN.json", "type": "SEEN", "disc": "_disc",
               "from": {"label": "Host", "columns": ["src.site", "src.name"]},
               "to": {"label": "Host", "columns": ["dst.site", "dst.name"]}})
    );
}

#[test]
fn an_import_adds_to_a_schema_and_never_changes_it() {
    let (dir, repo) = graph(SCHEMA, &GRAPH);
    let out = dir.path().join("out");
    export(&repo, "json", &out);

    // What else the target has stays, and `--branch` keeps it all apart.
    let (_to, target) = graph(
        r#"{"labels": [{"name": "Team", "key": ["name"]}, {"name": "Mine", "key": ["id"], "types": {"id": "int"}}]}"#,
        &["CREATE (:Mine {id: 1}), (:Team {name: 'ops', was: 1})"],
    );
    ok(&import(&target, &out, &["--branch", "restored"]));
    let status = ok(&acetone(&target, &["status"]));
    assert!(
        status.contains("nodes: 2, edges: 0, schema entries: 2"),
        "{status}"
    );
    ok(&acetone(&target, &["checkout", "restored"]));
    let status = ok(&acetone(&target, &["status"]));
    assert!(
        status.contains("nodes: 7, edges: 9, schema entries: 9"),
        "{status}"
    );

    let (_to, target) = graph(
        r#"{"labels": [{"name": "Team", "key": ["name"], "types": {"name": "string"}, "required": ["lead"]}]}"#,
        &[],
    );
    let error = refused(&import(&target, &out, &[]));
    assert!(
        error.contains("declares label \"Team\" differently from this repository"),
        "{error}"
    );
    let status = ok(&acetone(&target, &["status"]));
    assert!(status.contains("workspace: clean"), "{status}");
    assert!(
        status.contains("nodes: 0, edges: 0, schema entries: 1"),
        "{status}"
    );
}

#[test]
fn a_set_that_is_not_whole_is_refused() {
    let (dir, repo) = graph(SCHEMA, &GRAPH);
    let out = dir.path().join("out");
    export(&repo, "json", &out);
    // Whatever stops an export, its manifest must not list a mixed set. Here
    // the last table's place is taken, and all that was there is put back.
    let before = fs::read(out.join("acetone-export.json")).expect("read");
    ok(&acetone(&repo, &["query", "CREATE (:Team {name: 'new'})"]));
    fs::remove_file(out.join("relationships/SEEN.json")).expect("remove");
    fs::create_dir(out.join("relationships/SEEN.json")).expect("mkdir");
    let path = out.to_str().expect("path");
    refused(&acetone(&repo, &["export", "-f", "json", "-o", path]));
    assert_eq!(
        fs::read(out.join("acetone-export.json")).expect("read"),
        before
    );

    let (_to, target) = empty();
    let error = refused(&import(&target, &out, &[]));
    assert!(error.contains("relationships/SEEN.json"), "{error}");
    fs::remove_file(out.join("acetone-export.json")).expect("remove");
    let error = refused(&import(&target, &out, &[]));
    assert!(
        error.contains("not a complete whole-graph export"),
        "{error}"
    );
}

#[test]
fn a_manifest_is_held_to_its_directory() {
    let error = refusal(|doc, out| {
        fs::copy(out.join("nodes/Team.json"), out.join("../Team.json")).expect("copy");
        doc["nodes"][2]["file"] = json!("../Team.json");
    });
    assert!(error.contains("outside its directory"), "{error}");
    let error = refusal(|doc, out| {
        let path = out.join("nodes/Team.json");
        doc["nodes"][2]["file"] = json!(path.to_str().expect("path"));
    });
    assert!(error.contains("outside its directory"), "{error}");
    let error = refusal(|doc, out| {
        fs::rename(out.join("nodes/Team.json"), out.join("../Team.json")).expect("move");
        std::os::unix::fs::symlink("../../Team.json", out.join("nodes/Team.json")).expect("link");
        doc["nodes"][2]["file"] = json!("nodes/Team.json");
    });
    assert!(error.contains("outside its directory"), "{error}");
    let error = refusal(|doc, _| doc["nodes"][2]["file"] = json!("nodes"));
    assert!(error.contains("is not a file"), "{error}");
}

#[test]
fn a_manifest_that_is_not_understood_is_refused() {
    let error = refusal(|doc, _| doc["acetone_export"] = json!(2));
    assert!(error.contains("layout version 2"), "{error}");
    let error = refusal(|doc, _| doc["nodes"][0]["lables"] = json!("x"));
    assert!(error.contains("unknown field \"lables\""), "{error}");
    let error = refusal(|doc, _| doc["format"] = json!("xml"));
    assert!(error.contains("xml"), "{error}");
    let error = refusal(|doc, _| {
        doc["relationships"][3]["to"]["columns"] = json!([]);
    });
    assert!(error.contains("key"), "{error}");
}

#[test]
fn an_error_names_the_table_and_the_row() {
    let error = refusal(|_, out| {
        let path = out.join("nodes/Host.json");
        let text = fs::read_to_string(&path).expect("read");
        fs::write(&path, text.replace("\"cores\": 2", "\"cores\": \"two\"")).expect("write");
    });
    assert!(
        error.contains("nodes/Host.json: row 2: column \"cores\""),
        "{error}"
    );
    // A name from the manifest reaches a terminal with nothing live in it.
    let error = refusal(|doc, out| {
        let name = "nodes/\u{1b}[31m.json";
        fs::write(out.join(name), "[1]").expect("write");
        doc["nodes"][0]["file"] = json!(name);
    });
    assert!(!error.contains('\u{1b}'), "{error:?}");
    assert!(error.contains("[31m.json"), "{error:?}");
}

#[test]
fn an_export_for_a_spreadsheet_does_not_read_back() {
    let (dir, repo) = graph(SCHEMA, &GRAPH);
    let out = dir.path().join("out");
    let path = out.to_str().expect("path");
    ok(&acetone(
        &repo,
        &["export", "-f", "csv", "--spreadsheet", "-o", path],
    ));
    let (_to, target) = empty();
    let error = refused(&import(&target, &out, &[]));
    assert!(error.contains("--spreadsheet"), "{error}");
}

#[test]
fn one_table_keeps_labels_and_composite_keys() {
    let (dir, repo) = graph(SCHEMA, &GRAPH);
    for format in ["json", "csv"] {
        let hosts = dir.path().join("hosts");
        let hosts = hosts.to_str().expect("path");
        let said = ok(&acetone(
            &repo,
            &["export", "-f", "json", "-l", "Host", "-o", hosts],
        ));
        assert_eq!(
            said,
            "exported 3 Host node(s); to import their other labels, add --labels _labels\n"
        );
        let same = "import produced no graph changes; nothing to commit\n";
        let args = [
            "import", "-f", "json", hosts, "-l", "Host", "--labels", "_labels",
        ];
        assert_eq!(ok(&acetone(&repo, &args)), same);

        let teams = dir.path().join("teams.csv");
        fs::write(&teams, "name,kinds\nops,\"[\"\"Spare\"\",\"\"Old\"\"]\"\n").expect("write");
        let teams = teams.to_str().expect("path");
        let args = [
            "import", "-f", "csv", teams, "-l", "Team", "--labels", "kinds",
        ];
        assert_eq!(ok(&acetone(&repo, &args)), same);
        let args = [
            "import", "-f", "csv", teams, "-l", "Team", "--labels", "kind",
        ];
        assert!(refused(&acetone(&repo, &args)).contains("no column \"kind\""));
        for bad in ["[1]", "[\"\"]", "x"] {
            let quoted = bad.replace('"', "\"\"");
            fs::write(teams, format!("name,kinds\nops,\"{quoted}\"\n")).expect("write");
            let args = [
                "import", "-f", "csv", teams, "-l", "Team", "--labels", "kinds",
            ];
            let error = refused(&acetone(&repo, &args));
            assert!(error.contains("row 1 (line 2)"), "{bad}: {error}");
        }

        ok(&acetone(
            &repo,
            &["query", "MATCH ()-[s:SEEN]->() REMOVE s.disc"],
        ));
        let _ = acetone(&repo, &["commit", "-m", "no disc"]);
        let seen = dir.path().join("seen");
        let seen = seen.to_str().expect("path");
        ok(&acetone(
            &repo,
            &["export", "-f", format, "--edge", "SEEN", "-o", seen],
        ));
        let mut args = vec!["import", "-f", format, seen, "--edge", "SEEN"];
        args.extend([
            "--from",
            "Host=src.site,src.name",
            "--to",
            "Host=dst.site,dst.name",
        ]);
        args.extend(["--disc", "disc"]);
        assert_eq!(ok(&acetone(&repo, &args)), same, "{format}");
    }
}

#[test]
fn one_table_is_refused_where_nothing_says_what_its_columns_are() {
    let (_dir, repo) = graph(SCHEMA, &GRAPH);
    let error = refused(&acetone(&repo, &["export", "-f", "csv", "--edge", "OWNS"]));
    assert!(error.contains("\"Team\" to \"Host\""), "{error}");
    let error = refused(&acetone(&repo, &["export", "-f", "csv", "--edge", "SEEN"]));
    assert!(error.contains("a property named \"disc\""), "{error}");
}

#[test]
fn a_directory_takes_no_mapping_and_a_file_needs_a_format() {
    let (dir, repo) = graph(SCHEMA, &GRAPH);
    let out = dir.path().join("out");
    export(&repo, "json", &out);
    let error = refused(&import(&repo, &out, &["-f", "json"]));
    assert!(error.contains("leave out --format"), "{error}");
    let error = refused(&import(
        &repo,
        &out.join("nodes/Team.json"),
        &["-l", "Team"],
    ));
    assert!(error.contains("needs --format"), "{error}");
}

#[test]
fn a_type_as_a_file_and_one_as_a_directory_do_not_meet() {
    let (dir, repo) = graph(
        r#"{"labels": [{"name": "A", "key": ["id"], "types": {"id": "int"}},
                       {"name": "B", "key": ["id"], "types": {"id": "int"}}],
            "relationship_types": [{"name": "R"}, {"name": "R.json"}]}"#,
        &[
            "CREATE (a:A {id: 1}), (b:B {id: 1}), (a)-[:R]->(b), (a)-[:`R.json`]->(b), (b)-[:`R.json`]->(a)",
        ],
    );
    let out = dir.path().join("out");
    let run = acetone(
        &repo,
        &["export", "-f", "json", "-o", out.to_str().expect("path")],
    );
    assert!(
        refused(&run).contains("would share a file"),
        "{}",
        stderr(&run)
    );
    assert!(!out.exists());
    // In the other format they are two names.
    export(&repo, "csv", &out);
}

#[test]
fn the_daemon_says_what_import_has_to_be_told() {
    let (dir, repo) = graph(SCHEMA, &GRAPH);
    let socket = dir.path().join("s");
    let _daemon = Daemon::start(&repo, &socket, &[], &[]);
    let mut s = hello(&socket);
    write_frame(
        &mut s,
        &json!({"id": 1, "verb": "export", "params": {"format": "json"}}),
    );
    let mut tables = Vec::new();
    let mut hosts = String::new();
    loop {
        let frame = read_frame(&mut s);
        if let Some(table) = frame.get("table") {
            tables.push(table.clone());
        } else if let Some(chunk) = frame.get("chunk") {
            if tables.len() == 1 {
                hosts += chunk.as_str().expect("text");
            }
        } else {
            assert_eq!(frame["ok"]["tables"], 9, "{frame}");
            break;
        }
    }
    assert_eq!(
        tables[0],
        json!({"kind": "nodes", "name": "Host", "rows": 3, "labels": "_labels"})
    );
    assert_eq!(
        tables[5],
        json!({"kind": "edges", "name": "OWNS", "rows": 3,
               "from": {"label": "Team", "columns": ["_src"]},
               "to": {"label": "Host", "columns": ["_dst.site", "dst.name"]}}),
        "{tables:#?}"
    );

    write_frame(
        &mut s,
        &json!({"id": 2, "verb": "import",
                "params": {"format": "json", "label": "Host", "labels": "_labels"}}),
    );
    write_frame(&mut s, &json!({"id": 2, "chunk": hosts}));
    let done = verb(&mut s, json!({"id": 2, "chunk_end": true}));
    assert_eq!(done["ok"]["imported"], false, "{done}");
    let one = verb(
        &mut s,
        json!({"id": 3, "verb": "export", "params": {"format": "json", "label": "Host"}}),
    );
    assert_eq!(one["ok"], json!({"rows": 3, "labels": "_labels"}));
}

/// Import holds a row to every label its column names (ADR-0130), and an
/// export of what it took imports again, rules and labels with it.
#[test]
fn a_table_answers_to_every_label_it_names() {
    const RULES: &str = r#"{"labels": [
        {"name": "Host", "key": ["id"], "types": {"id": "string"}},
        {"name": "Audited", "key": ["ref"], "types": {"ref": "int", "n": "int", "f": "float", "id": "int"},
         "required": ["by"], "unique": ["tag"]}
    ]}"#;
    let (dir, repo) = empty();
    ok(&acetone_with_stdin(&repo, &["schema", "apply", "-"], RULES));
    ok(&acetone(&repo, &["commit", "-m", "rules"]));
    let table = dir.path().join("hosts.csv");
    let load = |rows: &str| {
        fs::write(&table, format!("id,by,tag,n,f,labels\n{rows}")).expect("write");
        import(
            &repo,
            &table,
            &["-f", "csv", "-l", "Host", "--labels", "labels"],
        )
    };
    let audited = r#""[""Audited""]""#;
    // The key is as `Host` declares it, a string, which `Audited` refuses.
    let error = refused(&load(&format!("1,ann,a,5,2,{audited}\n")));
    assert!(
        error.contains(r#""id" is declared int by its label "Audited" but holds a string"#),
        "{error}"
    );
    ok(&acetone(
        &repo,
        &["declare-label", "Host", "--key", "id", "--type", "id:int"],
    ));
    ok(&acetone(&repo, &["commit", "-m", "key"]));

    ok(&load(&format!("1,ann,a,5,2,{audited}\n2,,a,five,,[]\n")));
    // Converted as `Audited` declares, but only where a row bears it.
    let node = |id| ok(&acetone(&repo, &["get-node", "Host", id]));
    let (one, two) = (node("1"), node("2"));
    assert!(
        one.contains(r#""n": 5"#) && one.contains(r#""f": 2.0"#),
        "{one}"
    );
    assert!(two.contains(r#""n": "five""#), "{two}");

    let error = refused(&load(&format!("3,,b,,,{audited}\n4,bob,a,,,{audited}\n")));
    for part in [
        r#""Host" [3] is missing required property "by", required by its label "Audited""#,
        r#"UNIQUE "Audited"."tag" value "a" shared by 2 nodes: "Host" [1], "Host" [4]"#,
    ] {
        assert!(error.contains(part), "{error}");
    }
    let error = refused(&load(&format!("5,bob,c,five,,{audited}\n")));
    assert!(
        error.contains(r#""five" is not a valid int (declared by its label "Audited")"#),
        "{error}"
    );
    let error = refused(&load("x,bob,c,1,,[]\n"));
    assert!(error.contains(r#""x" is not a valid int"#), "{error}");
    assert!(!error.contains("by its label"), "{error}");

    for format in ["json", "csv"] {
        let out = dir.path().join(format);
        export(&repo, format, &out);
        let (to, target) = empty();
        ok(&import(&target, &out, &[]));
        assert_same_roots(dir.path(), to.path());
    }
}
