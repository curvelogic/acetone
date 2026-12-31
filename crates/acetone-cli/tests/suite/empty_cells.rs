//! An empty CSV cell is an absent property, and `""` is the empty string
//! (ADR-0109).

use std::fs;
use std::path::Path;

use crate::common::{acetone, acetone_with_stdin, init, ok, refused, stdout};
use crate::export::assert_same_roots;

const SCHEMA: &str = r#"{
    "labels": [{"name": "Host", "key": ["name"],
        "types": {"name": "string", "os": "string", "cores": "int", "up": "bool",
                  "seen": "date", "tags": "list", "load": "float"}}],
    "relationship_types": [
        {"name": "LINK", "types": {"note": "string", "speed": "int"}},
        {"name": "SEEN", "discriminator": "by", "types": {"by": "string"}}
    ]
}"#;

fn declare(repo: &Path) {
    init(repo);
    ok(&acetone_with_stdin(repo, &["schema", "apply", "-"], SCHEMA));
    ok(&acetone(repo, &["commit", "-m", "schema"]));
}

/// The arguments that import `file` as hosts, or as `LINK` or `SEEN`.
fn import<'a>(format: &'a str, file: &'a Path, kind: &'a str) -> Vec<&'a str> {
    let mut args = vec!["import", "--format", format, file.to_str().unwrap()];
    match kind {
        "Host" => args.extend(["--label", kind]),
        _ => args.extend(["--edge", kind, "--from", "Host=src", "--to", "Host=dst"]),
    }
    if kind == "SEEN" {
        args.extend(["--disc", "disc"]);
    }
    args
}

#[test]
fn a_sparse_typed_csv_reads_back_to_the_same_roots() {
    let from = tempfile::tempdir().expect("tempdir");
    let to = tempfile::tempdir().expect("tempdir");
    let repo = from.path().join("repo");
    declare(&repo);
    let hosts = from.path().join("hosts.ndjson");
    fs::write(
        &hosts,
        r#"{"name":"a","os":"linux","cores":8,"up":true,"seen":{"$type":"date","days":1},"tags":[""],"load":0.5}
{"name":"b"}
{"name":"","os":""}
{"name":"\"","os":"\"\"","tags":[]}
{"name":"c, d\r\n","load":1.0}
"#,
    )
    .expect("write");
    ok(&acetone(&repo, &import("ndjson", &hosts, "Host")));
    let links = from.path().join("links.ndjson");
    fs::write(
        &links,
        r#"{"src":"a","dst":"b","speed":10}
{"src":"a","dst":"","note":""}
{"src":"","dst":"b"}
"#,
    )
    .expect("write");
    ok(&acetone(&repo, &import("ndjson", &links, "LINK")));
    let seen = from.path().join("seen.ndjson");
    fs::write(
        &seen,
        r#"{"src":"a","dst":"b","disc":""}
{"src":"a","dst":"b","disc":"x","extra":""}
"#,
    )
    .expect("write");
    ok(&acetone(&repo, &import("ndjson", &seen, "SEEN")));

    let out = from.path().join("out");
    ok(&acetone(
        &repo,
        &["export", "--format", "csv", "--out", out.to_str().unwrap()],
    ));
    let copy = to.path().join("repo");
    declare(&copy);
    ok(&acetone(
        &copy,
        &import("csv", &out.join("nodes/Host.csv"), "Host"),
    ));
    for kind in ["LINK", "SEEN"] {
        let file = out.join(format!("relationships/{kind}.csv"));
        ok(&acetone(&copy, &import("csv", &file, kind)));
    }
    assert_same_roots(from.path(), to.path());
}

#[test]
fn a_table_of_one_empty_key_keeps_its_row() {
    // Unquoted, the row would be a blank line, which a CSV reader skips.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    declare(&repo);
    let file = dir.path().join("h.ndjson");
    fs::write(&file, "{\"name\":\"\"}\n").expect("write");
    ok(&acetone(&repo, &import("ndjson", &file, "Host")));
    let out = acetone(&repo, &["export", "--format", "csv", "--label", "Host"]);
    assert_eq!(ok(&out), "name\n\"\"\n");
    let csv = dir.path().join("h.csv");
    fs::write(&csv, stdout(&out)).expect("write");
    let again = ok(&acetone(&repo, &import("csv", &csv, "Host")));
    assert!(
        again.contains("no change") || again.contains("nothing"),
        "{again}"
    );
}

#[test]
fn quoted_and_empty_cells_differ_whatever_the_line_ends() {
    for eol in ["\n", "\r\n"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        declare(&repo);
        let csv = dir.path().join("h.csv");
        let rows = [
            "\u{feff}name,os,cores,note",
            "a,,,",
            "",
            "b,\"\",8,\"\"",
            "c,\"x",
            "\",,\"\"",
            "\"d\",\"\",\"8\",",
        ];
        // The last row has no line end.
        fs::write(&csv, rows.join(eol)).expect("write");
        ok(&acetone(&repo, &import("csv", &csv, "Host")));
        let got = ok(&acetone(
            &repo,
            &[
                "query",
                "--format",
                "json",
                "MATCH (h:Host) RETURN h.name AS n, keys(h) AS k, h.os = '' AS os ORDER BY n",
            ],
        ));
        let rows: Vec<&str> = got
            .lines()
            .map(|l| l.trim().trim_end_matches(','))
            .collect();
        assert_eq!(
            rows[1..5],
            [
                r#"{"n": "a", "k": ["name"], "os": null}"#,
                r#"{"n": "b", "k": ["cores", "name", "note", "os"], "os": true}"#,
                r#"{"n": "c", "k": ["name", "note", "os"], "os": false}"#,
                r#"{"n": "d", "k": ["cores", "name", "os"], "os": true}"#,
            ],
            "{got}"
        );
    }
}

#[test]
fn an_empty_cell_does_not_meet_a_key_or_a_required_property() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    ok(&acetone(
        &repo,
        &[
            "declare-label",
            "Host",
            "--key",
            "name",
            "--type",
            "name:string",
            "--require",
            "os",
        ],
    ));
    ok(&acetone_with_stdin(
        &repo,
        &["schema", "apply", "-"],
        r#"{"relationship_types": [{"name": "SEEN", "discriminator": "by"}]}"#,
    ));
    ok(&acetone(&repo, &["commit", "-m", "schema"]));
    let csv = dir.path().join("t.csv");
    let run = |text: &str, kind: &str| {
        fs::write(&csv, text).expect("write");
        acetone(&repo, &import("csv", &csv, kind))
    };
    for (text, kind, says) in [
        ("name,os\na,x\n,x\n", "Host", "row 2 (line 3)"),
        ("name,os\na,x\nb,\n", "Host", "\"os\""),
        ("src,dst,disc\n,a,x\n", "SEEN", "\"src\""),
        (
            "src,dst,disc\na,a,\n",
            "SEEN",
            "must supply a non-null value",
        ),
    ] {
        let error = refused(&run(text, kind));
        assert!(error.contains(says), "{text:?}: {error}");
    }
    ok(&run("name,os\na,\"\"\n\"\",x\n", "Host"));
    ok(&run("src,dst,disc\na,\"\",\"\"\n", "SEEN"));
}

#[test]
fn a_null_from_json_is_absent_too() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    declare(&repo);
    let file = dir.path().join("h.json");
    let run = |text: &str| {
        fs::write(&file, text).expect("write");
        acetone(&repo, &import("json", &file, "Host"))
    };
    ok(&run(r#"[{"name": "a"}, {"name": "b", "os": "x"}]"#));
    let again = ok(&run(
        r#"[{"name": "a", "os": null, "cores": null}, {"name": "b", "os": "x"}]"#,
    ));
    assert!(again.contains("no graph changes"), "{again}");
    let node = ok(&acetone(&repo, &["get-node", "Host", "'a'", "--json"]));
    assert!(node.contains(r#""properties": {}"#), "{node}");

    let refusal = acetone(
        &repo,
        &[
            "declare-label",
            "Host",
            "--key",
            "name",
            "--type",
            "name:string",
            "--require",
            "os",
        ],
    );
    assert!(refused(&refusal).contains("\"os\""));
    ok(&run(r#"[{"name": "a", "os": "y"}]"#));
    ok(&acetone(
        &repo,
        &[
            "declare-label",
            "Host",
            "--key",
            "name",
            "--type",
            "name:string",
            "--require",
            "os",
        ],
    ));
    ok(&acetone(&repo, &["commit", "-m", "require os"]));
    let error = refused(&run(r#"[{"name": "c", "os": null}]"#));
    assert!(error.contains("missing required property"), "{error}");
}
