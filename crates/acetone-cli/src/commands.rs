//! One function per subcommand: call into `acetone-graph`, format output.
//! No graph logic lives here (CLAUDE.md: the CLI is a thin client).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use acetone_core::graph::fsck::{Finding, MapId, Origin};
use acetone_core::graph::merge::{ConflictMap, MergeConflict, MergeOutcome};
use acetone_core::graph::{GraphError, InitOptions, Repository};
use acetone_core::model::Value;
use acetone_core::model::graph_keys::{EdgeKey, NodeKey};
use acetone_core::model::records::{EdgeRecord, NodeRecord};
use acetone_core::store::{ConsolidateOptions, ObjectFormat, StoreError};
use anyhow::{Context, Result, bail};

use crate::cli::Command;
use crate::documents;
use crate::failure::{Exit, Failure};
use crate::json::{emit_json, key_tuple_to_json, value_to_json};
use crate::value::{
    format_label, format_value, parse_kv, read_literal, sanitise_identifier, sanitise_line,
};

use crate::output::{errln, outln};

use serde_json::{Value as Json, json};

/// Dispatch one parsed command.
pub fn run(repo_path: &Path, graph: Option<&str>, command: Command) -> Result<()> {
    match command {
        Command::Init {
            object_format,
            co_tenant,
            path,
        } => init(repo_path, &object_format, co_tenant.as_deref(), path),
        Command::Attach => attach(repo_path, graph),
        Command::Status { json } => status(repo_path, graph, json),
        Command::Discard { json } => discard(repo_path, graph, json),
        Command::Commit {
            message,
            trailer,
            allow_empty,
            author,
            json,
        } => commit(
            repo_path,
            graph,
            &message,
            &trailer,
            allow_empty,
            author.as_deref(),
            json,
        ),
        Command::Log { all, oneline, json } => log(repo_path, graph, all, oneline, json),
        Command::Blame {
            label,
            key,
            oneline,
            json,
        } => blame(repo_path, graph, &label, &key, oneline, json),
        Command::Branch {
            name,
            refspec,
            delete,
            force,
            json,
        } => branch(
            repo_path,
            graph,
            name.as_deref(),
            refspec.as_deref(),
            delete.as_deref().map(|name| (name, force)),
            json,
        ),
        Command::Tag {
            name,
            refspec,
            message,
            author,
            delete,
            json,
        } => tag(
            repo_path,
            graph,
            name.as_deref(),
            refspec.as_deref(),
            message.as_deref(),
            author.as_deref(),
            delete.as_deref(),
            json,
        ),
        Command::Checkout { branch: name, json } => checkout(repo_path, graph, &name, json),
        Command::Merge {
            refspec,
            message,
            author,
            abort,
            json,
        } => merge(
            repo_path,
            graph,
            refspec.as_deref(),
            message.as_deref(),
            author.as_deref(),
            abort,
            json,
        ),
        Command::Resolve {
            all_ours,
            all_theirs,
            json,
        } => resolve(repo_path, graph, all_ours, all_theirs, json),
        Command::DeclareLabel {
            label,
            key,
            r#type,
            require,
            unique,
            json,
        } => {
            let flags = LabelFlags {
                key: &key,
                types: &r#type,
                require: &require,
                unique: &unique,
            };
            declare_label(repo_path, graph, &label, flags, json)
        }
        Command::DeclareRelType {
            rtype,
            r#type,
            json,
        } => declare_rel_type(repo_path, graph, &rtype, &r#type, json),
        Command::DeclareIndex {
            name,
            label,
            property,
            json,
        } => declare_index(repo_path, graph, &name, &label, &property, json),
        Command::Reindex { json } => reindex(repo_path, graph, json),
        Command::Schema { action, at, json } => match action {
            Some(crate::cli::SchemaAction::Apply { file, dry_run }) => {
                // The export flags would otherwise be silently ignored
                // (PR #246 review minor 5) — `--at` especially reads as
                // "diff against that ref", which apply does not do.
                if at.is_some() || json {
                    bail!("--at/--json apply to `schema` (export), not `schema apply`");
                }
                schema_apply(repo_path, graph, &file, dry_run)
            }
            None => schema(repo_path, graph, at.as_deref(), json),
        },
        Command::Graph { action } => match action {
            crate::cli::GraphAction::List { json } => graph_list(repo_path, json),
        },
        Command::Migrate {
            min_bytes,
            mask_bits,
            max_bytes,
            json,
        } => migrate(repo_path, graph, min_bytes, mask_bits, max_bytes, json),
        Command::Export {
            format,
            label,
            edge,
            out,
            spreadsheet,
        } => crate::export::run(
            repo_path,
            graph,
            &format,
            label.as_deref(),
            edge.as_deref(),
            out.as_deref(),
            spreadsheet,
        ),
        Command::PutNode {
            label,
            key,
            prop,
            json,
        } => put_node(repo_path, graph, &label, &key, &prop, json),
        Command::Rekey {
            label,
            old_key,
            new_key,
            message,
            json,
        } => rekey(repo_path, graph, &label, &old_key, &new_key, &message, json),
        Command::RenameRelType {
            old,
            new,
            merge,
            message,
            json,
        } => rename_rel_type(repo_path, graph, &old, &new, merge, &message, json),
        Command::Diff { from, to, json } => diff(repo_path, graph, &from, &to, json),
        Command::Report { from, to, json } => report(repo_path, graph, &from, &to, json),
        Command::GetNode { label, key, json } => get_node(repo_path, graph, &label, &key, json),
        Command::PutEdge {
            src_label,
            src_key,
            rtype,
            dst_label,
            dst_key,
            disc,
            autodeclare,
            json,
        } => put_edge(
            &open(repo_path, graph)?,
            (&src_label, &src_key),
            &rtype,
            (&dst_label, &dst_key),
            disc.as_deref(),
            autodeclare,
            json,
        ),
        Command::ListNodes { label, json } => list_nodes(repo_path, graph, label.as_deref(), json),
        Command::Query {
            cypher,
            at,
            format,
            param,
            timeout,
            autodeclare,
        } => {
            let format = crate::query::Format::parse(&format)?;
            crate::query::run(
                repo_path,
                graph,
                &cypher,
                at.as_deref(),
                format,
                &param,
                timeout,
                autodeclare,
            )
        }
        Command::Serve {
            socket,
            stdio,
            max_concurrent,
            timeout,
        } => {
            let target = crate::serve::Target {
                repo_path: repo_path.to_path_buf(),
                graph: graph.map(str::to_owned),
            };
            match (socket, stdio) {
                (Some(socket), false) => {
                    crate::serve::serve(target, &socket, max_concurrent, timeout)
                }
                (None, true) => crate::serve::serve_stdio(&target, max_concurrent, timeout),
                // `--socket` + `--stdio` is refused by clap (conflicts_with).
                (None, false) => bail!("serve needs a transport: --socket <path> or --stdio"),
                (Some(_), true) => unreachable!("clap refuses --socket with --stdio"),
            }
        }
        Command::Shell { timeout } => crate::query::shell(repo_path, graph, timeout),
        Command::Fsck { json } => fsck(repo_path, graph, json),
        Command::Gc {
            grace_days,
            keep_unreachable,
            json,
        } => gc(
            repo_path,
            graph,
            (!keep_unreachable).then_some(grace_days),
            json,
        ),
        Command::Import {
            format,
            source,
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
        } => crate::import::run(
            repo_path,
            graph,
            format.as_deref(),
            &source,
            label.as_deref(),
            edge.as_deref(),
            from.as_deref(),
            to.as_deref(),
            disc.as_deref(),
            labels.as_deref(),
            branch.as_deref(),
            message.as_deref(),
            author.as_deref(),
            batch_size,
            autodeclare,
        ),
    }
}

fn graph_list(repo_path: &Path, json: bool) -> Result<()> {
    let names = Repository::list_graphs(repo_path)
        .map_err(|e| not_opened(e, repo_path, "listing graphs"))?;
    if json {
        emit_json(&Json::Array(names.into_iter().map(Json::String).collect()));
    } else {
        for name in &names {
            // Graph names are validated ref components, but sanitise at the
            // terminal boundary like every other repository-controlled string.
            outln!("{}", sanitise_line(name));
        }
    }
    Ok(())
}

/// `finding` with the characters escaped that would hide in the names of its
/// ref and its index, as every other name on the terminal has them.
fn with_visible_names(finding: &Finding) -> Finding {
    let mut finding = finding.clone();
    match &mut finding.origin {
        Origin::Workspace { reference }
        | Origin::Commit { reference, .. }
        | Origin::Ref { reference } => *reference = sanitise_identifier(reference),
        Origin::File { path } => *path = sanitise_identifier(&path.display().to_string()).into(),
    }
    if let Some(MapId::Index(name)) = &mut finding.map {
        *name = sanitise_identifier(name);
    }
    finding
}

fn fsck(repo_path: &Path, graph: Option<&str>, json: bool) -> Result<()> {
    // Open only the store (not a full Repository): fsck must run even when the
    // default workspace manifest is damaged — precisely when it is needed
    // (acetone-zhp). `Repository::open` would fail-fast decoding that manifest.
    // `--graph` scopes the check to one graph of a multi-graph repo.
    let report = acetone_core::graph::fsck::check_path_graph(repo_path, graph)
        .map_err(|e| not_opened(e, repo_path, "checking repository"))?;
    if json {
        let mut document = documents::fsck(&report);
        document["findings"] = report.findings.iter().map(Finding::to_string).collect();
        emit_json(&document);
        if report.has_errors() {
            return Err(damaged(Failure::after_result));
        }
        return Ok(());
    }
    for finding in &report.findings {
        // Findings embed repository-controlled text (index names, ref
        // names, decode-error detail): sanitise at the terminal boundary.
        outln!(
            "{}",
            sanitise_line(&with_visible_names(finding).to_string())
        );
    }
    if report.is_clean() {
        outln!("fsck: clean");
    } else {
        outln!(
            "fsck: {} error(s), {} advisory(ies)",
            report.error_count(),
            report.advisory_count()
        );
    }
    if report.has_errors() {
        return Err(damaged(Failure::new));
    }
    Ok(())
}

/// The failure of an `fsck` that found errors.
fn damaged(failure: fn(Exit, &'static str) -> Failure) -> anyhow::Error {
    failure(Exit::Damaged, "repository has integrity errors").into()
}

fn init(
    repo_path: &Path,
    object_format: &str,
    co_tenant: Option<&str>,
    path: Option<PathBuf>,
) -> Result<()> {
    let target = path.unwrap_or_else(|| repo_path.to_owned());
    let object_format = match object_format {
        "sha1" => ObjectFormat::Sha1,
        "sha256" => ObjectFormat::Sha256,
        // Unreachable: clap's value_parser restricts the flag to these two.
        other => bail!("unsupported object format {other:?}"),
    };
    let nondefault_format = !matches!(object_format, ObjectFormat::Sha1);
    let mut options = InitOptions::default();
    options.object_format = object_format;
    if let Some(graph) = co_tenant {
        // Co-tenant mode (ADR-0050): the graph lives inside an existing git
        // repository, on its own ref namespace, alongside the code. The object
        // format follows the host repository, so `--object-format` does not
        // apply here — warn if the user explicitly asked for a non-default one.
        if nondefault_format {
            errln!(
                "note: --object-format is ignored with --co-tenant; the graph shares the host repository's object format"
            );
        }
        Repository::init_co_tenant(&target, graph, options).with_context(|| {
            format!(
                "initialising co-tenant graph {graph:?} in the repository at {}",
                target.display()
            )
        })?;
        outln!(
            "Initialized co-tenant acetone graph {graph:?} in {} \
             (branches under refs/heads/acetone/{graph}/)",
            target.display()
        );
    } else {
        Repository::init(&target, options)
            .with_context(|| format!("initialising repository at {}", target.display()))?;
        outln!(
            "Initialized empty acetone repository in {}",
            target.display()
        );
    }
    Ok(())
}

/// Open the repository, selecting a co-tenant graph when `graph` is given
/// (the global `--graph` flag, acetone-j6ui). Without it, a standalone or
/// single-graph repository opens automatically; a repository hosting
/// several graphs returns [`GraphError::MultipleGraphs`] naming them, so
/// the user learns to pass `--graph`.
pub(crate) fn open(repo_path: &Path, graph: Option<&str>) -> Result<Repository> {
    match graph {
        Some(name) => Repository::open_graph(repo_path, name)
            .map_err(|e| not_opened(e, repo_path, &format!("opening graph {name:?}"))),
        None => {
            Repository::open(repo_path).map_err(|e| not_opened(e, repo_path, "opening repository"))
        }
    }
}

/// Why `doing` failed, naming `path` once: the error of a directory with no
/// repository names it, and so does the store's for a path that is no
/// directory.
fn not_opened(error: GraphError, path: &Path, doing: &str) -> anyhow::Error {
    let at = format!("{doing} at {}", path.display());
    match std::fs::metadata(path) {
        Err(why) => anyhow::Error::new(why).context(at),
        Ok(found) if !found.is_dir() => anyhow::anyhow!("not a directory").context(at),
        Ok(_) if matches!(error, GraphError::Store(StoreError::NotARepository { .. })) => {
            anyhow::Error::new(error).context(doing.to_owned())
        }
        Ok(_) => anyhow::Error::new(error).context(at),
    }
}

/// The workspace facts `status` reports, gathered once and rendered by the
/// CLI text path, the CLI `--json` path and the daemon's `status` verb — so
/// socket/CLI parity is structural, not maintained by hand (acetone-sye1).
pub(crate) struct StatusFacts {
    /// Short branch name; `None` when detached.
    pub branch: Option<String>,
    pub head: Option<String>,
    pub dirty: bool,
    /// The commit the workspace is at, unchanged, when it is not `head`: an
    /// interrupted checkout or merge, or a branch moved by something else.
    pub workspace_commit: Option<String>,
    /// While a merge is in progress: how many conflicts remain, and whether
    /// any is a graph-level violation (which resolves by editing the graph,
    /// not by picking a side).
    pub merge: Option<(usize, bool)>,
    pub nodes: usize,
    pub edges: usize,
    pub schema_entries: usize,
}

impl StatusFacts {
    pub(crate) fn gather(repo: &Repository) -> Result<Self, acetone_core::graph::GraphError> {
        let branch = repo.current_branch()?.map(|full| {
            repo.namespace()
                .branch_name(&full)
                .unwrap_or(&full)
                .to_owned()
        });
        let head = repo.head_commit()?.map(|h| h.to_hex());
        let dirty = repo.is_dirty()?;
        let workspace_commit = repo.workspace_commit()?.map(|h| h.to_hex());
        // Graph violations are re-derived live (ADR-0058), so a violation
        // left by a resolution shows up here too.
        let merge = if repo.merge_head()?.is_some() {
            let conflicts = repo.conflicts()?;
            let has_graph = conflicts.iter().any(|c| {
                matches!(
                    c,
                    acetone_core::graph::conflicts::WorkspaceConflict::Graph(_)
                )
            });
            Some((conflicts.len(), has_graph))
        } else {
            None
        };
        // Streaming counts (security review LOW-2): no record decode, no Vec
        // materialisation — status stays cheap on a large graph.
        let snapshot = repo.workspace_snapshot()?;
        Ok(StatusFacts {
            branch,
            head,
            dirty,
            workspace_commit,
            merge,
            nodes: snapshot.node_count()?,
            edges: snapshot.edge_count()?,
            schema_entries: snapshot.schema_entry_count()?,
        })
    }

    /// The one JSON document both machine surfaces emit: `status --json`
    /// prints it and the daemon's `status` verb returns it as the `ok` body.
    pub(crate) fn to_json(&self) -> Json {
        let merge = self
            .merge
            .map(|(remaining, _)| json!({ "in_progress": true, "conflicts_remaining": remaining }))
            .unwrap_or(Json::Null);
        json!({
            "branch": self.branch,
            "head": self.head,
            "workspace": if self.dirty { "dirty" } else { "clean" },
            "workspace_commit": self.workspace_commit,
            "nodes": self.nodes,
            "edges": self.edges,
            "schema_entries": self.schema_entries,
            "merge": merge,
        })
    }
}

/// `acetone attach` (acetone-gufe): reattach a cloned co-tenant graph and
/// narrate exactly what was created — nothing, on an idempotent re-run.
fn attach(repo_path: &Path, graph: Option<&str>) -> Result<()> {
    let outcome = Repository::attach_co_tenant(repo_path, graph)
        .map_err(|e| not_opened(e, repo_path, "attaching a co-tenant graph"))?;
    let name = sanitise_identifier(&outcome.graph);
    if !outcome.marker_written && !outcome.head_set && outcome.branches_created.is_empty() {
        outln!("graph {name} is already attached (nothing to do)");
        return Ok(());
    }
    for branch in &outcome.branches_created {
        outln!("created branch {}", sanitise_identifier(branch));
    }
    if outcome.marker_written {
        outln!("wrote the graph marker");
    }
    if outcome.head_set {
        outln!("set the graph HEAD");
    }
    match &outcome.remote {
        Some(remote) => outln!(
            "attached graph {name} (from {})",
            sanitise_identifier(remote)
        ),
        None => outln!("attached graph {name}"),
    }
    Ok(())
}

pub(crate) fn status(repo_path: &Path, graph: Option<&str>, json: bool) -> Result<()> {
    let repo = open(repo_path, graph)?;
    let facts = StatusFacts::gather(&repo)?;
    let StatusFacts {
        ref branch,
        ref head,
        dirty,
        ref workspace_commit,
        merge,
        nodes,
        edges,
        schema_entries,
    } = facts;
    let (merge_remaining, merge_has_graph) = match merge {
        Some((remaining, has_graph)) => (Some(remaining), has_graph),
        None => (None, false),
    };

    if json {
        emit_json(&facts.to_json());
        return Ok(());
    }

    match &branch {
        // Branch names are repository-controlled (a hostile clone's refs) and
        // ref validation permits multibyte bidi and zero-width characters, so
        // sanitise to the identifier bar before the terminal — as the shell
        // prompt does.
        Some(short) => outln!("On branch {}", sanitise_identifier(short)),
        None => outln!("Not on any branch (detached)"),
    }
    match &head {
        Some(hex) => outln!("HEAD: {hex}"),
        None => outln!("HEAD: (no commits yet)"),
    }
    outln!("workspace: {}", if dirty { "dirty" } else { "clean" });
    if let Some(at) = workspace_commit {
        let way_out = match (branch, head) {
            // There `discard` would leave the empty graph.
            (Some(_), None) => {
                "HEAD names a branch with no commits. If a merge into it was interrupted, \
                 run it again to finish it; if not, check out the branch you meant"
            }
            _ => {
                "If a checkout or a merge was interrupted, run it again to finish it. \
                 `acetone discard` goes back to HEAD"
            }
        };
        outln!("  the workspace is at commit {at}, with no changes of its own. {way_out}");
    }
    // A merge in progress: show how many conflicts remain to resolve.
    if let Some(remaining) = merge_remaining {
        if remaining == 0 && branch.is_none() {
            outln!(
                "merge: in progress, all conflicts resolved — point HEAD back at the branch \
                 the merge was started on, then `acetone commit` to finish"
            );
        } else if remaining == 0 {
            outln!("merge: in progress, all conflicts resolved — run `acetone commit` to finish");
        } else if merge_has_graph {
            outln!(
                "merge: in progress, {remaining} graph-level violation(s) — repair the \
                 graph (delete the dangling relationship, restore the endpoint, or fix \
                 the constraint), then `acetone commit`, or `acetone merge --abort`"
            );
        } else {
            outln!(
                "merge: in progress, {remaining} conflict(s) to resolve \
                 (`acetone resolve --all-ours|--all-theirs`, or SET or \
                 REMOVE each conflicted property), or `acetone merge --abort`"
            );
        }
    }
    outln!("nodes: {nodes}, edges: {edges}, schema entries: {schema_entries}");
    Ok(())
}

pub(crate) fn commit(
    repo_path: &Path,
    graph: Option<&str>,
    message: &str,
    trailers: &[String],
    allow_empty: bool,
    author: Option<&str>,
    json: bool,
) -> Result<()> {
    let author = crate::author::resolve(author)?;
    let repo = open(repo_path, graph)?;
    // Completing a merge always commits (it records the two-parent history)
    // even when the resolved result happens to match HEAD. It still refuses if
    // conflicts remain unresolved (the library errors, but this is friendlier).
    if repo.merge_head()?.is_some() {
        // Only unresolved *cell* conflicts are counted for this friendly early
        // bail — graph violations are never cleared by a write; they are gated
        // by the library's completion re-validation (acetone-mws), so let
        // `commit` run and re-validate rather than blocking here.
        let cell_remaining = repo
            .conflicts()?
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    acetone_core::graph::conflicts::WorkspaceConflict::Cell { .. }
                )
            })
            .count();
        if cell_remaining > 0 {
            let message = format!(
                "cannot commit: {cell_remaining} unresolved conflict(s) — \
                 resolve with `acetone resolve --all-ours|--all-theirs`, or SET or \
                 REMOVE each conflicted property"
            );
            return Err(Failure::new(Exit::Conflicts, message).into());
        }
    }
    let trailers: Vec<(String, String)> = trailers
        .iter()
        .map(|raw| parse_kv(raw, "--trailer").map(|(k, v)| (k.to_owned(), v.to_owned())))
        .collect::<Result<_>>()?;
    let txn = repo.begin_write()?;
    // The no-change guard lives in the library (acetone-k78): a bare `commit`
    // on an already-committed workspace (or a brand-new repository's empty
    // root) surfaces GraphError::NothingToCommit unless --allow-empty.
    let result = if allow_empty {
        txn.commit_allow_empty(message, &trailers, author)
    } else {
        txn.commit(message, &trailers, author)
    };
    let id = result.context("committing workspace")?;
    if json {
        emit_json(&documents::commit(&id));
        return Ok(());
    }
    outln!("committed {}", id.to_hex());
    Ok(())
}

fn log(repo_path: &Path, graph: Option<&str>, all: bool, oneline: bool, json: bool) -> Result<()> {
    let repo = open(repo_path, graph)?;
    // Default: the current branch's first-parent chain (its own changelog).
    // `--all`: every commit reachable from any branch, deterministic
    // newest-first topological order (acetone-b6q).
    let entries = if all {
        repo.log_all()?
    } else {
        repo.log(None)?
    };
    if json {
        // serde_json escapes control characters, so hostile-clone messages
        // and trailers cannot inject raw terminal escapes here (no
        // sanitise_line needed on the JSON path).
        let rows: Vec<Json> = entries
            .iter()
            .map(|entry| -> Result<Json> {
                // Author and committer (acetone-gid): name and email as
                // stored, read from the commit object.
                use acetone_core::store::CommitStore;
                let commit = repo
                    .store()
                    .read_commit(&entry.id)?
                    .with_context(|| format!("reading commit {}", entry.id.to_hex()))?;
                let ident =
                    |i: &acetone_core::store::Identity| json!({ "name": i.name, "email": i.email });
                let subject = entry.message.lines().next().unwrap_or("");
                let trailers: Vec<Json> = entry
                    .trailers
                    .iter()
                    .map(|(k, v)| json!({ "key": k, "value": v }))
                    .collect();
                let parents: Vec<Json> = entry
                    .parents
                    .iter()
                    .map(|p| Json::String(p.to_hex()))
                    .collect();
                Ok(json!({
                    "hash": entry.id.to_hex(),
                    "subject": subject,
                    "message": entry.message,
                    "trailers": trailers,
                    "parents": parents,
                    "author": ident(&commit.author),
                    "committer": ident(&commit.committer),
                }))
            })
            .collect::<Result<_>>()?;
        emit_json(&Json::Array(rows));
        return Ok(());
    }
    for entry in &entries {
        // Commit messages and trailers are raw bytes from potentially
        // hostile clones (lossily decoded, not constrained by git):
        // sanitise before they reach the terminal.
        let subject = entry.message.lines().next().unwrap_or("");
        outln!("{} {}", entry.id.to_hex(), sanitise_line(subject));
        // `--oneline` (acetone-7ldo) stops at the header line.
        if oneline {
            continue;
        }
        // Under --all, merge structure is shown honestly: a merge commit's
        // parent hashes, at COLUMN 0 directly under the header line. The
        // position is what makes it unforgeable (PR #190 review): trailers
        // always render four-space indented, and no message content can
        // reach column 0 — subjects render after the 40-hex hash on the
        // header line, and `sanitise_line` strips the newlines and control
        // characters that could fake a line break. A hostile trailer keyed
        // `merge` therefore stays visibly inside the indented trailer
        // block. The default first-parent output is unchanged.
        if all && entry.parents.len() > 1 {
            let parents: Vec<String> = entry.parents.iter().map(|p| p.to_hex()).collect();
            outln!("merge: {}", parents.join(" "));
        }
        for (key, value) in &entry.trailers {
            outln!("    {}: {}", sanitise_line(key), sanitise_line(value));
        }
    }
    Ok(())
}

/// `acetone blame LABEL KEY` — "why is this fact here" as one line per
/// commit (acetone-zavr.6). Joins [`Repository::blame`]'s hash list with the
/// same first-parent [`Repository::log`] walk (both are newest-first over
/// the identical chain, so the join preserves order and needs no new
/// library surface), then renders exactly as `log` does: hash + sanitised
/// subject, trailers indented — import provenance trailers ARE the why.
fn blame(
    repo_path: &Path,
    graph: Option<&str>,
    label: &str,
    key: &str,
    oneline: bool,
    json: bool,
) -> Result<()> {
    let repo = open(repo_path, graph)?;
    let snapshot = repo.workspace_snapshot()?;
    let KeyReadings { names, new } = key_readings(&snapshot, label, key)?;
    // The node in the workspace, or else the one that history has.
    let mut found = None;
    for key in &names {
        if found.is_none() && snapshot.get_node(key)?.is_some() {
            found = Some((key, repo.blame(key)?));
        }
    }
    for key in &names {
        if found.is_none() {
            let commits = repo.blame(key)?;
            found = (!commits.is_empty()).then_some((key, commits));
        }
    }
    let (node_key, commits) = match (found, &new) {
        (Some(found), _) => found,
        (None, Ok(key)) => (key, Vec::new()),
        (None, Err(_)) => return new.map(|_| ()),
    };
    if commits.is_empty() {
        // Distinguish "never existed" (the get-node precedent: not found,
        // nonzero) from "exists only uncommitted in the workspace" (a real
        // fact with no history yet — say so, exit 0).
        if snapshot.get_node(node_key)?.is_none() {
            if json {
                emit_json(&Json::Null);
            }
            return Err(Failure::after_result(Exit::Failed, "not found").into());
        }
        if json {
            emit_json(&Json::Array(Vec::new()));
        } else {
            // Echo the key actually probed, not the raw argument — a value
            // read as another type must not echo a key that was never looked
            // up (the get-node convention).
            outln!(
                "no committed history: {} exists only in the uncommitted workspace",
                sanitise_line(&format_node_key(node_key))
            );
        }
        return Ok(());
    }
    // Map-join rather than filter-join: every blame hash keeps its row even
    // if a concurrent commit moved the head between the two walks (the
    // subject degrades to just the hash, as the CALL surface degrades to an
    // empty subject — PR #279 review).
    let by_id: BTreeMap<_, _> = repo
        .log(None)?
        .into_iter()
        .map(|entry| (entry.id, entry))
        .collect();
    if json {
        // serde_json escapes control characters, so hostile-clone messages
        // and trailers cannot inject raw terminal escapes on this path.
        let rows: Vec<Json> = commits
            .iter()
            .map(|id| match by_id.get(id) {
                Some(entry) => {
                    let subject = entry.message.lines().next().unwrap_or("");
                    let trailers: Vec<Json> = entry
                        .trailers
                        .iter()
                        .map(|(k, v)| json!({ "key": k, "value": v }))
                        .collect();
                    let parents: Vec<Json> = entry
                        .parents
                        .iter()
                        .map(|p| Json::String(p.to_hex()))
                        .collect();
                    json!({
                        "hash": entry.id.to_hex(),
                        "subject": subject,
                        "message": entry.message,
                        "trailers": trailers,
                        "parents": parents,
                    })
                }
                None => json!({
                    "hash": id.to_hex(),
                    "subject": "",
                    "message": "",
                    "trailers": [],
                    "parents": [],
                }),
            })
            .collect();
        emit_json(&Json::Array(rows));
        return Ok(());
    }
    for id in &commits {
        match by_id.get(id) {
            // Commit messages and trailers are raw bytes from potentially
            // hostile clones: sanitise before the terminal, as `log` does.
            Some(entry) => {
                let subject = entry.message.lines().next().unwrap_or("");
                outln!("{} {}", entry.id.to_hex(), sanitise_line(subject));
                if oneline {
                    continue;
                }
                for (key, value) in &entry.trailers {
                    outln!("    {}: {}", sanitise_line(key), sanitise_line(value));
                }
            }
            None => outln!("{}", id.to_hex()),
        }
    }
    Ok(())
}

fn branch(
    repo_path: &Path,
    graph: Option<&str>,
    name: Option<&str>,
    refspec: Option<&str>,
    delete: Option<(&str, bool)>,
    json: bool,
) -> Result<()> {
    let repo = open(repo_path, graph)?;
    if let Some((name, force)) = delete {
        // Ref removal only: the commits stay in the store, reachable by
        // hash, until `gc`'s grace period is over. The library refuses to
        // delete the checked-out branch, and an unmerged one without `force`.
        let deleted = if force {
            repo.delete_branch(name)
        } else {
            repo.delete_merged_branch(name)
        };
        let was = deleted.with_context(|| format!("deleting branch {name:?}"))?;
        if json {
            emit_json(&json!({ "deleted": name, "hash": was.to_hex() }));
            return Ok(());
        }
        outln!("deleted branch {name:?} (was {})", was.to_hex());
        return Ok(());
    }
    match name {
        None => {
            let current = repo.current_branch()?;
            let current_short = current.as_deref().map(|full| {
                repo.namespace()
                    .branch_name(full)
                    .unwrap_or(full)
                    .to_owned()
            });
            let branches = repo.branches()?;
            if json {
                let names: Vec<Json> = branches
                    .iter()
                    .map(|(short, _hash)| Json::String(short.clone()))
                    .collect();
                emit_json(&json!({
                    "current": current_short,
                    "branches": names,
                }));
                return Ok(());
            }
            for (short, _hash) in branches {
                let marker = if current_short.as_deref() == Some(short.as_str()) {
                    "*"
                } else {
                    " "
                };
                // Branch names are repository-controlled identifiers;
                // sanitise (control, bidi and zero-width characters) before
                // the terminal.
                outln!("{marker} {}", sanitise_identifier(&short));
            }
        }
        Some(name) => {
            let target = repo
                .create_branch(name, refspec)
                .with_context(|| format!("creating branch {name:?}"))?;
            if json {
                emit_json(&json!({ "created": name, "hash": target.to_hex() }));
                return Ok(());
            }
            outln!("created branch {name:?} at {}", target.to_hex());
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // tag's CLI flags map 1:1 to args
fn tag(
    repo_path: &Path,
    graph: Option<&str>,
    name: Option<&str>,
    refspec: Option<&str>,
    message: Option<&str>,
    author: Option<&str>,
    delete: Option<&str>,
    json: bool,
) -> Result<()> {
    let repo = open(repo_path, graph)?;
    if let Some(name) = delete {
        // Ref removal only: the tagged commit stays readable by hash
        // until `gc`'s grace period is over.
        let was = repo
            .delete_tag(name)
            .with_context(|| format!("deleting tag {name:?}"))?;
        if json {
            emit_json(&json!({ "deleted": name, "hash": was.to_hex() }));
            return Ok(());
        }
        outln!("deleted tag {name:?} (was {})", was.to_hex());
        return Ok(());
    }
    match name {
        None => {
            let tags = repo.tags()?;
            if json {
                let names: Vec<Json> = tags
                    .iter()
                    .map(|(short, _hash)| Json::String(short.clone()))
                    .collect();
                emit_json(&json!({ "tags": names }));
                return Ok(());
            }
            for (short, _hash) in tags {
                // Tag names are repository-controlled identifiers, like
                // branch names; sanitise before the terminal.
                outln!("{}", sanitise_identifier(&short));
            }
        }
        Some(name) => {
            // Only creation stamps an identity; listing and deleting never
            // consult --author or the environment.
            let tagger = crate::author::resolve(author)?;
            let target = repo
                .create_tag_with_tagger(name, refspec, message, tagger)
                .with_context(|| format!("creating tag {name:?}"))?;
            if json {
                emit_json(&json!({ "created": name, "hash": target.to_hex() }));
                return Ok(());
            }
            outln!("created tag {name:?} at {}", target.to_hex());
        }
    }
    Ok(())
}

fn checkout(repo_path: &Path, graph: Option<&str>, name: &str, json: bool) -> Result<()> {
    let repo = open(repo_path, graph)?;
    repo.checkout_branch(name)
        .with_context(|| format!("checking out branch {name:?}"))?;
    if json {
        emit_json(&documents::checkout(name));
        return Ok(());
    }
    outln!("switched to branch {name:?}");
    Ok(())
}

fn discard(repo_path: &Path, graph: Option<&str>, json: bool) -> Result<()> {
    let repo = open(repo_path, graph)?;
    let discarded = repo
        .discard_workspace()
        .context("discarding workspace changes")?;
    if json {
        emit_json(&documents::discard(discarded));
    } else if discarded {
        outln!("discarded uncommitted changes — workspace restored to HEAD");
    } else {
        outln!("nothing to discard — workspace is clean");
    }
    Ok(())
}

fn merge(
    repo_path: &Path,
    graph: Option<&str>,
    refspec: Option<&str>,
    message: Option<&str>,
    author: Option<&str>,
    abort: bool,
    json: bool,
) -> Result<()> {
    let repo = open(repo_path, graph)?;
    if abort {
        repo.abort_merge().context("aborting merge")?;
        if json {
            emit_json(&documents::merge_aborted());
            return Ok(());
        }
        outln!("merge aborted — workspace restored to the branch tip");
        return Ok(());
    }
    let author = crate::author::resolve(author)?;
    // clap guarantees a refspec unless --abort was given.
    let refspec = refspec.expect("clap requires REF unless --abort");
    let message = message
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Merge {refspec}"));
    let outcome = repo
        .merge_with_author(refspec, &message, author)
        .with_context(|| format!("merging {refspec:?}"))?;
    // Non-zero exit: the merge did not finish.
    const LEFT: &str = "merge conflicts remain";
    if json {
        let stopped = matches!(outcome, MergeOutcome::Conflicts(_));
        let document = documents::merge(&repo, &outcome);
        if !stopped {
            emit_json(&document?);
            return Ok(());
        }
        // Whether or not they can be listed, the merge is in progress.
        let document = document
            .map_err(|e| Failure::new(Exit::Conflicts, format!("{LEFT}, not listed: {e:#}")))?;
        emit_json(&document);
        return Err(Failure::after_result(Exit::Conflicts, LEFT).into());
    }
    match outcome {
        MergeOutcome::AlreadyUpToDate => outln!("already up to date"),
        MergeOutcome::FastForward(head) => {
            outln!("fast-forwarded to {}", head.to_hex());
        }
        MergeOutcome::Merged(commit) => {
            outln!("merge commit {}", commit.to_hex());
        }
        MergeOutcome::Conflicts(conflicts) => {
            outln!("merge produced {} conflict(s):", conflicts.len());
            for c in &conflicts {
                outln!("  {}", render_conflict(c));
            }
            // Both cell and graph conflicts now enter merge-in-progress
            // (acetone-mws): cell conflicts resolve by picking a side or writing
            // the entity; graph violations resolve by repairing the graph. Either
            // way, `commit` re-validates before completing, or `merge --abort`
            // backs out.
            let is_graph = conflicts
                .iter()
                .any(|c| matches!(c, MergeConflict::Graph(_)));
            if is_graph {
                outln!(
                    "repair the graph (delete the dangling relationship, restore the \
                     endpoint, or fix the constraint breach), then `acetone commit` to \
                     complete — or `acetone merge --abort` to back out"
                );
            } else {
                outln!(
                    "resolve with `acetone resolve --all-ours|--all-theirs` (or SET or \
                     REMOVE each conflicted property), then `acetone commit` to complete — or \
                     `acetone merge --abort` to back out"
                );
            }
            return Err(Failure::new(Exit::Conflicts, LEFT).into());
        }
    }
    Ok(())
}

fn resolve(
    repo_path: &Path,
    graph: Option<&str>,
    all_ours: bool,
    all_theirs: bool,
    json: bool,
) -> Result<()> {
    let side = match (all_ours, all_theirs) {
        (true, false) => acetone_core::graph::repo::ResolveSide::Ours,
        (false, true) => acetone_core::graph::repo::ResolveSide::Theirs,
        (false, false) => bail!(
            "choose a side: --all-ours or --all-theirs \
             (per-key resolution arrives with a later change)"
        ),
        (true, true) => bail!("--all-ours and --all-theirs are mutually exclusive"),
    };
    let repo = open(repo_path, graph)?;
    let count = repo.resolve_all(side).context("resolving conflicts")?;
    // The resolved graph may still carry (or newly compose) graph-level
    // violations — e.g. picking the side that deleted a node while the merge
    // kept an edge to it (acetone-jm8). They are re-derived live (ADR-0058):
    // tell the operator now, not at the commit refusal.
    let violations: Vec<String> = repo
        .conflicts()?
        .iter()
        .filter_map(|c| match c {
            acetone_core::graph::conflicts::WorkspaceConflict::Graph(v) => Some(v.to_string()),
            acetone_core::graph::conflicts::WorkspaceConflict::Cell { .. } => None,
        })
        .collect();
    if json {
        let mut document = documents::resolve(count);
        document["violations"] = json!(violations);
        emit_json(&document);
        return Ok(());
    }
    if violations.is_empty() {
        outln!("resolved {count} conflict(s) — run `acetone commit` to complete the merge");
    } else {
        outln!(
            "resolved {count} conflict(s), but the resolved graph has {} graph-level violation(s):",
            violations.len()
        );
        for v in &violations {
            outln!("  {v}");
        }
        outln!(
            "repair the graph (delete the dangling relationship, restore the endpoint, \
             or fix the constraint breach), then `acetone commit` to complete — or \
             `acetone merge --abort` to back out"
        );
    }
    Ok(())
}

/// Render a hex string for an undecodable key.
fn hex_key(key: &[u8]) -> String {
    key.iter().map(|b| format!("{b:02x}")).collect()
}

/// Decode a node key for display, falling back to hex.
fn render_node_key(key: &[u8]) -> String {
    NodeKey::decode(key)
        .map(|k| format_node_key(&k))
        .unwrap_or_else(|_| hex_key(key))
}

/// Render a forward edge key for display, falling back to hex.
fn render_edge_key(key: &[u8]) -> String {
    EdgeKey::decode_fwd(key)
        .map(|k| format_edge_key(&k))
        .unwrap_or_else(|_| hex_key(key))
}

/// Render one merge conflict — cell clash or graph-level violation — as a
/// single human-readable line.
pub(crate) fn render_conflict(c: &MergeConflict) -> String {
    match c {
        MergeConflict::Cell(cell) => {
            // A cell-wise merge (ADR-0035) names the single property that
            // diverged; a whole-record conflict (disputed existence, or a
            // schema key) has none.
            let at = match &cell.property {
                Some(property) => format!(" property {}", format_label(property)),
                None => String::new(),
            };
            match cell.map {
                ConflictMap::Nodes => format!("node {}{at}", render_node_key(&cell.key)),
                ConflictMap::Edges => format!("edge {}{at}", render_edge_key(&cell.key)),
                ConflictMap::Schema => format!("schema {}{at}", hex_key(&cell.key)),
            }
        }
        // A graph violation renders via its canonical `Display` (shared with
        // `GraphError::MergeViolations`, acetone-jm8), which escapes
        // attacker-writable labels and keys (the PR #25 bar).
        MergeConflict::Graph(violation) => violation.to_string(),
    }
}

/// The declaration of `label`, if it has one.
fn label_def(
    snapshot: &acetone_core::Snapshot<'_>,
    label: &str,
) -> Result<Option<acetone_core::model::schema::LabelDef>> {
    use acetone_core::model::schema::SchemaEntry;
    Ok(snapshot
        .schema_entries()?
        .into_iter()
        .find_map(|entry| match entry {
            SchemaEntry::Label { name, def } if name == label => Some(def),
            _ => None,
        }))
}

/// What a key argument can name.
struct KeyReadings {
    /// The keys of the nodes it may name, the likeliest first.
    names: Vec<NodeKey>,
    /// The key that a new node has: the one the label's types make of it, or
    /// why they cannot.
    new: Result<NodeKey>,
}

/// Read `text` as a key of `label`: a literal, or a list of literals with one
/// for each property of the key (ADR-0114).
///
/// It names first the node with the key exactly as it is written, then the one
/// that the declared types make of it. An earlier version can have stored an
/// integer in a `float` property, so there each number also stands for the one
/// equal to it (ADR-0116).
fn key_readings(
    snapshot: &acetone_core::Snapshot<'_>,
    label: &str,
    text: &str,
) -> Result<KeyReadings> {
    use acetone_core::model::schema::PropertyType;
    let reading = || format!("reading the key of label {label:?}");
    let values = match read_literal(text, None).with_context(reading)? {
        Value::List(values) => values,
        value => vec![value],
    };
    let written = NodeKey::new(label, values.clone()).with_context(reading)?;
    let Some(def) = label_def(snapshot, label)? else {
        return Ok(KeyReadings {
            names: vec![written.clone()],
            new: Ok(written),
        });
    };
    if values.len() != def.key().len() {
        let names: Vec<String> = def.key().iter().map(|name| format_label(name)).collect();
        bail!(
            "label {} has the key ({}), which takes {} value(s), not {}{}",
            format_label(label),
            names.join(", "),
            names.len(),
            values.len(),
            if names.len() > 1 {
                "; give them as a list, such as '[\"a\", 1]'"
            } else {
                ""
            }
        );
    }
    let typed = |keep_integers: bool| {
        values
            .iter()
            .zip(def.key())
            .map(|(value, name)| {
                let declared = def.types().get(name).copied();
                let kept = keep_integers
                    && declared == Some(PropertyType::Float)
                    && matches!(value, Value::Int(_));
                crate::value::typed(value.clone(), declared.filter(|_| !kept))
                    .with_context(|| format!("key property {}", format_label(name)))
            })
            .collect::<Result<Vec<_>>>()
            .and_then(|values| Ok(NodeKey::new(label, values)?))
            .with_context(reading)
    };
    let mut names = vec![written];
    if let Ok(key) = typed(true) {
        for key in snapshot.node_key_spellings(&key)? {
            if !names.contains(&key) {
                names.push(key);
            }
        }
    }
    Ok(KeyReadings {
        names,
        new: typed(false),
    })
}

/// The node that `text` names for `label`: the first in the workspace, or else
/// the key that a new node would have.
fn read_key(repo: &Repository, label: &str, text: &str) -> Result<NodeKey> {
    let snapshot = repo.workspace_snapshot()?;
    let KeyReadings { names, new } = key_readings(&snapshot, label, text)?;
    for key in names {
        if snapshot.get_node(&key)?.is_some() {
            return Ok(key);
        }
    }
    new
}

/// Parse the repeatable `--type <property>:<type>` flag.
///
/// Splits on the LAST colon, so a property name may contain one; the type
/// name never does. A property named twice is an error rather than
/// last-wins: two contradicting declarations in one command line is a
/// mistake, and silently picking one would leave the user believing the
/// other took effect.
fn parse_property_types(
    specs: &[String],
) -> Result<BTreeMap<String, acetone_core::model::schema::PropertyType>> {
    use acetone_core::model::schema::PropertyType;
    let mut types = BTreeMap::new();
    for spec in specs {
        let (property, type_name) = spec.rsplit_once(':').with_context(|| {
            format!(
                "--type expects <property>:<type>, got {}; types are {}",
                format_label(spec),
                PropertyType::names().join(", ")
            )
        })?;
        if property.is_empty() {
            bail!("--type {} names an empty property", format_label(spec));
        }
        let ty = PropertyType::parse(type_name).with_context(|| {
            format!(
                "--type {}: unknown type {}; types are {}",
                format_label(spec),
                format_label(type_name),
                PropertyType::names().join(", ")
            )
        })?;
        if types.insert(property.to_owned(), ty).is_some() {
            bail!(
                "--type declares property {} more than once",
                format_label(property)
            );
        }
    }
    Ok(types)
}

/// What `declare-label` is told about the label, as given.
pub(crate) struct LabelFlags<'a> {
    pub key: &'a [String],
    pub types: &'a [String],
    pub require: &'a [String],
    pub unique: &'a [String],
}

/// One declaration, as `schema --json` lists it.
fn entry_to_json(entry: &acetone_core::model::schema::SchemaEntry) -> Json {
    use acetone_core::model::schema::SchemaEntry;
    let section = match entry {
        SchemaEntry::Label { .. } => "labels",
        SchemaEntry::RelType { .. } => "relationship_types",
        SchemaEntry::Index { .. } => "indexes",
    };
    schema_document(std::slice::from_ref(entry))[section][0].take()
}

pub(crate) fn declare_label(
    repo_path: &Path,
    graph: Option<&str>,
    label: &str,
    flags: LabelFlags<'_>,
    json: bool,
) -> Result<()> {
    use acetone_core::model::schema::{LabelDef, SchemaEntry};
    let LabelFlags {
        key,
        types,
        require,
        unique,
    } = flags;
    let types = parse_property_types(types)?;
    let def = LabelDef::new(key.to_vec(), types, require.to_vec(), unique.to_vec())
        .with_context(|| format!("declaring schema for label {label:?}"))?;
    let repo = open(repo_path, graph)?;
    // Backfill check (acetone-9gw): a `--require`/`--unique` set declared
    // over existing data the data already violates is refused with the
    // violating nodes named — accepting it silently would leave violations
    // that fail unrelated writes later and that neither commit nor fsck
    // reported at declare time.
    {
        let snapshot = repo.workspace_snapshot()?;
        let violations = acetone_core::graph::constraints::check_label(&snapshot, label, &def)?;
        if !violations.is_empty() {
            // The rendering escapes every repository-controlled string via
            // the model display helpers (like render_conflict); the only
            // control characters are its own line breaks.
            bail!(
                "cannot declare label {}: existing data violates the declared \
                 constraints — {}",
                format_label(label),
                acetone_core::graph::constraints::ConstraintViolations(violations)
            );
        }
    }
    // Rendered before `def` moves into the entry.
    let declared_types = if def.types().is_empty() {
        String::new()
    } else {
        let pairs: Vec<String> = def
            .types()
            .iter()
            .map(|(property, ty)| format!("{}: {}", format_label(property), ty.as_str()))
            .collect();
        format!(" types ({})", pairs.join(", "))
    };
    let entry = SchemaEntry::Label {
        name: label.to_owned(),
        def,
    };
    let mut txn = repo.begin_write()?;
    txn.put_schema(&entry)?;
    txn.save().context("saving workspace")?;
    if json {
        emit_json(&entry_to_json(&entry));
        return Ok(());
    }
    // Escape every echoed name at the terminal boundary — key/require/unique
    // property names are user- (or schema-) controlled, like the label.
    let escaped = |names: &[String]| {
        names
            .iter()
            .map(|n| format_label(n))
            .collect::<Vec<_>>()
            .join(", ")
    };
    outln!(
        "declared label {} key [{}]{}",
        format_label(label),
        escaped(key),
        // Echo the types too. A declaration is now enforced (ADR-0066), so
        // confirming what was actually recorded matters more than it did for
        // a purely advisory annotation — and `--type` is easy to mistype in a
        // way that still parses (`os:string` vs `so:string`).
        declared_types
    );
    Ok(())
}

pub(crate) fn declare_rel_type(
    repo_path: &Path,
    graph: Option<&str>,
    rtype: &str,
    type_specs: &[String],
    json: bool,
) -> Result<()> {
    use acetone_core::model::schema::{RelTypeDef, SchemaEntry};
    let types = parse_property_types(type_specs)?;
    let def = RelTypeDef::new(None, types, [])
        .with_context(|| format!("declaring relationship type {rtype:?}"))?;
    let entry = SchemaEntry::RelType {
        name: rtype.to_owned(),
        def,
    };
    let repo = open(repo_path, graph)?;
    let mut txn = repo.begin_write()?;
    txn.put_schema(&entry)?;
    txn.save().context("saving workspace")?;
    if json {
        emit_json(&entry_to_json(&entry));
        return Ok(());
    }
    outln!("declared relationship type {}", format_label(rtype));
    Ok(())
}

pub(crate) fn declare_index(
    repo_path: &Path,
    graph: Option<&str>,
    name: &str,
    label: &str,
    properties: &[String],
    json: bool,
) -> Result<()> {
    use acetone_core::model::schema::{IndexDef, SchemaEntry};
    let def = IndexDef::new(label, properties.to_vec())
        .with_context(|| format!("declaring index {name:?}"))?;
    let entry = SchemaEntry::Index {
        name: name.to_owned(),
        def,
    };
    let repo = open(repo_path, graph)?;
    let mut txn = repo.begin_write()?;
    // Declaring the index stages its schema entry; the flush builds the
    // `idx/<name>` map from the current nodes (spec §3.3, Invariant #5).
    txn.put_schema(&entry)?;
    txn.save().context("saving workspace")?;
    if json {
        emit_json(&entry_to_json(&entry));
        return Ok(());
    }
    let props = properties
        .iter()
        .map(|p| format_label(p))
        .collect::<Vec<_>>()
        .join(", ");
    outln!(
        "declared index {} on {}({})",
        format_label(name),
        format_label(label),
        props
    );
    Ok(())
}

fn reindex(repo_path: &Path, graph: Option<&str>, json: bool) -> Result<()> {
    let repo = open(repo_path, graph)?;
    repo.reindex().context("reindexing")?;
    if json {
        emit_json(&json!({ "reindexed": true }));
        return Ok(());
    }
    outln!("reindexed");
    Ok(())
}

/// `acetone schema apply` (acetone-yx1o.1): consume the `schema --json`
/// document declaratively. Diff against the current schema; stage only
/// additions and changes; one transaction, so a declare-time refusal
/// (key/discriminator stability, backfill checks — all at the
/// `Transaction` save chokepoint) rejects the whole document and nothing
/// lands. Entries in the repository but absent from the document are left
/// untouched: `apply` never removes (removal is `migrate` territory —
/// schema stays deliberate history). Unchanged entries stage nothing, so
/// re-applying a document is idempotent and leaves the workspace clean.
/// Parse JSON refusing duplicate keys within any one object —
/// `serde_json`'s `Map` silently last-wins them, which is inconsistent
/// with this decoder's strict posture (unknown fields and duplicate entry
/// names are refused; Phase 10 security review minor 3).
pub(crate) fn parse_refusing_duplicate_keys(text: &str) -> Result<Json> {
    struct V;
    impl<'de> serde::de::Visitor<'de> for V {
        type Value = Json;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a JSON value")
        }
        fn visit_bool<E>(self, v: bool) -> Result<Json, E> {
            Ok(Json::Bool(v))
        }
        fn visit_i64<E>(self, v: i64) -> Result<Json, E> {
            Ok(Json::Number(v.into()))
        }
        fn visit_u64<E>(self, v: u64) -> Result<Json, E> {
            Ok(Json::Number(v.into()))
        }
        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Json, E> {
            serde_json::Number::from_f64(v)
                .map(Json::Number)
                .ok_or_else(|| E::custom("non-finite number"))
        }
        fn visit_str<E>(self, v: &str) -> Result<Json, E> {
            Ok(Json::String(v.to_owned()))
        }
        fn visit_unit<E>(self) -> Result<Json, E> {
            Ok(Json::Null)
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
            let mut out = Vec::new();
            while let Some(v) = seq.next_element_seed(D)? {
                out.push(v);
            }
            Ok(Json::Array(out))
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Json, A::Error> {
            let mut out = serde_json::Map::new();
            while let Some(key) = map.next_key::<String>()? {
                let value = map.next_value_seed(D)?;
                if out.insert(key.clone(), value).is_some() {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate key {key:?} within one object"
                    )));
                }
            }
            Ok(Json::Object(out))
        }
    }
    struct D;
    impl<'de> serde::de::DeserializeSeed<'de> for D {
        type Value = Json;
        fn deserialize<Dz: serde::Deserializer<'de>>(self, d: Dz) -> Result<Json, Dz::Error> {
            d.deserialize_any(V)
        }
    }
    let mut de = serde_json::Deserializer::from_str(text);
    let value = serde::de::DeserializeSeed::deserialize(D, &mut de)?;
    de.end()?;
    Ok(value)
}

/// The outcome of applying a schema document — the shared core returns it so
/// both the CLI and the daemon render the final line their own way
/// (acetone-pz0k.3).
pub(crate) enum SchemaApplyOutcome {
    DryRun,
    NothingToApply,
    Applied(usize),
}

/// The largest schema document `schema apply` reads, here and in the daemon.
pub(crate) const SCHEMA_DOCUMENT_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Read a schema document, up to [`SCHEMA_DOCUMENT_MAX_BYTES`].
pub(crate) fn read_schema_document(source: impl std::io::Read, what: &str) -> Result<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    source
        .take(SCHEMA_DOCUMENT_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {what}"))?;
    if bytes.len() > SCHEMA_DOCUMENT_MAX_BYTES {
        anyhow::bail!(
            "{what} is over the {} MiB limit",
            SCHEMA_DOCUMENT_MAX_BYTES / (1024 * 1024)
        );
    }
    String::from_utf8(bytes).with_context(|| format!("reading {what}"))
}

pub(crate) fn schema_apply(
    repo_path: &Path,
    graph: Option<&str>,
    file: &str,
    dry_run: bool,
) -> Result<()> {
    let text = if file == "-" {
        read_schema_document(std::io::stdin(), "the schema document from stdin")?
    } else {
        let what = format!("schema document {file:?}");
        let opened = std::fs::File::open(file).with_context(|| format!("reading {what}"))?;
        read_schema_document(opened, &what)?
    };
    let repo = open(repo_path, graph)?;
    match schema_apply_core(&repo, &text, dry_run, |line| outln!("{line}"))? {
        SchemaApplyOutcome::DryRun => outln!("(dry run — nothing applied)"),
        SchemaApplyOutcome::NothingToApply => outln!("(nothing to apply)"),
        SchemaApplyOutcome::Applied(n) => outln!("applied {n} schema change(s)"),
    }
    Ok(())
}

/// Strict decoding of a JSON document: unknown fields are typo traps, refused.
pub(crate) fn obj<'j>(v: &'j Json, what: &str) -> Result<&'j serde_json::Map<String, Json>> {
    v.as_object()
        .with_context(|| format!("{what} must be a JSON object"))
}

pub(crate) fn check_keys(
    map: &serde_json::Map<String, Json>,
    allowed: &[&str],
    what: &str,
) -> Result<()> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            anyhow::bail!(
                "unknown field {key:?} in {what} (allowed: {})",
                allowed.join(", ")
            );
        }
    }
    Ok(())
}

pub(crate) fn string_list(v: Option<&Json>, what: &str) -> Result<Vec<String>> {
    match v {
        None => Ok(Vec::new()),
        Some(v) => v
            .as_array()
            .with_context(|| format!("{what} must be an array of strings"))?
            .iter()
            .map(|s| {
                s.as_str()
                    .map(str::to_owned)
                    .with_context(|| format!("{what} must contain only strings"))
            })
            .collect(),
    }
}

pub(crate) fn required_str<'j>(
    map: &'j serde_json::Map<String, Json>,
    key: &str,
    what: &str,
) -> Result<&'j str> {
    map.get(key)
        .and_then(Json::as_str)
        .with_context(|| format!("{what} needs a string {key:?} field"))
}

fn type_map(
    v: Option<&Json>,
    what: &str,
) -> Result<BTreeMap<String, acetone_core::model::schema::PropertyType>> {
    let mut out = BTreeMap::new();
    if let Some(v) = v {
        for (property, ty) in obj(v, &format!("{what}.types"))? {
            let name = ty
                .as_str()
                .with_context(|| format!("{what}.types values must be type-name strings"))?;
            let parsed = acetone_core::model::schema::PropertyType::parse(name)
                .with_context(|| format!("{what}.types[{property:?}]"))?;
            out.insert(property.clone(), parsed);
        }
    }
    Ok(out)
}

/// The entries of a schema document, the shape `schema --json` prints.
pub(crate) fn decode_schema(doc: &Json) -> Result<Vec<acetone_core::model::schema::SchemaEntry>> {
    use acetone_core::model::schema::{IndexDef, LabelDef, RelTypeDef, SchemaEntry};

    let root = obj(doc, "the schema document")?;
    check_keys(
        root,
        &["labels", "relationship_types", "indexes"],
        "the schema document",
    )?;
    let section = |key: &str| -> Result<Vec<&Json>> {
        match root.get(key) {
            None => Ok(Vec::new()),
            Some(v) => Ok(v
                .as_array()
                .with_context(|| format!("{key:?} must be an array"))?
                .iter()
                .collect()),
        }
    };

    let mut desired: Vec<SchemaEntry> = Vec::new();
    for entry in section("labels")? {
        let map = obj(entry, "a label entry")?;
        check_keys(
            map,
            &["name", "key", "types", "required", "unique", "surrogate"],
            "a label entry",
        )?;
        let name = required_str(map, "name", "a label entry")?;
        let what = format!("label {name:?}");
        let types = type_map(map.get("types"), &what)?;
        let required = string_list(map.get("required"), &format!("{what}.required"))?;
        let unique = string_list(map.get("unique"), &format!("{what}.unique"))?;
        let surrogate = match map.get("surrogate") {
            None => false,
            Some(v) => v
                .as_bool()
                .with_context(|| format!("{what}.surrogate must be true or false"))?,
        };
        let key = string_list(map.get("key"), &format!("{what}.key"))?;
        let def = if surrogate {
            // The export writes the minted key property; accept it (or an
            // omitted key), refuse anything else as a contradiction.
            if !key.is_empty() && key != ["_id"] {
                anyhow::bail!("{what}: a surrogate label cannot also declare key {key:?}");
            }
            LabelDef::surrogate(types, required, unique)
        } else {
            LabelDef::new(key, types, required, unique)
        }
        .with_context(|| what.clone())?;
        desired.push(SchemaEntry::Label {
            name: name.to_owned(),
            def,
        });
    }
    for entry in section("relationship_types")? {
        let map = obj(entry, "a relationship-type entry")?;
        check_keys(
            map,
            &["name", "discriminator", "types", "required"],
            "a relationship-type entry",
        )?;
        let name = required_str(map, "name", "a relationship-type entry")?;
        let what = format!("relationship type {name:?}");
        let discriminator = match map.get("discriminator") {
            None | Some(Json::Null) => None,
            Some(v) => Some(
                v.as_str()
                    .with_context(|| format!("{what}.discriminator must be a string or null"))?
                    .to_owned(),
            ),
        };
        let types = type_map(map.get("types"), &what)?;
        let required = string_list(map.get("required"), &format!("{what}.required"))?;
        let def = RelTypeDef::new(discriminator, types, required).with_context(|| what.clone())?;
        desired.push(SchemaEntry::RelType {
            name: name.to_owned(),
            def,
        });
    }
    for entry in section("indexes")? {
        let map = obj(entry, "an index entry")?;
        check_keys(map, &["name", "label", "properties"], "an index entry")?;
        let name = required_str(map, "name", "an index entry")?;
        let what = format!("index {name:?}");
        let label = required_str(map, "label", &what)?;
        let properties = string_list(map.get("properties"), &format!("{what}.properties"))?;
        let def = IndexDef::new(label, properties).with_context(|| what.clone())?;
        desired.push(SchemaEntry::Index {
            name: name.to_owned(),
            def,
        });
    }

    // Duplicate names within a section are almost certainly an editing
    // mistake — last-wins would silently drop the earlier entry.
    {
        let mut seen = std::collections::BTreeSet::new();
        for entry in &desired {
            let key = match entry {
                SchemaEntry::Label { name, .. } => format!("label {name}"),
                SchemaEntry::RelType { name, .. } => format!("relationship type {name}"),
                SchemaEntry::Index { name, .. } => format!("index {name}"),
            };
            if !seen.insert(key.clone()) {
                anyhow::bail!("duplicate {key} in the schema document");
            }
        }
    }
    Ok(desired)
}

/// Parse, diff and (unless `dry_run`) apply a schema document against `repo`'s
/// workspace, emitting each plan line through `on_plan` — the CLI prints them,
/// the daemon streams them as advisories. One logic path for both surfaces
/// (acetone-pz0k.3): `text` is the document (from a file, stdin, or streamed
/// chunk frames) and the repository is already opened and graph-selected.
pub(crate) fn schema_apply_core(
    repo: &Repository,
    text: &str,
    dry_run: bool,
    mut on_plan: impl FnMut(String),
) -> Result<SchemaApplyOutcome> {
    use acetone_core::model::schema::SchemaEntry;

    let doc: Json = parse_refusing_duplicate_keys(text).context("parsing the schema document")?;

    let desired = decode_schema(&doc)?;

    // --- diff against the current schema ---
    let snapshot = repo.workspace_snapshot()?;
    // Mid-merge, a conflicted schema entry is absent from the merged map:
    // the diff would report it as `add` and the apply would silently
    // bulk-resolve schema conflicts by-write (Phase 10 security review
    // minor 4). Autodeclare refuses here for the same reason (PR #245) —
    // declaration stays deliberate.
    if snapshot.merge_in_progress() {
        bail!(
            "workspace is in a merge; resolve and complete it first — \
             `schema apply` would silently resolve conflicted schema \
             entries by rewriting them"
        );
    }
    let current = snapshot.schema_entries()?;
    let describe = |entry: &SchemaEntry| -> (String, String) {
        match entry {
            SchemaEntry::Label { name, .. } => ("label".into(), name.clone()),
            SchemaEntry::RelType { name, .. } => ("relationship type".into(), name.clone()),
            SchemaEntry::Index { name, .. } => ("index".into(), name.clone()),
        }
    };
    // What a `change` DROPS (blocker 2, PR #246 review): an entry in the
    // document wholly replaces the repository's — a declarative
    // desired-state rule that cuts the other way from the entry-level
    // "never removes" — so the plan must say what an omission is about to
    // strip, or `--dry-run` is no safety net.
    fn dropped_facets(current: &SchemaEntry, desired: &SchemaEntry) -> Vec<String> {
        use acetone_core::model::schema::PropertyType;
        use std::collections::BTreeMap;
        let names = |what: &str, old: &[String], new: &[String]| -> Option<String> {
            let gone: Vec<String> = old
                .iter()
                .filter(|n| !new.contains(n))
                .map(|n| format_label(n))
                .collect();
            (!gone.is_empty()).then(|| format!("{what} ({})", gone.join(", ")))
        };
        let types_gone = |old: &BTreeMap<String, PropertyType>,
                          new: &BTreeMap<String, PropertyType>|
         -> Option<String> {
            let gone: Vec<String> = old
                .keys()
                .filter(|p| !new.contains_key(*p))
                .map(|p| format_label(p))
                .collect();
            (!gone.is_empty()).then(|| format!("types ({})", gone.join(", ")))
        };
        match (current, desired) {
            (SchemaEntry::Label { def: c, .. }, SchemaEntry::Label { def: d, .. }) => {
                let mut out = Vec::new();
                out.extend(types_gone(c.types(), d.types()));
                out.extend(names("required", c.exists(), d.exists()));
                out.extend(names("unique", c.unique(), d.unique()));
                if c.is_surrogate() && !d.is_surrogate() {
                    out.push("surrogate".to_owned());
                }
                out
            }
            (SchemaEntry::RelType { def: c, .. }, SchemaEntry::RelType { def: d, .. }) => {
                let mut out = Vec::new();
                if c.discriminator().is_some() && d.discriminator().is_none() {
                    out.push("discriminator".to_owned());
                }
                out.extend(types_gone(c.types(), d.types()));
                out.extend(names("required", c.exists(), d.exists()));
                out
            }
            _ => Vec::new(),
        }
    }

    let mut to_stage: Vec<&SchemaEntry> = Vec::new();
    let mut unchanged = 0usize;
    for entry in &desired {
        let (kind, name) = describe(entry);
        let existing = current
            .iter()
            .find(|c| describe(c) == (kind.clone(), name.clone()));
        if let SchemaEntry::RelType { name, def } = entry
            && existing != Some(entry)
        {
            acetone_core::graph::constraints::check_rel_type_def(name, def)?;
        }
        match existing {
            None => {
                on_plan(format!("{kind} {}: add", format_label(&name)));
                to_stage.push(entry);
            }
            Some(c) if *c == *entry => {
                unchanged += 1;
            }
            Some(c) => {
                let drops = dropped_facets(c, entry);
                if drops.is_empty() {
                    on_plan(format!("{kind} {}: change", format_label(&name)));
                } else {
                    on_plan(format!(
                        "{kind} {}: change (drops {})",
                        format_label(&name),
                        drops.join(", ")
                    ));
                }
                to_stage.push(entry);
            }
        }
    }
    let untouched = current
        .iter()
        .filter(|c| {
            let key = describe(c);
            !desired.iter().any(|d| describe(d) == key)
        })
        .count();
    if unchanged > 0 {
        on_plan(format!("{unchanged} unchanged"));
    }
    if untouched > 0 {
        on_plan(format!(
            "{untouched} in the repository but not in the document: left as-is"
        ));
    }

    if dry_run {
        return Ok(SchemaApplyOutcome::DryRun);
    }
    if to_stage.is_empty() {
        return Ok(SchemaApplyOutcome::NothingToApply);
    }

    // Blocker 1 (PR #246 review): the require/unique backfill check
    // (acetone-9gw) is CLI-side in declare_label, NOT at the save
    // chokepoint — apply must run it too or it is a second declaration
    // path with the guard missing (spec §2: a declaration existing data
    // violates is refused, merge being the only exception). Chokepoint
    // relocation is filed separately.
    for entry in &to_stage {
        if let SchemaEntry::Label { name, def } = entry {
            let violations = acetone_core::graph::constraints::check_label(&snapshot, name, def)?;
            if !violations.is_empty() {
                bail!(
                    "cannot apply label {}: existing data violates the declared \
                     constraints (nothing was applied) — {}",
                    format_label(name),
                    acetone_core::graph::constraints::ConstraintViolations(violations)
                );
            }
        }
    }

    let mut txn = repo.begin_write()?;
    for entry in &to_stage {
        txn.put_schema(entry)?;
    }
    // One save: a declare-time refusal (type backfill, key/discriminator
    // stability) rejects the whole document.
    txn.save()
        .context("applying the schema document (nothing was applied)")?;
    Ok(SchemaApplyOutcome::Applied(to_stage.len()))
}

/// The `acetone schema --json` document, shared by the CLI and the
/// daemon's `schema` verb (acetone-ezyj) — structural parity, the
/// StatusFacts precedent: one builder, two surfaces.
pub(crate) fn schema_document(entries: &[acetone_core::model::schema::SchemaEntry]) -> Json {
    use acetone_core::model::schema::SchemaEntry;
    let mut labels: Vec<(&str, &acetone_core::model::schema::LabelDef)> = Vec::new();
    let mut rel_types: Vec<(&str, &acetone_core::model::schema::RelTypeDef)> = Vec::new();
    let mut indexes: Vec<(&str, &acetone_core::model::schema::IndexDef)> = Vec::new();
    for entry in entries {
        match entry {
            SchemaEntry::Label { name, def } => labels.push((name, def)),
            SchemaEntry::RelType { name, def } => rel_types.push((name, def)),
            SchemaEntry::Index { name, def } => indexes.push((name, def)),
        }
    }
    let strings = |names: &[String]| -> Json {
        Json::Array(names.iter().map(|n| Json::String(n.clone())).collect())
    };
    let label_json: Vec<Json> = labels
        .iter()
        .map(|(name, def)| {
            json!({
                "name": name,
                "key": strings(def.key()),
                "types": Json::Object(
                    def.types()
                        .iter()
                        .map(|(p, t)| (p.clone(), Json::String(t.as_str().to_owned())))
                        .collect(),
                ),
                "required": strings(def.exists()),
                "unique": strings(def.unique()),
                "surrogate": def.is_surrogate(),
            })
        })
        .collect();
    // Objects since acetone-7qw.12 (previously bare name strings — the
    // --json shape is explicitly unstable pre-1.0; CHANGELOG notes it).
    let rel_json: Vec<Json> = rel_types
        .iter()
        .map(|(name, def)| {
            json!({
                "name": name,
                // Complete shape in one break (PR #243 review minor 8):
                // discriminator and required ride along now rather than
                // forcing a second --json change later.
                "discriminator": match def.discriminator() {
                    Some(d) => Json::String(d.to_owned()),
                    None => Json::Null,
                },
                "types": Json::Object(
                    def.types()
                        .iter()
                        .map(|(p, t)| (p.clone(), Json::String(t.as_str().to_owned())))
                        .collect(),
                ),
                "required": strings(def.exists()),
            })
        })
        .collect();
    let index_json: Vec<Json> = indexes
        .iter()
        .map(|(name, def)| {
            json!({
                "name": name,
                "label": def.label(),
                "properties": strings(def.properties()),
            })
        })
        .collect();
    json!({
        "labels": label_json,
        "relationship_types": rel_json,
        "indexes": index_json,
    })
}

pub(crate) fn schema(
    repo_path: &Path,
    graph: Option<&str>,
    at: Option<&str>,
    json: bool,
) -> Result<()> {
    use acetone_core::model::schema::SchemaEntry;

    let repo = open(repo_path, graph)?;
    let snapshot = match at {
        Some(refspec) => repo
            .snapshot(refspec)
            .with_context(|| format!("reading schema at {refspec:?}"))?,
        None => repo.workspace_snapshot()?,
    };
    let entries = snapshot.schema_entries()?;

    // Partition the entries by kind. `schema_entries()` returns them in the
    // schema map's key order, which is grouped and sorted by (kind, name); we
    // keep that order within each group.
    let mut labels: Vec<(&str, &acetone_core::model::schema::LabelDef)> = Vec::new();
    let mut rel_types: Vec<(&str, &acetone_core::model::schema::RelTypeDef)> = Vec::new();
    let mut indexes: Vec<(&str, &acetone_core::model::schema::IndexDef)> = Vec::new();
    for entry in &entries {
        match entry {
            SchemaEntry::Label { name, def } => labels.push((name, def)),
            SchemaEntry::RelType { name, def } => rel_types.push((name, def)),
            SchemaEntry::Index { name, def } => indexes.push((name, def)),
        }
    }

    if json {
        emit_json(&schema_document(&entries));
        // The document is what `schema apply` reads, so the mark is not in it.
        for (name, def) in &rel_types {
            if !def.exists().is_empty() {
                errln!(
                    "note: the required properties of relationship type {} are not enforced",
                    format_label(name)
                );
            }
        }
        return Ok(());
    }

    if entries.is_empty() {
        outln!("(no schema declared)");
        return Ok(());
    }

    // A parenthesised, comma-separated list of names, each escaped through
    // format_label — schema names can be hostile-clone data.
    let name_list = |names: &[String]| -> String {
        let parts: Vec<String> = names.iter().map(|n| format_label(n)).collect();
        format!("({})", parts.join(", "))
    };

    outln!("Labels");
    if labels.is_empty() {
        outln!("  (none)");
    } else {
        // Pad the (escaped) label names to a common width so the clauses line
        // up; cap the padding so one long name cannot push everything out.
        let width = labels
            .iter()
            .map(|(name, _)| format_label(name).chars().count())
            .max()
            .unwrap_or(0)
            .min(24);
        for (name, def) in &labels {
            let mut clauses = vec![format!("key {}", name_list(def.key()))];
            if def.is_surrogate() {
                clauses.push("surrogate".to_owned());
            }
            if !def.types().is_empty() {
                // `property: type` pairs, in the def's canonical order. The
                // type name is acetone's own; the property name is
                // schema-controlled, so it goes through format_label.
                let pairs: Vec<String> = def
                    .types()
                    .iter()
                    .map(|(property, ty)| format!("{}: {}", format_label(property), ty.as_str()))
                    .collect();
                clauses.push(format!("types ({})", pairs.join(", ")));
            }
            if !def.exists().is_empty() {
                clauses.push(format!("required {}", name_list(def.exists())));
            }
            if !def.unique().is_empty() {
                clauses.push(format!("unique {}", name_list(def.unique())));
            }
            outln!(
                "  {:<width$}  {}",
                format_label(name),
                clauses.join("  "),
                width = width
            );
        }
    }

    outln!("Relationship types");
    if rel_types.is_empty() {
        outln!("  (none)");
    } else {
        for (name, def) in &rel_types {
            let mut clauses: Vec<String> = Vec::new();
            if let Some(disc) = def.discriminator() {
                clauses.push(format!("discriminator {}", format_label(disc)));
            }
            if !def.types().is_empty() {
                // Same `property: type` rendering as labels (acetone-7qw.12).
                let pairs: Vec<String> = def
                    .types()
                    .iter()
                    .map(|(property, ty)| format!("{}: {}", format_label(property), ty.as_str()))
                    .collect();
                clauses.push(format!("types ({})", pairs.join(", ")));
            }
            if !def.exists().is_empty() {
                clauses.push(format!(
                    "required {} (not enforced)",
                    name_list(def.exists())
                ));
            }
            if clauses.is_empty() {
                outln!("  {}", format_label(name));
            } else {
                outln!("  {}  {}", format_label(name), clauses.join("  "));
            }
        }
    }

    outln!("Indexes");
    if indexes.is_empty() {
        outln!("  (none)");
    } else {
        let width = indexes
            .iter()
            .map(|(name, _)| format_label(name).chars().count())
            .max()
            .unwrap_or(0)
            .min(24);
        for (name, def) in &indexes {
            outln!(
                "  {:<width$}  on {} {}",
                format_label(name),
                format_label(def.label()),
                name_list(def.properties()),
                width = width
            );
        }
    }

    Ok(())
}

fn migrate(
    repo_path: &Path,
    graph: Option<&str>,
    min_bytes: Option<u32>,
    mask_bits: Option<u32>,
    max_bytes: Option<u32>,
    json: bool,
) -> Result<()> {
    use acetone_core::graph::{Rechunk, rewrite_history};

    let repo = open(repo_path, graph)?;
    // Each unspecified parameter defaults to the repo's current value, so a
    // no-flag `migrate` re-chunks under the same parameters — a repair that
    // leaves every hash unchanged (history-independence) unless a map was
    // not stored in canonical form, never a silent profile change.
    let current = repo
        .workspace_manifest()
        .context("reading the current chunk parameters")?
        .chunk_params;
    let min_bytes = min_bytes.unwrap_or(current.min_bytes());
    let mask_bits = mask_bits.unwrap_or(current.mask_bits());
    let max_bytes = max_bytes.unwrap_or(current.max_bytes());
    let transform = Rechunk::from_raw(min_bytes, mask_bits, max_bytes)
        .context("invalid target chunk parameters")?;
    let report = rewrite_history(&repo, &transform).context("rewriting history")?;
    if json {
        let recovered = report.recovered.as_ref().map(|journal| {
            json!({
                "transform": journal.transform,
                "backup": journal.backup_prefix(repo.namespace()),
            })
        });
        emit_json(&json!({
            "commits_rewritten": report.commits_rewritten,
            "refs_updated": report.refs_updated,
            "tags_rewritten": report.tags_rewritten,
            "backup": report.backup_prefix,
            "recovered": recovered,
        }));
        return Ok(());
    }
    if let Some(journal) = &report.recovered {
        outln!(
            "migrate: finished an interrupted migration ({})",
            journal
                .transform
                .as_deref()
                .map_or("which one is not recorded".into(), sanitise_line)
        );
        if let Some(backup) = journal.backup_prefix(repo.namespace()) {
            outln!("the history before it is kept under {backup}");
        }
    }
    let Some(backup) = &report.backup_prefix else {
        let more = if report.recovered.is_some() {
            "more "
        } else {
            ""
        };
        outln!("migrate: nothing {more}to change");
        return Ok(());
    };
    outln!(
        "migrate: rewrote {} commit(s), updated {} ref(s), rewrote {} annotated tag(s)",
        report.commits_rewritten,
        report.refs_updated,
        report.tags_rewritten
    );
    outln!("the old history is kept under {backup}");
    Ok(())
}

fn gc(repo_path: &Path, graph: Option<&str>, grace_days: Option<u32>, json: bool) -> Result<()> {
    let repo = open(repo_path, graph)?;
    let mut options = ConsolidateOptions::default();
    options.expire_unreachable =
        grace_days.map(|days| std::time::Duration::from_secs(u64::from(days) * 24 * 60 * 60));
    let stats = repo
        .gc_with(options)
        .context("consolidating the object store")?;
    if json {
        emit_json(&json!({
            "objects": stats.objects,
            "deltas": stats.deltas,
            "whole": stats.whole,
            "pack_bytes": stats.pack_bytes,
            "pruned_loose": stats.pruned_loose,
            "pruned_packs": stats.pruned_packs,
            "unpacked": stats.unpacked,
            "kept_packs": stats.kept_packs,
            "expired": stats.expired,
            "unexpired": stats.unexpired,
            "expiry_skipped": stats.expiry_skipped,
        }));
        return Ok(());
    }
    let mut notes = String::new();
    if stats.unpacked > 0 {
        notes += &format!("; unpacked {} unreachable object(s)", stats.unpacked);
    }
    if stats.kept_packs > 0 {
        notes += &format!("; kept {} earlier pack(s)", stats.kept_packs);
    }
    outln!(
        "gc: packed {} object(s) ({} delta, {} whole) into {} bytes; \
         pruned {} loose object(s), {} superseded pack(s){notes}",
        stats.objects,
        stats.deltas,
        stats.whole,
        stats.pack_bytes,
        stats.pruned_loose,
        stats.pruned_packs,
    );
    if stats.expired > 0 || stats.unexpired > 0 {
        outln!(
            "deleted {} unreachable object(s); {} kept for now",
            stats.expired,
            stats.unexpired
        );
    }
    if let Some(why) = stats.expiry_skipped {
        outln!("deleted no unreachable objects: {why}");
    }
    Ok(())
}

fn rekey(
    repo_path: &Path,
    graph: Option<&str>,
    label: &str,
    old_key: &str,
    new_key: &str,
    message: &str,
    json: bool,
) -> Result<()> {
    let repo = open(repo_path, graph)?;
    let old = read_key(&repo, label, old_key)?;
    // The key the node will have, whatever is stored: rekeying `1` to `1`
    // replaces an integer in a float key.
    let new = key_readings(&repo.workspace_snapshot()?, label, new_key)?.new?;
    let commit = repo
        .rekey(&old, &new, message)
        .with_context(|| format!("rekeying {}", format_node_key(&old)))?;
    if json {
        let mut document = documents::commit(&commit);
        document["old"] = node_key_to_json(&old);
        document["new"] = node_key_to_json(&new);
        emit_json(&document);
        return Ok(());
    }
    outln!(
        "rekeyed {} -> {} in {}",
        format_node_key(&old),
        format_node_key(&new),
        commit.to_hex()
    );
    Ok(())
}

fn rename_rel_type(
    repo_path: &Path,
    graph: Option<&str>,
    old: &str,
    new: &str,
    merge: bool,
    message: &str,
    json: bool,
) -> Result<()> {
    use acetone_core::graph::repo::RenamePolicy;
    let repo = open(repo_path, graph)?;
    let policy = if merge {
        RenamePolicy::Merge
    } else {
        RenamePolicy::Refuse
    };
    let commit = repo
        .rename_rel_type(old, new, policy, message)
        .with_context(|| format!("renaming relationship type {old:?} to {new:?}"))?;
    if json {
        let mut document = documents::commit(&commit);
        document["old"] = json!(old);
        document["new"] = json!(new);
        emit_json(&document);
        return Ok(());
    }
    outln!(
        "renamed relationship type {} -> {} in {}",
        sanitise_identifier(old),
        sanitise_identifier(new),
        commit.to_hex()
    );
    Ok(())
}

fn put_node(
    repo_path: &Path,
    graph: Option<&str>,
    label: &str,
    key: &str,
    props: &[String],
    json: bool,
) -> Result<()> {
    let repo = open(repo_path, graph)?;
    let node_key = read_key(&repo, label, key)?;
    let def = label_def(&repo.workspace_snapshot()?, label)?;
    let mut properties = BTreeMap::new();
    for raw in props {
        let (name, value) = parse_kv(raw, "--prop")?;
        let declared = def.as_ref().and_then(|def| def.types().get(name).copied());
        let value = read_literal(value, declared).with_context(|| match declared {
            Some(ty) => format!("--prop {} (declared {})", format_label(name), ty.as_str()),
            None => format!("--prop {}", format_label(name)),
        })?;
        // A null property is one that is not there, as in Cypher.
        if value == Value::Null {
            properties.remove(name);
            continue;
        }
        properties.insert(name.to_owned(), value);
    }
    let record = NodeRecord::new(std::iter::empty::<String>(), properties);
    // Constraint guard (acetone-9gw, PR #184 review): plumbing must not
    // bypass what Cypher CREATE and import enforce. Judged against the
    // post-put state with a one-key focus, so an upsert of the same node is
    // never a self-collision. An undeclared label is refused, as Cypher
    // refuses it: its nodes would have no key to be found by (ADR-0094).
    {
        let snapshot = repo.workspace_snapshot()?;
        if def.is_none() {
            bail!(
                "unknown label {} (not declared in the schema): declare it and its key first, \
                 with `acetone declare-label`",
                format_label(label)
            );
        }
        let violations =
            acetone_core::graph::constraints::check_upsert(&snapshot, &node_key, &record)?;
        if !violations.is_empty() {
            bail!(
                "cannot put node {}: {}",
                format_node_key(&node_key),
                acetone_core::graph::constraints::ConstraintViolations(violations)
            );
        }
    }
    let mut txn = repo.begin_write()?;
    txn.put_node(&node_key, &record)?;
    txn.save().context("saving workspace")?;
    if json {
        emit_json(&node_to_json(&node_key, &record));
        return Ok(());
    }
    outln!("put node {}", format_node_key(&node_key));
    Ok(())
}

/// `Label [key, ...]`, escaped — the one place a node key is rendered, used
/// by every command that echoes one.
pub(crate) fn format_node_key(key: &NodeKey) -> String {
    acetone_core::model::display::format_node_key(key)
}

pub(crate) fn format_edge_key(key: &EdgeKey) -> String {
    let base = format!(
        "{} -{}-> {}",
        format_node_key(key.src()),
        format_label(key.rtype()),
        format_node_key(key.dst()),
    );
    // Parallel edges are distinguished by a discriminator; show it when set so
    // two edges between the same endpoints render distinctly (14c.1 note).
    match key.disc() {
        Value::Null => base,
        disc => format!("{base} [{}]", format_value(disc)),
    }
}

fn diff(repo_path: &Path, graph: Option<&str>, from: &str, to: &str, json: bool) -> Result<()> {
    use acetone_core::graph::diff::ChangeKind;
    let repo = open(repo_path, graph)?;
    let diff = repo
        .diff(from, to)
        .with_context(|| format!("diffing {from:?}..{to:?}"))?;

    if json {
        // Node changes first, then edge changes — the same deterministic
        // order the human path prints, mirrored into the `changes` array.
        let node_kind = |kind: ChangeKind| match kind {
            ChangeKind::Added => "node_added",
            ChangeKind::Removed => "node_removed",
            ChangeKind::Modified => "node_modified",
        };
        let rel_kind = |kind: ChangeKind| match kind {
            ChangeKind::Added => "rel_added",
            ChangeKind::Removed => "rel_removed",
            ChangeKind::Modified => "rel_modified",
        };
        let mut changes: Vec<Json> = Vec::new();
        for change in &diff.nodes {
            changes.push(json!({
                "kind": node_kind(change.kind),
                "label": change.key.label(),
                "key": key_tuple_to_json(change.key.key()),
            }));
        }
        for change in &diff.edges {
            let mut fields = edge_key_to_json(&change.key);
            fields.insert("kind".to_owned(), json!(rel_kind(change.kind)));
            changes.push(Json::Object(fields));
        }
        emit_json(&json!({
            "from": from,
            "to": to,
            "changes": changes,
        }));
        return Ok(());
    }

    // `+` added, `-` removed, `~` modified — the sign is the change's own
    // meaning, so it reads at a glance and matches the diff graph's labels.
    let sign = |kind: ChangeKind| match kind {
        ChangeKind::Added => '+',
        ChangeKind::Removed => '-',
        ChangeKind::Modified => '~',
    };
    for change in &diff.nodes {
        outln!(
            "{} node {}",
            sign(change.kind),
            format_node_key(&change.key)
        );
    }
    for change in &diff.edges {
        outln!(
            "{} edge {}",
            sign(change.kind),
            format_edge_key(&change.key)
        );
    }
    if diff.is_empty() {
        outln!("(no changes)");
    }
    Ok(())
}

/// `acetone report FROM TO` — the PR-style change report (acetone-zavr.7):
/// the structured document with `--json`, its markdown rendering without.
/// Both come from one builder (`report::build`), so the two renderings can
/// never disagree about what changed.
fn report(repo_path: &Path, graph: Option<&str>, from: &str, to: &str, json: bool) -> Result<()> {
    let repo = open(repo_path, graph)?;
    let doc = crate::report::build(&repo, from, to)?;
    if json {
        emit_json(&doc);
    } else {
        // The rendering already escapes what comes from the graph, so the
        // daemon gives the same text. Sanitising each line is the terminal
        // boundary every human path has, whatever it is given.
        let md = crate::report::render_markdown(&doc);
        for line in md.trim_end().lines() {
            outln!("{}", sanitise_line(line));
        }
    }
    Ok(())
}

fn get_node(
    repo_path: &Path,
    graph: Option<&str>,
    label: &str,
    key: &str,
    json: bool,
) -> Result<()> {
    let repo = open(repo_path, graph)?;
    let node_key = read_key(&repo, label, key)?;
    let snapshot = repo.workspace_snapshot()?;
    match snapshot.get_node(&node_key)? {
        // Absence is a non-zero exit so scripts can detect it. On the JSON
        // path, emit `null` to stdout first (so a script can parse it) and
        // still exit non-zero; the human path leaves stdout empty. Either
        // way the error goes to stderr as `error: not found`.
        None => {
            if json {
                emit_json(&Json::Null);
            }
            return Err(Failure::after_result(Exit::Failed, "not found").into());
        }
        Some(record) => {
            if json {
                emit_json(&node_to_json(&node_key, &record));
                return Ok(());
            }
            // Echo the key that was looked up, not the raw argument.
            outln!("node: {}", format_node_key(&node_key));
            // Secondary labels are repository-controlled and content-
            // unvalidated: escape each like every other label.
            let labels: Vec<String> = record
                .secondary_labels()
                .iter()
                .map(|l| format_label(l))
                .collect();
            outln!("secondary_labels: [{}]", labels.join(", "));
            outln!("properties:");
            for (name, value) in record.properties() {
                outln!("  {}: {}", format_label(name), format_value(value));
            }
        }
    }
    Ok(())
}

/// A node's identity as a JSON object.
fn node_key_to_json(key: &NodeKey) -> Json {
    json!({ "label": key.label(), "key": key_tuple_to_json(key.key()) })
}

/// A relationship's identity as the fields of a JSON object.
fn edge_key_to_json(key: &EdgeKey) -> serde_json::Map<String, Json> {
    let mut fields = serde_json::Map::new();
    fields.insert("rel_type".to_owned(), json!(key.rtype()));
    fields.insert("src".to_owned(), node_key_to_json(key.src()));
    fields.insert("dst".to_owned(), node_key_to_json(key.dst()));
    fields.insert("disc".to_owned(), value_to_json(key.disc()));
    fields
}

/// A node's identity and record as a JSON object, shared by `get-node` and
/// `list-nodes`.
fn node_to_json(key: &NodeKey, record: &NodeRecord) -> Json {
    let secondary: Vec<Json> = record
        .secondary_labels()
        .iter()
        .map(|l| Json::String(l.clone()))
        .collect();
    let properties: serde_json::Map<String, Json> = record
        .properties()
        .iter()
        .map(|(name, value)| (name.clone(), value_to_json(value)))
        .collect();
    json!({
        "label": key.label(),
        "key": key_tuple_to_json(key.key()),
        "secondary_labels": secondary,
        "properties": Json::Object(properties),
    })
}

fn put_edge(
    repo: &Repository,
    (src_label, src_key): (&str, &str),
    rtype: &str,
    (dst_label, dst_key): (&str, &str),
    disc: Option<&str>,
    autodeclare: bool,
    json: bool,
) -> Result<()> {
    use acetone_core::model::schema::{RelTypeDef, SchemaEntry};
    // Everything below is read from the workspace this transaction locked.
    let mut txn = repo.begin_write()?;
    let src = read_key(repo, src_label, src_key)?;
    let dst = read_key(repo, dst_label, dst_key)?;
    let snapshot = repo.workspace_snapshot()?;
    let def = rel_type_def(&snapshot, rtype)?;
    let coined = def.is_none();
    if coined {
        // Its declaration may be one of the merge's conflicts, which a new one
        // would settle (ADR-0060).
        if snapshot.merge_in_progress() {
            return Err(
                anyhow::Error::from(GraphError::MergeInProgress).context(format!(
                    "relationship type {} is not declared, and its declaration may be one of the \
                 merge's conflicts: finish the merge, then declare it if it is still not \
                 declared",
                    format_label(rtype)
                )),
            );
        }
        if !autodeclare {
            bail!(
                "unknown relationship type {0} (not declared in the schema): declare it \
                 first, with `acetone declare-rel-type {0}`, or give --autodeclare",
                format_label(rtype)
            );
        }
        let def = RelTypeDef::new(None, BTreeMap::new(), [])?;
        txn.put_schema(&SchemaEntry::RelType {
            name: rtype.to_owned(),
            def,
        })?;
    }
    let disc = edge_discriminator(def.as_ref(), rtype, disc)?;
    let integer = match acetone_core::model::coerce::equal_number(&disc) {
        Some(integer @ Value::Int(_)) => Some(integer),
        _ => None,
    };
    let mut edge_key = EdgeKey::new(src, rtype, dst, disc).context("building edge key")?;
    let record = EdgeRecord::new(BTreeMap::new());
    txn.put_edge(&edge_key, &record)?;
    txn.save().context("saving workspace")?;
    if coined {
        errln!("autodeclared relationship type {}", format_label(rtype));
    }
    // One stored under an integer discriminator keeps it (ADR-0116).
    if let Some(integer) = integer
        && repo.workspace_snapshot()?.get_edge(&edge_key)?.is_none()
    {
        let (src, dst) = (edge_key.src().clone(), edge_key.dst().clone());
        edge_key = EdgeKey::new(src, rtype, dst, integer).context("building edge key")?;
    }
    if json {
        emit_json(&Json::Object(edge_key_to_json(&edge_key)));
        return Ok(());
    }
    outln!("put edge {}", format_edge_key(&edge_key));
    Ok(())
}

/// What the schema says of the relationship type `rtype`, if it declares it.
fn rel_type_def(
    snapshot: &acetone_core::Snapshot<'_>,
    rtype: &str,
) -> Result<Option<acetone_core::model::schema::RelTypeDef>> {
    use acetone_core::model::schema::SchemaEntry;
    Ok(snapshot
        .schema_entries()?
        .into_iter()
        .find_map(|entry| match entry {
            SchemaEntry::RelType { name, def } if name == rtype => Some(def),
            _ => None,
        }))
}

/// The discriminator of a relationship of type `rtype`, by the rule Cypher and
/// `import` follow (spec §2): a type that declares one needs a value, and no
/// other type takes one.
fn edge_discriminator(
    def: Option<&acetone_core::model::schema::RelTypeDef>,
    rtype: &str,
    given: Option<&str>,
) -> Result<Value> {
    use acetone_core::model::schema::PropertyType;
    let declared = def.and_then(|def| Some((def.discriminator()?, def)));
    let ((name, def), given) = match (declared, given) {
        (None, None) => return Ok(Value::Null),
        (None, Some(_)) => bail!(
            "relationship type {rtype:?} declares no discriminator, so its relationships \
             cannot carry one: declare one with `schema apply`, or leave out --disc"
        ),
        (Some((name, _)), None) => bail!(
            "relationship type {rtype:?} declares discriminator property {name:?}: give \
             its value with --disc"
        ),
        (Some(declared), Some(given)) => (declared, given),
    };
    let declared = def.types().get(name).copied();
    if !matches!(
        declared,
        None | Some(
            PropertyType::Bool | PropertyType::Int | PropertyType::Float | PropertyType::String
        )
    ) {
        bail!(
            "discriminator property {name:?} of relationship type {rtype:?} is declared \
             with a type that cannot form relationship identity: discriminators must be \
             boolean, integer, float or string"
        );
    }
    let value = read_literal(given, declared)
        .with_context(|| format!("reading the discriminator {name:?}"))?;
    if value == Value::Null {
        bail!("discriminator property {name:?} of relationship type {rtype:?} cannot be null");
    }
    Ok(value)
}

fn list_nodes(
    repo_path: &Path,
    graph: Option<&str>,
    label: Option<&str>,
    json: bool,
) -> Result<()> {
    let repo = open(repo_path, graph)?;
    let snapshot = repo.workspace_snapshot()?;
    let nodes = match label {
        Some(label) => snapshot
            .nodes_of_label(label)?
            .collect::<Result<Vec<_>, _>>()?,
        None => snapshot.nodes()?,
    };
    if json {
        let rows: Vec<Json> = nodes
            .iter()
            .map(|(key, record)| node_to_json(key, record))
            .collect();
        emit_json(&Json::Array(rows));
        return Ok(());
    }
    for (key, _record) in &nodes {
        outln!("{}", format_node_key(key));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use acetone_core::graph::fsck::{FindingKind, Severity};

    #[test]
    fn a_finding_shows_an_invisible_character_in_its_index_and_file() {
        let finding = with_visible_names(&Finding {
            severity: Severity::Advisory,
            kind: FindingKind::IndexInconsistency,
            origin: Origin::File {
                path: "a\u{200b}b".into(),
            },
            map: Some(MapId::Index("by\u{200b}name".to_owned())),
            chunk: None,
            detail: "wrong".to_owned(),
            stands_for: 1,
        });
        assert_eq!(
            finding.to_string(),
            "[advisory] file a\\u{200b}b / index by\\u{200b}name: wrong"
        );
    }
}
