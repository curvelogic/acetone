//! The size limits on keys and values (ADR-0137) at the command line and the
//! daemon.

use serde_json::json;

use crate::common::{
    Daemon, acetone, hello, init, ok, read_frame, refused, terminal, verb, write_frame,
};

const VALUE: usize = acetone_model::MAX_ENTRY_VALUE_BYTES;
const KEY: usize = acetone_model::MAX_ENTRY_KEY_BYTES;

#[test]
fn import_and_a_query_refuse_a_node_that_is_too_large() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    ok(&acetone(
        &repo,
        &["declare-label", "Doc", "--key", "id", "--type", "id:string"],
    ));
    ok(&acetone(&repo, &["commit", "-m", "schema"]));
    let count = || {
        ok(&acetone(
            &repo,
            &["query", "MATCH (d:Doc) RETURN count(d)", "-f", "json"],
        ))
    };
    let none = count();

    let import = |id: &str, body: usize| {
        let row = json!({"id": id, "body": "x".repeat(body)});
        let rows = format!("{}\n{row}\n", json!({"id": "small", "body": ""}));
        let file = dir.path().join("docs.ndjson");
        std::fs::write(&file, rows).expect("write");
        let file = file.to_str().expect("UTF-8");
        acetone(
            &repo,
            &["import", "--format", "ndjson", "--label", "Doc", file],
        )
    };
    let error = refused(&import("big", VALUE));
    assert!(
        error.contains(r#"node "Doc" ["big"] is too large"#),
        "{error}"
    );
    assert!(error.contains(r#"part is property "body""#), "{error}");
    let error = refused(&import(&"k".repeat(KEY), 1));
    assert!(
        error.contains("the key of node") && error.len() < 500,
        "{error}"
    );
    assert!(error.contains(r#"part is property "id""#), "{error}");
    assert_eq!(count(), none, "nothing of a refused import is kept");

    // One of ordinary text just within the limit goes in, and out by the daemon.
    ok(&import("big", VALUE - 64));
    let socket = dir.path().join("s");
    let _daemon = Daemon::start(&repo, &socket, &[], &[]);
    let mut s = hello(&socket);
    let query = |text: &str, params| {
        let params = json!({"cypher": text, "parameters": params});
        json!({"id": 1, "verb": "query", "params": params})
    };
    let read = "MATCH (d:Doc {id: 'big'}) RETURN d.body";
    write_frame(&mut s, &query(read, json!({})));
    let row = read_frame(&mut s);
    let body = row["row"]["values"][0].as_str().expect("the body");
    assert_eq!(body.len(), VALUE - 64);
    assert!(terminal(&mut s).get("ok").is_some());
    let write = "CREATE (:Doc {id: 'more', body: $body})";
    let frame = verb(&mut s, query(write, json!({"body": "x".repeat(VALUE)})));
    let message = frame["error"]["message"].as_str().expect("refused");
    assert!(message.contains("is too large to store"), "{message}");
}
