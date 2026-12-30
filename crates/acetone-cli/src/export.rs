//! The `export` subcommand: write the tables of a graph version
//! ([`acetone_core::graph::projection`], spec §7, §9) as CSV or JSON/NDJSON.
//! The inverse of `import`.
//!
//! **Round-trip fidelity.** `json`/`ndjson` are the faithful formats: every
//! value has one JSON form (ADR-0105) that import reads back as itself, and an
//! absent property is left out. `csv` is a **lossy** export: a cell is text,
//! so a value comes back as its own type only if the schema declares one
//! (`declare-label --type`), and an empty cell stands for a null as well as an
//! absent property (the empty string is `""`, ADR-0109).
//!
//! **A whole-graph export describes itself** (ADR-0111): beside its tables is
//! a manifest with the schema and the meaning of their columns
//! ([`crate::manifest`]), which `import <dir>` reads, so that export then
//! import gives identical map roots (Invariant #1).

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use acetone_core::graph::Snapshot;
use acetone_core::graph::projection::{self, EdgeTable, EndpointColumns, NodeTable, Table};
use acetone_core::model::Value;
use acetone_core::model::json::to_json;
use anyhow::{Context, Result, bail};
use unicode_normalization::UnicodeNormalization;

use crate::import::{EndpointSpec, Mapping};
use crate::manifest::{self, Manifest};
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
    /// The name `import` knows it by.
    fn name(self) -> &'static str {
        self.ext()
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
    match (label, edge) {
        (Some(_), Some(_)) => bail!("--label and --edge are mutually exclusive"),
        (Some(label), None) => {
            let NodeTable { table, labels, .. } = one_label(&snapshot, label)?;
            write_table(&table, format, out)?;
            report_one(&table, label, TableKind::Nodes, labels.as_deref(), out);
        }
        (None, Some(rtype)) => {
            let EdgeTable { table, .. } = one_type(&snapshot, rtype)?;
            write_table(&table, format, out)?;
            report_one(&table, rtype, TableKind::Edges, None, out);
        }
        (None, None) => {
            let dir = out.context("exporting the whole graph needs --out <dir>")?;
            export_all(&whole_graph(&snapshot, format)?, format, dir)?;
        }
    }
    Ok(())
}

/// Say what a one-table export wrote: on stderr if the table itself went to
/// stdout, so that stdout holds the table and nothing else.
fn report_one(
    table: &Table,
    name: &str,
    kind: TableKind,
    labels: Option<&str>,
    out: Option<&Path>,
) {
    let mut line = format!(
        "exported {} {} {}",
        table.rows.len(),
        sanitise_identifier(name),
        kind.unit()
    );
    // Without that option an import takes the labels for a property.
    if let Some(column) = labels {
        line += &format!("; to import their other labels, add --labels {column}");
    }
    match out {
        Some(_) => outln!("{line}"),
        None => errln!("{line}"),
    }
}

/// The nodes of one label, for `export --label`.
pub(crate) fn one_label(snapshot: &Snapshot<'_>, label: &str) -> Result<NodeTable> {
    let (schema, nodes) = (snapshot.schema_entries()?, snapshot.nodes()?);
    projection::node_table(&schema, &nodes, label)
        .with_context(|| format!("exporting the nodes of label {label:?}"))
}

/// The relationships of one type, for `export --edge`. Nothing beside such a
/// table says what its columns mean, so it is refused where they would not be
/// the ones `import --from`/`--to`/`--disc` is told of by custom.
pub(crate) fn one_type(snapshot: &Snapshot<'_>, rtype: &str) -> Result<EdgeTable> {
    let (schema, edges) = (snapshot.schema_entries()?, snapshot.edges()?);
    let mut tables = projection::edge_tables(&schema, &edges, rtype)
        .with_context(|| format!("exporting the relationships of type {rtype:?}"))?;
    if tables.len() > 1 {
        let pairs: Vec<String> = tables
            .iter()
            .filter_map(|t| t.ends.as_ref())
            .map(|(from, to)| format!("{:?} to {:?}", from.label, to.label))
            .collect();
        bail!(
            "relationships of type {rtype:?} connect more than one pair of labels ({}), and \
             one table has no place for the labels; export the whole graph (--out <dir>, no \
             --edge), which gives each pair its own table",
            pairs.join(", ")
        );
    }
    let table = tables.pop().context("a type has a table")?;
    // A column that had to give way to a property starts with `_`.
    let ends = table.ends.iter().flat_map(|(from, to)| [from, to]);
    let special = ends.flat_map(|end| &end.columns).chain(&table.disc);
    if let Some(moved) = special.into_iter().find(|column| column.starts_with('_')) {
        let property = moved.trim_start_matches('_');
        bail!(
            "relationships of type {rtype:?} have a property named {property:?}, which is also \
             the name of a column for an endpoint or the discriminator; export the whole graph \
             (--out <dir>, no --edge), which says which column is which"
        );
    }
    Ok(table)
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

/// A whole-graph export: every table, and the manifest that says what they
/// are.
pub(crate) struct WholeGraph {
    pub(crate) tables: Vec<NamedTable>,
    manifest: String,
}

/// One table of a whole-graph export.
pub(crate) struct NamedTable {
    pub(crate) kind: TableKind,
    /// The label or relationship type.
    pub(crate) name: String,
    /// Its place under the directory of the export, with `/` between names.
    file: String,
    /// What its columns mean. `None` for a type without relationships, whose
    /// table holds nothing to read.
    pub(crate) mapping: Option<Mapping>,
    pub(crate) table: Table,
}

/// Every table of a whole-graph export, node tables first, for the CLI and
/// the daemon alike. Whatever would stop the export stops it here, before
/// either has written anything.
pub(crate) fn whole_graph(snapshot: &Snapshot<'_>, format: Format) -> Result<WholeGraph> {
    let schema = snapshot.schema_entries()?;
    let (nodes, edges) = projection::project(&schema, &snapshot.nodes()?, &snapshot.edges()?)
        .context("exporting the whole graph")?;
    let mut tables = Vec::new();

    let mut taken = BTreeMap::new();
    for NodeTable {
        label,
        labels,
        table,
        ..
    } in nodes
    {
        let file = format!("{}.{}", safe_component(&label)?, format.ext());
        claim(&mut taken, &file, &label)?;
        tables.push(NamedTable {
            kind: TableKind::Nodes,
            file: format!("{}/{file}", TableKind::Nodes.dir()),
            mapping: Some(Mapping::Node {
                label: label.clone(),
                labels,
            }),
            name: label,
            table,
        });
    }

    let mut taken = BTreeMap::new();
    let mut edges = edges.into_iter().peekable();
    let mut last: Option<String> = None;
    while let Some(EdgeTable {
        rtype,
        ends,
        disc,
        table,
        ..
    }) = edges.next()
    {
        // A type that connects one pair of labels is a file. One that connects
        // more is a directory, with a file for each pair.
        let next = edges.peek().is_some_and(|t| t.rtype == rtype);
        let again = last.as_ref() == Some(&rtype);
        let name = safe_component(&rtype)?;
        let file = match &ends {
            Some((from, to)) if next || again => {
                if !again {
                    claim(&mut taken, name, &rtype)?;
                }
                let (from, to) = (safe_component(&from.label)?, safe_component(&to.label)?);
                format!("{name}/{from}/{to}.{}", format.ext())
            }
            _ => {
                let file = format!("{name}.{}", format.ext());
                claim(&mut taken, &file, &rtype)?;
                file
            }
        };
        last = Some(rtype.clone());
        tables.push(NamedTable {
            kind: TableKind::Edges,
            file: format!("{}/{file}", TableKind::Edges.dir()),
            mapping: ends.map(|(from, to)| Mapping::Edge {
                rtype: rtype.clone(),
                from: endpoint_spec(from),
                to: endpoint_spec(to),
                disc,
            }),
            name: rtype,
            table,
        });
    }

    let listed = |t: &NamedTable| Some((t.file.clone(), t.mapping.clone()?));
    let manifest = Manifest {
        format: format.name().to_owned(),
        spreadsheet: format == Format::SpreadsheetCsv,
        schema,
        tables: tables.iter().filter_map(listed).collect(),
    }
    .render();
    Ok(WholeGraph { tables, manifest })
}

fn endpoint_spec(end: EndpointColumns) -> EndpointSpec {
    EndpointSpec {
        label: end.label,
        fields: end.columns,
    }
}

/// Take `file` for the table of `name`, or stop the export if another has it.
fn claim(taken: &mut BTreeMap<String, String>, file: &str, name: &str) -> Result<()> {
    match taken.insert(file_identity(file), name.to_owned()) {
        None => Ok(()),
        Some(other) => bail!(
            "cannot export the whole graph: the tables of {other:?} and {name:?} would \
             share a file where file names ignore case or how an accent is encoded; \
             export each on its own with --label/--edge and --out <file>"
        ),
    }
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
///
/// A manifest that was there goes first and the new one comes last, so an
/// export that is killed part way leaves none, and `import` refuses the mixed
/// set.
fn export_all(export: &WholeGraph, format: Format, dir: &Path) -> Result<()> {
    // `dir` and the parents that have to be made for it, innermost first.
    let missing: Vec<&Path> = dir.ancestors().take_while(|d| !d.exists()).collect();
    let written = std::fs::create_dir_all(dir)
        .with_context(|| format!("creating export directory {}", dir.display()))
        .and_then(|()| write_all(export, format, dir));
    if written.is_err() {
        for made in missing {
            // Removes it only if it is empty.
            let _ = std::fs::remove_dir(made);
        }
    }
    written?;
    for table in &export.tables {
        let path = dir.join(&table.file);
        outln!(
            "exported {} {} → {}",
            table.table.rows.len(),
            table.kind.unit(),
            sanitise_identifier(&path.display().to_string())
        );
    }
    outln!(
        "exported the schema and the list of tables → {}",
        sanitise_identifier(&dir.join(manifest::FILE).display().to_string())
    );
    Ok(())
}

/// The work of [`export_all`] once `dir` exists.
fn write_all(export: &WholeGraph, format: Format, dir: &Path) -> Result<()> {
    let tables = &export.tables;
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
    let manifest = dir.join(manifest::FILE);
    let new_manifest = staging.path().join("manifest.new");
    let old_manifest = staging.path().join("manifest.old");
    std::fs::write(&new_manifest, &export.manifest).context("writing the list of tables")?;

    // What to undo, oldest first.
    let mut made_dirs = Vec::new();
    let mut moved: Vec<Move> = Vec::new();
    let mut manifest_move: Option<Move> = None;
    let placed = (|| -> Result<()> {
        let manifest_context = || format!("writing export to {}", manifest.display());
        if manifest.is_dir() {
            bail!("{}: it is a directory", manifest_context());
        }
        let old = if manifest.symlink_metadata().is_ok() {
            std::fs::rename(&manifest, &old_manifest).with_context(manifest_context)?;
            Some(old_manifest.clone())
        } else {
            None
        };
        manifest_move = Some((manifest.clone(), old));
        for table in tables {
            let mut sub = dir.to_owned();
            for name in Path::new(&table.file).parent().into_iter().flatten() {
                sub.push(name);
                if !sub.is_dir() {
                    std::fs::create_dir(&sub)
                        .with_context(|| format!("creating {}", sub.display()))?;
                    made_dirs.push(sub.clone());
                }
            }
        }
        for (i, table) in tables.iter().enumerate() {
            let path = dir.join(&table.file);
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
        // Only a link among the directories can have put a table there.
        if manifest.symlink_metadata().is_ok() {
            bail!("{}: a table is in the same file here", manifest_context());
        }
        std::fs::rename(&new_manifest, &manifest).with_context(manifest_context)
    })();
    placed.map_err(|error| {
        // The manifest is put back last, once the tables it lists are.
        let mut stranded = undo(&moved);
        stranded.extend(undo(manifest_move.as_slice()));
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

/// `name`, a label or relationship type, as one part of a path. Such names are
/// user-controlled, so one with a path separator, `..`, a NUL, or a control
/// character could escape `--out` or corrupt the write; reject it (export that
/// table on its own with an explicit `--out <file>` instead).
fn safe_component(name: &str) -> Result<&str> {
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
    Ok(name)
}

/// Serialise a table to its textual form — the one rendering the CLI
/// writes to files/stdout and the daemon's `export` verb streams as chunk
/// frames (acetone-zavr.4), so the two surfaces cannot drift.
pub(crate) fn render_table(table: &Table, format: Format) -> String {
    match format {
        Format::Csv => to_csv(table, false),
        Format::SpreadsheetCsv => to_csv(table, true),
        Format::Json => json_text(table, false),
        Format::Ndjson => json_text(table, true),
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
                // An empty cell is an absent property, and this is not.
                Some(Value::String(s)) if s.is_empty() => "\"\"".to_owned(),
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
fn json_text(table: &Table, ndjson: bool) -> String {
    let objects: Vec<serde_json::Value> = table
        .rows
        .iter()
        .map(|row| {
            let map: serde_json::Map<String, serde_json::Value> = table
                .columns
                .iter()
                .filter_map(|col| row.get(col).map(|v| (col.clone(), to_json(v))))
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

/// A value as the text of a CSV cell. What has no text of its own is written
/// as its JSON form, which a column of that declared type reads back.
fn csv_cell(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        // With its fraction or exponent, so it never reads as an integer.
        Value::Float(f) => format!("{f:?}"),
        Value::String(s) => s.clone(),
        other => to_json(other).to_string(),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A table of one row, with a column for each value and one with none.
    fn one_row(values: &[(&str, Value)]) -> Table {
        let row = values.iter().map(|(k, v)| ((*k).to_owned(), v.clone()));
        let mut columns: Vec<String> = values.iter().map(|(k, _)| (*k).to_owned()).collect();
        columns.push("os".to_owned());
        Table {
            columns,
            rows: vec![row.collect()],
        }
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
    fn csv_serialises_header_and_quotes_special_fields() {
        let table = one_row(&[
            ("name", Value::String("a,b".into())),
            ("note", Value::String("has \"quote\"".into())),
        ]);
        let csv = to_csv(&table, false);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines[0], "name,note,os");
        assert_eq!(lines[1], "\"a,b\",\"has \"\"quote\"\"\",");
    }

    #[test]
    fn safe_component_rejects_path_traversal_and_absolute_names() {
        assert!(safe_component("Host").is_ok());
        // Absolute path (Path::join would replace the base) and traversal.
        assert!(safe_component("/etc/passwd").is_err());
        assert!(safe_component("../../etc/x").is_err());
        assert!(safe_component("a/b").is_err());
        assert!(safe_component("a\\b").is_err());
        assert!(safe_component("..").is_err());
        assert!(safe_component("").is_err());
        assert!(safe_component("a\nb").is_err());
    }

    #[test]
    fn ndjson_omits_absent_properties_and_preserves_types() {
        let table = one_row(&[
            ("name", Value::String("web1".into())),
            ("cores", Value::Int(8)),
            ("up", Value::Bool(true)),
        ]);
        let nd = json_text(&table, true);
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
