//! Operational qualification: single deterministic regressions in a 20-commit queue.
//!
//! Each test builds a real 20-commit repository whose marker oracle fails
//! from one known position onward, runs a complete
//! `FaultlineApp::localize` bisection against it, and asserts:
//!
//! - the verdict (exact `FirstBad` at the ground-truth transition, high
//!   confidence — no flakes, no retries),
//! - the economics (actual predicate executions vs naive sequential testing
//!   and ideal binary search),
//! - the wall-clock bound (prompt completion, no hangs).
//!
//! Positions cover the head (1), the middle (7), the operators' example
//! (14), and the tail (20): every transition must be diagnosable, not just
//! the convenient middle ones.

use faultline_codes::ProbeKind;
use faultline_fixtures::{QueueFixtureBuilder, queue_predicate_script};
use faultline_qual::{QualPolicy, ideal_binary_probes, naive_sequential_probes, run_qual_queue};
use faultline_types::{Confidence, LocalizationOutcome, ProbeSpec, ShellKind};
use std::time::Duration;

const QUEUE_LEN: usize = 20;
const PROBE_TIMEOUT_SECONDS: u64 = 60;

fn platform_shell() -> ShellKind {
    if cfg!(windows) {
        ShellKind::PowerShell
    } else {
        ShellKind::PosixSh
    }
}

fn assert_single_regression(shell: ShellKind, failing_from: usize) {
    let fixture = match QueueFixtureBuilder::single_regression(QUEUE_LEN, failing_from).build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };
    assert_eq!(fixture.first_failing, Some(failing_from));
    let expected_first_bad = fixture.commits[failing_from].clone();
    let expected_last_good = fixture.commits[failing_from - 1].clone();

    let probe = ProbeSpec::Shell {
        kind: ProbeKind::Test,
        shell,
        script: queue_predicate_script(shell, "queue-marker.txt"),
        env: vec![],
        timeout_seconds: PROBE_TIMEOUT_SECONDS,
    };
    let outcome = match run_qual_queue(
        fixture.dir.path(),
        &fixture.commits,
        0,
        QUEUE_LEN - 1,
        probe,
        QualPolicy::deterministic(),
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            assert!(false, "localize must succeed: {err:?}");
            return;
        }
    };

    match &outcome.outcome {
        LocalizationOutcome::FirstBad {
            last_good,
            first_bad,
            confidence,
            ..
        } => {
            assert_eq!(
                first_bad, &expected_first_bad,
                "must attribute exactly the ground-truth transition"
            );
            assert_eq!(last_good, &expected_last_good, "last good must be adjacent");
            assert_eq!(*confidence, Confidence::high());
        }
        other => {
            assert!(false, "expected FirstBad, got: {other:?}");
        }
    }
    assert!(
        outcome.executions < naive_sequential_probes(QUEUE_LEN),
        "bisection must beat naive sequential testing ({} executions)",
        outcome.executions
    );
    assert!(
        outcome.executions <= ideal_binary_probes(QUEUE_LEN) + 5,
        "probe executions ({}) must stay near the binary-search ideal ({})",
        outcome.executions,
        ideal_binary_probes(QUEUE_LEN)
    );
    assert!(
        outcome.elapsed < Duration::from_secs(300),
        "20-commit queue must complete promptly, took {:?}",
        outcome.elapsed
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
