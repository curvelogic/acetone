//! The conformance report: JSON for machines (published as a CI artefact
//! per commit), a text summary for humans.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::classify::{FailureKind, ParseStats, UnsupportedReason, Verdict};
use crate::scenario::{Expectation, ScenarioPlan};
use crate::vocabulary::ErrorPhase;

/// The pinned upstream commit of the vendored corpus; keep in step with
/// tck/features/README.md when bumping.
pub const TCK_COMMIT: &str = "677cbafabb8c3c5eed458fd3b1ec0daec8d67d23";

#[derive(Debug, Default, Clone, Serialize)]
pub struct Counts {
    pub scenarios: usize,
    pub passed: usize,
    pub failed: usize,
    /// The unsupported scenarios, by reason. A reason with none is absent.
    pub unsupported: BTreeMap<UnsupportedReason, usize>,
}

impl Counts {
    fn record(&mut self, verdict: &Verdict) {
        self.scenarios += 1;
        match verdict {
            Verdict::Passed => self.passed += 1,
            Verdict::Failed { .. } => self.failed += 1,
            Verdict::Unsupported(reason) => {
                *self.unsupported.entry(*reason).or_default() += 1;
            }
        }
    }

    /// Every unsupported scenario, whatever the reason.
    pub fn unsupported_total(&self) -> usize {
        self.unsupported.values().sum()
    }

    /// How many scenarios are unsupported for one reason.
    pub fn unsupported_as(&self, reason: UnsupportedReason) -> usize {
        self.unsupported.get(&reason).copied().unwrap_or(0)
    }
}

/// One scenario, named by its feature and its own name, on one line. The name
/// has the TCK's number and, for a row of an outline, the row's.
pub fn scenario_id(plan: &ScenarioPlan) -> String {
    let feature = plan.feature_path.trim_end_matches(".feature");
    format!("{feature} {}", plan.scenario_name)
}

#[derive(Debug, Clone, Serialize)]
pub struct Failure {
    pub feature: String,
    pub scenario: String,
    pub query: Option<String>,
    pub kind: FailureKind,
    /// The error the TCK demands, where it demands one: `Type: Detail`.
    pub expected_error: Option<String>,
    pub reason: String,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub tck_commit: &'static str,
    pub totals: Counts,
    /// Counts keyed by top-level TCK area (`clauses`, `expressions`,
    /// `useCases`).
    pub by_area: BTreeMap<String, Counts>,
    /// How many of the passes are queries correctly refused at compile time,
    /// and so never run.
    pub passed_by_refusal: usize,
    /// Every passing scenario, in corpus order, as [`scenario_id`] names it.
    pub passing: Vec<String>,
    /// Every Failed scenario, in corpus order — the actionable list.
    pub failures: Vec<Failure>,
    /// Parser acceptance over the corpus's queries-under-test.
    pub parse: ParseStats,
}

impl Default for Report {
    fn default() -> Self {
        Report::new()
    }
}

impl Report {
    pub fn new() -> Self {
        Report {
            tck_commit: TCK_COMMIT,
            totals: Counts::default(),
            by_area: BTreeMap::new(),
            passed_by_refusal: 0,
            passing: Vec::new(),
            failures: Vec::new(),
            parse: ParseStats::default(),
        }
    }

    pub fn record(&mut self, plan: &ScenarioPlan, verdict: &Verdict) {
        self.totals.record(verdict);
        let area = plan
            .feature_path
            .split('/')
            .next()
            .unwrap_or("other")
            .to_string();
        self.by_area.entry(area).or_default().record(verdict);
        if *verdict == Verdict::Passed {
            self.passing.push(scenario_id(plan));
        }
        if *verdict == Verdict::Passed
            && matches!(
                plan.expectation,
                Expectation::Error {
                    phase: ErrorPhase::CompileTime,
                    ..
                }
            )
        {
            self.passed_by_refusal += 1;
        }
        if let Verdict::Failed { kind, reason } = verdict {
            self.failures.push(Failure {
                feature: plan.feature_path.clone(),
                scenario: plan.scenario_name.clone(),
                query: plan.query.clone(),
                kind: *kind,
                expected_error: match &plan.expectation {
                    Expectation::Error {
                        error_type, detail, ..
                    } => Some(format!("{error_type}: {detail}")),
                    _ => None,
                },
                reason: reason.clone(),
            });
        }
    }

    /// The passing scenarios as `tck/passing.txt` lists them, one to a line.
    pub fn passing_list(&self) -> String {
        self.passing.iter().map(|id| format!("{id}\n")).collect()
    }

    /// How many scenarios failed in one way.
    pub fn failed_as(&self, kind: FailureKind) -> usize {
        self.failures.iter().filter(|f| f.kind == kind).count()
    }

    /// Human-readable summary.
    pub fn summary(&self) -> String {
        let mut out = String::new();
        let t = &self.totals;
        let pct = |n: usize| {
            if t.scenarios == 0 {
                0.0
            } else {
                100.0 * n as f64 / t.scenarios as f64
            }
        };
        out.push_str(&format!(
            "openCypher TCK conformance (corpus {} scenarios, upstream {})\n",
            t.scenarios,
            &TCK_COMMIT[..12]
        ));
        out.push_str(&format!(
            "  passed:      {:5}  ({:.1}%)\n",
            t.passed,
            pct(t.passed)
        ));
        out.push_str(&format!(
            "  failed:      {:5}  ({:.1}%; accepted invalid {} / refused valid {} / wrong result {})\n",
            t.failed,
            pct(t.failed),
            self.failed_as(FailureKind::AcceptedInvalid),
            self.failed_as(FailureKind::RefusedValid),
            self.failed_as(FailureKind::WrongResult),
        ));
        out.push_str(&format!("  unsupported: {:5}\n", t.unsupported_total()));
        for (reason, n) in &t.unsupported {
            out.push_str(&format!("               {n:5}  {}\n", reason.name()));
        }
        out.push_str(&format!(
            "  parser over queries-under-test: {}/{} parse ({} deferred-syntax rejects, {} other rejects)\n",
            self.parse.parse_ok,
            self.parse.queries,
            self.parse.parse_err_deferred,
            self.parse.parse_err_other,
        ));
        out.push_str("  by area:\n");
        for (area, counts) in &self.by_area {
            out.push_str(&format!(
                "    {:12} {:5} scenarios, {:4} passed, {:3} failed\n",
                area, counts.scenarios, counts.passed, counts.failed
            ));
        }
        if !self.failures.is_empty() {
            out.push_str(&format!("  failures ({}):\n", self.failures.len()));
            for failure in self.failures.iter().take(50) {
                out.push_str(&format!(
                    "    {} / {}\n      {}\n",
                    failure.feature, failure.scenario, failure.reason
                ));
            }
            if self.failures.len() > 50 {
                out.push_str(&format!(
                    "    ... and {} more (see the JSON report)\n",
                    self.failures.len() - 50
                ));
            }
        }
        out
    }
}
