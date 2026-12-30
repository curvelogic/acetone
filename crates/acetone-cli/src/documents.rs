//! The JSON a write command prints under `--json`. The daemon's verb of the
//! same name answers with the same document, so both take it from here.

use acetone_core::graph::Repository;
use acetone_core::graph::fsck::FsckReport;
use acetone_core::graph::merge::MergeOutcome;
use acetone_core::store::Hash;
use serde_json::{Value as Json, json};

pub(crate) fn commit(commit: &Hash) -> Json {
    json!({ "commit": commit.to_hex() })
}

pub(crate) fn checkout(branch: &str) -> Json {
    json!({ "checked_out": branch })
}

pub(crate) fn discard(discarded: bool) -> Json {
    json!({ "discarded": discarded })
}

pub(crate) fn merge_aborted() -> Json {
    json!({ "aborted": true })
}

/// What a merge into `repo` did. One that stopped on conflicts is in progress
/// by now, so they are the workspace's: they are listed as the change report
/// lists them (acetone-y629), so that a program can match a conflict to its
/// node or edge without parsing text. That can fail, though the merge did not.
pub(crate) fn merge(repo: &Repository, outcome: &MergeOutcome) -> anyhow::Result<Json> {
    Ok(match outcome {
        MergeOutcome::AlreadyUpToDate => json!({ "outcome": "up-to-date" }),
        MergeOutcome::FastForward(head) => {
            json!({ "outcome": "fast-forward", "head": head.to_hex() })
        }
        MergeOutcome::Merged(commit) => {
            json!({ "outcome": "merged", "commit": commit.to_hex() })
        }
        MergeOutcome::Conflicts(_) => {
            let items = crate::report::conflict_items(repo)?;
            json!({ "outcome": "conflicts", "count": items.len(), "conflicts": items })
        }
    })
}

pub(crate) fn resolve(resolved: usize) -> Json {
    json!({ "resolved": resolved })
}

/// The counts of `report`. The findings are not here: the daemon streams them.
pub(crate) fn fsck(report: &FsckReport) -> Json {
    json!({
        "clean": report.is_clean(),
        "errors": report.error_count(),
        "advisories": report.advisory_count(),
    })
}
