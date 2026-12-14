//! Operational qualification: flaky probes and untestable revisions.
//!
//! - A flaky interior commit (deterministic [fail, pass, pass] pattern under
//!   `retries: 2`) must not break monotonic narrowing; the majority verdict
//!   stands and the instability only degrades confidence to medium.
//! - A hanging probe (timeout) and a skipped probe (exit 125) must surface
//!   as honest uncertainty windows naming the indeterminate/skipped
//!   revision, never as attributed transitions.

use faultline_codes::{AmbiguityReason, ProbeKind};
use faultline_fixtures::{FLAKY_STATE_ENV, QueueFixtureBuilder, QueueMark, queue_predicate_script};
use faultline_qual::{QualPolicy, run_qual_queue};
use faultline_types::{Confidence, LocalizationOutcome, ProbeSpec, ShellKind};
use std::time::Duration;

const QUEUE_LEN: usize = 20;

fn platform_shell() -> ShellKind {
    if cfg!(windows) {
        ShellKind::PowerShell
    } else {
        ShellKind::PosixSh
    }
}

#[test]
fn flaky_interior_keeps_monotonic_verdict_with_degraded_confidence() {
    // Positions 0-9 pass, 10 flakes, 11-19 fail. The flaky commit's majority
    // is pass, so the transition stays at 10->11 with medium confidence.
    let mut marks = vec![QueueMark::Pass; 10];
    marks.push(QueueMark::Flaky);
    marks.extend([QueueMark::Fail; 9]);
    assert_eq!(marks.len(), QUEUE_LEN);
    let fixture = match QueueFixtureBuilder::custom(marks).build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };
    let state_dir = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(err) => {
            assert!(false, "state tempdir: {err}");
            return;
        }
    };
    let state_file = state_dir.path().join("flaky-counter");
    let state_arg = match state_file.to_str() {
        Some(path) => path.to_string(),
        None => {
            assert!(false, "state path must be UTF-8");
            return;
        }
    };

    let shell = platform_shell();
    let probe = ProbeSpec::Shell {
        kind: ProbeKind::Test,
        shell,
        script: queue_predicate_script(shell, "queue-marker.txt"),
        env: vec![(FLAKY_STATE_ENV.to_string(), state_arg)],
        timeout_seconds: 60,
    };
    let policy = QualPolicy {
        max_probes: 64,
        retries: 2,
        stability_threshold: 1.0,
        monotonicity: faultline_types::MonotonicityCheck::Off,
    };
    let outcome = match run_qual_queue(
        fixture.dir.path(),
        &fixture.commits,
        0,
        QUEUE_LEN - 1,
        probe,
        policy,
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            assert!(false, "flaky queue must localize, got: {err:?}");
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
            assert_eq!(*last_good, fixture.commits[10]);
            assert_eq!(*first_bad, fixture.commits[11]);
            assert_eq!(
                *confidence,
                Confidence::medium(),
                "unstable observations degrade confidence to medium"
            );
        }
        other => {
            assert!(false, "expected FirstBad, got: {other:?}");
        }
    }
    assert!(
        outcome.executions <= 40,
        "retried bisection must stay bounded, used {} executions",
        outcome.executions
    );
    assert!(
        outcome.elapsed < Duration::from_secs(300),
        "must complete promptly, took {:?}",
        outcome.elapsed
    );
}

#[test]
fn timeout_at_boundary_yields_indeterminate_window() {
    // The transition itself hangs: 0-15 pass, 16 times out, 17-19 fail.
    // Binary search must converge on a window containing 16, which then
    // cannot be resolved to a pass/fail boundary. (An anomaly the search
    // never has to probe, because it lies below an already-clean boundary,
    // is out of scope by design: it is not evidence about this transition.)
    let mut marks = vec![QueueMark::Pass; 16];
    marks.push(QueueMark::Timeout);
    marks.extend([QueueMark::Fail; 3]);
    assert_eq!(marks.len(), QUEUE_LEN);
    let fixture = match QueueFixtureBuilder::custom(marks).build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };

    let shell = platform_shell();
    let probe = ProbeSpec::Shell {
        kind: ProbeKind::Test,
        shell,
        script: queue_predicate_script(shell, "queue-marker.txt"),
        env: vec![],
        // The hanging mark sleeps 120s, so this still times out well before
        // the predicate would finish; it must stay well above normal probe
        // startup or a loaded machine would time out healthy endpoints too.
        timeout_seconds: 15,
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
            assert!(false, "timeout queue must localize, got: {err:?}");
            return;
        }
    };
    match &outcome.outcome {
        LocalizationOutcome::SuspectWindow {
            reasons,
            lower_bound_exclusive,
            upper_bound_inclusive,
            ..
        } => {
            assert!(
                reasons.contains(&AmbiguityReason::IndeterminateRevision),
                "window must name the indeterminate revision, got: {reasons:?}"
            );
            assert_eq!(
                *lower_bound_exclusive, fixture.commits[15],
                "window must start at the last passing commit"
            );
            assert_eq!(
                *upper_bound_inclusive, fixture.commits[17],
                "window must end at the first failing commit after the hang"
            );
            assert!(
                outcome.executions >= 4,
                "boundaries and the window must actually have been probed, used {}",
                outcome.executions
            );
        }
        other => {
            assert!(false, "expected SuspectWindow, got: {other:?}");
        }
    }
    assert!(
        outcome.elapsed < Duration::from_secs(300),
        "must complete promptly, took {:?}",
        outcome.elapsed
    );
}

#[test]
fn skip_at_boundary_yields_skipped_window() {
    // Identical topology to the timeout case, but the predicate exits 125.
    let mut marks = vec![QueueMark::Pass; 16];
    marks.push(QueueMark::Skip);
    marks.extend([QueueMark::Fail; 3]);
    assert_eq!(marks.len(), QUEUE_LEN);
    let fixture = match QueueFixtureBuilder::custom(marks).build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };

    let shell = platform_shell();
    let probe = ProbeSpec::Shell {
        kind: ProbeKind::Test,
        shell,
        script: queue_predicate_script(shell, "queue-marker.txt"),
        env: vec![],
        timeout_seconds: 60,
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
            assert!(false, "skipped queue must localize, got: {err:?}");
            return;
        }
    };
    match &outcome.outcome {
        LocalizationOutcome::SuspectWindow {
            reasons,
            lower_bound_exclusive,
            upper_bound_inclusive,
            ..
        } => {
            assert!(
                reasons.contains(&AmbiguityReason::SkippedRevision),
                "window must name the skipped revision, got: {reasons:?}"
            );
            assert_eq!(
                *lower_bound_exclusive, fixture.commits[15],
                "window must start at the last passing commit"
            );
            assert_eq!(
                *upper_bound_inclusive, fixture.commits[17],
                "window must end at the first failing commit after the skip"
            );
            assert!(
                outcome.executions >= 4,
                "boundaries and the window must actually have been probed, used {}",
                outcome.executions
            );
        }
        other => {
            assert!(false, "expected SuspectWindow, got: {other:?}");
        }
    }
    assert!(
        outcome.elapsed < Duration::from_secs(300),
        "must complete promptly, took {:?}",
        outcome.elapsed
    );
}
