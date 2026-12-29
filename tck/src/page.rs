//! The generated tables of the conformance statement, `docs/conformance.md`.
//!
//! The page is prose with four generated blocks, each between
//! `<!-- generated:NAME -->` and `<!-- /generated:NAME -->`. [`update`]
//! rewrites the blocks and leaves the prose alone. A test compares the page
//! with a fresh run, so the published figure cannot drift from the code.

use std::collections::BTreeMap;

use crate::classify::{FailureKind, Outcome};
use crate::report::{Counts, Report};

/// Rewrite every generated block of `page` from `report`. A block that is
/// missing, repeated or not closed is an error.
pub fn update(page: &str, report: &Report) -> Result<String, String> {
    let mut page = page.to_string();
    for (name, body) in [
        ("figure", figure(report)),
        ("areas", areas(report)),
        ("failures", failures(report)),
        ("parse-rejections", parse_rejections(report)),
    ] {
        page = replace_block(&page, name, &body)?;
    }
    Ok(page)
}

fn replace_block(page: &str, name: &str, body: &str) -> Result<String, String> {
    let open = format!("<!-- generated:{name} -->\n");
    let close = format!("<!-- /generated:{name} -->\n");
    let only = |marker: &str| -> Result<usize, String> {
        let mut found = page.match_indices(marker).map(|(at, _)| at);
        match (found.next(), found.next()) {
            (Some(at), None) => Ok(at),
            (None, _) => Err(format!("the page has no {:?}", marker.trim_end())),
            (Some(_), Some(_)) => Err(format!("the page repeats {:?}", marker.trim_end())),
        }
    };
    let start = only(&open)? + open.len();
    let end = only(&close)?;
    if end < start {
        return Err(format!("block {name:?} closes before it opens"));
    }
    // The blank lines keep the Markdown inside a block of its own.
    Ok(format!("{}\n{body}\n{}", &page[..start], &page[end..]))
}

fn percent(part: usize, whole: usize) -> String {
    if whole == 0 {
        return "0.00%".into();
    }
    format!("{:.2}%", 100.0 * part as f64 / whole as f64)
}

/// `3897` as `3,897`.
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn unsupported(counts: &Counts) -> usize {
    counts.unsupported_deferred_syntax
        + counts.unsupported_compile_classification
        + counts.unsupported_executor
}

fn figure(report: &Report) -> String {
    let t = &report.totals;
    let row = |name: &str, n: usize, meaning: &str| {
        format!(
            "| {name} | {} | {} | {meaning} |\n",
            grouped(n),
            percent(n, t.scenarios)
        )
    };
    let mut out = format!(
        "**{} of {} scenarios pass ({}), {} fail and {} are unsupported.**\n\n\
         TCK commit `{}`.\n\n\
         | Outcome | Scenarios | Share | Meaning |\n\
         |---|---|---|---|\n",
        grouped(t.passed),
        grouped(t.scenarios),
        percent(t.passed, t.scenarios),
        grouped(t.failed),
        grouped(unsupported(t)),
        report.tck_commit,
    );
    out += &row(
        "passed, by running the query",
        t.passed - report.passed_by_refusal,
        "the rows, the side effects and any control query matched",
    );
    out += &row(
        "passed, by refusing the query",
        report.passed_by_refusal,
        "the TCK demands a compile-time error, and acetone gave it",
    );
    out += &row(
        "**failed**, accepted",
        report.failed_as(FailureKind::AcceptedInvalid),
        "the TCK demands a compile-time error, and acetone accepted the query",
    );
    out += &row(
        "**failed**, refused",
        report.failed_as(FailureKind::RefusedValid),
        "the query is valid, and acetone refused it",
    );
    out += &row(
        "**failed**, wrong result",
        report.failed_as(FailureKind::WrongResult),
        "wrong rows, wrong side effects, or an error when run",
    );
    out += &row(
        "unsupported, deferred syntax",
        t.unsupported_deferred_syntax,
        "acetone refused syntax or a function it does not claim to support",
    );
    out += &row(
        "unsupported, different error",
        t.unsupported_compile_classification,
        "acetone refused the query, as the TCK demands, with a different error",
    );
    out += &row(
        "unsupported, not run",
        t.unsupported_executor,
        "the harness cannot run or check the scenario, or acetone declined it when run",
    );
    out
}

fn areas(report: &Report) -> String {
    let mut out = String::from(
        "| Area | Scenarios | Passed | Failed | Unsupported | Pass rate |\n\
         |---|---|---|---|---|---|\n",
    );
    for (area, counts) in &report.by_area {
        out += &format!(
            "| {area} | {} | {} | {} | {} | {} |\n",
            grouped(counts.scenarios),
            grouped(counts.passed),
            grouped(counts.failed),
            grouped(unsupported(counts)),
            percent(counts.passed, counts.scenarios),
        );
    }
    out
}

fn failures(report: &Report) -> String {
    let mut accepted: BTreeMap<&str, usize> = BTreeMap::new();
    for failure in &report.failures {
        if failure.kind == FailureKind::AcceptedInvalid {
            let error = failure.expected_error.as_deref().unwrap_or("any");
            *accepted.entry(error).or_default() += 1;
        }
    }
    let mut accepted: Vec<_> = accepted.into_iter().collect();
    accepted.sort_by_key(|&(error, n)| (std::cmp::Reverse(n), error));

    let mut out = String::from(
        "| Error the TCK demands, for a query acetone accepts | Scenarios |\n|---|---|\n",
    );
    for (error, n) in accepted {
        out += &format!("| `{error}` | {} |\n", grouped(n));
    }

    out += "\n| Other failure | Scenario |\n|---|---|\n";
    for failure in &report.failures {
        let kind = match failure.kind {
            FailureKind::AcceptedInvalid => continue,
            FailureKind::RefusedValid => "refused",
            FailureKind::WrongResult => "wrong result",
        };
        out += &format!(
            "| {kind} | `{}` {} |\n",
            failure.feature.trim_end_matches(".feature"),
            cell(&failure.scenario),
        );
    }
    out
}

/// The parser's rejections, one row to a feature and outcome.
fn parse_rejections(report: &Report) -> String {
    let mut groups: BTreeMap<(Outcome, &str), Vec<String>> = BTreeMap::new();
    for rejection in &report.parse.rejections {
        groups
            .entry((
                rejection.outcome,
                rejection.feature_path.trim_end_matches(".feature"),
            ))
            .or_default()
            .push(scenario_number(&rejection.scenario_name));
    }
    let mut out = format!(
        "The parser accepts {} of the {} queries under test and refuses {}.\n\n\
         | Outcome | Feature | Count | Scenarios |\n|---|---|---|---|\n",
        grouped(report.parse.parse_ok),
        grouped(report.parse.queries),
        grouped(report.parse.rejections.len()),
    );
    for ((outcome, feature), scenarios) in groups {
        let outcome = match outcome {
            Outcome::Passed => "passed",
            Outcome::Failed => "**failed**",
            Outcome::Unsupported => "unsupported",
        };
        out += &format!(
            "| {outcome} | `{feature}` | {} | {} |\n",
            scenarios.len(),
            scenarios.join(", ")
        );
    }
    out
}

/// `[7] Fail on …  #2` as `7 #2`: the TCK numbers the scenarios of a feature,
/// and the harness the rows of an outline.
fn scenario_number(name: &str) -> String {
    let number = name
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .map(|(number, _)| number);
    let row = name
        .rsplit_once(" #")
        .map(|(_, row)| row)
        .filter(|row| row.chars().all(|c| c.is_ascii_digit()));
    match (number, row) {
        (Some(number), Some(row)) => format!("{number} #{row}"),
        (Some(number), None) => number.to_string(),
        (None, _) => cell(name),
    }
}

/// Text that stays inside one table cell.
fn cell(text: &str) -> String {
    text.replace('|', "\\|")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "before\n\
        <!-- generated:figure -->\nold\n<!-- /generated:figure -->\n\
        between\n\
        <!-- generated:areas -->\n<!-- /generated:areas -->\n\
        <!-- generated:failures -->\n<!-- /generated:failures -->\n\
        <!-- generated:parse-rejections -->\n<!-- /generated:parse-rejections -->\n\
        after\n";

    #[test]
    fn update_replaces_the_blocks_and_keeps_the_prose() {
        let report = Report::new();
        let updated = update(PAGE, &report).unwrap();
        assert!(!updated.contains("old"));
        assert!(updated.starts_with("before\n<!-- generated:figure -->\n\n**0 of 0"));
        assert!(updated.contains("<!-- /generated:figure -->\nbetween\n"));
        assert!(updated.ends_with("<!-- /generated:parse-rejections -->\nafter\n"));
        assert_eq!(update(&updated, &report).unwrap(), updated);
    }

    #[test]
    fn a_missing_repeated_or_misplaced_marker_is_refused() {
        let report = Report::new();
        let open = "<!-- generated:areas -->\n";
        let close = "<!-- /generated:areas -->\n";
        let missing = PAGE.replace(close, "");
        assert!(update(&missing, &report).unwrap_err().contains("has no"));
        let repeated = PAGE.replace(open, &open.repeat(2));
        assert!(update(&repeated, &report).unwrap_err().contains("repeats"));
        let swapped = PAGE.replace(&format!("{open}{close}"), &format!("{close}{open}"));
        assert!(
            update(&swapped, &report)
                .unwrap_err()
                .contains("closes before")
        );
    }

    #[test]
    fn numbers_and_names_read_as_the_page_shows_them() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(3897), "3,897");
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(percent(2142, 3897), "54.97%");
        assert_eq!(scenario_number("[7] Fail on a thing"), "7");
        assert_eq!(scenario_number("[7] Fail on a thing #12"), "7 #12");
        assert_eq!(scenario_number("odd | name"), "odd \\| name");
    }
}
