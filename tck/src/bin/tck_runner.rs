//! Runs the vendored TCK and emits the conformance report.
//!
//! Usage: `tck_runner [--features <dir>] [--report <file.json>]
//! [--bless-page <file.md>] [--bless-passing <file.txt>]`
//!
//! `--bless-page` rewrites the generated tables of the conformance statement,
//! `docs/conformance.md`, from this run, and `--bless-passing` rewrites the
//! list of passing scenarios, `tck/passing.txt`. `scripts/bless-conformance.sh`
//! does both.
//!
//! Exit code 0 means the harness ran to completion, whatever the pass rate.
//! Non-zero means the harness itself failed: an unreadable corpus, an unknown
//! step, or a page it could not update.

use std::path::PathBuf;
use std::process::ExitCode;

use acetone_tck::{page, run};

fn main() -> ExitCode {
    let mut features = PathBuf::from("tck/features");
    let mut report_path: Option<PathBuf> = None;
    let mut page_path: Option<PathBuf> = None;
    let mut passing_path: Option<PathBuf> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--features" => match args.next() {
                Some(dir) => features = PathBuf::from(dir),
                None => return usage("--features needs a directory"),
            },
            "--report" => match args.next() {
                Some(file) => report_path = Some(PathBuf::from(file)),
                None => return usage("--report needs a file path"),
            },
            "--bless-page" => match args.next() {
                Some(file) => page_path = Some(PathBuf::from(file)),
                None => return usage("--bless-page needs a file path"),
            },
            "--bless-passing" => match args.next() {
                Some(file) => passing_path = Some(PathBuf::from(file)),
                None => return usage("--bless-passing needs a file path"),
            },
            other => return usage(&format!("unknown argument {other:?}")),
        }
    }

    let report = match run(&features) {
        Ok(report) => report,
        Err(e) => {
            eprintln!("tck harness error: {e}");
            return ExitCode::FAILURE;
        }
    };

    print!("{}", report.summary());

    if let Some(path) = report_path {
        let json = match serde_json::to_string_pretty(&report) {
            Ok(json) => json,
            Err(e) => {
                eprintln!("cannot serialise report: {e}");
                return ExitCode::FAILURE;
            }
        };
        if let Err(e) = std::fs::write(&path, json) {
            eprintln!("cannot write {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
        println!("report written to {}", path.display());
    }

    if let Some(path) = page_path {
        let updated = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| page::update(&text, &report))
            .and_then(|text| std::fs::write(&path, text).map_err(|e| e.to_string()));
        if let Err(e) = updated {
            eprintln!("cannot update {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
        println!("figures updated in {}", path.display());
    }

    if let Some(path) = passing_path {
        if let Err(e) = std::fs::write(&path, report.passing_list()) {
            eprintln!("cannot write {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
        println!("passing scenarios listed in {}", path.display());
    }
    ExitCode::SUCCESS
}

fn usage(problem: &str) -> ExitCode {
    eprintln!(
        "{problem}\nusage: tck_runner [--features <dir>] [--report <file.json>] [--bless-page <file.md>] [--bless-passing <file.txt>]"
    );
    ExitCode::FAILURE
}
