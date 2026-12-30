//! Every command that shows a graph, against one whose names and values were
//! chosen to mislead: an invisible character (U+200B), an override of the
//! reading direction (U+202E), a backtick, and text a spreadsheet would run.
//! `zero_width.rs` and `trojan_source.rs` look closely at a few commands;
//! this one goes over them all, so a new way of showing a graph belongs in
//! the list below.

use std::path::Path;
use std::process::{Command, Output, Stdio};

const LABEL: &str = "Ho\u{200b}\u{202e}`st";
const RTYPE: &str = "RU\u{200b}\u{202e}`NS";
const PROP: &str = "na\u{200b}\u{202e}`me";
const VALUE: &str = "=1+1\u{202e}";
const BRANCH: &str = "to\u{200b}\u{202e}pic";

fn run(repo: &Path, args: &[&str], stdin: Option<&[u8]>) -> Output {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_acetone"))
        .arg("--repo")
        .arg(repo)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run acetone");
    let mut pipe = child.stdin.take().unwrap();
    // The command may stop reading before the end.
    let _ = pipe.write_all(stdin.unwrap_or_default());
    drop(pipe);
    child.wait_with_output().unwrap()
}

fn ok(repo: &Path, args: &[&str]) -> String {
    let out = run(repo, args, None);
    let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    assert!(out.status.success(), "{args:?}: {text}");
    text
}

/// Two commits: the graph, then a change to it; a branch beside them.
fn hostile_repo(dir: &Path) {
    ok(dir, &["init"]);
    ok(dir, &["declare-label", LABEL, "--key", "id"]);
    ok(dir, &["commit", "-m", "schema"]);
    let prop = format!("{PROP}='{VALUE}'");
    ok(dir, &["put-node", LABEL, "'a'", "--prop", &prop]);
    ok(dir, &["put-node", LABEL, "'b'"]);
    let quoted = |name: &str| format!("`{}`", name.replace('`', "``"));
    ok(
        dir,
        &[
            "query",
            "--autodeclare",
            &format!(
                "MATCH (a:{l} {{id: 'a'}}), (b:{l} {{id: 'b'}}) CREATE (a)-[:{t} {{{p}: 'x'}}]->(b)",
                l = quoted(LABEL),
                t = quoted(RTYPE),
                p = quoted(PROP)
            ),
        ],
    );
    ok(dir, &["commit", "-m", &format!("`{VALUE}")]);
    ok(dir, &["branch", BRANCH]);
}

#[test]
fn no_command_shows_a_misleading_character() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    hostile_repo(dir);
    let all = "MATCH (n)-[r]->(m) RETURN n, r, m, labels(n), type(r), keys(n)";
    let alias = "MATCH (n) RETURN n.id AS `a\u{200b}\u{202e}b`";
    let out = tmp.path().join("tables");
    let commands: &[&[&str]] = &[
        &["report", "HEAD~1", "HEAD"],
        &["diff", "HEAD~1", "HEAD"],
        &["log"],
        &["status"],
        &["branch"],
        &["schema"],
        &["get-node", LABEL, "'a'"],
        &["list-nodes"],
        &["blame", LABEL, "'a'"],
        &["fsck"],
        &["query", all],
        &["query", "-f", "csv", all],
        &["query", alias],
        &["query", "-f", "csv", alias],
        &["export", "-f", "csv", "-o", out.to_str().unwrap()],
    ];
    for args in commands {
        let shown = ok(dir, args);
        for c in ['\u{200b}', '\u{202e}'] {
            assert!(!shown.contains(c), "{args:?} shows {c:?}:\n{shown}");
        }
    }
    // JSON keeps invisible characters, which are part of the data, and
    // escapes the ones that change how a line reads.
    for args in [
        &["report", "--json", "HEAD~1", "HEAD"][..],
        &["query", "-f", "json", all],
        &["export", "-f", "json", "--label", LABEL],
        &["export", "-f", "ndjson", "--label", LABEL],
    ] {
        let shown = ok(dir, args);
        assert!(!shown.contains('\u{202e}'), "{args:?}:\n{shown}");
        assert!(shown.contains("\\u202e"), "{args:?}:\n{shown}");
    }
}

/// The report keeps text from the graph inside code spans.
#[test]
fn the_report_quotes_what_the_graph_holds() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    hostile_repo(dir);
    let report = ok(dir, &["report", "HEAD~1", "HEAD"]);
    let label = r"``Ho\u{200b}\u{202e}`st``";
    assert!(
        report.contains(&format!("+ {label} `[\"a\"]`\n")),
        "{report}"
    );
    assert!(
        report.contains(&format!(
            "+ {label} `[\"a\"]` ``RU\\u{{200b}}\\u{{202e}}`NS`` \u{2192} {label} `[\"b\"]`\n"
        )),
        "{report}"
    );
    assert!(
        report.contains(r"`` `=1+1\u{202e} ``"),
        "the subject: {report}"
    );
}

/// Text that a spreadsheet would run as a formula is marked as text by
/// `query --format csv`, and by `export` when it is asked to; a plain export
/// stays exact.
#[test]
fn csv_for_a_spreadsheet_holds_no_formula() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    ok(dir, &["init"]);
    ok(dir, &["declare-label", "Cell", "--key", "id"]);
    for (id, value) in [
        ("a", "=1+1"),
        ("b", "+x"),
        ("c", "-x"),
        ("d", "@x"),
        ("e", "-5"),
        ("f", "a=b"),
        ("g", "=\"a\",b"),
    ] {
        ok(
            dir,
            &[
                "put-node",
                "Cell",
                &format!("'{id}'"),
                "--prop",
                &format!("v='{value}'"),
            ],
        );
    }
    let rows = "a,'=1+1\nb,'+x\nc,'-x\nd,'@x\ne,-5\nf,a=b\ng,\"'=\"\"a\"\",b\"\n";
    let query = "MATCH (c:Cell) RETURN c.id AS `=id`, c.v AS v ORDER BY c.id";
    assert_eq!(
        ok(dir, &["query", "-f", "csv", query]),
        format!("'=id,v\n{rows}")
    );
    let export = |extra: &[&str]| {
        ok(
            dir,
            &[&["export", "-f", "csv", "--label", "Cell"], extra].concat(),
        )
    };
    let marked = export(&["--spreadsheet"]);
    assert!(marked.starts_with(&format!("id,v\n{rows}")), "{marked}");
    let exact = export(&[]);
    assert!(
        exact.starts_with(&format!("id,v\n{}", rows.replace('\'', ""))),
        "{exact}"
    );

    let refused = run(
        dir,
        &["export", "-f", "json", "--label", "Cell", "--spreadsheet"],
        None,
    );
    assert!(!refused.status.success());
}

/// Provenance trailers come from an import or `--trailer`, never from the
/// text of a message.
#[test]
fn a_message_cannot_set_provenance() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    ok(dir, &["init"]);
    ok(dir, &["declare-label", "A", "--key", "id"]);
    let message = "subject\n\nAcetone-Source: elsewhere";
    let refused = run(dir, &["commit", "-m", message], None);
    assert!(!refused.status.success());
    let error = String::from_utf8(refused.stderr).unwrap();
    assert!(error.contains("--trailer"), "{error}");
    ok(dir, &["commit", "-m", "subject\n\nSigned-off-by: A"]);
    assert!(ok(dir, &["log"]).contains("Signed-off-by: A"));
}

/// `schema apply` reads a document up to a limit, from a file or a pipe.
#[test]
fn a_schema_document_has_a_size_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    ok(dir, &["init"]);
    let long = vec![b' '; 16 * 1024 * 1024 + 1];
    let file = dir.join("schema.json");
    std::fs::write(&file, &long).unwrap();
    for (source, stdin) in [(file.to_str().unwrap(), None), ("-", Some(&long[..]))] {
        let refused = run(dir, &["schema", "apply", source], stdin);
        assert!(!refused.status.success());
        let error = String::from_utf8(refused.stderr).unwrap();
        assert!(error.contains("over the 16 MiB limit"), "{error}");
    }
}
