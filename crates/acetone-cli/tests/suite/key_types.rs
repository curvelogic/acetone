//! Every key property has a type (ADR-0136): each surface that declares a label
//! refuses one without, and what `fsck` says to do about an old one works.

use std::path::Path;

use acetone_model::schema::{LabelDef, PropertyType, SchemaEntry};
use serde_json::json;

use crate::common::{
    Daemon, acetone, acetone_with_stdin, declare_as_0_7_0, hello, init, ok, paste, refused, shell,
    stderr, store_schema_as_0_7_0, terminal, write_frame,
};

fn schema(repo: &Path) -> String {
    ok(&acetone(repo, &["schema"]))
}

#[test]
fn every_surface_refuses_an_untyped_key_in_the_same_words() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    declare_as_0_7_0(&repo, "Host", &["id"], &[]);
    ok(&acetone(&repo, &["query", "CREATE (:Host {id: 1})"]));
    let before = schema(&repo);
    let doc = r#"{"labels": [{"name": "Host", "key": ["id"], "required": ["id"]}]}"#;
    let new = r#"{"labels": [{"name": "New", "key": ["id"]}]}"#;
    let old_says = r#"label "Host" needs a type for every property of its key: declare "id" int, which takes every value stored (`--type id:int`, or "types" in a schema document)"#;
    let new_says = r#"label "New" needs a type for every property of its key: declare what "id" holds (`--type 'id:<type>'`, or "types" in a schema document; types are bool,"#;

    let socket = dir.path().join("s");
    let daemon = Daemon::start(&repo, &socket, &[], &[]);
    let mut s = hello(&socket);
    for (args, doc, shell_line, says) in [
        (
            ["declare-label", "Host", "--key", "id", "--require", "id"].as_slice(),
            doc,
            ":declare-label Host --key id --require id\n",
            old_says,
        ),
        (
            ["declare-label", "New", "--key", "id"].as_slice(),
            new,
            ":declare-label New --key id\n",
            new_says,
        ),
    ] {
        let mut errors = vec![refused(&acetone(&repo, args))];
        errors.push(stderr(&shell(&repo, shell_line)));
        for more in [&[][..], &["--dry-run"]] {
            let args = [&["schema", "apply", "-"], more].concat();
            errors.push(refused(&acetone_with_stdin(&repo, &args, doc)));
        }
        for dry_run in [false, true] {
            let params = json!({"dry_run": dry_run});
            write_frame(
                &mut s,
                &json!({"id": 1, "verb": "schema-apply", "params": params}),
            );
            write_frame(&mut s, &json!({"id": 1, "chunk": doc}));
            write_frame(&mut s, &json!({"id": 1, "chunk_end": true}));
            let reply = terminal(&mut s);
            errors.push(
                reply["error"]["message"]
                    .as_str()
                    .expect("error")
                    .to_owned(),
            );
        }
        assert_eq!(errors.len(), 6);
        for error in errors {
            assert!(error.contains(says), "{error}");
        }
        assert_eq!(schema(&repo), before);
    }
    drop(s);
    drop(daemon);

    // An old label that the document repeats as it is stands in no one's way.
    let as_it_is = ok(&acetone(&repo, &["schema", "--json"]));
    let args = ["schema", "apply", "-"];
    assert!(ok(&acetone_with_stdin(&repo, &args, &as_it_is)).contains("nothing to apply"));
    ok(&acetone(&repo, &["query", "CREATE (:Host {id: 2.5})"]));
}

#[test]
fn what_fsck_says_to_do_about_an_untyped_key_works() {
    let dir = tempfile::tempdir().expect("tempdir");
    for (at, (name, key)) in [
        ("Host", "name"),
        ("two words", "a key"),
        ("$HOME `id` \"$(id)\"", "it's"),
        ("-x", "-k"),
        ("caf\u{e9}", "a:b"),
    ]
    .into_iter()
    .enumerate()
    {
        let repo = dir.path().join(format!("r{at}"));
        init(&repo);
        declare_as_0_7_0(&repo, name, &[key, "n"], &[("x", PropertyType::Date)]);
        ok(&acetone(&repo, &["put-node", "--", name, "['a', 1]"]));
        let said = ok(&acetone(&repo, &["fsck"]));
        assert!(said.contains("fsck: 0 error(s), 1 advisory(ies)"), "{said}");
        let line = said.lines().next().expect("a finding");
        assert!(line.starts_with("[advisory] workspace "), "{line}");
        paste(&repo, line, "acetone declare-label", &[]);
        assert!(ok(&acetone(&repo, &["fsck"])).contains("fsck: clean"));
        let now = ok(&acetone(&repo, &["schema", "--json"]));
        let now: serde_json::Value = serde_json::from_str(&now).expect("json");
        assert_eq!(
            now["labels"][0]["types"],
            json!({key: "string", "n": "int", "x": "date"})
        );
    }
}

/// Text and numbers under one key take a rekey first, and a surrogate label a
/// schema document.
#[test]
fn what_fsck_says_works_for_mixed_and_surrogate_keys() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path().join("repo");
    init(&repo);
    declare_as_0_7_0(&repo, "Host", &["id"], &[]);
    ok(&acetone(
        &repo,
        &["query", "CREATE (:Host {id: 1}), (:Host {id: 'two'})"],
    ));
    ok(&acetone(&repo, &["commit", "-m", "mixed"]));
    let said = ok(&acetone(&repo, &["fsck"]));
    assert!(
        said.contains("which are int and string: rekey nodes until one does"),
        "{said}"
    );
    ok(&acetone(
        &repo,
        &["rekey", "Host", "1", "'1'", "-m", "text"],
    ));
    let said = ok(&acetone(&repo, &["fsck"]));
    paste(
        &repo,
        said.lines().next().expect("a finding"),
        "acetone declare-label",
        &[],
    );
    assert!(
        ok(&acetone(&repo, &["fsck"])).contains("1 advisory"),
        "the branch is as it was"
    );
    ok(&acetone(&repo, &["commit", "-m", "typed"]));
    assert!(ok(&acetone(&repo, &["fsck"])).contains("fsck: clean"));

    // As stored before the type of `_id` was declared with it.
    let entry = SchemaEntry::Label {
        name: "Note".into(),
        def: LabelDef::surrogate(Default::default(), [], []).expect("label"),
    };
    let (typed, untyped) = (b"\xa1\x63_id\x66string".as_slice(), b"\xa0".as_slice());
    let value = entry.encode_value();
    let at = value
        .windows(typed.len())
        .position(|w| w == typed)
        .expect("types");
    let value = [&value[..at], untyped, &value[at + typed.len()..]].concat();
    let old = SchemaEntry::decode(&entry.map_key(), &value).expect("decode");
    store_schema_as_0_7_0(&repo, &[old]);
    let said = ok(&acetone(&repo, &["fsck"]));
    assert!(
        said.contains(
            "label \"Note\" gives no type to \"_id\" in its key; give the output of `acetone \
             schema --json` to `acetone schema apply`"
        ),
        "{said}"
    );
    let doc = ok(&acetone(&repo, &["schema", "--json"]));
    ok(&acetone_with_stdin(&repo, &["schema", "apply", "-"], &doc));
    assert!(ok(&acetone(&repo, &["fsck"])).contains("fsck: clean"));
}
