//! Argument grammar (spec §7). Parsing only — no acetone logic lives here; see
//! `commands.rs`. The manual's command reference is generated from this file:
//! after a change, run `ACETONE_BLESS=1 cargo test -p acetone-cli reference`.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// The role-group and git-relationship guide shown at the foot of
/// `acetone --help` (and `--help` in full). clap has no `help_heading` for
/// subcommands, so the grouping is carried here as free text rather than
/// inline on each variant.
const AFTER_HELP: &str = "\
Command groups:
  Everyday      init, attach, graph, status, commit, discard, log, blame, branch,
                tag, checkout, diff, report, merge, resolve
  Schema        declare-label, declare-rel-type, declare-index, reindex, schema
  Data & query  import, export, query, serve, shell
  Maintenance   fsck, gc, migrate
  Plumbing      put-node, get-node, put-edge, list-nodes, rekey, rename-rel-type

Relationship to git (an acetone version IS a git commit):
  Use acetone, not git   for every change to the graph, and to commit, merge,
                         check out or discard: git cannot see the workspace,
                         nor merge two graphs.
  Either works           log, branch, tag, diff. acetone's show the graph's
                         nodes and relationships and, co-tenant, keep to its
                         own refs; git's show commits and files.
  Git only (transport)   clone, fetch, push, remote: any git remote is backup and
                         transport. Not pull, which merges as git does: fetch,
                         then `acetone merge refs/remotes/origin/main`, or for a
                         co-tenant graph `refs/remotes/origin/acetone/<graph>/main`.";

#[derive(Debug, Parser)]
#[command(
    name = "acetone",
    version,
    about = "The acetone command-line workbench",
    after_help = AFTER_HELP,
    after_long_help = AFTER_HELP,
    // Unique command prefixes resolve (`acetone st` → status); ambiguous ones
    // (`acetone c`, `co`) error with the candidates. This makes bare prefixes
    // script-fragile: release/CI scripts and docs must use FULL command names
    // (verified: .github/workflows/*.yml and docs/RELEASING.md do).
    infer_subcommands = true,
    // Bare `acetone` prints help rather than a terse usage error.
    arg_required_else_help = true
)]
pub struct Cli {
    /// Path to the repository, or any subdirectory of it — the enclosing
    /// repository is discovered by walking up parents (like `git -C`).
    /// Ignored by `init` when it is given its own PATH argument.
    #[arg(long, global = true, default_value = ".")]
    pub repo: PathBuf,

    /// Which co-tenant graph to operate on, when the repository hosts more
    /// than one. Unnecessary for a standalone repository or one with a single
    /// graph — those are selected automatically; required only to
    /// disambiguate. `acetone graph list` shows the names.
    #[arg(long, global = true, value_name = "GRAPH")]
    pub graph: Option<String>,

    #[command(subcommand)]
    pub command: Command,
}

// Variants are declaration-ordered to match the command groups in AFTER_HELP:
// Everyday, then Schema, Data & query, Maintenance, and Plumbing. clap lists
// subcommands in declaration order, so this keeps `Commands:` grouped.
#[derive(Debug, Subcommand)]
pub enum Command {
    // ---- Everyday ----
    /// Create a new acetone repository.
    Init {
        /// Object format (hash function) for the new repository.
        #[arg(long, default_value = "sha1", value_parser = ["sha1", "sha256"])]
        object_format: String,
        /// Create the graph as a **co-tenant** of an existing git repository,
        /// on its own ref namespace (`refs/heads/acetone/<GRAPH>/*`) alongside
        /// the code, instead of a standalone repository. GRAPH names the graph.
        /// Refused where that graph's branches are here already, as in a
        /// clone: use `attach`.
        #[arg(long, value_name = "GRAPH")]
        co_tenant: Option<String>,
        /// Directory to create the repository in (default: --repo, or `.`).
        path: Option<PathBuf>,
    },
    /// Reattach a cloned co-tenant graph.
    ///
    /// A `git clone` does not transfer a co-tenant graph's local-only
    /// state (its marker, its HEAD pointer, local branches). `attach`
    /// recreates them from the remote-tracking refs, or adopts the local
    /// branches of a bare or mirror clone — idempotent, safe to re-run —
    /// so `clone` + `attach` is the whole dance. This is also the blessed
    /// alternative to running `init` in a clone. With several attachable
    /// graphs, pick one with the global `--graph` flag.
    Attach,
    /// Inspect the co-tenant graphs this repository hosts.
    Graph {
        #[command(subcommand)]
        action: GraphAction,
    },
    /// Show the current branch, head commit and workspace state.
    Status {
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Turn the workspace's staged changes into a commit.
    ///
    /// Refuses when the workspace has no changes since HEAD — including,
    /// on a brand new repository, an empty root commit — unless
    /// `--allow-empty` deliberately records one.
    Commit {
        /// Commit message.
        #[arg(short = 'm', long)]
        message: String,
        /// A `KEY=VALUE` commit trailer; may be repeated.
        #[arg(long = "trailer")]
        trailer: Vec<String>,
        /// Record a commit even when the workspace has no changes since
        /// HEAD (a marker commit), like `git commit --allow-empty`.
        #[arg(long)]
        allow_empty: bool,
        /// The commit's author, as `'Name <email>'`. Defaults to
        /// `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL` when both are set, else
        /// acetone's neutral identity. The committer is always acetone.
        #[arg(long, value_name = "AUTHOR")]
        author: Option<String>,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Discard the workspace's uncommitted changes.
    ///
    /// Resets the workspace to the checked-out commit (the empty graph on
    /// a branch with no commits yet). The workspace is shared, so this
    /// throws away every writer's staged changes, including a running
    /// daemon's. Refused while a merge is in progress: use
    /// `acetone merge --abort` to back out of a merge.
    Discard {
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Show commit history, newest first.
    ///
    /// By default follows the current branch's first-parent chain — the
    /// branch's own changelog, in which merged-in branch commits do not
    /// appear. `--all` covers the whole commit graph instead: every commit
    /// reachable from any branch, each exactly once, newest first in a
    /// deterministic topological order, with both parent hashes shown on
    /// merge commits.
    Log {
        /// Cover every branch (the whole commit graph), not just the
        /// current branch's first-parent chain; merge commits show their
        /// parent hashes.
        #[arg(long)]
        all: bool,
        /// One line per commit: the full hash and the subject, without
        /// trailers or (under `--all`) merge parents. The hash is in full
        /// because a shorter one can come to begin a second commit's too.
        #[arg(long, conflicts_with = "json")]
        oneline: bool,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Show which commits made a node what it is — "why is this fact
    /// here".
    ///
    /// Walks the current branch's first-parent chain and lists, newest
    /// first, every commit that introduced, changed or deleted the node,
    /// rendered as `log` renders: hash and subject, then any trailers
    /// (import provenance) indented beneath. A change merged in through a
    /// two-parent merge is attributed to the merge commit, as
    /// `git blame --first-parent` would.
    Blame {
        /// The node's primary label.
        label: String,
        /// The node's key, written as for `put-node`.
        key: String,
        /// One line per commit: the full hash and the subject, without
        /// trailers.
        #[arg(long, conflicts_with = "json")]
        oneline: bool,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// List branches, create one, or delete one.
    Branch {
        /// Name of a new branch to create. Omit to list existing branches.
        name: Option<String>,
        /// Where the new branch starts: a branch or tag short name, full ref
        /// name or commit hash, optionally with git ancestry suffixes
        /// (`main~1`, `HEAD^`) (default: the current head commit). The new
        /// branch is not checked out.
        refspec: Option<String>,
        /// Delete branch NAME instead. Only the ref goes at once: commits that
        /// nothing else reaches can still be read by hash until `acetone gc`
        /// deletes them, 14 days or more after a gc first finds them
        /// unreachable. Refuses a branch with such commits unless `--force` is
        /// given, and one that this or another worktree has checked out.
        #[arg(
            short = 'd',
            long = "delete",
            value_name = "NAME",
            conflicts_with_all = ["name", "refspec"]
        )]
        delete: Option<String>,
        /// With `--delete`, delete the branch even if that leaves commits that
        /// no other branch or tag reaches.
        #[arg(long, requires = "delete", conflicts_with_all = ["name", "refspec"])]
        force: bool,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// List tags, create one, or delete one.
    ///
    /// Tags are written to this graph's own namespace, so their short names
    /// resolve in `--at`/`AT` and `gc` and `migrate` manage them — in
    /// co-tenant mode a plain `git tag` would land in the code repository's
    /// namespace instead. Creation writes an annotated tag. Everything else
    /// git's tag porcelain offers (signing, verification, forced moves) is
    /// deliberately git's job, at the same namespaced path — see the manual.
    Tag {
        /// Name of a new tag to create. Omit to list existing tags.
        name: Option<String>,
        /// The commit to tag: a branch or tag short name, full ref name or
        /// commit hash, optionally with git ancestry suffixes (`main~1`,
        /// `HEAD^`) (default: the current head commit).
        refspec: Option<String>,
        /// The tag message (default: the tag name).
        #[arg(short = 'm', long = "message", requires = "name")]
        message: Option<String>,
        /// The tagger, as `'Name <email>'`. Defaults to
        /// `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL` (not `GIT_COMMITTER_*`)
        /// when both are set, else acetone's neutral identity.
        #[arg(long, value_name = "AUTHOR", requires = "name")]
        author: Option<String>,
        /// Delete tag NAME instead. Only the ref goes at once: a tagged commit
        /// that nothing else reaches can still be read by hash until `acetone
        /// gc` deletes it, 14 days or more after a gc first finds it
        /// unreachable.
        #[arg(
            short = 'd',
            long = "delete",
            value_name = "NAME",
            conflicts_with_all = ["name", "refspec", "message", "author"]
        )]
        delete: Option<String>,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Switch the checked-out branch.
    ///
    /// Refused while the workspace has uncommitted changes, and for a branch
    /// another worktree has checked out.
    Checkout {
        /// Branch to switch to.
        branch: String,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Show the graph-level difference between two versions.
    ///
    /// Compares two versions (branch or tag short names, full ref names or
    /// commit hashes, optionally with git ancestry suffixes such as
    /// `main~1` or `HEAD^`): the nodes and relationships added (`+`),
    /// removed (`-`) or modified (`~`) from `from` to `to`.
    Diff {
        /// The base version.
        from: String,
        /// The target version.
        to: String,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Produce a change report between two versions — the PR-style
    /// artefact.
    ///
    /// Where `diff` lists what changed, `report` says how: property-level
    /// before/after per node and relationship, commit metadata on both
    /// endpoints, and — while a merge is in progress — the workspace's
    /// conflicts with their three-way values. Renders as markdown by
    /// default (paste it into a review); `--json` emits the structured
    /// document a curation surface consumes. Each version is a branch or
    /// tag short name, full ref name or commit hash, optionally with git
    /// ancestry suffixes (`main~1`, `HEAD^`).
    Report {
        /// The base version.
        from: String,
        /// The target version.
        to: String,
        /// Emit the structured JSON document instead of markdown. The JSON
        /// shape is unstable pre-1.0 and may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Merge another version into the current branch.
    ///
    /// The workspace must be clean and a branch checked out; fast-forwards
    /// when possible, otherwise a clean three-way merge writes a two-parent
    /// merge commit. Conflicts — cell-level (a key edited incompatibly) or
    /// graph-level (a dangling edge or broken schema constraint) — enter a
    /// merge-in-progress state: resolve cell conflicts with `acetone resolve
    /// --all-ours|--all-theirs` or by a `SET` or `REMOVE` of each conflicted
    /// property, repair graph violations by editing the graph, then `acetone
    /// commit` to complete (it re-validates first). `merge --abort` discards
    /// the merge and restores the pre-merge branch tip. Exits 3 when the merge
    /// stops on conflicts.
    Merge {
        /// The version to merge in (a branch or tag short name, full ref
        /// name or commit hash, optionally with git ancestry suffixes such
        /// as `feature~1`). Omit only with `--abort`.
        #[arg(value_name = "REF", required_unless_present = "abort")]
        refspec: Option<String>,
        /// Commit message for the merge commit (default: `Merge <ref>`).
        #[arg(short = 'm', long)]
        message: Option<String>,
        /// The merge commit's author, as `'Name <email>'`. Defaults to
        /// `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL` when both are set, else
        /// acetone's neutral identity. A merge that stops on conflicts is
        /// completed by `commit`, which takes its own `--author`.
        #[arg(long, value_name = "AUTHOR")]
        author: Option<String>,
        /// Abandon a merge in progress, restoring the pre-merge branch tip.
        #[arg(long, conflicts_with_all = ["refspec", "message", "author"])]
        abort: bool,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Resolve a merge in progress by taking one whole side.
    ///
    /// Resolves the cell conflicts of a merge in progress by taking every
    /// conflicted value from one side, then `commit` to complete it. Cell
    /// conflicts only — graph-level violations (a dangling edge or constraint
    /// breach) are repaired by editing the graph, and `commit` re-validates
    /// before completing.
    Resolve {
        /// For every conflict, take the value on the branch the merge began on.
        #[arg(long = "all-ours")]
        all_ours: bool,
        /// Take the merged-in version's value for every conflict.
        #[arg(long = "all-theirs", conflicts_with = "all_ours")]
        all_theirs: bool,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },

    // ---- Schema ----
    /// Declare a label's key, property types and constraints (schema).
    ///
    /// Declares the ordered key property names that give nodes of this label
    /// their identity. Needed before a query, `import` or `put-node` can make
    /// a node of the label. With `--no-key`, declares a label that a node can
    /// bear beside the one that identifies it.
    #[command(group(clap::ArgGroup::new("identity").args(["key", "no_key"]).required(true)))]
    DeclareLabel {
        /// The label.
        label: String,
        /// A key property name; repeat for a composite key, in order.
        #[arg(long = "key")]
        key: Vec<String>,
        /// Declare a label with no key, which nodes bear beside another.
        #[arg(long = "no-key")]
        no_key: bool,
        /// Declare a property's type as `<property>:<type>`; repeat.
        ///
        /// Every property of the key needs one. Types: bool, int,
        /// float, string, bytes, date, time, datetime, duration, list. A
        /// declared type is enforced on write and checked against existing
        /// data at declare time. A query that looks a string up by equality
        /// uses an index only if the property's type is declared.
        #[arg(long = "type", value_name = "PROPERTY:TYPE")]
        r#type: Vec<String>,
        /// A property that must be present (existence constraint); repeat.
        #[arg(long = "require")]
        require: Vec<String>,
        /// A non-key property that must be unique across nodes of this
        /// label (UNIQUE constraint); repeat.
        #[arg(long = "unique")]
        unique: Vec<String>,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Declare a relationship type (schema).
    ///
    /// Needed before a query, `import` or `put-edge` can make a relationship of
    /// the type, unless that command is given `--autodeclare`.
    DeclareRelType {
        /// The relationship type.
        rtype: String,
        /// Declare a property's type as `<property>:<type>`; repeat.
        ///
        /// Types: bool, int, float, string, bytes, date, time, datetime,
        /// duration, list. A declared type is enforced on write and checked
        /// against existing relationships at declare time. A property that no
        /// type is declared for is allowed.
        #[arg(long = "type", value_name = "PROPERTY:TYPE")]
        r#type: Vec<String>,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Declare a property index over `(label, properties)`.
    ///
    /// The index is built from the current nodes, and every later write keeps
    /// it up to date; it speeds up equality lookups. Repeat `--property` for a
    /// **composite** index — its key is the ordered tuple of those property
    /// values. Indexes have no entry for a node whose value is null or NaN.
    DeclareIndex {
        /// The index name.
        name: String,
        /// The label. A node that bears it as a secondary label is indexed too.
        #[arg(short = 'l', long)]
        label: String,
        /// An indexed property; repeat, in order, for a composite index.
        #[arg(long = "property", required = true)]
        property: Vec<String>,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Rebuild every index and other derived map.
    ///
    /// Rebuilds the workspace's derived maps from their sources:
    /// every declared index and the map of secondary labels from the nodes, and
    /// the reverse edge map from the forward one. The list of labels with a node
    /// that contradicts a declared type or its key is made afresh too. A no-op when
    /// they are already right. Repairs any of them that `fsck` reports in the workspace; commit
    /// the result. Also anchors the workspace's chunks afresh, for one that `fsck`
    /// reports as not anchored. For any of these in a committed version, run
    /// `migrate`, which repairs them throughout history. Refused during a
    /// merge.
    Reindex {
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Show the declared schema — labels and keys, relationship types and indexes.
    ///
    /// Prints the repository's declared schema, grouped into labels (with their
    /// ordered key tuple and existence/unique constraints), relationship types,
    /// and property indexes. Read-only. `--at <ref>` inspects any version — a
    /// branch or tag short name, full ref name or commit hash, optionally
    /// with git ancestry suffixes (`main~1`, `HEAD^`) — without checking it
    /// out; with no `--at`, the current workspace's schema is
    /// shown.
    Schema {
        #[command(subcommand)]
        action: Option<SchemaAction>,
        /// Read the schema at a specific ref (branch, tag or commit hash,
        /// optionally with git ancestry suffixes such as `main~1` or `HEAD^`)
        /// instead of the current workspace state.
        #[arg(long)]
        at: Option<String>,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },

    // ---- Data & query ----
    /// Import a source file into the graph.
    ///
    /// Imports a source file, recording provenance trailers
    /// (`Acetone-Source`/`-Extractor`/`-Source-Hash`) and detecting a no-op
    /// when the source is unchanged. Node mode (`--label`) maps each
    /// row to a node; edge mode (`--edge`) maps each row to a relationship.
    /// Requires a clean workspace — declare and `commit` the target label's
    /// schema (and any relationship type) before importing.
    Import {
        /// The format of a source file. Not for a whole-graph export.
        #[arg(short = 'f', long, value_parser = ["csv", "json", "ndjson"])]
        format: Option<String>,
        /// Path to the source file, or to the directory of a whole-graph
        /// export (`export --out <dir>`), which says itself what it holds: it
        /// takes no mapping options, and its schema is declared too.
        source: PathBuf,
        /// Node mode: the primary label for every imported row. The label's
        /// declared key selects which fields form the node key.
        #[arg(short = 'l', long, conflicts_with = "edge")]
        label: Option<String>,
        /// Node mode: the field with the list of a node's other labels
        /// (optional). A node imported without it keeps none.
        #[arg(long, value_name = "FIELD", requires = "label")]
        labels: Option<String>,
        /// Edge mode: the relationship type for every imported row. Requires
        /// `--from` and `--to`.
        #[arg(long)]
        edge: Option<String>,
        /// Edge mode: the source endpoint, as `LABEL=field[,field...]` (the
        /// fields carry the endpoint's key, in key order).
        #[arg(long, requires = "edge")]
        from: Option<String>,
        /// Edge mode: the destination endpoint, as `LABEL=field[,field...]`.
        #[arg(long, requires = "edge")]
        to: Option<String>,
        /// Edge mode: the field carrying the discriminator (optional).
        #[arg(long, requires = "edge")]
        disc: Option<String>,
        /// Import onto this branch in isolation, leaving the current branch
        /// unchanged (created if absent, appended to if present).
        #[arg(long)]
        branch: Option<String>,
        /// Commit message (default synthesised from the source and counts).
        #[arg(short = 'm', long)]
        message: Option<String>,
        /// The import commit's author, as `'Name <email>'`. Defaults to
        /// `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL` when both are set, else
        /// acetone's neutral identity.
        #[arg(long, value_name = "AUTHOR")]
        author: Option<String>,
        /// How many rows to write to the store at a time. It does not change
        /// the result. CSV and NDJSON are read in such batches too; a JSON
        /// file is read whole.
        #[arg(long)]
        batch_size: Option<usize>,
        /// Declare a relationship type that the source uses and the schema
        /// lacks, in the import's own commit. Off by default: such a
        /// type fails the import.
        #[arg(long)]
        autodeclare: bool,
    },
    /// Export a graph version as per-label and per-type tables.
    ///
    /// Exports node tables per label and edge tables per type.
    /// The inverse of `import`: a whole-graph export in JSON or NDJSON,
    /// imported into a fresh repo, reproduces identical map roots.
    Export {
        /// Output format.
        #[arg(short = 'f', long, value_parser = ["csv", "json", "ndjson"])]
        format: String,
        /// Export only this label's nodes.
        #[arg(short = 'l', long, conflicts_with = "edge")]
        label: Option<String>,
        /// Export only this relationship type's edges.
        #[arg(long)]
        edge: Option<String>,
        /// Output file (single table) or, with neither `--label` nor `--edge`,
        /// the directory to write one table per label and type into, as
        /// `nodes/<label>` and `relationships/<type>`, with the schema and a
        /// list of the tables in `acetone-export.json`: `import <dir>` reads
        /// them all back. A single table with no `--out` goes to stdout.
        #[arg(short = 'o', long)]
        out: Option<PathBuf>,
        /// With `--format csv`, write a file for a spreadsheet: text that
        /// would run as a formula (it starts with `=`, `+`, `-` or `@`) gets a
        /// leading apostrophe. Open it with the comma as the only separator:
        /// at another, such as `;`, text can still split into a formula. Such
        /// a file does not import back exactly.
        #[arg(long)]
        spreadsheet: bool,
    },
    /// Run an openCypher query, read or write, against the graph.
    ///
    /// A write changes the workspace; `acetone commit` records it.
    #[command(visible_alias = "cypher")]
    Query {
        /// The query text.
        cypher: String,
        /// Read at a specific ref (branch, tag or commit hash, optionally
        /// with git ancestry suffixes such as `main~1` or `HEAD^`) instead
        /// of the current workspace state — whole-query time travel.
        #[arg(long)]
        at: Option<String>,
        /// Output format.
        #[arg(short = 'f', long, default_value = "table", value_parser = ["table", "json", "csv"])]
        format: String,
        /// Bind a query parameter (repeatable): `--param KEY=VALUE`, where
        /// VALUE is a Cypher literal — a number, quoted string, true/false,
        /// null, or a list/map of literals. Quote strings through the shell:
        /// `--param 'name="billing"'`. The query reads it as `$KEY`.
        #[arg(long = "param", value_name = "KEY=VALUE")]
        param: Vec<String>,
        /// Wall-clock budget in seconds (0 disables). A query that runs over it
        /// fails, and a write it cuts off changes nothing. The limits on work
        /// and memory apply either way.
        #[arg(long, value_name = "SECONDS", default_value_t = 60)]
        timeout: u64,
        /// Declare a relationship type that a CREATE or MERGE uses and the
        /// schema lacks, in the same transaction as the data. Off by default;
        /// a read never declares a type.
        #[arg(long)]
        autodeclare: bool,
    },
    /// Serve this repository to other programs over a local unix socket.
    ///
    /// The daemon answers length-prefixed JSON frames. Verbs: query (read and
    /// write, streamed rows), status, schema, schema-apply, import, commit,
    /// discard, branch, checkout, merge, resolve, report, export and fsck. The
    /// socket is created with mode 0600, and that is the only access control:
    /// the daemon trusts whoever can connect. SIGTERM lets requests in progress
    /// finish, then stops it.
    Serve {
        /// Socket path to create. A dead daemon's leftover socket there is
        /// replaced; anything else is refused.
        #[arg(long, conflicts_with = "stdio")]
        socket: Option<PathBuf>,
        /// Speak the frame protocol over stdin/stdout instead of a socket
        /// (the LSP child-process pattern): the host spawns the daemon and
        /// owns the pipe; stdout carries nothing but frames; closing stdin
        /// is the graceful shutdown.
        #[arg(long)]
        stdio: bool,
        /// Maximum concurrently executing queries (per-query budgets
        /// still apply to each; this bounds their sum).
        #[arg(long, default_value_t = 4)]
        max_concurrent: usize,
        /// Per-query wall-clock budget in seconds (0 disables).
        #[arg(long, value_name = "SECONDS", default_value_t = 60)]
        timeout: u64,
    },
    /// Start an interactive Cypher shell (readline REPL).
    ///
    /// Enter queries — read or write — to run them against the current
    /// workspace state; a write changes the workspace (commit it with `:commit`
    /// or `acetone commit`). `:help` lists the shell's own commands.
    Shell {
        /// Wall-clock budget per query in seconds (0 disables), as for
        /// `acetone query --timeout`.
        #[arg(long, value_name = "SECONDS", default_value_t = 60)]
        timeout: u64,
    },

    // ---- Maintenance ----
    /// Verify repository integrity.
    ///
    /// Checks manifest decode, chunk reachability and prolly-tree structure
    /// for every version reachable from branches, tags and the workspace and
    /// detached `HEAD` of every worktree, whichever one it runs in; that each
    /// workspace's record of the commit it started from can be read; that
    /// the reverse edge map, every index and the map of secondary labels are
    /// exactly what the edges and nodes imply, and that the list of labels with
    /// a node that contradicts a declared type or its key is right (`reindex`
    /// repairs the workspace, `migrate` the commits); and that the node, edge, reverse
    /// edge and index maps are stored in canonical form. Breaches of a
    /// declared constraint are advisories. Exits 4 when any error-severity
    /// finding exists.
    Fsck {
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Consolidate the object store into a packfile.
    ///
    /// Packs the object store into a self-contained packfile: delta rewritten
    /// chunks against their predecessors and prune the loose copies and
    /// earlier packs it replaces. Every object still in use is preserved
    /// exactly. An object of acetone's that nothing reaches is deleted once a
    /// run has seen it unreachable and the grace period has passed. Run
    /// periodically after churn to reclaim space.
    Gc {
        /// Days to keep an unreachable object after a run first sees it.
        ///
        /// 0 deletes unreachable objects at once: use it only while nothing
        /// else reads or writes the repository.
        #[arg(long, value_name = "DAYS", default_value_t = 14)]
        grace_days: u32,
        /// Delete no unreachable objects.
        #[arg(long, conflicts_with = "grace_days")]
        keep_unreachable: bool,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Rewrite all history under new chunk parameters.
    ///
    /// Produces new hashes. Re-encodes every version in the current storage
    /// format, version 2, and rebuilds the commit graph, preserving each
    /// commit's message, author and committer (identity and timestamp). Older
    /// commits are read as they are, so there is no need to run this after an
    /// upgrade. Requires a clean, non-merging workspace, which it resets to
    /// the rewritten head, and no other worktree with a workspace. The
    /// branches and tags it moves are kept under
    /// `refs/acetone/migrate-backups/`. Each chunk-parameter flag defaults to
    /// the repo's current value, so a no-flag `migrate` re-chunks under the
    /// same parameters (a repair: hashes come out unchanged by
    /// history-independence, except where a commit or one before it is in an
    /// earlier storage format, a map was not stored in canonical form, a
    /// derived map was wrong, or a commit did not anchor all its chunks);
    /// override a subset to re-chunk.
    Migrate {
        /// Target minimum chunk size in bytes (default: the repo's current value).
        #[arg(long)]
        min_bytes: Option<u32>,
        /// Target rolling-hash mask bits, mean chunk size ≈ 2^mask_bits (default: the repo's current value).
        #[arg(long)]
        mask_bits: Option<u32>,
        /// Target maximum chunk size in bytes (default: the repo's current value).
        #[arg(long)]
        max_bytes: Option<u32>,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },

    // ---- Plumbing ----
    /// Insert or replace a node (plumbing).
    PutNode {
        /// Primary label; it must be declared.
        label: String,
        /// The key: a Cypher literal, so text is in quotes: `7`, `'"web1"'`.
        /// For a key of several properties, a list with a value for each:
        /// `'["a", 1]'`.
        /// A value is then read as the type the schema declares, if it does.
        key: String,
        /// A `KEY=VALUE` non-key property, whose VALUE is a literal too
        /// (`'os="linux"'`); null leaves it out. May be repeated.
        #[arg(long = "prop")]
        prop: Vec<String>,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Look up a node by label and key.
    GetNode {
        /// Primary label.
        label: String,
        /// The node's key, written as for `put-node`.
        key: String,
        /// Emit machine-readable JSON (the node object, or `null` on a miss
        /// with a non-zero exit). The JSON shape is unstable pre-1.0 and may
        /// change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Insert or replace an edge with no properties (plumbing).
    PutEdge {
        /// Source node's primary label.
        src_label: String,
        /// Source node's key, written as for `put-node`.
        src_key: String,
        /// Relationship type; it must be declared.
        rtype: String,
        /// Destination node's primary label.
        dst_label: String,
        /// Destination node's key, written as for `put-node`.
        dst_key: String,
        /// The value of the discriminator, for a relationship type that
        /// declares one, a literal as for a key. Such a type needs it, and
        /// any other type refuses it.
        #[arg(long, value_name = "VALUE", allow_hyphen_values = true)]
        disc: Option<String>,
        /// Declare the relationship type too, if the schema lacks it. Off by
        /// default.
        #[arg(long)]
        autodeclare: bool,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// List nodes, in key order.
    ListNodes {
        /// Restrict to one primary label.
        #[arg(short = 'l', long)]
        label: Option<String>,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Change a node's key.
    ///
    /// Makes one commit, in which the node of the old key is deleted and one
    /// with the new key and the same properties created; incident edges are
    /// rewritten onto the new key. `SET` cannot change a key. Refused while
    /// the workspace has uncommitted changes or a merge is in progress.
    Rekey {
        /// The node's primary label.
        label: String,
        /// The current key, written as for `put-node`.
        old_key: String,
        /// The new key.
        new_key: String,
        /// Commit message.
        #[arg(short = 'm', long)]
        message: String,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
    /// Rename a relationship type.
    ///
    /// Heals the near-duplicate types that autodeclare accumulates. Rewrites
    /// every edge of OLD to NEW in one commit and moves its schema
    /// declaration. If NEW already exists, edges that would collide onto an
    /// identical key are refused unless `--merge` is given (which unions their
    /// properties, still refusing a property the two edges disagree on).
    /// Refused while the workspace has uncommitted changes or a merge is in
    /// progress.
    RenameRelType {
        /// The current relationship type.
        old: String,
        /// The new relationship type.
        new: String,
        /// Merge colliding edges into the existing target type instead of
        /// refusing.
        #[arg(long)]
        merge: bool,
        /// Commit message.
        #[arg(short = 'm', long, default_value = "rename relationship type")]
        message: String,
        /// Emit machine-readable JSON. The JSON shape is unstable pre-1.0 and
        /// may change at any minor release.
        #[arg(long)]
        json: bool,
    },
}

impl Command {
    /// Whether the command was asked for JSON, so that a failure is told in
    /// JSON too.
    pub fn json(&self) -> bool {
        match self {
            Command::Status { json }
            | Command::Commit { json, .. }
            | Command::Discard { json }
            | Command::Log { json, .. }
            | Command::Blame { json, .. }
            | Command::Branch { json, .. }
            | Command::Tag { json, .. }
            | Command::Checkout { json, .. }
            | Command::Diff { json, .. }
            | Command::Report { json, .. }
            | Command::Merge { json, .. }
            | Command::Resolve { json, .. }
            | Command::DeclareLabel { json, .. }
            | Command::DeclareRelType { json, .. }
            | Command::DeclareIndex { json, .. }
            | Command::Reindex { json }
            | Command::Schema { json, .. }
            | Command::Graph {
                action: GraphAction::List { json },
            }
            | Command::Fsck { json }
            | Command::Gc { json, .. }
            | Command::Migrate { json, .. }
            | Command::PutNode { json, .. }
            | Command::GetNode { json, .. }
            | Command::PutEdge { json, .. }
            | Command::ListNodes { json, .. }
            | Command::Rekey { json, .. }
            | Command::RenameRelType { json, .. } => *json,
            Command::Init { .. }
            | Command::Attach
            | Command::Import { .. }
            | Command::Export { .. }
            | Command::Query { .. }
            | Command::Serve { .. }
            | Command::Shell { .. } => false,
        }
    }
}

/// Actions on the schema beyond printing it.
#[derive(clap::Subcommand, Debug)]
pub enum GraphAction {
    /// List the co-tenant graph names this repository hosts, one per line
    /// (sorted). Empty for a standalone repository or one with no graph.
    List {
        /// Emit a JSON array of names instead of one per line.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum SchemaAction {
    /// Apply a declarative schema document (the `schema --json` shape).
    ///
    /// Diffs it against the current schema, stages additions and changes in one
    /// transaction, and refuses the whole document if any change fails the
    /// declare-time checks. Entries in the repository but absent from the
    /// document are left untouched — `apply` never removes.
    Apply {
        /// Path to the JSON document (`-` reads stdin).
        file: String,
        /// Print the plan without applying anything.
        #[arg(long)]
        dry_run: bool,
    },
}
