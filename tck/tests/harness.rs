//! The harness must load the entire vendored corpus: every step matched
//! against the vocabulary, every outline expanded, and the resulting
//! report internally consistent. The published conformance statement must
//! show the figures this run gives.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;

use acetone_tck::{Report, page, run, scenario};

/// One run of the corpus, shared by the tests that read it.
static REPORT: LazyLock<Report> = LazyLock::new(|| run(features_root()).expect("harness must run"));

fn features_root() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/features"))
}

#[test]
fn whole_corpus_loads_and_classifies() {
    let plans = scenario::load_all(features_root()).expect("corpus must load cleanly");
    // 220 feature files; outline expansion multiplies scenarios well past
    // the raw scenario count. Guard against silent corpus truncation.
    assert!(
        plans.len() > 2_000,
        "expected thousands of scenarios, got {}",
        plans.len()
    );

    let report = &*REPORT;
    let t = &report.totals;
    assert_eq!(t.scenarios, plans.len());
    assert_eq!(
        t.scenarios,
        t.passed + t.failed + t.unsupported_total(),
        "every scenario must land in exactly one bucket"
    );
    assert_eq!(report.failures.len(), t.failed);

    // The corpus spans all three top-level areas.
    for area in ["clauses", "expressions", "useCases"] {
        assert!(report.by_area.contains_key(area), "missing area {area}");
    }
}

#[test]
fn report_serialises_and_summarises() {
    let report = &*REPORT;
    assert!(report.parse.queries > 3_000, "run() must fill parse stats");

    let json = serde_json::to_string_pretty(report).expect("report must serialise");
    assert!(json.contains("tck_commit"));

    let summary = report.summary();
    assert!(summary.contains("openCypher TCK conformance"));
    assert!(summary.contains("parser over queries-under-test"));
}

fn docs(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../docs")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The figures in the published statement are the ones this code gives.
#[test]
fn the_conformance_statement_is_current() {
    let published = docs("conformance.md");
    let current = page::update(&published, &REPORT).expect("the page must keep its markers");
    for (published, current) in published.lines().zip(current.lines()) {
        assert_eq!(
            published, current,
            "docs/conformance.md is out of date; run scripts/bless-conformance.sh"
        );
    }
    assert_eq!(published.lines().count(), current.lines().count());
}

/// No scenario stops passing unnoticed, whether it now fails or has become
/// unsupported. `passing.txt` names them all, so a scenario that starts to
/// pass is listed too, and cannot be lost again without a word.
#[test]
fn the_passing_scenarios_are_the_listed_ones() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("passing.txt");
    let listed = std::fs::read_to_string(&path).expect("tck/passing.txt");
    let listed: BTreeSet<&str> = listed.lines().collect();
    let passing: BTreeSet<&str> = REPORT.passing.iter().map(String::as_str).collect();
    assert_eq!(
        passing.len(),
        REPORT.totals.passed,
        "two passing scenarios share a name, so losing one would not show"
    );
    let names = |set: BTreeSet<&&str>| {
        if set.is_empty() {
            return "\n  (none)".to_owned();
        }
        set.into_iter()
            .map(|s| format!("\n  {s}"))
            .collect::<String>()
    };
    // One message for both, as a change may lose one scenario and gain another.
    assert!(
        listed == passing,
        "the passing scenarios are not the ones in tck/passing.txt.\n\
         These no longer pass:{}\n\
         These now pass:{}\n\
         If that is intended, run scripts/bless-conformance.sh, and say in the pull request \
         why any was lost.",
        names(listed.difference(&passing).collect()),
        names(passing.difference(&listed).collect()),
    );
}

/// The manual shows the statement itself, not a second one that can differ.
#[test]
fn the_manual_includes_the_conformance_statement() {
    let appendix = docs("manual/src/appendices/conformance.md");
    assert_eq!(appendix.trim(), "{{#include ../../../conformance.md}}");
}

/// Pins the leading-`And` normalisation to the pinned corpus: exactly the
/// five genuine step lines in Match5.feature are rewritten, and docstring
/// content is never touched. A corpus bump that changes this count fails
/// here and gets a deliberate look, honouring the features README's
/// "fails loudly" promise.
#[test]
fn leading_and_normalisation_touches_exactly_the_known_sites() {
    let mut rewritten: Vec<(String, usize)> = Vec::new();
    for entry in walk(features_root()) {
        let text = std::fs::read_to_string(&entry).unwrap();
        let normalised = scenario::normalise_leading_and(&text);
        for (index, (before, after)) in text.lines().zip(normalised.lines()).enumerate() {
            if before != after {
                let rel = entry.strip_prefix(features_root()).unwrap();
                rewritten.push((rel.to_string_lossy().into_owned(), index + 1));
            }
        }
    }
    rewritten.sort();
    assert_eq!(
        rewritten,
        vec![
            ("clauses/match/Match5.feature".to_string(), 466),
            ("clauses/match/Match5.feature".to_string(), 501),
            ("clauses/match/Match5.feature".to_string(), 543),
            ("clauses/match/Match5.feature".to_string(), 585),
            ("clauses/match/Match5.feature".to_string(), 620),
        ]
    );
}

#[test]
fn normalisation_never_rewrites_docstring_content() {
    let text = "Feature: f\n  Scenario: s\n    When executing query:\n      \"\"\"\n      Scenario: fake\n      And having executed: not a step\n      \"\"\"\n    Then the result should be empty\n";
    assert_eq!(scenario::normalise_leading_and(text), text);
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else if path.extension().is_some_and(|e| e == "feature") {
            out.push(path);
        }
    }
    out
}
