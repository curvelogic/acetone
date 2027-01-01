# ADR-0144: The spec describes 0.8.0, and has no per-key `resolve`

*Status: accepted (Phase 14, `acetone-smvq.4`) · Date: 2027-01-01 · Amends: ADR-0020*

## Context

Changes in this phase each updated the sentences of `docs/acetone-02-spec.md`
that they touched, but the text around them still described v0.1: a draft to be
hardened, one graph in a repository, one writer in a repository, a workspace
ref with the name that ADR-0014 replaced, half the commands, and no daemon.

It also specified `acetone resolve <key>`. No version has had it. `resolve`
takes `--all-ours` or `--all-theirs`, for everything in conflict.

## Decision

1. **The spec describes what 0.8.0 does**, in its own words and not as changes
   since v0.1. ADRs and the changelog hold the history. Apart from point 3, no
   behaviour and no decision changes here.
2. **Where a page is generated or checked by a test, the spec points to it**:
   the command reference for flags, `docs/conformance.md` for the TCK figure,
   `docs/protocol.md` for the daemon's messages. The spec names every command,
   and keeps the rules.
3. **`resolve <key>` leaves the spec.** One conflict is settled by writing the
   value that is wanted, which settles the property it names and no other
   (ADR-0088), or by deleting the node or relationship. `acetone.conflicts()`
   shows all three values to choose from.

## Alternatives

- *Build `resolve <key> --ours|--theirs`.* It would spare copying a value by
  hand, which matters most for a long one, and for a record that one side
  deleted. Nobody has asked for it, and a key needs a form of its own for a
  relationship and for a schema entry. Adding it later breaks nothing.

## Consequences

- To take one side for some conflicts and not others, write those values first,
  then run `resolve` for the rest.
