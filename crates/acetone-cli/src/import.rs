//! The `import` subcommand: built-in CSV and JSON/NDJSON extractors, source
//! hashing, and the thin wiring to `acetone_core::graph::import` (spec §7,
//! ADR-0021). The orchestration, transform and provenance live in the graph
//! crate; this module only turns a file plus mapping flags into a
//! [`SourceExtractor`] and reports the outcome.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::Path;

use acetone_core::graph::import::{
    EndpointRef, ImportError, ImportOptions, ImportOutcome, ImportRecord, Provenance,
    SourceExtractor, SourceField,
};
use acetone_core::model::Value;
use acetone_core::model::coerce::parse_integer;
use acetone_core::model::schema::PropertyType;
use anyhow::{Context, Result, bail};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::output::outln;
use acetone_core::graph::Repository;

/// How source rows map to canonical records.
#[derive(Debug, Clone)]
pub enum Mapping {
    /// Each row is a node of `label`; every field is a property.
    Node { label: String },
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

/// A `Read` wrapper enforcing `MAX_RECORD_BYTES` between checkpoints — the
/// csv crate has no record-size limit of its own, but a record cannot span
/// more input bytes than were read since the last yielded record, so the
/// record loop checkpoints after each yield and this wrapper errors when a
/// single record's span exceeds the cap. Bounds allocation without touching
/// the csv crate's quoting logic.
struct CappedRead<R> {
    inner: R,
    since_checkpoint: std::rc::Rc<std::cell::Cell<u64>>,
}

impl<R: Read> Read for CappedRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.since_checkpoint.get() > MAX_RECORD_BYTES {
            return Err(std::io::Error::other(format!(
                "a single record exceeds the {} MiB bound — split the record \
                 or re-shape the source; the bound is not configurable",
                MAX_RECORD_BYTES / (1024 * 1024)
            )));
        }
        let n = self.inner.read(buf)?;
        self.since_checkpoint
            .set(self.since_checkpoint.get() + n as u64);
        Ok(n)
    }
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
        records: csv::StringRecordsIntoIter<BufReader<CappedRead<File>>>,
        record_span: std::rc::Rc<std::cell::Cell<u64>>,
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
                    .with_context(|| format!("opening import source {}", source.display()))?;
                let record_span = std::rc::Rc::new(std::cell::Cell::new(0u64));
                let capped = CappedRead {
                    inner: file,
                    since_checkpoint: std::rc::Rc::clone(&record_span),
                };
                let mut reader = csv::ReaderBuilder::new()
                    .has_headers(true)
                    .from_reader(BufReader::new(capped));
                let headers = reader
                    .headers()
                    .map_err(|e| anyhow::anyhow!("reading CSV header: {e}"))?
                    .clone();
                record_span.set(0);
                ExtractorState::Csv {
                    headers,
                    records: reader.into_records(),
                    record_span,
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
                    .with_context(|| format!("reading import source {}", source.display()))?;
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
                record_span,
                file,
            } => match records.next() {
                None => return Ok(None),
                Some(record) => {
                    // Checkpoint the byte-span guard: one record consumed.
                    let record = record
                        .map_err(|e| ImportError::Extract(format!("reading CSV row: {e}")))?;
                    record_span.set(0);
                    self.start = record
                        .position()
                        .map(|at| RowStart::Csv(at.clone(), std::rc::Rc::clone(file)));
                    let mut row = Row::new();
                    for (name, value) in headers.iter().zip(record.iter()) {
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
/// Values are kept as text until [`json_value`] reads them, because a parsed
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
    let fields: BTreeMap<String, &RawValue> = serde_json::from_str(text)
        .map_err(|e| format!("expected a JSON object of plain values: {e}"))?;
    fields
        .into_iter()
        .map(|(name, value)| match json_value(value.get()) {
            Ok(value) => Ok((name, value)),
            Err(e) => Err(format!("column {name:?}: {e}")),
        })
        .collect()
}

/// A JSON scalar, or a list of scalars, as an acetone [`Value`]. Nested
/// objects are excluded from the v0.1 data model (spec §2). `text` is one
/// whole JSON value.
///
/// A number written as an integer is an integer or an error; one written
/// with a fraction or an exponent is a float (ADR-0101).
fn json_value(text: &str) -> Result<Value, String> {
    if text.starts_with('{') {
        return Err("nested objects are not supported (spec §2)".into());
    }
    if text.starts_with('[') {
        let items: Vec<&RawValue> = serde_json::from_str(text).map_err(|e| e.to_string())?;
        return items
            .iter()
            .map(|item| match item.get() {
                nested if nested.starts_with(['[', '{']) => {
                    Err("nested lists and objects are not supported (spec §2)".into())
                }
                scalar => json_value(scalar),
            })
            .collect::<Result<_, _>>()
            .map(Value::List);
    }
    if let Some(integer) = parse_integer(text) {
        return integer.map(Value::Int).map_err(|e| {
            format!("{e} (quote it to import text, or write an exponent to import a float)")
        });
    }
    // The parser has checked that this is a JSON number, and it never spells
    // an infinity, so the float rule for text is the rule for this too.
    if text.starts_with(|c: char| c == '-' || c.is_ascii_digit()) {
        return PropertyType::Float
            .coerce(Value::String(text.to_owned()))
            .map_err(|e| e.to_string());
    }
    match serde_json::from_str(text).map_err(|e| e.to_string())? {
        serde_json::Value::Null => Ok(Value::Null),
        serde_json::Value::Bool(b) => Ok(Value::Bool(b)),
        serde_json::Value::String(s) => Ok(Value::String(s)),
        _ => Err("expected a plain value".into()),
    }
}

/// Apply the mapping to one row.
fn map_row(row: Row, mapping: &Mapping) -> Result<ImportRecord, ImportError> {
    match mapping {
        Mapping::Node { label } => Ok(ImportRecord::Node {
            label: label.clone(),
            properties: row,
        }),
        Mapping::Edge {
            rtype,
            from,
            to,
            disc,
        } => {
            let mut row = row;
            let src = take_endpoint(&mut row, from)?;
            let dst = take_endpoint(&mut row, to)?;
            let discriminator = match disc {
                Some(field) => row.remove(field).unwrap_or(Value::Null),
                None => Value::Null,
            };
            Ok(ImportRecord::Edge {
                rtype: rtype.clone(),
                src,
                dst,
                discriminator,
                properties: row,
            })
        }
    }
}

/// Pull an endpoint's key values out of the row (consuming those fields, so
/// they do not also become edge properties).
fn take_endpoint(row: &mut Row, spec: &EndpointSpec) -> Result<EndpointRef, ImportError> {
    let mut key = Vec::with_capacity(spec.fields.len());
    for field in &spec.fields {
        let value = row.remove(field).ok_or_else(|| {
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
            .with_context(|| format!("reading import source {}", source.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    file.seek(std::io::SeekFrom::Start(0))
        .with_context(|| format!("rewinding import source {}", source.display()))?;
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    Ok(hex)
}

/// Run the `import` subcommand.
#[allow(clippy::too_many_arguments)]
pub fn run(
    repo_path: &Path,
    graph: Option<&str>,
    format: &str,
    source: &Path,
    label: Option<&str>,
    edge: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
    disc: Option<&str>,
    branch: Option<&str>,
    message: Option<&str>,
    author: Option<&str>,
    batch_size: Option<usize>,
) -> Result<()> {
    // The CLI's authorship rule: --author, else GIT_AUTHOR_*, else neutral.
    let author = crate::author::resolve(author)?;
    let repo = crate::commands::open(repo_path, graph)?;
    let outcome = import_core(
        &repo,
        format,
        source,
        &source.display().to_string(),
        label,
        edge,
        from,
        to,
        disc,
        branch,
        message,
        author,
        batch_size,
    )?;

    let target = branch.unwrap_or("the current branch");
    match outcome {
        ImportOutcome::NoChange => {
            // The no-op check is graph-level (workspace dirtiness after
            // applying the source), not source-level: the source may never
            // have been imported before and still change nothing, e.g. when
            // it repeats rows the graph already holds (acetone-cbl.3).
            outln!("import produced no graph changes; nothing to commit");
        }
        ImportOutcome::Committed {
            commit,
            nodes,
            edges,
        } => {
            outln!(
                "imported {nodes} node(s) and {edges} edge(s) onto {target}; commit {}",
                commit.to_hex()
            );
        }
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
    branch: Option<&str>,
    message: Option<&str>,
    author: Option<acetone_core::store::Signature>,
    batch_size: Option<usize>,
) -> Result<ImportOutcome> {
    let format = Format::parse(format)?;
    let mapping = build_mapping(label, edge, from, to, disc)?;

    let mut file = File::open(source)
        .with_context(|| format!("opening import source {}", source.display()))?;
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
    };
    acetone_core::graph::import(repo, &mut extractor, opts).context("importing")
}

/// Turn the mutually-exclusive node/edge flags into a [`Mapping`].
fn build_mapping(
    label: Option<&str>,
    edge: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
    disc: Option<&str>,
) -> Result<Mapping> {
    match (label, edge) {
        (Some(label), None) => Ok(Mapping::Node {
            label: label.to_owned(),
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
        let mapping = Mapping::Node { label: "N".into() };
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
                assert_eq!(json_value(&text), Ok(Value::Float(float)), "{text}");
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
        assert!(EndpointSpec::parse("noequals").is_err());
        assert!(EndpointSpec::parse("=name").is_err());
        assert!(EndpointSpec::parse("Host=").is_err());
    }
}
