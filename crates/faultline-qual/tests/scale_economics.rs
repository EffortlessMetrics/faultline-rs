//! Operational qualification: scale, build-dependent probes, resumption,
//! invalidation, concurrency, and cancellation.

use faultline_app::{FaultlineApp, LocalizeOptions};
use faultline_codes::ProbeKind;
use faultline_fixtures::{FileOp, GitRepoBuilder, QueueFixtureBuilder, queue_predicate_script};
use faultline_git::GitAdapter;
use faultline_ports::ProbePort;
use faultline_qual::{
    CountingProbe, QualPolicy, ideal_binary_probes, naive_sequential_probes, run_qual_queue,
    run_qual_queue_with_store,
};
use faultline_store::FileRunStore;
use faultline_types::{
    AnalysisRequest, CheckedOutRevision, FaultlineError, FlakePolicy, HistoryMode,
    LocalizationOutcome, ProbeObservation, ProbeSpec, RevisionSpec, SearchPolicy, ShellKind,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tempfile::TempDir;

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

fn numeric_threshold_probe(shell: ShellKind, threshold: usize) -> ProbeSpec {
    let script = match shell {
        ShellKind::PosixSh => {
            "n=$(cat queue-marker.txt); if [ \"$n\" -lt \"$FAULTLINE_FAIL_FROM\" ]; then exit 0; else exit 1; fi".to_string()
        }
        _ => "$n = [int](Get-Content queue-marker.txt -Raw); if ($n -lt [int]$env:FAULTLINE_FAIL_FROM) { exit 0 } else { exit 1 }".to_string(),
    };
    ProbeSpec::Shell {
        kind: ProbeKind::Test,
        shell,
        script,
        env: vec![("FAULTLINE_FAIL_FROM".to_string(), threshold.to_string())],
        timeout_seconds: 60,
    }
}

#[test]
fn every_regression_position_in_twenty_commit_queue_localizes_exactly() {
    // One repository with position-numbered markers; each run varies only the
    // threshold env var, so every transition position is exercised without
    // rebuilding twenty repositories.
    let shell = platform_shell();
    let mut builder = match GitRepoBuilder::new() {
        Ok(builder) => builder,
        Err(err) => {
            assert!(false, "git repo fixture: {err}");
            return;
        }
    };
    for index in 0..20 {
        builder = builder.commit(
            &format!("position {index}"),
            vec![FileOp::Write {
                path: "queue-marker.txt".into(),
                content: format!("{index}\n"),
            }],
        );
    }
    let fixture = match builder.build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "build queue repo: {err}");
            return;
        }
    };
    let mut measured = Vec::new();
    for failing_from in 1..20 {
        let outcome = match run_qual_queue(
            fixture.dir.path(),
            &fixture.commits,
            0,
            19,
            numeric_threshold_probe(shell, failing_from),
            QualPolicy::deterministic(),
        ) {
            Ok(outcome) => outcome,
            Err(err) => {
                assert!(false, "position {failing_from} must localize: {err:?}");
                continue;
            }
        };
        match &outcome.outcome {
            LocalizationOutcome::FirstBad {
                last_good,
                first_bad,
                ..
            } => {
                assert_eq!(*last_good, fixture.commits[failing_from - 1]);
                assert_eq!(*first_bad, fixture.commits[failing_from]);
            }
            other => {
                assert!(
                    false,
                    "position {failing_from} expected FirstBad, got {other:?}"
                );
            }
        }
        assert!(
            outcome.executions <= ideal_binary_probes(20) + 5,
            "position {failing_from} used {} executions",
            outcome.executions
        );
        assert!(outcome.executions < naive_sequential_probes(20));
        measured.push((failing_from, outcome.executions));
    }
    assert_eq!(
        measured.len(),
        19,
        "all interior transition positions covered"
    );
}

#[test]
fn fifty_and_hundred_commit_queues_stay_near_binary_ideal() {
    let shell = platform_shell();
    for (queue_len, failing_from) in [(50usize, 37usize), (100usize, 77usize)] {
        let fixture = match QueueFixtureBuilder::single_regression(queue_len, failing_from).build()
        {
            Ok(fixture) => fixture,
            Err(err) => {
                assert!(false, "{queue_len}-commit fixture must build: {err}");
                continue;
            }
        };
        let outcome = match run_qual_queue(
            fixture.dir.path(),
            &fixture.commits,
            0,
            queue_len - 1,
            marker_probe(shell),
            QualPolicy::deterministic(),
        ) {
            Ok(outcome) => outcome,
            Err(err) => {
                assert!(false, "{queue_len}-commit queue must localize: {err:?}");
                continue;
            }
        };
        match &outcome.outcome {
            LocalizationOutcome::FirstBad {
                last_good,
                first_bad,
                ..
            } => {
                assert_eq!(*last_good, fixture.commits[failing_from - 1]);
                assert_eq!(*first_bad, fixture.commits[failing_from]);
            }
            other => {
                assert!(false, "{queue_len}-commit expected FirstBad, got {other:?}");
            }
        }
        assert!(
            outcome.executions <= ideal_binary_probes(queue_len) + 5,
            "{queue_len}-commit probe count {} must stay near binary ideal {}",
            outcome.executions,
            ideal_binary_probes(queue_len)
        );
        assert!(outcome.executions < naive_sequential_probes(queue_len));
        println!(
            "scale metrics: queue_len={queue_len} executions={} ideal={} naive={} elapsed_ms={}",
            outcome.executions,
            ideal_binary_probes(queue_len),
            naive_sequential_probes(queue_len),
            outcome.elapsed.as_millis()
        );
    }
}

#[test]
fn build_dependent_probe_localizes_a_compile_failure() {
    let mut builder = match GitRepoBuilder::new() {
        Ok(builder) => builder,
        Err(err) => {
            assert!(false, "git repo fixture: {err}");
            return;
        }
    };
    builder = builder.commit(
        "baseline crate",
        vec![
            FileOp::Write {
                path: "Cargo.toml".into(),
                content: "[package]\nname = \"queue-build-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".into(),
            },
            FileOp::Write {
                path: "src/lib.rs".into(),
                content: "pub fn value() -> u32 { 1 }\n".into(),
            },
        ],
    );
    for index in 1..=9 {
        let source = if index >= 6 {
            "pub fn value( {\n".to_string()
        } else {
            format!("pub fn value() -> u32 {{ {index} }}\n")
        };
        builder = builder.commit(
            &format!("commit {index}"),
            vec![FileOp::Write {
                path: "src/lib.rs".into(),
                content: source,
            }],
        );
    }
    let fixture = match builder.build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "build fixture: {err}");
            return;
        }
    };
    let probe = ProbeSpec::Exec {
        kind: ProbeKind::Build,
        program: "cargo".into(),
        args: vec!["check".into(), "--quiet".into(), "--offline".into()],
        env: vec![],
        timeout_seconds: 120,
    };
    let outcome = match run_qual_queue(
        fixture.dir.path(),
        &fixture.commits,
        0,
        9,
        probe,
        QualPolicy::deterministic(),
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            assert!(false, "build-dependent queue must localize: {err:?}");
            return;
        }
    };
    match &outcome.outcome {
        LocalizationOutcome::FirstBad {
            last_good,
            first_bad,
            ..
        } => {
            assert_eq!(*last_good, fixture.commits[5]);
            assert_eq!(*first_bad, fixture.commits[6]);
        }
        other => {
            assert!(false, "expected FirstBad, got {other:?}");
        }
    }
    assert!(
        outcome.executions <= ideal_binary_probes(10) + 5,
        "build-dependent search used {} executions",
        outcome.executions
    );
    assert!(
        outcome.elapsed < Duration::from_secs(300),
        "build-dependent search must complete promptly, took {:?}",
        outcome.elapsed
    );
    println!(
        "build-probe metrics: executions={} elapsed_ms={}",
        outcome.executions,
        outcome.elapsed.as_millis()
    );
}

#[test]
fn cold_warm_resume_and_forced_invalidation_reuse_observations() {
    let fixture = match QueueFixtureBuilder::single_regression(12, 8).build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };
    let store = match TempDir::new() {
        Ok(dir) => dir,
        Err(err) => {
            assert!(false, "store tempdir: {err}");
            return;
        }
    };
    let probe = marker_probe(platform_shell());
    let cold = match run_qual_queue_with_store(
        fixture.dir.path(),
        &fixture.commits,
        0,
        11,
        probe.clone(),
        QualPolicy::deterministic(),
        store.path(),
        LocalizeOptions::default(),
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            assert!(false, "cold run: {err:?}");
            return;
        }
    };
    assert!(cold.executions > 0);
    let warm = match run_qual_queue_with_store(
        fixture.dir.path(),
        &fixture.commits,
        0,
        11,
        probe.clone(),
        QualPolicy::deterministic(),
        store.path(),
        LocalizeOptions::default(),
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            assert!(false, "warm run: {err:?}");
            return;
        }
    };
    assert_eq!(
        warm.executions, 0,
        "resumed run must reuse every cached observation"
    );
    assert_eq!(warm.outcome, cold.outcome);
    assert_eq!(warm.observed_revisions, cold.observed_revisions);
    let forced = match run_qual_queue_with_store(
        fixture.dir.path(),
        &fixture.commits,
        0,
        11,
        probe,
        QualPolicy::deterministic(),
        store.path(),
        LocalizeOptions {
            force: true,
            ..LocalizeOptions::default()
        },
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            assert!(false, "forced run: {err:?}");
            return;
        }
    };
    assert!(
        forced.executions > 0,
        "--force must invalidate cached observations and re-probe"
    );
    assert_eq!(forced.outcome, cold.outcome);
}

struct InterruptAfter {
    inner: faultline_probe_exec::ExecProbeAdapter,
    limit: usize,
    count: std::sync::atomic::AtomicUsize,
}

impl ProbePort for InterruptAfter {
    fn run(
        &self,
        checkout: &CheckedOutRevision,
        probe: &ProbeSpec,
    ) -> faultline_types::Result<ProbeObservation> {
        let current = self.count.fetch_add(1, Ordering::SeqCst);
        if current >= self.limit {
            return Err(FaultlineError::Probe("simulated interruption".into()));
        }
        self.inner.run(checkout, probe)
    }
}

#[test]
fn interrupted_investigation_resumes_from_cached_observations() {
    let fixture = match QueueFixtureBuilder::single_regression(12, 8).build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };
    let store_dir = match TempDir::new() {
        Ok(dir) => dir,
        Err(err) => {
            assert!(false, "store tempdir: {err}");
            return;
        }
    };
    let probe_spec = marker_probe(platform_shell());
    let git = match GitAdapter::new(fixture.dir.path()) {
        Ok(git) => git,
        Err(err) => {
            assert!(false, "git adapter: {err:?}");
            return;
        }
    };
    let store = match FileRunStore::new(store_dir.path().to_path_buf()) {
        Ok(store) => store,
        Err(err) => {
            assert!(false, "store: {err:?}");
            return;
        }
    };
    let request = AnalysisRequest {
        repo_root: fixture.dir.path().to_path_buf(),
        good: RevisionSpec(fixture.commits[0].0.clone()),
        bad: RevisionSpec(fixture.commits[11].0.clone()),
        history_mode: HistoryMode::AncestryPath,
        probe: probe_spec.clone(),
        policy: SearchPolicy {
            max_probes: 64,
            flake_policy: FlakePolicy::default(),
            monotonicity: Default::default(),
        },
    };
    let interrupting = InterruptAfter {
        inner: faultline_probe_exec::ExecProbeAdapter,
        limit: 3,
        count: std::sync::atomic::AtomicUsize::new(0),
    };
    let app = FaultlineApp::new(&git, &git, &interrupting, &store);
    let first = app.localize(request.clone());
    assert!(
        matches!(first, Err(FaultlineError::Probe(_))),
        "simulated interruption must stop the run"
    );
    assert_eq!(interrupting.count.load(Ordering::SeqCst), 4);

    let resumed_probe = CountingProbe::new(faultline_probe_exec::ExecProbeAdapter);
    let app = FaultlineApp::new(&git, &git, &resumed_probe, &store);
    let resumed = match app.localize(request) {
        Ok(result) => result,
        Err(err) => {
            assert!(false, "resumed run must complete: {err:?}");
            return;
        }
    };
    match &resumed.report.outcome {
        LocalizationOutcome::FirstBad {
            last_good,
            first_bad,
            ..
        } => {
            assert_eq!(*last_good, fixture.commits[7]);
            assert_eq!(*first_bad, fixture.commits[8]);
        }
        other => {
            assert!(false, "expected resumed FirstBad, got {other:?}");
        }
    }
    assert!(
        resumed_probe.executions() <= 4,
        "resumed run should reuse the three cached observations and not restart ({} executions)",
        resumed_probe.executions()
    );
}

#[test]
fn concurrent_investigations_against_the_same_repo_do_not_interfere() {
    let fixture = match QueueFixtureBuilder::single_regression(12, 5).build() {
        Ok(fixture) => fixture,
        Err(err) => {
            assert!(false, "fixture must build: {err}");
            return;
        }
    };
    let repo_path = Arc::new(fixture.dir.path().to_path_buf());
    let commits = Arc::new(fixture.commits.clone());
    let shell = platform_shell();
    let first_path = Arc::clone(&repo_path);
    let first_commits = Arc::clone(&commits);
    let second_path = Arc::clone(&repo_path);
    let second_commits = Arc::clone(&commits);
    let handle_one = std::thread::spawn(move || {
        run_qual_queue(
            first_path.as_path(),
            &first_commits,
            0,
            11,
            marker_probe(shell),
            QualPolicy::deterministic(),
        )
    });
    let handle_two = std::thread::spawn(move || {
        run_qual_queue(
            second_path.as_path(),
            &second_commits,
            0,
            11,
            marker_probe(shell),
            QualPolicy::deterministic(),
        )
    });
    for (label, handle) in [("one", handle_one), ("two", handle_two)] {
        let outcome = match handle.join() {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(err)) => {
                assert!(false, "concurrent investigation {label} failed: {err:?}");
                continue;
            }
            Err(_) => {
                assert!(false, "concurrent investigation {label} panicked");
                continue;
            }
        };
        match outcome.outcome {
            LocalizationOutcome::FirstBad {
                last_good,
                first_bad,
                ..
            } => {
                assert_eq!(last_good, commits[4]);
                assert_eq!(first_bad, commits[5]);
            }
            other => {
                assert!(
                    false,
                    "concurrent investigation {label} expected FirstBad, got {other:?}"
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn cancellation_stops_a_running_probe_promptly() {
    let tmp_dir = match TempDir::new() {
        Ok(dir) => dir,
        Err(err) => {
            assert!(false, "tempdir: {err}");
            return;
        }
    };
    let checkout = CheckedOutRevision {
        commit: faultline_types::CommitId("cancel01".into()),
        path: tmp_dir.path().to_path_buf(),
    };
    let probe = ProbeSpec::Shell {
        kind: ProbeKind::Custom,
        shell: ShellKind::PosixSh,
        script: "sleep 120".into(),
        env: vec![],
        timeout_seconds: 60,
    };
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&cancelled);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::SeqCst);
    });
    let started = std::time::Instant::now();
    let result = faultline_probe_exec::ExecProbeAdapter.run_cancellable(
        &checkout,
        &probe,
        cancelled.as_ref(),
    );
    assert!(result.is_err(), "cancelled probe must not return a verdict");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "cancellation must stop promptly, took {:?}",
        started.elapsed()
    );
}
