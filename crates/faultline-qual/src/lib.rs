//! Operational qualification harness for Faultline.
//!
//! This crate drives complete `FaultlineApp::localize` runs against
//! deterministic fixture queues ([`faultline_fixtures::QueueFixtureBuilder`])
//! and records what the run cost and concluded. It is the executable form
//! of the merge-queue pilot: every scenario asserts the current contract
//! (correct verdict, bounded probe budget, honest uncertainty) and measures
//! the economics (probe executions, checkouts, elapsed time) against naive
//! sequential testing and ideal binary search.

use faultline_ports::ProbePort;
use faultline_types::{CheckedOutRevision, ProbeObservation, ProbeSpec, Result};
use std::cell::Cell;
use std::time::Duration;

/// A [`ProbePort`] decorator that counts actual predicate executions.
/// Retries, endpoints, and midpoints each count once per `run` call, which
/// is what makes this the honest execution budget (not the `max_probes`
/// accounting inside the app, which counts localizations, not executions).
pub struct CountingProbe<P> {
    inner: P,
    count: Cell<usize>,
}

impl<P> CountingProbe<P> {
    pub fn new(inner: P) -> Self {
        Self {
            inner,
            count: Cell::new(0),
        }
    }

    /// Predicate executions so far.
    pub fn executions(&self) -> usize {
        self.count.get()
    }
}

impl<P: ProbePort> ProbePort for CountingProbe<P> {
    fn run(&self, checkout: &CheckedOutRevision, probe: &ProbeSpec) -> Result<ProbeObservation> {
        self.count.set(self.count.get() + 1);
        self.inner.run(checkout, probe)
    }
}

/// Ideal probe executions for binary narrowing over `n` commits with known
/// endpoints: the two endpoint probes plus one midpoint probe per level.
/// Real runs may use fewer (cache hits) or slightly more (retries); anything
/// far above this bound is a search-efficiency regression.
pub fn ideal_binary_probes(n: usize) -> usize {
    if n < 2 {
        return n;
    }
    let mut levels = 0usize;
    let mut width = n - 1;
    while width > 1 {
        width = width.div_ceil(2);
        levels += 1;
    }
    2 + levels
}

/// Naive sequential testing cost: one probe per commit.
pub fn naive_sequential_probes(n: usize) -> usize {
    n
}

/// Elapsed-time budget sanity: a campaign of `executions` probes with a
/// per-probe timeout should complete well within `executions * timeout`
/// plus checkout overhead. Returns the bound for assertions to use.
pub fn elapsed_bound(executions: usize, timeout: Duration) -> Duration {
    timeout * executions as u32 + Duration::from_secs(120)
}
