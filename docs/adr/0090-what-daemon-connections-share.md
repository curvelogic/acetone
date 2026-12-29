# ADR-0090: What the daemon's connections share, and how slow a peer may be

*Status: accepted — agent decision within Phase 14 (ADR-0084), on the
owner's answer to the 0.8.0 review · Date: 2026-12-29 · Amends ADR-0074*

## Context

ADR-0074 bounds two things: the connections open, and the requests
executing. A request took its execution permit when its first frame had
arrived and gave it up after its last reply, so the pace of one client
decided when the next was served. Timeouts applied to one read or write.
The memory that frames need was not bounded over all connections.

## Decision

- **An execution permit covers execution and the reply.** A payload verb
  receives its chunks first. Payloads have their own bound, eight, and so
  have `status` and `schema`, four.
- **A peer must keep up over a whole message**: 30 seconds of waiting, and a
  second more for each 64 KiB moved. No single wait is over about 30 seconds.
  This is what limits how long a reply can hold its permit. The reply keeps
  the permit because the result is in memory until it has been sent. Replies
  are written 16 KiB at a time, because the system's own timeout starts again
  whenever a reader takes part of a write.
- **Large frames share 64 MiB as text and 256 MiB as parsed values.** A frame
  over 128 KiB takes its size before its body is read. One that needs over
  1 MiB once parsed then takes that from the second budget, estimated from
  its text, because JSON made of tiny objects grows about a hundred times.
  Shares go back when the request has been served. A frame that would need
  more than the second budget gets all of it, alone. The two are apart so
  that two large requests cannot each hold what the other waits for. The
  request that opens a payload keeps its share while its chunks arrive, so
  one large enough to take most of a budget can leave no room for large
  chunks of its own; it is then answered `busy`. Such requests are small in
  practice. Other frames never wait.
- **Waiting is bounded.** A payload or large frame with no place within the
  timeout is answered `busy`, and the connection closes, because what
  follows on it is not a request.
- **Streamed imports wait on disk inside the git directory**, not in the
  shared temporary directory, which may be memory. The daemon clears that
  directory when it starts; the exclusivity lock (ADR-0077) means that no
  other daemon is using it.
- **`--socket` removes only a socket that refuses connections**, and at
  exit only the socket it made.

## Consequences

- A client that produces an import slower than 64 KiB a second, after its
  first 30 seconds, is disconnected. It should collect the data first.
- The numbers are constants, not options, until someone needs another value.
- Over stdio there is one peer, the parent, and none of the timing applies.
- Rejected: smaller frames for requests than for chunks. Query parameters are
  the way to pass bulk data, and they travel in the request.
