//! The `import` subcommand: built-in CSV and JSON/NDJSON extractors, source
//! hashing, and the thin wiring to `acetone_core::graph::import` (spec §7,
//! ADR-0021). The orchestration, transform and provenance live in the graph
//! crate; this module only turns a file plus mapping flags into a
//! [`SourceExtractor`] and reports the outcome.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::Path;

use acetone_core::graph::import::{
    EndpointRef, ImportError, ImportOptions, ImportOutcome, ImportRecord, Provenance,
    SourceExtractor, SourceField,
};
use acetone_core::model::Value;
use acetone_core::model::json::{from_json, members};
use anyhow::{Context, Result, bail};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::manifest::{self, Manifest};
use crate::output::outln;
use acetone_core::graph::Repository;
use acetone_core::model::schema::PropertyType;

/// How source rows map to canonical records.
#[derive(Debug, Clone)]
pub enum Mapping {
    /// Each row is a node of `label`; the `labels` field (if any) lists its
    /// other labels, and every remaining field is a property.
    Node {
        label: String,
        labels: Option<String>,
    },
    /// Each row is an edge of `rtype`; the endpoint fields carry the endpoint
    /// keys, the discriminator field (if any) the discriminator, and every
    /// remaining field is an edge property.
    Edge {
        rtype: String,
        from: EndpointSpec,
        to: EndpointSpec,
        disc: Option<String>,
    },
}

/// An endpoint mapping: a label and the fields carrying its key, in key order.
#[derive(Debug, Clone)]
pub struct EndpointSpec {
    pub label: String,
    pub fields: Vec<String>,
}

impl EndpointSpec {
    /// Parse `LABEL=field[,field...]`.
    pub fn parse(spec: &str) -> Result<Self> {
        let (label, fields) = spec
            .split_once('=')
            .with_context(|| format!("endpoint {spec:?} must be LABEL=field[,field...]"))?;
        if label.is_empty() {
            bail!("endpoint {spec:?} has an empty label");
        }
        let fields: Vec<String> = fields
            .split(',')
            .map(|f| f.trim().to_owned())
            .filter(|f| !f.is_empty())
            .collect();
        if fields.is_empty() {
            bail!("endpoint {spec:?} names no key fields");
        }
        Ok(EndpointSpec {
            label: label.to_owned(),
            fields,
        })
    }
}

/// A parsed source row: field name → value.
type Row = BTreeMap<String, Value>;

/// A built-in file extractor: pull rows from the source incrementally,
/// then apply the mapping (ADR-0062). CSV and NDJSON stream in bounded
/// memory; a JSON array is a single value and parses whole (documented
/// residual — use CSV or NDJSON for sources larger than memory).
struct FileExtractor {
    format: Format,
    mapping: Mapping,
    state: ExtractorState,
    /// Rows pulled so far, so the number of the current one, from 1.
    row_no: u64,
    /// Where the current row starts, where the format has lines.
    start: Option<RowStart>,
}

/// Where a row starts in its file.
enum RowStart {
    Line(u64),
    /// Where the CSV reader began to look for the row, in a handle on the
    /// file. Line ends that it had yet to pass come first.
    Csv(csv::Position, std::rc::Rc<File>),
}

impl RowStart {
    /// The line the row is on, counted from 1.
    fn line(&self) -> Option<u64> {
        match self {
            RowStart::Line(line) => Some(*line),
            RowStart::Csv(position, file) => line_after_breaks(file, position).ok(),
        }
    }
}

/// The line of the first character from `position` on that ends no line.
///
/// The CSV reader takes the `\n` of a `\r\n`, and blank lines, as part of the
/// row that follows, so its own line number can be too small. This reads the
/// file again at that place, for an error message only, and puts it back.
fn line_after_breaks(mut file: &File, position: &csv::Position) -> std::io::Result<u64> {
    let resume = file.stream_position()?;
    file.seek(std::io::SeekFrom::Start(position.byte()))?;
    let mut line = position.line();
    let breaks = BufReader::new(file)
        .bytes()
        .map_while(Result::ok)
        .take_while(|byte| matches!(byte, b'\n' | b'\r'));
    line += breaks.filter(|byte| *byte == b'\n').count() as u64;
    file.seek(std::io::SeekFrom::Start(resume))?;
    Ok(line)
}

/// The per-record/per-line resident-memory bound (acetone-7qw.4): ADR-0062
/// promises bounded memory under `--batch-size`, which a single pathological
/// record — a 10 GB NDJSON line with no newline, one huge quoted CSV field —
/// previously broke. Generous for any real record; a cap breach is a typed
/// refusal naming the bound.
const MAX_RECORD_BYTES: u64 = 64 * 1024 * 1024;

/// The CSV text read since the last row was taken, shared by the reader that
/// passes it on and the loop that takes rows.
#[derive(Default)]
struct RowText {
    bytes: Vec<u8>,
    /// Where `bytes` starts in the file.
    start: u64,
}

impl RowText {
    /// The text up to `end`, a place in the file. The next call starts there.
    fn take(&mut self, end: u64) -> Vec<u8> {
        let len = usize::try_from(end.saturating_sub(self.start))
            .unwrap_or(usize::MAX)
            .min(self.bytes.len());
        self.start += len as u64;
        self.bytes.drain(..len).collect()
    }
}

/// A `Read` wrapper that keeps the text of the row being read, because the
/// csv crate does not say whether an empty cell was quoted ([`cell_texts`]).
///
/// It enforces `MAX_RECORD_BYTES` too — the csv crate has no record-size
/// limit of its own, but a record cannot span more input bytes than were read
/// since the last one was taken.
struct RowTap<R> {
    inner: R,
    text: std::rc::Rc<std::cell::RefCell<RowText>>,
}

impl<R: Read> Read for RowTap<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut text = self.text.borrow_mut();
        if text.bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(std::io::Error::other(format!(
                "a single record exceeds the {} MiB bound — split the record \
                 or re-shape the source; the bound is not configurable",
                MAX_RECORD_BYTES / (1024 * 1024)
            )));
        }
        let n = self.inner.read(buf)?;
        text.bytes.extend_from_slice(&buf[..n]);
        Ok(n)
    }
}

/// The cells of one CSV row as they are written, quotes included. `row` may
/// start with the line ends that the csv crate skips before a row.
///
/// The rules are the csv crate's: a quote opens a quoted part only at the
/// start of a cell, and a doubled one inside it is a quote.
fn cell_texts(row: &[u8]) -> Vec<&[u8]> {
    let line_end = |byte: &u8| matches!(byte, b'\r' | b'\n');
    let begin = row.iter().position(|b| !line_end(b)).unwrap_or(row.len());
    let row = &row[begin..];
    #[derive(Clone, Copy, PartialEq)]
    enum In {
        Start,
        Bare,
        Quotes,
        /// After a quote that ends the quoted part, unless it is doubled.
        Closed,
    }
    let mut state = In::Start;
    let mut cells = Vec::new();
    let mut start = 0;
    for (at, byte) in row.iter().enumerate() {
        state = match (state, byte) {
            (In::Quotes, b'"') => In::Closed,
            (In::Quotes, _) | (In::Start | In::Closed, b'"') => In::Quotes,
            (_, b',') => {
                cells.push(&row[start..at]);
                start = at + 1;
                In::Start
            }
            (_, byte) if line_end(byte) => {
                cells.push(&row[start..at]);
                return cells;
            }
            _ => In::Bare,
        };
    }
    cells.push(&row[start..]);
    cells
}

/// An error about CSV row number `row`. The csv crate's own text can give the
/// wrong line ([`line_after_breaks`]) and counts the header as a row.
fn csv_error(
    error: &csv::Error,
    row: u64,
    headers: &csv::StringRecord,
    file: &File,
) -> ImportError {
    let (at, message) = match error.kind() {
        csv::ErrorKind::UnequalLengths {
            pos,
            expected_len,
            len,
        } => (
            pos,
            format!("the row has {len} column(s) and the header has {expected_len}"),
        ),
        csv::ErrorKind::Utf8 { pos, err } => (
            pos,
            match headers.get(err.field()) {
                Some(column) => format!("column {column:?}: the text is not valid UTF-8"),
                None => "the text is not valid UTF-8".to_owned(),
            },
        ),
        _ => return ImportError::Extract(format!("reading CSV row: {error}")),
    };
    let line = at.as_ref().and_then(|at| line_after_breaks(file, at).ok());
    ImportError::Extract(match line {
        Some(line) => format!("row {row} (line {line}): {message}"),
        None => format!("row {row}: {message}"),
    })
}

/// Read one newline-terminated line, refusing past `MAX_RECORD_BYTES` —
/// `BufReader::lines()` with a bound (acetone-7qw.4). `Ok(None)` is EOF.
fn bounded_line(reader: &mut BufReader<File>) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let n = reader
        .by_ref()
        .take(MAX_RECORD_BYTES + 1)
        .read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    while buf.last() == Some(&b'\n') || buf.last() == Some(&b'\r') {
        buf.pop();
    }
    // Judge the CONTENT length, post-trim — a line of exactly the bound
    // plus its newline is within bounds (PR #253 review minor 1).
    if buf.len() as u64 > MAX_RECORD_BYTES {
        return Err(std::io::Error::other(format!(
            "a single line exceeds the {} MiB bound — split the record or \
             re-shape the source; the bound is not configurable",
            MAX_RECORD_BYTES / (1024 * 1024)
        )));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

enum ExtractorState {
    Csv {
        headers: csv::StringRecord,
        records: csv::StringRecordsIntoIter<BufReader<RowTap<File>>>,
        text: std::rc::Rc<std::cell::RefCell<RowText>>,
        file: std::rc::Rc<File>,
    },
    Ndjson {
        reader: BufReader<File>,
        line_no: u64,
    },
    Json {
        rows: std::vec::IntoIter<Row>,
    },
}

impl FileExtractor {
    /// Build the extractor over an already-open, rewound file handle —
    /// the *same* handle the provenance hash just read, so the hash and
    /// the parse cannot disagree about which file they describe even if
    /// the path is swapped between the two passes (ADR-0062).
    fn from_file(
        format: Format,
        file: File,
        source: &Path,
        mapping: Mapping,
    ) -> Result<FileExtractor> {
        let state = match format {
            Format::Csv => {
                let again = file
                    .try_clone()
                    .with_context(|| format!("opening import source {}", shown(source)))?;
                let text = std::rc::Rc::new(std::cell::RefCell::new(RowText::default()));
                let tap = RowTap {
                    inner: file,
                    text: std::rc::Rc::clone(&text),
                };
                let mut reader = csv::ReaderBuilder::new()
                    .has_headers(true)
                    .from_reader(BufReader::new(tap));
                let headers = reader
                    .headers()
                    .map_err(|e| anyhow::anyhow!("reading CSV header: {e}"))?
                    .clone();
                // Which of two columns a property would come from is a guess.
                let mut names = BTreeSet::new();
                if let Some(twice) = headers.iter().find(|name| !names.insert(*name)) {
                    bail!("the CSV header has the column {twice:?} twice");
                }
                // A row may lack the value, so a name that is wrong would drop
                // the labels in silence.
                if let Mapping::Node {
                    labels: Some(column),
                    ..
                } = &mapping
                    && !names.contains(&column[..])
                {
                    bail!("the CSV header has no column {column:?} for the labels");
                }
                text.borrow_mut().take(reader.position().byte());
                ExtractorState::Csv {
                    headers,
                    records: reader.into_records(),
                    text,
                    file: std::rc::Rc::new(again),
                }
            }
            Format::Ndjson => ExtractorState::Ndjson {
                reader: BufReader::new(file),
                line_no: 0,
            },
            Format::Json => {
                let mut bytes = Vec::new();
                let mut reader = BufReader::new(file);
                reader
                    .read_to_end(&mut bytes)
                    .with_context(|| format!("reading import source {}", shown(source)))?;
                ExtractorState::Json {
                    rows: parse_json(&bytes)
                        .map_err(|e| anyhow::anyhow!("{e}"))?
                        .into_iter(),
                }
            }
        };
        Ok(FileExtractor {
            format,
            mapping,
            state,
            row_no: 0,
            start: None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Csv,
    Json,
    Ndjson,
}

impl Format {
    fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "csv" => Format::Csv,
            "json" => Format::Json,
            "ndjson" => Format::Ndjson,
            other => bail!("unknown import format {other:?}"),
        })
    }
    fn as_str(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Json => "json",
            Format::Ndjson => "ndjson",
        }
    }
}

impl SourceExtractor for FileExtractor {
    fn name(&self) -> &str {
        self.format.as_str()
    }

    fn next_record(&mut self) -> Result<Option<ImportRecord>, ImportError> {
        let row = match &mut self.state {
            ExtractorState::Csv {
                headers,
                records,
                text,
                file,
            } => match records.next() {
                None => return Ok(None),
                Some(record) => {
                    let record =
                        record.map_err(|e| csv_error(&e, self.row_no + 1, headers, file))?;
                    let text = text.borrow_mut().take(records.reader().position().byte());
                    let cells = cell_texts(&text);
                    self.start = record
                        .position()
                        .map(|at| RowStart::Csv(at.clone(), std::rc::Rc::clone(file)));
                    let mut row = Row::new();
                    for (i, (name, value)) in headers.iter().zip(record.iter()).enumerate() {
                        // Nothing between two commas is no value; `""` is the
                        // empty string.
                        if value.is_empty() && cells.get(i).is_none_or(|cell| cell.is_empty()) {
                            continue;
                        }
                        row.insert(name.to_owned(), Value::String(value.to_owned()));
                    }
                    row
                }
            },
            ExtractorState::Ndjson { reader, line_no } => loop {
                *line_no += 1;
                let line = bounded_line(reader).map_err(|e| {
                    ImportError::Extract(format!("reading NDJSON line {line_no}: {e}"))
                })?;
                let Some(line) = line else {
                    return Ok(None);
                };
                if line.trim().is_empty() {
                    continue;
                }
                self.start = Some(RowStart::Line(*line_no));
                break json_row(&line).map_err(|e| {
                    let row = self.row_no + 1;
                    ImportError::Extract(format!("row {row} (line {line_no}): {e}"))
                })?;
            },
            ExtractorState::Json { rows } => match rows.next() {
                None => return Ok(None),
                Some(row) => row,
            },
        };
        self.row_no += 1;
        map_row(row, &self.mapping).map(Some).map_err(|e| match e {
            ImportError::Mapping(message) => ImportError::Mapping(match self.position() {
                Some(position) => format!("{position}: {message}"),
                None => message,
            }),
            other => other,
        })
    }

    fn position(&self) -> Option<String> {
        Some(match self.start.as_ref().and_then(RowStart::line) {
            Some(line) => format!("row {} (line {line})", self.row_no),
            None => format!("row {}", self.row_no),
        })
    }

    fn column(&self, field: SourceField<'_>) -> Option<String> {
        match (&self.mapping, field) {
            (_, SourceField::Property(name)) => Some(name.to_owned()),
            (Mapping::Edge { from, .. }, SourceField::SourceKey(i)) => from.fields.get(i).cloned(),
            (Mapping::Edge { to, .. }, SourceField::TargetKey(i)) => to.fields.get(i).cloned(),
            (Mapping::Edge { disc, .. }, SourceField::Discriminator) => disc.clone(),
            _ => None,
        }
    }
}

/// Parse a JSON array of objects.
///
/// Values are kept as text until [`from_json`] reads them, because a parsed
/// `serde_json` number no longer says whether it was written as an integer.
fn parse_json(bytes: &[u8]) -> Result<Vec<Row>, ImportError> {
    let rows: Vec<&RawValue> = serde_json::from_slice(bytes)
        .map_err(|e| ImportError::Extract(format!("parsing JSON (an array of objects): {e}")))?;
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            json_row(row.get()).map_err(|e| ImportError::Extract(format!("row {}: {e}", i + 1)))
        })
        .collect()
}

/// One JSON object as a row. The error is a message without its place.
fn json_row(text: &str) -> Result<Row, String> {
    let fields = members(text).map_err(|e| format!("expected a JSON object: {e}"))?;
    let mut row = Row::new();
    for (name, value) in fields {
        let value = from_json(value.get()).map_err(|e| format!("column {name:?}: {e}"))?;
        if row.contains_key(&name) {
            return Err(format!("the object has the key {name:?} twice"));
        }
        row.insert(name, value);
    }
    Ok(row)
}

/// Apply the mapping to one row.
fn map_row(row: Row, mapping: &Mapping) -> Result<ImportRecord, ImportError> {
    match mapping {
        Mapping::Node { label, labels } => {
            let mut row = row;
            let labels = match labels.as_ref().and_then(|c| Some((c, row.remove(c)?))) {
                Some((column, value)) => secondary_labels(column, value)?,
                None => Vec::new(),
            };
            Ok(ImportRecord::Node {
                label: label.clone(),
                labels,
                properties: row,
            })
        }
        Mapping::Edge {
            rtype,
            from,
            to,
            disc,
        } => {
            let mut row = row;
            // One column may serve more than one part, so read them all before
            // taking them out: what is left is the edge's properties.
            let src = endpoint(&row, from)?;
            let dst = endpoint(&row, to)?;
            let discriminator = disc.as_ref().and_then(|field| row.get(field).cloned());
            let used = from.fields.iter().chain(&to.fields).chain(disc);
            used.for_each(|field| drop(row.remove(field)));
            Ok(ImportRecord::Edge {
                rtype: rtype.clone(),
                src,
                dst,
                discriminator: discriminator.unwrap_or(Value::Null),
                properties: row,
            })
        }
    }
}

/// A list of label names, from the field `column`. In a CSV it is the text of a
/// JSON list.
fn secondary_labels(column: &str, value: Value) -> Result<Vec<String>, ImportError> {
    let refuse = |why: String| ImportError::Mapping(format!("column {column:?}: {why}"));
    let items = match value {
        Value::Null => return Ok(Vec::new()),
        value => match PropertyType::List.coerce(value) {
            Ok(Value::List(items)) => items,
            Ok(_) => return Err(refuse("not a list of labels".to_owned())),
            Err(e) => return Err(refuse(e.to_string())),
        },
    };
    let name = |item| match item {
        Value::String(name) => Ok(name),
        _ => Err(refuse("a label must be text".to_owned())),
    };
    items.into_iter().map(name).collect()
}

/// An endpoint's key values, from the columns that `spec` names.
fn endpoint(row: &Row, spec: &EndpointSpec) -> Result<EndpointRef, ImportError> {
    let mut key = Vec::with_capacity(spec.fields.len());
    for field in &spec.fields {
        let value = row.get(field).cloned().ok_or_else(|| {
            ImportError::Mapping(format!(
                "edge row is missing endpoint key field {field:?} for label {:?}",
                spec.label
            ))
        })?;
        key.push(value);
    }
    Ok(EndpointRef {
        label: spec.label.clone(),
        key,
    })
}

/// `source` as a message may show it: the last part of a table's path comes
/// from an export's manifest, which can come from anyone.
fn shown(source: &Path) -> String {
    crate::value::sanitise_identifier(&source.display().to_string())
}

fn open_source(source: &Path) -> Result<File> {
    File::open(source).with_context(|| format!("opening import source {}", shown(source)))
}

/// SHA-256 of the raw source bytes, lower-case hex — a git-object-format
/// independent provenance hash (ADR-0021). Streamed in 64 KiB chunks so
/// hashing a source larger than memory stays O(1) resident (ADR-0062);
/// the source is read twice — once to hash, once to parse — which keeps
/// the provenance trailers validated before anything stages.
fn source_hash(file: &mut File, source: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = file
            .read(&mut buffer)
            .with_context(|| format!("reading import source {}", shown(source)))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    file.seek(std::io::SeekFrom::Start(0))
        .with_context(|| format!("rewinding import source {}", shown(source)))?;
    Ok(hex(&hasher.finalize()))
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Run the `import` subcommand.
#[allow(clippy::too_many_arguments)]
pub fn run(
    repo_path: &Path,
    graph: Option<&str>,
    format: Option<&str>,
    source: &Path,
    label: Option<&str>,
    edge: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
    disc: Option<&str>,
    labels: Option<&str>,
    branch: Option<&str>,
    message: Option<&str>,
    author: Option<&str>,
    batch_size: Option<usize>,
    autodeclare: bool,
) -> Result<()> {
    // The CLI's authorship rule: --author, else GIT_AUTHOR_*, else neutral.
    let author = crate::author::resolve(author)?;
    let repo = crate::commands::open(repo_path, graph)?;
    let outcome = if source.is_dir() {
        if format.is_some() || label.is_some() || edge.is_some() {
            bail!(
                "{} is a directory, so it is read as a whole-graph export, which says itself \
                 what its tables are: leave out --format, --label and --edge",
                source.display()
            );
        }
        import_export(
            &repo,
            source,
            branch,
            message,
            author,
            batch_size,
            autodeclare,
        )?
    } else {
        import_core(
            &repo,
            format.context("a source file needs --format csv, json or ndjson")?,
            source,
            &source.display().to_string(),
            label,
            edge,
            from,
            to,
            disc,
            labels,
            branch,
            message,
            author,
            batch_size,
            autodeclare,
        )?
    };

    let target = branch.unwrap_or("the current branch");
    let repeats = match outcome {
        ImportOutcome::NoChange { repeated } => {
            // The no-op check is graph-level (workspace dirtiness after
            // applying the source), not source-level: the source may never
            // have been imported before and still change nothing, e.g. when
            // it repeats rows the graph already holds (acetone-cbl.3).
            outln!("import produced no graph changes; nothing to commit");
            repeated
        }
        ImportOutcome::Committed {
            commit,
            nodes,
            edges,
            repeated,
            minted,
            autodeclared,
        } => {
            outln!(
                "imported {nodes} node(s) and {edges} edge(s) onto {target}; commit {}",
                commit.to_hex()
            );
            for rtype in &autodeclared {
                outln!(
                    "autodeclared relationship type {}",
                    crate::value::format_label(rtype)
                );
            }
            if minted > 0 {
                outln!(
                    "{minted} row(s) had no _id, so each made a new node; importing them \
                     again makes new nodes again"
                );
            }
            repeated
        }
    };
    if repeats > 0 {
        outln!(
            "{repeats} row(s) repeated the key of an earlier row; the last row \
             for each key was used"
        );
    }
    Ok(())
}

/// Import from a source file into `repo`, returning the outcome rather than
/// printing it — the shared core for the CLI `run` (prints) and the daemon's
/// streamed `import` verb (frames the outcome). `source` is the file to read
/// (the CLI's source, or the daemon's private temp file); `provenance_source`
/// is what the commit's provenance records as the origin (the CLI's path, or
/// a "streamed" label for the daemon — the peer never names a path, ADR-0074
/// §4). `repo` is already opened and graph-selected. (acetone-pz0k.4)
#[allow(clippy::too_many_arguments)] // import's CLI flags map 1:1 to args
pub fn import_core(
    repo: &Repository,
    format: &str,
    source: &Path,
    provenance_source: &str,
    label: Option<&str>,
    edge: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
    disc: Option<&str>,
    labels: Option<&str>,
    branch: Option<&str>,
    message: Option<&str>,
    author: Option<acetone_core::store::Signature>,
    batch_size: Option<usize>,
    autodeclare: bool,
) -> Result<ImportOutcome> {
    let format = Format::parse(format)?;
    let mapping = build_mapping(label, edge, from, to, disc, labels)?;

    let mut file = open_source(source)?;
    let hash = source_hash(&mut file, source)?;
    let mut extractor = FileExtractor::from_file(format, file, source, mapping)?;

    let opts = ImportOptions {
        branch: branch.map(str::to_owned),
        message: message.map(str::to_owned),
        provenance: Provenance {
            source: provenance_source.to_owned(),
            extractor: format.as_str().to_owned(),
            source_hash: hash,
        },
        author,
        batch_size,
        schema: Vec::new(),
        autodeclare,
    };
    acetone_core::graph::import(repo, &mut extractor, opts).context("importing")
}

/// Import the whole-graph export in `dir` (ADR-0111): its schema and every
/// table its manifest lists, in one commit.
fn import_export(
    repo: &Repository,
    dir: &Path,
    branch: Option<&str>,
    message: Option<&str>,
    author: Option<acetone_core::store::Signature>,
    batch_size: Option<usize>,
    autodeclare: bool,
) -> Result<ImportOutcome> {
    let (
        Manifest {
            format,
            spreadsheet,
            schema,
            tables,
        },
        text,
    ) = Manifest::read(dir)?;
    if spreadsheet {
        bail!(
            "this export was made with --spreadsheet, which changes text, so it does not \
             read back as it was; export again without it"
        );
    }
    let mut extractor = ExportExtractor::new(dir, Format::parse(&format)?, tables)?;
    let opts = ImportOptions {
        branch: branch.map(str::to_owned),
        message: message.map(str::to_owned),
        provenance: Provenance {
            source: dir.display().to_string(),
            extractor: extractor.name().to_owned(),
            source_hash: extractor.hash(&text),
        },
        author,
        batch_size,
        schema,
        autodeclare,
    };
    acetone_core::graph::import(repo, &mut extractor, opts).context("importing")
}

/// Reads the tables of a whole-graph export, one after another.
struct ExportExtractor {
    format: Format,
    tables: std::vec::IntoIter<ListedTable>,
    /// The table being read, and its name as it may be shown: the manifest can
    /// come from anyone.
    current: Option<(String, FileExtractor)>,
}

struct ListedTable {
    name: String,
    path: std::path::PathBuf,
    mapping: Mapping,
    /// Of its bytes, before anything was imported.
    hash: String,
}

impl ExportExtractor {
    /// Find and hash every table, so that one which is not there stops the
    /// import before it starts.
    fn new(dir: &Path, format: Format, tables: Vec<(String, Mapping)>) -> Result<Self> {
        let table = |(name, mapping): (String, Mapping)| {
            let path = manifest::table_path(dir, &name)?;
            let mut file = open_source(&path)?;
            let hash = source_hash(&mut file, &path)?;
            Ok(ListedTable {
                name,
                path,
                mapping,
                hash,
            })
        };
        let tables: Vec<_> = tables.into_iter().map(table).collect::<Result<_>>()?;
        Ok(ExportExtractor {
            format,
            tables: tables.into_iter(),
            current: None,
        })
    }

    /// The hash of the whole source: of the manifest's hash and then each
    /// table's, in hex, one a line.
    fn hash(&self, manifest: &str) -> String {
        let mut hashes = hex(&Sha256::digest(manifest)) + "\n";
        for table in self.tables.as_slice() {
            hashes += &table.hash;
            hashes.push('\n');
        }
        hex(&Sha256::digest(hashes))
    }

    fn open(&self, table: ListedTable) -> Result<FileExtractor> {
        let ListedTable {
            path,
            mapping,
            hash,
            ..
        } = table;
        let mut file = open_source(&path)?;
        // The commit records the hash, so it must be of what is read here.
        if source_hash(&mut file, &path)? != hash {
            bail!("the file changed during the import");
        }
        FileExtractor::from_file(self.format, file, &path, mapping)
    }
}

impl SourceExtractor for ExportExtractor {
    fn name(&self) -> &str {
        "acetone-export"
    }

    fn next_record(&mut self) -> Result<Option<ImportRecord>, ImportError> {
        loop {
            if let Some((name, table)) = &mut self.current {
                let record = table.next_record().map_err(|e| match e {
                    ImportError::Extract(why) => ImportError::Extract(format!("{name}: {why}")),
                    ImportError::Mapping(why) => ImportError::Mapping(format!("{name}: {why}")),
                    other => other,
                })?;
                if record.is_some() {
                    return Ok(record);
                }
            }
            let Some(table) = self.tables.next() else {
                return Ok(None);
            };
            let name = crate::value::sanitise_identifier(&table.name);
            let opened = self
                .open(table)
                .map_err(|e| ImportError::Extract(format!("{name}: {e:#}")))?;
            self.current = Some((name, opened));
        }
    }

    fn position(&self) -> Option<String> {
        let (name, table) = self.current.as_ref()?;
        Some(match table.position() {
            Some(position) => format!("{name}: {position}"),
            None => name.clone(),
        })
    }

    fn column(&self, field: SourceField<'_>) -> Option<String> {
        self.current.as_ref()?.1.column(field)
    }
}

/// Turn the mutually-exclusive node/edge flags into a [`Mapping`].
fn build_mapping(
    label: Option<&str>,
    edge: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
    disc: Option<&str>,
    labels: Option<&str>,
) -> Result<Mapping> {
    if labels.is_some() && label.is_none() {
        bail!("--labels applies to --label (nodes) only");
    }
    match (label, edge) {
        (Some(label), None) => Ok(Mapping::Node {
            label: label.to_owned(),
            labels: labels.map(str::to_owned),
        }),
        (None, Some(rtype)) => {
            let from = from.context("--edge requires --from LABEL=field[,field...]")?;
            let to = to.context("--edge requires --to LABEL=field[,field...]")?;
            Ok(Mapping::Edge {
                rtype: rtype.to_owned(),
                from: EndpointSpec::parse(from)?,
                to: EndpointSpec::parse(to)?,
                disc: disc.map(str::to_owned),
            })
        }
        (Some(_), Some(_)) => bail!("--label and --edge are mutually exclusive"),
        (None, None) => bail!("import needs either --label (nodes) or --edge (relationships)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_source(contents: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("source");
        std::fs::write(&path, contents).expect("write");
        (dir, path)
    }

    /// Pull every row through the streaming extractor under a node mapping.
    fn rows_via(format: Format, contents: &[u8]) -> Vec<Row> {
        let (_dir, path) = temp_source(contents);
        let mapping = Mapping::Node {
            label: "N".into(),
            labels: None,
        };
        let file = File::open(&path).expect("open");
        let mut extractor = FileExtractor::from_file(format, file, &path, mapping).expect("open");
        let mut rows = Vec::new();
        while let Some(record) = extractor.next_record().expect("record") {
            match record {
                ImportRecord::Node { properties, .. } => rows.push(properties),
                other => panic!("expected node, got {other:?}"),
            }
        }
        rows
    }

    #[test]
    fn a_table_that_changes_during_the_import_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.json");
        std::fs::write(&path, "[]").expect("write");
        let mapping = Mapping::Node {
            label: "N".into(),
            labels: None,
        };
        let tables = vec![("t.json".to_owned(), mapping)];
        let new = || ExportExtractor::new(dir.path(), Format::Json, tables.clone());
        let mut same = new().expect("found");
        assert_eq!(same.next_record().expect("read"), None);
        let mut changed = new().expect("found");
        std::fs::write(&path, r#"[{"id": 1}]"#).expect("write");
        let error = changed.next_record().expect_err("refused").to_string();
        assert!(
            error.contains("t.json: the file changed during the import"),
            "{error}"
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_is_named_without_its_control_characters() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("\u{1b}[31mX.json");
        let escaped = |error: anyhow::Error| {
            let error = format!("{error:#}");
            assert!(!error.contains('\u{1b}'), "{error:?}");
            assert!(error.contains("\\u{1b}[31mX.json"), "{error}");
        };
        escaped(open_source(&path).expect_err("not there"));
        // A directory opens and then cannot be read.
        std::fs::create_dir(&path).expect("directory");
        let mut file = File::open(&path).expect("opens");
        escaped(source_hash(&mut file, &path).expect_err("not a file"));
        let mapping = Mapping::Node {
            label: "N".into(),
            labels: None,
        };
        let read = FileExtractor::from_file(Format::Json, file, &path, mapping);
        escaped(read.err().expect("not a file"));
    }

    #[test]
    fn source_hash_is_stable_and_sensitive() {
        let (_d1, p1) = temp_source(b"name,cores\nweb1,8\n");
        let (_d2, p2) = temp_source(b"name,cores\nweb1,8\n");
        let (_d3, p3) = temp_source(b"name,cores\nweb1,9\n");
        let hash_of = |path: &std::path::Path| {
            let mut file = File::open(path).expect("open");
            let hash = source_hash(&mut file, path).expect("hash");
            // The pass leaves the handle rewound for the parse pass.
            assert_eq!(file.stream_position().expect("pos"), 0);
            hash
        };
        let a = hash_of(&p1);
        let b = hash_of(&p2);
        let c = hash_of(&p3);
        assert_eq!(a, b);
        assert_ne!(a, c);
        // SHA-256 hex is 64 characters.
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn csv_streams_header_and_rows_as_strings() {
        let rows = rows_via(Format::Csv, b"name,cores\nweb1,8\ndb1,16\n");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get("name"), Some(&Value::String("web1".into())));
        assert_eq!(rows[0].get("cores"), Some(&Value::String("8".into())));
        // Quoted fields may contain newlines; the streaming reader must
        // carry them across rows.
        let rows = rows_via(
            Format::Csv,
            b"name,note\nweb1,\"line one\nline two\"\ndb1,plain\n",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].get("note"),
            Some(&Value::String("line one\nline two".into()))
        );
    }

    #[test]
    fn json_array_and_ndjson_parse_to_typed_values() {
        let json = rows_via(Format::Json, br#"[{"name":"web1","cores":8,"up":true}]"#);
        assert_eq!(json[0].get("cores"), Some(&Value::Int(8)));
        assert_eq!(json[0].get("up"), Some(&Value::Bool(true)));

        let nd = rows_via(
            Format::Ndjson,
            b"{\"name\":\"web1\"}\n\n{\"name\":\"db1\"}\n",
        );
        assert_eq!(nd.len(), 2);
        assert_eq!(nd[1].get("name"), Some(&Value::String("db1".into())));
    }

    #[test]
    fn a_float_written_as_json_reads_back_as_the_same_float() {
        let mut bits = 0x3ff0_0000_0000_0001u64;
        for _ in 0..50_000 {
            // A step that visits exponents and mantissas alike.
            bits = bits.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let float = f64::from_bits(bits);
            if float.is_finite() {
                let text = serde_json::to_string(&float).expect("json");
                assert_eq!(from_json(&text), Ok(Value::Float(float)), "{text}");
            }
        }
    }

    /// The rows as the csv crate reads them, each with the text of its cells.
    fn rows_and_texts(text: &str) -> Vec<(Vec<String>, Vec<String>)> {
        let shared = std::rc::Rc::new(std::cell::RefCell::new(RowText::default()));
        let tap = RowTap {
            inner: text.as_bytes(),
            text: std::rc::Rc::clone(&shared),
        };
        let mut records = csv::ReaderBuilder::new()
            .has_headers(false)
            .flexible(true)
            // So small that a row is read in many parts.
            .buffer_capacity(3)
            .from_reader(tap)
            .into_records();
        let mut rows = Vec::new();
        while let Some(record) = records.next() {
            let record = record.expect("a row");
            let end = records.reader().position().byte();
            let text = shared.borrow_mut().take(end);
            let texts = cell_texts(&text)
                .into_iter()
                .map(|cell| String::from_utf8(cell.to_vec()).expect("utf-8"))
                .collect();
            rows.push((record.iter().map(str::to_owned).collect(), texts));
        }
        rows
    }

    #[test]
    fn a_cell_is_split_from_its_row_with_its_quotes() {
        let texts = |text| rows_and_texts(text).into_iter().map(|(_, texts)| texts);
        assert_eq!(
            texts("a,,\"\"\r\n\r\n\n\"x,\n\"\"y\",\n,\"\"").collect::<Vec<_>>(),
            [
                vec!["a", "", "\"\""],
                vec!["\"x,\n\"\"y\"", ""],
                vec!["", "\"\""],
            ]
        );
    }

    proptest::proptest! {
        /// Read alone, the text of a cell is the cell, whatever the row.
        #[test]
        fn the_text_of_a_cell_reads_as_the_cell(text in "[a, \"\r\n]{0,24}") {
            for (cells, texts) in rows_and_texts(&text) {
                proptest::prop_assert_eq!(cells.len(), texts.len(), "{:?}", text);
                for (cell, own) in cells.iter().zip(&texts) {
                    // A second cell, so that an empty first one is not a
                    // blank line.
                    let alone = &rows_and_texts(&format!("{own},b"))[0].0;
                    if own.matches('"').count() % 2 == 0 || !own.starts_with('"') {
                        proptest::prop_assert_eq!(&alone[0], cell, "{:?}", text);
                    }
                    if cell.is_empty() {
                        proptest::prop_assert!(own.is_empty() || own.starts_with('"'));
                    }
                }
            }
        }
    }

    #[test]
    fn nested_json_objects_are_rejected() {
        let err = parse_json(br#"[{"meta":{"nested":1}}]"#).unwrap_err();
        assert!(matches!(err, ImportError::Extract(_)));
    }

    #[test]
    fn edge_mapping_consumes_endpoint_fields() {
        let mapping = Mapping::Edge {
            rtype: "PEERS_WITH".into(),
            from: EndpointSpec::parse("Host=src").unwrap(),
            to: EndpointSpec::parse("Host=dst").unwrap(),
            disc: None,
        };
        let mut row = Row::new();
        row.insert("src".into(), Value::String("web1".into()));
        row.insert("dst".into(), Value::String("db1".into()));
        row.insert("weight".into(), Value::String("5".into()));
        let record = map_row(row, &mapping).expect("edge");
        match record {
            ImportRecord::Edge {
                src,
                dst,
                properties,
                ..
            } => {
                assert_eq!(src.key, vec![Value::String("web1".into())]);
                assert_eq!(dst.key, vec![Value::String("db1".into())]);
                // Endpoint fields are consumed; only `weight` remains.
                assert_eq!(properties.len(), 1);
                assert!(properties.contains_key("weight"));
            }
            other => panic!("expected edge, got {other:?}"),
        }
    }

    #[test]
    fn endpoint_spec_parse_validates() {
        assert!(EndpointSpec::parse("Host=name").is_ok());
        assert!(EndpointSpec::parse("Host=a,b").is_ok());
        for (spec, why) in [
            ("noequals", "must be LABEL=field"),
            ("=name", "has an empty label"),
            ("Host=", "names no key fields"),
        ] {
            let error = EndpointSpec::parse(spec).expect_err("refused");
            assert!(error.to_string().contains(why), "{error}");
        }
    }
}
