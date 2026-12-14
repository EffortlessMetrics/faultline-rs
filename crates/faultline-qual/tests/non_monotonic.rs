//! Operational qualification: non-monotonic queues (repaired regressions).
//!
//! Ground truth: a regression that a later commit repairs cannot be
//! attributed to a single transition. The honest contract is an explicit
//! uncertainty window, never an invented culprit — or, when even the
//! endpoints are unusable, a rejected run.
//!
//! This file currently pins two distinct behaviors:
//!
//! 1. An unusable declared boundary is rejected (implemented and correct).
//! 2. Interior repair is **misattributed** by adjacent-boundary search: the
//!    engine stops at the first adjacent pass/fail pair and never observes
//!    the later repair, so it reports a high-confidence `FirstBad` for a
//!    failure that does not persist. That is a documented capability gap,
//!    not a test expectation to celebrate; the fixture is retained so the
//!    fix (budgeted monotonicity verification) has to confront it.

use faultline_codes::{AmbiguityReason, ProbeKind};
use faultline_fixtures::{QueueFixtureBuilder, QueueMark, queue_predicate_script};
use faultline_qual::{QualPolicy, run_qual_queue};
use faultline_types::{Confidence, FaultlineError, LocalizationOutcome, ProbeSpec, ShellKind};
use std::time::Duration;

const QUEUE_LEN: usize = 20;

fn platform_shell() -> ShellKind {
    if cfg!(windows) {
        ShellKind::PowerShell
    } else {
        ShellKind::PosixSh
    }
}

fn marker_probe(shell: ShellKind) -> ProbeSpec {
    ProbeSpec::Shell {
        kind: ProbeKind::Test,
        shell,
        script: queue_predicate_script(shell, "queue-marker.txt"),
        env: vec![],
        timeout_seconds: 60,
    }
}

/// A repaired queue has a passing head: there is no failing endpoint to
/// localize toward. The run must be rejected as a boundary error, not
/// misdiagnosed as a verdict.
#[test]
fn repaired_queue_head_passes_is_rejected() {
    let mut marks = vec![QueueMark::Pass; 10];
    marks.extend([QueueMark::Fail; 5]);
    marks.extend([QueueMark::Pass; 5]);
    let fixture = match QueueFixtureBuilder::custom(marks).build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };

    let probe = marker_probe(platform_shell());
    match run_qual_queue(
        fixture.dir.path(),
        &fixture.commits,
        0,
        QUEUE_LEN - 1,
        probe,
        QualPolicy::deterministic(),
    ) {
        // The bad endpoint evaluated `Pass`, so the operator's boundary
        // claim is false: that is a boundary error, deliberately distinct
        // from malformed input.
        Err(FaultlineError::InvalidBoundary(message)) => {
            assert!(
                message.contains("known-bad"),
                "rejection must name the failing boundary, got: {message}"
            );
        }
        Err(err) => {
            assert!(
                false,
                "repaired queue must be rejected as a boundary error, got: {err:?}"
            );
        }
        Ok(outcome) => {
            assert!(
                false,
                "repaired queue must not produce a verdict, got: {:?}",
                outcome.outcome
            );
        }
    }
}

/// Characterization of the current engine limitation.
///
/// Marks: 0-9 pass, 10-11 fail, 12 pass, 13-19 fail. The persistent
/// regression starts at 13; the failure at 10 is repaired at 12.
///
/// Adjacent-boundary binary search observes 0, 19, 10, 5, 8, 9 and then
/// stops at the 9/10 pair. It never probes 12, so the repair is invisible
/// and the report claims the regression was introduced at 10 with high
/// confidence. A merge-queue controller acting on that claim would revert
/// the wrong change and still see the queue fail.
///
/// This test is deliberately asserting the gap. When budgeted monotonicity
/// verification lands, this expectation must change to a low-confidence
/// `SuspectWindow` naming `NonMonotonicEvidence` — see the qualification
/// matrix entry for interior repair.
#[test]
fn interior_repair_is_misattributed_by_adjacent_search() {
    let mut marks = vec![QueueMark::Pass; 10];
    marks.extend([QueueMark::Fail, QueueMark::Fail]);
    marks.push(QueueMark::Pass);
    marks.extend([QueueMark::Fail; 7]);
    assert_eq!(marks.len(), QUEUE_LEN);
    let fixture = match QueueFixtureBuilder::custom(marks).build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };

    let probe = marker_probe(platform_shell());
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
            assert!(false, "non-monotonic queue must localize, got: {err:?}");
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
            assert_eq!(*last_good, fixture.commits[9], "observed adjacent pass");
            assert_eq!(
                *first_bad, fixture.commits[10],
                "observed first failing commit"
            );
            // The overclaim: the repair at 12 was never observed, yet the
            // boundary is presented as high confidence.
            assert_eq!(*confidence, Confidence::high());
        }
        other => {
            assert!(
                false,
                "current engine must report the first adjacent boundary, got: {other:?}"
            );
        }
    }

    // Prove the repair region really was never examined: binary search on
    // 20 commits with known endpoints needs at most 7 probes, and any probe
    // inside 11..19 would have found the pass at 12.
    assert!(
        outcome.executions <= 7,
        "the search must still be narrow (this is the documented gap), used {} executions",
        outcome.executions
    );
    assert!(
        outcome.executions < QUEUE_LEN,
        "no exhaustive scan is performed today"
    );
    assert!(
        outcome.elapsed < Duration::from_secs(300),
        "must complete promptly, took {:?}",
        outcome.elapsed
    );
}

/// With budgeted tail verification enabled, the same repaired queue must be
/// reported as a non-monotonic window rather than a high-confidence
/// `FirstBad`. This is the contract the default-off search cannot meet; it is
/// the reason the option exists.
#[test]
fn verification_finds_the_interior_repair() {
    let mut marks = vec![QueueMark::Pass; 10];
    marks.extend([QueueMark::Fail, QueueMark::Fail]);
    marks.push(QueueMark::Pass);
    marks.extend([QueueMark::Fail; 7]);
    assert_eq!(marks.len(), QUEUE_LEN);
    let fixture = match QueueFixtureBuilder::custom(marks).build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };

    let probe = marker_probe(platform_shell());
    let policy = QualPolicy {
        monotonicity: faultline_types::MonotonicityCheck::Sample(8),
        ..QualPolicy::deterministic()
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
            assert!(false, "non-monotonic queue must localize, got: {err:?}");
            return;
        }
    };

    match &outcome.outcome {
        LocalizationOutcome::SuspectWindow {
            reasons,
            confidence,
            ..
        } => {
            assert!(
                reasons.contains(&AmbiguityReason::NonMonotonicEvidence),
                "verification must surface the non-monotonic evidence, got: {reasons:?}"
            );
            assert_eq!(*confidence, Confidence::low());
        }
        other => {
            assert!(
                false,
                "verification must not report a clean boundary, got: {other:?}"
            );
        }
    }
    // The tail search is bounded: binary narrowing plus at most the sample
    // budget, never an exhaustive scan of 20 commits.
    assert!(
        outcome.executions <= 14,
        "verification must stay bounded, used {} executions",
        outcome.executions
    );
    assert!(
        outcome.elapsed < Duration::from_secs(300),
        "must complete promptly, took {:?}",
        outcome.elapsed
    );
}

/// The engine already *can* express the honest result; it only lacks a
/// strategy that observes the repair. This test drives the domain outcome
/// directly with the observations an exhaustive check would produce, so the
/// reporting contract is pinned independently of the search strategy.
#[test]
fn observing_a_repair_forces_a_non_monotonic_window() {
    use faultline_codes::ObservationClass;
    use faultline_localization::LocalizationSession;
    use faultline_types::{CommitId, ProbeObservation, RevisionSequence, SearchPolicy};

    let revisions: Vec<CommitId> = (0..QUEUE_LEN)
        .map(|idx| CommitId(format!("commit-{idx:02}")))
        .collect();
    let mut session = match LocalizationSession::new(
        RevisionSequence {
            revisions: revisions.clone(),
        },
        SearchPolicy::default(),
    ) {
        Ok(session) => session,
        Err(err) => {
            assert!(false, "session must build: {err:?}");
            return;
        }
    };
    let classes = [
        ObservationClass::Pass, // 0 boundary
        ObservationClass::Fail, // 10 repaired regression
        ObservationClass::Pass, // 12 repair
        ObservationClass::Fail, // 13 persistent regression
        ObservationClass::Fail, // 19 boundary
    ];
    for (offset, class) in [0usize, 10, 12, 13, 19].into_iter().zip(classes) {
        let observation = ProbeObservation {
            commit: revisions[offset].clone(),
            class,
            kind: ProbeKind::Test,
            exit_code: Some(if class == ObservationClass::Pass {
                0
            } else {
                1
            }),
            timed_out: false,
            duration_ms: 1,
            stdout: String::new(),
            stderr: String::new(),
            sequence_index: offset as u64,
            signal_number: None,
            probe_command: String::new(),
            working_dir: String::new(),
            flake_signal: None,
        };
        if let Err(err) = session.record(observation) {
            assert!(false, "observation must record: {err:?}");
            return;
        }
    }

    match session.outcome() {
        LocalizationOutcome::SuspectWindow {
            reasons,
            confidence,
            ..
        } => {
            assert!(
                reasons.contains(&AmbiguityReason::NonMonotonicEvidence),
                "window must name the non-monotonic evidence, got: {reasons:?}"
            );
            assert_eq!(confidence, Confidence::low());
        }
        other => {
            assert!(false, "expected SuspectWindow, got: {other:?}");
        }
    }
}
