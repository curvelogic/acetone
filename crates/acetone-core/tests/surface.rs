//! The crate root is usable on its own (ADR-0145): each acetone type that a root
//! item uses, in a method signature, a public field or a variant, is at the
//! root too, and so on through the types that adds.
//!
//! The check reads the committed public-API snapshots, which CI compares with
//! the code (`scripts/bless-public-api.sh`), and the `pub use` lines of
//! `src/lib.rs`, which say where each root name comes from.

use std::collections::{BTreeMap, BTreeSet};

/// A type or function: the crate that defines it, and its name.
type Item = (String, String);

/// Types a root item uses that stay in the unstable modules, as
/// `STABILITY.md` says. Nothing is followed past them.
const DEEP_ONLY: [(&str, &str); 2] = [("acetone_store", "GitStore"), ("acetone_prolly", "Root")];

const SNAPSHOTS: [&str; 5] = [
    include_str!("../../acetone-cypher/public-api.txt"),
    include_str!("../../acetone-graph/public-api.txt"),
    include_str!("../../acetone-model/public-api.txt"),
    include_str!("../../acetone-prolly/public-api.txt"),
    include_str!("../../acetone-store/public-api.txt"),
];

/// The path at the start of `text`: `acetone_graph::repo::Repository`.
fn leading_path(text: &str) -> &str {
    let end = text
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
        .unwrap_or(text.len());
    text[..end].trim_end_matches(':')
}

/// The crate and the last name of a path.
fn item(path: &str) -> Item {
    let (krate, _) = path.split_once("::").expect("a path in a crate");
    let (_, name) = path.rsplit_once("::").expect("a path in a crate");
    (krate.to_owned(), name.to_owned())
}

struct Surface {
    /// What each public item uses, itself included.
    uses: BTreeMap<Item, BTreeSet<Item>>,
}

impl Surface {
    fn read() -> Self {
        let declared = || {
            SNAPSHOTS
                .iter()
                .flat_map(|s| s.lines())
                .filter_map(|line| line.find("pub ").map(|at| &line[at + 4..]))
        };
        let mut types = BTreeSet::new();
        for line in declared() {
            for kind in ["struct ", "enum ", "trait ", "type ", "union "] {
                if let Some(rest) = line.strip_prefix(kind) {
                    types.insert(leading_path(rest));
                }
            }
        }
        // `impl<…> Into<U> for T` gives every type an associated `Error`, and
        // so on: a name directly under another type is not a type of its own.
        let all = types.clone();
        types.retain(|path| {
            path.rsplit_once("::")
                .is_some_and(|(parent, _)| !all.contains(parent))
        });
        let names: BTreeSet<Item> = types.iter().map(|path| item(path)).collect();

        let mut uses: BTreeMap<Item, BTreeSet<Item>> = BTreeMap::new();
        for line in declared() {
            let Some(at) = line.find("acetone_") else {
                continue;
            };
            let declared_path = leading_path(&line[at..]);
            // A member belongs to its type; a free function to itself.
            let mut owner = declared_path;
            while !types.contains(owner) {
                match owner.rsplit_once("::") {
                    Some((parent, _)) => owner = parent,
                    None => {
                        owner = declared_path;
                        break;
                    }
                }
            }
            if !owner.contains("::") {
                continue;
            }
            let used = uses.entry(item(owner)).or_default();
            for (at, _) in line.match_indices("acetone_") {
                let path = leading_path(&line[at..]);
                // A snapshot may name a type by a private path, so a type is
                // known by its crate and name.
                if path.contains("::") && names.contains(&item(path)) {
                    used.insert(item(path));
                }
            }
        }
        Surface { uses }
    }
}

/// What the crate root re-exports by name, from its `pub use` lines.
fn root_items() -> BTreeSet<Item> {
    let source: String = include_str!("../src/lib.rs")
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect();
    let mut items = BTreeSet::new();
    for statement in source.split("pub use ").skip(1) {
        let statement = statement.split(';').next().expect("a statement");
        let (krate, _) = statement.split_once("::").unwrap_or((statement, ""));
        if krate == statement {
            continue; // a whole crate: deep access
        }
        let names = match statement.split_once('{') {
            Some((_, list)) => list.trim_end_matches('}'),
            None => statement.rsplit_once("::").expect("a path").1,
        };
        for name in names.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            let defined = name.split(" as ").next().expect("a name").trim();
            items.insert((krate.to_owned(), defined.to_owned()));
        }
    }
    items
}

#[test]
fn every_type_the_root_uses_is_at_the_root() {
    let surface = Surface::read();
    let root = root_items();
    let deep: BTreeSet<Item> = DEEP_ONLY
        .iter()
        .map(|(krate, name)| (krate.to_string(), name.to_string()))
        .collect();

    let mut missing = BTreeSet::new();
    let mut deep_used = BTreeSet::new();
    for from in &root {
        for to in surface.uses.get(from).into_iter().flatten() {
            if deep.contains(to) {
                deep_used.insert(to.clone());
            } else if !root.contains(to) {
                missing.insert(format!("{}::{} (used by {})", to.0, to.1, from.1));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "re-export these at the crate root, or make them deep access on purpose \
         (ADR-0145):\n{}",
        missing.into_iter().collect::<Vec<_>>().join("\n")
    );
    assert_eq!(deep_used, deep, "DEEP_ONLY names a type no root item uses");
    assert!(root.is_disjoint(&deep), "a deep-only type is at the root");
}

/// The check above passes if the snapshots are misread, so pin what it reads.
#[test]
fn the_snapshots_are_read_as_written() {
    let surface = Surface::read();
    let used_by = |krate: &str, name: &str| {
        surface.uses[&(krate.to_owned(), name.to_owned())]
            .iter()
            .map(|(_, used)| used.as_str())
            .collect::<BTreeSet<_>>()
    };
    // A method's argument and result, under a type with a lifetime.
    assert!(used_by("acetone_graph", "Transaction").contains("SchemaEntry"));
    assert!(used_by("acetone_graph", "Transaction").contains("Manifest"));
    // A variant's fields, a struct's field, and a free function.
    assert!(used_by("acetone_graph", "GraphViolation").contains("PropertyType"));
    assert!(used_by("acetone_graph", "InitOptions").contains("ChunkParams"));
    assert!(used_by("acetone_graph", "check_path_graph").contains("FsckReport"));
    // A type that its snapshot names by a private path.
    assert!(used_by("acetone_graph", "Repository").contains("Signature"));

    // Each root item is found in the snapshot of the crate it comes from.
    let unknown: Vec<_> = root_items()
        .into_iter()
        .filter(|item| !surface.uses.contains_key(item))
        .map(|(_, name)| name)
        .collect();
    assert!(unknown.is_empty(), "in no snapshot: {unknown:?}");
}
