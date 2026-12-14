//! Operational qualification: reference merge-queue recovery loop.
//!
//! Three 20-PR scenarios demonstrate Faultline's differentiated value:
//! 1. one bad PR: cheap diagnosis, causal isolation, verified recovery;
//! 2. two independently bad PRs: both isolated in one investigation with
//!    observation reuse instead of restarting diagnosis from scratch;
//! 3. two individually passing but incompatible PRs: the interaction subset
//!    is identified without blaming either PR independently.
//!
//! Each scenario writes a machine-readable recovery report and checks that
//! the reconstructed queue is verified before being described as recovered.

use faultline_codes::{ObservationClass, ProbeKind};
use faultline_fixtures::{
    FileOp, MergeQueueFixture, MergeQueueFixtureBuilder, MergeQueuePr, fail_if_all_markers_script,
    fail_if_any_marker_script,
};
use faultline_git::GitAdapter;
use faultline_probe_exec::ExecProbeAdapter;
use faultline_qual::CountingProbe;
use faultline_queue::{
    QueueController, QueueDiagnosisPolicy, QueueDiagnosisRequest, QueueDiagnosisStatus,
    RecoveryOutcome, RecoveryPlanDecision, RecoveryReport, RecoveryVerification,
};
use faultline_types::{
    AttributionBasis, BoundaryBasis, MonotonicityCheck, ProbeSpec, QueueEntry, SearchPolicy,
    ShellKind,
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

fn shell_probe(shell: ShellKind, script: String) -> ProbeSpec {
    ProbeSpec::Shell {
        kind: ProbeKind::Test,
        shell,
        script,
        env: vec![],
        timeout_seconds: 60,
    }
}

fn default_policy() -> QueueDiagnosisPolicy {
    QueueDiagnosisPolicy {
        search: SearchPolicy::default(),
        max_subset_experiments: 40,
        max_total_probes: Some(160),
        max_diagnosis_rounds: 16,
        require_verified_boundary: false,
        require_reproduction_fidelity: true,
        require_failure_signature_match: false,
    }
}

fn expected_failed_head(fixture: &MergeQueueFixture) -> Option<faultline_types::CommitId> {
    let git = match GitAdapter::new(fixture.dir.path()) {
        Ok(git) => git,
        Err(err) => {
            assert!(
                false,
                "git adapter must initialize for expected head: {err:?}"
            );
            std::process::exit(1);
        }
    };
    match faultline_ports::QueueIntegrationPort::integrate(&git, &fixture.base, &fixture.entries) {
        Ok(states) => Some(
            states
                .last()
                .cloned()
                .unwrap_or_else(|| fixture.base.clone()),
        ),
        // Conflicting queues have no materializable full head; diagnosis
        // still reports UnapplicableChange explicitly.
        Err(_) => None,
    }
}

fn request(
    fixture: &MergeQueueFixture,
    checks: Vec<faultline_queue::NamedCheck>,
    policy: QueueDiagnosisPolicy,
) -> QueueDiagnosisRequest {
    QueueDiagnosisRequest {
        schema_version: faultline_queue::QUEUE_REQUEST_SCHEMA_VERSION.to_string(),
        repo_root: fixture.dir.path().to_path_buf(),
        base: fixture.base.clone(),
        entries: fixture.entries.clone(),
        checks,
        policy,
        expected_failed_commit: expected_failed_head(fixture),
        integration_strategy: Default::default(),
        repository_identity: None,
        environment_fingerprint: None,
        queue_generation: None,
        supplied_observations: Vec::new(),
    }
}

fn run_recovery(
    fixture: &MergeQueueFixture,
    request: &QueueDiagnosisRequest,
) -> (RecoveryReport, usize, Duration, tempfile::TempDir) {
    let git = match GitAdapter::new(fixture.dir.path()) {
        Ok(git) => git,
        Err(err) => {
            assert!(false, "git adapter must initialize: {err:?}");
            std::process::exit(1);
        }
    };
    let probe = CountingProbe::new(ExecProbeAdapter);
    let controller = QueueController::new(&git, &git, &probe, &git);
    let started = std::time::Instant::now();
    let report = match controller.recover(request) {
        Ok(report) => report,
        Err(err) => {
            assert!(false, "recovery must complete: {err:?}");
            std::process::exit(1);
        }
    };
    let elapsed = started.elapsed();
    let executions = probe.executions();
    println!(
        "queue-recovery metrics: executions={} predicate_executions={} cache_reuses={} checkouts={} integration_calls={} subset_experiments={} search_runs={} elapsed_ms={} outcome={:?}",
        executions,
        report.accounting.predicate_executions,
        report.accounting.cache_reuses,
        report.accounting.checkouts,
        report.accounting.integration_calls,
        report.accounting.subset_experiments,
        report.accounting.search_runs,
        elapsed.as_millis(),
        report.outcome
    );
    let artifact_dir = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(err) => {
            assert!(false, "artifact tempdir: {err}");
            std::process::exit(1);
        }
    };
    let path = artifact_dir.path().join("recovery-report.json");
    match serde_json::to_string_pretty(&report)
        .map_err(|err| err.to_string())
        .and_then(|json| {
            std::fs::write(&path, json).map_err(|err| err.to_string())?;
            let raw = std::fs::read_to_string(&path).map_err(|err| err.to_string())?;
            serde_json::from_str::<serde_json::Value>(&raw).map_err(|err| err.to_string())
        }) {
        Ok(parsed) => {
            assert!(
                parsed.get("diagnosis").is_some()
                    && parsed.get("plan").is_some()
                    && parsed.get("outcome").is_some()
                    && parsed.get("verification").is_some()
                    && parsed.get("comparison").is_some(),
                "machine-readable artifact must include diagnosis, plan, verification, outcome, and comparison"
            );
        }
        Err(err) => {
            assert!(false, "recovery artifact must round-trip: {err}");
        }
    }
    (report, executions, elapsed, artifact_dir)
}

fn neutral_queue(
    bad_writes: &[(usize, &str, &str)],
    gates: &[(usize, &str, &str)],
) -> MergeQueueFixture {
    let mut builder = MergeQueueFixtureBuilder::new();
    for index in 0..QUEUE_LEN {
        let id = format!("pr-{index:02}");
        if let Some((_, path, content)) = bad_writes.iter().find(|(i, _, _)| *i == index) {
            builder = builder.pr(MergeQueuePr::new(id.clone()).write(
                "introduces failure",
                &format!("{path}"),
                content,
            ));
        } else if let Some((_, path, content)) = gates.iter().find(|(i, _, _)| *i == index) {
            builder = builder.pr(MergeQueuePr::new(id.clone()).write(
                "adds gate",
                &format!("{path}"),
                content,
            ));
        } else {
            builder = builder.neutral_pr(id);
        }
    }
    builder.build().unwrap_or_else(|err| {
        assert!(false, "fixture must build: {err}");
        std::process::exit(1);
    })
}

#[test]
fn single_bad_pr_recovers_with_verified_reconstructed_queue() {
    let fixture = neutral_queue(&[(13, "fail-pr-13.txt", "broken\n")], &[]);
    let shell = platform_shell();
    let checks = vec![faultline_queue::NamedCheck {
        id: "ci".into(),
        probe: shell_probe(shell, fail_if_any_marker_script(shell, "fail-")),
        expected_failure_signature: None,
    }];
    let req = request(&fixture, checks, default_policy());
    let (report, executions, elapsed, artifact_dir) = run_recovery(&fixture, &req);

    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Complete);
    assert_eq!(report.diagnosis.findings.len(), 1);
    let finding = &report.diagnosis.findings[0];
    assert_eq!(finding.implicated_entries, vec!["pr-13".to_string()]);
    assert!(
        matches!(finding.basis, AttributionBasis::IsolatedFailure { .. }),
        "bad PR must be causally isolated"
    );
    assert!(
        matches!(
            finding.boundary_basis,
            Some(BoundaryBasis::ObservedAdjacent { .. })
        ),
        "default search should report its observed-adjacent basis honestly"
    );
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Proposed);
    assert_eq!(report.plan.quarantined_entries, vec!["pr-13".to_string()]);
    assert_eq!(report.plan.kept_entries.len(), QUEUE_LEN - 1);
    match &report.verification {
        Some(RecoveryVerification::Verified {
            reconstructed_entries,
            checks,
        }) => {
            assert_eq!(reconstructed_entries.len(), QUEUE_LEN - 1);
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].class, ObservationClass::Pass);
        }
        other => {
            assert!(
                false,
                "expected verified reconstructed queue, got: {other:?}"
            );
        }
    }
    assert!(matches!(report.outcome, RecoveryOutcome::Recovered { .. }));
    assert_eq!(
        executions, report.accounting.predicate_executions,
        "harness and controller accounting must agree on actual predicate executions"
    );
    assert_eq!(report.comparison.naive_sequential_probes, 20);
    assert_eq!(report.comparison.faultline_predicate_executions, executions);
    assert!(
        executions < faultline_qual::naive_sequential_probes(QUEUE_LEN),
        "20-PR single regression must beat naive sequential testing ({} executions)",
        executions
    );
    assert!(
        report.accounting.integration_calls >= 1,
        "synthetic queue states must be materialized"
    );
    assert!(
        elapsed < Duration::from_secs(300),
        "recovery must complete promptly, took {elapsed:?}"
    );
    assert!(artifact_dir.path().join("recovery-report.json").exists());
}

#[test]
fn two_independent_bad_prs_are_both_isolated_and_recovered() {
    let fixture = neutral_queue(
        &[
            (4, "fail-pr-04.txt", "broken one\n"),
            (16, "fail-pr-16.txt", "broken two\n"),
        ],
        &[],
    );
    let shell = platform_shell();
    let checks = vec![faultline_queue::NamedCheck {
        id: "ci".into(),
        probe: shell_probe(shell, fail_if_any_marker_script(shell, "fail-")),
        expected_failure_signature: None,
    }];
    let req = request(&fixture, checks, default_policy());
    let (report, executions, elapsed, _artifact) = run_recovery(&fixture, &req);

    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Complete);
    assert_eq!(
        report.diagnosis.findings.len(),
        2,
        "both independent bad PRs must be attributed"
    );
    let mut implicated: Vec<String> = report
        .diagnosis
        .findings
        .iter()
        .flat_map(|finding| finding.implicated_entries.iter().cloned())
        .collect();
    implicated.sort();
    assert_eq!(implicated, vec!["pr-04".to_string(), "pr-16".to_string()]);
    for finding in &report.diagnosis.findings {
        assert!(matches!(
            finding.basis,
            AttributionBasis::IsolatedFailure { .. }
        ));
    }
    assert_eq!(report.plan.quarantined_entries.len(), 2);
    assert_eq!(report.plan.kept_entries.len(), QUEUE_LEN - 2);
    assert!(matches!(
        report.verification,
        Some(RecoveryVerification::Verified { .. })
    ));
    assert!(matches!(report.outcome, RecoveryOutcome::Recovered { .. }));
    assert_eq!(executions, report.accounting.predicate_executions);
    assert!(
        executions < faultline_qual::naive_sequential_probes(QUEUE_LEN),
        "two faults must still cost less than one probe per PR ({} executions)",
        executions
    );
    assert!(
        report.accounting.cache_reuses > 0,
        "follow-up diagnosis must reuse cached observations rather than restart"
    );
    assert!(
        report.accounting.search_runs >= 2,
        "each residual failing queue gets its own localization round"
    );
    assert!(
        elapsed < Duration::from_secs(300),
        "recovery must complete promptly, took {elapsed:?}"
    );
}

#[test]
fn interaction_between_individually_passing_prs_is_identified() {
    let gates = vec![(5, "gate-a.txt", "a\n"), (14, "gate-b.txt", "b\n")];
    let fixture = neutral_queue(&[], &gates);
    let shell = platform_shell();
    let names = vec!["gate-a.txt".to_string(), "gate-b.txt".to_string()];
    let checks = vec![faultline_queue::NamedCheck {
        id: "ci".into(),
        probe: shell_probe(shell, fail_if_all_markers_script(shell, &names)),
        expected_failure_signature: None,
    }];
    let req = request(&fixture, checks, default_policy());
    let (report, executions, elapsed, _artifact) = run_recovery(&fixture, &req);

    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Complete);
    assert_eq!(report.diagnosis.findings.len(), 1);
    let finding = &report.diagnosis.findings[0];
    assert_eq!(
        finding.implicated_entries,
        vec!["pr-05".to_string(), "pr-14".to_string()],
        "interaction must name the minimal subset, not blame one PR"
    );
    match &finding.basis {
        AttributionBasis::Interaction {
            minimal_subset,
            individual_passing,
            combined_failing,
        } => {
            assert_eq!(minimal_subset.len(), 2);
            assert_eq!(individual_passing.len(), 2);
            for evidence in individual_passing {
                assert_eq!(
                    evidence.class,
                    ObservationClass::Pass,
                    "every interaction member must pass individually"
                );
            }
            assert_eq!(combined_failing.class, ObservationClass::Fail);
            assert_eq!(&combined_failing.entries, minimal_subset);
        }
        other => {
            assert!(false, "expected interaction attribution, got: {other:?}");
        }
    }
    assert_eq!(report.plan.quarantined_entries.len(), 2);
    assert!(
        report
            .plan
            .notes
            .iter()
            .any(|note| note.contains("interaction")),
        "plan must explain that the interaction set is held out without independent blame"
    );
    assert!(matches!(
        report.verification,
        Some(RecoveryVerification::Verified { .. })
    ));
    assert!(matches!(report.outcome, RecoveryOutcome::Recovered { .. }));
    assert_eq!(executions, report.accounting.predicate_executions);
    assert!(
        report.accounting.subset_experiments > 0
            && report.accounting.subset_experiments <= req.policy.max_subset_experiments,
        "interaction search must be bounded by its explicit experiment budget"
    );
    assert!(
        elapsed < Duration::from_secs(300),
        "recovery must complete promptly, took {elapsed:?}"
    );
}

#[test]
fn repaired_regression_and_later_fault_are_both_isolated() {
    let mut builder = MergeQueueFixtureBuilder::new();
    for index in 0..QUEUE_LEN {
        let id = format!("pr-{index:02}");
        if index == 10 {
            builder = builder.pr(MergeQueuePr::new(id.clone()).write(
                "introduces transient failure",
                "fail-transient.txt",
                "fail\n",
            ));
        } else if index == 12 {
            builder = builder.pr(MergeQueuePr::new(id.clone()).commit(
                "repairs transient failure",
                vec![FileOp::Delete {
                    path: "fail-transient.txt".into(),
                }],
            ));
        } else if index == 15 {
            builder = builder.pr(MergeQueuePr::new(id.clone()).write(
                "introduces persistent failure",
                "fail-persistent.txt",
                "fail\n",
            ));
        } else {
            builder = builder.neutral_pr(id);
        }
    }
    let fixture = match builder.build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };
    let shell = platform_shell();
    let checks = vec![faultline_queue::NamedCheck {
        id: "ci".into(),
        probe: shell_probe(shell, fail_if_any_marker_script(shell, "fail-")),
        expected_failure_signature: None,
    }];
    let req = request(&fixture, checks, default_policy());
    let (report, executions, _elapsed, _artifact) = run_recovery(&fixture, &req);

    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Complete);
    let mut implicated: Vec<String> = report
        .diagnosis
        .findings
        .iter()
        .flat_map(|finding| finding.implicated_entries.iter().cloned())
        .collect();
    implicated.sort();
    assert_eq!(
        implicated,
        vec!["pr-10".to_string(), "pr-15".to_string()],
        "the repaired failure and the persistent failure are both isolated as changes that fail alone"
    );
    assert!(matches!(report.outcome, RecoveryOutcome::Recovered { .. }));
    assert_eq!(executions, report.accounting.predicate_executions);
}

#[test]
fn multiple_checks_and_multi_commit_prs_are_diagnosed_and_verified() {
    let mut builder = MergeQueueFixtureBuilder::new();
    for index in 0..QUEUE_LEN {
        let id = format!("pr-{index:02}");
        if index == 6 {
            // Multi-commit PR: the failure is introduced by the second commit.
            builder = builder.pr(MergeQueuePr::new(id.clone())
                .write("first commit", &format!("neutral-a-{index}.txt"), "ok\n")
                .write(
                    "second commit introduces failure",
                    "fail-a-pr-06.txt",
                    "broken\n",
                ));
        } else if index == 15 {
            builder = builder.pr(MergeQueuePr::new(id.clone()).write(
                "bad for check b",
                "fail-b-pr-15.txt",
                "broken\n",
            ));
        } else {
            builder = builder.neutral_pr(id);
        }
    }
    let fixture = match builder.build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };
    let shell = platform_shell();
    let checks = vec![
        faultline_queue::NamedCheck {
            id: "check-a".into(),
            probe: shell_probe(shell, fail_if_any_marker_script(shell, "fail-a-")),
            expected_failure_signature: None,
        },
        faultline_queue::NamedCheck {
            id: "check-b".into(),
            probe: shell_probe(shell, fail_if_any_marker_script(shell, "fail-b-")),
            expected_failure_signature: None,
        },
    ];
    let req = request(&fixture, checks, default_policy());
    let (report, executions, _elapsed, _artifact) = run_recovery(&fixture, &req);

    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Complete);
    assert_eq!(report.diagnosis.findings.len(), 2);
    let mut pairs: Vec<(String, String)> = report
        .diagnosis
        .findings
        .iter()
        .map(|finding| {
            (
                finding.check_id.clone(),
                finding.implicated_entries.join(","),
            )
        })
        .collect();
    pairs.sort();
    assert_eq!(
        pairs,
        vec![
            ("check-a".to_string(), "pr-06".to_string()),
            ("check-b".to_string(), "pr-15".to_string())
        ]
    );
    assert!(matches!(
        report.verification,
        Some(RecoveryVerification::Verified { ref checks, .. }) if checks.len() == 2
    ));
    assert_eq!(executions, report.accounting.predicate_executions);
}

#[test]
fn stale_evidence_and_unverified_policy_refuse_recovery() {
    let fixture = neutral_queue(&[(13, "fail-pr-13.txt", "broken\n")], &[]);
    let shell = platform_shell();
    let checks = vec![faultline_queue::NamedCheck {
        id: "ci".into(),
        probe: shell_probe(shell, fail_if_any_marker_script(shell, "fail-")),
        expected_failure_signature: None,
    }];
    let mut policy = default_policy();
    policy.require_verified_boundary = true;
    let req = request(&fixture, checks.clone(), policy.clone());
    let git = match GitAdapter::new(fixture.dir.path()) {
        Ok(git) => git,
        Err(err) => {
            assert!(false, "git adapter: {err:?}");
            return;
        }
    };
    let probe = CountingProbe::new(ExecProbeAdapter);
    let controller = QueueController::new(&git, &git, &probe, &git);

    // Policy requires verification; default search only observed an adjacent pair.
    let report = match controller.recover(&req) {
        Ok(report) => report,
        Err(err) => {
            assert!(false, "recovery must return a refusal report: {err:?}");
            return;
        }
    };
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Refused);
    assert!(
        report
            .plan
            .reasons
            .iter()
            .any(|reason| reason.contains("observed adjacent")),
        "refusal must name the unverified boundary basis, got {:?}",
        report.plan.reasons
    );
    assert!(matches!(report.outcome, RecoveryOutcome::Refused { .. }));

    // Sampling that finds no contradiction is still bounded evidence, not
    // proof; it is accepted when policy asks only for verification.
    let mut sampled = req.clone();
    sampled.policy = policy;
    sampled.policy.search.monotonicity = MonotonicityCheck::Sample(3);
    let (report, _executions, _elapsed, _artifact) = run_recovery(&fixture, &sampled);
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Proposed);
    assert!(matches!(
        report.diagnosis.findings[0].boundary_basis,
        Some(BoundaryBasis::SampledNoContradiction { .. })
    ));

    // A plan from an earlier queue composition is stale once the queue changes.
    let mut changed = req;
    changed.entries.push(QueueEntry {
        id: "pr-99".into(),
        head: fixture.entries[0].head.clone(),
    });
    let stale = match controller.verify_recovery(&changed, &report.plan) {
        Ok(verification) => verification,
        Err(err) => {
            assert!(false, "stale verification should return a result: {err:?}");
            return;
        }
    };
    assert!(matches!(stale, RecoveryVerification::StaleEvidence { .. }));
}

#[test]
fn budget_exhaustion_and_unapplicable_change_stay_honest() {
    let fixture = neutral_queue(&[(13, "fail-pr-13.txt", "broken\n")], &[]);
    let shell = platform_shell();
    let checks = vec![faultline_queue::NamedCheck {
        id: "ci".into(),
        probe: shell_probe(shell, fail_if_any_marker_script(shell, "fail-")),
        expected_failure_signature: None,
    }];
    let mut policy = default_policy();
    policy.max_total_probes = Some(3);
    let req = request(&fixture, checks, policy);
    let (report, executions, _elapsed, _artifact) = run_recovery(&fixture, &req);
    assert_eq!(
        report.diagnosis.status,
        QueueDiagnosisStatus::BudgetExhausted,
        "budget exhaustion must be explicit"
    );
    assert!(matches!(
        report.plan.decision,
        RecoveryPlanDecision::Refused
    ));
    assert_eq!(executions, report.accounting.predicate_executions);
    assert!(executions <= 3, "execution budget must not be exceeded");

    // Two PRs editing the same line cannot be reconstructed together; that is
    // an explicit unapplicable-change outcome, not a false attribution.
    let conflicting = match MergeQueueFixtureBuilder::new()
        .pr(MergeQueuePr::new("pr-conflict-a").write("change a", "baseline.txt", "version-a\n"))
        .pr(MergeQueuePr::new("pr-conflict-b").write("change b", "baseline.txt", "version-b\n"))
        .build()
    {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "conflict fixture must build: {err}");
            return;
        }
    };
    let conflict_checks = vec![faultline_queue::NamedCheck {
        id: "ci".into(),
        probe: shell_probe(shell, fail_if_any_marker_script(shell, "fail-")),
        expected_failure_signature: None,
    }];
    let conflict_req = request(&conflicting, conflict_checks, default_policy());
    let (conflict_report, _executions, _elapsed, _artifact) =
        run_recovery(&conflicting, &conflict_req);
    assert_eq!(
        conflict_report.diagnosis.status,
        QueueDiagnosisStatus::UnapplicableChange
    );
    assert!(matches!(
        conflict_report.plan.decision,
        RecoveryPlanDecision::Refused
    ));
    assert!(matches!(
        conflict_report.outcome,
        RecoveryOutcome::Refused { .. }
    ));
}

#[test]
fn failed_recovery_verification_is_not_reported_as_recovered() {
    let fixture = neutral_queue(
        &[
            (4, "fail-pr-04.txt", "broken one\n"),
            (16, "fail-pr-16.txt", "broken two\n"),
        ],
        &[],
    );
    let shell = platform_shell();
    let checks = vec![faultline_queue::NamedCheck {
        id: "ci".into(),
        probe: shell_probe(shell, fail_if_any_marker_script(shell, "fail-")),
        expected_failure_signature: None,
    }];
    let req = request(&fixture, checks, default_policy());
    let git = match GitAdapter::new(fixture.dir.path()) {
        Ok(git) => git,
        Err(err) => {
            assert!(false, "git adapter: {err:?}");
            return;
        }
    };
    let probe = CountingProbe::new(ExecProbeAdapter);
    let controller = QueueController::new(&git, &git, &probe, &git);
    let diagnosis = match controller.diagnose(&req) {
        Ok(report) => report,
        Err(err) => {
            assert!(false, "diagnosis: {err:?}");
            return;
        }
    };
    let plan = faultline_queue::propose_recovery(&diagnosis);
    // Simulate an incomplete recovery attempt that removes only one bad PR.
    let mut incomplete_plan = plan;
    incomplete_plan.quarantined_entries.truncate(1);
    incomplete_plan.kept_entries = req
        .entries
        .iter()
        .filter(|entry| !incomplete_plan.quarantined_entries.contains(&entry.id))
        .map(|entry| entry.id.clone())
        .collect();
    let verification = match controller.verify_recovery(&req, &incomplete_plan) {
        Ok(verification) => verification,
        Err(err) => {
            assert!(false, "verification: {err:?}");
            return;
        }
    };
    match verification {
        RecoveryVerification::Failed {
            failing_checks,
            reconstructed_entries,
            ..
        } => {
            assert_eq!(failing_checks, vec!["ci".to_string()]);
            assert_eq!(reconstructed_entries.len(), QUEUE_LEN - 1);
        }
        other => {
            assert!(
                false,
                "an incomplete recovery must fail verification, got {other:?}"
            );
        }
    }
}
