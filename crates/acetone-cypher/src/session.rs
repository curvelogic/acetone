//! The library-level Cypher query entry point (ADR-0039, `acetone-vf6`).
//!
//! Running a query end-to-end — parse → bind → build the graph/version/procedure
//! adapters over the repository → execute → (for a write) persist and save —
//! used to live only in the CLI. It lives here instead, in the lowest crate that
//! depends on both the executor and `acetone-graph` (the layering forbids a
//! `Repository::query` method: `acetone-graph` must not depend on
//! `acetone-cypher`). `acetone-core` re-exports [`Session`], so a library
//! consumer runs Cypher without re-implementing any of the glue.
//!
//! ```no_run
//! # use acetone_graph::repo::{InitOptions, Repository};
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use acetone_cypher::session::{Outcome, Session};
//!
//! let repo = Repository::open("graph.git".as_ref())?;
//! match Session::new(&repo).run("MATCH (n:Host) RETURN n.name")? {
//!     Outcome::Read(result) => println!("{} rows", result.rows.len()),
//!     Outcome::Write(result) => println!("{} properties set", result.stats.properties_set),
//! }
//! # Ok(()) }
//! ```

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::rc::Rc;

use acetone_graph::GraphError;
use acetone_graph::repo::{Repository, Snapshot};
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::schema::SchemaEntry;

use crate::ast::{Clause, PathPattern, Query};
use crate::bind::{BindMode, Catalogue, bind};
use crate::exec::governor::ReadLimits;
use crate::exec::value::Value;
use crate::exec::write_source::WriteSource;
use crate::exec::{
    Governor, GraphSource, ProcedureProvider, QueryLimits, QueryResult, StoreBackedSource,
    VersionResolver, catalogue_from_schema, execute_with_governor, key_names_from_schema,
    virtual_diff_node,
};
use crate::persist::{PersistError, SaveError};

/// The result of a [`Session::run`], carrying which kind of query ran so a
/// caller can render a write summary without re-parsing. A `Write` has already
/// advanced the workspace atomically.
#[derive(Debug, Clone)]
pub enum Outcome {
    Read(QueryResult),
    Write(QueryResult),
}

impl Outcome {
    /// The underlying result rows/columns/stats, regardless of read or write.
    pub fn result(&self) -> &QueryResult {
        match self {
            Outcome::Read(r) | Outcome::Write(r) => r,
        }
    }

    /// Whether a write clause ran (and the workspace was advanced).
    pub fn is_write(&self) -> bool {
        matches!(self, Outcome::Write(_))
    }
}

/// An error running a query. Each variant carries the underlying failure; use
/// [`QueryError::render`] with the original query text for a caret diagnostic.
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    #[error(transparent)]
    Parse(#[from] crate::ParseError),
    #[error(transparent)]
    Bind(#[from] crate::bind::BindError),
    #[error(transparent)]
    Exec(#[from] crate::exec::ExecError),
    #[error(transparent)]
    Persist(SaveError),
    #[error(transparent)]
    Graph(#[from] acetone_graph::GraphError),
    #[error("cannot write with a version pin: writes target the workspace, not a past version")]
    WriteAtVersion,
    /// The caller's own check refused a write's result, so nothing was saved
    /// ([`Session::run_checked`]). The text is the check's.
    #[error("{0}")]
    Refused(String),
}

/// A limit met while saving is the same error as one met while running.
impl From<SaveError> for QueryError {
    fn from(refused: SaveError) -> Self {
        match *refused.error {
            PersistError::Limit(limit) => QueryError::Exec(limit),
            _ => QueryError::Persist(refused),
        }
    }
}

impl QueryError {
    /// A user-facing rendering. Parse, bind and execution errors carry a span
    /// and render with the line and column in `source`, and so does an error
    /// in saving what one part of the query wrote; the rest render as their
    /// message.
    pub fn render(&self, source: &str) -> String {
        match self {
            QueryError::Parse(e) => e.render(source),
            QueryError::Bind(e) => e.render(source),
            QueryError::Exec(e) => e.render(source),
            other => {
                // Non-span errors may carry a `source()` chain whose text is
                // not part of their own Display (e.g. `GraphError::LockIo`'s
                // I/O cause, acetone-cbl.3); this rendering is a plain
                // string, so append the chain here — once — or it is lost.
                let mut out = match other {
                    QueryError::Persist(SaveError {
                        span: Some(span), ..
                    }) => {
                        let (line, col) = span.line_col(source);
                        format!("line {line}, column {col}: {other}")
                    }
                    _ => other.to_string(),
                };
                let mut cause = std::error::Error::source(other);
                while let Some(err) = cause {
                    out.push_str(": ");
                    out.push_str(&err.to_string());
                    cause = err.source();
                }
                out
            }
        }
    }
}

/// A query session over an open [`Repository`]: the library entry point for
/// running openCypher reads and writes, clause-group `AT <version>` and
/// `CALL acetone.*` history procedures (ADR-0039).
pub struct Session<'r> {
    repo: &'r Repository,
    autodeclare: bool,
}

impl<'r> Session<'r> {
    pub fn new(repo: &'r Repository) -> Self {
        Session {
            repo,
            autodeclare: false,
        }
    }

    /// Opt in to relationship-type autodeclare (ADR-0060, off by
    /// default): a write may coin an unknown relationship type in
    /// CREATE/MERGE position, appending it to the schema — an empty,
    /// deterministic definition, no discriminator or property types — in
    /// the same transaction as the data. Reads never coin; an unknown
    /// type in a match position remains an error either way.
    pub fn autodeclare(mut self, on: bool) -> Self {
        self.autodeclare = on;
        self
    }

    /// Run `cypher` against the workspace with default parameters and resource
    /// limits. A read runs against the workspace snapshot; a write runs in a
    /// single-writer transaction and advances the workspace atomically.
    pub fn run(&self, cypher: &str) -> Result<Outcome, QueryError> {
        self.run_with(cypher, &BTreeMap::new(), &QueryLimits::default())
    }

    /// As [`Session::run`], with explicit query parameters and a governor budget.
    pub fn run_with(
        &self,
        cypher: &str,
        parameters: &BTreeMap<String, Value>,
        limits: &QueryLimits,
    ) -> Result<Outcome, QueryError> {
        self.run_checked(cypher, parameters, limits, &|_| Ok(()))
    }

    /// As [`Session::run_with`], but a write is saved only if `check` accepts
    /// its result (ADR-0117). For a caller that may be unable to hand the
    /// result on: once a write is saved it is too late to refuse it. The
    /// result is whole, advisories and counts included. A refusal is
    /// [`QueryError::Refused`] and leaves the workspace as it was. A read
    /// changes nothing, so `check` does not see it.
    pub fn run_checked(
        &self,
        cypher: &str,
        parameters: &BTreeMap<String, Value>,
        limits: &QueryLimits,
        check: &dyn Fn(&QueryResult) -> Result<(), String>,
    ) -> Result<Outcome, QueryError> {
        // Made first, so the time limit covers the whole statement.
        let governor = Governor::new(*limits);
        let parsed = crate::parse(cypher)?;
        if is_write(&parsed) {
            self.run_write(&parsed, cypher, parameters, &governor, check)
                .map(Outcome::Write)
        } else {
            let snapshot = self.repo.workspace_snapshot()?;
            self.run_read(&parsed, cypher, &snapshot, parameters, &governor)
                .map(Outcome::Read)
        }
    }

    /// Run a read-only `cypher` against a past version (`refspec`, resolved by
    /// [`Repository::snapshot`]). A write query is rejected — writes target the
    /// live workspace, never a historical version.
    pub fn query_at(&self, cypher: &str, refspec: &str) -> Result<QueryResult, QueryError> {
        self.query_at_with(cypher, refspec, &BTreeMap::new(), &QueryLimits::default())
    }

    /// As [`Session::query_at`], with explicit query parameters and a governor
    /// budget — the historical-read counterpart of [`Session::run_with`].
    pub fn query_at_with(
        &self,
        cypher: &str,
        refspec: &str,
        parameters: &BTreeMap<String, Value>,
        limits: &QueryLimits,
    ) -> Result<QueryResult, QueryError> {
        let governor = Governor::new(*limits);
        let parsed = crate::parse(cypher)?;
        if is_write(&parsed) {
            return Err(QueryError::WriteAtVersion);
        }
        let snapshot = self.repo.snapshot(refspec)?;
        self.run_read(&parsed, cypher, &snapshot, parameters, &governor)
    }

    /// Bind and execute a read against `snapshot`, resolving clause-group
    /// `AT <ref>` and `CALL acetone.*` against the repository.
    ///
    /// The read runs over a lazy [`StoreBackedSource`] (ADR-0040): a
    /// seek/expand-anchored query touches only the matching rows rather than
    /// materialising the whole version. A store read that fails mid-query is
    /// recorded on the source (the [`GraphSource`] trait is infallible) and
    /// drained here into a [`QueryError`] so it surfaces rather than silently
    /// dropping rows.
    fn run_read(
        &self,
        parsed: &Query,
        cypher: &str,
        snapshot: &Snapshot<'_>,
        parameters: &BTreeMap<String, Value>,
        governor: &Governor,
    ) -> Result<QueryResult, QueryError> {
        let schema = snapshot.schema_entries()?;
        let (catalogue, mode) = catalogue_and_mode(&schema);
        let bound = bind(cypher, parsed, &catalogue, mode)?;
        let base = StoreBackedSource::new(snapshot, &schema).with_limits(governor.read_limits());
        let versions = versions(parsed);
        let resolver = StoreResolver::new(
            self.repo,
            &base,
            &catalogue,
            governor.read_limits(),
            &versions,
        );
        let procedures = RepoProcedures { repo: self.repo };
        let mut result =
            execute_with_governor(&bound, &resolver, &procedures, parameters, governor)?.0;
        // A lazy read error cannot travel through the infallible source trait;
        // surface it now rather than return a silently-incomplete result.
        if let Some(error) = base.take_error().or_else(|| resolver.take_error()) {
            return Err(QueryError::Graph(error));
        }
        result.advisories = undeclared_label_advisories(parsed, &catalogue, &result, &base);
        result
            .advisories
            .extend(expression_label_advisories(&bound));
        result.advisories.extend(shape_property_advisories(&bound));
        Ok(result)
    }

    /// Run a write inside a single-writer transaction over the workspace, replay
    /// its net changes and save. The workspace advance is atomic — a failure
    /// leaves it untouched. The caller commits separately.
    fn run_write(
        &self,
        parsed: &Query,
        cypher: &str,
        parameters: &BTreeMap<String, Value>,
        governor: &Governor,
        check: &dyn Fn(&QueryResult) -> Result<(), String>,
    ) -> Result<QueryResult, QueryError> {
        let mut txn = self.repo.begin_write()?;
        // Read the workspace the transaction locked, and run the query over it.
        let snapshot = self.repo.workspace_snapshot()?;
        let schema = snapshot.schema_entries()?;
        let (catalogue, mode) = catalogue_and_mode(&schema);
        let bound = crate::bind::bind_with(cypher, parsed, &catalogue, mode, self.autodeclare)?;
        // A conflicted schema entry is ABSENT from the merged schema map,
        // so mid-merge the binder would see the type as unknown and coin
        // it — and a staged schema write silently resolves the conflict
        // by-write with the empty definition, discarding the other
        // branch's declaration (PR #245 review). Declaration stays
        // deliberate (ADR-0060): refuse until the merge completes.
        if !bound.autodeclared_rel_types.is_empty() && snapshot.merge_in_progress() {
            return Err(acetone_graph::GraphError::MergeInProgress.into());
        }
        // ADR-0060: coined types join the schema in this same transaction,
        // before the data that uses them — one workspace save carries both.
        for name in &bound.autodeclared_rel_types {
            let def = acetone_model::schema::RelTypeDef::new(None, Default::default(), [])
                .expect("the empty relationship-type definition is always valid");
            txn.put_schema(&acetone_model::schema::SchemaEntry::RelType {
                name: name.clone(),
                def,
            })?;
        }
        let base = WriteSource::new(&snapshot, &schema, governor.read_limits());
        let versions = versions(parsed);
        let resolver = StoreResolver::new(
            self.repo,
            &base,
            &catalogue,
            governor.read_limits(),
            &versions,
        );
        let procedures = RepoProcedures { repo: self.repo };
        let ran = execute_with_governor(&bound, &resolver, &procedures, parameters, governor);
        // A failed read answered as if nothing were there: save nothing. It
        // comes before an error of the query, which may be its doing.
        if let Some(error) = base.take_error().or_else(|| resolver.take_error()) {
            return Err(QueryError::Graph(error));
        }
        let (mut result, changes) = ran?;
        let persisted = crate::persist::persist_changes_within(
            &changes, &mut txn, &catalogue, &snapshot, governor,
        )?;
        // A typo'd label guard on a write silently no-ops (or, negated,
        // hits everything) — the advisory matters at least as much here
        // as on reads.
        result
            .advisories
            .extend(expression_label_advisories(&bound));
        result.advisories.extend(shape_property_advisories(&bound));
        for name in &bound.autodeclared_rel_types {
            result.advisories.push(format!(
                "autodeclared relationship type {}",
                acetone_model::display::format_label(name)
            ));
        }
        check(&result).map_err(QueryError::Refused)?;
        // The last check of the clock, but for the save's own comparing of the
        // writes with what is stored.
        governor.poll_clock()?;
        txn.set_deadline(governor.deadline());
        txn.save().map_err(|error| match error {
            GraphError::DeadlinePassed => match governor.poll_clock() {
                Err(limit) => QueryError::Exec(limit),
                Ok(()) => QueryError::Graph(error),
            },
            GraphError::Constraints(_) | GraphError::TooLarge(_) => {
                persisted.placed(error, &changes, &catalogue).into()
            }
            _ => QueryError::Graph(error),
        })?;
        Ok(result)
    }
}

/// Whether any clause writes (so the session dispatches to the write path).
fn is_write(parsed: &Query) -> bool {
    parsed.clauses.iter().any(|clause| clause.is_write())
}

/// Advisories for a schema-free read that matched nothing (acetone-7bn.5). In a
/// schema-free repository binding is Lenient, so an undeclared label in a
/// `MATCH` is not an error (openCypher read semantics) — a typo therefore
/// returns 0 rows with no signal, an exploration trap. When a read produced no
/// rows and referenced a label that matches **no node in the graph**, return a
/// non-error note naming the label(s). This never fires with a declared schema
/// (an undeclared label is already a hard error there, acetone-7bn.4) and never
/// changes the result.
///
/// The label is checked against the graph with the executor's own
/// [`GraphSource::visit_nodes`], so the note fires only for a genuinely
/// absent label — never for a real, populated label whose `WHERE` filtered the
/// result to empty (which would make "check for a typo" misleading). This check
/// runs only on the narrow schema-free-and-empty-result path.
fn undeclared_label_advisories(
    parsed: &Query,
    catalogue: &Catalogue,
    result: &QueryResult,
    graph: &dyn GraphSource,
) -> Vec<String> {
    if !catalogue.is_empty() || !result.rows.is_empty() {
        return Vec::new();
    }
    let mut labels: Vec<String> = Vec::new();
    for clause in &parsed.clauses {
        if let Clause::Match(m) = clause {
            for path in &m.patterns {
                collect_pattern_labels(path, &mut labels);
            }
        }
    }
    labels.sort();
    labels.dedup();
    // Keep only labels that match no node at all — a genuinely absent (typo'd or
    // never-populated) label, not a real label a `WHERE` filtered to empty.
    labels.retain(|label| {
        let mut absent = true;
        graph.visit_nodes(std::slice::from_ref(label), &mut |_| {
            absent = false;
            ControlFlow::Break(())
        });
        absent
    });
    if labels.is_empty() {
        return Vec::new();
    }
    let names = labels
        .iter()
        .map(|l| format!("{l:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let plural = if labels.len() == 1 { "label" } else { "labels" };
    vec![format!(
        "note: {plural} {names} not declared and matched no nodes in this schema-free \
         repository — 0 rows. Declare a label with `acetone declare-label <label> \
         --key <property> --type <property>:<type>`, or check for a typo."
    )]
}

/// Advisory for expression-position label predicates (`n:Label`) naming
/// labels the schema does not declare (acetone-2ck.3). TCK semantics
/// require them to evaluate false/null — never an error — so a typo'd
/// label silently filters everything; in a schema-backed session that
/// deserves a signal. Collected at bind time (the binder sees every
/// expression position: WHERE, CASE, comprehensions), and only when the
/// catalogue is non-empty, so Lenient/TCK sessions are unaffected.
fn expression_label_advisories(bound: &crate::bind::bound::BoundQuery) -> Vec<String> {
    if bound.undeclared_expr_labels.is_empty() {
        return Vec::new();
    }
    let names = bound
        .undeclared_expr_labels
        .iter()
        .map(|l| format!("{l:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let plural = if bound.undeclared_expr_labels.len() == 1 {
        "label"
    } else {
        "labels"
    };
    // Claim only what binding knows: non-declaration. Nodes may carry
    // pre-schema labels the catalogue never saw, so "matches nothing"
    // would be a guess the sibling advisory above goes to the graph to
    // verify (and this one deliberately does not).
    vec![format!(
        "note: {plural} {names} in a label predicate not declared in this \
         repository's schema — check for a typo, or declare the label."
    )]
}

/// Advisory for property names a types()-bearing label does not declare,
/// used in a node-pattern map literal or a `SET` target (acetone-7qw.17,
/// ADR-0070). Open shape: the write/read proceeds — declared types
/// constrain only the properties they name — but on a label that HAS
/// declared types, an off-catalogue name is likelier a typo than a
/// deliberate extension, so it earns a note. Collected at bind time,
/// Strict mode only, so Lenient/TCK sessions are unaffected.
fn shape_property_advisories(bound: &crate::bind::bound::BoundQuery) -> Vec<String> {
    if bound.undeclared_shape_properties.is_empty() {
        return Vec::new();
    }
    let items = bound
        .undeclared_shape_properties
        .iter()
        .map(|(label, property, suggestion)| match suggestion {
            Some(candidate) => {
                format!("{label:?}.{property:?} (did you mean {candidate:?}?)")
            }
            None => format!("{label:?}.{property:?}"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let plural = if bound.undeclared_shape_properties.len() == 1 {
        "property is"
    } else {
        "properties are"
    };
    vec![format!(
        "note: {plural} not among the label's declared types: {items} — accepted \
         (declared types do not close a label's shape, ADR-0070), but check for a typo."
    )]
}

/// Collect every label named on the nodes of one path pattern.
fn collect_pattern_labels(path: &PathPattern, out: &mut Vec<String>) {
    out.extend(path.start.labels.iter().cloned());
    for (_, node) in &path.steps {
        out.extend(node.labels.iter().cloned());
    }
}

/// The binder catalogue and the bind mode of a schema. Strict binding when the
/// schema declares structure; a schema-free repository (raw Phase 1 data) stays
/// queryable under openCypher's permissive read semantics (recorded decision
/// `acetone-yzc.6`).
fn catalogue_and_mode(schema: &[SchemaEntry]) -> (Catalogue, BindMode) {
    let catalogue = catalogue_from_schema(schema.to_vec());
    let mode = if catalogue.is_empty() {
        BindMode::Lenient
    } else {
        BindMode::Strict
    };
    (catalogue, mode)
}

/// One other version that a query reads with `AT`.
struct Version<'r> {
    refspec: String,
    snapshot: Snapshot<'r>,
    schema: Vec<SchemaEntry>,
}

/// Room for the versions that the `AT` clauses of `parsed` name.
fn versions<'r>(parsed: &Query) -> Vec<OnceCell<Version<'r>>> {
    let named = |clause: &&Clause| matches!(clause, Clause::Match(m) if m.at_ref.is_some());
    let count = parsed.clauses.iter().filter(named).count();
    std::iter::repeat_with(OnceCell::new).take(count).collect()
}

/// Resolves versions for a query: the base it was given, and those that `AT`
/// names, each opened once. The last one is kept with what was read of it, for
/// a clause that names it again. Only one is, as it may be a whole graph in
/// memory (ADR-0128).
struct StoreResolver<'r, 'v> {
    repo: &'r Repository,
    base: &'v dyn GraphSource,
    /// What the query was bound against.
    catalogue: &'v Catalogue,
    limits: ReadLimits,
    /// Filled from the front, one for each different refspec.
    versions: &'v [OnceCell<Version<'r>>],
    /// The version read last, by its place in `versions`.
    last: RefCell<Option<(usize, Rc<WriteSource<'v>>)>>,
    /// The first read of another version that failed.
    error: Cell<Option<GraphError>>,
}

impl<'r, 'v> StoreResolver<'r, 'v> {
    fn new(
        repo: &'r Repository,
        base: &'v dyn GraphSource,
        catalogue: &'v Catalogue,
        limits: ReadLimits,
        versions: &'v [OnceCell<Version<'r>>],
    ) -> Self {
        StoreResolver {
            repo,
            base,
            catalogue,
            limits,
            versions,
            last: RefCell::new(None),
            error: Cell::new(None),
        }
    }

    fn open(&self, refspec: &str) -> Result<Version<'r>, GraphError> {
        let snapshot = self.repo.snapshot(refspec)?;
        let mut schema = snapshot.schema_entries()?;
        // The query looks things up in the indexes it was bound with. One of
        // the same name here may be of another label or other properties, and
        // would find other nodes.
        schema.retain(|entry| match entry {
            SchemaEntry::Index { name, def } => self.catalogue.index(name) == Some(def),
            _ => true,
        });
        Ok(Version {
            refspec: refspec.to_owned(),
            snapshot,
            schema,
        })
    }

    /// The place of the version `refspec` names, opened if it was not yet.
    fn place(&self, refspec: &str) -> Result<(usize, &'v Version<'r>), String> {
        for (at, place) in self.versions.iter().enumerate() {
            match place.get() {
                Some(version) if version.refspec == refspec => return Ok((at, version)),
                Some(_) => {}
                None => {
                    let version = self.open(refspec).map_err(|e| e.to_string())?;
                    return Ok((at, place.get_or_init(|| version)));
                }
            }
        }
        // There is a place for every AT clause.
        Err(format!("cannot open {refspec:?}"))
    }

    /// Let go of the version read last, but not of an error it met.
    fn close_last(&self) {
        if let Some((_, source)) = self.last.take() {
            self.error.set(self.error.take().or(source.take_error()));
        }
    }

    /// The first read of another version that failed. It was answered as if
    /// nothing were there.
    fn take_error(&self) -> Option<GraphError> {
        self.close_last();
        self.error.take()
    }
}

impl VersionResolver for StoreResolver<'_, '_> {
    fn base(&self) -> &dyn GraphSource {
        self.base
    }

    fn at(&self, refspec: &str) -> Result<Rc<dyn GraphSource + '_>, String> {
        let (at, version) = self.place(refspec)?;
        if let Some((last, source)) = &*self.last.borrow()
            && *last == at
        {
            return Ok(source.clone());
        }
        self.close_last();
        let source = WriteSource::new(&version.snapshot, &version.schema, self.limits);
        let source = Rc::new(source);
        *self.last.borrow_mut() = Some((at, source.clone()));
        Ok(source)
    }
}

/// Serves `CALL acetone.*` history procedures (spec §5.2) from the open
/// repository, so the query executor and the CLI history commands share one
/// implementation (the efficient prolly diff / commit walk). `acetone.diff` and
/// `acetone.log` are backed by `Repository::diff`/`log`; `acetone.blame` and
/// `acetone.conflicts` read the merge state.
struct RepoProcedures<'r> {
    repo: &'r Repository,
}

impl ProcedureProvider for RepoProcedures<'_> {
    fn call(&self, name: &str, args: &[Value]) -> Result<Vec<Vec<Value>>, String> {
        match name {
            "acetone.log" => {
                let refspec = match args.first() {
                    None => None,
                    Some(v) => Some(as_string(v, "acetone.log", "ref")?),
                };
                let entries = self
                    .repo
                    .log(refspec.as_deref())
                    .map_err(|e| e.to_string())?;
                Ok(entries
                    .into_iter()
                    .map(|entry| {
                        let subject = entry.message.lines().next().unwrap_or("").to_string();
                        vec![Value::String(entry.id.to_hex()), Value::String(subject)]
                    })
                    .collect())
            }
            "acetone.diff" => {
                use acetone_graph::diff::ChangeKind;
                let from = as_string(&args[0], "acetone.diff", "from")?;
                let to = as_string(&args[1], "acetone.diff", "to")?;
                let diff = self.repo.diff(&from, &to).map_err(|e| e.to_string())?;
                // The schema of each side names key properties on the virtual
                // nodes: added/modified live in `to`, removed in `from`.
                let from_schema = self
                    .repo
                    .snapshot(&from)
                    .and_then(|s| s.schema_entries())
                    .map_err(|e| e.to_string())?;
                let to_schema = self
                    .repo
                    .snapshot(&to)
                    .and_then(|s| s.schema_entries())
                    .map_err(|e| e.to_string())?;
                // Key-name maps built once per side, not per node (acetone-v8g).
                let from_key_names = key_names_from_schema(&from_schema);
                let to_key_names = key_names_from_schema(&to_schema);
                let mut rows = Vec::new();
                for change in &diff.nodes {
                    let (record, key_names) = match change.kind {
                        ChangeKind::Removed => (change.before.as_ref(), &from_key_names),
                        _ => (change.after.as_ref(), &to_key_names),
                    };
                    let node = match record {
                        Some(rec) => Value::Node(virtual_diff_node(
                            &change.key,
                            rec,
                            key_names,
                            change.kind.label(),
                        )),
                        None => Value::Null,
                    };
                    rows.push(vec![
                        Value::String(change_kind(change.kind).to_string()),
                        Value::String(change.key.label().to_string()),
                        Value::String(acetone_model::display::format_node_key(&change.key)),
                        node,
                        node_entity(&change.key),
                    ]);
                }
                for change in &diff.edges {
                    rows.push(vec![
                        Value::String(change_kind(change.kind).to_string()),
                        Value::String(change.key.rtype().to_string()),
                        Value::String(format_edge_key(&change.key)),
                        // `node` holds nodes only; `entity` names this.
                        Value::Null,
                        edge_entity(&change.key),
                    ]);
                }
                Ok(rows)
            }
            "acetone.blame" => {
                let label = as_string(&args[0], "acetone.blame", "label")?;
                // The key is of the type it is given as, so '7' and 7 name two
                // nodes. A list gives one value for each key property.
                let given = match &args[1] {
                    Value::List(items) => items.as_slice(),
                    value => std::slice::from_ref(value),
                };
                let given = given
                    .iter()
                    .map(crate::persist::convert_value)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?;
                let mut node_key = NodeKey::new(label.as_str(), given)
                    .map_err(|e| format!("acetone.blame argument key: {e}"))?;
                // A float key holds the float, or the integer if an earlier
                // version wrote it (ADR-0116). The node that is there now
                // comes first: a rekey leaves the other number a history.
                let snapshot = self.repo.workspace_snapshot().map_err(|e| e.to_string())?;
                let names = snapshot
                    .node_key_spellings(&node_key)
                    .map_err(|e| e.to_string())?;
                let mut there = None;
                for key in &names {
                    if there.is_none()
                        && snapshot.get_node(key).map_err(|e| e.to_string())?.is_some()
                    {
                        there = Some(key.clone());
                    }
                }
                let mut commits = Vec::new();
                for key in there.map_or(names, |key| vec![key]) {
                    commits = self.repo.blame(&key).map_err(|e| e.to_string())?;
                    if !commits.is_empty() {
                        node_key = key;
                        break;
                    }
                }
                // Echo the key that was looked up, not the raw argument.
                let key_display = match (&args[1], node_key.key()) {
                    (Value::List(_), values) => acetone_model::display::format_value(
                        &acetone_model::Value::List(values.to_vec()),
                    ),
                    (_, [acetone_model::Value::String(s)]) => s.clone(),
                    (_, values) => acetone_model::display::format_value(&values[0]),
                };
                // Subjects come from the same first-parent walk blame
                // performed (both are newest-first over the identical
                // chain), so "why is this fact here" is one call
                // (acetone-zavr.6).
                let subjects: std::collections::BTreeMap<_, _> = self
                    .repo
                    .log(None)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .map(|entry| {
                        let subject = entry.message.lines().next().unwrap_or("").to_string();
                        (entry.id, subject)
                    })
                    .collect();
                Ok(commits
                    .into_iter()
                    .map(|commit| {
                        vec![
                            Value::String(label.clone()),
                            Value::String(key_display.clone()),
                            Value::String(commit.to_hex()),
                            Value::String(subjects.get(&commit).cloned().unwrap_or_default()),
                        ]
                    })
                    .collect())
            }
            "acetone.conflicts" => {
                use acetone_graph::conflicts::WorkspaceConflict;
                use acetone_graph::merge::{ConflictMap, Endpoint, GraphViolation};
                // No merge in progress: no conflicts.
                let Some(theirs) = self.repo.merge_head().map_err(|e| e.to_string())? else {
                    return Ok(Vec::new());
                };
                let conflicts = self.repo.conflicts().map_err(|e| e.to_string())?;
                // `theirs` is MERGE_HEAD. The `_Conflict` node shows the
                // ours-side value, falling back to theirs' only when ours
                // deleted the node.
                let ours = self.repo.merge_ours().map_err(|e| e.to_string())?;
                let ours_snap = self
                    .repo
                    .snapshot(&ours.to_hex())
                    .map_err(|e| e.to_string())?;
                let theirs_snap = self
                    .repo
                    .snapshot(&theirs.to_hex())
                    .map_err(|e| e.to_string())?;
                let ours_schema = ours_snap.schema_entries().map_err(|e| e.to_string())?;
                let theirs_schema = theirs_snap.schema_entries().map_err(|e| e.to_string())?;
                // Key-name maps built once per side, not per conflict row
                // (acetone-v8g).
                let ours_key_names = key_names_from_schema(&ours_schema);
                let theirs_key_names = key_names_from_schema(&theirs_schema);
                // The three-way base of the merge (acetone-s7d): a per-property
                // conflict's base/ours/theirs values are re-derived here from the
                // merge base + the two tips, so a user sees all three sides in one
                // call rather than three hand-written `AT` queries. Unrelated
                // histories (no base) surface base values as null.
                // Branches that merged each other have several common ancestors,
                // and a value those disagree on is null too (ADR-0107).
                let base = self
                    .repo
                    .conflict_base(&ours, &theirs)
                    .map_err(|e| e.to_string())?;
                let or_null = |value: Option<&acetone_model::Value>| {
                    value.map_or(Value::Null, crate::exec::adapter::convert_value)
                };
                let base_prop = |key: &NodeKey, property: &str| {
                    let value = match &base {
                        Some(base) => base.node_property(key, property),
                        None => Ok(None),
                    };
                    Ok::<Value, String>(or_null(value.map_err(|e| e.to_string())?.as_ref()))
                };
                let base_edge_prop = |key: &EdgeKey, property: &str| {
                    let value = match &base {
                        Some(base) => base.edge_property(key, property),
                        None => Ok(None),
                    };
                    Ok::<Value, String>(or_null(value.map_err(|e| e.to_string())?.as_ref()))
                };
                // A node's value for `property` on one side, as an exec value
                // (null when the node or the property is absent there).
                let node_prop = |snap: &Snapshot<'_>, key: &NodeKey, property: &str| {
                    let record = snap.get_node(key).map_err(|e| e.to_string())?;
                    let value = record.as_ref().and_then(|r| r.properties().get(property));
                    Ok::<Value, String>(or_null(value))
                };
                let edge_prop = |snap: &Snapshot<'_>, key: &EdgeKey, property: &str| {
                    let record = snap.get_edge(key).map_err(|e| e.to_string())?;
                    let value = record.as_ref().and_then(|r| r.properties().get(property));
                    Ok::<Value, String>(or_null(value))
                };

                // Graph-level violations name entities of the *workspace*
                // graph (re-derived live over the resolved merge, ADR-0058 /
                // acetone-jm8), so their `node` column renders from the
                // workspace snapshot, not from either side of the merge.
                let has_graph = conflicts
                    .iter()
                    .any(|c| matches!(c, WorkspaceConflict::Graph(_)));
                let workspace = if has_graph {
                    let snap = self.repo.workspace_snapshot().map_err(|e| e.to_string())?;
                    let schema = snap.schema_entries().map_err(|e| e.to_string())?;
                    let key_names = key_names_from_schema(&schema);
                    Some((snap, key_names))
                } else {
                    None
                };
                // The workspace record for a violating node, as a `_Conflict`
                // virtual node (null when the node is absent).
                let workspace_node = |key: &NodeKey| -> Result<Value, String> {
                    let Some((snap, key_names)) = &workspace else {
                        return Ok(Value::Null);
                    };
                    Ok(match snap.get_node(key).map_err(|e| e.to_string())? {
                        Some(r) => Value::Node(virtual_diff_node(key, &r, key_names, "_Conflict")),
                        None => Value::Null,
                    })
                };

                let mut rows = Vec::new();
                for conflict in conflicts {
                    let (map, key, property) = match conflict {
                        WorkspaceConflict::Cell { map, key, property } => (map, key, property),
                        WorkspaceConflict::Graph(violation) => {
                            // One row per violation — for a UNIQUE collision,
                            // one per colliding node. `kind` names the
                            // violation class; `property` carries the "what,
                            // specifically": the missing/UNIQUE property, or
                            // which endpoint of a dangling relationship is
                            // absent (src/dst).
                            match violation {
                                GraphViolation::DanglingEdge { edge, role, .. } => {
                                    let edge_key =
                                        EdgeKey::decode_fwd(&edge).map_err(|e| e.to_string())?;
                                    rows.push(vec![
                                        Value::String("dangling-edge".into()),
                                        Value::String(edge_key.rtype().to_string()),
                                        Value::String(format_edge_key(&edge_key)),
                                        Value::String(
                                            match role {
                                                Endpoint::Src => "src",
                                                Endpoint::Dst => "dst",
                                            }
                                            .into(),
                                        ),
                                        Value::Null,
                                        Value::Null,
                                        Value::Null,
                                        Value::Null,
                                        edge_entity(&edge_key),
                                    ]);
                                }
                                GraphViolation::MissingRequired { node, property } => {
                                    let node_key =
                                        NodeKey::decode(&node).map_err(|e| e.to_string())?;
                                    let node_col = workspace_node(&node_key)?;
                                    rows.push(vec![
                                        Value::String("missing-required".into()),
                                        Value::String(node_key.label().to_string()),
                                        Value::String(acetone_model::display::format_node_key(
                                            &node_key,
                                        )),
                                        Value::String(property),
                                        Value::Null,
                                        Value::Null,
                                        Value::Null,
                                        node_col,
                                        node_entity(&node_key),
                                    ]);
                                }
                                GraphViolation::WrongType {
                                    node,
                                    property,
                                    declared,
                                    actual,
                                } => {
                                    let node_key =
                                        NodeKey::decode(&node).map_err(|e| e.to_string())?;
                                    let node_col = workspace_node(&node_key)?;
                                    rows.push(vec![
                                        Value::String("wrong-type".into()),
                                        Value::String(node_key.label().to_string()),
                                        Value::String(acetone_model::display::format_node_key(
                                            &node_key,
                                        )),
                                        Value::String(property),
                                        // `base`/`ours`/`theirs` describe a
                                        // cell conflict's three sides; a type
                                        // breach is a property of the merged
                                        // state, so the declared and actual
                                        // types go in the two that read as
                                        // "expected" and "found".
                                        Value::String(declared.as_str().to_string()),
                                        Value::String(actual.as_str().to_string()),
                                        Value::Null,
                                        node_col,
                                        node_entity(&node_key),
                                    ]);
                                }
                                GraphViolation::EdgeWrongType {
                                    edge,
                                    property,
                                    declared,
                                    actual,
                                } => {
                                    // The edge counterpart of wrong-type
                                    // (acetone-7qw.12): same column story,
                                    // with the relationship type where a
                                    // node row carries its label and no
                                    // node column (the subject is an edge).
                                    let edge_key =
                                        EdgeKey::decode_fwd(&edge).map_err(|e| e.to_string())?;
                                    rows.push(vec![
                                        Value::String("rel-wrong-type".into()),
                                        Value::String(edge_key.rtype().to_string()),
                                        Value::String(format_edge_key(&edge_key)),
                                        Value::String(property),
                                        Value::String(declared.as_str().to_string()),
                                        Value::String(actual.as_str().to_string()),
                                        Value::Null,
                                        Value::Null,
                                        edge_entity(&edge_key),
                                    ]);
                                }
                                GraphViolation::StaleDiscriminator {
                                    edge,
                                    declared,
                                    minted,
                                } => {
                                    // A relationship written under another
                                    // discriminator than the merged schema
                                    // declares (acetone-7qw.26): the
                                    // declared discriminator is the "what",
                                    // and, as for wrong-type, `base`/`ours`
                                    // read as expected (declared) and found
                                    // (written under) — null for none.
                                    let edge_key =
                                        EdgeKey::decode_fwd(&edge).map_err(|e| e.to_string())?;
                                    let disc = |d: Option<String>| match d {
                                        Some(name) => Value::String(name),
                                        None => Value::Null,
                                    };
                                    rows.push(vec![
                                        Value::String("rel-stale-discriminator".into()),
                                        Value::String(edge_key.rtype().to_string()),
                                        Value::String(format_edge_key(&edge_key)),
                                        disc(declared.clone()),
                                        disc(declared),
                                        disc(minted),
                                        Value::Null,
                                        Value::Null,
                                        edge_entity(&edge_key),
                                    ]);
                                }
                                GraphViolation::UndeclaredType { edge } => {
                                    // A relationship whose type the merge
                                    // left undeclared (ADR-0131): the type is
                                    // all there is to say.
                                    let edge_key =
                                        EdgeKey::decode_fwd(&edge).map_err(|e| e.to_string())?;
                                    rows.push(vec![
                                        Value::String("rel-undeclared-type".into()),
                                        Value::String(edge_key.rtype().to_string()),
                                        Value::String(format_edge_key(&edge_key)),
                                        Value::Null,
                                        Value::Null,
                                        Value::Null,
                                        Value::Null,
                                        Value::Null,
                                        edge_entity(&edge_key),
                                    ]);
                                }
                                GraphViolation::StaleKey {
                                    node,
                                    declared,
                                    minted,
                                } => {
                                    // The node counterpart (ADR-0096). A key
                                    // may have several properties, so
                                    // `property` is null and `base`/`ours`
                                    // hold lists of names: declared, and
                                    // written under. Null for no declaration.
                                    let node_key =
                                        NodeKey::decode(&node).map_err(|e| e.to_string())?;
                                    let node_col = workspace_node(&node_key)?;
                                    let names = |key: Option<Vec<String>>| match key {
                                        Some(names) => Value::List(
                                            names.into_iter().map(Value::String).collect(),
                                        ),
                                        None => Value::Null,
                                    };
                                    rows.push(vec![
                                        Value::String("stale-key".into()),
                                        Value::String(node_key.label().to_string()),
                                        Value::String(acetone_model::display::format_node_key(
                                            &node_key,
                                        )),
                                        Value::Null,
                                        names(declared),
                                        names(minted),
                                        Value::Null,
                                        node_col,
                                        node_entity(&node_key),
                                    ]);
                                }
                                GraphViolation::UniqueViolation {
                                    label,
                                    property,
                                    nodes,
                                    ..
                                } => {
                                    for node in nodes {
                                        let node_key =
                                            NodeKey::decode(&node).map_err(|e| e.to_string())?;
                                        let node_col = workspace_node(&node_key)?;
                                        rows.push(vec![
                                            Value::String("unique".into()),
                                            Value::String(label.clone()),
                                            Value::String(acetone_model::display::format_node_key(
                                                &node_key,
                                            )),
                                            Value::String(property.clone()),
                                            Value::Null,
                                            Value::Null,
                                            Value::Null,
                                            node_col,
                                            node_entity(&node_key),
                                        ]);
                                    }
                                }
                            }
                            continue;
                        }
                    };
                    // The conflicted property of a cell-wise merge (ADR-0035),
                    // null for a whole-record conflict.
                    let property_col = match &property {
                        Some(p) => Value::String(p.clone()),
                        None => Value::Null,
                    };
                    let row = match map {
                        ConflictMap::Nodes => {
                            let node_key = NodeKey::decode(&key).map_err(|e| e.to_string())?;
                            let (record, key_names) = match ours_snap
                                .get_node(&node_key)
                                .map_err(|e| e.to_string())?
                            {
                                Some(r) => (Some(r), &ours_key_names),
                                None => (
                                    theirs_snap.get_node(&node_key).map_err(|e| e.to_string())?,
                                    &theirs_key_names,
                                ),
                            };
                            let node = match record {
                                Some(r) => Value::Node(virtual_diff_node(
                                    &node_key,
                                    &r,
                                    key_names,
                                    "_Conflict",
                                )),
                                None => Value::Null,
                            };
                            // The three sides of a per-property conflict; null for
                            // a whole-record conflict (no single property).
                            let (base_v, ours_v, theirs_v) = match &property {
                                Some(p) => (
                                    base_prop(&node_key, p)?,
                                    node_prop(&ours_snap, &node_key, p)?,
                                    node_prop(&theirs_snap, &node_key, p)?,
                                ),
                                None => (Value::Null, Value::Null, Value::Null),
                            };
                            vec![
                                Value::String("cell".into()),
                                Value::String(node_key.label().to_string()),
                                Value::String(acetone_model::display::format_node_key(&node_key)),
                                property_col,
                                base_v,
                                ours_v,
                                theirs_v,
                                node,
                                node_entity(&node_key),
                            ]
                        }
                        ConflictMap::Edges => {
                            let edge_key = EdgeKey::decode_fwd(&key).map_err(|e| e.to_string())?;
                            let (base_v, ours_v, theirs_v) = match &property {
                                Some(p) => (
                                    base_edge_prop(&edge_key, p)?,
                                    edge_prop(&ours_snap, &edge_key, p)?,
                                    edge_prop(&theirs_snap, &edge_key, p)?,
                                ),
                                None => (Value::Null, Value::Null, Value::Null),
                            };
                            vec![
                                Value::String("cell".into()),
                                Value::String(edge_key.rtype().to_string()),
                                Value::String(format_edge_key(&edge_key)),
                                property_col,
                                base_v,
                                ours_v,
                                theirs_v,
                                Value::Null,
                                edge_entity(&edge_key),
                            ]
                        }
                        ConflictMap::Schema => vec![
                            Value::String("cell".into()),
                            Value::String("schema".to_string()),
                            Value::String(key.iter().map(|b| format!("{b:02x}")).collect()),
                            property_col,
                            Value::Null,
                            Value::Null,
                            Value::Null,
                            Value::Null,
                            Value::Null,
                        ],
                    };
                    rows.push(row);
                }
                Ok(rows)
            }
            other => Err(format!("unknown procedure {other}")),
        }
    }
}

/// A procedure string argument, or a typed error naming the argument.
fn as_string(value: &Value, procedure: &str, arg: &str) -> Result<String, String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        other => Err(format!(
            "{procedure} argument {arg} must be a string, got {}",
            other.type_name()
        )),
    }
}

/// The `kind` yield column for a diff change.
fn change_kind(kind: acetone_graph::diff::ChangeKind) -> &'static str {
    use acetone_graph::diff::ChangeKind;
    match kind {
        ChangeKind::Added => "added",
        ChangeKind::Removed => "removed",
        ChangeKind::Modified => "modified",
    }
}

/// A node key as the `entity` yield of `acetone.conflicts` (acetone-y629):
/// `{label, key}` with the key components as typed values, so a client
/// matches a conflict to its node without parsing the display string.
fn node_entity(key: &NodeKey) -> Value {
    Value::Map(node_ref(key))
}

fn node_ref(key: &NodeKey) -> std::collections::BTreeMap<String, Value> {
    std::collections::BTreeMap::from([
        ("label".to_string(), Value::String(key.label().to_string())),
        (
            "key".to_string(),
            Value::List(
                key.key()
                    .iter()
                    .map(crate::exec::adapter::convert_value)
                    .collect(),
            ),
        ),
    ])
}

/// An edge key as the `entity` yield of `acetone.conflicts`: `{rel_type,
/// src: {label, key}, dst: {label, key}, disc}`.
fn edge_entity(key: &EdgeKey) -> Value {
    Value::Map(std::collections::BTreeMap::from([
        (
            "rel_type".to_string(),
            Value::String(key.rtype().to_string()),
        ),
        ("src".to_string(), Value::Map(node_ref(key.src()))),
        ("dst".to_string(), Value::Map(node_ref(key.dst()))),
        (
            "disc".to_string(),
            crate::exec::adapter::convert_value(key.disc()),
        ),
    ]))
}

/// `src -RTYPE-> dst`, escaped, with a discriminator shown when set (so two
/// parallel edges render distinctly). The canonical renderer lives in the
/// model (`acetone_model::display::format_edge_key`).
fn format_edge_key(key: &EdgeKey) -> String {
    acetone_model::display::format_edge_key(key)
}

#[cfg(test)]
mod version_tests {
    use super::*;
    use crate::exec::MemoryGraph;
    use acetone_graph::repo::InitOptions;
    use acetone_model::schema::LabelDef;

    #[test]
    fn a_version_named_twice_is_opened_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo =
            Repository::init(&dir.path().join("g.git"), InitOptions::default()).expect("init");
        let mut txn = repo.begin_write().expect("begin");
        txn.put_schema(&SchemaEntry::Label {
            name: "P".into(),
            def: LabelDef::new(
                vec!["id".into()],
                [("id".to_owned(), acetone_model::schema::PropertyType::Int)].into(),
                [],
                [],
            )
            .expect("label"),
        })
        .expect("schema");
        txn.commit("one", &[], None).expect("commit");
        repo.create_branch("a", None).expect("branch");
        let query = "MATCH (n) AT 'a' MATCH (m) MATCH (o) AT 'main' MATCH (p) AT 'a' RETURN 1";
        let versions = versions(&crate::parse(query).expect("parse"));
        assert_eq!(versions.len(), 3);
        let (base, catalogue) = (MemoryGraph::new(), Catalogue::default());
        let resolver =
            StoreResolver::new(&repo, &base, &catalogue, ReadLimits::default(), &versions);
        for refspec in ["a", "main", "a", "main", "a"] {
            resolver.at(refspec).expect(refspec);
        }
        let opened = versions.iter().filter_map(OnceCell::get);
        let opened: Vec<&str> = opened.map(|v| v.refspec.as_str()).collect();
        assert_eq!(opened, ["a", "main"]);
        // The last one is kept with what was read of it, and no other is.
        let last = resolver.at("a").expect("a");
        assert!(Rc::ptr_eq(&last, &resolver.at("a").expect("a")));
        let kept = Rc::downgrade(&last);
        drop(last);
        assert_eq!(kept.strong_count(), 1);
        resolver.at("main").expect("main");
        assert_eq!(kept.strong_count(), 0);
        // One that cannot be opened takes no place.
        resolver.at("nope").err().expect("no such ref");
        assert!(versions[2].get().is_none());
    }
}
