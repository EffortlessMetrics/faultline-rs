//! Signals sent to a noninteractive CLI must stop the running probe's group.
#![cfg(target_os = "linux")]

use anyhow::Context;
use faultline_codes::ProbeKind;
use faultline_fixtures::{
    FileOp, GitRepoBuilder, MergeQueueFixtureBuilder, MergeQueuePr, fail_if_any_marker_script,
};
use faultline_git::GitAdapter;
use faultline_ports::QueueIntegrationPort;
use faultline_queue::{
    NamedCheck, QUEUE_REQUEST_SCHEMA_VERSION, QueueDiagnosisPolicy, QueueDiagnosisRequest,
};
use faultline_types::{IntegrationStrategy, ProbeSpec, ShellKind};
use std::fs::File;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Terminates and reaps the CLI when an assertion fails first.
struct RunningCli(Child);

impl Drop for RunningCli {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _killed = self.0.kill();
            let _status = self.0.wait();
        }
    }
}

/// Start a noninteractive CLI with a probe that holds for two seconds, signal
/// only the CLI once the probe is running, and return its status and whether
/// the probe outlived the signal. A piped stderr is closed at once. SIGHUP
/// starts at its default action, even when the test run itself ignores it.
fn signal_running_probe(
    command: &mut Command,
    signal: libc::c_int,
    scratch: &Path,
) -> anyhow::Result<(ExitStatus, bool)> {
    let args = format!("{command:?}");
    let ready = scratch.join("ready");
    let survived = scratch.join("survived");
    // SAFETY: The closure only calls signal and reads errno, both
    // async-signal-safe, and does not allocate.
    unsafe {
        command.pre_exec(|| {
            if libc::signal(libc::SIGHUP, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut cli = RunningCli(
        command
            .env("READY", &ready)
            .env("SURVIVED", &survived)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?,
    );
    drop(cli.0.stderr.take());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    anyhow::ensure!(ready.exists(), "{args}: probe never became ready");
    let ready_at = Instant::now();
    let pid = libc::pid_t::try_from(cli.0.id())?;
    // SAFETY: Signal only the direct CLI child, which is owned and unreaped.
    if unsafe { libc::kill(pid, signal) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = cli.0.try_wait()? {
            break status;
        }
        anyhow::ensure!(Instant::now() < deadline, "{args}: CLI did not exit");
        thread::sleep(Duration::from_millis(5));
    };
    // An orphaned probe writes its marker two seconds after becoming ready.
    thread::sleep(Duration::from_secs(3).saturating_sub(ready_at.elapsed()));
    std::fs::remove_file(&ready)?;
    Ok((status, survived.exists()))
}

/// Require a stopped probe, the signal's exit code and a diagnostic.
fn assert_signal_stops_probe(
    args: &[&str],
    signal: libc::c_int,
    scratch: &Path,
) -> anyhow::Result<()> {
    let stderr = scratch.join("stderr");
    let (status, survived) = signal_running_probe(
        Command::new(env!("CARGO_BIN_EXE_faultline-rs"))
            .args(args)
            .stderr(Stdio::from(File::create(&stderr)?)),
        signal,
        scratch,
    )?;
    let diagnostic = std::fs::read_to_string(&stderr)?;
    assert!(!survived, "{args:?}: probe survived signal {signal}");
    assert_eq!(
        status.code(),
        Some(128 + signal),
        "{args:?}: {status:?} {diagnostic}"
    );
    assert!(diagnostic.contains("interrupted"), "{diagnostic}");
    Ok(())
}

/// A repository must have no worktree left besides its own checkout.
fn assert_no_scratch_worktree(repo: &str) -> anyhow::Result<()> {
    let worktrees = Command::new("git")
        .args(["-C", repo, "worktree", "list", "--porcelain"])
        .output()?;
    let listed = String::from_utf8(worktrees.stdout)?;
    assert_eq!(
        listed
            .lines()
            .filter(|l| l.starts_with("worktree "))
            .count(),
        1,
        "interrupted runs must remove their scratch worktrees: {listed}"
    );
    Ok(())
}

#[test]
fn queue_and_localize_signals_stop_the_probe_and_exit_with_the_signal_code() -> anyhow::Result<()> {
    let fixture = MergeQueueFixtureBuilder::new()
        .neutral_pr("pr-00")
        .pr(MergeQueuePr::new("pr-01").write("introduces failure", "fail-pr.txt", "broken\n"))
        .build()
        .map_err(anyhow::Error::msg)?;
    let git = GitAdapter::new(fixture.dir.path())?;
    let head = git
        .integrate_with_strategy(&fixture.base, &fixture.entries, IntegrationStrategy::Squash)?
        .last()
        .cloned()
        .context("fixture queue has a head")?;
    // READY is set only for the runs that are interrupted, so the manifest and
    // its evidence fingerprint are the same for the uninterrupted diagnosis.
    let script = format!(
        "if [ -n \"$READY\" ]; then : > \"$READY\"; sleep 2; : > \"$SURVIVED\"; fi; {}",
        fail_if_any_marker_script(ShellKind::PosixSh, "fail-")
    );
    let request = QueueDiagnosisRequest {
        schema_version: QUEUE_REQUEST_SCHEMA_VERSION.to_string(),
        repo_root: fixture.dir.path().to_path_buf(),
        base: fixture.base.clone(),
        entries: fixture.entries.clone(),
        checks: vec![NamedCheck {
            id: "ci".into(),
            probe: ProbeSpec::Shell {
                kind: ProbeKind::Test,
                shell: ShellKind::PosixSh,
                script: script.clone(),
                env: vec![],
                timeout_seconds: 60,
            },
            expected_failure_signature: None,
        }],
        policy: QueueDiagnosisPolicy::default(),
        expected_failed_commit: Some(head.clone()),
        integration_strategy: IntegrationStrategy::Squash,
        repository_identity: None,
        environment_fingerprint: None,
        queue_generation: None,
        supplied_observations: Vec::new(),
    };
    let scratch = tempfile::tempdir()?;
    let path = |name: &str| scratch.path().join(name).display().to_string();
    let manifest = path("manifest.json");
    let plan = path("plan.json");
    let interrupted = path("interrupted.json");
    std::fs::write(&manifest, serde_json::to_string(&request)?)?;

    let diagnosed = Command::new(env!("CARGO_BIN_EXE_faultline-rs"))
        .args(["queue", "diagnose", "--manifest", &manifest])
        .args(["--output", &plan])
        .env_remove("READY")
        .stdin(Stdio::null())
        .output()?;
    assert!(
        diagnosed.status.success(),
        "uninterrupted diagnosis must still recover: {}",
        String::from_utf8_lossy(&diagnosed.stderr)
    );

    let diagnose = ["queue", "diagnose", "--manifest", &manifest];
    let verify = ["queue", "verify", "--manifest", &manifest, "--plan", &plan];
    for command in [&diagnose[..], &verify[..]] {
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            let args = [command, &["--output", &interrupted]].concat();
            assert_signal_stops_probe(&args, signal, scratch.path())?;
            assert!(
                !Path::new(&interrupted).exists(),
                "{args:?}: an interrupted run must not write an artifact"
            );
        }
    }

    let repo = fixture.dir.path().display().to_string();
    let report = path("report");
    let localize = [
        "--repo",
        &repo,
        "--good",
        &fixture.base.0,
        "--bad",
        &head.0,
        "--output-dir",
        &report,
        "--cmd",
        &script,
    ];
    assert_signal_stops_probe(&localize, libc::SIGTERM, scratch.path())?;
    assert_no_scratch_worktree(&repo)
}

#[test]
fn localize_hangup_cleans_up_without_stderr_and_is_ignored_under_nohup() -> anyhow::Result<()> {
    let write = |state: &str| {
        vec![FileOp::Write {
            path: "state.txt".into(),
            content: state.into(),
        }]
    };
    let fixture = GitRepoBuilder::new()
        .map_err(anyhow::Error::msg)?
        .commit("c0", write("good"))
        .commit("c1", write("bad"))
        .build()
        .map_err(anyhow::Error::msg)?;
    let [good, bad] = fixture.commits.as_slice() else {
        anyhow::bail!("fixture has {} commits, not two", fixture.commits.len());
    };
    let scratch = tempfile::tempdir()?;
    let repo = fixture.dir.path().display().to_string();
    let report = scratch.path().join("report");
    let localize = [
        "--repo",
        &repo,
        "--good",
        &good.0,
        "--bad",
        &bad.0,
        "--output-dir",
        &report.display().to_string(),
        "--cmd",
        ": > \"$READY\"; sleep 2; : > \"$SURVIVED\"; grep -q good state.txt",
    ];

    // After a real hangup, writes to the terminal fail.
    let (status, survived) = signal_running_probe(
        Command::new(env!("CARGO_BIN_EXE_faultline-rs"))
            .args(localize)
            .stderr(Stdio::piped()),
        libc::SIGHUP,
        scratch.path(),
    )?;
    assert!(!survived, "probe survived the hangup");
    assert_eq!(status.code(), Some(128 + libc::SIGHUP), "{status:?}");
    assert!(!report.exists(), "an interrupted run must write no report");
    assert_no_scratch_worktree(&repo)?;

    let (status, survived) = signal_running_probe(
        Command::new("nohup")
            .arg(env!("CARGO_BIN_EXE_faultline-rs"))
            .args(localize)
            .stderr(Stdio::null()),
        libc::SIGHUP,
        scratch.path(),
    )?;
    assert!(survived, "nohup must keep the probe running");
    assert_eq!(status.code(), Some(0), "{status:?}");
    assert!(report.join("analysis.json").exists());
    Ok(())
}
