//! Temporary: shows that each new test fails when the code it guards is
//! broken, and prints the error text the manual quotes. Always fails.
use std::process::Command;

fn run(cmd: &mut Command) -> (bool, String) {
    let out = cmd.output().expect("run");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

#[test]
fn proof() {
    let mut log = String::new();
    for (fault, test) in [
        ("replace", "replacement_refs_change"),
        ("missing", "names_the_absent_ref"),
        ("missing", "update_of_absent_ref"),
        ("plain", "a_ref_that_cannot_be_locked"),
        ("uncut", "a_damaged_ref_file"),
        ("prefix", "signature_blocks_of_every"),
        ("tagsig", "ssh_and_x509"),
    ] {
        for on in ["none", fault] {
            let (ok, text) = run(Command::new(env!("CARGO"))
                .args(["test", "-p", "acetone-store", "--no-fail-fast", test])
                .env("ACETONE_FAULT", on));
            log += &format!("PROOF {test} fault={on} passed={ok}\n");
            for line in text.lines() {
                if line.contains("panicked at") || line.contains("could not compile") {
                    log += &format!("PROOF   {line}\n");
                }
            }
        }
    }
    let dir = tempfile::tempdir().expect("dir");
    let repo = dir.path().join("registry");
    let acetone = |args: &[&str]| {
        run(Command::new(env!("CARGO_BIN_EXE_acetone"))
            .arg("--repo")
            .arg(&repo)
            .args(args))
        .1
    };
    log += &run(Command::new(env!("CARGO_BIN_EXE_acetone"))
        .arg("init")
        .arg(&repo))
    .1;
    log += &acetone(&["declare-label", "S", "--key", "name"]);
    log += &acetone(&["query", "CREATE (:S {name: 'a'})"]);
    std::fs::write(repo.join("acetone-refs.lock"), "").expect("lock");
    log += &format!("PROOF lock: {}", acetone(&["branch", "audit-fixes"]));
    std::fs::remove_file(repo.join("acetone-refs.lock")).expect("unlock");
    for shard in std::fs::read_dir(repo.join("objects"))
        .expect("objects")
        .flatten()
    {
        if shard.file_name().len() != 2 {
            continue;
        }
        for object in std::fs::read_dir(shard.path()).expect("shard").flatten() {
            let path = object.path();
            let good = std::fs::read(&path).expect("object");
            let mut bad = good.clone();
            let middle = bad.len() / 2;
            for byte in bad.iter_mut().skip(middle).take(8) {
                *byte ^= 0xff;
            }
            run(Command::new("chmod").arg("u+w").arg(&path));
            std::fs::write(&path, &bad).expect("damage");
            let read = acetone(&["query", "MATCH (s:S) RETURN s.name"]);
            log += &format!("PROOF object {} bytes: {read}", good.len());
            log += &format!("PROOF fsck: {}", acetone(&["fsck"]));
            std::fs::write(&path, &good).expect("restore");
        }
    }
    panic!("{log}");
}
