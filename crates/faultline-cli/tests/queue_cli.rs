//! End-to-end qualification of the external queue diagnose/verify CLI.

use anyhow::Context;
use faultline_codes::ProbeKind;
use faultline_fixtures::{
    MergeQueueFixture, MergeQueueFixtureBuilder, MergeQueuePr, fail_if_any_marker_script,
};
use faultline_git::GitAdapter;
use faultline_ports::QueueIntegrationPort;
use faultline_queue::{
    NamedCheck, QUEUE_REPORT_SCHEMA_VERSION, QUEUE_REQUEST_SCHEMA_VERSION, QueueDiagnosisPolicy,
    QueueDiagnosisRequest,
};
use faultline_types::{IntegrationStrategy, ProbeSpec, SearchPolicy, ShellKind};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

fn cli_binary() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_faultline-rs"))
}

fn platform_shell() -> ShellKind {
    if cfg!(windows) {
        ShellKind::PowerShell
    } else {
        ShellKind::PosixSh
    }
}

fn queue_fixture() -> anyhow::Result<(MergeQueueFixture, QueueDiagnosisRequest)> {
    let mut builder = MergeQueueFixtureBuilder::new();
    for index in 0..4 {
        let id = format!("pr-{index:02}");
        if index == 1 {
            builder = builder.pr(MergeQueuePr::new(id).write(
                "introduces failure",
                "fail-pr.txt",
                "broken\n",
            ));
        } else {
            builder = builder.neutral_pr(id);
        }
    }
    let fixture = builder.build().map_err(anyhow::Error::msg)?;
    let git = GitAdapter::new(fixture.dir.path())?;
    let expected = git
        .integrate_with_strategy(&fixture.base, &fixture.entries, IntegrationStrategy::Squash)?
        .last()
        .cloned()
        .unwrap_or_else(|| fixture.base.clone());
    let shell = platform_shell();
    let request = QueueDiagnosisRequest {
        schema_version: QUEUE_REQUEST_SCHEMA_VERSION.to_string(),
        repo_root: fixture.dir.path().to_path_buf(),
        base: fixture.base.clone(),
        entries: fixture.entries.clone(),
        checks: vec![NamedCheck {
            id: "ci".into(),
            probe: ProbeSpec::Shell {
                kind: ProbeKind::Test,
                shell,
                script: format!(
                    "{}\n# password=fixture-script",
                    fail_if_any_marker_script(shell, "fail-")
                ),
                env: vec![("FIXTURE_ENV".into(), "fixture-env-value".into())],
                timeout_seconds: 60,
            },
            expected_failure_signature: None,
        }],
        policy: QueueDiagnosisPolicy {
            search: SearchPolicy::default(),
            max_subset_experiments: 24,
            max_total_probes: Some(80),
            max_diagnosis_rounds: 12,
            require_verified_boundary: false,
            require_reproduction_fidelity: true,
            require_failure_signature_match: false,
        },
        expected_failed_commit: Some(expected),
        integration_strategy: IntegrationStrategy::Squash,
        repository_identity: Some("github.com/example/repo".into()),
        environment_fingerprint: Some("local-test".into()),
        queue_generation: Some("generation-1".into()),
        supplied_observations: Vec::new(),
    };

    Ok((fixture, request))
}

#[test]
fn queue_cli_diagnoses_verifies_and_detects_stale_generation() -> anyhow::Result<()> {
    let (fixture, request) = queue_fixture()?;
    let manifest_path = fixture.dir.path().join("queue-manifest.json");
    let report_path = fixture.dir.path().join("recovery-report.json");
    let verify_path = fixture.dir.path().join("verification.json");
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&request)?)?;

    let diagnose = Command::new(cli_binary())
        .args([
            "queue",
            "diagnose",
            "--manifest",
            &manifest_path.display().to_string(),
            "--output",
            &report_path.display().to_string(),
        ])
        .output()?;
    assert!(
        diagnose.status.success(),
        "queue diagnose must succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&diagnose.stdout),
        String::from_utf8_lossy(&diagnose.stderr)
    );
    let raw = std::fs::read_to_string(&report_path)?;
    assert!(!raw.contains("fixture-env-value"));
    assert!(!raw.contains("fixture-script"));
    let report: Value = serde_json::from_str(&raw)?;
    assert_eq!(
        report.pointer("/plan/evidence_fingerprint"),
        Some(&json!(request.evidence_fingerprint()))
    );
    assert_eq!(
        report.get("schema_version").and_then(|v| v.as_str()),
        Some(QUEUE_REPORT_SCHEMA_VERSION)
    );
    assert_eq!(
        report.pointer("/outcome/state").and_then(|v| v.as_str()),
        Some("recovered")
    );
    assert_eq!(
        report
            .pointer("/diagnosis/fidelity/status")
            .and_then(|v| v.as_str()),
        Some("verified")
    );
    assert_eq!(
        report
            .pointer("/diagnosis/reproduction/status")
            .and_then(|v| v.as_str()),
        Some("reproduced")
    );
    assert!(
        report
            .pointer("/comparison/naive_sequential_probes")
            .is_some()
    );
    assert!(report.pointer("/accounting/predicate_executions").is_some());

    let verify = Command::new(cli_binary())
        .args([
            "queue",
            "verify",
            "--manifest",
            &manifest_path.display().to_string(),
            "--plan",
            &report_path.display().to_string(),
            "--output",
            &verify_path.display().to_string(),
        ])
        .output()?;
    assert!(
        verify.status.success(),
        "queue verify must succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&verify.stdout),
        String::from_utf8_lossy(&verify.stderr)
    );
    let verification: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&verify_path)?)?;
    assert_eq!(
        verification
            .pointer("/verification/outcome")
            .and_then(|v| v.as_str()),
        Some("verified")
    );

    // Changing the queue generation makes the plan stale.
    let mut stale_request = request.clone();
    stale_request.queue_generation = Some("generation-2".into());
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&stale_request)?,
    )?;
    let stale_path = fixture.dir.path().join("stale-verification.json");
    let stale = Command::new(cli_binary())
        .args([
            "queue",
            "verify",
            "--manifest",
            &manifest_path.display().to_string(),
            "--plan",
            &report_path.display().to_string(),
            "--output",
            &stale_path.display().to_string(),
        ])
        .output()?;
    assert_eq!(
        stale.status.code(),
        Some(1),
        "stale evidence must exit non-zero without acting: stderr={}",
        String::from_utf8_lossy(&stale.stderr)
    );
    let stale_value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&stale_path)?)?;
    assert_eq!(
        stale_value
            .pointer("/verification/outcome")
            .and_then(|v| v.as_str()),
        Some("stale_evidence")
    );
    Ok(())
}

#[test]
fn queue_cli_rejects_unsupported_manifest_version_as_invalid_input() -> anyhow::Result<()> {
    let repo = faultline_fixtures::GitRepoBuilder::new()
        .map_err(anyhow::Error::msg)?
        .commit(
            "initial",
            vec![faultline_fixtures::FileOp::Write {
                path: "baseline.txt".into(),
                content: "ok\n".into(),
            }],
        )
        .build()
        .map_err(anyhow::Error::msg)?;
    let manifest = serde_json::json!({
        "schema_version": "99.0.0",
        "repo_root": repo.dir.path(),
        "base": repo.commits[0].0,
        "entries": [],
        "checks": [],
        "policy": QueueDiagnosisPolicy::default(),
    });
    let manifest_path = repo.dir.path().join("manifest.json");
    let output_path = repo.dir.path().join("out.json");
    std::fs::write(&manifest_path, serde_json::to_string(&manifest)?)?;
    let result = Command::new(cli_binary())
        .args([
            "queue",
            "diagnose",
            "--manifest",
            &manifest_path.display().to_string(),
            "--output",
            &output_path.display().to_string(),
        ])
        .output()?;
    assert_eq!(
        result.status.code(),
        Some(4),
        "invalid manifest version exits 4"
    );
    Ok(())
}

fn invoke_queue(
    dir: &Path,
    manifest: &Value,
    plan: Option<&Value>,
    flags: &[&str],
    expected: i32,
) -> anyhow::Result<Value> {
    let input = dir.join("request.json");
    std::fs::write(&input, serde_json::to_vec(manifest)?)?;
    // Use a distinct destination so an invalid invocation cannot inherit an old report.
    let out = tempfile::tempdir()?;
    let destination = out.path().join("out.json");
    let mut cmd = Command::new(cli_binary());
    cmd.args(flags).arg("queue");
    if let Some(plan) = plan {
        let path = dir.join("plan.json");
        std::fs::write(&path, serde_json::to_vec(plan)?)?;
        cmd.args(["verify", "--plan"]).arg(path);
    } else {
        cmd.arg("diagnose");
    }
    let output = cmd
        .arg("--manifest")
        .arg(input)
        .arg("--output")
        .arg(&destination)
        .env("FAULTLINE_PROBE_MARKER", dir.join("launched"))
        .output()?;
    assert_eq!(output.status.code(), Some(expected), "{output:?}");
    if expected == 4 {
        assert!(!destination.exists());
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice(&std::fs::read(destination)?)?)
}

#[test]
fn queue_cli_redacts_check_inputs_and_refusal_details() -> anyhow::Result<()> {
    let (fixture, mut request) = queue_fixture()?;
    let root = fixture.repo_path();
    request
        .checks
        .first_mut()
        .context("first check")?
        .expected_failure_signature = Some("password=fixture-signature".into());
    let refusal = invoke_queue(root, &serde_json::to_value(&request)?, None, &[], 1)?;
    assert_eq!(refusal.pointer("/outcome/state"), Some(&json!("refused")));
    assert!(!refusal.to_string().contains("fixture-signature"));

    // A fidelity refusal avoids executing the synthetic direct command and
    // still emits both probe definitions on the early return path.
    request.expected_failed_commit = Some(request.base.clone());
    request.checks.push(NamedCheck {
        id: "command".into(),
        probe: ProbeSpec::Exec {
            kind: ProbeKind::Test,
            program: "password=fixture-program".into(),
            args: vec!["password=fixture-argument".into()],
            env: vec![("OTHER".into(), "fixture-exec-env".into())],
            timeout_seconds: 10,
        },
        expected_failure_signature: None,
    });
    let manifest = serde_json::to_value(&request)?;
    let cases: [(&[&str], bool, bool); 4] = [
        (&[], false, false),
        (&["--unsafe-include-env"], true, false),
        (&["--unsafe-include-output"], false, true),
        (
            &["--unsafe-include-env", "--unsafe-include-output"],
            true,
            true,
        ),
    ];
    for (flags, show_env, show_output) in cases {
        let report = invoke_queue(root, &manifest, None, flags, 1)?;
        assert_eq!(
            report.pointer("/accounting/predicate_executions"),
            Some(&json!(0))
        );
        let text = report.to_string();
        for marker in ["fixture-env-value", "fixture-exec-env"] {
            assert_eq!(text.contains(marker), show_env, "{marker} with {flags:?}");
        }
        for marker in [
            "fixture-script",
            "fixture-program",
            "fixture-argument",
            "fixture-signature",
        ] {
            assert_eq!(
                text.contains(marker),
                show_output,
                "{marker} with {flags:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn queue_cli_rejects_inconsistent_reports_and_invalid_plans() -> anyhow::Result<()> {
    let (fixture, request) = queue_fixture()?;
    let root = fixture.repo_path();
    let manifest = serde_json::to_value(&request)?;
    let report = invoke_queue(root, &manifest, None, &[], 0)?;
    let plan = report.get("plan").context("plan")?;
    invoke_queue(root, &manifest, Some(plan), &[], 0)?;
    for (path, value) in [
        ("/schema_version", json!("99.0.0")),
        ("/diagnosis/schema_version", json!("99.0.0")),
        ("/plan/schema_version", json!("99.0.0")),
        ("/diagnosis/evidence_fingerprint", json!("different")),
        ("/outcome", json!({"state":"refused","reasons":["hold"]})),
        ("/outcome/verified_checks", json!(["phantom"])),
        ("/verification/checks", json!([])),
        ("/verification/checks/0/class", json!("Fail")),
        ("/verification/checks/0/check_id", json!("phantom")),
        ("/diagnosis/reproduction/status", json!("baseline_not_good")),
        ("/diagnosis/reproduction/failing_checks", json!([])),
        ("/diagnosis/fidelity/expected_tree", json!(null)),
        ("/verification/reconstructed_entries", json!([])),
    ] {
        let mut changed = report.clone();
        *changed.pointer_mut(path).context("report field")? = value;
        invoke_queue(root, &manifest, Some(&changed), &[], 4)?;
    }
    // The evidence fingerprint alone does not prove a complete ordered partition.
    for (path, value) in [
        ("/quarantined_entries", json!([])),
        ("/quarantined_entries", json!(["pr-00", "pr-01"])),
        ("/quarantined_entries", json!(["pr-01", "pr-01"])),
        ("/kept_entries", json!(["pr-03", "pr-02", "pr-00"])),
        ("/kept_entries", json!(["pr-00", "pr-02", "other"])),
    ] {
        let mut changed = plan.clone();
        *changed.pointer_mut(path).context("plan field")? = value;
        invoke_queue(root, &manifest, Some(&changed), &[], 4)?;
    }
    // A manifest version is not part of its evidence fingerprint.
    let mut unsupported = manifest;
    *unsupported
        .get_mut("schema_version")
        .context("schema version")? = json!("99.0.0");
    invoke_queue(root, &unsupported, Some(plan), &[], 4)?;
    Ok(())
}

#[test]
fn queue_cli_validates_manifests_before_running_probes() -> anyhow::Result<()> {
    let (fixture, mut request) = queue_fixture()?;
    let root = fixture.repo_path();
    let check = request.checks.first_mut().context("first check")?;
    if let ProbeSpec::Shell { script, .. } = &mut check.probe {
        let marker = if cfg!(windows) {
            "Set-Content -Path $env:FAULTLINE_PROBE_MARKER -Value ran"
        } else {
            r#": > "$FAULTLINE_PROBE_MARKER""#
        };
        *script = format!("{marker}\n{script}");
    }
    let manifest = serde_json::to_value(request)?;
    for (field, invalid) in [
        ("/base", json!("HEAD")),
        ("/entries/0/head", json!("main")),
        ("/expected_failed_commit", json!("HEAD")),
        ("/checks/0/probe/Shell/timeout_seconds", json!(0)),
        ("/checks/0/probe/Shell/timeout_seconds", json!(86_401)),
        ("/policy/search/max_probes", json!(0)),
        ("/policy/search/flake_policy/retries", json!(11)),
        (
            "/policy/search/flake_policy/stability_threshold",
            json!(1.1),
        ),
        ("/policy/search/monotonicity", json!({"sample":0})),
    ] {
        let mut changed = manifest.clone();
        *changed.pointer_mut(field).context("manifest field")? = invalid;
        invoke_queue(root, &changed, None, &[], 4)?;
        assert!(
            !root.join("launched").exists(),
            "probed before validating {field}"
        );
    }
    invoke_queue(root, &manifest, None, &[], 0)?;
    assert!(
        root.join("launched").exists(),
        "positive control must execute"
    );
    Ok(())
}
