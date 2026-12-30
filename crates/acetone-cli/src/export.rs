//! The `export` subcommand: dump a graph version as per-label node tables and
//! per-type edge tables in CSV or JSON/NDJSON (spec §7, §9 — the seed of the
//! relational projection). The inverse of `import`.
//!
//! Thin client: pure output formatting over a read snapshot, like
//! `query --format`. Node key properties are re-exposed under their declared
//! names (the record stores only non-key properties, spec §2/§3), so a node's
//! full identity survives.
//!
//! **Round-trip fidelity.** `json`/`ndjson` are the faithful formats: they
//! preserve value types and distinguish absent from present properties, so
//! export → import into a fresh repo with the same schema reproduces identical
//! map roots (Invariant #1) for every value type the system can store —
//! *except* non-finite floats (NaN/±Inf are not JSON-representable and export
//! as `null`; rare, and flagged as a limitation). `csv` is a **lossy**
//! relational/spreadsheet export: cells are untyped (so numeric/bool values
//! reimport as strings unless the target schema declares their types — which
//! the CLI cannot do yet), and an empty cell cannot distinguish an absent
//! property from a null or empty-string one. CSV therefore round-trips exactly
//! only for a label whose nodes all carry the same, all-string, non-null
//! property set (and edges with uniform discriminators). Use `json`/`ndjson`
//! when a faithful round-trip matters.
//!
//! Whole-graph export is not yet self-describing: reimport needs the caller to
//! supply each relationship type's endpoint labels (`--from`/`--to`) and
//! discriminator field. A type spanning more than one endpoint label pair is
//! rejected rather than silently mis-exported (see `edge_table`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use acetone_core::model::Value;
use acetone_core::model::graph_keys::{EdgeKey, NodeKey};
use acetone_core::model::records::NodeRecord;
use acetone_core::model::schema::SchemaEntry;
use anyhow::{Context, Result, bail};
use unicode_normalization::UnicodeNormalization;

use crate::output::{errln, outln};
use crate::value::sanitise_identifier;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Csv,
    /// CSV whose text cells a spreadsheet cannot run ([`spreadsheet_text`]).
    SpreadsheetCsv,
    Json,
    Ndjson,
}

impl Format {
    pub(crate) fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "csv" => Format::Csv,
            "json" => Format::Json,
            "ndjson" => Format::Ndjson,
            other => bail!("unknown export format {other:?}"),
        })
    }
    fn ext(self) -> &'static str {
        match self {
            Format::Csv | Format::SpreadsheetCsv => "csv",
            Format::Json => "json",
            Format::Ndjson => "ndjson",
        }
    }
}

/// Run the `export` subcommand.
pub fn run(
    repo_path: &Path,
    graph: Option<&str>,
    format: &str,
    label: Option<&str>,
    edge: Option<&str>,
    out: Option<&Path>,
    spreadsheet: bool,
) -> Result<()> {
    let format = match Format::parse(format)? {
        Format::Csv if spreadsheet => Format::SpreadsheetCsv,
        _ if spreadsheet => bail!("--spreadsheet applies to --format csv only"),
        format => format,
    };
    let repo = crate::commands::open(repo_path, graph)?;
    let snapshot = repo.workspace_snapshot()?;
    let schema = snapshot.schema_entries()?;
    let nodes = snapshot.nodes()?;
    let edges = snapshot.edges()?;

    match (label, edge) {
        (Some(_), Some(_)) => bail!("--label and --edge are mutually exclusive"),
        (Some(label), None) => {
            let table = node_table(&nodes, &key_names(&schema), label);
            write_table(&table, format, out)?;
            report_one(&table, label, TableKind::Nodes, out);
        }
        (None, Some(rtype)) => {
            let table = edge_table(&edges, rtype)?;
            write_table(&table, format, out)?;
            report_one(&table, rtype, TableKind::Edges, out);
        }
        (None, None) => {
            let dir = out.context("exporting the whole graph needs --out <dir>")?;
            export_all(&whole_graph(&nodes, &edges, &schema, format)?, format, dir)?;
        }
    }
    Ok(())
}

/// Say what a one-table export wrote: on stderr if the table itself went to
/// stdout, so that stdout holds the table and nothing else.
fn report_one(table: &Table, name: &str, kind: TableKind, out: Option<&Path>) {
    let line = format!(
        "exported {} {} {}",
        table.rows.len(),
        sanitise_identifier(name),
        kind.unit()
    );
    match out {
        Some(_) => outln!("{line}"),
        None => errln!("{line}"),
    }
}

/// Map each label to its declared key property names.
pub(crate) fn key_names(schema: &[SchemaEntry]) -> BTreeMap<String, Vec<String>> {
    schema
        .iter()
        .filter_map(|e| match e {
            SchemaEntry::Label { name, def } => Some((name.clone(), def.key().to_vec())),
            _ => None,
        })
        .collect()
}

/// A tabular result: ordered column names and string/typed cells per row.
pub(crate) struct Table {
    pub(crate) columns: Vec<String>,
    pub(crate) rows: Vec<BTreeMap<String, Value>>,
}

/// A node's full property map: re-exposed key properties (in key order) plus
/// the record's non-key properties.
fn node_properties(
    key: &NodeKey,
    record: &NodeRecord,
    key_names: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, Value> {
    let mut props = record.properties().clone();
    if let Some(names) = key_names.get(key.label()) {
        for (name, value) in names.iter().zip(key.key()) {
            props.entry(name.clone()).or_insert_with(|| value.clone());
        }
    }
    props
}

/// Build the node table for one label: key columns first (declaration order),
/// then the union of non-key property names, sorted.
pub(crate) fn node_table(
    nodes: &[(NodeKey, NodeRecord)],
    key_names: &BTreeMap<String, Vec<String>>,
    label: &str,
) -> Table {
    let key_cols = key_names.get(label).cloned().unwrap_or_default();
    let mut non_key: BTreeSet<String> = BTreeSet::new();
    let mut rows = Vec::new();
    for (key, record) in nodes.iter().filter(|(k, _)| k.label() == label) {
        let props = node_properties(key, record, key_names);
        for name in props.keys() {
            if !key_cols.contains(name) {
                non_key.insert(name.clone());
            }
        }
        rows.push(props);
    }
    let mut columns = key_cols;
    columns.extend(non_key);
    Table { columns, rows }
}

/// Build the edge table for one relationship type. v0.1 supports single-column
/// endpoint keys: columns `src`, `dst`, an optional `disc`, then edge
/// properties (labels are supplied at import via `--from`/`--to`). Because the
/// table drops endpoint labels — import supplies one `--from`/`--to` pair for
/// the whole table — a type must connect a single `(srcLabel, dstLabel)` pair,
/// or the flat table cannot round-trip; that is rejected loudly here.
pub(crate) fn edge_table(
    edges: &[(EdgeKey, acetone_core::model::records::EdgeRecord)],
    rtype: &str,
) -> Result<Table> {
    let mut non_key: BTreeSet<String> = BTreeSet::new();
    let mut has_disc = false;
    let mut endpoints: Option<(String, String)> = None;
    let mut rows = Vec::new();
    for (key, record) in edges.iter().filter(|(k, _)| k.rtype() == rtype) {
        if key.src().key().len() != 1 || key.dst().key().len() != 1 {
            bail!(
                "exporting edges of type {rtype:?} needs single-column endpoint keys \
                 (composite-key edge export is not yet supported)"
            );
        }
        let pair = (key.src().label().to_owned(), key.dst().label().to_owned());
        match &endpoints {
            None => endpoints = Some(pair),
            Some(seen) if *seen != pair => {
                bail!(
                    "edges of type {rtype:?} connect more than one label pair \
                     ({}→{} and {}→{}); a flat edge table drops endpoint labels and \
                     cannot round-trip this — export is not yet supported for it",
                    seen.0,
                    seen.1,
                    pair.0,
                    pair.1
                );
            }
            Some(_) => {}
        }
        let mut row = BTreeMap::new();
        row.insert("src".to_owned(), key.src().key()[0].clone());
        row.insert("dst".to_owned(), key.dst().key()[0].clone());
        if !matches!(key.disc(), Value::Null) {
            row.insert("disc".to_owned(), key.disc().clone());
            has_disc = true;
        }
        for (name, value) in record.properties() {
            // `src`, `dst` and `disc` are the flat edge table's reserved
            // endpoint/discriminator columns. An edge property with one of those
            // names would otherwise overwrite the endpoint value in the row and
            // produce a duplicate column — silently corrupting the export and
            // breaking round-trip. Reject it rather than emit a wrong table.
            if matches!(name.as_str(), "src" | "dst" | "disc") {
                bail!(
                    "edges of type {rtype:?} have a property named {name:?}, which collides \
                     with the reserved endpoint/discriminator column of the flat edge table; \
                     a flat export cannot round-trip it (rename the property, or project it \
                     under a different name) — not yet supported"
                );
            }
            non_key.insert(name.clone());
            row.insert(name.clone(), value.clone());
        }
        rows.push(row);
    }
    let mut columns = vec!["src".to_owned(), "dst".to_owned()];
    if has_disc {
        columns.push("disc".to_owned());
    }
    columns.extend(non_key);
    Ok(Table { columns, rows })
}

/// The label and relationship-type table names a whole-graph export covers:
/// everything declared in the schema plus anything present in the data but
/// not declared.
fn table_names(
    schema: &[SchemaEntry],
    nodes: &[(NodeKey, NodeRecord)],
    edges: &[(EdgeKey, acetone_core::model::records::EdgeRecord)],
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut labels: BTreeSet<String> = BTreeSet::new();
    let mut rtypes: BTreeSet<String> = BTreeSet::new();
    for entry in schema {
        match entry {
            SchemaEntry::Label { name, .. } => {
                labels.insert(name.clone());
            }
            SchemaEntry::RelType { name, .. } => {
                rtypes.insert(name.clone());
            }
            SchemaEntry::Index { .. } => {}
        }
    }
    labels.extend(nodes.iter().map(|(k, _)| k.label().to_owned()));
    rtypes.extend(edges.iter().map(|(k, _)| k.rtype().to_owned()));
    (labels, rtypes)
}

/// What a table of a whole-graph export holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TableKind {
    Nodes,
    Edges,
}

impl TableKind {
    /// The directory its tables go in. Two, so that a label and a
    /// relationship type of one name do not meet.
    fn dir(self) -> &'static str {
        match self {
            TableKind::Nodes => "nodes",
            TableKind::Edges => "relationships",
        }
    }
    fn unit(self) -> &'static str {
        match self {
            TableKind::Nodes => "node(s)",
            TableKind::Edges => "edge(s)",
        }
    }
}

/// One table of a whole-graph export.
pub(crate) struct NamedTable {
    pub(crate) kind: TableKind,
    /// The label or relationship type.
    pub(crate) name: String,
    /// Its file name within the directory of its kind.
    file: String,
    pub(crate) table: Table,
}

/// Every table of a whole-graph export, node tables first, for the CLI and
/// the daemon alike. Whatever would stop the export stops it here, before
/// either has written anything.
pub(crate) fn whole_graph(
    nodes: &[(NodeKey, NodeRecord)],
    edges: &[(EdgeKey, acetone_core::model::records::EdgeRecord)],
    schema: &[SchemaEntry],
    format: Format,
) -> Result<Vec<NamedTable>> {
    let key_names = key_names(schema);
    let (labels, rtypes) = table_names(schema, nodes, edges);
    let mut tables = Vec::new();
    for (kind, names) in [(TableKind::Nodes, labels), (TableKind::Edges, rtypes)] {
        let mut taken: BTreeMap<String, String> = BTreeMap::new();
        for name in names {
            let file = safe_filename(&name, format)?;
            if let Some(other) = taken.insert(file_identity(&file), name.clone()) {
                bail!(
                    "cannot export the whole graph: the tables of {other:?} and {name:?} would \
                     share a file where file names ignore case or how an accent is encoded; \
                     export each on its own with --label/--edge and --out <file>"
                );
            }
            let table = match kind {
                TableKind::Nodes => node_table(nodes, &key_names, &name),
                TableKind::Edges => edge_table(edges, &name)?,
            };
            tables.push(NamedTable {
                kind,
                name,
                file,
                table,
            });
        }
    }
    Ok(tables)
}

/// What a file name is to a filesystem that ignores case, or that takes a
/// composed and a decomposed accent for one character, as macOS does. Names
/// with different identities are different files there.
fn file_identity(file: &str) -> String {
    // Decomposed before and after, as Unicode's caseless match (D145) is.
    // Lower case first: `ẞ` has no upper case, but its lower case `ß` has
    // one, `SS`.
    let folded = file
        .nfd()
        .collect::<String>()
        .to_lowercase()
        .to_uppercase()
        .to_lowercase();
    folded.nfd().collect()
}

/// Write the tables under `dir`, all of them or none.
///
/// They are written to a directory beside their places first, then moved in.
/// If a move fails, those already made are undone.
fn export_all(tables: &[NamedTable], format: Format, dir: &Path) -> Result<()> {
    // `dir` and the parents that have to be made for it, innermost first.
    let missing: Vec<&Path> = dir.ancestors().take_while(|d| !d.exists()).collect();
    let written = std::fs::create_dir_all(dir)
        .with_context(|| format!("creating export directory {}", dir.display()))
        .and_then(|()| write_all(tables, format, dir));
    if written.is_err() {
        for made in missing {
            // Removes it only if it is empty.
            let _ = std::fs::remove_dir(made);
        }
    }
    written?;
    for table in tables {
        let path = dir.join(table.kind.dir()).join(&table.file);
        outln!(
            "exported {} {} → {}",
            table.table.rows.len(),
            table.kind.unit(),
            sanitise_identifier(&path.display().to_string())
        );
    }
    Ok(())
}

/// The work of [`export_all`] once `dir` exists.
fn write_all(tables: &[NamedTable], format: Format, dir: &Path) -> Result<()> {
    // Within `dir`, so that a move never crosses filesystems. It is deleted,
    // with what is in it, however this ends, unless a file that was here
    // before cannot be put back from it.
    let staging = tempfile::Builder::new()
        .prefix(".acetone-export-")
        .tempdir_in(dir)
        .with_context(|| format!("creating a directory in {}", dir.display()))?;
    let new_file = |i: usize| staging.path().join(format!("{i}.new"));
    let old_file = |i: usize| staging.path().join(format!("{i}.old"));
    for (i, table) in tables.iter().enumerate() {
        std::fs::write(new_file(i), render_table(&table.table, format))
            .with_context(|| format!("writing the table of {:?}", table.name))?;
    }

    // What to undo, oldest first.
    let mut made_dirs = Vec::new();
    let mut moved: Vec<Move> = Vec::new();
    let placed = (|| -> Result<()> {
        for kind in [TableKind::Nodes, TableKind::Edges] {
            let sub = dir.join(kind.dir());
            if tables.iter().any(|t| t.kind == kind) && !sub.is_dir() {
                std::fs::create_dir(&sub).with_context(|| format!("creating {}", sub.display()))?;
                made_dirs.push(sub);
            }
        }
        for (i, table) in tables.iter().enumerate() {
            let path = dir.join(table.kind.dir()).join(&table.file);
            let context = || format!("writing export to {}", path.display());
            if path.is_dir() {
                bail!("{}: it is a directory", context());
            }
            let old = if path.symlink_metadata().is_ok() {
                std::fs::rename(&path, old_file(i)).with_context(context)?;
                Some(old_file(i))
            } else {
                None
            };
            let replaced = old.is_some();
            moved.push((path.clone(), old));
            // Two names can still be one file, by a link or by a rule
            // `file_identity` does not know. Then the file just moved aside
            // is a table of this export.
            if replaced
                && let Some(clash) = moved[..i]
                    .iter()
                    .position(|(p, _)| p.symlink_metadata().is_err())
            {
                bail!(
                    "{}: the table of {:?} is in the same file here",
                    context(),
                    tables[clash].name
                );
            }
            std::fs::rename(new_file(i), &path).with_context(context)?;
        }
        Ok(())
    })();
    placed.map_err(|error| {
        let stranded = undo(&moved);
        for sub in made_dirs.iter().rev() {
            let _ = std::fs::remove_dir(sub);
        }
        keep_stranded(error, staging, &stranded)
    })
}

/// The error of an export that was undone. If files that were there before
/// could not be put back, `staging` holds the only copy: it is kept, and the
/// error says where each file is.
fn keep_stranded(
    error: anyhow::Error,
    staging: tempfile::TempDir,
    stranded: &[(PathBuf, PathBuf)],
) -> anyhow::Error {
    if stranded.is_empty() {
        return error;
    }
    let _ = staging.keep();
    let files = stranded
        .iter()
        .map(|(path, old)| format!("{} is now {}", path.display(), old.display()))
        .collect::<Vec<_>>()
        .join(", ");
    error.context(format!(
        "the export failed, and files it had moved could not be put back: {files}"
    ))
}

/// A file put in place, and where the file it replaced now is.
type Move = (PathBuf, Option<PathBuf>);

/// Undo `moved`, the last first. Returns the files that could not be put
/// back, each with where it is.
fn undo(moved: &[Move]) -> Vec<(PathBuf, PathBuf)> {
    let mut stranded = Vec::new();
    for (path, old) in moved.iter().rev() {
        match old {
            Some(old) if std::fs::rename(old, path).is_err() => {
                stranded.push((path.clone(), old.clone()));
            }
            Some(_) => {}
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    stranded
}

/// A filesystem-safe file name `<name>.<ext>` for a schema-declared label or
/// relationship type. These names are user-controlled, so one containing a
/// path separator, `..`, a NUL, or a control character could escape `--out`
/// or corrupt the write; reject it (export that table on its own with an
/// explicit `--out <file>` instead).
fn safe_filename(name: &str, format: Format) -> Result<String> {
    let unsafe_component = name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\'])
        || name.chars().any(|c| c.is_control());
    if unsafe_component {
        bail!(
            "cannot derive a safe file name for {name:?}; export it individually \
             with --label/--edge and --out <file>"
        );
    }
    Ok(format!("{name}.{}", format.ext()))
}

/// Serialise a table to its textual form — the one rendering the CLI
/// writes to files/stdout and the daemon's `export` verb streams as chunk
/// frames (acetone-zavr.4), so the two surfaces cannot drift.
pub(crate) fn render_table(table: &Table, format: Format) -> String {
    match format {
        Format::Csv => to_csv(table, false),
        Format::SpreadsheetCsv => to_csv(table, true),
        Format::Json => to_json(table, false),
        Format::Ndjson => to_json(table, true),
    }
}

/// Serialise a table and write it to `out` (a file) or stdout.
fn write_table(table: &Table, format: Format, out: Option<&Path>) -> Result<()> {
    let text = render_table(table, format);
    match out {
        Some(path) => std::fs::write(path, text)
            .with_context(|| format!("writing export to {}", path.display()))?,
        None => {
            // `outln!` ends the last line. No more than that is cut: a blank
            // last line can be a row.
            let text = text.strip_suffix('\n').unwrap_or(&text);
            // A pipe gets the exact text; a person's terminal gets what is
            // safe to show.
            if std::io::stdout().is_terminal() {
                outln!("{}", for_terminal(text));
            } else {
                outln!("{text}");
            }
        }
    }
    Ok(())
}

/// `text` as it may be shown on a terminal, line breaks kept.
fn for_terminal(text: &str) -> String {
    text.split('\n')
        .map(crate::value::sanitise_line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn to_csv(table: &Table, spreadsheet: bool) -> String {
    let text_cell = |text: String| {
        if spreadsheet {
            spreadsheet_text(text)
        } else {
            text
        }
    };
    let mut out = String::new();
    out.push_str(
        &table
            .columns
            .iter()
            .map(|c| csv_field(&text_cell(c.clone())))
            .collect::<Vec<_>>()
            .join(","),
    );
    out.push('\n');
    for row in &table.rows {
        let line = table
            .columns
            .iter()
            .map(|col| match row.get(col) {
                Some(v @ Value::String(_)) => csv_field(&text_cell(csv_cell(v))),
                Some(v) => csv_field(&csv_cell(v)),
                None => String::new(),
            })
            .collect::<Vec<_>>()
            .join(",");
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// JSON text. Characters that would change how a terminal shows the text are
/// written as `\uXXXX`, which a parser reads back as the same character.
fn to_json(table: &Table, ndjson: bool) -> String {
    let objects: Vec<serde_json::Value> = table
        .rows
        .iter()
        .map(|row| {
            let map: serde_json::Map<String, serde_json::Value> = table
                .columns
                .iter()
                .filter_map(|col| row.get(col).map(|v| (col.clone(), json_of(v))))
                .collect();
            serde_json::Value::Object(map)
        })
        .collect();
    let text = if ndjson {
        objects
            .iter()
            .map(|o| serde_json::to_string(o).expect("json"))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        serde_json::to_string_pretty(&objects).expect("json")
    };
    crate::json::escape_residual_controls(&text)
}

/// A CSV cell rendering of a scalar/list value (lists as JSON text). Bytes and
/// temporal values render as strings, matching the query representation.
fn csv_cell(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Int(n) => n.to_string(),
        // With its fraction or exponent, so it never reads as an integer.
        Value::Float(f) => format!("{f:?}"),
        Value::String(s) => s.clone(),
        Value::Bytes(b) => hex(b),
        Value::List(_) => serde_json::to_string(&json_of(value)).unwrap_or_default(),
        other => format!("{other:?}"),
    }
}

/// A JSON rendering of a value (Bytes/temporal as strings; NaN as null).
fn json_of(value: &Value) -> serde_json::Value {
    use serde_json::Value as J;
    match value {
        Value::Null => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Int(n) => J::Number((*n).into()),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(J::Number)
            .unwrap_or(J::Null),
        Value::String(s) => J::String(s.clone()),
        Value::Bytes(b) => J::String(hex(b)),
        Value::List(items) => J::Array(items.iter().map(json_of).collect()),
        other => J::String(format!("{other:?}")),
    }
}

/// `text` as a cell a spreadsheet keeps as text. Spreadsheets run a cell that
/// starts with `=`, `+`, `-` or `@` (or their full-width forms, or a tab or
/// line break before one) as a formula; a leading apostrophe marks it as
/// text. A number is left as it is. This holds for a spreadsheet that splits
/// cells at commas: one that splits at `;` makes its own cells of the text.
pub(crate) fn spreadsheet_text(text: String) -> String {
    let formula = text.starts_with([
        '=', '+', '-', '@', '\t', '\r', '\n', '\u{ff1d}', '\u{ff0b}', '\u{ff0d}', '\u{ff20}',
    ]);
    if formula && text.parse::<f64>().is_err() {
        format!("'{text}")
    } else {
        text
    }
}

/// Quote a CSV field when it contains a comma, quote, or newline (RFC 4180).
pub(crate) fn csv_field(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use acetone_core::model::schema::LabelDef;

    fn schema() -> Vec<SchemaEntry> {
        vec![SchemaEntry::Label {
            name: "Host".into(),
            def: LabelDef::new(vec!["name".into()], BTreeMap::new(), [], []).expect("label"),
        }]
    }

    fn host(name: &str, props: &[(&str, Value)]) -> (NodeKey, NodeRecord) {
        (
            NodeKey::new("Host", vec![Value::String(name.into())]).expect("key"),
            NodeRecord::new(
                [],
                props
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), v.clone()))
                    .collect(),
            ),
        )
    }

    #[test]
    fn a_file_that_cannot_be_put_back_is_kept_and_named() {
        let dir = tempfile::tempdir().expect("tempdir");
        let staging = tempfile::tempdir_in(dir.path()).expect("tempdir");
        let old = staging.path().join("0.old");
        std::fs::write(&old, "mine").expect("write");
        // Its directory has gone, so the move back fails.
        let path = dir.path().join("gone/K.csv");
        let stranded = undo(&[(path.clone(), Some(old.clone()))]);
        assert_eq!(stranded, [(path.clone(), old.clone())]);
        let error = keep_stranded(anyhow::anyhow!("disk full"), staging, &stranded);
        assert_eq!(std::fs::read_to_string(&old).expect("kept"), "mine");
        let text = format!("{error:#}");
        for part in [
            &path.display().to_string(),
            &old.display().to_string(),
            "disk full",
        ] {
            assert!(text.contains(part), "{text}");
        }
    }

    #[test]
    fn node_table_puts_key_first_then_sorted_non_key() {
        let nodes = vec![
            host(
                "web1",
                &[
                    ("os", Value::String("linux".into())),
                    ("cores", Value::Int(8)),
                ],
            ),
            host("db1", &[("cores", Value::Int(16))]), // missing `os`
        ];
        let table = node_table(&nodes, &key_names(&schema()), "Host");
        assert_eq!(table.columns, vec!["name", "cores", "os"]);
        assert_eq!(table.rows.len(), 2);
        // The key value is re-exposed under its declared name.
        assert_eq!(
            table.rows[0].get("name"),
            Some(&Value::String("web1".into()))
        );
    }

    #[test]
    fn csv_serialises_header_and_quotes_special_fields() {
        let nodes = vec![host(
            "a,b",
            &[("note", Value::String("has \"quote\"".into()))],
        )];
        let table = node_table(&nodes, &key_names(&schema()), "Host");
        let csv = to_csv(&table, false);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines[0], "name,note");
        assert_eq!(lines[1], "\"a,b\",\"has \"\"quote\"\"\"");
    }

    #[test]
    fn safe_filename_rejects_path_traversal_and_absolute_names() {
        assert!(safe_filename("Host", Format::Csv).is_ok());
        // Absolute path (Path::join would replace the base) and traversal.
        assert!(safe_filename("/etc/passwd", Format::Csv).is_err());
        assert!(safe_filename("../../etc/x", Format::Csv).is_err());
        assert!(safe_filename("a/b", Format::Csv).is_err());
        assert!(safe_filename("a\\b", Format::Csv).is_err());
        assert!(safe_filename("..", Format::Csv).is_err());
        assert!(safe_filename("", Format::Csv).is_err());
        assert!(safe_filename("a\nb", Format::Csv).is_err());
    }

    #[test]
    fn edge_table_rejects_heterogeneous_endpoint_labels() {
        use acetone_core::model::records::EdgeRecord;
        let edge = |src_label: &str, dst_label: &str| {
            let src = NodeKey::new(src_label, vec![Value::String("s".into())]).unwrap();
            let dst = NodeKey::new(dst_label, vec![Value::String("d".into())]).unwrap();
            (
                EdgeKey::new(src, "RUNS", dst, Value::Null).unwrap(),
                EdgeRecord::new(BTreeMap::new()),
            )
        };
        // Uniform label pair: fine.
        assert!(
            edge_table(
                &[edge("Host", "Software"), edge("Host", "Software")],
                "RUNS"
            )
            .is_ok()
        );
        // A second label pair for the same type: rejected loudly.
        assert!(
            edge_table(
                &[edge("Host", "Software"), edge("Container", "Software")],
                "RUNS"
            )
            .is_err()
        );
    }

    #[test]
    fn edge_table_rejects_a_property_colliding_with_a_reserved_column() {
        // U10 (pre-0.1 review): an edge property named src/dst/disc would
        // overwrite the endpoint/discriminator column and duplicate it —
        // silent corruption. Reject it rather than emit a wrong table.
        use acetone_core::model::records::EdgeRecord;
        let src = NodeKey::new("Host", vec![Value::String("s".into())]).unwrap();
        let dst = NodeKey::new("Host", vec![Value::String("d".into())]).unwrap();
        for reserved in ["src", "dst", "disc"] {
            let record = EdgeRecord::new(BTreeMap::from([(reserved.to_string(), Value::Int(1))]));
            let edge = (
                EdgeKey::new(src.clone(), "R", dst.clone(), Value::Null).unwrap(),
                record,
            );
            match edge_table(&[edge], "R") {
                Err(e) => {
                    let msg = e.to_string();
                    assert!(
                        msg.contains("reserved") && msg.contains(reserved),
                        "expected a reserved-column error naming {reserved:?}, got: {msg}"
                    );
                }
                Ok(_) => panic!("expected a reserved-column error for {reserved:?}"),
            }
        }
        // A non-colliding property still exports fine.
        let ok = EdgeRecord::new(BTreeMap::from([("weight".to_string(), Value::Int(1))]));
        let edge = (EdgeKey::new(src, "R", dst, Value::Null).unwrap(), ok);
        assert!(edge_table(&[edge], "R").is_ok());
    }

    #[test]
    fn ndjson_omits_absent_properties_and_preserves_types() {
        let nodes = vec![host(
            "web1",
            &[("cores", Value::Int(8)), ("up", Value::Bool(true))],
        )];
        let table = node_table(&nodes, &key_names(&schema()), "Host");
        let nd = to_json(&table, true);
        let value: serde_json::Value = serde_json::from_str(nd.lines().next().unwrap()).unwrap();
        assert_eq!(value["cores"], serde_json::json!(8));
        assert_eq!(value["up"], serde_json::json!(true));
        assert_eq!(value["name"], serde_json::json!("web1"));
        // A property this node lacks is absent, not null.
        assert!(value.get("os").is_none());
    }

    #[test]
    fn text_that_a_spreadsheet_would_run_is_marked() {
        for text in ["=1", "+a", "-a", "@a", "\t=1", "\r=1", "\n=1", "\u{ff1d}1"] {
            assert_eq!(spreadsheet_text(text.into()), format!("'{text}"));
        }
        for text in ["a=1", "-1.5", "+2", ""] {
            assert_eq!(spreadsheet_text(text.into()), text);
        }
    }
}
