//! Operational qualification harness for Faultline.
//!
//! This crate drives complete `FaultlineApp::localize` runs against
//! deterministic fixture queues ([`faultline_fixtures::QueueFixtureBuilder`])
//! and records what the run cost and concluded. It is the executable form
//! of the merge-queue pilot: every scenario asserts the current contract
//! (correct verdict, bounded probe budget, honest uncertainty) and measures
//! the economics (predicate executions, checkout overhead, elapsed time)
//! against naive sequential testing and ideal binary search.

use faultline_app::FaultlineApp;
use faultline_git::GitAdapter;
use faultline_ports::ProbePort;
use faultline_probe_exec::ExecProbeAdapter;
use faultline_store::FileRunStore;
use faultline_types::{
    AnalysisRequest, CheckedOutRevision, CommitId, FaultlineError, FlakePolicy, HistoryMode,
    LocalizationOutcome, ProbeObservation, ProbeSpec, RevisionSpec, SearchPolicy,
};
use std::cell::Cell;
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::TempDir;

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
    fn run(
        &self,
        checkout: &CheckedOutRevision,
        probe: &ProbeSpec,
    ) -> faultline_types::Result<ProbeObservation> {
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

/// Probe-driving policy for one qualification run. The per-probe wall-clock
/// timeout lives on the [`ProbeSpec`] itself; this policy covers the
/// localization loop.
#[derive(Debug, Clone, Copy)]
pub struct QualPolicy {
    pub max_probes: usize,
    pub retries: u32,
    pub stability_threshold: f64,
    pub monotonicity: faultline_types::MonotonicityCheck,
}

impl QualPolicy {
    /// Deterministic single-shot probes.
    pub fn deterministic() -> Self {
        Self {
            max_probes: 64,
            retries: 0,
            stability_threshold: 1.0,
            monotonicity: faultline_types::MonotonicityCheck::Off,
        }
    }
}

/// What one qualification run cost and concluded. The store directory is
/// kept alive for the caller to inspect artifacts.
pub struct QualOutcome {
    pub outcome: LocalizationOutcome,
    /// Predicate executions counted at the `ProbePort` boundary.
    pub executions: usize,
    /// Revisions that have a recorded observation in the final report.
    pub observed_revisions: usize,
    pub elapsed: Duration,
    pub _store_dir: TempDir,
}

/// Outcome of a qualification run against a caller-owned store directory.
pub struct StoredQualOutcome {
    pub outcome: LocalizationOutcome,
    pub executions: usize,
    pub observed_revisions: usize,
    pub elapsed: Duration,
}

/// Run a complete `localize` against `commits[good_idx..=bad_idx]` in
/// `repo_dir` with `probe` for every revision. Returns the verdict or the
/// operator-facing error (e.g. `InvalidInput` for unusable endpoints).
pub fn run_qual_queue(
    repo_dir: &Path,
    commits: &[CommitId],
    good_idx: usize,
    bad_idx: usize,
    probe: ProbeSpec,
    policy: QualPolicy,
) -> Result<QualOutcome, FaultlineError> {
    let store_dir = TempDir::new().map_err(|err| FaultlineError::Store(err.to_string()))?;
    let outcome = run_qual_queue_with_store(
        repo_dir,
        commits,
        good_idx,
        bad_idx,
        probe,
        policy,
        store_dir.path(),
        faultline_app::LocalizeOptions::default(),
    )?;
    Ok(QualOutcome {
        outcome: outcome.outcome,
        executions: outcome.executions,
        observed_revisions: outcome.observed_revisions,
        elapsed: outcome.elapsed,
        _store_dir: store_dir,
    })
}

/// Run a qualification localization against an existing store directory so
/// callers can qualify resumption, reuse, invalidation, and interruption.
#[expect(
    clippy::too_many_arguments,
    reason = "Qualification helper mirrors the localization request fields so tests stay explicit."
)]
pub fn run_qual_queue_with_store(
    repo_dir: &Path,
    commits: &[CommitId],
    good_idx: usize,
    bad_idx: usize,
    probe: ProbeSpec,
    policy: QualPolicy,
    store_root: &Path,
    options: faultline_app::LocalizeOptions,
) -> Result<StoredQualOutcome, FaultlineError> {
    let good = commits
        .get(good_idx)
        .ok_or_else(|| FaultlineError::InvalidInput("good index out of range".to_string()))?;
    let bad = commits
        .get(bad_idx)
        .ok_or_else(|| FaultlineError::InvalidInput("bad index out of range".to_string()))?;
    let git = GitAdapter::new(repo_dir)?;
    let store = FileRunStore::new(store_root.to_path_buf())?;
    let probe_counter = CountingProbe::new(ExecProbeAdapter);
    let app = FaultlineApp::new(&git, &git, &probe_counter, &store);
    let request = AnalysisRequest {
        repo_root: repo_dir.to_path_buf(),
        good: RevisionSpec(good.0.clone()),
        bad: RevisionSpec(bad.0.clone()),
        history_mode: HistoryMode::AncestryPath,
        probe,
        policy: SearchPolicy {
            max_probes: policy.max_probes,
            flake_policy: FlakePolicy {
                retries: policy.retries,
                stability_threshold: policy.stability_threshold,
            },
            monotonicity: policy.monotonicity,
        },
    };
    let started = Instant::now();
    let localized = app.localize_with_options(request, options)?;
    let elapsed = started.elapsed();
    let observed_revisions = localized.report.observations.len();
    Ok(StoredQualOutcome {
        outcome: localized.report.outcome,
        executions: probe_counter.executions(),
        observed_revisions,
        elapsed,
    })
}
