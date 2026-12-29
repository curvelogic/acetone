# ADR-0092: A clone's branches are its graph

*Status: accepted (Phase 14, `acetone-dxhx.3`) · Date: 2026-12-29 · Amends: ADR-0050*

## Context

ADR-0050 lets `open` find a co-tenant graph by its marker ref, and `init
--co-tenant` refused only where the marker was. A clone copies branches, not
always the marker. In an ordinary clone the graph's branches arrive as
remote-tracking refs; in a bare clone, as local branches. In both, `init` took
the graph's own name and put an empty workspace over the graph, which then
looked empty.

`attach` is the command for a clone, but it read remote-tracking refs alone. A
bare clone has none, so it refused there, and `init` was all that seemed to
work. A mirror clone copies the marker too, but copies the graph's `HEAD` as
the commit it stood for. The graph opened with no current branch, no command
could commit to it, and `attach` refused.

## Decision

1. **`init --co-tenant` refuses a graph name that has branches**, local or
   remote-tracking (`GraphError::GraphBranchesExist`), before it writes
   anything. The error names one of them, and `attach`, and says that another
   name starts a new graph. A remote-tracking branch counts because the graph
   shown would be just as empty, and its first commit could reach the remote
   only by overwriting the real one. A remote's name may contain `/`, so both
   commands match these refs against the configured remotes' names first.
2. **`attach` adopts local branches** where no remote carries the graph. The
   rules are those for a remote: several graphs need `--graph`, a reserved name
   (ADR-0085) is attached only when named, and `main` must exist. Without
   `--graph`, local graphs are candidates only when no remote carries any
   graph, so a graph kept only in this repository does not make a working
   `attach` ambiguous.
3. **A `HEAD` that holds a commit goes back on a branch at that commit**:
   `main` if it is there, else the only branch that is. What the graph shows
   does not change. With no such branch, or several, `attach` refuses and names
   `checkout`. No acetone command detaches a co-tenant `HEAD`, so this undoes a
   mirror clone and not a choice; a `HEAD` on any branch is still never moved.

## Consequences

- Starting again under a name whose old branches remain now needs those
  branches deleted, remote-tracking ones too, or another name.
- A code branch called `acetone/<graph>/…` stops `init` using that graph name.
  It would have been in the graph's own namespace.
- `AttachOutcome::remote` is `None` when local branches were adopted.
- The on-disk format does not change.
