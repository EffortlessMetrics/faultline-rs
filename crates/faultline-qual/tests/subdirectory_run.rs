//! Operational qualification: a run started from a repository subdirectory.
//!
//! Uses the real git adapter, so it covers the wiring that port mocks cannot:
//! capsules must name the directory the probes' revisions belong to, and owner
//! hints must come from history when the repository has no CODEOWNERS file.

use faultline_app::FaultlineApp;
use faultline_codes::ProbeKind;
use faultline_fixtures::{FileOp, GitRepoBuilder, queue_predicate_script};
use faultline_git::GitAdapter;
use faultline_probe_exec::ExecProbeAdapter;
use faultline_store::FileRunStore;
use faultline_types::{
    AnalysisRequest, FlakePolicy, HistoryMode, MonotonicityCheck, ProbeSpec, RevisionSpec,
    SearchPolicy, ShellKind,
};
use std::path::Path;

const MARKER: &str = "queue-marker.txt";

#[test]
fn subdirectory_run_records_the_repository_root_and_history_owners()
-> Result<(), Box<dyn std::error::Error>> {
    let write = |path: &str, content: &str| FileOp::Write {
        path: path.into(),
        content: content.into(),
    };
    let repo = GitRepoBuilder::new()?
        .commit(
            "good",
            vec![write(MARKER, "pass\n"), write("crates/foo/lib.txt", "foo")],
        )
        .commit("bad", vec![write(MARKER, "fail\n")])
        .build()?;
    let root = repo.dir.path().canonicalize()?;
    let nested = repo.dir.path().join("crates").join("foo");
    let shell = if cfg!(windows) {
        ShellKind::PowerShell
    } else {
        ShellKind::PosixSh
    };

    let git = GitAdapter::new(&nested)?;
    let store_dir = tempfile::TempDir::new()?;
    let store = FileRunStore::new(store_dir.path().to_path_buf())?;
    let localized =
        FaultlineApp::new(&git, &git, &ExecProbeAdapter, &store).localize(AnalysisRequest {
            repo_root: nested.clone(),
            good: RevisionSpec("HEAD~1".into()),
            bad: RevisionSpec("HEAD".into()),
            history_mode: HistoryMode::AncestryPath,
            probe: ProbeSpec::Shell {
                kind: ProbeKind::Test,
                shell,
                script: queue_predicate_script(shell, MARKER),
                env: vec![],
                timeout_seconds: 60,
            },
            policy: SearchPolicy {
                max_probes: 8,
                flake_policy: FlakePolicy {
                    retries: 0,
                    stability_threshold: 1.0,
                },
                monotonicity: MonotonicityCheck::Off,
            },
        })?;
    let report = localized.report;

    assert_eq!(report.request.repo_root, nested);
    assert_eq!(report.reproduction_capsules.len(), 2);
    for capsule in &report.reproduction_capsules {
        assert_eq!(Path::new(&capsule.working_dir).canonicalize()?, root);
    }
    let owners: Vec<_> = report
        .suspect_surface
        .iter()
        .map(|entry| (entry.path.as_str(), entry.owner_hint.as_deref()))
        .collect();
    assert_eq!(owners, [(MARKER, Some("Fixture"))]);
    Ok(())
}
