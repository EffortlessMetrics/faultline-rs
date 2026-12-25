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
) -> Result<(), String> {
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
    Ok(())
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

#[test]
fn cli_no_render_with_markdown_writes_the_dossier_it_reports() -> anyhow::Result<()> {
    let write = |content: &str| {
        vec![FileOp::Write {
            path: "state.txt".into(),
            content: content.into(),
        }]
    };
    let repo = GitRepoBuilder::new()
        .map_err(anyhow::Error::msg)?
        .commit("good", write("good"))
        .commit("bad", write("bad"))
        .build()
        .map_err(anyhow::Error::msg)?;
    let [good, bad] = repo.commits.as_slice() else {
        anyhow::bail!("fixture must have two commits");
    };
    let output_dir = repo.dir.path().join("faultline-report");
    std::fs::create_dir(&output_dir)?;
    let dossier = output_dir.join("dossier.md");
    std::fs::write(&dossier, "stale dossier")?;
    let result = Command::new(cli_binary())
        .args(["--repo", &repo.dir.path().display().to_string()])
        .args(["--good", &good.0, "--bad", &bad.0])
        .args(["--program", "git", "--arg", "grep", "--arg", "-q"])
        .args(["--arg", "good", "--arg", "--", "--arg", "state.txt"])
        .args(["--output-dir", &output_dir.display().to_string()])
        .args(["--no-render", "--markdown"])
        .output()?;
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert_eq!(
        result.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(stdout.contains("dossier.md"), "{stdout}");
    assert!(
        std::fs::read_to_string(&dossier)?.contains(&bad.0),
        "the reported dossier must describe this run"
    );
    assert!(!output_dir.join("index.html").exists());
    Ok(())
}
