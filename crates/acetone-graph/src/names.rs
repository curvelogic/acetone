//! Which short names a new branch, tag or co-tenant graph may take
//! (ADR-0085).
//!
//! The rules bind **creation** only. A repository may already hold a ref
//! with one of these names, made by an earlier acetone or by plain git: it
//! still lists, checks out and deletes by its short name, and resolves by
//! its full ref path.

use crate::error::GraphError;

/// Ref words acetone itself uses directly under `refs/acetone/` or
/// `refs/worktree/acetone/`, where a co-tenant graph's own name also sits
/// ([`crate::refns`]). A graph with one of these names would share a path
/// with them.
const GRAPH_REF_WORDS: [&str; 8] = [
    "graphs",
    "merge-head",
    "migrate-backups",
    "migrate-journal",
    "workspace",
    "workspaces",
    "worktree-anchors",
    "worktree-graph-anchors",
];

/// Whether `name` has the shape of a full object hash: 40 (SHA-1) or 64
/// (SHA-256) hex digits, in either case.
pub(crate) fn is_full_hash(name: &str) -> bool {
    matches!(name.len(), 40 | 64) && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `name` is one git or acetone reads as a position rather than a
/// ref: `HEAD`, its short form `@`, and git's `*_HEAD` pseudo-refs.
fn is_position_word(name: &str) -> bool {
    name == "@"
        || name == "HEAD"
        || (name.ends_with("_HEAD") && name.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'))
}

/// The reason a new branch, tag or graph may not be called `name`, if any.
fn reserved(name: &str) -> Option<&'static str> {
    if is_full_hash(name) {
        Some("it has the form of a commit hash")
    } else if is_position_word(name) {
        Some("it already names a position in the history")
    } else if name.starts_with('-') {
        Some("it starts with '-', like a command-line option")
    } else if name.starts_with("refs/") {
        Some("it starts with 'refs/', like a full ref path")
    } else {
        None
    }
}

/// Check the short name of a new branch or tag. `existing` holds the short
/// names already taken in the same namespace: git stores refs as paths, so
/// `a` and `a/b` cannot both exist.
pub(crate) fn check_new_ref_name<'a>(
    kind: &'static str,
    name: &str,
    existing: impl IntoIterator<Item = &'a str>,
) -> Result<(), GraphError> {
    if let Some(reason) = reserved(name) {
        return Err(GraphError::ReservedName {
            kind,
            name: name.to_owned(),
            reason,
        });
    }
    let beneath = |inner: &str, outer: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    match existing
        .into_iter()
        .find(|taken| beneath(name, taken) || beneath(taken, name))
    {
        Some(taken) => Err(GraphError::NameConflict {
            kind,
            name: name.to_owned(),
            existing: taken.to_owned(),
        }),
        None => Ok(()),
    }
}

/// The reason a new co-tenant graph may not be called `name`, if any. Ref
/// words compare without case, because a loose ref is a file and some file
/// systems ignore case.
pub(crate) fn reserved_graph_name(name: &str) -> Option<&'static str> {
    reserved(name).or_else(|| {
        GRAPH_REF_WORDS
            .iter()
            .any(|word| word.eq_ignore_ascii_case(name))
            .then_some("acetone uses this name for its own refs")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_names_are_allowed() {
        for name in [
            "main",
            "v1.0",
            "feature/head",
            "head",
            "a-b",
            "graphs",
            "OVERHEAD",
            "deadbeef",
            "refs",
            "x@y",
        ] {
            check_new_ref_name("branch", name, []).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        for name in ["main", "assets", "graph", "work-space"] {
            assert_eq!(reserved_graph_name(name), None, "{name}");
        }
    }

    #[test]
    fn a_path_component_conflicts_but_a_shared_prefix_does_not() {
        let taken = ["a", "deep/er/name"];
        for name in ["a/b", "deep", "deep/er"] {
            assert!(
                matches!(
                    check_new_ref_name("tag", name, taken),
                    Err(GraphError::NameConflict { .. })
                ),
                "{name}"
            );
        }
        for name in ["ab", "deep/err", "deep/er/names"] {
            check_new_ref_name("tag", name, taken).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }
}
