//! Queue contract qualification: reproduction fidelity, failure mechanism
//! signatures, non-reproduction honesty, and supplied CI evidence reuse.

use faultline_codes::{ObservationClass, ProbeKind};
use faultline_fixtures::{
    MergeQueueFixture, MergeQueueFixtureBuilder, MergeQueuePr, fail_if_any_marker_script,
};
use faultline_git::GitAdapter;
use faultline_ports::QueueIntegrationPort;
use faultline_probe_exec::ExecProbeAdapter;
use faultline_qual::CountingProbe;
use faultline_queue::{
    FidelityStatus, NamedCheck, QUEUE_REQUEST_SCHEMA_VERSION, QueueController,
    QueueDiagnosisPolicy, QueueDiagnosisRequest, QueueDiagnosisStatus, RecoveryOutcome,
    RecoveryPlanDecision, RecoveryVerification, ReproductionAssessment, SuppliedObservation,
};
use faultline_types::{CommitId, IntegrationStrategy, ProbeSpec, SearchPolicy, ShellKind};
use std::process::Command;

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

fn check(shell: ShellKind, signature: Option<&str>) -> NamedCheck {
    NamedCheck {
        id: "ci".into(),
        probe: shell_probe(shell, fail_if_any_marker_script(shell, "fail-")),
        expected_failure_signature: signature.map(str::to_string),
    }
}

fn policy() -> QueueDiagnosisPolicy {
    QueueDiagnosisPolicy {
        search: SearchPolicy::default(),
        max_total_probes: Some(80),
        max_subset_experiments: 24,
        max_diagnosis_rounds: 12,
        require_verified_boundary: false,
        require_reproduction_fidelity: true,
        require_failure_signature_match: false,
    }
}

fn queue_with_bad(bad_index: usize, len: usize) -> MergeQueueFixture {
    let mut builder = MergeQueueFixtureBuilder::new();
    for index in 0..len {
        let id = format!("pr-{index:02}");
        if index == bad_index {
            builder = builder.pr(MergeQueuePr::new(id).write(
                "introduces failure",
                "fail-pr.txt",
                "broken\n",
            ));
        } else {
            builder = builder.neutral_pr(id);
        }
    }
    match builder.build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "queue fixture must build: {err}");
            std::process::exit(1);
        }
    }
}

fn adapter(fixture: &MergeQueueFixture) -> GitAdapter {
    match GitAdapter::new(fixture.dir.path()) {
        Ok(adapter) => adapter,
        Err(err) => {
            assert!(false, "git adapter must initialize: {err:?}");
            std::process::exit(1);
        }
    }
}

fn full_head(fixture: &MergeQueueFixture, adapter: &GitAdapter) -> CommitId {
    match adapter.integrate_with_strategy(
        &fixture.base,
        &fixture.entries,
        IntegrationStrategy::Squash,
    ) {
        Ok(states) => states
            .last()
            .cloned()
            .unwrap_or_else(|| fixture.base.clone()),
        Err(err) => {
            assert!(false, "queue must materialize: {err:?}");
            std::process::exit(1);
        }
    }
}

fn base_request(
    fixture: &MergeQueueFixture,
    checks: Vec<NamedCheck>,
    expected_failed_commit: Option<CommitId>,
) -> QueueDiagnosisRequest {
    QueueDiagnosisRequest {
        schema_version: QUEUE_REQUEST_SCHEMA_VERSION.to_string(),
        repo_root: fixture.dir.path().to_path_buf(),
        base: fixture.base.clone(),
        entries: fixture.entries.clone(),
        checks,
        policy: policy(),
        expected_failed_commit,
        integration_strategy: IntegrationStrategy::Squash,
        repository_identity: None,
        environment_fingerprint: None,
        queue_generation: None,
        supplied_observations: Vec::new(),
    }
}

fn run(
    fixture: &MergeQueueFixture,
    request: &QueueDiagnosisRequest,
) -> (faultline_queue::RecoveryReport, usize) {
    let git = adapter(fixture);
    let probe = CountingProbe::new(ExecProbeAdapter);
    let controller = QueueController::new(&git, &git, &probe, &git);
    let report = match controller.recover(request) {
        Ok(report) => report,
        Err(err) => {
            assert!(false, "recovery must complete: {err:?}");
            std::process::exit(1);
        }
    };
    (report, probe.executions())
}

#[test]
fn fidelity_mismatch_and_missing_expected_commit_refuse_attribution() {
    let fixture = queue_with_bad(2, 4);
    let shell = platform_shell();
    let checks = vec![check(shell, None)];

    // Wrong expected tree: no probes are spent and attribution is refused.
    let mismatched = base_request(
        &fixture,
        checks.clone(),
        Some(fixture.entries[0].head.clone()),
    );
    let (report, executions) = run(&fixture, &mismatched);
    assert_eq!(
        report.diagnosis.status,
        QueueDiagnosisStatus::FidelityMismatch
    );
    assert_eq!(report.diagnosis.fidelity.status, FidelityStatus::Mismatch);
    assert_eq!(executions, 0, "fidelity mismatch must not probe");
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Refused);
    assert!(matches!(report.outcome, RecoveryOutcome::Refused { .. }));
    assert!(matches!(
        report.diagnosis.reproduction,
        ReproductionAssessment::FidelityNotEstablished { .. }
    ));

    // Missing expected commit under default policy: refused as unverified.
    let missing = base_request(&fixture, checks.clone(), None);
    let (report, executions) = run(&fixture, &missing);
    assert_eq!(
        report.diagnosis.status,
        QueueDiagnosisStatus::FidelityUnverified
    );
    assert_eq!(
        report.diagnosis.fidelity.status,
        FidelityStatus::NotProvided
    );
    assert_eq!(executions, 0);
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Refused);

    // Explicitly opting out allows diagnostic exploration, but the plan still
    // refuses because fidelity is not verified.
    let mut exploratory = base_request(&fixture, checks, None);
    exploratory.policy.require_reproduction_fidelity = false;
    let (report, executions) = run(&fixture, &exploratory);
    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Complete);
    assert!(executions > 0);
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Refused);
}

#[test]
fn standalone_plan_cannot_override_failed_queue_fidelity() -> Result<(), Box<dyn std::error::Error>>
{
    let fixture = queue_with_bad(0, 2);
    let git = adapter(&fixture);
    let raw_tree = git.tree_id(&full_head(&fixture, &git))?;
    let probe = CountingProbe::new(ExecProbeAdapter);
    let controller = QueueController::new(&git, &git, &probe, &git);
    for expected in [
        None,
        Some(fixture.base.clone()),
        Some(raw_tree),
        Some(CommitId("a".repeat(40))),
    ] {
        let request = base_request(&fixture, vec![check(platform_shell(), None)], expected);
        let mut plan = controller.recover(&request)?.plan;
        assert_eq!(plan.decision, RecoveryPlanDecision::Refused);
        // This partition really would pass, but the failed queue is unverified.
        plan.decision = RecoveryPlanDecision::Proposed;
        plan.quarantined_entries = vec!["pr-00".into()];
        plan.kept_entries = vec!["pr-01".into()];
        plan.reasons.clear();
        assert!(matches!(
            controller.verify_recovery(&request, &plan)?,
            RecoveryVerification::Failed { checks, .. } if checks.is_empty()
        ));
    }
    assert_eq!(probe.executions(), 0);
    Ok(())
}

#[test]
fn not_reproduced_is_distinct_from_transient_or_recovered() {
    let fixture = {
        let mut builder = MergeQueueFixtureBuilder::new();
        for index in 0..4 {
            builder = builder.neutral_pr(format!("pr-{index:02}"));
        }
        match builder.build() {
            Ok(fixture) => fixture,
            Err(err) => {
                assert!(false, "fixture must build: {err}");
                std::process::exit(1);
            }
        }
    };
    let git = adapter(&fixture);
    let expected = full_head(&fixture, &git);
    let shell = platform_shell();
    let request = base_request(&fixture, vec![check(shell, None)], Some(expected));
    let (report, executions) = run(&fixture, &request);
    assert!(executions > 0);
    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::QueuePasses);
    assert_eq!(report.diagnosis.fidelity.status, FidelityStatus::Verified);
    assert!(matches!(
        report.diagnosis.reproduction,
        ReproductionAssessment::NotReproduced { .. }
    ));
    assert_eq!(report.plan.decision, RecoveryPlanDecision::NoAction);
    match &report.outcome {
        RecoveryOutcome::NoAction { reasons } => {
            assert!(
                reasons[0].contains("not reproduced"),
                "reason must describe non-reproduction, got {reasons:?}"
            );
        }
        other => {
            assert!(false, "expected NoAction, got {other:?}");
        }
    }
}

#[test]
fn mismatched_failure_signature_is_mechanism_unverified() {
    let fixture = queue_with_bad(2, 4);
    let git = adapter(&fixture);
    let expected = full_head(&fixture, &git);
    let shell = platform_shell();
    let mut policy = policy();
    policy.require_failure_signature_match = true;
    let request = QueueDiagnosisRequest {
        policy,
        ..base_request(
            &fixture,
            vec![check(shell, Some("EXPECTED-ERROR-TOKEN"))],
            Some(expected),
        )
    };
    let (report, executions) = run(&fixture, &request);
    assert!(executions > 0);
    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Inconclusive);
    assert!(matches!(
        report.diagnosis.reproduction,
        ReproductionAssessment::MechanismUnverified { .. }
    ));
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Refused);
    assert!(report.diagnosis.findings.iter().all(|finding| {
        finding.implicated_entries.is_empty()
            && matches!(
                finding.basis,
                faultline_types::AttributionBasis::Unresolved { .. }
            )
    }));
}

#[test]
fn supplied_observations_reuse_after_identity_validation_and_invalidation() {
    let fixture = queue_with_bad(3, 5);
    let git = adapter(&fixture);
    let head = full_head(&fixture, &git);
    let base_tree = match git.tree_id(&fixture.base) {
        Ok(tree) => tree,
        Err(err) => {
            assert!(false, "base tree: {err:?}");
            std::process::exit(1);
        }
    };
    let head_tree = match git.tree_id(&head) {
        Ok(tree) => tree,
        Err(err) => {
            assert!(false, "head tree: {err:?}");
            std::process::exit(1);
        }
    };
    let shell = platform_shell();
    let named = check(shell, None);
    let fp = named.check_fingerprint();
    let repo = "github.com/example/repo".to_string();
    let env = "linux-x86_64-rust1.93".to_string();
    let make = |id: &str,
                commit: &CommitId,
                tree: &CommitId,
                class: ObservationClass,
                repository: &str,
                env_value: &str,
                check_fp: &str| SuppliedObservation {
        id: id.to_string(),
        source: format!("github-actions:run:1:job:{id}"),
        repository: repository.to_string(),
        commit: commit.clone(),
        tree: tree.clone(),
        check_id: "ci".into(),
        check_fingerprint: check_fp.to_string(),
        environment_fingerprint: env_value.to_string(),
        class,
        failure_signature: None,
    };
    let mut request = base_request(&fixture, vec![named], Some(head.clone()));
    request.repository_identity = Some(repo.clone());
    request.environment_fingerprint = Some(env.clone());
    request.queue_generation = Some("queue-generation-7".into());
    request.supplied_observations = vec![
        // Invalid identities must not be reused.
        make(
            "reject-repo",
            &head,
            &head_tree,
            ObservationClass::Fail,
            "github.com/other/repo",
            &env,
            &fp,
        ),
        make(
            "reject-env",
            &head,
            &head_tree,
            ObservationClass::Fail,
            &repo,
            "windows-x86_64-rust1.93",
            &fp,
        ),
        make(
            "reject-check",
            &head,
            &head_tree,
            ObservationClass::Fail,
            &repo,
            &env,
            "0000000000000000",
        ),
        make(
            "reject-tree",
            &head,
            &base_tree,
            ObservationClass::Fail,
            &repo,
            &env,
            &fp,
        ),
        make(
            "reject-commit",
            &fixture.base,
            &head_tree,
            ObservationClass::Fail,
            &repo,
            &env,
            &fp,
        ),
        // Valid baseline pass and failing head.
        make(
            "ci-base",
            &fixture.base,
            &base_tree,
            ObservationClass::Pass,
            &repo,
            &env,
            &fp,
        ),
        make(
            "ci-head",
            &head,
            &head_tree,
            ObservationClass::Fail,
            &repo,
            &env,
            &fp,
        ),
    ];

    let (report, executions) = run(&fixture, &request);
    assert_eq!(report.diagnosis.fidelity.status, FidelityStatus::Verified);
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Proposed);
    assert!(report.accounting.reused_observations >= 2);
    assert_eq!(executions, report.accounting.predicate_executions);
    assert!(report.accounting.rejected_supplied_observations >= 5);
    let reused_ids: Vec<&str> = report
        .diagnosis
        .reused_evidence
        .iter()
        .map(|record| record.supplied_id.as_str())
        .collect();
    assert!(reused_ids.contains(&"ci-base"));
    assert!(reused_ids.contains(&"ci-head"));
    for rejected in [
        "reject-repo",
        "reject-env",
        "reject-check",
        "reject-tree",
        "reject-commit",
    ] {
        assert!(
            !reused_ids.contains(&rejected),
            "{rejected} must never be reused"
        );
        assert!(
            report
                .diagnosis
                .rejected_evidence
                .iter()
                .any(|record| { record.supplied_id == rejected })
        );
    }
    let mut without_supplied = request.clone();
    without_supplied.supplied_observations.clear();
    let (_, executions_without_supplied) = run(&fixture, &without_supplied);
    assert!(
        executions < executions_without_supplied,
        "reused endpoints must reduce actual executions ({executions} vs {executions_without_supplied})"
    );
}

#[test]
fn tree_equivalent_failed_merge_group_commit_is_recognized_without_claiming_commit_equality() {
    let fixture = queue_with_bad(2, 4);
    let git = adapter(&fixture);
    let synthetic_head = full_head(&fixture, &git);
    let head_tree = match git.tree_id(&synthetic_head) {
        Ok(tree) => tree,
        Err(err) => {
            assert!(false, "head tree: {err:?}");
            std::process::exit(1);
        }
    };
    let output = match Command::new("git")
        .args([
            "commit-tree",
            &head_tree.0,
            "-p",
            &fixture.base.0,
            "-m",
            "actual merge-group commit",
        ])
        .current_dir(fixture.dir.path())
        .env("GIT_AUTHOR_NAME", "CI")
        .env("GIT_AUTHOR_EMAIL", "ci@example.invalid")
        .env("GIT_COMMITTER_NAME", "CI")
        .env("GIT_COMMITTER_EMAIL", "ci@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()
    {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            assert!(
                false,
                "commit-tree failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            std::process::exit(1);
        }
        Err(err) => {
            assert!(false, "commit-tree spawn failed: {err}");
            std::process::exit(1);
        }
    };
    let actual_commit = CommitId(String::from_utf8_lossy(&output.stdout).trim().to_string());
    assert_ne!(actual_commit, synthetic_head);
    let shell = platform_shell();
    let named = check(shell, None);
    let fp = named.check_fingerprint();
    let repo = "github.com/example/repo".to_string();
    let env = "linux-x86_64-rust1.93".to_string();
    let mut request = base_request(&fixture, vec![named], Some(actual_commit.clone()));
    request.repository_identity = Some(repo.clone());
    request.environment_fingerprint = Some(env.clone());
    request.supplied_observations = vec![SuppliedObservation {
        id: "ci-actual-head".into(),
        source: "github-actions:run:2:job:head".into(),
        repository: repo,
        commit: actual_commit,
        tree: head_tree,
        check_id: "ci".into(),
        check_fingerprint: fp,
        environment_fingerprint: env,
        class: ObservationClass::Fail,
        failure_signature: None,
    }];

    let (report, _executions) = run(&fixture, &request);
    assert_eq!(report.diagnosis.fidelity.status, FidelityStatus::Verified);
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Proposed);
    let reused = report
        .diagnosis
        .reused_evidence
        .iter()
        .find(|record| record.supplied_id == "ci-actual-head")
        .unwrap_or_else(|| {
            assert!(false, "tree-equivalent head observation must be reused");
            std::process::exit(1);
        });
    assert_eq!(reused.equivalence, "tree_equivalent_expected_head");
}

#[test]
fn check_fingerprint_matches_python_merge_queue_adapter_contract() {
    use faultline_codes::ProbeKind;
    use faultline_queue::NamedCheck;
    use faultline_types::{ProbeSpec, ShellKind};
    let check = NamedCheck {
        id: "ci".into(),
        probe: ProbeSpec::Shell {
            kind: ProbeKind::Test,
            shell: ShellKind::PosixSh,
            script: "python3 scripts/test-merge-group-lifecycle.py".into(),
            env: vec![],
            timeout_seconds: 120,
        },
        expected_failure_signature: Some("AssertionError".into()),
    };
    assert_eq!(check.check_fingerprint(), "c1f87db69a7a4fff");
}

#[test]
fn queue_search_uses_one_boundary_per_entry() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = MergeQueueFixtureBuilder::new()
        .pr(MergeQueuePr::new("bad")
            .write("break", "fail-pr.txt", "broken\n")
            .write("second commit", "other.txt", "ok\n"))
        .neutral_pr("good")
        .build()?;
    let git = adapter(&fixture);
    let expected = full_head(&fixture, &git);
    let mut request = base_request(
        &fixture,
        vec![check(platform_shell(), None)],
        Some(expected),
    );
    for strategy in [
        IntegrationStrategy::Squash,
        IntegrationStrategy::Merge,
        IntegrationStrategy::Rebase,
    ] {
        request.integration_strategy = strategy;
        let (report, executions) = run(&fixture, &request);
        assert!(
            matches!(report.outcome, RecoveryOutcome::Recovered { .. }),
            "{strategy:?}"
        );
        assert_eq!(report.plan.quarantined_entries, ["bad"]);
        assert_eq!(report.plan.kept_entries, ["good"]);
        assert_eq!(report.accounting.prefix_search_executions, 1);
        assert_eq!(report.comparison.faultline_prefix_search_executions, 1);
        assert_eq!(executions, 4, "baseline, full, first entry, retained entry");
    }
    Ok(())
}

#[test]
fn queue_does_not_substitute_a_different_failure_for_the_target() {
    let fixture = queue_with_bad(0, 2);
    let git = adapter(&fixture);
    let shell = platform_shell();
    let mut named = check(shell, Some("TARGET"));
    let script = if cfg!(windows) {
        "if (Test-Path fail-pr.txt) { if (Test-Path neutral-pr-01.txt) { echo TARGET } else { echo OTHER }; exit 1 }; exit 0"
    } else {
        "if test -e fail-pr.txt; then if test -e neutral-pr-01.txt; then echo TARGET; else echo OTHER; fi; exit 1; fi; exit 0"
    };
    named.probe = shell_probe(shell, script.into());
    let mut req = base_request(&fixture, vec![named], Some(full_head(&fixture, &git)));
    req.policy.require_failure_signature_match = true;
    let (report, _) = run(&fixture, &req);
    assert!(matches!(
        report.diagnosis.reproduction,
        ReproductionAssessment::Reproduced {
            mechanism_verified: true,
            ..
        }
    ));
    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Inconclusive);
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Refused);
    assert!(report.plan.quarantined_entries.is_empty());
}

#[test]
fn skipped_head_cannot_establish_non_reproduction() {
    let fixture = queue_with_bad(0, 2);
    let git = adapter(&fixture);
    let shell = platform_shell();
    let mut named = check(shell, None);
    named.probe = shell_probe(
        shell,
        fail_if_any_marker_script(shell, "fail-").replace("exit 1", "exit 125"),
    );
    let req = base_request(&fixture, vec![named], Some(full_head(&fixture, &git)));
    let (report, _) = run(&fixture, &req);
    assert_eq!(report.diagnosis.status, QueueDiagnosisStatus::Inconclusive);
    assert!(matches!(
        report.diagnosis.reproduction,
        ReproductionAssessment::Incomplete { .. }
    ));
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Refused);
}

#[test]
fn evidence_used_only_during_verification_remains_traceable()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = queue_with_bad(0, 2);
    let git = adapter(&fixture);
    let shell = platform_shell();
    let secondary = NamedCheck {
        id: "secondary".into(),
        probe: shell_probe(shell, "exit 0".into()),
        expected_failure_signature: None,
    };
    let kept = git
        .integrate(&fixture.base, &fixture.entries[1..])?
        .pop()
        .ok_or("missing kept state")?;
    let mut req = base_request(
        &fixture,
        vec![check(shell, None), secondary.clone()],
        Some(full_head(&fixture, &git)),
    );
    req.repository_identity = Some("example/project".into());
    req.environment_fingerprint = Some("fixture".into());
    req.supplied_observations = vec![SuppliedObservation {
        id: "late".into(),
        source: "fixture:secondary".into(),
        repository: "example/project".into(),
        check_fingerprint: secondary.check_fingerprint(),
        check_id: secondary.id,
        tree: git.tree_id(&kept)?,
        commit: kept,
        environment_fingerprint: "fixture".into(),
        class: ObservationClass::Pass,
        failure_signature: None,
    }];
    let (valid, reused_count) = run(&fixture, &req);
    assert_eq!(valid.accounting.reused_observations, 1);
    assert!(
        valid
            .diagnosis
            .reused_evidence
            .iter()
            .any(|item| { item.supplied_id == "late" && item.source == "fixture:secondary" })
    );
    req.environment_fingerprint = Some("different".into());
    let (stale, fresh_count) = run(&fixture, &req);
    assert_eq!(fresh_count, reused_count + 1);
    assert_eq!(stale.accounting.rejected_supplied_observations, 1);
    assert!(stale.diagnosis.rejected_evidence.iter().any(|item| {
        item.supplied_id == "late" && item.reason.contains("environment fingerprint")
    }));
    assert_eq!(stale.diagnosis.experiments.len(), fresh_count);
    assert_eq!(stale.accounting, stale.diagnosis.accounting);
    Ok(())
}

#[test]
fn verification_budget_exhaustion_produces_a_refusal() {
    let fixture = queue_with_bad(0, 2);
    let git = adapter(&fixture);
    let shell = platform_shell();
    let second = NamedCheck {
        id: "second".into(),
        probe: shell_probe(shell, "exit 0".into()),
        expected_failure_signature: None,
    };
    let mut req = base_request(
        &fixture,
        vec![check(shell, None), second],
        Some(full_head(&fixture, &git)),
    );
    // Two endpoints per check, one midpoint and one residual. Only the
    // second check on the reconstructed queue needs an additional launch.
    req.policy.max_total_probes = Some(6);
    let (report, executions) = run(&fixture, &req);
    assert_eq!(executions, 6);
    assert_eq!(
        report.diagnosis.status,
        QueueDiagnosisStatus::BudgetExhausted
    );
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Refused);
    assert!(matches!(report.outcome, RecoveryOutcome::Refused { .. }));
}

#[test]
fn conflicting_supplied_observations_require_a_fresh_probe_in_either_order()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = queue_with_bad(0, 2);
    let git = adapter(&fixture);
    let head = full_head(&fixture, &git);
    let named = check(platform_shell(), None);
    let mut req = base_request(&fixture, vec![named.clone()], Some(head.clone()));
    let repo = "example/project".to_string();
    let env = "fixture".to_string();
    req.repository_identity = Some(repo.clone());
    req.environment_fingerprint = Some(env.clone());
    let (control, count) = run(&fixture, &req);
    let pass = SuppliedObservation {
        id: "pass".into(),
        source: "first".into(),
        repository: repo,
        check_fingerprint: named.check_fingerprint(),
        check_id: named.id,
        tree: git.tree_id(&head)?,
        commit: head,
        environment_fingerprint: env,
        class: ObservationClass::Pass,
        failure_signature: None,
    };
    let fail = SuppliedObservation {
        id: "fail".into(),
        source: "second".into(),
        class: ObservationClass::Fail,
        ..pass.clone()
    };
    req.supplied_observations = vec![pass, fail];
    for _ in 0..2 {
        let (report, executions) = run(&fixture, &req);
        assert_eq!(report.outcome, control.outcome);
        assert_eq!(executions, count);
        assert_eq!(report.accounting.reused_observations, 0);
        assert_eq!(report.accounting.rejected_supplied_observations, 2);
        req.supplied_observations.reverse();
    }
    Ok(())
}

#[test]
fn interaction_is_followed_by_a_residual_fault_search() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = MergeQueueFixtureBuilder::new()
        .pr(MergeQueuePr::new("left").write("left", "left.txt", "a"))
        .pr(MergeQueuePr::new("right").write("right", "right.txt", "b"))
        .neutral_pr("keeper")
        .pr(MergeQueuePr::new("other").write("other", "other.txt", "c"))
        .build()?;
    let git = adapter(&fixture);
    let shell = platform_shell();
    let script = if cfg!(windows) {
        "if (((Test-Path left.txt) -and (Test-Path right.txt)) -or (Test-Path other.txt)) { exit 1 }; exit 0"
    } else {
        "if (test -e left.txt && test -e right.txt) || test -e other.txt; then exit 1; fi; exit 0"
    };
    let mut named = check(shell, None);
    named.probe = shell_probe(shell, script.into());
    let req = base_request(&fixture, vec![named], Some(full_head(&fixture, &git)));
    let (report, executions) = run(&fixture, &req);
    assert!(matches!(report.outcome, RecoveryOutcome::Recovered { .. }));
    assert_eq!(report.accounting.search_runs, 2);
    assert_eq!(report.accounting.predicate_executions, executions);
    assert_eq!(report.plan.quarantined_entries, ["left", "right", "other"]);
    assert_eq!(report.plan.kept_entries, ["keeper"]);
    Ok(())
}

#[test]
fn mixed_retry_classes_cannot_authorize_recovery() {
    let fixture = queue_with_bad(0, 2);
    let git = adapter(&fixture);
    let shell = platform_shell();
    let script = if cfg!(windows) {
        "if ((Test-Path fail-pr.txt) -and !(Test-Path -LiteralPath $env:FIRST_FAILURE)) { New-Item -ItemType File -Path $env:FIRST_FAILURE; exit 1 }; exit 0"
    } else {
        r#"if test -e fail-pr.txt && ! test -f "$FIRST_FAILURE"; then touch "$FIRST_FAILURE"; exit 1; fi; exit 0"#
    };
    let mut named = check(shell, None);
    named.probe = ProbeSpec::Shell {
        shell,
        kind: ProbeKind::Test,
        script: script.into(),
        env: vec![(
            "FIRST_FAILURE".into(),
            fixture.dir.path().join("seen").display().to_string(),
        )],
        timeout_seconds: 60,
    };
    let mut req = base_request(&fixture, vec![named], Some(full_head(&fixture, &git)));
    req.policy.search.flake_policy.retries = 2;
    req.policy.search.flake_policy.stability_threshold = 0.5;
    let (report, executions) = run(&fixture, &req);
    assert_eq!(executions, 6);
    assert!(fixture.dir.path().join("seen").is_file());
    assert_eq!(report.plan.decision, RecoveryPlanDecision::Refused);
    assert!(matches!(
        report.diagnosis.reproduction,
        ReproductionAssessment::Incomplete { .. }
    ));
}

#[test]
fn queue_retries_are_real_executions_within_the_global_budget() {
    let fixture = queue_with_bad(0, 2);
    let git = adapter(&fixture);
    let mut req = base_request(
        &fixture,
        vec![check(platform_shell(), None)],
        Some(full_head(&fixture, &git)),
    );
    let (_, count) = run(&fixture, &req);
    req.policy.search.flake_policy.retries = 2;
    let (report, executions) = run(&fixture, &req);
    assert!(matches!(report.outcome, RecoveryOutcome::Recovered { .. }));
    assert_eq!(executions, 3 * count);
    assert_eq!(report.accounting.predicate_executions, executions);
    assert_eq!(report.diagnosis.experiments.len(), executions);
    req.policy.max_total_probes = Some(5);
    let (bounded, launches) = run(&fixture, &req);
    assert_eq!(launches, 5);
    assert_eq!(
        bounded.diagnosis.status,
        QueueDiagnosisStatus::BudgetExhausted
    );
    assert!(matches!(bounded.outcome, RecoveryOutcome::Refused { .. }));
}
