//! What an import does with a repeated key, column or JSON member, and one
//! answer whatever the batch size (ADR-0110).

use std::fs;
use std::path::{Path, PathBuf};

use crate::common::{acetone, acetone_with_stdin, init, ok, refused};

const SIZES: [&str; 3] = ["1", "3", "1000000"];

fn repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    let schema = r#"{
        "labels": [{"name": "Host", "key": ["name"], "types": {"name": "string"}, "required": ["os"], "unique": ["ip"]}],
        "relationship_types": [{"name": "LINK"}, {"name": "SEEN", "discriminator": "by"}]
    }"#;
    ok(&acetone_with_stdin(
        &repo,
        &["schema", "apply", "-"],
        schema,
    ));
    ok(&acetone(&repo, &["commit", "-m", "schema"]));
    (dir, repo)
}

/// Write `text` beside the repository and give the arguments that import it.
fn import(repo: &Path, format: &str, text: &str, more: &[&str]) -> Vec<String> {
    let file = repo.with_file_name("source");
    fs::write(&file, text).expect("write");
    let file = file.to_str().expect("path");
    let args = [&["import", "-f", format, file], more].concat();
    args.into_iter().map(str::to_owned).collect()
}

fn run(repo: &Path, args: &[String]) -> std::process::Output {
    acetone(repo, &args.iter().map(String::as_str).collect::<Vec<_>>())
}

const HOST: [&str; 2] = ["--label", "Host"];

#[test]
fn hosts_can_swap_unique_values_at_every_batch_size() {
    for size in SIZES {
        let (_dir, repo) = repo();
        let base = "name,ip,os\na,1,x\nb,2,x\nc,3,x\n";
        ok(&run(&repo, &import(&repo, "csv", base, &HOST)));
        // `d` has its required property only in its second row.
        let swap = "name,ip,os\na,2,x\nd,4,\nc,5,x\ne,6,x\nb,1,x\nd,4,x\n";
        let more = [HOST[0], HOST[1], "--batch-size", size];
        let said = ok(&run(&repo, &import(&repo, "csv", swap, &more)));
        assert!(said.contains("imported 5 node(s) and 0 edge(s)"), "{said}");
        assert!(
            said.contains(
                "\n1 row(s) repeated the key of an earlier row; the last row for each key was used\n"
            ),
            "{said}"
        );
        let rows = "MATCH (h:Host) RETURN h.name, h.ip ORDER BY h.name";
        let rows = ok(&acetone(&repo, &["query", "-f", "csv", rows]));
        assert_eq!(rows, "h.name,h.ip\na,2\nb,1\nc,5\nd,4\ne,6\n");

        // Again: nothing changes, and the repeat is still said.
        let said = ok(&run(&repo, &import(&repo, "csv", swap, &more)));
        assert!(said.contains("no graph changes"), "{said}");
        assert!(said.contains("\n1 row(s) repeated"), "{said}");
    }
}

#[test]
fn a_source_that_leaves_a_breach_is_refused_alike_at_every_batch_size() {
    let source = "name,ip,os\nd,9,x\nc,9,x\nb,8,\nz,7,x\na,7,\n";
    let errors = SIZES.map(|size| {
        let (_dir, repo) = repo();
        let more = [HOST[0], HOST[1], "--batch-size", size];
        let error = refused(&run(&repo, &import(&repo, "csv", source, &more)));
        assert!(ok(&acetone(&repo, &["status"])).contains("nodes: 0"));
        error
    });
    assert!(errors[0].contains("4 constraint violations"), "{errors:?}");
    assert_eq!(errors[0], errors[1]);
    assert_eq!(errors[1], errors[2]);
}

#[test]
fn a_source_without_repeats_says_nothing_of_them() {
    let (_dir, repo) = repo();
    let source = "name,os\na,x\nb,x\n";
    let said = ok(&run(&repo, &import(&repo, "csv", source, &HOST)));
    assert!(!said.contains("repeated"), "{said}");
}

#[test]
fn a_repeated_column_or_member_is_refused() {
    let (_dir, repo) = repo();
    for (format, source, says) in [
        (
            "csv",
            "name,os,name\na,x,b\n",
            "the CSV header has the column \"name\" twice",
        ),
        ("csv", "name,os,,\na,x,,\n", "has the column \"\" twice"),
        (
            "ndjson",
            "{\"name\":\"a\",\"os\":\"x\"}\n\n{\"name\":\"b\",\"os\":\"x\",\"\\u006fs\":\"y\"}\n",
            "row 2 (line 3): the object has the key \"os\" twice",
        ),
        (
            "json",
            r#"[{"name":"a","name":"b","os":"x"}]"#,
            "row 1: the object has the key \"name\" twice",
        ),
        // One line holds one object, and nothing after it.
        (
            "ndjson",
            "{\"name\":\"a\",\"os\":\"x\"} {}\n",
            "row 1 (line 1)",
        ),
    ] {
        let error = refused(&run(&repo, &import(&repo, format, source, &HOST)));
        assert!(error.contains(says), "{source}: {error}");
        assert!(ok(&acetone(&repo, &["status"])).contains("nodes: 0"));
    }
}

#[test]
fn a_row_of_another_length_is_named_by_its_own_line() {
    let (_dir, repo) = repo();
    for (source, says) in [
        (
            "name,os\r\na,x\r\n\r\nb,x,y\r\n",
            "row 2 (line 4): the row has 3 column(s) and the header has 2",
        ),
        (
            "name,os\n\"a\nb\",x\nc\n",
            "row 2 (line 4): the row has 1 column(s) and the header has 2",
        ),
    ] {
        let error = refused(&run(&repo, &import(&repo, "csv", source, &HOST)));
        assert!(error.contains(says), "{error}");
    }
    // Text that is not UTF-8 is named the same way.
    let args = import(&repo, "csv", "", &HOST);
    fs::write(
        repo.with_file_name("source"),
        b"name,os\r\na,x\r\nb,\xff\r\n",
    )
    .expect("write");
    let error = refused(&run(&repo, &args));
    let says = "row 2 (line 3): column \"os\": the text is not valid UTF-8";
    assert!(error.contains(says), "{error}");
}

#[test]
fn one_column_can_name_both_endpoints_and_the_discriminator() {
    let (_dir, repo) = repo();
    let hosts = "name,os\na,x\nb,x\n";
    ok(&run(&repo, &import(&repo, "csv", hosts, &HOST)));
    let ends = ["--from", "Host=host", "--to", "Host=host"];
    let links = "host,note\na,self\nb,self\n";
    let more = [&["--edge", "LINK"], &ends[..]].concat();
    ok(&run(&repo, &import(&repo, "csv", links, &more)));
    let more = [&["--edge", "SEEN", "--disc", "host"], &ends[..]].concat();
    ok(&run(&repo, &import(&repo, "csv", links, &more)));
    let query = "MATCH (a)-[r]->(b) RETURN a.name, type(r), b.name, r.by, keys(r) \
                 ORDER BY type(r), a.name";
    assert_eq!(
        ok(&acetone(&repo, &["query", "-f", "csv", query])),
        "a.name,type(r),b.name,r.by,keys(r)\n\
         a,LINK,a,NULL,[note]\n\
         b,LINK,b,NULL,[note]\n\
         a,SEEN,a,a,\"[by, note]\"\n\
         b,SEEN,b,b,\"[by, note]\"\n"
    );
}

#[test]
fn a_full_branch_ref_makes_no_doubled_ref() {
    let (_dir, repo) = repo();
    let more = [HOST[0], HOST[1], "--branch", "refs/heads/x"];
    let source = "name,os\na,x\n";
    let error = refused(&run(&repo, &import(&repo, "csv", source, &more)));
    assert!(error.contains("refs/heads/x"), "{error}");
    assert_eq!(ok(&acetone(&repo, &["branch"])).trim(), "* main");
}
