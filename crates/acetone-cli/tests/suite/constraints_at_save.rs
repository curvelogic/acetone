//! Every command that writes or declares is refused for a breach by the save
//! (ADR-0129): in the same words, and leaving nothing behind.

use crate::common::{acetone, init, ok, stderr};

const SHARED: &str = r#"UNIQUE "Host"."ip" value 1 shared by 2 nodes: "Host" ["a"], "Host" ["b"]"#;
const NO_TIER: &str = r#"node "Host" ["a"] is missing required property "tier""#;
const NODE_TYPE: &str =
    r#"node "Host" ["a"] property "ip" is declared string but holds a int value"#;
const REL_TYPE: &str = r#"relationship "Host" ["a"] -"LINK"-> "Host" ["a"] property "mbps" is declared string but holds a int value"#;

#[test]
fn every_command_refuses_a_breach_in_the_same_words() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = dir.path().join("repo");
    init(&repo);
    let run = |args: &[&str]| acetone(&repo, args);
    let host = [
        "declare-label",
        "Host",
        "--key",
        "name",
        "--type",
        "name:string",
    ];
    let host = |more: &[&'static str]| [&host[..], more].concat();
    ok(&run(&host(&["--unique", "ip"])));
    ok(&run(&["declare-rel-type", "LINK"]));
    ok(&run(&["put-node", "Host", "'a'", "--prop", "ip=1"]));
    let link = "MATCH (a:Host {name: 'a'}) CREATE (a)-[:LINK {mbps: 1}]->(a)";
    ok(&run(&["query", link]));

    let document = dir.path().join("schema.json");
    let host_def = r#"{"name": "Host", "key": ["name"], "types": {"name": "string", "ip": "string"}, "required": ["tier"]}"#;
    std::fs::write(&document, format!(r#"{{"labels": [{host_def}]}}"#)).expect("write");
    let apply = ["schema", "apply", document.to_str().expect("path")];

    let before = ok(&run(&["export", "--format", "json", "--label", "Host"]));
    let schema = ok(&run(&["schema"]));
    let cases: [(&[&str], &str, &[&str]); 6] = [
        (
            &["query", "CREATE (:Host {name: 'b', ip: 1})"],
            "line 1, column 8: ",
            &[SHARED],
        ),
        (
            &["put-node", "Host", "'b'", "--prop", "ip=1"],
            r#"cannot put node "Host" ["b"]: "#,
            &[SHARED],
        ),
        (
            &host(&["--require", "tier"]),
            r#"cannot declare label "Host": "#,
            &[NO_TIER],
        ),
        (
            &host(&["--type", "ip:string"]),
            r#"cannot declare label "Host": "#,
            &[NODE_TYPE],
        ),
        (
            &["declare-rel-type", "LINK", "--type", "mbps:string"],
            r#"cannot declare relationship type "LINK": "#,
            &[REL_TYPE],
        ),
        (
            &apply,
            "cannot apply the schema document: ",
            &[NO_TIER, NODE_TYPE],
        ),
    ];
    for (args, opens, breaches) in cases {
        let out = run(args);
        let said = stderr(&out);
        assert!(!out.status.success(), "{args:?}");
        assert!(said.contains(opens), "{args:?}: {said}");
        for breach in breaches {
            assert!(said.contains(breach), "{args:?}: {said}");
        }
    }
    assert_eq!(
        ok(&run(&["export", "--format", "json", "--label", "Host"])),
        before
    );
    assert_eq!(ok(&run(&["schema"])), schema);
}
