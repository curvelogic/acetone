//! Temporary: prints the lock error the manual quotes. Always fails.
use std::process::Command;

#[test]
fn proof() {
    let dir = tempfile::tempdir().expect("dir");
    let repo = dir.path().join("registry");
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_acetone"))
            .arg("--repo")
            .arg(&repo)
            .args(args)
            .output()
            .expect("run");
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    };
    let bin = env!("CARGO_BIN_EXE_acetone");
    let init = Command::new(bin).arg("init").arg(&repo).status();
    assert!(init.expect("init").success());
    let mut log = run(&["declare-label", "S", "--key", "name"]);
    log += &run(&["query", "CREATE (:S {name: 'a'})"]);
    log += &run(&["commit", "-m", "one"]);
    std::fs::write(repo.join("acetone-refs.lock"), "").expect("lock");
    log += &format!("PROOF {}", run(&["branch", "audit-fixes"]));
    log += &format!("PROOF {}", run(&["query", "MATCH (s:S) SET s.v = 1"]));
    panic!("{log}");
}
