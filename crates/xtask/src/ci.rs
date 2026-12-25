use anyhow::{Result, bail};
use std::process::Command;

use crate::tools::has_tool;

/// Build a contract-broken error message.
/// Separated for testability (Property 46).
pub fn contract_broken_message(contract: &str) -> String {
    format!("contract broken: {contract}")
}

/// Build a golden artifact failure message with remediation instructions.
pub fn golden_failure_message(artifact: &str) -> String {
    format!(
        "contract broken: golden artifact — {artifact}\n  run: cargo insta review\n  see: TESTING.md#golden-tests"
    )
}

/// Build a schema drift failure message with remediation instructions.
pub fn schema_drift_message() -> String {
    "contract broken: schema drift\n  run: cargo xtask generate-schema\n  see: TESTING.md#schema-checks".to_string()
}

/// Build a missing scenario failure message with remediation instructions.
pub fn missing_scenario_message(files: &str) -> String {
    format!(
        "contract broken: scenario atlas\n  missing entries for: {files}\n  see: TESTING.md#scenario-atlas"
    )
}

/// Run a command, returning an error with a contract-aware message on failure.
fn run_contract(contract: &str, cmd: &str, args: &[&str]) -> Result<()> {
    println!("=> {cmd} {}", args.join(" "));
    let status = Command::new(cmd)
        .args(args)
        .status()
        .map_err(|e| anyhow::anyhow!("failed to execute {cmd}: {e}"))?;

    if !status.success() {
        bail!("{}", contract_broken_message(contract));
    }
    Ok(())
}

/// Formatting, clippy and policy gates shared by ci-fast and ci-full.
fn static_gates() -> Result<()> {
    run_contract("code formatting", "cargo", &["fmt", "--check"])?;

    // Note: we do not pass `-D warnings` globally. Deny-level lints in
    // `[workspace.lints]` already block at compile time. Warn-level lints
    // are intentionally staged while panic-family debt is being baselined;
    // the blocking gate is the policy stack below.
    run_contract("lint warnings", "cargo", &["clippy", "--workspace"])?;

    let root = crate::policy::workspace_root()?;
    if let Err(e) = crate::policy::check_lint_policy(&root) {
        bail!("{}", contract_broken_message(&format!("lint policy: {e}")));
    }
    if let Err(e) = crate::policy::check_no_panic_family(&root) {
        bail!(
            "{}",
            contract_broken_message(&format!("no-panic policy: {e}"))
        );
    }
    if let Err(e) = crate::policy::check_file_policy(&root) {
        bail!("{}", contract_broken_message(&format!("file policy: {e}")));
    }
    Ok(())
}

/// ci-fast: fmt + clippy + policy gates + test (with nextest fallback)
pub fn ci_fast() -> Result<()> {
    println!("=== ci-fast ===\n");

    static_gates()?;

    // Detect cargo-nextest and use it if available, fall back to cargo test.
    // `--exclude xtask`: the test build recompiles the workspace, and on
    // Windows the linker cannot overwrite `xtask.exe` while it is still
    // executing this very command (the parent holds the image lock). Excluding
    // xtask avoids the self-overwrite without losing meaningful coverage —
    // xtask's tests are policy/tooling checks, not domain logic.
    if has_tool("cargo-nextest") {
        run_contract(
            "test suite",
            "cargo",
            &["nextest", "run", "--workspace", "--exclude", "xtask"],
        )?;
    } else {
        run_contract(
            "test suite",
            "cargo",
            &["test", "--workspace", "--exclude", "xtask"],
        )?;
    }

    println!("\n=== ci-fast passed ===");
    Ok(())
}

/// Cargo invocations that together run every workspace test exactly once.
///
/// `cargo insta test` is the workspace runner, so it both executes the suite
/// and detects changed snapshots. On Windows the running `xtask.exe` cannot be
/// overwritten (see `ci_fast`), so xtask's own tests, which hold no snapshots,
/// build in a separate target directory.
pub fn full_test_commands(windows: bool) -> Vec<Vec<&'static str>> {
    let mut workspace = vec!["insta", "test", "--workspace"];
    if !windows {
        return vec![workspace];
    }
    workspace.extend(["--exclude", "xtask"]);
    vec![
        workspace,
        vec![
            "test",
            "-p",
            "xtask",
            "--target-dir",
            "target/xtask-self-test",
        ],
    ]
}

/// Arguments for `cargo mutants`.
///
/// cargo-mutants does not discover a root-level `mutants.toml`, so the
/// configured surface is passed explicitly. A single-crate run is already
/// scoped by `-p`; applying the configured globs too would silently select
/// nothing for a crate outside them.
pub fn mutants_args<'a>(config: &'a str, crate_name: Option<&'a str>) -> Vec<&'a str> {
    let scope = match crate_name {
        Some(name) => ["-p", name],
        None => ["--config", config],
    };
    let mut args = vec!["mutants"];
    args.extend(scope);
    args.extend(["--", "--lib"]);
    args
}

/// ci-full: static gates + full test suite with snapshot check + schema check
pub fn ci_full() -> Result<()> {
    println!("=== ci-full ===\n");

    static_gates()?;

    for args in full_test_commands(cfg!(windows)) {
        if let Err(e) = run_contract("test suite", "cargo", &args) {
            if args.contains(&"insta") {
                eprintln!(
                    "if a snapshot changed:\n{}",
                    golden_failure_message("snapshot test changed")
                );
            }
            return Err(e);
        }
    }

    // Schema drift check
    println!("\n=> schema check");
    if let Err(e) = crate::schema::check_schema() {
        let msg = format!("{e}");
        if msg.contains("schema drift detected") {
            eprintln!("{}", schema_drift_message());
        }
        bail!(e);
    }

    // Scenario atlas check
    println!("\n=> check-scenarios");
    check_scenarios()?;

    println!("\n=== ci-full passed ===");
    Ok(())
}

/// Verify the scenario atlas is consistent with workspace test functions.
pub fn check_scenarios() -> Result<()> {
    let root = crate::scaffold::workspace_root()?;
    let workspace_tests = crate::scenarios::scan_workspace_tests(&root)?;
    let index_entries = crate::scenarios::read_scenario_index(&root);
    let result = crate::scenarios::check_consistency(&workspace_tests, &index_entries);

    if !result.missing_from_index.is_empty() {
        let files = result
            .missing_from_index
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!("{}", missing_scenario_message(&files));
    }

    if !result.stale_in_index.is_empty() {
        let stale = result
            .stale_in_index
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!(
            "contract broken: scenario atlas\n  stale entries for: {stale}\n  see: TESTING.md#scenario-atlas"
        );
    }

    if !result.is_ok() {
        bail!("contract broken: scenario atlas");
    }

    Ok(())
}
