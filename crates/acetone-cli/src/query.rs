//! The `query` command and `shell` REPL (spec §5, §7): parse → bind →
//! execute an openCypher read query against a stored graph version, and
//! render the result.

use std::collections::BTreeMap;
use std::io::{self, IsTerminal};

use acetone_core::cypher::exec::value::{NodeValue, RelValue, Value};
use acetone_core::cypher::exec::{QueryLimits, QueryResult};
use acetone_core::cypher::session::{Outcome as QueryOutcome, Session};
use anyhow::{Context, Result, anyhow};

use unicode_width::UnicodeWidthStr;

use crate::export::{csv_field, spreadsheet_text};
use crate::output::{errln, outln};
use crate::value::{sanitise_identifier, sanitise_line};

/// Row cap applied to `--format table` output **in the interactive shell
/// only** (spec: a large `MATCH (n) RETURN n` should not flood the terminal).
/// The one-shot `acetone query` command is never capped, so a scripted
/// `query --format table` piped to a file gets every row.
const SHELL_ROW_CAP: usize = 1000;

/// Output format for query results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Table,
    Json,
    Csv,
}

impl Format {
    pub fn parse(name: &str) -> Result<Format> {
        match name {
            "table" => Ok(Format::Table),
            "json" => Ok(Format::Json),
            "csv" => Ok(Format::Csv),
            other => Err(anyhow!("unknown format {other:?} (table, json or csv)")),
        }
    }
}

/// The CLI's query limits: the library defaults plus a wall-clock backstop
/// (ADR-0069, acetone-7qw.21). The deterministic caps bound *work*, and on a
/// store-backed graph reaching one can take minutes of real time — the CLI is
/// an interactive product surface, not a deterministic embedding, so it arms
/// a time bound too. `0` disables it.
pub(crate) fn cli_limits(timeout_secs: u64) -> QueryLimits {
    QueryLimits::default()
        .with_wall_clock((timeout_secs > 0).then(|| std::time::Duration::from_secs(timeout_secs)))
}

/// Run one query and print the result. Orchestration (parse → bind → execute →
/// for a write, persist and save) lives in the library [`Session`] (ADR-0039);
/// the CLI keeps only presentation. `param_specs` are the raw `--param
/// KEY=VALUE` flags, parsed here so a bad binding fails before anything runs.
#[allow(clippy::too_many_arguments)] // CLI flags map 1:1 to args; --graph is one more
pub fn run(
    repo_path: &std::path::Path,
    graph: Option<&str>,
    cypher: &str,
    at: Option<&str>,
    format: Format,
    param_specs: &[String],
    timeout_secs: u64,
    autodeclare: bool,
) -> Result<()> {
    let params = parse_params(param_specs)?;
    let limits = cli_limits(timeout_secs);
    let repo = crate::commands::open(repo_path, graph)?;
    let session = Session::new(&repo).autodeclare(autodeclare);
    match at {
        // A read against a past version; a write with `--at` is rejected.
        Some(refspec) => {
            let result = session
                .query_at_with(cypher, refspec, &params, &limits)
                .map_err(|e| at_error(e, cypher, timeout_secs))?;
            // One-shot command: never cap (a scripted `query --format table`
            // piped to a file must get every row).
            render(&result, format, None);
            // Advisories travel with versioned reads too (PR #216 review;
            // previously dropped only on this path).
            for note in &result.advisories {
                errln!("{}", sanitise_line(note));
            }
        }
        None => {
            let outcome = session
                .run_with(cypher, &params, &limits)
                .map_err(|e| anyhow!("{}", render_query_error(&e, cypher, timeout_secs)))?;
            render_outcome(&outcome, format, None);
        }
    }
    Ok(())
}

/// Parse repeated `--param KEY=VALUE` flags into a parameter map. VALUE must
/// be a Cypher **literal** (`parse_literal`): a bare unquoted word is an
/// error, never silently a string — a typo'd `tru` must fail loudly rather
/// than bind the string `"tru"` and quietly match nothing. Binding the same
/// KEY twice is an error for the same reason. KEY may be written with or
/// without the query's `$` sigil (`--param '$name=…'` binds `$name`) —
/// mirroring how the parameter appears in the query is an obvious thing to
/// type, and without the strip it would silently bind the unreachable name
/// `"$name"`.
fn parse_params(specs: &[String]) -> Result<BTreeMap<String, Value>> {
    let mut params = BTreeMap::new();
    for spec in specs {
        let Some((name, text)) = spec.split_once('=') else {
            return Err(anyhow!(
                "--param {}: expected KEY=VALUE (e.g. --param 'name=\"billing\"')",
                sanitise_line(spec)
            ));
        };
        let name = name.trim();
        let name = name.strip_prefix('$').unwrap_or(name);
        if name.is_empty() {
            return Err(anyhow!(
                "--param {}: missing the parameter name before '='",
                sanitise_line(spec)
            ));
        }
        let value = acetone_core::cypher::parse_literal(text)
            .map_err(|e| anyhow!("--param {}: {e}", sanitise_identifier(name)))?;
        if params.insert(name.to_string(), value).is_some() {
            return Err(anyhow!(
                "--param {}: bound twice (each parameter takes one value)",
                sanitise_identifier(name)
            ));
        }
    }
    Ok(params)
}

/// Render a query outcome: the rows, plus a write summary when a write ran.
fn render_outcome(outcome: &QueryOutcome, format: Format, max_rows: Option<usize>) {
    // A write-only statement (no RETURN) has no columns; its table output is
    // the mutation summary alone — a "(no columns)" placeholder above it is
    // noise (acetone-cbl.3). The machine formats stay as they are: their
    // consumers expect a result document even when it is empty.
    let write_only = outcome.is_write() && outcome.result().columns.is_empty();
    if !(write_only && format == Format::Table) {
        render(outcome.result(), format, max_rows);
    }
    if outcome.is_write() {
        // The table is for a person, and says how many rows it has in the
        // same way. JSON and CSV are for a program, which must not meet a
        // line that is not part of the document.
        let to_stdout = format == Format::Table;
        // A coining write may mutate the schema while writing no data
        // (bind-time coinage, e.g. a CREATE whose MATCH found nothing) —
        // "(no changes)" would be false then. The advisory prefix is the
        // session's coinage announcement (kept in step with
        // `Session::run_write`).
        let coined = outcome
            .result()
            .advisories
            .iter()
            .any(|a| a.starts_with("autodeclared relationship type"));
        if outcome.result().stats.is_empty() && coined {
            status_line("(no data changes; schema changed)", to_stdout);
        } else {
            status_line(&write_summary(&outcome.result().stats), to_stdout);
        }
    }
    // Non-error advisories (e.g. a schema-free MATCH on an undeclared label that
    // matched nothing, acetone-7bn.5) go to stderr, so they never pollute the
    // result on stdout or change the exit status. The text is acetone-generated
    // with label names debug-escaped, but route it through sanitise_line too.
    for note in &outcome.result().advisories {
        errln!("{}", sanitise_line(note));
    }
}

/// Map a `--at` query error, giving the flag-specific hint for a write attempt.
fn at_error(
    error: acetone_core::cypher::session::QueryError,
    cypher: &str,
    timeout_secs: u64,
) -> anyhow::Error {
    match error {
        acetone_core::cypher::session::QueryError::WriteAtVersion => {
            anyhow!("cannot write with --at: writes target the workspace, not a past version")
        }
        other => anyhow!("{}", render_query_error(&other, cypher, timeout_secs)),
    }
}

/// Render a session error, appending an actionable hint when what tripped is
/// the CLI's own wall-clock backstop (ADR-0069): unlike the deterministic
/// work caps, the time budget is a CLI default the user can simply change.
fn render_query_error(
    error: &acetone_core::cypher::session::QueryError,
    cypher: &str,
    timeout_secs: u64,
) -> String {
    use acetone_core::cypher::exec::{ExecError, ResourceLimit};
    let rendered = error.render(cypher);
    if matches!(
        error,
        acetone_core::cypher::session::QueryError::Exec(ExecError::ResourceExceeded {
            limit: ResourceLimit::WallClock,
            ..
        })
    ) {
        format!(
            "{rendered}\n(the wall-clock budget is {timeout_secs}s — raise it with \
--timeout <secs>, or disable it with --timeout 0)"
        )
    } else {
        rendered
    }
}

/// A one-line summary of a write's side effects (openCypher counts).
fn write_summary(stats: &acetone_core::cypher::exec::WriteSummary) -> String {
    if stats.is_empty() {
        return "(no changes)".to_owned();
    }
    let mut parts = Vec::new();
    let mut add = |n: u64, singular: &str, plural: &str| {
        if n > 0 {
            parts.push(format!("{n} {}", if n == 1 { singular } else { plural }));
        }
    };
    add(stats.nodes_created, "node created", "nodes created");
    add(
        stats.relationships_created,
        "relationship created",
        "relationships created",
    );
    add(stats.properties_set, "property set", "properties set");
    add(stats.labels_added, "label added", "labels added");
    add(stats.labels_removed, "label removed", "labels removed");
    add(stats.nodes_deleted, "node deleted", "nodes deleted");
    add(
        stats.relationships_deleted,
        "relationship deleted",
        "relationships deleted",
    );
    parts.join(", ")
}

/// Print a line about a result, on stdout only where it cannot be taken for
/// part of one.
fn status_line(line: &str, to_stdout: bool) {
    if to_stdout {
        outln!("{line}");
    } else {
        errln!("{line}");
    }
}

// --- Rendering ---------------------------------------------------------------

/// Render a result. `max_rows` caps how many rows the table renderer prints
/// (with a notice for the remainder); `None` means "all rows". Only the
/// interactive shell passes `Some(_)` — one-shot `acetone query` never caps.
fn render(result: &QueryResult, format: Format, max_rows: Option<usize>) {
    match format {
        Format::Table => render_table(result, max_rows),
        Format::Json => render_json(result),
        Format::Csv => render_csv(result),
    }
}

fn render_table(result: &QueryResult, max_rows: Option<usize>) {
    if result.columns.is_empty() {
        outln!("(no columns)");
        return;
    }
    let cells: Vec<Vec<String>> = result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(column, value)| render_cell(value, result, column))
                .collect()
        })
        .collect();
    // Only the first `shown` rows are printed; the true total drives the
    // `N row(s)` line and the "more rows" notice.
    let total = cells.len();
    let shown = max_rows.map_or(total, |cap| total.min(cap));
    let headers: Vec<String> = result
        .columns
        .iter()
        .map(|name| sanitise_identifier(name))
        .collect();
    // Column width is the maximum *display* width (Unicode TR#11) over the
    // header and the visible cells — char count is wrong for CJK/emoji (2
    // cells) and combining marks (0), which would misalign the borders.
    let widths: Vec<usize> = headers
        .iter()
        .enumerate()
        .map(|(col, name)| {
            let body = cells[..shown]
                .iter()
                .map(|row| UnicodeWidthStr::width(row[col].as_str()))
                .max()
                .unwrap_or(0);
            body.max(UnicodeWidthStr::width(name.as_str()))
        })
        .collect();

    let separator = |left: &str, mid: &str, right: &str| {
        let mut line = String::from(left);
        for (index, width) in widths.iter().enumerate() {
            line.push_str(&"─".repeat(width + 2));
            line.push_str(if index + 1 == widths.len() {
                right
            } else {
                mid
            });
        }
        line
    };

    outln!("{}", separator("┌", "┬", "┐"));
    outln!("{}", format_row(&headers, &widths));
    outln!("{}", separator("├", "┼", "┤"));
    for row in &cells[..shown] {
        outln!("{}", format_row(row, &widths));
    }
    outln!("{}", separator("└", "┴", "┘"));
    if shown < total {
        outln!(
            "… {} more row{} (showing first {}; use --format csv or json for all)",
            total - shown,
            if total - shown == 1 { "" } else { "s" },
            shown
        );
    }
    outln!("{total} row{}", if total == 1 { "" } else { "s" });
}

fn format_row(cells: &[String], widths: &[usize]) -> String {
    let mut line = String::from("│");
    for (cell, width) in cells.iter().zip(widths) {
        // Pad to the *display* width: a cell of display-width `w` in a column
        // of width `W` gets `W - w` trailing spaces (never a char-count diff).
        let cell_width = UnicodeWidthStr::width(cell.as_str());
        line.push(' ');
        line.push_str(cell);
        line.push_str(&" ".repeat(width.saturating_sub(cell_width)));
        line.push_str(" │");
    }
    line
}

/// CSV for reading and for spreadsheets: cells are escaped as the table's
/// are, and text a spreadsheet would run as a formula is marked as text
/// ([`crate::export::spreadsheet_text`]).
fn render_csv(result: &QueryResult) {
    outln!(
        "{}",
        result
            .columns
            .iter()
            .map(|c| csv_field(&spreadsheet_text(sanitise_identifier(c))))
            .collect::<Vec<_>>()
            .join(",")
    );
    for row in &result.rows {
        let line = row
            .iter()
            .enumerate()
            .map(|(column, v)| {
                let cell = render_cell(v, result, column);
                csv_field(&match v {
                    Value::String(_) => spreadsheet_text(cell),
                    _ => cell,
                })
            })
            .collect::<Vec<_>>()
            .join(",");
        outln!("{line}");
    }
}

fn render_json(result: &QueryResult) {
    outln!("[");
    for (index, row) in result.rows.iter().enumerate() {
        let fields: Vec<String> = result
            .columns
            .iter()
            .zip(row)
            .map(|(col, value)| format!("{}: {}", json_string(col), json_value(value)))
            .collect();
        let comma = if index + 1 == result.rows.len() {
            ""
        } else {
            ","
        };
        outln!("  {{{}}}{comma}", fields.join(", "));
    }
    outln!("]");
}

// --- Value rendering ---------------------------------------------------------

/// Maximum nesting the renderers will recurse into (acetone-5xp, defence in
/// depth). Stored values are bounded at 128 by the model's encode/decode caps
/// and re-bounded by acetone-cypher's conversion guard on the read seam, but
/// a runtime-built value (e.g. a reduce that wraps a list each step) can
/// nest arbitrarily deep — deeper content is elided as `…` rather than
/// recursed into, so display can never smash the stack. Display-only: the
/// value itself is untouched.
const MAX_RENDER_DEPTH: usize = 256;

/// The marker rendered in place of content nested past [`MAX_RENDER_DEPTH`].
const DEPTH_ELISION: &str = "\u{2026}";

/// One table/CSV cell: columns the executor flagged as identifier-shaped
/// (`labels(n)`, `keys(n)`, `type(r)`, procedure identifier yields —
/// acetone-0ds) take the stricter identifier escaping; everything else takes
/// the ordinary value rendering. JSON output ignores the flag ([`json_value`]
/// keeps the raw round-trip).
fn render_cell(value: &Value, result: &QueryResult, column: usize) -> String {
    if result
        .identifier_columns
        .get(column)
        .copied()
        .unwrap_or(false)
    {
        render_identifier_value(value)
    } else {
        render_value(value)
    }
}

/// Rendering for an identifier-flagged cell: plain strings — and strings
/// inside lists, e.g. a `labels(n)` cell — are escaped with
/// [`sanitise_identifier`] (zero-width/invisible characters included);
/// every other shape falls back to [`render_value`].
fn render_identifier_value(value: &Value) -> String {
    render_identifier_value_at(value, 0)
}

fn render_identifier_value_at(value: &Value, depth: usize) -> String {
    if depth >= MAX_RENDER_DEPTH {
        return DEPTH_ELISION.to_string();
    }
    match value {
        Value::String(s) => sanitise_identifier(s),
        Value::List(items) => {
            let inner = items
                .iter()
                .map(|item| render_identifier_value_at(item, depth + 1))
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{inner}]")
        }
        other => render_value_at(other, depth),
    }
}

/// Human-readable rendering for table/CSV cells. Every string that
/// originates in the graph (property values, labels, relationship types,
/// property keys) is routed through [`sanitise_line`] — repository data
/// is attacker-writable (a hostile clone), and ANSI/C1 escape sequences
/// must never reach the terminal raw (the bar set by PR #25 for log/fsck
/// output). JSON output escapes separately in `json_string`.
fn render_value(value: &Value) -> String {
    render_value_at(value, 0)
}

fn render_value_at(value: &Value, depth: usize) -> String {
    if depth >= MAX_RENDER_DEPTH {
        return DEPTH_ELISION.to_string();
    }
    match value {
        // A distinct marker so a genuine NULL is not confused with a string
        // whose contents are "null" (which renders as itself). Trade-off: a
        // string literally spelled "NULL" still collides with this marker —
        // acceptable, and only in table/CSV; `--format json` uses unambiguous
        // JSON `null` via `json_value` and is unaffected.
        Value::Null => "NULL".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Int(n) => n.to_string(),
        Value::Float(x) => acetone_core::cypher::exec::functions::format_float(*x),
        Value::String(s) => sanitise_line(s),
        Value::List(items) => {
            let inner = items
                .iter()
                .map(|item| render_value_at(item, depth + 1))
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{inner}]")
        }
        Value::Map(entries) => {
            let inner = entries
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        sanitise_identifier(k),
                        render_value_at(v, depth + 1)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{inner}}}")
        }
        Value::Node(node) => render_node_at(node, depth),
        Value::Relationship(rel) => render_rel(rel),
        Value::Path(path) => format!("<path of {} rels>", path.rels.len()),
        // A read carrier renders exactly as its string form would (ADR-0038):
        // hex for Bytes, a stable debug string for temporals, sanitised.
        Value::Stored(mv) => sanitise_line(&acetone_core::cypher::exec::value::render_stored(mv)),
    }
}

fn render_node_at(node: &NodeValue, depth: usize) -> String {
    // Labels and property keys are identifier-shaped: escaped to the
    // stricter bar (zero-width included), unlike the property values.
    let labels: String = node
        .labels
        .iter()
        .map(|l| format!(":{}", sanitise_identifier(l)))
        .collect();
    if node.properties.is_empty() {
        format!("({labels})")
    } else {
        let props = node
            .properties
            .iter()
            .map(|(k, v)| {
                format!(
                    "{}: {}",
                    sanitise_identifier(k),
                    render_value_at(v, depth + 1)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("({labels} {{{props}}})")
    }
}

fn render_rel(rel: &RelValue) -> String {
    format!("[:{}]", sanitise_identifier(&rel.rel_type))
}

/// JSON rendering (a minimal, dependency-free serialiser). Nesting past
/// [`MAX_RENDER_DEPTH`] is elided as the JSON string `"…"`, like the
/// table/CSV renderer.
pub(crate) fn json_value(value: &Value) -> String {
    json_value_at(value, 0)
}

fn json_value_at(value: &Value, depth: usize) -> String {
    if depth >= MAX_RENDER_DEPTH {
        return json_string(DEPTH_ELISION);
    }
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Int(n) => n.to_string(),
        Value::Float(x) => {
            if x.is_finite() {
                acetone_core::cypher::exec::functions::format_float(*x)
            } else {
                // JSON has no NaN/Infinity; render as strings.
                json_string(&acetone_core::cypher::exec::functions::format_float(*x))
            }
        }
        Value::String(s) => json_string(s),
        Value::List(items) => {
            let inner = items
                .iter()
                .map(|item| json_value_at(item, depth + 1))
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{inner}]")
        }
        Value::Map(entries) => {
            let inner = entries
                .iter()
                .map(|(k, v)| format!("{}: {}", json_string(k), json_value_at(v, depth + 1)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{inner}}}")
        }
        Value::Node(node) => {
            let labels = node
                .labels
                .iter()
                .map(|l| json_string(l))
                .collect::<Vec<_>>()
                .join(", ");
            let props = node
                .properties
                .iter()
                .map(|(k, v)| format!("{}: {}", json_string(k), json_value_at(v, depth + 1)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{\"labels\": [{labels}], \"properties\": {{{props}}}}}")
        }
        Value::Relationship(rel) => format!("{{\"type\": {}}}", json_string(&rel.rel_type)),
        Value::Path(path) => format!("{{\"length\": {}}}", path.rels.len()),
        // Carried as its string rendering, JSON-escaped like any string (ADR-0038).
        Value::Stored(mv) => json_string(&acetone_core::cypher::exec::value::render_stored(mv)),
    }
}

fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            // Escape everything unsafe for the terminal: the C0 (< 0x20),
            // DEL (0x7f) and C1 (0x80..=0x9f) controls, plus the bidirectional
            // formatting overrides — matching `sanitise_line`'s coverage so no
            // format leaks a raw terminal control or a Trojan-source reorder.
            c if crate::value::is_unsafe_for_display(c) => {
                out.push_str(&format!("\\u{:04x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// --- Shell REPL --------------------------------------------------------------

/// Whether processing an input line should end the session.
enum Outcome {
    Quit,
    Continue,
}

/// The interactive Cypher REPL. When stdin is a terminal it uses `rustyline`
/// for line editing, history and arrow-key recall; when stdin is piped (a
/// script, or a test) it falls back to plain line reading so the shell stays
/// scriptable. A query may span lines and is submitted when a line ends in
/// `;` or on a blank line; meta-commands (`:help`, `:declare-*`, `:commit`,
/// …) are handled at the start of a fresh statement, and `:quit`/`:cancel`
/// work mid-statement too.
pub fn shell(repo_path: &std::path::Path, graph: Option<&str>, timeout_secs: u64) -> Result<()> {
    let mut format = Format::Table;
    let mut buffer = String::new();
    // Session parameters (`:param`), passed to every statement as `$name`.
    let mut params: BTreeMap<String, Value> = BTreeMap::new();
    // Relationship-type autodeclare (ADR-0060), toggled by `:autodeclare`.
    let mut autodeclare = false;

    if !io::stdin().is_terminal() {
        // Non-interactive: read lines plainly, no editing/history/prompts.
        let stdin = io::stdin();
        let mut line = String::new();
        loop {
            line.clear();
            if stdin.read_line(&mut line).context("reading input")? == 0 {
                // Run an unterminated final statement.
                flush_pending(
                    repo_path,
                    graph,
                    &mut buffer,
                    &mut format,
                    &mut params,
                    timeout_secs,
                    &mut autodeclare,
                );
                break; // EOF
            }
            if let Outcome::Quit = process_shell_line(
                repo_path,
                graph,
                &mut buffer,
                &mut format,
                &mut params,
                &line,
                timeout_secs,
                &mut autodeclare,
            ) {
                break;
            }
        }
        return Ok(());
    }

    outln!("acetone shell — enter queries, ':quit' to exit, ':help' for commands");
    let config = rustyline::Config::builder()
        .max_history_size(1000)
        .context("configuring the line editor")?
        .build();
    let mut editor: rustyline::Editor<(), rustyline::history::FileHistory> =
        rustyline::Editor::with_config(config)
            .context("initialising the interactive line editor")?;
    let history = shell_history_path();
    if let Some(path) = &history {
        let _ = editor.load_history(path);
    }
    loop {
        let prompt = shell_prompt(repo_path, graph, buffer.is_empty());
        match editor.readline(&prompt) {
            Ok(line) => {
                if !line.trim().is_empty() {
                    let _ = editor.add_history_entry(line.as_str());
                }
                if let Outcome::Quit = process_shell_line(
                    repo_path,
                    graph,
                    &mut buffer,
                    &mut format,
                    &mut params,
                    &line,
                    timeout_secs,
                    &mut autodeclare,
                ) {
                    break;
                }
            }
            // Ctrl-C: abandon the current (partial) statement, stay in the shell.
            Err(rustyline::error::ReadlineError::Interrupted) => {
                buffer.clear();
                outln!("(cancelled — Ctrl-D to exit)");
            }
            // Ctrl-D: run an unterminated final statement, then exit.
            Err(rustyline::error::ReadlineError::Eof) => {
                flush_pending(
                    repo_path,
                    graph,
                    &mut buffer,
                    &mut format,
                    &mut params,
                    timeout_secs,
                    &mut autodeclare,
                );
                break;
            }
            Err(e) => {
                errln!("error: {e}");
                break;
            }
        }
    }
    if let Some(path) = &history {
        let _ = editor.save_history(path);
    }
    Ok(())
}

/// Per-user history file for the interactive shell.
fn shell_history_path() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(|home| std::path::Path::new(&home).join(".acetone_history"))
}

/// The prompt for the next line: branch-aware (with a `*` dirty marker) at the
/// start of a statement, aligned continuation otherwise. Best-effort — falls
/// back to a plain prompt if the repo cannot be read.
fn shell_prompt(repo_path: &std::path::Path, graph: Option<&str>, fresh: bool) -> String {
    if !fresh {
        return "      -> ".to_string();
    }
    match crate::commands::open(repo_path, graph) {
        Ok(repo) => {
            let branch = repo
                .current_branch()
                .ok()
                .flatten()
                .map(|full| {
                    repo.namespace()
                        .branch_name(&full)
                        .unwrap_or(full.as_str())
                        .to_owned()
                })
                .unwrap_or_else(|| "detached".to_string());
            let mark = if repo.is_dirty().unwrap_or(false) {
                "*"
            } else {
                ""
            };
            // Ref-name validation already forbids control bytes, but sanitise
            // the branch defensively — the prompt is repository-controlled,
            // identifier-shaped text (zero-width spoofing included).
            format!("acetone:{}{mark}> ", sanitise_identifier(&branch))
        }
        Err(_) => "acetone> ".to_string(),
    }
}

/// Process one input line against the accumulating statement buffer: dispatch
/// a meta-command, accumulate a partial statement, or run a completed one.
#[allow(clippy::too_many_arguments)] // shell state threaded explicitly; --graph is one more
fn process_shell_line(
    repo_path: &std::path::Path,
    graph: Option<&str>,
    buffer: &mut String,
    format: &mut Format,
    params: &mut BTreeMap<String, Value>,
    raw: &str,
    timeout_secs: u64,
    autodeclare: &mut bool,
) -> Outcome {
    let line = raw.trim_end_matches(['\n', '\r']);
    let trimmed = line.trim();

    // Meta-commands: at the start of a fresh statement, or `:quit`/`:cancel`
    // any time (so you can escape a half-typed statement).
    if let Some(body) = trimmed.strip_prefix(':') {
        let cmd = body.split_whitespace().next().unwrap_or("");
        let escapes = matches!(cmd, "quit" | "q" | "exit" | "cancel");
        if buffer.is_empty() || escapes {
            match handle_meta(
                repo_path,
                graph,
                trimmed,
                format,
                params,
                buffer,
                autodeclare,
            ) {
                Ok(true) => return Outcome::Quit,
                Ok(false) => {}
                // Errors go to stderr so they never interleave with result
                // output on stdout (informational meta output stays on stdout).
                Err(e) => errln!("error: {e:#}"),
            }
            return Outcome::Continue;
        }
    }

    // A whitespace-only line at a fresh prompt: ignore (do not enter a
    // continuation with an empty pending statement).
    if buffer.is_empty() && trimmed.is_empty() {
        return Outcome::Continue;
    }

    buffer.push_str(line);
    buffer.push('\n');
    let complete = trimmed.ends_with(';') || (trimmed.is_empty() && !buffer.trim().is_empty());
    if !complete {
        return Outcome::Continue;
    }

    let query = buffer.trim().trim_end_matches(';').trim().to_string();
    buffer.clear();
    if query.is_empty() {
        return Outcome::Continue;
    }
    if let Err(e) = run_in_shell(
        repo_path,
        graph,
        &query,
        *format,
        params,
        timeout_secs,
        *autodeclare,
    ) {
        // Query errors go to stderr, keeping stdout as the pure result stream.
        errln!("error: {e:#}");
    }
    Outcome::Continue
}

/// Run any unterminated statement still in the buffer — called at EOF so a
/// piped statement with no trailing `;` (e.g. `printf 'RETURN 1' | acetone
/// shell`) still executes rather than being silently dropped.
fn flush_pending(
    repo_path: &std::path::Path,
    graph: Option<&str>,
    buffer: &mut String,
    format: &mut Format,
    params: &mut BTreeMap<String, Value>,
    timeout_secs: u64,
    autodeclare: &mut bool,
) {
    if !buffer.trim().is_empty() {
        // A blank line is already a statement terminator; reuse that path.
        let _ = process_shell_line(
            repo_path,
            graph,
            buffer,
            format,
            params,
            "",
            timeout_secs,
            autodeclare,
        );
    }
}

fn run_in_shell(
    repo_path: &std::path::Path,
    graph: Option<&str>,
    cypher: &str,
    format: Format,
    params: &BTreeMap<String, Value>,
    timeout_secs: u64,
    autodeclare: bool,
) -> Result<()> {
    let repo = crate::commands::open(repo_path, graph)?;
    // The library `Session` dispatches read vs write: a write goes through the
    // transactional path and advances the workspace (so subsequent shell queries
    // see it), exactly as `run` does — the shell never silently executes the read
    // side of a write. The user commits separately with `acetone commit`.
    let outcome = Session::new(&repo)
        .autodeclare(autodeclare)
        .run_with(cypher, params, &cli_limits(timeout_secs))
        .map_err(|e| anyhow!("{}", render_query_error(&e, cypher, timeout_secs)))?;
    render_outcome(&outcome, format, Some(SHELL_ROW_CAP));
    Ok(())
}

/// Split a meta-command's argument string into leading positionals and
/// `--flag value...` groups (a forgiving mini-parser mirroring the CLI verbs;
/// values are whitespace-split, so identifiers only — no quoting).
fn parse_meta_args(rest: &str) -> (Vec<String>, std::collections::BTreeMap<String, Vec<String>>) {
    let mut positional = Vec::new();
    let mut flags: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut current: Option<String> = None;
    for tok in rest.split_whitespace() {
        if let Some(flag) = tok.strip_prefix("--") {
            current = Some(flag.to_string());
            flags.entry(flag.to_string()).or_default();
        } else if let Some(flag) = &current {
            flags.entry(flag.clone()).or_default().push(tok.to_string());
        } else {
            positional.push(tok.to_string());
        }
    }
    (positional, flags)
}

/// Handle a `:meta` command. Returns Ok(true) to quit the shell. Errors are
/// reported to the caller and never end the session. `buffer` is the
/// accumulating statement (cleared by `:cancel`).
fn handle_meta(
    repo_path: &std::path::Path,
    graph: Option<&str>,
    line: &str,
    format: &mut Format,
    params: &mut BTreeMap<String, Value>,
    buffer: &mut String,
    autodeclare: &mut bool,
) -> Result<bool> {
    let body = &line[1..];
    let (command, rest) = match body.find(char::is_whitespace) {
        Some(i) => (&body[..i], body[i..].trim()),
        None => (body, ""),
    };
    match command {
        "quit" | "q" | "exit" => return Ok(true),
        "cancel" => {
            buffer.clear();
            outln!("(cancelled)");
        }
        "help" | "h" => {
            outln!("Meta-commands:");
            outln!("  :help, :h                     show this help");
            outln!("  :quit, :q, :exit              leave the shell (or Ctrl-D)");
            outln!("  :cancel                       discard the half-typed statement (or Ctrl-C)");
            outln!("  :status                       branch, head and workspace state");
            outln!("  :commit <message>             commit the workspace");
            outln!("  :checkout <ref>               switch to a branch or version");
            outln!("  :log                          commit history, newest first");
            outln!("  :schema [--at <ref>]          the declared schema");
            outln!("  :declare-label <L> --key <p>... [--require <p>...] [--unique <p>...]");
            outln!("  :declare-rel-type <TYPE> [--type P:T ...]");
            outln!("  :declare-index <name> --label <L> --property <p>...");
            outln!("  :format, :f <table|json|csv>  result format");
            outln!("  :autodeclare [on|off]         let writes coin relationship types");
            outln!(
                "  :param [<name> <literal>]     bind $name for later statements; bare :param lists"
            );
            outln!("  :param-clear [<name>]         drop one binding, or all of them");
            outln!("End a statement with ';' or a blank line.");
        }
        "param" => {
            if rest.is_empty() {
                if params.is_empty() {
                    outln!("(no parameters)");
                } else {
                    for (name, value) in params.iter() {
                        outln!("${} = {}", sanitise_identifier(name), render_value(value));
                    }
                }
            } else {
                // `:param <name> <literal>` — the literal is the rest of the
                // line, so quoted strings may contain spaces. As with
                // `--param`, the name may carry the query's `$` sigil.
                let (name, text) = match rest.find(char::is_whitespace) {
                    Some(i) => (&rest[..i], rest[i..].trim()),
                    None => (rest, ""),
                };
                let name = name.strip_prefix('$').unwrap_or(name);
                if name.is_empty() || text.is_empty() {
                    anyhow::bail!(
                        "usage: :param <name> <literal> (a number, a quoted string, \
                         true/false, null, or a list/map of literals)"
                    );
                }
                let value = acetone_core::cypher::parse_literal(text)
                    .map_err(|e| anyhow!("parameter {}: {e}", sanitise_identifier(name)))?;
                params.insert(name.to_string(), value);
            }
        }
        "param-clear" => {
            let target = rest.strip_prefix('$').unwrap_or(rest);
            if target.is_empty() {
                params.clear();
                outln!("(parameters cleared)");
            } else if params.remove(target).is_none() {
                anyhow::bail!("no parameter named '{}'", sanitise_identifier(target));
            }
        }
        "format" | "f" => {
            if rest.is_empty() {
                outln!("current format: {format:?}");
            } else {
                *format = Format::parse(rest)?;
            }
        }
        "autodeclare" => match rest {
            "" => outln!("autodeclare is {}", if *autodeclare { "on" } else { "off" }),
            "on" => {
                *autodeclare = true;
                outln!("autodeclare on — writes may coin relationship types (ADR-0060)");
            }
            "off" => {
                *autodeclare = false;
                outln!("autodeclare off");
            }
            _ => anyhow::bail!("usage: :autodeclare [on|off]"),
        },
        "status" => crate::commands::status(repo_path, graph, false)?,
        "commit" => {
            if rest.is_empty() {
                anyhow::bail!("usage: :commit <message>");
            }
            // No `--author` in the shell: the GIT_AUTHOR_* fallback applies,
            // exactly as for a bare `acetone commit`.
            crate::commands::commit(repo_path, graph, rest, &[], false, None)?;
        }
        "schema" => {
            let (_pos, flags) = parse_meta_args(rest);
            let at = flags.get("at").and_then(|v| v.first()).map(String::as_str);
            crate::commands::schema(repo_path, graph, at, false)?;
        }
        "declare-label" => {
            let (pos, flags) = parse_meta_args(rest);
            let label = pos
                .first()
                .context("usage: :declare-label <LABEL> --key <prop>... [--type <prop>:<type>] [--require <prop>] [--unique <prop>]")?;
            let key = flags.get("key").cloned().unwrap_or_default();
            if key.is_empty() {
                anyhow::bail!(
                    "usage: :declare-label <LABEL> --key <prop>... [--type <prop>:<type>] [--require <prop>] [--unique <prop>]"
                );
            }
            let types = flags.get("type").cloned().unwrap_or_default();
            let require = flags.get("require").cloned().unwrap_or_default();
            let unique = flags.get("unique").cloned().unwrap_or_default();
            crate::commands::declare_label(
                repo_path, graph, label, &key, &types, &require, &unique,
            )?;
        }
        "declare-rel-type" => {
            let (pos, flags) = parse_meta_args(rest);
            let rtype = pos.first().ok_or_else(|| {
                anyhow!("usage: :declare-rel-type <TYPE> [--type P:T ...] [--type P:T ...]")
            })?;
            let types = flags.get("type").cloned().unwrap_or_default();
            crate::commands::declare_rel_type(repo_path, graph, rtype, &types)?;
        }
        "declare-index" => {
            let (pos, flags) = parse_meta_args(rest);
            let name = pos
                .first()
                .context("usage: :declare-index <name> --label <L> --property <p>...")?;
            let label = flags
                .get("label")
                .and_then(|v| v.first())
                .context("usage: :declare-index <name> --label <L> --property <p>...")?;
            let props = flags.get("property").cloned().unwrap_or_default();
            if props.is_empty() {
                anyhow::bail!("usage: :declare-index <name> --label <L> --property <p>...");
            }
            crate::commands::declare_index(repo_path, graph, name, label, &props)?;
        }
        "checkout" => {
            let refspec = rest
                .split_whitespace()
                .next()
                .context("usage: :checkout <ref>")?;
            let repo = crate::commands::open(repo_path, graph)?;
            repo.checkout_branch(refspec)?;
            outln!("switched to {refspec}");
        }
        "log" => {
            let repo = crate::commands::open(repo_path, graph)?;
            for entry in repo.log(None)? {
                // Commit subjects are repository-controlled (a hostile
                // clone); sanitise before the terminal, as the top-level
                // `log` command does (PR #25 bar).
                let subject = entry.message.lines().next().unwrap_or("");
                outln!("{} {}", entry.id.to_hex(), sanitise_line(subject));
            }
        }
        other => outln!("unknown command ':{other}' (:help for the list)"),
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::{DEPTH_ELISION, Value, json_string, json_value, render_value};

    #[test]
    fn renderers_bound_recursion_over_deep_nesting() {
        // acetone-5xp: a runtime value can nest arbitrarily deep (a reduce
        // wrapping a list each step) and stored values are only bounded by
        // the model's caps upstream — the renderers must elide past
        // MAX_RENDER_DEPTH rather than recurse without bound.
        let mut value = Value::Int(1);
        for _ in 0..50_000 {
            value = Value::List(vec![value]);
        }
        let text = render_value(&value);
        assert!(text.contains(DEPTH_ELISION));
        let json = json_value(&value);
        assert!(json.contains(DEPTH_ELISION));
        // Tear the fixture down iteratively so its drop glue cannot recurse
        // off the stack either.
        let mut stack = vec![value];
        while let Some(value) = stack.pop() {
            if let Value::List(items) = value {
                stack.extend(items);
            }
        }
    }

    #[test]
    fn shallow_values_render_unchanged() {
        // The guard must not disturb ordinary rendering.
        let value = Value::List(vec![
            Value::Int(1),
            Value::List(vec![Value::String("a".into())]),
        ]);
        assert_eq!(render_value(&value), "[1, [a]]");
        assert_eq!(json_value(&value), "[1, [\"a\"]]");
    }

    #[test]
    fn json_string_escapes_controls_and_bidi() {
        // Quotes/backslash/whitespace controls take their short escapes.
        assert_eq!(json_string("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
        // A right-to-left override (Trojan source) is not is_control(), but
        // must still be escaped to the JSON \uXXXX form, never emitted raw.
        let out = json_string("safe\u{202e}reversed");
        assert!(!out.contains('\u{202e}'));
        assert_eq!(out, "\"safe\\u202ereversed\"");
        // Legitimate non-ASCII, including emoji ZWJ sequences, passes through.
        assert_eq!(json_string("déjà 👩‍👧"), "\"déjà 👩‍👧\"");
    }
}
