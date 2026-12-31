//! The query resource governor (ADR-0036, bead acetone-iq6).
//!
//! The read/write executor is a materialised clause pipeline, so a single
//! untrusted query can drive unbounded CPU or memory — an unbounded
//! variable-length `MATCH (a)-[*]->(b)` over a dense graph, or a huge
//! `range(0, N)`. The governor bounds that with a **deterministic work
//! budget** as the canonical cap: the same query over the same graph
//! charges the same work and yields the same success or error on every
//! machine, which is what makes the caps property-testable and lets the
//! frozen 0.2 library API promise reproducible behaviour. Wall-clock time is
//! an optional, off-by-default backstop for the library-embedding case.
//!
//! One [`Governor`] is constructed per query at the single execution funnel
//! and threaded into every [`crate::exec::eval::EvalCtx`] by shared
//! reference. Its counters are interior-mutable ([`Cell`]) because the
//! executor is single-threaded and `EvalCtx` is rebuilt per clause — the
//! budget must outlive each context, so it cannot be a value field.

use std::cell::Cell;
use std::time::{Duration, Instant};

use crate::exec::eval::{ExecError, ResourceLimit};
use crate::span::Span;

/// The public, governed configuration surface (frozen at the 0.2 gate). Every
/// field is an inclusive cap: a query may reach it but not exceed it.
///
/// **Non-exhaustive from 0.4.** New caps are added as new ways to spend
/// resources appear — `max_scanned_candidates` arrived with ADR-0064 — and
/// each addition used to break every downstream struct literal. Build one
/// from [`QueryLimits::default`] or [`QueryLimits::unbounded`] and adjust it
/// with the `with_*` methods, and a new cap is then a non-event for your
/// build:
///
/// ```
/// use acetone_cypher::exec::QueryLimits;
///
/// let limits = QueryLimits::default().with_max_result_rows(1_000);
/// assert_eq!(limits.max_result_rows, 1_000);
/// ```
///
/// Fields stay public for *reading* — only construction and exhaustive
/// destructuring are closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct QueryLimits {
    /// Canonical deterministic odometer: total charged work across the query
    /// (one unit per produced row, per expansion hop, per collection cell).
    /// This is the backstop that no other cap can slip past.
    pub max_work_units: u64,
    /// The most rows a query may return. The rows its clauses pass on to one
    /// another are not counted: `max_work_units` and `max_memory_bytes` bound
    /// those (ADR-0104).
    pub max_result_rows: u64,
    /// Cumulative variable-length / expansion hops over the whole query.
    pub max_expansion_steps: u64,
    /// Cumulative anchor candidates examined over the whole query — the
    /// budget for scanning, kept separate from expansion so a legitimate
    /// nested-loop join is not rejected by a budget sized for edge
    /// traversal (PR #219 review).
    pub max_scanned_candidates: u64,
    /// The largest a single list/collection (e.g. `range()`) may be.
    pub max_collection_len: u64,
    /// The most memory the query's own rows and values may hold at once, in
    /// bytes. An estimate from fixed per-value sizes, not a measurement, so
    /// it is the same on every machine (ADR-0087).
    pub max_memory_bytes: u64,
    /// Optional wall-clock backstop. `None` (the default) keeps the default
    /// execution path deterministic and free of clock reads.
    pub wall_clock: Option<Duration>,
}

impl Default for QueryLimits {
    /// Generous defaults: realistic registry/lab-graph queries run orders of
    /// magnitude under them. The ceilings are deterministic *work* bounds,
    /// not time bounds: on the in-memory executor the known pathologies trip
    /// in well under a second, but over the store-backed source a scanned
    /// candidate is a full node materialisation (measured 30–47 µs each), so
    /// exhausting `max_scanned_candidates` can take minutes of bounded work
    /// before the typed error (acetone-7qw.7 tracks re-denominating the
    /// budget in store work; `wall_clock` is the opt-in backstop meanwhile).
    /// Validated by the property/fuzz regime, not asserted here.
    fn default() -> Self {
        QueryLimits {
            max_work_units: 100_000_000,
            max_scanned_candidates: 20_000_000,
            max_result_rows: 1_000_000,
            max_expansion_steps: 1_000_000,
            max_collection_len: 10_000_000,
            max_memory_bytes: 4 << 30,
            wall_clock: None,
        }
    }
}

impl QueryLimits {
    /// Effectively-unbounded limits, for callers and tests that deliberately
    /// opt out of governing (e.g. an operator running their own trusted query
    /// who wants no ceiling). Still deterministic — no wall clock.
    pub fn unbounded() -> Self {
        QueryLimits {
            max_work_units: u64::MAX,
            max_result_rows: u64::MAX,
            max_expansion_steps: u64::MAX,
            max_scanned_candidates: u64::MAX,
            max_collection_len: u64::MAX,
            max_memory_bytes: u64::MAX,
            wall_clock: None,
        }
    }

    /// Set the canonical work-unit odometer cap — the backstop no other cap
    /// can slip past.
    pub fn with_max_work_units(mut self, units: u64) -> Self {
        self.max_work_units = units;
        self
    }

    /// Set the most rows a query may return.
    pub fn with_max_result_rows(mut self, rows: u64) -> Self {
        self.max_result_rows = rows;
        self
    }

    /// Set the cumulative variable-length / expansion hop cap.
    pub fn with_max_expansion_steps(mut self, steps: u64) -> Self {
        self.max_expansion_steps = steps;
        self
    }

    /// Set the cumulative anchor-candidate (scanning) cap, kept separate from
    /// expansion so a legitimate nested-loop join is not rejected by a budget
    /// sized for edge traversal (ADR-0064).
    pub fn with_max_scanned_candidates(mut self, candidates: u64) -> Self {
        self.max_scanned_candidates = candidates;
        self
    }

    /// Set the largest a single list/collection may be.
    pub fn with_max_collection_len(mut self, len: u64) -> Self {
        self.max_collection_len = len;
        self
    }

    /// Set the cap on the memory the query's rows and values may hold at
    /// once, in estimated bytes (ADR-0087).
    pub fn with_max_memory_bytes(mut self, bytes: u64) -> Self {
        self.max_memory_bytes = bytes;
        self
    }

    /// Arm (or with `None`, disarm) the optional wall-clock backstop. The
    /// default execution path stays free of clock reads while this is `None`;
    /// the caps above are deterministic *work* bounds, and on a store-backed
    /// source exhausting one can take minutes, so this is the only bound
    /// denominated in time.
    pub fn with_wall_clock(mut self, budget: Option<Duration>) -> Self {
        self.wall_clock = budget;
        self
    }
}

/// Poll the wall clock only once per this many work units, so the backstop
/// (when enabled) costs one `Instant::now()` per stride rather than per charge.
const CLOCK_POLL_STRIDE: u64 = 4096;

/// Bytes held that count as one work unit towards the next clock poll. Large
/// values take time to copy, and the odometer does not see it.
const BYTES_PER_POLL_UNIT: u64 = 256;

/// The most estimated bytes a source may keep to look nodes up by.
const KEPT_BYTE_CAP: u64 = 512 << 20;

/// What bounds the reads that a source makes to answer a lookup, which cannot
/// fail with [`ExecError::ResourceExceeded`]: past either limit the lookup gives
/// no answer, and the scan that follows meets the governor.
#[derive(Clone, Copy)]
pub(crate) struct ReadLimits {
    pub(crate) deadline: Option<Instant>,
    /// The most estimated bytes to keep for later lookups.
    pub(crate) kept_bytes: u64,
}

impl Default for ReadLimits {
    fn default() -> Self {
        ReadLimits {
            deadline: None,
            kept_bytes: KEPT_BYTE_CAP,
        }
    }
}

impl ReadLimits {
    pub(crate) fn out_of_time(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }
}

/// The per-query budget. Charged at every row/hop/collection growth seam;
/// returns [`ExecError::ResourceExceeded`] the moment a cap is crossed, so the
/// executor stops before it hangs or OOMs.
pub struct Governor {
    limits: QueryLimits,
    work: Cell<u64>,
    expansion: Cell<u64>,
    /// Anchor candidates examined across the query.
    scanned: Cell<u64>,
    deadline: Option<Instant>,
    /// Work units, and bytes in [`BYTES_PER_POLL_UNIT`]s, since the last poll.
    since_poll: Cell<u64>,
    /// Estimated bytes of the rows and values alive now.
    held: Cell<u64>,
    /// Estimated bytes of the changes a write has pending. Apart from `held`,
    /// because they outlive every clause.
    pending: Cell<u64>,
}

impl Governor {
    /// A governor enforcing `limits`. The wall-clock deadline (if any) is
    /// anchored now, at construction — i.e. at the start of the query. A
    /// budget too large to represent as a deadline (`checked_add` overflow)
    /// means no deadline — semantically identical, and it keeps
    /// `with_wall_clock(Duration::MAX)` from panicking an embedder or the
    /// CLI's `--timeout` from panicking on a huge value (PR #239 review
    /// blocker 2).
    pub fn new(limits: QueryLimits) -> Self {
        let deadline = limits
            .wall_clock
            .and_then(|budget| Instant::now().checked_add(budget));
        Governor {
            limits,
            work: Cell::new(0),
            expansion: Cell::new(0),
            scanned: Cell::new(0),
            deadline,
            since_poll: Cell::new(0),
            held: Cell::new(0),
            pending: Cell::new(0),
        }
    }

    fn exceeded(limit: ResourceLimit) -> ExecError {
        // Resource exhaustion is a whole-query condition, not tied to one
        // token, so it carries the default (query-start) span; it still
        // renders through the shared error plumbing.
        ExecError::ResourceExceeded {
            limit,
            span: Span::default(),
        }
    }

    /// Charge `n` units onto the canonical odometer and poll the wall-clock
    /// backstop on stride boundaries. Every other charge routes through here,
    /// so `max_work_units` and the deadline bound the query as a whole.
    fn charge_work(&self, n: u64) -> Result<(), ExecError> {
        let work = self.work.get().saturating_add(n);
        self.work.set(work);
        if work > self.limits.max_work_units {
            return Err(Self::exceeded(ResourceLimit::WorkUnits));
        }
        self.advance_clock(n)
    }

    /// Count `units` towards the next clock poll, and poll when it is due.
    fn advance_clock(&self, units: u64) -> Result<(), ExecError> {
        if self.deadline.is_none() {
            return Ok(());
        }
        let since = self.since_poll.get().saturating_add(units);
        self.since_poll.set(since);
        if since >= CLOCK_POLL_STRIDE {
            return self.poll_clock();
        }
        Ok(())
    }

    /// When the wall clock runs out, for a read too long to leave unchecked.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// The limits that a source of stored nodes keeps to by itself.
    pub(crate) fn read_limits(&self) -> ReadLimits {
        ReadLimits {
            deadline: self.deadline,
            kept_bytes: self.memo_cap(KEPT_BYTE_CAP),
        }
    }

    /// Check the wall clock now. For steps whose cost the odometer does not
    /// see: a store read, a clause, one entity of a write being saved.
    pub(crate) fn poll_clock(&self) -> Result<(), ExecError> {
        self.since_poll.set(0);
        match self.deadline {
            Some(deadline) if Instant::now() >= deadline => {
                Err(Self::exceeded(ResourceLimit::WallClock))
            }
            _ => Ok(()),
        }
    }

    /// Refuse if `extra` more bytes would pass `max_memory_bytes`. For a value
    /// about to be allocated, or one that lives only briefly.
    pub(crate) fn check_memory(&self, extra: u64) -> Result<(), ExecError> {
        let total = self
            .held
            .get()
            .saturating_add(self.pending.get())
            .saturating_add(extra);
        if total > self.limits.max_memory_bytes {
            return Err(Self::exceeded(ResourceLimit::MemoryBytes));
        }
        Ok(())
    }

    /// Count `bytes` as held until they are released or settled.
    pub(crate) fn hold(&self, bytes: u64) -> Result<(), ExecError> {
        self.held.set(self.held.get().saturating_add(bytes));
        self.check_memory(0)?;
        // At least one, so that evaluating many small values reads the clock.
        self.advance_clock(1 + bytes / BYTES_PER_POLL_UNIT)
    }

    /// `was` bytes that [`Self::hold`] counted are now `is`.
    pub(crate) fn recount(&self, was: u64, is: u64) -> Result<(), ExecError> {
        self.release(was);
        self.hold(is)
    }

    /// Stop counting `bytes` that [`Self::hold`] counted.
    pub(crate) fn release(&self, bytes: u64) {
        self.held.set(self.held.get().saturating_sub(bytes));
    }

    /// Bytes held now: a mark to pass to [`Self::settle`].
    pub(crate) fn held(&self) -> u64 {
        self.held.get()
    }

    /// Everything held since `mark` is gone except `kept` bytes.
    pub(crate) fn settle(&self, mark: u64, kept: u64) -> Result<(), ExecError> {
        self.held.set(mark);
        self.hold(kept)
    }

    /// Set the size of a write's pending changes.
    pub(crate) fn set_pending(&self, bytes: u64) -> Result<(), ExecError> {
        self.pending.set(bytes);
        self.check_memory(0)
    }

    /// The most bytes a lookup memo may keep: `cap`, or the whole memory
    /// limit where that is smaller.
    pub(crate) fn memo_cap(&self, cap: u64) -> u64 {
        cap.min(self.limits.max_memory_bytes)
    }

    /// Charge one row about to be made. How many a clause may make is bounded
    /// by the work budget and the memory limit, not by `max_result_rows`
    /// (ADR-0104).
    pub fn row(&self) -> Result<(), ExecError> {
        self.charge_work(1)
    }

    /// Check the size of a query's result, `rows` long. Errors if that is
    /// more than `max_result_rows`.
    pub(crate) fn result_rows(&self, rows: usize) -> Result<(), ExecError> {
        if rows as u64 > self.limits.max_result_rows {
            return Err(Self::exceeded(ResourceLimit::ResultRows));
        }
        Ok(())
    }

    /// The most rows a result may have.
    pub(crate) fn most_result_rows(&self) -> usize {
        usize::try_from(self.limits.max_result_rows).unwrap_or(usize::MAX)
    }

    /// Charge one variable-length / expansion hop (one edge traversal during
    /// pattern matching). Errors past `max_expansion_steps`.
    pub fn hop(&self) -> Result<(), ExecError> {
        let expansion = self.expansion.get().saturating_add(1);
        self.expansion.set(expansion);
        if expansion > self.limits.max_expansion_steps {
            return Err(Self::exceeded(ResourceLimit::ExpansionSteps));
        }
        self.charge_work(1)
    }

    /// Charge building a collection of `len` elements *before* it is
    /// allocated, so an oversized `range()`/list/string is rejected up front
    /// rather than after exhausting memory. Errors past `max_collection_len`.
    /// (For strings, `len` is the byte length — a string is a collection of
    /// bytes for governing purposes.)
    pub fn collection(&self, len: u64) -> Result<(), ExecError> {
        if len > self.limits.max_collection_len {
            return Err(Self::exceeded(ResourceLimit::CollectionLen));
        }
        self.charge_work(len)
    }

    /// Charge one element about to be pushed into a collection that currently
    /// holds `current_len` elements — the incremental counterpart of
    /// [`Governor::collection`] for element-at-a-time builders (comprehensions)
    /// and per-element list iteration (`reduce`, quantifiers). Charges linear
    /// work (one unit per element) and errors once the collection reaches
    /// `max_collection_len`.
    pub fn collection_push(&self, current_len: usize) -> Result<(), ExecError> {
        if current_len as u64 >= self.limits.max_collection_len {
            return Err(Self::exceeded(ResourceLimit::CollectionLen));
        }
        self.charge_work(1)
    }

    /// Charge examining `candidates` anchor rows — the cost of scanning or
    /// seeking a pattern's leading node, paid *before* the candidates are
    /// filtered. Without this an anchor scan is free until it produces a
    /// result, so a pattern that matches nothing (a comprehension with a
    /// fresh anchor evaluated per row, say) could rescan the whole node map
    /// unboundedly at zero charge (Phase 9 security review).
    ///
    /// Charged against `max_scanned_candidates` — its OWN budget, not the
    /// expansion budget. Borrowing expansion (as the first version of this
    /// fix did) rejected ordinary nested-loop joins: a 20-row semi-join
    /// over a 100k-node label examines 2M candidates, far inside the work
    /// budget but 2× the expansion budget, so legitimate work failed
    /// (PR #219 review finding 5). A false `ResourceExceeded` on ordinary
    /// work is worse for real users than the pathology it guards against.
    pub fn scan(&self, candidates: usize) -> Result<(), ExecError> {
        let candidates = candidates as u64;
        let scanned = self.scanned.get().saturating_add(candidates);
        self.scanned.set(scanned);
        if scanned > self.limits.max_scanned_candidates {
            return Err(Self::exceeded(ResourceLimit::ScannedCandidates));
        }
        self.charge_work(candidates)
    }

    /// Total work charged so far. Deterministic for a given query + graph +
    /// limits; the determinism property test asserts this is reproducible.
    pub fn work_units(&self) -> u64 {
        self.work.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(err: ExecError) -> ResourceLimit {
        match err {
            ExecError::ResourceExceeded { limit, .. } => limit,
            other => panic!("expected ResourceExceeded, got {other:?}"),
        }
    }

    #[test]
    fn row_cap_rejects_the_row_that_would_exceed_the_set_bound() {
        let limits = QueryLimits {
            max_result_rows: 2,
            ..QueryLimits::unbounded()
        };
        let gov = Governor::new(limits);
        // A result may hold as many rows as the cap, and no more.
        assert!(gov.result_rows(2).is_ok());
        assert_eq!(
            limit(gov.result_rows(3).unwrap_err()),
            ResourceLimit::ResultRows
        );
    }

    #[test]
    fn expansion_cap_bounds_cumulative_hops() {
        let limits = QueryLimits {
            max_expansion_steps: 3,
            ..QueryLimits::unbounded()
        };
        let gov = Governor::new(limits);
        assert!(gov.hop().is_ok());
        assert!(gov.hop().is_ok());
        assert!(gov.hop().is_ok());
        assert_eq!(limit(gov.hop().unwrap_err()), ResourceLimit::ExpansionSteps);
    }

    #[test]
    fn collection_cap_rejects_before_allocating() {
        let limits = QueryLimits {
            max_collection_len: 10,
            ..QueryLimits::unbounded()
        };
        let gov = Governor::new(limits);
        assert!(gov.collection(10).is_ok());
        assert_eq!(
            limit(gov.collection(11).unwrap_err()),
            ResourceLimit::CollectionLen
        );
    }

    #[test]
    fn work_cap_is_the_odometer_over_every_charge() {
        let limits = QueryLimits {
            max_work_units: 5,
            ..QueryLimits::unbounded()
        };
        let gov = Governor::new(limits);
        // Rows, hops and collection cells all charge the same odometer.
        gov.row().unwrap(); // +1 -> 1
        gov.hop().unwrap(); // +1 -> 2
        gov.collection(2).unwrap(); // +2 -> 4
        gov.row().unwrap(); // +1 -> 5
        assert_eq!(gov.work_units(), 5);
        assert_eq!(limit(gov.hop().unwrap_err()), ResourceLimit::WorkUnits);
    }

    #[test]
    fn work_counting_is_deterministic_across_governors() {
        let run = || {
            let gov = Governor::new(QueryLimits::unbounded());
            for _ in 0..100 {
                gov.hop().unwrap();
                gov.row().unwrap();
                gov.collection(3).unwrap();
            }
            gov.work_units()
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn a_wall_clock_budget_too_large_for_a_deadline_does_not_panic() {
        // PR #239 review blocker 2: `Instant::now() + Duration::MAX`
        // panics; the CLI's `--timeout` maps user input straight into this
        // field, so construction must degrade to "no deadline" instead.
        let limits = QueryLimits::unbounded().with_wall_clock(Some(Duration::MAX));
        let gov = Governor::new(limits);
        for _ in 0..(CLOCK_POLL_STRIDE + 1) {
            gov.hop().unwrap(); // crosses a poll stride without a deadline
        }
    }

    #[test]
    fn many_small_values_read_the_clock() {
        let governor = Governor::new(QueryLimits::default().with_wall_clock(Some(Duration::ZERO)));
        let stopped = (0..CLOCK_POLL_STRIDE).find_map(|_| governor.hold(1).err());
        assert_eq!(limit(stopped.expect("stops")), ResourceLimit::WallClock);
    }

    #[test]
    fn unbounded_charges_a_lot_without_erroring() {
        let gov = Governor::new(QueryLimits::unbounded());
        for _ in 0..1_000_000 {
            gov.hop().unwrap();
        }
        assert_eq!(gov.work_units(), 1_000_000);
    }
}
