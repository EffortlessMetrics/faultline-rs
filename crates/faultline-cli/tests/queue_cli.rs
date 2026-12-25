//! End-to-end qualification of the external queue diagnose/verify CLI.

use faultline_codes::ProbeKind;
use faultline_fixtures::{MergeQueueFixtureBuilder, MergeQueuePr, fail_if_any_marker_script};
use faultline_git::GitAdapter;
use faultline_ports::QueueIntegrationPort;
use faultline_queue::{
    NamedCheck, QUEUE_REPORT_SCHEMA_VERSION, QUEUE_REQUEST_SCHEMA_VERSION, QueueDiagnosisPolicy,
    QueueDiagnosisRequest,
};
use faultline_types::{IntegrationStrategy, ProbeSpec, SearchPolicy, ShellKind};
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

#[test]
fn queue_cli_diagnoses_verifies_and_detects_stale_generation() -> anyhow::Result<()> {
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
    let fixture = builder.build().map_err(|err| anyhow::Error::msg(err))?;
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
                script: fail_if_any_marker_script(shell, "fail-"),
                env: vec![],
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
    let report: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&report_path)?)?;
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

#[test]
fn queue_cli_report_redacts_check_secrets_and_still_verifies() -> anyhow::Result<()> {
    let fixture = MergeQueueFixtureBuilder::new()
        .neutral_pr("good")
        .pr(MergeQueuePr::new("bad").write("introduces failure", "fail-pr.txt", "broken\n"))
        .build()
        .map_err(anyhow::Error::msg)?;
    let expected = GitAdapter::new(fixture.dir.path())?
        .integrate(&fixture.base, &fixture.entries)?
        .last()
        .cloned();
    let shell = platform_shell();
    let bearer = "Authorization: Bearer sentinel-token";
    let check = |signature: Option<&str>| NamedCheck {
        id: "ci".into(),
        probe: ProbeSpec::Shell {
            kind: ProbeKind::Test,
            shell,
            script: format!(
                "echo '{bearer}'; {}",
                fail_if_any_marker_script(shell, "fail-")
            ),
            env: vec![("API_KEY".into(), "sentinel-env".into())],
            timeout_seconds: 60,
        },
        expected_failure_signature: signature.map(str::to_string),
    };
    let request = |signature| QueueDiagnosisRequest {
        schema_version: QUEUE_REQUEST_SCHEMA_VERSION.to_string(),
        repo_root: fixture.dir.path().to_path_buf(),
        base: fixture.base.clone(),
        entries: fixture.entries.clone(),
        checks: vec![check(signature)],
        policy: QueueDiagnosisPolicy::default(),
        expected_failed_commit: expected.clone(),
        integration_strategy: IntegrationStrategy::Squash,
        repository_identity: None,
        environment_fingerprint: None,
        queue_generation: None,
        supplied_observations: Vec::new(),
    };
    let dir = tempfile::tempdir()?;
    let manifest = dir.path().join("manifest.json");
    let report = dir.path().join("report.json");
    let run = |flags: &[&str], command: &[&std::ffi::OsStr]| {
        Command::new(cli_binary())
            .args(flags)
            .arg("queue")
            .args(command)
            .arg("--manifest")
            .arg(&manifest)
            .output()
    };
    let diagnose = |flags: &[&str]| -> anyhow::Result<(Option<i32>, String)> {
        let output = run(
            flags,
            &["diagnose".as_ref(), "--output".as_ref(), report.as_ref()],
        )?;
        let shared = std::fs::read_to_string(&report)? + &String::from_utf8_lossy(&output.stdout);
        Ok((output.status.code(), shared))
    };

    // A signature that never matches is quoted in the reasons as well.
    std::fs::write(
        &manifest,
        serde_json::to_string(&request(Some("Bearer sentinel-signature")))?,
    )?;
    let (code, shared) = diagnose(&[])?;
    assert_eq!(code, Some(3), "an inconclusive diagnosis exits 3");
    assert!(!shared.contains("sentinel"), "got {shared}");

    std::fs::write(&manifest, serde_json::to_string(&request(None))?)?;
    let (code, shared) = diagnose(&[])?;
    assert_eq!(code, Some(0));
    assert!(!shared.contains("sentinel"), "got {shared}");
    let verified = run(
        &[],
        &[
            "verify".as_ref(),
            "--plan".as_ref(),
            report.as_ref(),
            "--output".as_ref(),
            dir.path().join("verification.json").as_ref(),
        ],
    )?;
    assert_eq!(
        verified.status.code(),
        Some(0),
        "a redacted report must still verify: {}",
        String::from_utf8_lossy(&verified.stderr)
    );

    let (_, shared) = diagnose(&["--unsafe-include-env"])?;
    assert!(shared.contains("sentinel-env") && !shared.contains("sentinel-token"));
    let (_, shared) = diagnose(&["--unsafe-include-output"])?;
    assert!(shared.contains("sentinel-token") && !shared.contains("sentinel-env"));
    Ok(())
}

#[test]
fn queue_cli_explicit_dot_repo_overrides_manifest_repo_root() -> anyhow::Result<()> {
    let fixture = MergeQueueFixtureBuilder::new()
        .neutral_pr("pr-00")
        .build()
        .map_err(anyhow::Error::msg)?;
    let shell = platform_shell();
    let scratch = tempfile::tempdir()?;
    let manifest = serde_json::json!({
        "schema_version": QUEUE_REQUEST_SCHEMA_VERSION,
        "repo_root": scratch.path().join("absent-ci-checkout"),
        "base": fixture.base,
        "entries": fixture.entries,
        "checks": [NamedCheck {
            id: "ci".into(),
            probe: ProbeSpec::Shell {
                kind: ProbeKind::Test,
                shell,
                script: fail_if_any_marker_script(shell, "fail-"),
                env: vec![],
                timeout_seconds: 60,
            },
            expected_failure_signature: None,
        }],
        "policy": QueueDiagnosisPolicy::default(),
    });
    let manifest_path = scratch.path().join("manifest.json");
    std::fs::write(&manifest_path, serde_json::to_string(&manifest)?)?;
    let run = |repo_args: &[&str], output: &str| {
        Command::new(cli_binary())
            .current_dir(fixture.dir.path())
            .args(repo_args)
            .args(["queue", "diagnose", "--manifest"])
            .arg(&manifest_path)
            .arg("--output")
            .arg(scratch.path().join(output))
            .output()
    };

    let overridden = run(&["--repo", "."], "overridden.json")?;
    assert!(
        scratch.path().join("overridden.json").is_file(),
        "--repo . must replace the manifest repo_root: {}",
        String::from_utf8_lossy(&overridden.stderr)
    );
    // Without --repo the manifest value still applies.
    let default = run(&[], "default.json")?;
    assert_eq!(default.status.code(), Some(2));
    assert!(!scratch.path().join("default.json").exists());
    Ok(())
}
