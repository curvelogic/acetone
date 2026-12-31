//! End-to-end `acetone export` round-trip test (spec §9, acetone-6g5.2): a
//! graph exported and re-imported into a fresh repo reproduces identical map
//! roots (Invariant #1: identical content → identical roots).

use std::fs;
use std::path::Path;
use std::process::Output;

use acetone_core::graph::repo::Repository;

use crate::common::{acetone, init, stderr, stdout};

fn ok(o: Output, what: &str) {
    assert!(o.status.success(), "{what}: {}", stderr(&o));
}

/// Declare the Host/Software/RUNS schema and commit it.
fn declare_schema(repo: &Path) {
    ok(
        acetone(
            repo,
            &[
                "declare-label",
                "Host",
                "--key",
                "name",
                "--type",
                "name:string",
            ],
        ),
        "declare Host",
    );
    ok(
        acetone(
            repo,
            &[
                "declare-label",
                "Software",
                "--key",
                "name",
                "--type",
                "name:string",
            ],
        ),
        "declare Software",
    );
    ok(acetone(repo, &["declare-rel-type", "RUNS"]), "declare RUNS");
    // A declared index, so the round-trip also proves the `indexes` map is
    // rebuilt to an identical root on reimport (export omits it — Invariant #5).
    ok(
        acetone(
            repo,
            &[
                "declare-index",
                "host_os",
                "--label",
                "Host",
                "--property",
                "os",
            ],
        ),
        "declare index",
    );
    ok(acetone(repo, &["commit", "-m", "schema"]), "commit schema");
}

/// Populate a repo (nodes with mixed-typed properties via NDJSON, plus edges).
fn populate(repo: &Path, dir: &Path) {
    let hosts = dir.join("hosts.ndjson");
    fs::write(
        &hosts,
        "{\"name\":\"web1\",\"os\":\"linux\",\"cores\":8,\"up\":true}\n\
         {\"name\":\"db1\",\"os\":\"linux\",\"cores\":16,\"up\":false}\n",
    )
    .expect("write");
    ok(
        acetone(
            repo,
            &[
                "import",
                "--format",
                "ndjson",
                hosts.to_str().unwrap(),
                "--label",
                "Host",
            ],
        ),
        "import hosts",
    );

    let sw = dir.join("sw.ndjson");
    fs::write(&sw, "{\"name\":\"nginx\",\"version\":\"1.25\"}\n").expect("write");
    ok(
        acetone(
            repo,
            &[
                "import",
                "--format",
                "ndjson",
                sw.to_str().unwrap(),
                "--label",
                "Software",
            ],
        ),
        "import sw",
    );

    let edges = dir.join("edges.ndjson");
    fs::write(&edges, "{\"src\":\"web1\",\"dst\":\"nginx\"}\n").expect("write");
    ok(
        acetone(
            repo,
            &[
                "import",
                "--format",
                "ndjson",
                edges.to_str().unwrap(),
                "--edge",
                "RUNS",
                "--from",
                "Host=src",
                "--to",
                "Software=dst",
            ],
        ),
        "import edges",
    );
}

/// Import the exported tables from `exp` into a repo with the schema declared.
fn import_exported(repo: &Path, exp: &Path, ext: &str) {
    let node = |label: &str| exp.join(format!("nodes/{label}.{ext}"));
    let fmt = ext;
    ok(
        acetone(
            repo,
            &[
                "import",
                "--format",
                fmt,
                node("Host").to_str().unwrap(),
                "--label",
                "Host",
            ],
        ),
        "reimport Host",
    );
    ok(
        acetone(
            repo,
            &[
                "import",
                "--format",
                fmt,
                node("Software").to_str().unwrap(),
                "--label",
                "Software",
            ],
        ),
        "reimport Software",
    );
    ok(
        acetone(
            repo,
            &[
                "import",
                "--format",
                fmt,
                exp.join(format!("relationships/RUNS.{ext}"))
                    .to_str()
                    .unwrap(),
                "--edge",
                "RUNS",
                "--from",
                "Host=src",
                "--to",
                "Software=dst",
            ],
        ),
        "reimport edges",
    );
}

/// Assert two repos have identical node/edge/schema map roots.
pub fn assert_same_roots(a: &Path, b: &Path) {
    let ra = Repository::open(&a.join("repo")).expect("open a");
    let rb = Repository::open(&b.join("repo")).expect("open b");
    let ma = ra.workspace_manifest().expect("manifest a");
    let mb = rb.workspace_manifest().expect("manifest b");
    assert_eq!(ma.nodes, mb.nodes, "nodes map roots differ");
    assert_eq!(ma.edges_fwd, mb.edges_fwd, "edges_fwd roots differ");
    assert_eq!(ma.edges_rev, mb.edges_rev, "edges_rev roots differ");
    assert_eq!(ma.schema, mb.schema, "schema roots differ");
    // The derived index map, rebuilt on import, must also match (Invariant #5).
    assert_eq!(ma.indexes, mb.indexes, "index map roots differ");
}

fn round_trip(ext: &str) {
    let src = tempfile::tempdir().expect("tmp");
    let dst = tempfile::tempdir().expect("tmp");
    let src_repo = src.path().join("repo");
    let dst_repo = dst.path().join("repo");

    // Source graph.
    init(&src_repo);
    declare_schema(&src_repo);
    populate(&src_repo, src.path());

    // Export it.
    let exp = src.path().join("export");
    fs::create_dir_all(&exp).expect("mkdir");
    ok(
        acetone(
            &src_repo,
            &["export", "--format", ext, "--out", exp.to_str().unwrap()],
        ),
        "export",
    );

    // Fresh repo, same schema, import the export.
    init(&dst_repo);
    declare_schema(&dst_repo);
    import_exported(&dst_repo, &exp, ext);

    assert_same_roots(src.path(), dst.path());
}

#[test]
fn ndjson_round_trip_reproduces_identical_map_roots() {
    round_trip("ndjson");
}

#[test]
fn json_round_trip_reproduces_identical_map_roots() {
    round_trip("json");
}

#[test]
fn csv_round_trip_reproduces_identical_map_roots_for_string_properties() {
    // CSV cells are text, so without declared types only strings come back.
    let src = tempfile::tempdir().expect("tmp");
    let dst = tempfile::tempdir().expect("tmp");
    let src_repo = src.path().join("repo");
    let dst_repo = dst.path().join("repo");

    init(&src_repo);
    declare_schema(&src_repo);
    // String-only properties.
    let hosts = src.path().join("hosts.csv");
    fs::write(&hosts, "name,os,region\nweb1,linux,eu\ndb1,linux,us\n").expect("write");
    ok(
        acetone(
            &src_repo,
            &[
                "import",
                "--format",
                "csv",
                hosts.to_str().unwrap(),
                "--label",
                "Host",
            ],
        ),
        "import hosts",
    );
    let sw = src.path().join("sw.csv");
    fs::write(&sw, "name,version\nnginx,stable\n").expect("write");
    ok(
        acetone(
            &src_repo,
            &[
                "import",
                "--format",
                "csv",
                sw.to_str().unwrap(),
                "--label",
                "Software",
            ],
        ),
        "import sw",
    );
    let edges = src.path().join("edges.csv");
    fs::write(&edges, "src,dst\nweb1,nginx\n").expect("write");
    ok(
        acetone(
            &src_repo,
            &[
                "import",
                "--format",
                "csv",
                edges.to_str().unwrap(),
                "--edge",
                "RUNS",
                "--from",
                "Host=src",
                "--to",
                "Software=dst",
            ],
        ),
        "import edges",
    );

    let exp = src.path().join("export");
    fs::create_dir_all(&exp).expect("mkdir");
    ok(
        acetone(
            &src_repo,
            &["export", "--format", "csv", "--out", exp.to_str().unwrap()],
        ),
        "export",
    );

    init(&dst_repo);
    declare_schema(&dst_repo);
    import_exported(&dst_repo, &exp, "csv");

    assert_same_roots(src.path(), dst.path());
}

/// Every file under `dir`, as a sorted list of paths relative to it.
fn files(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let path = path.strip_prefix(root).expect("under root");
                out.push(path.display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// A repository with `schema` run as plumbing commands, and a place to export.
fn repo_with(schema: &[&[&str]]) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = dir.path().join("repo");
    init(&repo);
    for args in schema {
        ok(acetone(&repo, args), &args.join(" "));
    }
    let out = dir.path().join("out");
    (dir, repo, out)
}

fn export_to(repo: &Path, out: &Path) -> Output {
    acetone(
        repo,
        &["export", "-f", "csv", "-o", out.to_str().expect("path")],
    )
}

#[test]
fn a_label_and_a_relationship_type_never_share_a_file() {
    let (_dir, repo, out) = repo_with(&[
        &["declare-label", "rel-K", "--key", "id", "--type", "id:int"],
        &["declare-label", "K", "--key", "id", "--type", "id:int"],
        &["declare-rel-type", "K"],
        &["put-node", "rel-K", "1"],
        &["put-node", "K", "2"],
        &["put-edge", "K", "2", "K", "rel-K", "1"],
    ]);
    ok(export_to(&repo, &out), "export");
    assert_eq!(
        files(&out),
        [
            "acetone-export.json",
            "nodes/K.csv",
            "nodes/rel-K.csv",
            "relationships/K.csv"
        ]
    );
    let read = |name: &str| fs::read_to_string(out.join(name)).expect("read");
    assert_eq!(read("nodes/rel-K.csv"), "id\n1\n");
    assert_eq!(read("nodes/K.csv"), "id\n2\n");
    assert_eq!(read("relationships/K.csv"), "src,dst\n2,1\n");
}

#[test]
fn names_that_some_filesystems_take_for_one_stop_the_export_before_it_writes() {
    for (one, other) in [
        ("Host", "host"),
        ("STRASSE", "straße"),
        ("STRAẞE", "straße"),
        // Composed and decomposed, then in the other case as well.
        ("caf\u{e9}", "cafe\u{301}"),
        ("CAF\u{c9}", "cafe\u{301}"),
        // One letter with two marks, given in either order.
        ("\u{1fb4}", "\u{3b1}\u{345}\u{301}"),
    ] {
        for declare in [
            &["declare-label", "--key", "id", "--type", "id:string"][..],
            &["declare-rel-type"][..],
        ] {
            let with = |name: &'static str| -> Vec<&str> {
                [&declare[..1], &[name], &declare[1..]].concat()
            };
            let (_dir, repo, out) = repo_with(&[&with(one), &with(other)]);
            let run = export_to(&repo, &out);
            assert!(!run.status.success(), "{one} {other}: {}", stdout(&run));
            assert!(
                stderr(&run).contains("would share a file where file names ignore case"),
                "{}",
                stderr(&run)
            );
            assert!(!out.exists());
        }
    }
    // A label and a type may: they are in different directories.
    let (_dir, repo, out) = repo_with(&[
        &[
            "declare-label",
            "Host",
            "--key",
            "id",
            "--type",
            "id:string",
        ],
        &["declare-rel-type", "HOST"],
    ]);
    ok(export_to(&repo, &out), "export");
}

#[test]
fn an_export_that_cannot_be_placed_leaves_what_was_there() {
    let (_dir, repo, out) = repo_with(&[
        &["declare-label", "A", "--key", "id", "--type", "id:int"],
        &["declare-label", "AA", "--key", "id", "--type", "id:int"],
        &["declare-label", "B", "--key", "id", "--type", "id:int"],
        &["declare-rel-type", "R"],
        &["put-node", "A", "1"],
    ]);
    // `B`, moved into place after `A`, which replaces a file, and `AA`,
    // which does not, meets a directory.
    fs::create_dir_all(out.join("nodes/B.csv")).expect("mkdir");
    fs::write(out.join("nodes/A.csv"), "mine").expect("write");
    let run = export_to(&repo, &out);
    assert!(!run.status.success(), "{}", stdout(&run));
    assert_eq!(stdout(&run), "", "no table is reported as written");
    assert_eq!(files(&out), ["nodes/A.csv"]);
    assert_eq!(
        fs::read_to_string(out.join("nodes/A.csv")).expect("read"),
        "mine"
    );
    assert!(!out.join("relationships").exists());

    // Out of the way, the export replaces the file and leaves others alone.
    fs::remove_dir(out.join("nodes/B.csv")).expect("rmdir");
    fs::write(out.join("nodes/notes.txt"), "mine").expect("write");
    ok(export_to(&repo, &out), "export");
    assert_eq!(
        files(&out),
        [
            "acetone-export.json",
            "nodes/A.csv",
            "nodes/AA.csv",
            "nodes/B.csv",
            "nodes/notes.txt",
            "relationships/R.csv"
        ]
    );
    assert_eq!(
        fs::read_to_string(out.join("nodes/A.csv")).expect("read"),
        "id\n1\n"
    );
}

#[test]
fn a_failed_export_removes_the_parents_it_made() {
    // The name is too long for a file.
    let long = "L".repeat(300);
    let (dir, repo, _) =
        repo_with(&[&["declare-label", &long, "--key", "id", "--type", "id:string"]]);
    let run = export_to(&repo, &dir.path().join("p/q/r"));
    let why = stderr(&run);
    assert!(!run.status.success(), "{}", stdout(&run));
    assert!(why.contains("File name too long"), "{why}");
    assert!(!dir.path().join("p").exists());
}

/// Two places can be one file by a rule the names do not show. A link
/// between the two directories stands in for a filesystem's.
#[cfg(unix)]
#[test]
fn an_export_never_replaces_a_table_it_has_just_placed() {
    let (_dir, repo, out) = repo_with(&[
        &["declare-label", "K", "--key", "id", "--type", "id:int"],
        &["declare-rel-type", "K"],
        &["put-node", "K", "1"],
    ]);
    fs::create_dir_all(out.join("relationships")).expect("mkdir");
    fs::write(out.join("relationships/K.csv"), "mine").expect("write");
    std::os::unix::fs::symlink("relationships", out.join("nodes")).expect("link");
    let run = export_to(&repo, &out);
    assert!(!run.status.success(), "{}", stdout(&run));
    assert!(
        stderr(&run).contains("the table of \"K\" is in the same file here"),
        "{}",
        stderr(&run)
    );
    assert_eq!(
        fs::read_to_string(out.join("relationships/K.csv")).expect("read"),
        "mine"
    );
}

#[cfg(unix)]
#[test]
fn an_export_replaces_a_link_and_not_what_it_points_to() {
    let (dir, repo, out) = repo_with(&[
        &["declare-label", "K", "--key", "id", "--type", "id:int"],
        &["put-node", "K", "1"],
    ]);
    let target = dir.path().join("target.csv");
    fs::write(&target, "mine").expect("write");
    fs::create_dir_all(out.join("nodes")).expect("mkdir");
    std::os::unix::fs::symlink(&target, out.join("nodes/K.csv")).expect("link");
    ok(export_to(&repo, &out), "export");
    assert_eq!(fs::read_to_string(&target).expect("read"), "mine");
    let placed = out.join("nodes/K.csv");
    assert!(!placed.symlink_metadata().expect("stat").is_symlink());
    assert_eq!(fs::read_to_string(placed).expect("read"), "id\n1\n");
}

#[test]
fn stdout_holds_the_exported_table_alone() {
    let (_dir, repo, out) = repo_with(&[
        &["declare-label", "A", "--key", "id", "--type", "id:string"],
        &["declare-rel-type", "R"],
        &["query", "CREATE (a:A {id: ' x '})-[:R {note: 'end '}]->(a)"],
    ]);
    for (table, line, csv) in [
        (["--label", "A"], "exported 1 A node(s)\n", "id\n x \n"),
        (
            ["--edge", "R"],
            "exported 1 R edge(s)\n",
            "src,dst,note\n x , x ,end \n",
        ),
    ] {
        for format in ["csv", "json", "ndjson"] {
            let mut args = vec!["export", "-f", format];
            args.extend(table);
            let run = acetone(&repo, &args);
            assert_eq!(stderr(&run), line, "{format}");
            if format == "csv" {
                assert_eq!(stdout(&run), csv);
            } else {
                let value: serde_json::Value =
                    serde_json::from_str(&stdout(&run)).expect("stdout is one JSON value");
                assert!(!value.is_null());
            }
            // With the table in a file, stdout is free to say so.
            args.extend(["-o", out.to_str().expect("path")]);
            let run = acetone(&repo, &args);
            assert_eq!(stdout(&run), line);
        }
    }
}

#[test]
fn a_write_keeps_its_summary_out_of_json_and_csv() {
    let (_dir, repo, _out) =
        repo_with(&[&["declare-label", "A", "--key", "id", "--type", "id:int"]]);
    let run = |id: u8, tail: &str, format: &str| {
        let query = format!("CREATE (a:A {{id: {id}}}) {tail}");
        let out = acetone(&repo, &["query", "-f", format, &query]);
        ok(out.clone(), &query);
        (stdout(&out), stderr(&out))
    };
    let summary = "1 node created\n".to_owned();
    assert_eq!(
        run(1, "RETURN a.id", "csv"),
        ("a.id\n1\n".to_owned(), summary.clone())
    );
    let (json, err) = run(2, "RETURN a.id", "json");
    let json: serde_json::Value = serde_json::from_str(&json).expect("stdout is one JSON value");
    assert_eq!((json[0]["a.id"].as_i64(), err), (Some(2), summary.clone()));
    let (table, err) = run(3, "RETURN a.id", "table");
    assert!(table.ends_with("1 row\n1 node created\n"), "{table}");
    assert_eq!(err, "");
    // No rows: JSON still gives a document, and the table format only the summary.
    let (json, err) = run(4, "", "json");
    assert!(
        serde_json::from_str::<serde_json::Value>(&json).is_ok(),
        "{json}"
    );
    assert_eq!(err, summary);
    assert_eq!(run(5, "", "table"), (summary, String::new()));
}
