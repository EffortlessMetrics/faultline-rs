//! End-to-end verification that the CLI honors cached resume, --force, and --fresh.

use faultline_fixtures::{FileOp, GitRepoBuilder};
use std::path::Path;
use std::process::Command;

fn cli_binary() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_faultline-rs"))
}

fn run_cli(
    repo: &Path,
    script: &Path,
    good: &str,
    bad: &str,
    counter: &Path,
    output_dir: &Path,
    mode: &[&str],
) -> Result<String, String> {
    let mut args = vec![
        "--repo".to_string(),
        repo.display().to_string(),
        "--good".to_string(),
        good.to_string(),
        "--bad".to_string(),
        bad.to_string(),
        "--program".to_string(),
        "python3".to_string(),
        "--arg".to_string(),
        script.display().to_string(),
        "--arg".to_string(),
        counter.display().to_string(),
        "--arg".to_string(),
        "PASS".to_string(),
        "--kind".to_string(),
        "test".to_string(),
        "--timeout-seconds".to_string(),
        "30".to_string(),
        "--output-dir".to_string(),
        output_dir.display().to_string(),
    ];
    args.extend(mode.iter().map(|value| value.to_string()));
    let result = Command::new(cli_binary())
        .args(&args)
        .output()
        .map_err(|err| format!("spawn CLI failed: {err}"))?;
    if result.status.code() != Some(0) {
        return Err(format!(
            "CLI exited {:?}; stdout={}; stderr={}",
            result.status.code(),
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}

fn probe_count(counter: &Path) -> usize {
    std::fs::read_to_string(counter)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

#[test]
fn cli_resume_force_and_fresh_control_probe_execution() -> anyhow::Result<()> {
    let repo = GitRepoBuilder::new()
        .map_err(anyhow::Error::msg)?
        .commit(
            "good",
            vec![FileOp::Write {
                path: "PASS".into(),
                content: "ok".into(),
            }],
        )
        .commit(
            "bad",
            vec![FileOp::Delete {
                path: "PASS".into(),
            }],
        )
        .build()
        .map_err(anyhow::Error::msg)?;
    let script = repo.dir.path().join("probe.py");
    std::fs::write(
        &script,
        r#"import pathlib, sys
counter = pathlib.Path(sys.argv[1])
marker = pathlib.Path(sys.argv[2])
with counter.open('a', encoding='utf-8') as handle:
    handle.write('x\n')
sys.exit(0 if marker.exists() else 1)
"#,
    )?;
    let counter = repo.dir.path().join("probe-count.txt");
    let output_dir = repo.dir.path().join("faultline-report");
    let good = &repo.commits[0].0;
    let bad = &repo.commits[1].0;

    run_cli(
        repo.dir.path(),
        &script,
        good,
        bad,
        &counter,
        &output_dir,
        &[],
    )
    .map_err(anyhow::Error::msg)?;
    let cold = probe_count(&counter);
    assert!(cold >= 2, "cold run must execute probes, observed {cold}");

    run_cli(
        repo.dir.path(),
        &script,
        good,
        bad,
        &counter,
        &output_dir,
        &[],
    )
    .map_err(anyhow::Error::msg)?;
    assert_eq!(
        probe_count(&counter),
        cold,
        "warm resume without flags must reuse observations"
    );

    let json_only = repo.dir.path().join("json-only");
    let summary = run_cli(
        repo.dir.path(),
        &script,
        good,
        bad,
        &counter,
        &json_only,
        &["--no-render", "--markdown"],
    )
    .map_err(anyhow::Error::msg)?;
    assert!(json_only.join("analysis.json").is_file());
    assert!(summary.contains("analysis.json"));
    for skipped in ["index.html", "dossier.md"] {
        assert!(!json_only.join(skipped).exists());
        assert!(!summary.contains(skipped), "advertised missing {skipped}");
    }
    assert_eq!(probe_count(&counter), cold);

    run_cli(
        repo.dir.path(),
        &script,
        good,
        bad,
        &counter,
        &output_dir,
        &["--force"],
    )
    .map_err(anyhow::Error::msg)?;
    let forced = probe_count(&counter);
    assert!(
        forced > cold,
        "--force must invalidate cached observations and re-probe ({forced} vs {cold})"
    );

    let sibling = repo
        .dir
        .path()
        .join(".faultline")
        .join("runs")
        .join("sibling-run");
    std::fs::create_dir_all(&sibling)?;
    std::fs::write(sibling.join("sentinel.txt"), "keep\n")?;
    let repo_sentinel = repo.dir.path().join("repository-sentinel.txt");
    std::fs::write(&repo_sentinel, "keep\n")?;
    run_cli(
        repo.dir.path(),
        &script,
        good,
        bad,
        &counter,
        &output_dir,
        &["--fresh"],
    )
    .map_err(anyhow::Error::msg)?;
    let fresh = probe_count(&counter);
    assert!(
        fresh > forced,
        "--fresh must delete the run directory and re-probe ({fresh} vs {forced})"
    );
    assert!(
        sibling.join("sentinel.txt").is_file(),
        "--fresh must preserve sibling run state"
    );
    assert!(
        repo_sentinel.is_file(),
        "--fresh must not delete unrelated repository files"
    );
    Ok(())
}
