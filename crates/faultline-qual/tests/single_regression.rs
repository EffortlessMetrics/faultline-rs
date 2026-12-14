//! Operational qualification: single deterministic regressions in a 20-commit queue.
//!
//! Each test builds a real 20-commit repository whose marker oracle fails
//! from one known position onward, runs a complete
//! `FaultlineApp::localize` bisection against it, and asserts:
//!
//! - the verdict (exact `FirstBad` at the ground-truth transition, high
//!   confidence — no flakes, no retries here),
//! - the economics (actual predicate executions vs naive sequential testing
//!   and ideal binary search),
//! - the wall-clock bound (prompt completion, no hangs).
//!
//! Positions cover the head (1), the middle (7), the operators' example
//! (14), and the tail (20): every transition must be diagnosable, not just
//! the convenient middle ones.

use faultline_app::FaultlineApp;
use faultline_codes::ProbeKind;
use faultline_fixtures::{QueueFixtureBuilder, queue_predicate_script};
use faultline_git::GitAdapter;
use faultline_probe_exec::ExecProbeAdapter;
use faultline_qual::{CountingProbe, ideal_binary_probes, naive_sequential_probes};
use faultline_store::FileRunStore;
use faultline_types::{
    AnalysisRequest, CommitId, Confidence, FlakePolicy, HistoryMode, LocalizationOutcome,
    ProbeSpec, RevisionSpec, SearchPolicy, ShellKind,
};
use std::time::{Duration, Instant};

const QUEUE_LEN: usize = 20;
const PROBE_TIMEOUT_SECONDS: u64 = 60;
const MAX_PROBES: usize = 64;

fn platform_shell() -> ShellKind {
    if cfg!(windows) {
        ShellKind::PowerShell
    } else {
        ShellKind::PosixSh
    }
}

struct QualRun {
    outcome: LocalizationOutcome,
    executions: usize,
    elapsed: Duration,
    expected_first_bad: CommitId,
    expected_last_good: CommitId,
}

fn run_queue(probe_shell: ShellKind, failing_from: usize) -> Option<QualRun> {
    let fixture = match QueueFixtureBuilder::single_regression(QUEUE_LEN, failing_from).build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return None;
        }
    };
    assert_eq!(fixture.first_failing, Some(failing_from));

    let expected_first_bad = fixture.commits[failing_from].clone();
    let expected_last_good = fixture.commits[failing_from - 1].clone();

    let store_dir = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(err) => {
            assert!(false, "store tempdir: {err}");
            return None;
        }
    };
    let git = match GitAdapter::new(fixture.dir.path()) {
        Ok(git) => git,
        Err(err) => {
            assert!(false, "git adapter: {err:?}");
            return None;
        }
    };
    let store = match FileRunStore::new(store_dir.path().to_path_buf()) {
        Ok(store) => store,
        Err(err) => {
            assert!(false, "run store: {err:?}");
            return None;
        }
    };
    let probe = CountingProbe::new(ExecProbeAdapter::default());
    let app = FaultlineApp::new(&git, &git, &probe, &store);

    let script = queue_predicate_script(probe_shell, "queue-marker.txt");
    let request = AnalysisRequest {
        repo_root: fixture.dir.path().to_path_buf(),
        good: RevisionSpec(fixture.commits[0].0.clone()),
        bad: RevisionSpec(fixture.commits[QUEUE_LEN - 1].0.clone()),
        history_mode: HistoryMode::AncestryPath,
        probe: ProbeSpec::Shell {
            kind: ProbeKind::Test,
            shell: probe_shell,
            script,
            env: vec![],
            timeout_seconds: PROBE_TIMEOUT_SECONDS,
        },
        policy: SearchPolicy {
            max_probes: MAX_PROBES,
            flake_policy: FlakePolicy {
                retries: 0,
                stability_threshold: 1.0,
            },
        },
    };

    let started = Instant::now();
    let localized = match app.localize(request) {
        Ok(localized) => localized,
        Err(err) => {
            assert!(false, "localize must succeed: {err:?}");
            return None;
        }
    };
    let elapsed = started.elapsed();

    Some(QualRun {
        outcome: localized.report.outcome,
        executions: probe.executions(),
        elapsed,
        expected_first_bad,
        expected_last_good,
    })
}

fn assert_single_regression(shell: ShellKind, failing_from: usize) {
    let run = match run_queue(shell, failing_from) {
        Some(run) => run,
        None => return,
    };
    match &run.outcome {
        LocalizationOutcome::FirstBad {
            last_good,
            first_bad,
            confidence,
        } => {
            assert_eq!(
                first_bad, &run.expected_first_bad,
                "must attribute exactly the ground-truth transition"
            );
            assert_eq!(
                last_good, &run.expected_last_good,
                "last good must be adjacent"
            );
            assert_eq!(*confidence, Confidence::high());
        }
        other => {
            assert!(false, "expected FirstBad, got: {other:?}");
        }
    }
    assert!(
        run.executions < naive_sequential_probes(QUEUE_LEN),
        "bisection must beat naive sequential testing ({} executions)",
        run.executions
    );
    assert!(
        run.executions <= ideal_binary_probes(QUEUE_LEN) + 5,
        "probe executions ({}) must stay near the binary-search ideal ({})",
        run.executions,
        ideal_binary_probes(QUEUE_LEN)
    );
    assert!(
        run.elapsed < Duration::from_secs(300),
        "20-commit queue must complete promptly, took {:?}",
        run.elapsed
    );
}

#[test]
fn single_regression_at_head() {
    assert_single_regression(platform_shell(), 1);
}

#[test]
fn single_regression_mid_queue() {
    assert_single_regression(platform_shell(), 7);
}

#[test]
fn single_regression_at_fourteen() {
    assert_single_regression(platform_shell(), 14);
}

#[test]
fn single_regression_at_tail() {
    // Only the head commit fails: the transition is the last edge.
    assert_single_regression(platform_shell(), QUEUE_LEN - 1);
}
