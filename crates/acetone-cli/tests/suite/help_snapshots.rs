//! Snapshots of the CLI's user-facing text: `--help` for every command, and
//! the stderr of common failure paths. A snapshot pins the wording, not its
//! truth: `help_promises.rs` and the tests of each command do that.

use std::process::{Command, Output};

use crate::common::{BIN, acetone, init, stderr, stdout};

/// Run `<bin> <args…>` with no `--repo` prefix (for top-level `--help`).
fn raw(args: &[&str]) -> Output {
    Command::new(BIN).args(args).output().expect("run acetone")
}

/// Every command below `parent`, nested ones included, as the parser lists them
/// under `Commands:` in its help.
fn commands_below(parent: &[String]) -> Vec<Vec<String>> {
    let mut args: Vec<&str> = parent.iter().map(String::as_str).collect();
    args.push("--help");
    let help = stdout(&raw(&args));
    let listed = help.lines().skip_while(|l| *l != "Commands:").skip(1);
    let mut found = Vec::new();
    for line in listed.take_while(|l| !l.is_empty()) {
        let name = line.split_whitespace().next().expect("a name");
        if name != "help" {
            let words = [parent, &[name.to_owned()]].concat();
            let nested = commands_below(&words);
            found.push(words);
            found.extend(nested);
        }
    }
    found
}

#[test]
fn top_level_help_snapshot() {
    let out = raw(&["--help"]);
    assert!(out.status.success(), "acetone --help should succeed");
    insta::assert_snapshot!("top_level_help", stdout(&out));
}

#[test]
fn subcommand_help_snapshot() {
    let mut combined = String::new();
    let commands = commands_below(&[]);
    assert!(commands.contains(&vec!["schema".to_owned(), "apply".to_owned()]));
    for words in commands {
        let mut args: Vec<&str> = words.iter().map(String::as_str).collect();
        args.push("--help");
        let out = raw(&args);
        let cmd = words.join(" ");
        assert!(out.status.success(), "acetone {cmd} --help should succeed");
        combined.push_str("========== acetone ");
        combined.push_str(&cmd);
        combined.push_str(" --help ==========\n");
        combined.push_str(&stdout(&out));
        combined.push('\n');
    }
    insta::assert_snapshot!("subcommand_help", combined);
}

#[test]
fn failure_output_snapshot() {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = dir.path();
    init(repo);

    // A schema for the duplicate-key case: declare a keyed label and commit it.
    assert!(
        acetone(
            repo,
            &[
                "declare-label",
                "Topic",
                "--key",
                "name",
                "--type",
                "name:string"
            ]
        )
        .status
        .success(),
        "declare-label"
    );
    // A second label so the "did you mean" case has a near-match candidate.
    assert!(
        acetone(
            repo,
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
        .success(),
        "declare-label Host"
    );
    assert!(
        acetone(repo, &["commit", "-m", "schema"]).status.success(),
        "commit schema"
    );
    // Create one Topic so the second create collides on the key.
    assert!(
        acetone(repo, &["query", "CREATE (:Topic {name: 'x'});"])
            .status
            .success(),
        "seed node"
    );
    // Committed, so that the rekey case reaches the missing node.
    assert!(
        acetone(repo, &["commit", "-m", "seed"]).status.success(),
        "commit seed"
    );

    // Each case: a short label and the argv (after the implicit --repo) to run.
    let cases: &[(&str, &[&str])] = &[
        // A genuinely unknown command (a unique prefix like `st` now resolves
        // to `status` via infer_subcommands, so it is no longer an error).
        ("unknown-subcommand", &["nonesuch"]),
        // A prefix that begins several commands is refused, with suggestions.
        ("ambiguous-prefix", &["c"]),
        (
            "missing-colon-label",
            &["query", "CREATE (Topic {name: 'First'});"],
        ),
        (
            "schema-not-declared",
            &["query", "CREATE (:Widget {sku: 'a'});"],
        ),
        ("parse-error", &["query", "MATCH (n) RETRUN n"]),
        (
            "rel-missing-colon",
            &[
                "query",
                "CREATE (:Topic {name: 'a'})-[LINK]->(:Topic {name: 'b'});",
            ],
        ),
        (
            "rel-multiple-types",
            &[
                "query",
                "CREATE (:Topic {name: 'a'})-[:LINK|OTHER]->(:Topic {name: 'b'});",
            ],
        ),
        (
            "rel-unknown-type",
            &[
                "query",
                "CREATE (:Topic {name: 'a'})-[:NOPE]->(:Topic {name: 'b'});",
            ],
        ),
        ("duplicate-key", &["query", "CREATE (:Topic {name: 'x'});"]),
        (
            "duplicate-key-in-statement",
            &[
                "query",
                "CREATE (:Topic {name: 'y'}) CREATE (:Topic {name: 'y'});",
            ],
        ),
        ("get-node-not-found", &["get-node", "Topic", "'missing'"]),
        // NoSuchNode via the graph layer's key renderer (rekey a missing node).
        (
            "rekey-missing-node",
            &["rekey", "Topic", "'absent'", "'present'", "-m", "r"],
        ),
        // A mistyped label suggests the closest declared one (7bn.4).
        ("label-did-you-mean", &["query", "MATCH (n:Hsot) RETURN n"]),
        // A mistyped function suggests the closest known function (7bn.4).
        ("function-did-you-mean", &["query", "RETURN toUppr('a')"]),
        // A non-integer SKIP/LIMIT bound reports the value via the escaping
        // formatter, not a raw Debug leak (7bn.14).
        (
            "skip-string-bound",
            &["query", "MATCH (n:Topic) RETURN n SKIP 'x'"],
        ),
        (
            "limit-string-bound",
            &["query", "MATCH (n:Topic) RETURN n LIMIT 'x'"],
        ),
    ];

    let mut combined = String::new();
    for (label, args) in cases {
        let out = acetone(repo, args);
        combined.push_str("### ");
        combined.push_str(label);
        combined.push('\n');
        combined.push_str("argv:   acetone ");
        combined.push_str(&args.join(" "));
        combined.push('\n');
        combined.push_str(&format!("status: {}\n", out.status.code().unwrap_or(-1)));
        let err = stderr(&out);
        let out_s = stdout(&out);
        if !err.is_empty() {
            combined.push_str("stderr: ");
            combined.push_str(err.trim_end());
            combined.push('\n');
        }
        if !out_s.is_empty() {
            combined.push_str("stdout: ");
            combined.push_str(out_s.trim_end());
            combined.push('\n');
        }
        combined.push('\n');
    }

    // The `none of the labels … declares a key` path needs a schema-free repo
    // (lenient binding, so the label reaches persist unvalidated); it cannot be
    // reached in the schema'd repo above, where an undeclared label is a
    // bind-time UnknownLabel. Run it against a fresh repo.
    {
        let schemaless_dir = tempfile::tempdir().expect("tmp");
        let schemaless = schemaless_dir.path();
        init(schemaless);
        let args: &[&str] = &["query", "CREATE (:Solo {x: 1});"];
        let out = acetone(schemaless, args);
        combined.push_str("### labelled-no-key\n");
        combined.push_str("argv:   acetone ");
        combined.push_str(&args.join(" "));
        combined.push('\n');
        combined.push_str(&format!("status: {}\n", out.status.code().unwrap_or(-1)));
        let err = stderr(&out);
        if !err.is_empty() {
            combined.push_str("stderr: ");
            combined.push_str(err.trim_end());
            combined.push('\n');
        }
        combined.push('\n');
    }

    insta::assert_snapshot!("failure_output", combined);
}
