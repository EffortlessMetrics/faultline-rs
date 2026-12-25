//! Queue honesty qualification: no PR is blamed for a failure it was not
//! shown to cause, contradictory evidence is not settled by list order, and a
//! finished diagnosis survives an incomplete verification.
//!
//! Checks are in-process functions of the checked-out files, so skipped and
//! timed-out states are deterministic. Git integration is real.

use faultline_codes::{ObservationClass, ProbeKind};
use faultline_fixtures::{MergeQueueFixture, MergeQueueFixtureBuilder, MergeQueuePr};
use faultline_git::GitAdapter;
use faultline_ports::{ProbePort, QueueIntegrationPort};
use faultline_queue::{
    NamedCheck, QUEUE_REQUEST_SCHEMA_VERSION, QueueController, QueueDiagnosisPolicy,
    QueueDiagnosisRequest, QueueDiagnosisStatus, RecoveryOutcome, RecoveryPlanDecision,
    RecoveryReport, RecoveryVerification, ReproductionAssessment, SuppliedObservation,
};
use faultline_types::{
    AttributionBasis, CheckedOutRevision, CommitId, FaultlineError, IntegrationStrategy,
    ProbeObservation, ProbeSpec, QueueEntry, Result,
};
use std::cell::Cell;
use std::path::Path;

/// Class and stderr of `check` for a checkout.
type Verdict = fn(check: &str, checkout: &Path) -> (ObservationClass, &'static str);

const PASS: (ObservationClass, &str) = (ObservationClass::Pass, "");
const FAIL: (ObservationClass, &str) = (ObservationClass::Fail, "AssertionError");
const SKIP: (ObservationClass, &str) = (ObservationClass::Skip, "");
const TIMEOUT: (ObservationClass, &str) = (ObservationClass::Indeterminate, "");

struct FileProbe {
    verdict: Verdict,
    executions: Cell<usize>,
}

impl ProbePort for FileProbe {
    fn run(&self, checkout: &CheckedOutRevision, probe: &ProbeSpec) -> Result<ProbeObservation> {
        self.executions.set(self.executions.get() + 1);
        let check = match probe {
            ProbeSpec::Exec { program, .. } => program.as_str(),
            ProbeSpec::Shell { script, .. } => script.as_str(),
        };
        let (class, stderr) = (self.verdict)(check, &checkout.path);
        Ok(ProbeObservation {
            commit: checkout.commit.clone(),
            class,
            kind: ProbeKind::Test,
            exit_code: None,
            timed_out: class == ObservationClass::Indeterminate,
            duration_ms: 0,
            stdout: String::new(),
            stderr: stderr.to_string(),
            sequence_index: 0,
            signal_number: None,
            probe_command: String::new(),
            working_dir: String::new(),
            flake_signal: None,
        })
    }
}

fn check(id: &str, signature: Option<&str>) -> NamedCheck {
    NamedCheck {
        id: id.into(),
        probe: ProbeSpec::Exec {
            kind: ProbeKind::Test,
            program: id.into(),
            args: vec![],
            env: vec![],
            timeout_seconds: 60,
        },
        expected_failure_signature: signature.map(str::to_string),
    }
}

/// Queue in which every id adds an empty file with its own name.
fn marker_queue(ids: &[&str]) -> std::result::Result<MergeQueueFixture, String> {
    ids.iter()
        .fold(MergeQueueFixtureBuilder::new(), |builder, id| {
            builder.pr(MergeQueuePr::new(*id).write("change", id, ""))
        })
        .build()
}

fn request(
    fixture: &MergeQueueFixture,
    checks: Vec<NamedCheck>,
    strategy: IntegrationStrategy,
) -> Result<QueueDiagnosisRequest> {
    let head = GitAdapter::new(fixture.dir.path())?
        .integrate_with_strategy(&fixture.base, &fixture.entries, strategy)?
        .last()
        .cloned();
    Ok(QueueDiagnosisRequest {
        schema_version: QUEUE_REQUEST_SCHEMA_VERSION.to_string(),
        repo_root: fixture.dir.path().to_path_buf(),
        base: fixture.base.clone(),
        entries: fixture.entries.clone(),
        checks,
        policy: QueueDiagnosisPolicy::default(),
        expected_failed_commit: head,
        integration_strategy: strategy,
        repository_identity: None,
        environment_fingerprint: None,
        queue_generation: None,
        supplied_observations: Vec::new(),
    })
}

fn recover(request: &QueueDiagnosisRequest, verdict: Verdict) -> Result<(RecoveryReport, usize)> {
    let git = GitAdapter::new(&request.repo_root)?;
    let probe = FileProbe {
        verdict,
        executions: Cell::new(0),
    };
    let report = QueueController::new(&git, &git, &probe, &git).recover(request)?;
    Ok((report, probe.executions.get()))
}

fn has(checkout: &Path, names: &[&str]) -> bool {
    names.iter().all(|name| checkout.join(name).exists())
}

fn implicated(report: &RecoveryReport) -> Vec<Vec<String>> {
    report
        .diagnosis
        .findings
        .iter()
        .map(|finding| finding.implicated_entries.clone())
        .collect()
}

/// Text of every unresolved finding.
fn unresolved_reasons(report: &RecoveryReport) -> String {
    report
        .diagnosis
        .findings
        .iter()
        .filter_map(|finding| match &finding.basis {
            AttributionBasis::Unresolved { reasons } => Some(reasons.join("\n")),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_nobody_evicted(report: &RecoveryReport) {
    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Inconclusive);
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Refused);
    assert!(report.plan.quarantined_entries.is_empty());
    assert!(
        matches!(
            &report.outcome,
            RecoveryOutcome::DiagnosisInconclusive { reasons, .. } if !reasons.is_empty()
        ),
        "got {:?}",
        report.outcome
    );
}

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

#[test]
fn merge_strategy_attributes_prs_branched_from_the_baseline() -> TestResult {
    for ids in [&["bad"][..], &["good", "bad", "last"][..]] {
        let fixture = marker_queue(ids)?;
        let request = request(
            &fixture,
            vec![check("ci", None)],
            IntegrationStrategy::Merge,
        )?;
        let (report, _) = recover(
            &request,
            |_, dir| {
                if has(dir, &["bad"]) { FAIL } else { PASS }
            },
        )?;
        assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Complete);
        assert_eq!(implicated(&report), vec![vec!["bad".to_string()]]);
        assert!(matches!(report.outcome, RecoveryOutcome::Recovered { .. }));
    }
    Ok(())
}

#[test]
fn rebase_strategy_attributes_a_fault_in_an_early_commit_of_a_multi_commit_pr() -> TestResult {
    let fixture = MergeQueueFixtureBuilder::new()
        .neutral_pr("first")
        .pr(MergeQueuePr::new("multi")
            .write("introduces the bug", "bad", "")
            .write("unrelated", "other", ""))
        .neutral_pr("last")
        .build()?;
    let request = request(
        &fixture,
        vec![check("ci", None)],
        IntegrationStrategy::Rebase,
    )?;
    let (report, _) = recover(
        &request,
        |_, dir| {
            if has(dir, &["bad"]) { FAIL } else { PASS }
        },
    )?;
    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Complete);
    assert_eq!(implicated(&report), vec![vec!["multi".to_string()]]);
    assert!(matches!(report.outcome, RecoveryOutcome::Recovered { .. }));
    Ok(())
}

#[test]
fn residual_diagnosis_continues_after_an_interaction() -> TestResult {
    let fixture = marker_queue(&["a", "b", "c", "bad"])?;
    let request = request(
        &fixture,
        vec![check("ci", None)],
        IntegrationStrategy::Squash,
    )?;
    let (report, _) = recover(&request, |_, dir| {
        if has(dir, &["a", "b"]) || has(dir, &["bad"]) {
            FAIL
        } else {
            PASS
        }
    })?;
    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Complete);
    assert_eq!(
        implicated(&report),
        vec![
            vec!["a".to_string(), "b".to_string()],
            vec!["bad".to_string()]
        ]
    );
    assert_eq!(report.plan.kept_entries, vec!["c".to_string()]);
    assert!(matches!(report.outcome, RecoveryOutcome::Recovered { .. }));
    Ok(())
}

#[test]
fn isolated_failure_with_another_signature_is_not_blamed() -> TestResult {
    // `b` needs the file `a` adds. Alone it fails, but not in the way the
    // queue failed.
    let fixture = marker_queue(&["a", "b"])?;
    let request = request(
        &fixture,
        vec![check("ci", Some("AssertionError"))],
        IntegrationStrategy::Squash,
    )?;
    let (report, _) = recover(&request, |_, dir| {
        match (has(dir, &["a"]), has(dir, &["b"])) {
            (true, true) => FAIL,
            (false, true) => (ObservationClass::Fail, "missing config"),
            _ => PASS,
        }
    })?;
    assert_nobody_evicted(&report);
    assert!(
        unresolved_reasons(&report)
            .contains("isolated change 'b' failed without the expected failure signature")
    );
    Ok(())
}

#[test]
fn residual_failure_with_another_signature_is_inconclusive() -> TestResult {
    let fixture = marker_queue(&["bad", "other"])?;
    let request = request(
        &fixture,
        vec![check("ci", Some("AssertionError"))],
        IntegrationStrategy::Squash,
    )?;
    let (report, _) = recover(&request, |_, dir| {
        if has(dir, &["bad"]) {
            FAIL
        } else if has(dir, &["other"]) {
            (ObservationClass::Fail, "disk full")
        } else {
            PASS
        }
    })?;
    assert_nobody_evicted(&report);
    assert!(
        unresolved_reasons(&report)
            .contains("remaining queue head failed without the expected failure signature")
    );
    Ok(())
}

#[test]
fn budget_exhaustion_during_verification_keeps_the_diagnosis() -> TestResult {
    let fixture = marker_queue(&["bad-lint", "bad-test", "good"])?;
    let verdict: Verdict = |check, dir| {
        if has(dir, &[&format!("bad-{check}")]) {
            FAIL
        } else {
            PASS
        }
    };
    let mut request = request(
        &fixture,
        vec![check("lint", None), check("test", None)],
        IntegrationStrategy::Squash,
    )?;
    let (report, _) = recover(&request, verdict)?;
    let diagnosis_cost =
        report.accounting.predicate_executions - report.accounting.verification_executions;
    assert!(report.accounting.verification_executions > 0);

    request.policy.max_total_probes = Some(diagnosis_cost);
    let (report, executions) = recover(&request, verdict)?;
    assert_eq!(executions, diagnosis_cost);
    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Complete);
    assert_eq!(report.diagnosis.findings.len(), 2);
    assert_eq!(report.verification, None);
    assert!(
        matches!(
            &report.outcome,
            RecoveryOutcome::Refused { reasons }
                if reasons.iter().any(|reason| reason.contains("verification could not complete"))
        ),
        "got {:?}",
        report.outcome
    );
    Ok(())
}

/// Queue in which `dependent` applies only on top of `bad-lint` or
/// `bad-test`, so it can be reconstructed for each check but not once both
/// attributed entries are held out.
#[test]
fn unapplicable_kept_queue_keeps_the_diagnosis() -> TestResult {
    let mut fixture = marker_queue(&["bad-lint", "bad-test"])?;
    let git = |args: &[&str]| -> std::result::Result<String, Box<dyn std::error::Error>> {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(fixture.dir.path())
            .output()?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    };
    // Baseline removes the line that both early PRs restore. The third PR
    // branched before the removal and edits that line.
    let edit = |line: &str, message: &str| {
        std::fs::write(fixture.dir.path().join("shared"), line)?;
        git(&["add", "."])?;
        git(&["commit", "-q", "-m", message])?;
        git(&["rev-parse", "HEAD"])
    };
    let old = edit("original\n", "original line")?;
    let base = edit("replaced\n", "replace line")?;
    let mut heads = Vec::new();
    for id in ["bad-lint", "bad-test"] {
        git(&["checkout", "-q", "--detach", &base])?;
        std::fs::write(fixture.dir.path().join(id), "")?;
        heads.push((id, edit("original\n", "restore line")?));
    }
    git(&["checkout", "-q", "--detach", &old])?;
    heads.push(("dependent", edit("edited\n", "edit line")?));
    fixture.base = CommitId(base);
    fixture.entries = heads
        .into_iter()
        .map(|(id, head)| QueueEntry {
            id: id.to_string(),
            head: CommitId(head),
        })
        .collect();

    let request = request(
        &fixture,
        vec![check("lint", None), check("test", None)],
        IntegrationStrategy::Squash,
    )?;
    let (report, _) = recover(&request, |check, dir| {
        if has(dir, &[&format!("bad-{check}")]) {
            FAIL
        } else {
            PASS
        }
    })?;
    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Complete);
    assert_eq!(
        implicated(&report),
        vec![vec!["bad-lint".to_string()], vec!["bad-test".to_string()]]
    );
    assert_eq!(report.verification, None);
    assert!(
        matches!(
            &report.outcome,
            RecoveryOutcome::RecoveryFailed { failing_checks, reasons }
                if failing_checks.is_empty()
                    && reasons.iter().any(|reason| reason.contains("could not be reconstructed"))
        ),
        "got {:?}",
        report.outcome
    );

    // The same dependency met during attribution is an unresolved finding,
    // not an aborted investigation: `dependent` cannot be tested alone.
    let (report, _) = recover(&request, |check, dir| {
        let edited = std::fs::read_to_string(dir.join("shared"))
            .is_ok_and(|content| content.trim() == "edited");
        if check == "lint" && edited {
            FAIL
        } else {
            PASS
        }
    })?;
    assert_nobody_evicted(&report);
    assert!(
        unresolved_reasons(&report)
            .contains("isolated change 'dependent' could not be reconstructed")
    );
    Ok(())
}

#[test]
fn requests_that_cannot_be_honored_are_rejected_before_probing() -> TestResult {
    let fixture = marker_queue(&["bad"])?;
    let valid = request(
        &fixture,
        vec![check("ci", None)],
        IntegrationStrategy::Squash,
    )?;
    let verdict: Verdict = |_, dir| if has(dir, &["bad"]) { FAIL } else { PASS };
    let (report, _) = recover(&valid, verdict)?;

    let mut retries = valid.clone();
    retries.policy.search.flake_policy.retries = 3;
    let mut version = valid.clone();
    version.schema_version = "9.0.0".into();
    let mut base = valid.clone();
    base.base = CommitId("main".into());
    let mut head = valid.clone();
    for entry in &mut head.entries {
        entry.head = CommitId("pr-0".into());
    }
    let mut expected = valid.clone();
    expected.expected_failed_commit = Some(CommitId("abc1234".into()));
    let mut empty_signature = valid.clone();
    empty_signature.checks = vec![check("ci", Some(""))];
    let mut blank_signature = valid.clone();
    blank_signature.checks = vec![check("ci", Some(" \n"))];

    let git = GitAdapter::new(fixture.dir.path())?;
    let probe = FileProbe {
        verdict,
        executions: Cell::new(0),
    };
    let controller = QueueController::new(&git, &git, &probe, &git);
    for (request, named) in [
        (retries, "flake_policy.retries"),
        (version, "schema_version"),
        (base, "base"),
        (head, "head of entry 'bad'"),
        (expected, "expected_failed_commit"),
        (empty_signature, "expected_failure_signature"),
        (blank_signature, "expected_failure_signature"),
    ] {
        for result in [
            controller.recover(&request).map(|_| ()),
            controller
                .verify_recovery(&request, &report.plan)
                .map(|_| ()),
        ] {
            assert!(
                matches!(&result, Err(FaultlineError::InvalidInput(message)) if message.contains(named)),
                "expected invalid input naming {named}, got {result:?}"
            );
        }
    }
    assert_eq!(probe.executions.get(), 0);
    assert!(matches!(
        controller.verify_recovery(&valid, &report.plan)?,
        RecoveryVerification::Verified { .. }
    ));
    Ok(())
}

#[test]
fn unusable_queue_head_is_not_described_as_passing() -> TestResult {
    let fixture = marker_queue(&["a"])?;
    let request = request(
        &fixture,
        vec![check("ci", None)],
        IntegrationStrategy::Squash,
    )?;
    let verdicts: [Verdict; 2] = [
        |_, dir| if has(dir, &["a"]) { SKIP } else { PASS },
        |_, dir| if has(dir, &["a"]) { TIMEOUT } else { PASS },
    ];
    for verdict in verdicts {
        let (report, _) = recover(&request, verdict)?;
        assert_nobody_evicted(&report);
        assert!(
            matches!(
                &report.diagnosis.reproduction,
                ReproductionAssessment::Incomplete { reasons } if !reasons.is_empty()
            ),
            "got {:?}",
            report.diagnosis.reproduction
        );
    }
    Ok(())
}

#[test]
fn unusable_baseline_is_not_described_as_failing() -> TestResult {
    let fixture = marker_queue(&["a"])?;
    let request = request(
        &fixture,
        vec![check("ci", None)],
        IntegrationStrategy::Squash,
    )?;
    let verdicts: [(Verdict, &str); 2] = [
        (|_, _| SKIP, "baseline evaluated as Skip"),
        (|_, _| TIMEOUT, "baseline evaluated as Indeterminate"),
    ];
    for (verdict, reason) in verdicts {
        let (report, _) = recover(&request, verdict)?;
        assert_nobody_evicted(&report);
        assert!(unresolved_reasons(&report).contains(reason));
        assert!(
            matches!(
                &report.diagnosis.reproduction,
                ReproductionAssessment::Incomplete { reasons } if !reasons.is_empty()
            ),
            "got {:?}",
            report.diagnosis.reproduction
        );
    }

    let (report, _) = recover(&request, |_, _| FAIL)?;
    assert_eq!(
        report.diagnosis.status,
        QueueDiagnosisStatus::BaselineNotGood
    );
    assert_eq!(
        report.diagnosis.reproduction,
        ReproductionAssessment::BaselineNotGood {
            failing_checks: vec!["ci".into()]
        }
    );
    Ok(())
}

#[test]
fn unusable_kept_queue_is_not_described_as_failing() -> TestResult {
    // Each check attributes one entry; the queue without both is first
    // probed by verification, where it times out.
    let fixture = marker_queue(&["bad-lint", "bad-test", "good"])?;
    let request = request(
        &fixture,
        vec![check("lint", None), check("test", None)],
        IntegrationStrategy::Squash,
    )?;
    let (report, _) = recover(&request, |check, dir| {
        if has(dir, &[&format!("bad-{check}")]) {
            FAIL
        } else if has(dir, &["good"]) && !has(dir, &["bad-lint"]) && !has(dir, &["bad-test"]) {
            TIMEOUT
        } else {
            PASS
        }
    })?;
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Proposed);
    assert!(
        matches!(
            &report.outcome,
            RecoveryOutcome::RecoveryFailed { reasons, .. }
                if reasons == &["the listed checks did not pass on the reconstructed queue"]
        ),
        "got {:?}",
        report.outcome
    );
    Ok(())
}

#[test]
fn dependent_pr_is_not_blamed_when_a_subset_drops_its_predecessor() -> TestResult {
    // `x` and `b` fail together. `a2` is stacked on `a1`, so any subset with
    // `a2` but not `a1` fails for a reason the queue never had.
    for ids in [
        &["x", "a1", "a2", "b"][..],
        &["a1", "x", "a2", "b"][..],
        &["x", "a1", "a2", "b", "last"][..],
    ] {
        let fixture = marker_queue(ids)?;
        let request = self::request(
            &fixture,
            vec![check("ci", None)],
            IntegrationStrategy::Squash,
        )?;
        let (report, _) = recover(&request, |_, dir| {
            if has(dir, &["x", "b"]) || (has(dir, &["a2"]) && !has(dir, &["a1"])) {
                FAIL
            } else {
                PASS
            }
        })?;
        assert_nobody_evicted(&report);
        assert_eq!(implicated(&report), vec![vec!["b".to_string()]], "{ids:?}");
        let reasons = unresolved_reasons(&report);
        assert!(
            reasons.contains("a2") && reasons.contains("the queue passed until 'b' was added"),
            "{ids:?}: got {reasons}"
        );
    }

    // The predecessor itself belongs to the interaction.
    let fixture = marker_queue(&["a1", "a2", "b"])?;
    let request = self::request(
        &fixture,
        vec![check("ci", None)],
        IntegrationStrategy::Squash,
    )?;
    let (report, _) = recover(&request, |_, dir| {
        if has(dir, &["a1", "b"]) || (has(dir, &["a2"]) && !has(dir, &["a1"])) {
            FAIL
        } else {
            PASS
        }
    })?;
    assert_nobody_evicted(&report);
    assert_eq!(implicated(&report), vec![vec!["b".to_string()]]);

    // `b` breaks `a2` only when a predecessor of `a2` is missing, so [a2, b]
    // fails although each passes alone. The real partner of `b` is `x`.
    let cases: [(&[&str], Verdict); 3] = [
        (&["a1", "x", "a2", "b"], |_, dir| {
            if has(dir, &["x", "b"]) || (has(dir, &["a2", "b"]) && !has(dir, &["a1"])) {
                FAIL
            } else {
                PASS
            }
        }),
        (&["a0", "a1", "x", "a2", "b"], |_, dir| {
            if has(dir, &["x", "b"]) || (has(dir, &["a2", "b"]) && !has(dir, &["a0", "a1"])) {
                FAIL
            } else {
                PASS
            }
        }),
        (&["a0", "x", "a1", "a2", "b"], |_, dir| {
            if has(dir, &["x", "b"]) || (has(dir, &["a2", "b"]) && !has(dir, &["a0", "a1"])) {
                FAIL
            } else {
                PASS
            }
        }),
    ];
    for (ids, verdict) in cases {
        let fixture = marker_queue(ids)?;
        let request = self::request(
            &fixture,
            vec![check("ci", None)],
            IntegrationStrategy::Squash,
        )?;
        let (report, _) = recover(&request, verdict)?;
        assert_nobody_evicted(&report);
        assert_eq!(implicated(&report), vec![vec!["b".to_string()]], "{ids:?}");
        let reasons = unresolved_reasons(&report);
        assert!(
            reasons.contains("without 'a2' still fails"),
            "{ids:?}: got {reasons}"
        );
    }
    Ok(())
}

#[test]
fn pr_stacked_on_a_held_out_interaction_member_is_not_blamed() -> TestResult {
    // `a` and `b` fail together. `dependent` needs `a`, so it fails only
    // because the diagnosis held `a` out.
    let fixture = marker_queue(&["a", "b", "dependent"])?;
    let request = request(
        &fixture,
        vec![check("ci", None)],
        IntegrationStrategy::Squash,
    )?;
    let verdicts: [(Verdict, &str); 2] = [
        (
            |_, dir| match (has(dir, &["a"]), has(dir, &["b"]), has(dir, &["dependent"])) {
                (true, true, _) | (false, _, true) => FAIL,
                _ => PASS,
            },
            "[a, dependent] passed",
        ),
        (
            |_, dir| match (has(dir, &["a"]), has(dir, &["b"]), has(dir, &["dependent"])) {
                (true, true, _) | (false, _, true) => FAIL,
                (true, false, true) => TIMEOUT,
                _ => PASS,
            },
            "[a, dependent] evaluated as Indeterminate",
        ),
    ];
    for (verdict, reason) in verdicts {
        let (report, _) = recover(&request, verdict)?;
        assert_nobody_evicted(&report);
        assert_eq!(
            implicated(&report),
            vec![
                vec!["a".to_string(), "b".to_string()],
                vec!["dependent".to_string()]
            ]
        );
        assert!(
            unresolved_reasons(&report).contains(reason),
            "got {}",
            unresolved_reasons(&report)
        );
    }

    // `c` also needs a change that is still queued, or members of two
    // interactions, or `e` fails with the restored member, or both. In the last
    // queue `x` is the partner of `c`, and `m` only needs `a` and `d`.
    let cases: [(&[&str], Verdict, &[&[&str]], &str); 6] = [
        (
            &["d", "a", "b", "c"],
            |_, dir| {
                if has(dir, &["a", "b"]) || (has(dir, &["c"]) && !has(dir, &["a", "d"])) {
                    FAIL
                } else {
                    PASS
                }
            },
            &[&["a", "b"]],
            "[d, a, c] passed",
        ),
        (
            &["a", "b", "p", "q", "c"],
            |_, dir| {
                if has(dir, &["a", "b"])
                    || has(dir, &["p", "q"])
                    || (has(dir, &["c"]) && !has(dir, &["a", "p"]))
                {
                    FAIL
                } else {
                    PASS
                }
            },
            &[&["a", "b"], &["p", "q"]],
            "[a, p, c] passed",
        ),
        (
            &["a", "b", "p", "q", "c"],
            |_, dir| {
                if has(dir, &["a", "b"])
                    || has(dir, &["p", "q"])
                    || (has(dir, &["c"]) && !has(dir, &["b", "q"]))
                {
                    FAIL
                } else {
                    PASS
                }
            },
            &[&["a", "b"], &["p", "q"]],
            "[b, q, c] passed",
        ),
        (
            &["a", "b", "e", "c"],
            |_, dir| {
                if has(dir, &["a", "b"])
                    || has(dir, &["a", "e"])
                    || (has(dir, &["c"]) && !has(dir, &["a"]))
                {
                    FAIL
                } else {
                    PASS
                }
            },
            &[&["a", "b"]],
            "[a, c] passed",
        ),
        (
            &["d", "a", "b", "e", "c"],
            |_, dir| {
                if has(dir, &["a", "b"])
                    || has(dir, &["a", "e"])
                    || (has(dir, &["c"]) && !has(dir, &["a", "d"]))
                {
                    FAIL
                } else {
                    PASS
                }
            },
            &[&["a", "b"]],
            "[d, a, e, c] without 'c' still fails",
        ),
        (
            &["d", "a", "b", "x", "m", "c"],
            |_, dir| {
                if has(dir, &["a", "b"])
                    || has(dir, &["a", "x", "c"])
                    || (has(dir, &["m", "c"]) && !has(dir, &["a", "d"]))
                {
                    FAIL
                } else {
                    PASS
                }
            },
            &[&["a", "b"]],
            "[d, a, x, m, c] without 'm' still fails",
        ),
    ];
    for (ids, verdict, interactions, reason) in cases {
        let fixture = marker_queue(ids)?;
        let request = self::request(
            &fixture,
            vec![check("ci", None)],
            IntegrationStrategy::Squash,
        )?;
        let (report, _) = recover(&request, verdict)?;
        assert_nobody_evicted(&report);
        let mut expected: Vec<Vec<String>> = interactions
            .iter()
            .map(|members| members.iter().map(|id| id.to_string()).collect())
            .collect();
        expected.push(vec!["c".to_string()]);
        assert_eq!(implicated(&report), expected, "{ids:?}");
        let reasons = unresolved_reasons(&report);
        assert!(reasons.contains(reason), "{ids:?}: got {reasons}");
    }
    Ok(())
}

#[test]
fn stacked_prs_keep_a_correct_attribution() -> TestResult {
    // `a3` needs `a2`, which needs `a1`. `bad` breaks the check alone; `x`
    // and `y` break it together.
    let fixture = marker_queue(&["a1", "a2", "a3", "bad"])?;
    let request = request(
        &fixture,
        vec![check("ci", None)],
        IntegrationStrategy::Squash,
    )?;
    let (report, _) = recover(&request, |_, dir| {
        let broken_stack =
            (has(dir, &["a2"]) && !has(dir, &["a1"])) || (has(dir, &["a3"]) && !has(dir, &["a2"]));
        if has(dir, &["bad"]) || broken_stack {
            FAIL
        } else {
            PASS
        }
    })?;
    assert_eq!(implicated(&report), vec![vec!["bad".to_string()]]);
    assert_eq!(report.plan.kept_entries, vec!["a1", "a2", "a3"]);
    assert!(matches!(report.outcome, RecoveryOutcome::Recovered { .. }));

    let fixture = marker_queue(&["a1", "a2", "x", "y"])?;
    let request = self::request(
        &fixture,
        vec![check("ci", None)],
        IntegrationStrategy::Squash,
    )?;
    let (report, _) = recover(&request, |_, dir| {
        if has(dir, &["x", "y"]) || (has(dir, &["a2"]) && !has(dir, &["a1"])) {
            FAIL
        } else {
            PASS
        }
    })?;
    assert_eq!(
        implicated(&report),
        vec![vec!["x".to_string(), "y".to_string()]]
    );
    assert_eq!(report.plan.kept_entries, vec!["a1", "a2"]);
    assert!(matches!(report.outcome, RecoveryOutcome::Recovered { .. }));

    // A residual fault behind two interactions fails with every combination of
    // their members put back.
    let fixture = marker_queue(&["a1", "a2", "x", "y", "p", "q", "bad"])?;
    let request = self::request(
        &fixture,
        vec![check("ci", None)],
        IntegrationStrategy::Squash,
    )?;
    let (report, _) = recover(&request, |_, dir| {
        if has(dir, &["x", "y"])
            || has(dir, &["p", "q"])
            || has(dir, &["bad"])
            || (has(dir, &["a2"]) && !has(dir, &["a1"]))
        {
            FAIL
        } else {
            PASS
        }
    })?;
    assert_eq!(
        implicated(&report),
        vec![
            vec!["x".to_string(), "y".to_string()],
            vec!["p".to_string(), "q".to_string()],
            vec!["bad".to_string()]
        ]
    );
    assert_eq!(report.plan.kept_entries, vec!["a1", "a2"]);
    assert!(matches!(report.outcome, RecoveryOutcome::Recovered { .. }));
    Ok(())
}

#[test]
fn interaction_requires_every_member_removal_to_be_observed() -> TestResult {
    // `a` and `c` interact and `b` is innocent, but the state that would
    // clear `b` cannot be judged.
    let fixture = marker_queue(&["a", "b", "c"])?;
    let request = request(
        &fixture,
        vec![check("ci", None)],
        IntegrationStrategy::Squash,
    )?;
    let verdicts: [(Verdict, &str); 2] = [
        (
            |_, dir| match (has(dir, &["a", "c"]), has(dir, &["b"])) {
                (true, true) => FAIL,
                (true, false) => SKIP,
                _ => PASS,
            },
            "[a, c] evaluated as Skip",
        ),
        (
            |_, dir| match (has(dir, &["a", "c"]), has(dir, &["b"])) {
                (true, true) => FAIL,
                (true, false) => TIMEOUT,
                _ => PASS,
            },
            "[a, c] evaluated as Indeterminate",
        ),
    ];
    for (verdict, reason) in verdicts {
        let (report, _) = recover(&request, verdict)?;
        assert_nobody_evicted(&report);
        assert!(
            unresolved_reasons(&report).contains(reason),
            "got {}",
            unresolved_reasons(&report)
        );
    }
    Ok(())
}

#[test]
fn unusable_coarse_subset_does_not_block_a_minimal_interaction() -> TestResult {
    // The first split tries [c, d], which is skipped; finer splits still
    // reduce the failing queue to `a` and `d`.
    let fixture = marker_queue(&["a", "b", "c", "d"])?;
    let request = request(
        &fixture,
        vec![check("ci", None)],
        IntegrationStrategy::Squash,
    )?;
    let (report, _) = recover(&request, |_, dir| {
        if has(dir, &["a", "d"]) {
            FAIL
        } else if has(dir, &["c", "d"]) && !has(dir, &["b"]) {
            SKIP
        } else {
            PASS
        }
    })?;
    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Complete);
    assert_eq!(
        implicated(&report),
        vec![vec!["a".to_string(), "d".to_string()]]
    );
    assert!(
        report
            .diagnosis
            .experiments
            .iter()
            .any(|experiment| experiment.class == ObservationClass::Skip),
        "the skipped split must have been reached"
    );
    Ok(())
}

#[test]
fn conflicting_supplied_observations_are_rejected_in_either_order() -> TestResult {
    let fixture = marker_queue(&["good", "bad"])?;
    let named = check("ci", None);
    let mut request = request(&fixture, vec![named.clone()], IntegrationStrategy::Squash)?;
    let git = GitAdapter::new(fixture.dir.path())?;
    let head = request
        .expected_failed_commit
        .clone()
        .ok_or("queue head must materialize")?;
    request.repository_identity = Some("github.com/example/repo".into());
    request.environment_fingerprint = Some("linux".into());
    let record = |id: &str, class| -> Result<SuppliedObservation> {
        Ok(SuppliedObservation {
            id: id.into(),
            source: "github-actions".into(),
            repository: "github.com/example/repo".into(),
            commit: head.clone(),
            tree: git.tree_id(&head)?,
            check_id: named.id.clone(),
            check_fingerprint: named.check_fingerprint(),
            environment_fingerprint: "linux".into(),
            class,
            failure_signature: None,
        })
    };
    let failed = record("first-run", ObservationClass::Fail)?;
    let passed = record("second-run", ObservationClass::Pass)?;
    for order in [
        vec![failed.clone(), passed.clone()],
        vec![passed.clone(), failed.clone()],
    ] {
        request.supplied_observations = order;
        let (report, executions) = recover(
            &request,
            |_, dir| {
                if has(dir, &["bad"]) { FAIL } else { PASS }
            },
        )?;
        assert_eq!(implicated(&report), vec![vec!["bad".to_string()]]);
        assert!(report.diagnosis.reused_evidence.is_empty());
        assert_eq!(executions, report.accounting.predicate_executions);
        let mut rejected: Vec<&str> = report
            .diagnosis
            .rejected_evidence
            .iter()
            .filter(|record| record.reason.contains("conflicting supplied observations"))
            .map(|record| record.supplied_id.as_str())
            .collect();
        rejected.sort_unstable();
        assert_eq!(rejected, vec!["first-run", "second-run"]);
    }

    // Agreeing records are still reused.
    let mut agreeing = passed;
    agreeing.class = ObservationClass::Fail;
    request.supplied_observations = vec![failed, agreeing];
    let (report, _) = recover(
        &request,
        |_, dir| {
            if has(dir, &["bad"]) { FAIL } else { PASS }
        },
    )?;
    assert_eq!(report.diagnosis.reused_evidence.len(), 1);
    assert!(report.diagnosis.rejected_evidence.is_empty());
    Ok(())
}
