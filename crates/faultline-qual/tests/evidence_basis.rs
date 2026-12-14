//! Operational qualification: what each diagnostic basis actually establishes.
//!
//! These scenarios pin the evidence vocabulary from #103:
//! - default search observes an adjacent pass/fail pair and reports how many
//!   revisions it left unexamined;
//! - bounded sampling without a contradiction reports that absence is not
//!   proven and keeps the remaining unexamined count;
//! - exhaustive verification observes every revision in the sequence;
//! - exhaustive verification that finds a repair reports observed
//!   non-monotonic behavior rather than a clean boundary;
//! - budget truncation during exhaustive verification is never reported as
//!   exhaustive.

use faultline_codes::{AmbiguityReason, ProbeKind};
use faultline_fixtures::{QueueFixtureBuilder, QueueMark, queue_predicate_script};
use faultline_qual::{QualPolicy, run_qual_queue};
use faultline_types::{
    BoundaryBasis, Confidence, LocalizationOutcome, MonotonicityCheck, ProbeSpec, ShellKind,
};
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

fn persistent_regression_fixture(
    failing_from: usize,
) -> Result<faultline_fixtures::QueueFixture, String> {
    QueueFixtureBuilder::single_regression(QUEUE_LEN, failing_from).build()
}

#[test]
fn default_search_reports_observed_adjacent_with_unexamined_revisions() {
    let fixture = match persistent_regression_fixture(10) {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };
    let outcome = match run_qual_queue(
        fixture.dir.path(),
        &fixture.commits,
        0,
        QUEUE_LEN - 1,
        marker_probe(platform_shell()),
        QualPolicy::deterministic(),
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            assert!(false, "localize must succeed: {err:?}");
            return;
        }
    };

    assert!(
        outcome.executions < QUEUE_LEN / 2,
        "default search must stay cheap, used {} executions",
        outcome.executions
    );
    assert_eq!(
        outcome.observed_revisions, outcome.executions,
        "deterministic single-shot probes must equal recorded observations"
    );
    match &outcome.outcome {
        LocalizationOutcome::FirstBad {
            basis, confidence, ..
        } => {
            match basis {
                BoundaryBasis::ObservedAdjacent { unexamined } => {
                    assert_eq!(
                        *unexamined,
                        (QUEUE_LEN - outcome.observed_revisions) as u32,
                        "basis must account for every unobserved revision"
                    );
                    assert!(*unexamined > 0, "default search leaves history unexamined");
                }
                other => {
                    assert!(
                        false,
                        "default search must report an observed adjacent basis, got {other:?}"
                    );
                }
            }
            assert_eq!(
                *confidence,
                Confidence::high(),
                "confidence describes the directly observed pair"
            );
        }
        other => {
            assert!(false, "expected FirstBad, got: {other:?}");
        }
    }
}

#[test]
fn sample_verification_without_contradiction_reports_unexamined_revisions() {
    let fixture = match persistent_regression_fixture(10) {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };
    let policy = QualPolicy {
        monotonicity: MonotonicityCheck::Sample(3),
        ..QualPolicy::deterministic()
    };
    let outcome = match run_qual_queue(
        fixture.dir.path(),
        &fixture.commits,
        0,
        QUEUE_LEN - 1,
        marker_probe(platform_shell()),
        policy,
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            assert!(false, "localize must succeed: {err:?}");
            return;
        }
    };

    match &outcome.outcome {
        LocalizationOutcome::FirstBad { basis, .. } => match basis {
            BoundaryBasis::SampledNoContradiction { probed, unexamined } => {
                assert_eq!(*probed, 3, "sample budget must be spent when tail remains");
                assert_eq!(
                    *unexamined,
                    (QUEUE_LEN - outcome.observed_revisions) as u32,
                    "basis must account for every unobserved revision"
                );
                assert!(*unexamined > 0);
                assert!(
                    !basis.is_exhaustive(),
                    "a bounded sample can never claim exhaustiveness"
                );
            }
            other => {
                assert!(
                    false,
                    "sampled verification without a contradiction must not claim proof, got {other:?}"
                );
            }
        },
        other => {
            assert!(false, "expected FirstBad, got: {other:?}");
        }
    }
}

#[test]
fn exhaustive_verification_observes_every_revision() {
    let fixture = match persistent_regression_fixture(10) {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };
    let policy = QualPolicy {
        monotonicity: MonotonicityCheck::Exhaustive,
        ..QualPolicy::deterministic()
    };
    let outcome = match run_qual_queue(
        fixture.dir.path(),
        &fixture.commits,
        0,
        QUEUE_LEN - 1,
        marker_probe(platform_shell()),
        policy,
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            assert!(false, "localize must succeed: {err:?}");
            return;
        }
    };

    assert_eq!(
        outcome.observed_revisions, QUEUE_LEN,
        "exhaustive verification must observe every revision exactly once"
    );
    assert_eq!(
        outcome.executions, QUEUE_LEN,
        "no revision should be probed twice in a deterministic exhaustive scan"
    );
    match &outcome.outcome {
        LocalizationOutcome::FirstBad {
            last_good,
            first_bad,
            basis,
            ..
        } => {
            assert_eq!(*basis, BoundaryBasis::Exhaustive);
            assert_eq!(*last_good, fixture.commits[9]);
            assert_eq!(*first_bad, fixture.commits[10]);
        }
        other => {
            assert!(false, "expected FirstBad, got: {other:?}");
        }
    }
    assert!(
        outcome.elapsed < Duration::from_secs(300),
        "must complete promptly, took {:?}",
        outcome.elapsed
    );
}

#[test]
fn exhaustive_verification_detects_an_interior_repair() {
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
    let policy = QualPolicy {
        monotonicity: MonotonicityCheck::Exhaustive,
        ..QualPolicy::deterministic()
    };
    let outcome = match run_qual_queue(
        fixture.dir.path(),
        &fixture.commits,
        0,
        QUEUE_LEN - 1,
        marker_probe(platform_shell()),
        policy,
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            assert!(false, "localize must succeed: {err:?}");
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
                "exhaustive scan must surface the observed repair, got {reasons:?}"
            );
            assert_eq!(*confidence, Confidence::low());
        }
        other => {
            assert!(
                false,
                "observed repair must not produce a clean boundary, got {other:?}"
            );
        }
    }
    assert_eq!(
        outcome.observed_revisions, QUEUE_LEN,
        "exhaustive mode must classify the full sequence, including after a contradiction"
    );
    assert!(
        outcome.executions <= QUEUE_LEN,
        "a full scan must not probe any revision twice, used {}",
        outcome.executions
    );
}

#[test]
fn exhaustive_budget_exhaustion_is_not_reported_as_exhaustive() {
    let fixture = match persistent_regression_fixture(10) {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };
    let policy = QualPolicy {
        max_probes: 8,
        monotonicity: MonotonicityCheck::Exhaustive,
        ..QualPolicy::deterministic()
    };
    let outcome = match run_qual_queue(
        fixture.dir.path(),
        &fixture.commits,
        0,
        QUEUE_LEN - 1,
        marker_probe(platform_shell()),
        policy,
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            assert!(false, "localize must succeed: {err:?}");
            return;
        }
    };

    match &outcome.outcome {
        LocalizationOutcome::FirstBad { basis, .. } => {
            assert!(
                !basis.is_exhaustive(),
                "budget truncation must not claim exhaustive observation"
            );
            assert!(
                basis.unexamined() > 0,
                "unexamined revisions must be reported, got {basis:?}"
            );
        }
        other => {
            assert!(false, "expected FirstBad within budget, got: {other:?}");
        }
    }
    assert!(
        outcome.observed_revisions <= 8 + 2,
        "max_probes bounds the search loop apart from the two boundary probes, observed {}",
        outcome.observed_revisions
    );
}
