//! End-to-end `acetone declare-index` / `reindex` tests over the real binary.

use crate::common::{acetone, init, ok, stderr, stdout};

#[test]
fn declare_index_reindex_and_fsck() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = dir.path().join("repo");
    init(&repo);

    // Schema + a couple of nodes.
    assert!(
        acetone(
            &repo,
            &[
                "declare-label",
                "Host",
                "--key",
                "name",
                "--type",
                "name:string"
            ]
        )
        .status
        .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "schema"]).status.success());
    assert!(
        acetone(
            &repo,
            &["put-node", "Host", "'web1'", "--prop", "region='eu'"]
        )
        .status
        .success()
    );
    assert!(
        acetone(
            &repo,
            &["put-node", "Host", "'db1'", "--prop", "region='us'"]
        )
        .status
        .success()
    );
    assert!(acetone(&repo, &["commit", "-m", "hosts"]).status.success());

    // Declare an index over existing nodes.
    let out = acetone(
        &repo,
        &[
            "declare-index",
            "host_region",
            "--label",
            "Host",
            "--property",
            "region",
        ],
    );
    assert!(out.status.success(), "declare-index: {}", stderr(&out));
    assert!(
        stdout(&out).contains("declared index"),
        "got: {}",
        stdout(&out)
    );
    assert!(acetone(&repo, &["commit", "-m", "index"]).status.success());

    // fsck clean (index consistent with nodes).
    let out = acetone(&repo, &["fsck"]);
    assert!(out.status.success(), "fsck: {}", stderr(&out));

    // reindex is a no-op on an already-consistent repo, and succeeds.
    let out = acetone(&repo, &["reindex"]);
    assert!(out.status.success(), "reindex: {}", stderr(&out));
    assert!(stdout(&out).contains("reindexed"), "got: {}", stdout(&out));

    // Still clean afterwards.
    assert!(acetone(&repo, &["fsck"]).status.success());
}

/// An index changes how a query finds its rows and never which rows. The
/// second query says the same as the first in a form no index can answer.
#[test]
fn an_indexed_query_answers_as_a_scan_does() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = dir.path().join("repo");
    init(&repo);
    let run = |args: &[&str]| ok(&acetone(&repo, args));
    let hosts = |region: &str| {
        let ask = |test: &str| {
            let query = format!("MATCH (h:Host) WHERE {test} RETURN h.name AS name ORDER BY name");
            run(&["query", "--format", "csv", &query])
        };
        let indexed = ask(&format!("h.region = '{region}'"));
        let scanned = ask(&format!("h.region + '' = '{region}'"));
        assert_eq!(indexed, scanned, "region {region}");
        indexed
            .lines()
            .skip(1)
            .map(String::from)
            .collect::<Vec<_>>()
    };

    // Without a type, a query for a string is always answered by a scan.
    run(&[
        "declare-label",
        "Host",
        "--key",
        "name",
        "--type",
        "name:string",
        "--type",
        "region:string",
    ]);
    run(&[
        "query",
        "UNWIND range(1, 30) AS i \
           CREATE (:Host {name: 'h' + toString(i), region: CASE i % 3 WHEN 0 THEN 'eu' ELSE 'us' END})",
    ]);
    run(&[
        "declare-index",
        "by_region",
        "--label",
        "Host",
        "--property",
        "region",
    ]);
    assert_eq!(hosts("eu").len(), 10);
    assert_eq!(hosts("us").len(), 20);

    // Writes after the index is declared: a changed value, a new node, a
    // value taken away and a deleted node.
    for write in [
        "MATCH (h:Host {name: 'h3'}) SET h.region = 'ap'",
        "CREATE (:Host {name: 'new', region: 'ap'})",
        "MATCH (h:Host {name: 'h6'}) REMOVE h.region",
        "MATCH (h:Host {name: 'h9'}) DELETE h",
    ] {
        run(&["query", write]);
        for region in ["eu", "us", "ap"] {
            hosts(region);
        }
    }
    run(&["commit", "-m", "writes"]);
    assert_eq!(hosts("ap"), ["h3", "new"]);
    assert_eq!(
        hosts("eu"),
        ["h12", "h15", "h18", "h21", "h24", "h27", "h30"]
    );
    assert_eq!(hosts("us").len(), 20);
}
