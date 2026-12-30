//! The openCypher TCK harness (bead acetone-yzc.3).
//!
//! Loads the vendored TCK feature corpus (`tck/features/**`, pinned: see its
//! README), expands scenario outlines, matches every step against the TCK's
//! fixed vocabulary (an unknown step is a harness error, so a corpus bump
//! cannot silently skip anything), and runs each scenario against a graph in
//! memory. [`classify`](mod@classify) says what counts as passed, failed and
//! unsupported.
//!
//! Spec §5.1: "Each release MUST publish its TCK pass rate." The published
//! statement is `docs/conformance.md`. Its figures are generated from the
//! report ([`page`]), and a test fails when they are out of date.

pub mod classify;
pub mod expected;
pub mod page;
pub mod report;
pub mod scenario;
pub mod vocabulary;

use std::path::Path;

pub use classify::{Verdict, classify};
pub use report::Report;
pub use scenario::{HarnessError, ScenarioPlan};

/// Load every feature file under `features_root`, expand outlines, and
/// classify all scenarios into a report. Harness-level problems (corpus
/// unreadable, unknown step vocabulary, malformed outline) are errors,
/// never silent skips.
pub fn run(features_root: &Path) -> Result<Report, HarnessError> {
    let plans = scenario::load_all(features_root)?;
    let mut report = Report::new();
    let verdicts: Vec<Verdict> = plans.iter().map(classify).collect();
    for (plan, verdict) in plans.iter().zip(&verdicts) {
        report.record(plan, verdict);
    }
    report.parse = classify::parse_stats(&plans, &verdicts);
    Ok(report)
}
