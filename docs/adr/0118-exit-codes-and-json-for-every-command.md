# ADR-0118: Exit codes, and JSON for the commands that write

*Status: accepted (Phase 14, `acetone-rrbj.7`) · Date: 2026-12-30*

## Context

Every failure exited 1, so a script could not tell a merge that stopped on
conflicts from an unknown ref, or a lock that would soon be free from a mistake.
Only the commands that read took `--json`: a script had to pick a commit's hash
out of a sentence. A shell given a script on its standard input exited 0
whatever had failed.

## Decision

1. **Five codes beside 0.** 1 is any failure with no code of its own, 2 a usage
   error (`clap`'s code), 3 conflicts left (by `merge`, or in the way of
   `commit`), 4 errors found by `fsck`, and 5 another writer at work, where the
   same command may succeed if run again. A script needs to act differently on
   3, 4 and 5; a finer split belongs in the `kind` below.
2. **The commands that write take `--json`.** Where the daemon has a verb of the
   same name, the document is the daemon's `ok` object, built by the same code.
   `fsck` adds its findings, which the daemon streams, and `resolve` the
   violations left. `init`, `attach`, `import`, `export` and `schema apply` stay
   without it.
3. **A `--json` command that fails prints `{"error": {"kind", "message"}}`** on
   stdout, with the daemon's kinds, or `other`. stderr is as before. Where the
   failure is itself a result, the result is all that is printed: `null` for a
   node that is not found, the conflicts of a merge, the findings of `fsck`.
4. **A shell with piped input runs all of it and then exits 1 if anything
   failed.** Stopping at the first failure would change what existing scripts
   do to the graph.
5. **Exit 0 when the reader of stdout goes away stays**, as `acetone log | head`
   must not fail. It is documented, since it can hide a 3 or a 4.

## Consequences

- A script that tests for exactly 1 after `merge`, `commit` or `fsck` must
  change. One that tests for not 0 is unaffected. A script that pipes
  statements to `acetone shell` under `set -e` now stops if one of them fails.
- `get-node --json` and the other reading commands also print an error document
  where stdout used to stay empty.
- A lock left by a dead process also exits 5, and does not go away by itself.
  The message names the file to remove.
