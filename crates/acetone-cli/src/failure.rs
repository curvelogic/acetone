//! What a failed command tells a program: its exit code and, under `--json`,
//! the kind of error (ADR-0118).

use acetone_core::cypher::session::QueryError;
use acetone_core::graph::GraphError;
use acetone_core::store::StoreError;
use serde_json::{Value as Json, json};

/// The exit code of a command that failed. `clap` exits 2 for a usage error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    /// Any failure without a code of its own.
    Failed = 1,
    /// Conflicts are left: a merge stopped on them, or a commit needs them
    /// resolved first.
    Conflicts = 3,
    /// `fsck` found errors.
    Damaged = 4,
    /// Another writer was at work: the same command may succeed if it is run
    /// again.
    TryAgain = 5,
}

/// A failure that says itself which exit code it has.
#[derive(Debug)]
pub(crate) struct Failure {
    exit: Exit,
    message: String,
    /// Whether the command has printed its JSON document already, so that
    /// no error document follows it.
    printed: bool,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

impl Failure {
    pub(crate) fn new(exit: Exit, message: impl Into<String>) -> Self {
        Failure {
            exit,
            message: message.into(),
            printed: false,
        }
    }

    /// As [`Failure::new`], for a command whose result is on stdout by now.
    pub(crate) fn after_result(exit: Exit, message: impl Into<String>) -> Self {
        Failure {
            printed: true,
            ..Failure::new(exit, message)
        }
    }

    /// `error`, with the text that has been made of it.
    pub(crate) fn of_query(error: &QueryError, message: String) -> Self {
        let exit = match error {
            QueryError::Graph(error) => graph_exit(error),
            _ => Exit::Failed,
        };
        Failure::new(exit, message)
    }
}

/// The exit code for `error`.
pub(crate) fn exit(error: &anyhow::Error) -> Exit {
    if let Some(failure) = failure_in(error) {
        failure.exit
    } else {
        graph_error_in(error).map_or(Exit::Failed, graph_exit)
    }
}

/// What a `--json` command prints for `error`, or `None` if its document is
/// on stdout already.
pub(crate) fn document(error: &anyhow::Error) -> Option<Json> {
    if failure_in(error).is_some_and(|failure| failure.printed) {
        return None;
    }
    let kind = graph_error_in(error).map_or("other", graph_error_kind);
    Some(json!({ "error": { "kind": kind, "message": format!("{error:#}") } }))
}

fn failure_in(error: &anyhow::Error) -> Option<&Failure> {
    error.chain().find_map(|cause| cause.downcast_ref())
}

fn graph_error_in(error: &anyhow::Error) -> Option<&GraphError> {
    error.chain().find_map(|cause| cause.downcast_ref())
}

fn graph_exit(error: &GraphError) -> Exit {
    match error {
        GraphError::Locked { .. }
        | GraphError::BranchConflict { .. }
        | GraphError::WorkspaceConflict { .. }
        | GraphError::Store(StoreError::CasFailed { .. }) => Exit::TryAgain,
        GraphError::MergeViolations(_) => Exit::Conflicts,
        GraphError::AfterRecovery { source, .. } => graph_exit(source),
        _ => Exit::Failed,
    }
}

/// The `kind` of a graph error, here and in the daemon's error frame. The
/// common ones have a name of their own, so that a program can tell a lock
/// conflict it may retry from an error it may not; the message carries the
/// detail.
pub(crate) fn graph_error_kind(error: &GraphError) -> &'static str {
    match error {
        GraphError::Locked { .. } => "locked",
        GraphError::DirtyWorkspace => "dirty-workspace",
        GraphError::NoSuchBranch { .. } => "no-such-branch",
        GraphError::BranchExists { .. } => "branch-exists",
        GraphError::NoCurrentBranch => "no-current-branch",
        GraphError::NoCommits => "no-commits",
        GraphError::AmbiguousRefspec { .. } | GraphError::AmbiguousHash { .. } => "ambiguous-ref",
        GraphError::NothingToCommit => "nothing-to-commit",
        GraphError::BranchHeld { .. } => "branch-held",
        GraphError::BranchNotMerged { .. } => "branch-not-merged",
        // Not "concurrent-modification": a retry is refused again until the
        // workspace is discarded or its changes are moved to another branch.
        GraphError::BranchMoved { .. } => "branch-moved",
        GraphError::MergeInProgress | GraphError::DiscardDuringMerge => "merge-in-progress",
        GraphError::Store(StoreError::InvalidSignature { .. }) => "invalid-author",
        // "concurrent-modification" (a ref/workspace moved under us — reload
        // and retry), deliberately NOT "conflict": that would collide with
        // the merge verb's `outcome:"conflicts"` ok-frame, which is
        // resolve-these DATA, not a retriable error (PR #270 review M-4).
        GraphError::BranchConflict { .. } | GraphError::WorkspaceConflict { .. } => {
            "concurrent-modification"
        }
        GraphError::AfterRecovery { source, .. } => graph_error_kind(source),
        _ => "graph",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    fn locked() -> GraphError {
        GraphError::Locked {
            holder: "pid 1".into(),
            path: "lock".into(),
        }
    }

    #[test]
    fn an_error_keeps_its_code_and_kind_under_context() {
        let conflict = || GraphError::BranchConflict { name: "b".into() };
        let workspace = || GraphError::WorkspaceConflict { name: "w".into() };
        let recovered = || GraphError::AfterRecovery {
            backups: None,
            source: Box::new(conflict()),
        };
        let store = || GraphError::Store(StoreError::CasFailed { name: "r".into() });
        for (error, code, kind) in [
            (locked(), Exit::TryAgain, "locked"),
            (conflict(), Exit::TryAgain, "concurrent-modification"),
            (workspace(), Exit::TryAgain, "concurrent-modification"),
            (recovered(), Exit::TryAgain, "concurrent-modification"),
            (store(), Exit::TryAgain, "graph"),
            (
                GraphError::MergeViolations(Vec::new()),
                Exit::Conflicts,
                "graph",
            ),
            (GraphError::DirtyWorkspace, Exit::Failed, "dirty-workspace"),
        ] {
            let error = Err::<(), _>(error).context("inner").context("outer");
            let error = error.expect_err("an error");
            assert_eq!(exit(&error), code, "{error:#}");
            let document = document(&error).expect("a document");
            assert_eq!(document["error"]["kind"], kind);
            assert_eq!(document["error"]["message"], format!("{error:#}"));
        }
        let error = anyhow::anyhow!("something else");
        assert_eq!(exit(&error), Exit::Failed);
        assert_eq!(document(&error).expect("one")["error"]["kind"], "other");
    }

    #[test]
    fn a_query_that_meets_a_lock_may_be_tried_again() {
        let failure = Failure::of_query(&QueryError::Graph(locked()), "text".into());
        assert_eq!(exit(&anyhow::Error::new(failure)), Exit::TryAgain);
        let failure = Failure::of_query(&QueryError::WriteAtVersion, "text".into());
        assert_eq!(exit(&anyhow::Error::new(failure)), Exit::Failed);
    }

    #[test]
    fn no_error_document_follows_a_result() {
        let error = anyhow::Error::new(Failure::after_result(Exit::Damaged, "text"));
        assert_eq!(exit(&error), Exit::Damaged);
        assert!(document(&error).is_none());
    }
}
