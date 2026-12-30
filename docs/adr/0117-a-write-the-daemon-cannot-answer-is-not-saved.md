# ADR-0117: A write the daemon cannot answer is not saved

*Status: accepted (agent decision within Phase 14) · Date: 2026-12-30 ·
Amends: ADR-0074*

## Context

The daemon ran a write, saved it, and only then turned its rows into frames. A
row over the 16 MiB frame cap was answered with `result-too-large`, by which
time the write was in the workspace. `docs/protocol.md` said so, and the message
differed, but the reply had the shape of every refusal, and a client that
retries after an error writes twice. Two other replies could fail in the same
place: any reply to a request with a very long `id`, which each frame repeats,
and a merge's list of conflicts. Those ended the connection with no reply.

On SIGTERM, a connection waiting for its next request was waited for in turn, so
one idle client held up a restart for the whole grace period of 30 seconds.

## Decision

**A write's rows are made into frames before it is saved, and one that does not
fit refuses the write.** An error in answer to a `query` then always means that
nothing was saved.

- **The library gives the place to look.** `Session::run_checked` hands the
  whole result of a write to the caller's check, when the write is ready to be
  saved. A field in the error saying
  "saved" was the other choice. It would leave every client to know the field,
  and the rows would still be lost.
- **Rows are encoded twice**, once to look and once to send, for writes only.
  Keeping the first encoding would hold a second copy of the whole result.
- **A read is not checked.** Nothing is lost when it fails part of the way.
- **An advisory is cut short at 1 MiB**, for a read too, and says so. A query
  that names very many undeclared properties can bring a longer one. It is a
  note, and no reason to refuse the write.
- **An `id` takes at most 1 KiB as JSON.** Then every frame that follows a
  query's save fits: its rows are checked, its advisories are bounded, and its
  `ok` holds only counts.
- **A list of conflicts that does not fit is a `report` error**, which the
  protocol already defines as "the merge is in progress; list them another
  way". Undoing the merge instead would leave no way to do a large one.

**A drain ends the wait for a request.** A connection waits for the first byte
of a request in steps of 200 ms, and between steps looks whether the daemon is
draining. What has arrived by then is served. Shutting the socket for reading
from the signal's thread would wake at once, but could cut a request that was
half sent.

## Consequences

- A client that sends a request at the moment of the signal may find the
  connection closed. That was always possible, once the grace period was over.
- A connection lost before its terminal frame still leaves the client not
  knowing whether a write was saved: only an error frame says that it was not.
- An idle connection wakes the daemon five times a second.
