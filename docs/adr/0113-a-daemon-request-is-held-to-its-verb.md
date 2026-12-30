# ADR-0113: A daemon request is held to what its verb takes

*Status: accepted (agent decision within Phase 14) · Date: 2026-12-30 ·
Amends: ADR-0074*

## Context

The daemon read the parameters it knew and ignored the rest. A value of the
wrong type counted as absent. So `schema-apply` with `{"dry_run": "true"}`
applied the schema, `merge` with `{"abort": "true", "refspec": …}` merged, and
a query whose `parameters` was misspelt ran without them. A frame that was not
JSON closed the connection with no reply. An `import` without a `format` was
refused before its payload was read, and the payload was then taken for
requests.

## Decision

**One table names each verb's parameters, their types, those it needs and
those that contradict each other.** A request is held to it before anything
runs, and one that does not fit is `bad-request`. The fields beside `params`
are held to `id`, `verb` and `params`, because a misspelt `params` loses all
of them at once.

- **`null` is a wrong type**, but for `author`, where the protocol already
  documents it as the neutral identity. Reading it as absent would be kinder to a client that writes every
  optional field. But a `null` is as often a variable that was never set, and
  with `at` or `dry_run` the request would then do something else.
- **A refused payload verb still reads its payload**, then answers. The
  connection stays in step and usable.
- **A frame that cannot be read is answered, and the connection closes.** It
  may have been part of a payload, so what follows cannot be told apart.
- **A chunk frame outside a payload closes the connection** too. It follows a
  verb that was not known to take a payload, and an answer to each chunk would
  put every later reply out of step.

The protocol major stays 1. A request that was right before means the same
now, and 0.8 already has breaking changes under that major, listed in
`docs/protocol.md`. A client that relied on being ignored finds out at once,
and from the message.

## Consequences

- A client newer than its daemon is refused when it sends a parameter that the
  daemon does not know, where it was ignored. It can tell from the hello's
  `version`.
- A new parameter is a line in the table. The tests walk the table, so it is
  tested for wrong types without more work.
- A name given twice in one JSON object is still not seen: the parser keeps
  the last.
