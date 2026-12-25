//! Contracts for the test, mutation, fuzz and extended-CI wiring xtask drives.

use anyhow::{Context, Result, ensure};
use std::process::Command;

/// Packages named by `flag` in a Cargo argument list.
fn values<'a>(args: &[&'a str], flag: &str) -> Vec<&'a str> {
    args.iter()
        .zip(args.iter().skip(1))
        .filter(|(name, _)| **name == flag)
        .map(|(_, value)| *value)
        .collect()
}

#[test]
fn ci_full_runs_each_workspace_test_once() -> Result<()> {
    for windows in [false, true] {
        let commands = xtask::ci::full_test_commands(windows);
        let [workspace, rest @ ..] = commands.as_slice() else {
            anyhow::bail!("no test command");
        };
        ensure!(
            workspace.starts_with(&["insta", "test", "--workspace"]),
            "snapshot detection must cover the workspace: {workspace:?}"
        );
        if windows {
            // Only xtask is left out, and it runs once without relinking the
            // xtask.exe that is executing this command.
            ensure!(values(workspace, "--exclude") == ["xtask"]);
            let [xtask] = rest else {
                anyhow::bail!("expected one xtask run: {rest:?}");
            };
            ensure!(values(xtask, "-p") == ["xtask"], "{xtask:?}");
            ensure!(values(xtask, "--target-dir").len() == 1, "{xtask:?}");
        } else {
            ensure!(values(workspace, "--exclude").is_empty() && rest.is_empty());
        }
    }
    Ok(())
}

#[test]
fn mutation_config_is_applied_and_selects_sources() -> Result<()> {
    let args = xtask::ci::mutants_args("mutants.toml", None);
    ensure!(values(&args, "--config") == ["mutants.toml"], "{args:?}");
    let single = xtask::ci::mutants_args("mutants.toml", Some("faultline-types"));
    ensure!(values(&single, "-p") == ["faultline-types"], "{single:?}");
    ensure!(!single.contains(&"--config"), "{single:?}");

    let root = xtask::policy::workspace_root()?;
    let config: toml::Table = std::fs::read_to_string(root.join("mutants.toml"))?.parse()?;
    ensure!(
        !config.contains_key("examine_re"),
        "module-path patterns do not match path-based mutant names"
    );
    let globs = config
        .get("examine_globs")
        .and_then(toml::Value::as_array)
        .context("examine_globs missing")?;
    ensure!(!globs.is_empty());
    for pattern in globs {
        let pattern = pattern.as_str().context("glob must be a string")?;
        let full = root.join(pattern);
        let full = full.to_str().context("non-UTF-8 workspace path")?;
        ensure!(glob::glob(full)?.count() > 0, "{pattern} matches no file");
    }
    Ok(())
}

#[test]
fn fuzz_manifest_loads() -> Result<()> {
    let manifest = xtask::policy::workspace_root()?.join("fuzz/Cargo.toml");
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .arg("--manifest-path")
        .arg(manifest)
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn extended_ci_checks_supply_chain_before_bounded_mutation() -> Result<()> {
    let root = xtask::policy::workspace_root()?;
    let workflow = std::fs::read_to_string(root.join(".github/workflows/ci-extended.yml"))?;
    let supply_chain = workflow
        .find("run: cargo xtask release-check")
        .context("release-check step missing")?;
    let mutation = workflow
        .find("run: cargo xtask mutants")
        .context("mutants step missing")?;
    ensure!(supply_chain < mutation, "a surviving mutant would skip it");
    ensure!(workflow.contains("\n    timeout-minutes: "));
    Ok(())
}

#[test]
fn release_tags_run_release_check_without_mutation_testing() -> Result<()> {
    let workflows = xtask::policy::workspace_root()?.join(".github/workflows");
    let extended = std::fs::read_to_string(workflows.join("ci-extended.yml"))?;
    ensure!(
        extended.contains("\non:\n  workflow_dispatch:\n\nenv:\n"),
        "surviving mutants fail CI Extended, so it must stay manual"
    );
    let release = std::fs::read_to_string(workflows.join("release.yml"))?;
    ensure!(release.contains("\n    tags: [\"faultline-rs-v"));
    ensure!(release.contains("cargo xtask release-check"));
    ensure!(!release.contains("cargo xtask mutants"));
    Ok(())
}
