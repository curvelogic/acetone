//! Import: source rows → canonical node/edge records → bulk upsert → commit
//! with provenance trailers (spec §7, ADR-0021).
//!
//! This module owns the *plugin interface* and the schema-driven transform
//! and orchestration; it depends only on `acetone-model` schema types, so it
//! carries no format-parsing dependencies. The built-in CSV and JSON/NDJSON
//! extractors live in the thin CLI, where file I/O belongs.
//!
//! An [`SourceExtractor`] yields schema-agnostic [`ImportRecord`]s — labelled
//! property bags carrying *all* fields, key and non-key alike. [`run`] then
//! uses the target label's declared key tuple to split key properties out and
//! build the canonical `(NodeKey, NodeRecord)` (mirroring the Cypher write
//! path, and preserving Invariant #3: key properties never appear in a
//! `NodeRecord`). Records are applied with `put_node`/`put_edge`, which
//! *replace* the record for a key — import is **authoritative**: the source is
//! the source of truth for the records it carries. That is exactly the
//! semantic under which "unchanged source ⇒ no-op" holds. The exception is a
//! node of a `KEY SURROGATE` label without an `_id`: it is a new node each time
//! (ADR-0124).

use std::collections::BTreeMap;

use acetone_model::Value;
use acetone_model::display::format_label;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::keys::equality_key;
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{
    LabelDef, PropertyType, RelTypeDef, SURROGATE_KEY_PROPERTY, SchemaEntry, mint_surrogate_id,
};
use acetone_store::{Hash, Signature};

use crate::constraints::{labels_borne, node_value};
use crate::error::GraphError;
use crate::floats::secondary_that;
use crate::repo::Repository;

/// Extractor- and mapping-side failures. Kept coarse (two message-carrying
/// variants) so the trait is self-contained in `acetone-graph`; the built-in
/// CLI extractors produce [`ImportError::Extract`] with format-specific text.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// The extractor could not read or parse its source.
    #[error("import source: {0}")]
    Extract(String),
    /// A source record could not be mapped to a canonical record (missing
    /// key property, unknown label, un-coercible value, …).
    #[error("import mapping: {0}")]
    Mapping(String),
    /// The import was invoked in a way that cannot proceed (e.g. `--branch`
    /// naming the current branch, or a schema that differs from the
    /// repository's), or hit a hard limit of the import
    /// machinery (id-space exhaustion). One variant for both because
    /// `ImportError` is public and not `#[non_exhaustive]` — a new variant
    /// would break downstream exhaustive matches (PR #253 review).
    #[error("import: {0}")]
    Config(String),
    /// The imported data violates declared schema constraints (existence or
    /// UNIQUE, spec §2). Nothing is committed, and the workspace goes back to
    /// the checked-out commit (acetone-9gw, ADR-0110).
    #[error("import violates declared constraints — {0}")]
    Constraints(crate::constraints::ConstraintViolations),
}

/// One canonical record produced by an extractor. Nodes and edges carry *all*
/// their source fields as properties; the schema-driven transform in [`run`]
/// separates key properties from the record.
#[derive(Debug, Clone, PartialEq)]
pub enum ImportRecord {
    /// A node of `label` whose `properties` include its key properties. A
    /// `KEY SURROGATE` label's `_id` may be left out, or null: the node then
    /// gets a new one (ADR-0124).
    Node {
        /// The node's primary label.
        label: String,
        /// Its secondary labels, in any order. As anywhere else in the
        /// library, they need not be declared (spec §2). Import is authoritative for
        /// them too: a node that had others loses them.
        labels: Vec<String>,
        /// All source fields, key and non-key alike.
        properties: BTreeMap<String, Value>,
    },
    /// A relationship of `rtype` between two endpoints.
    Edge {
        /// The relationship type.
        rtype: String,
        /// The source endpoint.
        src: EndpointRef,
        /// The destination endpoint.
        dst: EndpointRef,
        /// The discriminator (`Value::Null` for the default; parallel edges
        /// need a declared discriminator, spec §2).
        discriminator: Value,
        /// Edge properties.
        properties: BTreeMap<String, Value>,
    },
}

/// A reference to an edge endpoint by label and key values (in the label's
/// declared key order).
#[derive(Debug, Clone, PartialEq)]
pub struct EndpointRef {
    /// The endpoint node's primary label.
    pub label: String,
    /// The endpoint node's key values, in declared key order.
    pub key: Vec<Value>,
}

/// A source extractor: a deterministic map from a source to canonical records.
///
/// `name` is recorded in the `Acetone-Extractor` trailer. Records are
/// *pulled* one at a time (ADR-0062), so a source larger than memory
/// imports in bounded resident memory: the importer stages and saves in
/// batches as it pulls. Contract: a source must yield a node before any
/// edge that references it — referential integrity is enforced at each
/// batch's transaction boundary (ADR-0028), so a forward reference
/// across batches fails the import.
pub trait SourceExtractor {
    /// A stable identifier for this extractor (e.g. `"csv"`), recorded as
    /// provenance.
    fn name(&self) -> &str;
    /// Pull the next canonical record; `Ok(None)` ends the source.
    fn next_record(&mut self) -> Result<Option<ImportRecord>, ImportError>;
    /// Where in the source the record last pulled stands, such as
    /// `"row 3 (line 4)"`: errors about a record start with it. `None`, the
    /// default, if the source has no such places.
    fn position(&self) -> Option<String> {
        None
    }
    /// What the source calls the column that `field` was read from, so that
    /// an error can name it. By default a property has its own name, and the
    /// rest are described by their part in the relationship.
    fn column(&self, field: SourceField<'_>) -> Option<String> {
        match field {
            SourceField::Property(name) => Some(name.to_owned()),
            _ => None,
        }
    }
}

/// A part of an [`ImportRecord`], as [`SourceExtractor::column`] is asked
/// about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SourceField<'a> {
    /// The property of this name.
    Property(&'a str),
    /// The value at this place in the source endpoint's key.
    SourceKey(usize),
    /// The value at this place in the target endpoint's key.
    TargetKey(usize),
    /// The relationship's discriminator.
    Discriminator,
}

/// Puts the place in the source into errors about the record last pulled.
struct Locator<'a> {
    extractor: &'a dyn SourceExtractor,
}

impl Locator<'_> {
    /// An error about the whole record.
    fn record(&self, message: impl std::fmt::Display) -> GraphError {
        ImportError::Mapping(match self.extractor.position() {
            Some(position) => format!("{position}: {message}"),
            None => message.to_string(),
        })
        .into()
    }

    /// An error about one field of it.
    fn field(&self, field: SourceField<'_>, message: impl std::fmt::Display) -> GraphError {
        self.record(match (self.extractor.column(field), field) {
            (Some(column), _) => format!("column {column:?}: {message}"),
            (None, SourceField::Property(name)) => format!("property {name:?}: {message}"),
            (None, SourceField::SourceKey(i)) => format!("source key value {}: {message}", i + 1),
            (None, SourceField::TargetKey(i)) => format!("target key value {}: {message}", i + 1),
            (None, SourceField::Discriminator) => format!("discriminator: {message}"),
        })
    }

    /// `value` by the coercion table (ADR-0101), for `field`.
    fn coerce(
        &self,
        value: Value,
        declared: Option<&PropertyType>,
        field: SourceField<'_>,
    ) -> Result<Value, GraphError> {
        match declared {
            Some(declared) => declared.coerce(value).map_err(|e| self.field(field, e)),
            None => Ok(value),
        }
    }
}

/// A whole-source extractor over an in-memory record list — the library
/// convenience for callers whose source already fits in memory, and the
/// test harness's workhorse.
pub struct VecExtractor {
    name: String,
    records: std::vec::IntoIter<ImportRecord>,
}

impl VecExtractor {
    /// Wrap `records` as a source named `name` (the extractor trailer).
    pub fn new(name: impl Into<String>, records: Vec<ImportRecord>) -> Self {
        VecExtractor {
            name: name.into(),
            records: records.into_iter(),
        }
    }
}

impl SourceExtractor for VecExtractor {
    fn name(&self) -> &str {
        &self.name
    }
    fn next_record(&mut self) -> Result<Option<ImportRecord>, ImportError> {
        Ok(self.records.next())
    }
}

/// Provenance recorded in commit trailers (spec §3.5).
#[derive(Debug, Clone)]
pub struct Provenance {
    /// A description of the source (e.g. a file path). → `Acetone-Source`.
    pub source: String,
    /// The extractor identifier. → `Acetone-Extractor`.
    pub extractor: String,
    /// A hash of the raw source bytes (hex). → `Acetone-Source-Hash`.
    pub source_hash: String,
}

/// Records staged per transaction batch (ADR-0062). Small enough that a
/// batch's canonical forms are negligible beside the tree caches; large
/// enough that per-save overhead amortises.
pub const DEFAULT_IMPORT_BATCH: usize = 8192;

/// Options for one import run.
#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// Import onto this branch in isolation, leaving the caller's branch
    /// unchanged; created if absent, checked out (and appended to) if present.
    pub branch: Option<String>,
    /// Commit message (a default is synthesised from the provenance and
    /// counts when `None`).
    pub message: Option<String>,
    /// Provenance for the commit trailers.
    pub provenance: Provenance,
    /// Commit author (defaults to the neutral acetone signature when `None`).
    pub author: Option<Signature>,
    /// Records staged per transaction batch; `None` means
    /// [`DEFAULT_IMPORT_BATCH`]. The final graph is batch-size independent
    /// (identical roots — Invariant #1), new `_id`s apart; the knob exists for memory
    /// tuning and for the property tests that prove that independence.
    pub batch_size: Option<usize>,
    /// Definitions that the source brings (ADR-0111). Those that the
    /// repository lacks are declared in the import's own commit. One that
    /// differs from the repository's is refused: an import adds to a schema
    /// and never changes what it says.
    pub schema: Vec<SchemaEntry>,
    /// Declare a relationship type that the source uses and the schema lacks,
    /// with no discriminator and no property types (ADR-0060). Without it, such
    /// a type fails the import.
    pub autodeclare: bool,
}

/// The result of an import run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportOutcome {
    /// The source produced no change to the graph — no commit was written.
    NoChange {
        /// Records whose key an earlier record of the source had.
        repeated: usize,
    },
    /// A commit was written.
    Committed {
        /// The new commit's address.
        commit: Hash,
        /// Nodes upserted, each counted once.
        nodes: usize,
        /// Edges upserted, each counted once.
        edges: usize,
        /// Records whose key an earlier record of the source had. The last
        /// record for a key is the one that counts.
        repeated: usize,
        /// Nodes of a `KEY SURROGATE` label that the source gave no `_id`, so
        /// that each got a new one (ADR-0124). Importing the source again adds
        /// them again.
        minted: usize,
        /// The relationship types declared because of
        /// [`ImportOptions::autodeclare`], in name order.
        autodeclared: Vec<String>,
    },
}

/// Import from `extractor` into `repo` per `opts` (spec §7, ADR-0021).
///
/// Requires a clean workspace. With `opts.branch` set, the import lands on that
/// branch and the caller's original branch is checked back out afterwards.
/// Detects no-ops via [`Repository::is_dirty`] and writes no commit for them.
pub fn run(
    repo: &Repository,
    extractor: &mut dyn SourceExtractor,
    opts: ImportOptions,
) -> Result<ImportOutcome, GraphError> {
    // A dirty workspace would fold pre-existing staged edits into the import
    // commit, muddying provenance and no-op detection. Refuse up front.
    repo.check_no_merge_in_progress()?;
    if repo.is_dirty()? {
        return Err(GraphError::DirtyWorkspace);
    }

    // Likewise a caller-supplied author (acetone-gid): refuse an identity
    // git cannot store before any batch is saved to the workspace.
    if let Some(author) = &opts.author {
        author.validate()?;
    }

    // Validate the provenance trailer values *before* staging anything. The
    // source string is user-controlled (a file path); an unsuitable value
    // (control character, leading/trailing whitespace) is otherwise only
    // rejected inside `commit()`, i.e. after `save()` has already advanced the
    // workspace — which would leave it dirty and, under `--branch`, strand the
    // caller on the side branch. Failing here keeps the workspace pristine.
    let trailers = provenance_trailers(&opts.provenance);
    for (token, value) in &trailers {
        acetone_store::validate_trailer(token, value)?;
    }
    if let Some(message) = &opts.message {
        acetone_store::validate_message(message, &trailers)?;
    }

    // Records stream in batches (ADR-0062): extraction interleaves with
    // staging, so a failure mid-stream is cleaned up by
    // `import_into_workspace` resetting the workspace to HEAD.
    match &opts.branch {
        None => import_into_workspace(repo, extractor, &opts, &trailers),
        Some(branch) => {
            let original = repo.current_branch()?.ok_or(GraphError::NoCurrentBranch)?;
            let original = repo
                .namespace()
                .branch_name(&original)
                .unwrap_or(&original)
                .to_owned();
            if branch == &original {
                return Err(ImportError::Config(format!(
                    "--branch {branch:?} is the current branch; import onto a \
                     different branch for isolation"
                ))
                .into());
            }
            let created = switch_to_branch(repo, branch)?;
            let result = import_into_workspace(repo, extractor, &opts, &trailers);
            // Return to the original branch. Mid-stream failures reset
            // the workspace (import_into_workspace), so it is clean in
            // every ordinary terminal state (no-op ⇒ matches HEAD;
            // committed ⇒ matches the new HEAD; error ⇒ reset); the
            // checkout back then succeeds. A residual *exceptional*
            // store failure could still leave the workspace advanced, in
            // which case the restore's own error is surfaced rather than
            // swallowed.
            let restored = repo.checkout_branch(&original);
            // A failed import commits nothing, so a side branch this run
            // created is an empty artefact — remove it rather than leave
            // residue (best-effort; the import error still wins).
            if created && result.is_err() && restored.is_ok() {
                let _ = repo.delete_branch(branch);
            }
            match (result, restored) {
                // Import error takes precedence over any restore error.
                (Err(e), _) => Err(e),
                // Import succeeded but we could not get back — surface that.
                (Ok(_), Err(e)) => Err(e),
                (Ok(outcome), Ok(())) => Ok(outcome),
            }
        }
    }
}

/// The three provenance trailers, in a stable order.
fn provenance_trailers(provenance: &Provenance) -> Vec<(String, String)> {
    vec![
        ("Acetone-Source".to_owned(), provenance.source.clone()),
        ("Acetone-Extractor".to_owned(), provenance.extractor.clone()),
        (
            "Acetone-Source-Hash".to_owned(),
            provenance.source_hash.clone(),
        ),
    ]
}

/// Create `branch` (or check it out if it exists) and switch to it.
/// Returns whether this call created the branch, so a failed import can
/// remove a side branch it conjured (streaming interleaves extraction
/// with staging, so a parse failure no longer precedes branch creation).
fn switch_to_branch(repo: &Repository, branch: &str) -> Result<bool, GraphError> {
    let created = match repo.create_branch(branch, None) {
        Ok(_) => true,
        Err(GraphError::BranchExists { .. }) => false,
        Err(e) => return Err(e),
    };
    repo.checkout_branch(branch)?;
    Ok(created)
}

/// Stream the source into the workspace in batches, then commit unless
/// the graph is unchanged. The `trailers` are the already-validated
/// provenance trailers from [`run`]. A mid-stream failure after any
/// batch has saved resets the workspace to its committed state, so the
/// caller is never left dirty (and, under `--branch`, never stranded).
fn import_into_workspace(
    repo: &Repository,
    extractor: &mut dyn SourceExtractor,
    opts: &ImportOptions,
    trailers: &[(String, String)],
) -> Result<ImportOutcome, GraphError> {
    let counts = match declare_missing(repo, &opts.schema)
        .and_then(|()| stream_batches(repo, extractor, opts))
    {
        Ok(counts) => counts,
        Err(e) => {
            // Best-effort cleanup; the import error always wins over any
            // cleanup failure (an exceptional store failure here leaves
            // the workspace dirty, exactly as a post-save failure always
            // could — recoverable by a later reset).
            let _ = repo.reset_workspace_to_head();
            return Err(e);
        }
    };

    if !repo.is_dirty()? {
        return Ok(ImportOutcome::NoChange {
            repeated: counts.repeated,
        });
    }

    let message = opts
        .message
        .clone()
        .unwrap_or_else(|| default_message(&opts.provenance, counts.nodes, counts.edges));

    let txn = repo.begin_write()?;
    let commit = txn.commit(&message, trailers, opts.author.clone())?;
    Ok(ImportOutcome::Committed {
        commit,
        nodes: counts.nodes,
        edges: counts.edges,
        repeated: counts.repeated,
        minted: counts.minted,
        autodeclared: counts.autodeclared,
    })
}

/// Save the definitions in `schema` that the workspace lacks, or refuse them
/// all if it has one of them with another definition.
fn declare_missing(repo: &Repository, schema: &[SchemaEntry]) -> Result<(), GraphError> {
    if schema.is_empty() {
        return Ok(());
    }
    let current: BTreeMap<Vec<u8>, SchemaEntry> = repo
        .workspace_snapshot()?
        .schema_entries()?
        .into_iter()
        .map(|entry| (entry.map_key(), entry))
        .collect();
    let mut txn = repo.begin_write()?;
    for entry in schema {
        match current.get(&entry.map_key()) {
            // As the exported graph has it: an old one may give a key property
            // no type, and must read back (ADR-0136).
            None if matches!(entry, SchemaEntry::Label { .. }) => txn.put_stored_schema(entry),
            None => txn.put_schema(entry)?,
            Some(same) if same == entry => {}
            Some(_) => {
                let kind = match entry {
                    SchemaEntry::Label { .. } => "label",
                    SchemaEntry::RelType { .. } => "relationship type",
                    SchemaEntry::Index { .. } => "index",
                };
                return Err(ImportError::Config(format!(
                    "the source declares {kind} {:?} differently from this repository; \
                     make the two agree first (`schema apply` changes a definition)",
                    entry.name()
                ))
                .into());
            }
        }
    }
    if txn.is_dirty() {
        txn.save()?;
    }
    Ok(())
}

/// What a source held: nodes and edges by distinct key, and the records whose
/// key an earlier one had; the nodes given a new `_id`; and the relationship
/// types that the import declared.
struct Counts {
    nodes: usize,
    edges: usize,
    repeated: usize,
    minted: usize,
    autodeclared: Vec<String>,
}

/// Counts distinct keys, in 16 bytes a record.
///
/// It keeps two 64-bit hashes of each key, seeded at random, so a source
/// cannot be written to make two keys look like one.
#[derive(Default)]
struct KeyCounter {
    seeds: [std::hash::RandomState; 2],
    seen: Vec<[u64; 2]>,
}

impl KeyCounter {
    fn add(&mut self, key: &[u8]) {
        use std::hash::BuildHasher;
        self.seen.push([0, 1].map(|i| self.seeds[i].hash_one(key)));
    }

    /// How many distinct keys were added.
    fn distinct(mut self) -> usize {
        self.seen.sort_unstable();
        self.seen.dedup();
        self.seen.len()
    }
}

/// Pull records, canonicalise and stage them in batches of
/// `opts.batch_size` (ADR-0062), then check the constraints on the state the
/// whole source leaves (ADR-0110), so that the size of a batch cannot change
/// the answer. Referential integrity (dangling edges) is
/// enforced by each batch's transaction on save (ADR-0028), which is
/// where the extractor contract — nodes before the edges that reference
/// them — is enforced.
fn stream_batches(
    repo: &Repository,
    extractor: &mut dyn SourceExtractor,
    opts: &ImportOptions,
) -> Result<Counts, GraphError> {
    let (labels, mut rtypes) = schema_maps(repo)?;
    let batch_size = opts.batch_size.unwrap_or(DEFAULT_IMPORT_BATCH).max(1);
    let mut tracker = ConstraintTracker::seed(repo, &labels)?;
    let mut records = 0usize;
    let mut minted = 0usize;
    let mut autodeclared = std::collections::BTreeSet::new();
    let mut node_keys = KeyCounter::default();
    let mut edge_keys = KeyCounter::default();
    let mut done = false;
    while !done {
        // Canonicalise one batch — mapping failures surface before this
        // batch stages anything.
        let mut node_puts: Vec<(NodeKey, NodeRecord)> = Vec::new();
        let mut edge_puts: Vec<(EdgeKey, EdgeRecord)> = Vec::new();
        let mut schema_puts: Vec<SchemaEntry> = Vec::new();
        while node_puts.len() + edge_puts.len() < batch_size {
            let Some(record) = extractor.next_record()? else {
                done = true;
                break;
            };
            let at = Locator {
                extractor: &*extractor,
            };
            match record {
                ImportRecord::Node {
                    label,
                    labels: secondary,
                    mut properties,
                } => {
                    let def = labels.get(&label).ok_or_else(|| {
                        ImportError::Mapping(format!(
                            "no schema for label {label:?}; declare it before importing"
                        ))
                    })?;
                    check_has_key(&label, def)?;
                    minted += usize::from(mint_missing_id(def, &mut properties));
                    node_puts.push(node_key_and_record(
                        &label, secondary, &labels, def, properties, &at,
                    )?);
                }
                ImportRecord::Edge {
                    rtype,
                    src,
                    dst,
                    discriminator,
                    properties,
                } => {
                    let src_key = endpoint_key(&src, &labels, SourceField::SourceKey, &at)?;
                    let dst_key = endpoint_key(&dst, &labels, SourceField::TargetKey, &at)?;
                    if !rtypes.contains_key(&rtype) {
                        if !opts.autodeclare {
                            return Err(at.record(format!(
                                "unknown relationship type {rtype:?}: declare it before \
                                 importing, with `{}`, or import \
                                 with --autodeclare",
                                acetone_model::display::format_declare_rel_type(&rtype)
                            )));
                        }
                        let def =
                            RelTypeDef::new(None, BTreeMap::new(), []).map_err(|e| at.record(e))?;
                        schema_puts.push(SchemaEntry::RelType {
                            name: rtype.clone(),
                            def: def.clone(),
                        });
                        autodeclared.insert(rtype.clone());
                        rtypes.insert(rtype.clone(), def);
                    }
                    let def = rtypes.get(&rtype);
                    let properties = crate::constraints::without_nulls(properties);
                    let discriminator =
                        edge_discriminator(&rtype, def, discriminator, &properties, &at)?;
                    let props = match def {
                        Some(def) => coerce_props(
                            properties,
                            |name| def.types().get(name).copied(),
                            |_| None,
                            &at,
                        )?,
                        None => properties,
                    };
                    let edge = EdgeKey::new(src_key, rtype, dst_key, discriminator)
                        .map_err(|e| at.record(e))?;
                    edge_puts.push((edge, EdgeRecord::new(props)));
                }
            }
        }
        if node_puts.is_empty() && edge_puts.is_empty() {
            continue;
        }

        let mut txn = repo.begin_write()?;
        for entry in &schema_puts {
            txn.put_schema(entry)?;
        }
        let stored = repo.workspace_snapshot()?;
        for (key, record) in &mut node_puts {
            // The node this row replaces may be stored under the equal integer
            // (ADR-0116), and its claims are under that key.
            if let Some(def) = labels.get(key.label())
                && def.types().values().any(|ty| *ty == PropertyType::Float)
                && let Some(held) = stored.stored_node_keys(key, def)?.into_iter().next()
            {
                *key = held;
            }
            tracker.record(&labels, key, record)?;
            node_keys.add(&key.encode()?);
            txn.put_node(key, record)?;
        }
        for (key, record) in &edge_puts {
            edge_keys.add(&key.encode_fwd()?);
            txn.put_edge(key, record)?;
        }
        // Judged once the source ends, below.
        txn.save_unchecked()?;
        records += node_puts.len() + edge_puts.len();
    }
    let violations = tracker.violations()?;
    if !violations.is_empty() {
        return Err(
            ImportError::Constraints(crate::constraints::ConstraintViolations(violations)).into(),
        );
    }
    let (nodes, edges) = (node_keys.distinct(), edge_keys.distinct());
    Ok(Counts {
        nodes,
        edges,
        repeated: records - nodes - edges,
        minted,
        autodeclared: autodeclared.into_iter().collect(),
    })
}

/// Streaming constraint enforcement (ADR-0062). Every record updates the
/// tracker and nothing is judged until the source ends (ADR-0110), because a
/// later record can put right what an earlier one broke. For existence
/// (`REQUIRE`) it holds the nodes that lack a property. A node answers to
/// every label it bears (ADR-0130). UNIQUE claims are
/// tracked compactly: `(label, property)`
/// pairs are interned to a small id, each distinct claimed value's
/// canonical encoding is interned under a claim id (with the inverse
/// table `claim_keys` holding a second copy for O(1) violation
/// reconstruction, acetone-7qw.2), and owners carry
/// an *imported* flag so violations are reported only when an imported
/// record is among the colliding owners — pre-existing breaches the
/// import does not touch (or actively shrinks) stay fsck's business,
/// matching the old final-state focus semantics. Seeding streams the
/// workspace node map lazily, decoding only keys and labels until a
/// unique-constrained label is met. Memory is O(nodes of
/// unique-constrained labels), inherent without a persistent index
/// (index-backed UNIQUE is acetone-ryg); with no UNIQUE constraints
/// declared it holds no claims.
struct ConstraintTracker {
    /// Interned `(label, property)` pairs; ids index this list.
    pairs: Vec<(String, String)>,
    pair_ids: BTreeMap<(String, String), u16>,
    /// `(pair id, equality key of the value)` -> claim id.
    claim_ids: BTreeMap<(u16, Vec<u8>), u32>,
    /// Claim id -> `(pair id, equality key of the value)` — the inverse of
    /// `claim_ids`, grown at the same single site (`claim_id`), so
    /// violation reconstruction is an index instead of a linear scan over
    /// every interned claim (acetone-7qw.2: that scan made violation
    /// handling O(violations × workspace unique values), minutes of stall
    /// from one malformed CSV against a large graph).
    claim_keys: Vec<(u16, Vec<u8>)>,
    /// Claim id -> the first value claimed, for a report to show.
    shown: Vec<Value>,
    /// Claim id -> owner key encodings, each flagged *imported*.
    owners: Vec<BTreeMap<Vec<u8>, bool>>,
    /// Owner key encoding -> the claim ids it currently holds.
    by_key: BTreeMap<Vec<u8>, Vec<u32>>,
    /// Imported nodes that lack required properties, by key encoding: each
    /// label that requires one, and the property.
    missing: BTreeMap<Vec<u8>, Vec<(String, String)>>,
    active: bool,
}

impl ConstraintTracker {
    fn seed(
        repo: &Repository,
        labels: &BTreeMap<String, LabelDef>,
    ) -> Result<ConstraintTracker, GraphError> {
        let mut tracker = ConstraintTracker {
            pairs: Vec::new(),
            pair_ids: BTreeMap::new(),
            claim_ids: BTreeMap::new(),
            claim_keys: Vec::new(),
            shown: Vec::new(),
            owners: Vec::new(),
            by_key: BTreeMap::new(),
            missing: BTreeMap::new(),
            active: labels.values().any(|def| !def.unique().is_empty()),
        };
        if !tracker.active {
            return Ok(tracker);
        }
        // One lazy pass over the node map: keys and labels decode first, and
        // the rest of a record only if one of its labels has UNIQUE.
        let snapshot = repo.workspace_snapshot()?;
        for item in snapshot.scan_nodes()? {
            let (key_bytes, value_bytes) = item?;
            let key = NodeKey::decode(&key_bytes)?;
            let unique = |label: &str| labels.get(label).is_some_and(|d| !d.unique().is_empty());
            if !unique(key.label())
                && !NodeRecord::decode_secondary_labels(&value_bytes)?
                    .iter()
                    .any(|label| unique(label))
            {
                continue;
            }
            let record = NodeRecord::decode(&value_bytes)?;
            tracker.claim(labels, &key, &record, false)?;
        }
        Ok(tracker)
    }

    fn pair_id(&mut self, label: &str, property: &str) -> Result<u16, ImportError> {
        if let Some(id) = self.pair_ids.get(&(label.to_owned(), property.to_owned())) {
            return Ok(*id);
        }
        // A hostile or corrupted schema can exceed the u16 id space — a
        // typed refusal, never a panic in a library consumer's process
        // (acetone-7qw.3, Phase 9 security review finding 4).
        let id = u16::try_from(self.pairs.len()).map_err(|_| {
            ImportError::Config(
                "schema declares more than 65536 distinct UNIQUE (label, property) \
                 pairs — the import tracker cannot index them"
                    .to_owned(),
            )
        })?;
        self.pairs.push((label.to_owned(), property.to_owned()));
        self.pair_ids
            .insert((label.to_owned(), property.to_owned()), id);
        Ok(id)
    }

    fn claim_id(&mut self, pair: u16, value: &Value, same: Vec<u8>) -> Result<u32, ImportError> {
        if let Some(id) = self.claim_ids.get(&(pair, same.clone())) {
            return Ok(*id);
        }
        // Three-way growth in lockstep: the id is minted from `owners.len()`
        // but later indexes `claim_keys` (violations), so desync would be
        // a wrong report or an index panic, not a type error.
        debug_assert_eq!(self.claim_keys.len(), self.owners.len());
        // Practically unreachable (memory exhausts first) — but the same
        // typed treatment as pair_id, not a panic (acetone-7qw.3).
        let id = u32::try_from(self.owners.len()).map_err(|_| {
            ImportError::Config(
                "more than u32::MAX distinct UNIQUE claims in one import".to_owned(),
            )
        })?;
        self.claim_ids.insert((pair, same.clone()), id);
        self.claim_keys.push((pair, same));
        self.shown.push(value.clone());
        self.owners.push(BTreeMap::new());
        Ok(id)
    }

    /// Register `(key, record)`'s unique-property claims, unclaiming
    /// whatever the key held before (replace semantics).
    fn claim(
        &mut self,
        labels: &BTreeMap<String, LabelDef>,
        key: &NodeKey,
        record: &NodeRecord,
        imported: bool,
    ) -> Result<(), GraphError> {
        let primary = labels.get(key.label());
        let encoded = key.encode()?;
        for claim in self.by_key.remove(&encoded).unwrap_or_default() {
            self.owners[claim as usize].remove(&encoded);
        }
        let mut held = Vec::new();
        for label in labels_borne(key, record) {
            for property in labels.get(label).map_or(&[][..], |def| def.unique()) {
                let Some(value) = node_value(key, record, primary, property) else {
                    continue;
                };
                let Some(same) = equality_key(value) else {
                    continue;
                };
                let pair = self.pair_id(label, property)?;
                let claim = self.claim_id(pair, value, same)?;
                self.owners[claim as usize].insert(encoded.clone(), imported);
                held.push(claim);
            }
        }
        if !held.is_empty() {
            self.by_key.insert(encoded, held);
        }
        Ok(())
    }

    /// Take account of one imported node. It replaces whatever the key held.
    fn record(
        &mut self,
        labels: &BTreeMap<String, LabelDef>,
        key: &NodeKey,
        record: &NodeRecord,
    ) -> Result<(), GraphError> {
        if labels.values().any(|def| !def.exists().is_empty()) {
            let primary = labels.get(key.label());
            let mut missing = Vec::new();
            for label in labels_borne(key, record) {
                for property in labels.get(label).map_or(&[][..], |def| def.exists()) {
                    if node_value(key, record, primary, property).is_none() {
                        missing.push((label.to_owned(), property.clone()));
                    }
                }
            }
            if missing.is_empty() {
                self.missing.remove(&key.encode()?);
            } else {
                self.missing.insert(key.encode()?, missing);
            }
        }
        if self.active {
            self.claim(labels, key, record, true)?;
        }
        Ok(())
    }

    /// The violations that the whole source leaves: required properties that
    /// imported nodes lack, in key order, then UNIQUE values with two or more
    /// owners *at least one of which is imported*, by label, property and
    /// value. A breach that was there before and that the source does not
    /// touch, or only shrinks, is not reported.
    fn violations(&self) -> Result<Vec<crate::constraints::ConstraintViolation>, GraphError> {
        let mut violations = Vec::new();
        for (encoded, properties) in &self.missing {
            let node = NodeKey::decode(encoded)?;
            for (label, property) in properties {
                violations.push(crate::constraints::ConstraintViolation::MissingRequired {
                    node: node.clone(),
                    label: label.clone(),
                    property: property.clone(),
                });
            }
        }
        // Claim ids follow the order of the source, so sort by what they mean.
        let mut breached: Vec<_> = self
            .claim_keys
            .iter()
            .zip(&self.shown)
            .zip(&self.owners)
            .filter(|(_, owners)| owners.len() > 1 && owners.values().any(|imported| *imported))
            .map(|(((pair, same), shown), owners)| {
                (&self.pairs[*pair as usize], &same[..], shown, owners)
            })
            .collect();
        breached.sort_unstable_by_key(|(pair, same, ..)| (*pair, *same));
        for ((label, property), _, value, owners) in breached {
            let nodes = owners
                .keys()
                .map(|encoded| NodeKey::decode(encoded))
                .collect::<Result<_, _>>()?;
            violations.push(crate::constraints::ConstraintViolation::Unique {
                label: label.clone(),
                property: property.clone(),
                value: value.clone(),
                nodes,
            });
        }
        Ok(violations)
    }
}

/// The label and relationship-type definitions of the current workspace,
/// indexed by name.
type SchemaMaps = (BTreeMap<String, LabelDef>, BTreeMap<String, RelTypeDef>);

/// Read the current workspace's label and relationship-type definitions.
fn schema_maps(repo: &Repository) -> Result<SchemaMaps, GraphError> {
    let snapshot = repo.workspace_snapshot()?;
    let mut labels = BTreeMap::new();
    let mut rtypes = BTreeMap::new();
    for entry in snapshot.schema_entries()? {
        match entry {
            SchemaEntry::Label { name, def } => {
                labels.insert(name, def);
            }
            SchemaEntry::RelType { name, def } => {
                rtypes.insert(name, def);
            }
            SchemaEntry::Index { .. } => {}
        }
    }
    Ok((labels, rtypes))
}

/// Give a node of a `KEY SURROGATE` label an `_id` if its source gave none
/// (spec §2, ADR-0124), and say whether it did. A null is none (ADR-0112).
fn mint_missing_id(def: &LabelDef, properties: &mut BTreeMap<String, Value>) -> bool {
    let supplied = properties
        .get(SURROGATE_KEY_PROPERTY)
        .is_some_and(|id| !matches!(id, Value::Null));
    if !def.is_surrogate() || supplied {
        return false;
    }
    properties.insert(
        SURROGATE_KEY_PROPERTY.to_owned(),
        Value::String(mint_surrogate_id()),
    );
    true
}

/// Refuse a label with no key where the import needs one that identifies nodes
/// (ADR-0133).
fn check_has_key(label: &str, def: &LabelDef) -> Result<(), ImportError> {
    if def.is_keyless() {
        return Err(ImportError::Mapping(format!(
            "label {} is declared with no key, so it cannot identify a node; import under the \
             label that does, with this one as a further label",
            acetone_model::display::format_label(label)
        )));
    }
    Ok(())
}

/// Split a node's property bag into `(NodeKey, NodeRecord)` using the label's
/// declared key tuple, coercing each property to its declared type: the one
/// that all the node's labels agree on, but in the key the primary label's, as
/// for the end of a relationship ([`endpoint_key`]; ADR-0130). Key properties
/// are excluded from the record (Invariant #3).
fn node_key_and_record(
    label: &str,
    secondary: Vec<String>,
    labels: &BTreeMap<String, LabelDef>,
    def: &LabelDef,
    properties: BTreeMap<String, Value>,
    at: &Locator<'_>,
) -> Result<(NodeKey, NodeRecord), GraphError> {
    if secondary.iter().any(String::is_empty) {
        return Err(at.record("a secondary label is the empty string"));
    }
    // As on the Cypher write path, the primary label is not a secondary one.
    let secondary: Vec<String> = secondary.into_iter().filter(|name| name != label).collect();
    let key_names = def.key();
    let declared = |property: &str| {
        if key_names.iter().any(|name| name == property) {
            return def.types().get(property).copied();
        }
        let others = secondary.iter().filter_map(|name| labels.get(name));
        LabelDef::agreed_type(std::iter::once(def).chain(others), property)
    };
    let by = |property: &str| {
        let types = |name: &str| {
            let def = if name == label {
                Some(def)
            } else {
                labels.get(name)
            };
            def.is_some_and(|def| def.types().contains_key(property))
        };
        let borne = std::iter::once(label).chain(secondary.iter().map(String::as_str));
        secondary_that(borne, types)
    };
    let properties = coerce_props(properties, declared, by, at)?;

    let mut key_values = Vec::with_capacity(key_names.len());
    for name in key_names {
        let value = properties.get(name).cloned().ok_or_else(|| {
            at.record(format!(
                "record for {label:?} is missing key property {name:?}"
            ))
        })?;
        check_key_value(&value, SourceField::Property(name), at)?;
        key_values.push(value);
    }
    // `NodeKey::new` rejects null/NaN/non-scalar keys (Invariant #3).
    let node_key = NodeKey::new(label.to_owned(), key_values).map_err(|e| at.record(e))?;

    let record_props = properties
        .into_iter()
        .filter(|(name, value)| {
            !matches!(value, Value::Null) && !key_names.iter().any(|k| k == name)
        })
        .collect();
    Ok((node_key, NodeRecord::new(secondary, record_props)))
}

/// Build an endpoint's `NodeKey`, coercing its key values to the endpoint
/// label's declared key-property types.
fn endpoint_key(
    endpoint: &EndpointRef,
    labels: &BTreeMap<String, LabelDef>,
    field: fn(usize) -> SourceField<'static>,
    at: &Locator<'_>,
) -> Result<NodeKey, GraphError> {
    let def = labels.get(&endpoint.label).ok_or_else(|| {
        ImportError::Mapping(format!(
            "no schema for endpoint label {:?}; declare it before importing",
            endpoint.label
        ))
    })?;
    check_has_key(&endpoint.label, def)?;
    let key_names = def.key();
    if endpoint.key.len() != key_names.len() {
        return Err(ImportError::Mapping(format!(
            "endpoint {:?} has {} key value(s) but its key tuple has {}",
            endpoint.label,
            endpoint.key.len(),
            key_names.len()
        ))
        .into());
    }
    let mut values = Vec::with_capacity(key_names.len());
    for (i, (name, value)) in key_names.iter().zip(endpoint.key.iter()).enumerate() {
        let value = at.coerce(value.clone(), def.types().get(name), field(i))?;
        check_key_value(&value, field(i), at)?;
        values.push(value);
    }
    NodeKey::new(endpoint.label.clone(), values).map_err(|e| at.record(e))
}

/// Refuse a value that no key may hold, naming its column. [`NodeKey::new`]
/// has the same rule but cannot tell which value broke it.
fn check_key_value(
    value: &Value,
    field: SourceField<'_>,
    at: &Locator<'_>,
) -> Result<(), GraphError> {
    NodeKey::new("k", vec![value.clone()])
        .map(drop)
        .map_err(|e| at.field(field, e))
}

/// An imported relationship's discriminator, held to the rule the Cypher
/// write path enforces (spec §2; acetone-d5is.13). A type that declares
/// discriminator property `P` needs a non-null value for every row, so
/// rows of one pair never collapse onto the default (`Null`) identity,
/// and `P` must not also arrive as an ordinary field, where a read would
/// shadow it with the key's value. A type that declares none (or is not
/// declared) takes no discriminator: parallel relationships MUST declare
/// one. The value is coerced to `P`'s declared property type, if any, and
/// must not be of a deferred type. An empty string is a value like any
/// other (as for a Cypher discriminator or a node key).
fn edge_discriminator(
    rtype: &str,
    def: Option<&RelTypeDef>,
    discriminator: Value,
    properties: &BTreeMap<String, Value>,
    at: &Locator<'_>,
) -> Result<Value, GraphError> {
    let Some(name) = def.and_then(|d| d.discriminator()) else {
        if matches!(discriminator, Value::Null) {
            return Ok(discriminator);
        }
        return Err(at.record(format!(
            "relationship type {rtype:?} declares no discriminator, so its \
             relationships cannot carry one (parallel relationships need a \
             declared discriminator; declare one with `schema apply`, or \
             import without --disc)"
        )));
    };
    if matches!(discriminator, Value::Null) {
        return Err(at.record(format!(
            "relationship type {rtype:?} declares discriminator property \
             {name:?}: every imported relationship must supply a non-null \
             value (name its source field with --disc)"
        )));
    }
    if properties.contains_key(name) {
        return Err(at.record(format!(
            "relationship type {rtype:?} declares discriminator property \
             {name:?}, which is also an ordinary field of the row: name that \
             field with --disc, or drop it"
        )));
    }
    let types = def.map(RelTypeDef::types);
    let value = at.coerce(
        discriminator,
        types.and_then(|t| t.get(name)),
        SourceField::Discriminator,
    )?;
    // The deferred types do not form relationship identity, as on the
    // Cypher path (acetone-7vw): a `date`-typed discriminator coerces a
    // CSV string into one, and a library extractor can supply one.
    let deferred = match value {
        Value::Bytes(_) => Some("bytes"),
        Value::Date(_) => Some("date"),
        Value::Time(_) => Some("time"),
        Value::DateTime(_) => Some("datetime"),
        Value::Duration(_) => Some("duration"),
        _ => None,
    };
    if let Some(type_name) = deferred {
        return Err(at.record(format!(
            "discriminator property {name:?} of relationship type {rtype:?} has a \
             {type_name} value, which cannot form relationship identity: \
             discriminators must be boolean, integer, float or string"
        )));
    }
    Ok(value)
}

/// Coerce every property that has a declared type; pass the rest through. A
/// refusal names the secondary label that the type is `by`.
fn coerce_props<'a>(
    properties: BTreeMap<String, Value>,
    declared: impl Fn(&str) -> Option<PropertyType>,
    by: impl Fn(&str) -> Option<&'a str>,
    at: &Locator<'_>,
) -> Result<BTreeMap<String, Value>, GraphError> {
    let mut out = BTreeMap::new();
    for (name, value) in properties {
        let coerced = match declared(&name) {
            Some(ty) => ty.coerce(value).map_err(|error| {
                let field = SourceField::Property(&name);
                match by(&name) {
                    Some(label) => {
                        let label = format_label(label);
                        at.field(field, format!("{error} (declared by its label {label})"))
                    }
                    None => at.field(field, error),
                }
            })?,
            None => value,
        };
        out.insert(name, coerced);
    }
    Ok(out)
}

/// A default commit message when the caller supplies none.
fn default_message(provenance: &Provenance, nodes: usize, edges: usize) -> String {
    format!(
        "Import {} node(s) and {} edge(s) from {} via {}",
        nodes, edges, provenance.source, provenance.extractor
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_65537th_unique_pair_is_a_typed_error_not_a_panic() {
        // acetone-7qw.3 (Phase 9 security review finding 4): a hostile or
        // corrupted schema exceeding the u16 pair-id space must refuse,
        // never panic a library consumer's process.
        let mut tracker = ConstraintTracker {
            pairs: Vec::new(),
            pair_ids: BTreeMap::new(),
            claim_ids: BTreeMap::new(),
            claim_keys: Vec::new(),
            shown: Vec::new(),
            owners: Vec::new(),
            by_key: BTreeMap::new(),
            missing: BTreeMap::new(),
            active: true,
        };
        for i in 0..65536u32 {
            tracker
                .pair_id(&format!("L{}", i / 256), &format!("p{}", i % 256))
                .expect("within the id space");
        }
        let err = tracker.pair_id("Overflow", "p").unwrap_err();
        assert!(
            err.to_string().contains("65536"),
            "typed refusal naming the bound: {err}"
        );
    }

    #[test]
    fn claim_keys_stays_congruent_with_claim_ids() {
        // The O(1) violation reconstruction (acetone-7qw.2) indexes
        // `claim_keys` by claim id; this pins the two structures growing in
        // lockstep at their single growth site, across re-interning of
        // existing claims and interleaved pairs.
        let mut tracker = ConstraintTracker {
            pairs: Vec::new(),
            pair_ids: BTreeMap::new(),
            claim_ids: BTreeMap::new(),
            claim_keys: Vec::new(),
            shown: Vec::new(),
            owners: Vec::new(),
            by_key: BTreeMap::new(),
            missing: BTreeMap::new(),
            active: true,
        };
        let pair_a = tracker.pair_id("Host", "serial").expect("pair");
        let pair_b = tracker.pair_id("Cert", "fingerprint").expect("pair");
        // Intern claims across both pairs, re-interning every other one.
        // `i / 2` puts the SAME value under both pairs, so the pair
        // component of the key is load-bearing: the two claims must get
        // distinct ids and distinct inverse entries (review minor 3).
        for i in 0..100u8 {
            let pair = if i % 2 == 0 { pair_a } else { pair_b };
            let id = tracker
                .claim_id(pair, &Value::Null, vec![i / 2])
                .expect("claim");
            let again = tracker
                .claim_id(pair, &Value::Null, vec![i / 2])
                .expect("claim");
            assert_eq!(id, again, "re-interning must return the same id");
        }
        assert_eq!(tracker.claim_ids.len(), tracker.claim_keys.len());
        assert_eq!(tracker.claim_keys.len(), tracker.owners.len());
        for (key, id) in &tracker.claim_ids {
            assert_eq!(
                &tracker.claim_keys[*id as usize], key,
                "claim_keys must be the exact inverse of claim_ids"
            );
        }
    }
}
