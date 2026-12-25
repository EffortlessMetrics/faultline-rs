//! `reproduce` commit selection and combined scripts, from a real report.

use faultline_fixtures::{FileOp, FixtureRepo, GitRepoBuilder};
use std::path::PathBuf;
use std::process::{Command, Output};

/// A finished run over c0..c4 where c2 is the first bad commit. The search
/// probes c0, c4, c2 and c1, so c3 is in the report but has no capsule.
struct FinishedRun {
    repo: FixtureRepo,
    scratch: tempfile::TempDir,
}

impl FinishedRun {
    fn new(probe: &[&str]) -> anyhow::Result<Self> {
        let write = |state: &str| {
            vec![FileOp::Write {
                path: "state.txt".into(),
                content: state.into(),
            }]
        };
        let repo = GitRepoBuilder::new()
            .map_err(anyhow::Error::msg)?
            .commit("c0", write("good 0"))
            .commit("c1", write("good 1"))
            .commit("c2", write("bad 2"))
            .commit("c3", write("bad 3"))
            .commit("c4", write("bad 4"))
            .build()
            .map_err(anyhow::Error::msg)?;
        let run = Self {
            repo,
            scratch: tempfile::tempdir()?,
        };
        let [c0, _, _, _, c4] = run.commits()?;
        let localized = Command::new(env!("CARGO_BIN_EXE_faultline-rs"))
            .args(["--repo", &run.repo.dir.path().display().to_string()])
            .args(["--good", c0, "--bad", c4])
            .args(probe)
            .args(["--output-dir", &run.report_dir().display().to_string()])
            .output()?;
        anyhow::ensure!(
            localized.status.code() == Some(0),
            "localization failed: {}",
            String::from_utf8_lossy(&localized.stderr)
        );
        Ok(run)
    }

    fn commits(&self) -> anyhow::Result<[&str; 5]> {
        let ids: Vec<&str> = self.repo.commits.iter().map(|c| c.0.as_str()).collect();
        ids.try_into().map_err(|ids: Vec<&str>| {
            anyhow::anyhow!("fixture has {} commits, not five", ids.len())
        })
    }

    fn report_dir(&self) -> PathBuf {
        self.scratch.path().join("report")
    }

    fn rewrite_report(&self, replacements: &[(&str, &str)]) -> anyhow::Result<()> {
        let path = self.report_dir().join("analysis.json");
        let mut report = std::fs::read_to_string(&path)?;
        for (from, to) in replacements {
            report = report.replace(from, to);
        }
        Ok(std::fs::write(&path, report)?)
    }

    fn reproduce(&self, extra: &[&str]) -> anyhow::Result<Output> {
        Ok(Command::new(env!("CARGO_BIN_EXE_faultline-rs"))
            .args(["reproduce", "--run-dir"])
            .arg(self.report_dir())
            .args(extra)
            .output()?)
    }

    /// Save the combined script and run it from outside the repository.
    #[cfg(target_os = "linux")]
    fn run_combined_script(&self) -> anyhow::Result<Output> {
        let emitted = self.reproduce(&["--shell"])?;
        assert_eq!(emitted.status.code(), Some(0));
        let script = self.scratch.path().join("repro.sh");
        std::fs::write(&script, &emitted.stdout)?;
        Ok(Command::new("sh")
            .arg(&script)
            .current_dir(self.scratch.path())
            .env("GIT_CEILING_DIRECTORIES", self.scratch.path())
            .output()?)
    }
}

#[test]
fn cli_reproduce_resolves_only_unambiguous_commit_prefixes() -> anyhow::Result<()> {
    let run = FinishedRun::new(&[
        "--program",
        "git",
        "--arg",
        "grep",
        "--arg",
        "-q",
        "--arg",
        "good",
        "--arg",
        "--",
        "--arg",
        "state.txt",
    ])?;
    let [_, c1, c2, c3, _] = run.commits()?;
    let probed = "abc1234000000000000000000000000000000001";
    let unprobed = "abc1235000000000000000000000000000000002";
    let other = "ddd0000000000000000000000000000000000003";
    run.rewrite_report(&[(c1, probed), (c3, unprobed), (c2, other)])?;

    for accepted in [probed, "abc1234", "ABC1234"] {
        let output = run.reproduce(&["--commit", accepted])?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "--commit {accepted}");
        assert!(stdout.contains(probed), "--commit {accepted}: {stdout}");
        assert!(!stdout.contains(other), "--commit {accepted}: {stdout}");
    }

    // An unprobed commit still makes the abbreviation ambiguous.
    let ambiguous = run.reproduce(&["--commit", "abc123", "--shell"])?;
    let stderr = String::from_utf8_lossy(&ambiguous.stderr);
    assert_eq!(ambiguous.status.code(), Some(4), "{stderr}");
    assert!(ambiguous.stdout.is_empty(), "ambiguity must emit no script");
    assert!(
        stderr.contains("ambiguous") && stderr.contains(probed) && stderr.contains(unprobed),
        "{stderr}"
    );

    // Empty, shorter than Git's minimum, unknown, and known but unprobed.
    for rejected in ["", "ddd", "ddd1", unprobed] {
        let output = run.reproduce(&["--commit", rejected, "--shell"])?;
        assert_eq!(output.status.code(), Some(2), "--commit '{rejected}'");
        assert!(output.stdout.is_empty(), "--commit '{rejected}'");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn cli_reproduce_combined_script_runs_every_boundary_commit() -> anyhow::Result<()> {
    let run = FinishedRun::new(&["--cmd", "grep -q good state.txt"])?;
    let [_, c1, c2, _, _] = run.commits()?;
    let ran = run.run_combined_script()?;
    let stdout = String::from_utf8_lossy(&ran.stdout);
    let stderr = String::from_utf8_lossy(&ran.stderr);
    for expected in [format!("{c1}: exit 0"), format!("{c2}: exit 1")] {
        assert!(
            stdout.lines().any(|line| line == expected),
            "missing '{expected}'\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
    assert_eq!(ran.status.code(), Some(1), "a failing commit must show");

    let single = run.reproduce(&["--shell", "--commit", c1])?;
    let single = String::from_utf8_lossy(&single.stdout);
    assert!(single.starts_with("#!/bin/sh\nset -e\n"), "{single}");
    assert!(!single.contains("rc=$?"), "{single}");
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn cli_reproduce_scripts_piped_to_a_shell_survive_stdin_reading_predicates() -> anyhow::Result<()> {
    let run = FinishedRun::new(&["--cmd", "cat >/dev/null; grep -q good state.txt"])?;
    let [_, c1, c2, _, _] = run.commits()?;
    // bash reads a piped script line by line, so a predicate can consume the rest.
    let pipe_to_bash = |extra: &[&str]| -> anyhow::Result<Output> {
        let script = run.scratch.path().join("piped.sh");
        std::fs::write(&script, run.reproduce(extra)?.stdout)?;
        Ok(Command::new("sh")
            .args(["-c", "cat \"$1\" | bash", "sh"])
            .arg(&script)
            .output()?)
    };

    let combined = pipe_to_bash(&["--shell"])?;
    let stdout = String::from_utf8_lossy(&combined.stdout);
    let stderr = String::from_utf8_lossy(&combined.stderr);
    for expected in [format!("{c1}: exit 0"), format!("{c2}: exit 1")] {
        assert!(
            stdout.lines().any(|line| line == expected),
            "missing '{expected}'\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
    assert_eq!(combined.status.code(), Some(1), "{stderr}");

    for (commit, expected) in [(c1, 0), (c2, 1)] {
        let single = pipe_to_bash(&["--shell", "--commit", commit])?;
        let stderr = String::from_utf8_lossy(&single.stderr);
        assert_eq!(single.status.code(), Some(expected), "{commit}: {stderr}");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn cli_reproduce_combined_script_skips_predicate_after_failed_checkout() -> anyhow::Result<()> {
    let run = FinishedRun::new(&["--cmd", ": > predicate-ran; grep -q good state.txt"])?;
    // The rewritten working directory is not a repository, so checkout fails.
    let work = run.scratch.path().join("work");
    std::fs::create_dir(&work)?;
    let original = format!("\"working_dir\": \"{}\"", capsule_dir(&run)?);
    let replaced = format!("\"working_dir\": \"{}\"", work.display());
    run.rewrite_report(&[(&original, &replaced)])?;

    let ran = run.run_combined_script()?;
    let stdout = String::from_utf8_lossy(&ran.stdout);
    let stderr = String::from_utf8_lossy(&ran.stderr);
    assert!(!ran.status.success());
    assert_eq!(stdout.matches(": exit ").count(), 2, "{stdout}{stderr}");
    assert_eq!(
        stderr.matches("not a git repository").count(),
        2,
        "both checkouts must fail: {stderr}"
    );
    assert!(
        !work.join("predicate-ran").exists(),
        "predicate ran on the wrong commit"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn capsule_dir(run: &FinishedRun) -> anyhow::Result<String> {
    let raw = std::fs::read_to_string(run.report_dir().join("analysis.json"))?;
    let report: serde_json::Value = serde_json::from_str(&raw)?;
    report
        .pointer("/reproduction_capsules/0/working_dir")
        .and_then(|value| value.as_str())
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("report has no capsule working_dir"))
}
