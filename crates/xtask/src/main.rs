use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

use xtask::ci;
use xtask::policy;
use xtask::ripr_verification;
use xtask::scaffold;
use xtask::schema;
use xtask::smoke;
use xtask::tools;

#[derive(Parser)]
#[command(name = "xtask", about = "faultline repo operations")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run fmt + clippy + test (fast CI tier)
    CiFast,
    /// Run ci-fast + golden + schema-check (full CI tier)
    CiFull,
    /// Build CLI and run against fixture repo
    Smoke,
    /// Run and update golden/snapshot tests
    Golden,
    /// Run cargo-mutants on configured surfaces
    Mutants {
        /// Target a specific crate (e.g., faultline-localization)
        #[arg(long = "crate")]
        crate_name: Option<String>,
    },
    /// Run fuzz targets (default 60s, --duration to override)
    Fuzz {
        #[arg(long, default_value_t = 60)]
        duration: u64,
    },
    /// Build docs and check links
    DocsCheck,
    /// Run cargo-deny + cargo-audit + cargo-semver-checks
    ReleaseCheck {
        /// Compare an initial unpublished release with this source revision.
        #[arg(long)]
        baseline_rev: Option<String>,
    },
    /// Run only the public API compatibility checks (pre-merge release gate)
    ReleaseCompat {
        /// Compare an initial unpublished release with this source revision.
        #[arg(long)]
        baseline_rev: Option<String>,
    },
    /// Generate boilerplate for new repo artifacts
    Scaffold {
        #[command(subcommand)]
        kind: ScaffoldKind,
    },
    /// Regenerate schemas/analysis-report.schema.json from Rust types
    GenerateSchema,
    /// Verify scenario atlas entries match actual workspace tests
    CheckScenarios,
    /// Export Markdown dossier from a report directory
    ExportMarkdown {
        /// Path to the run directory containing analysis.json
        #[arg(long)]
        run_dir: PathBuf,
        /// Write output to a file instead of stdout
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Export SARIF from a report directory
    ExportSarif {
        /// Path to the run directory containing analysis.json
        #[arg(long)]
        run_dir: PathBuf,
        /// Write output to a file instead of stdout
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Export JUnit XML from a report directory
    ExportJunit {
        /// Path to the run directory containing analysis.json
        #[arg(long)]
        run_dir: PathBuf,
        /// Write output to a file instead of stdout
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Verify clippy/rustc lint policy across the workspace
    CheckLintPolicy,
    /// Verify panic-family findings against policy/no-panic-allowlist.toml
    CheckNoPanicFamily,
    /// Verify non-Rust files against policy/non-rust-allowlist.toml
    CheckFilePolicy,
    /// Run every policy gate and write a roll-up report
    PolicyReport,
    /// Regenerate repo-scoped RIPR public badge endpoints
    Badges {
        /// Check committed badges against generated output
        #[arg(long)]
        check: bool,
    },
    /// Generate diff-scoped RIPR PR evidence under target/ripr/pr/
    RiprPr {
        #[arg(long, default_value = ".")]
        root: String,
        #[arg(long, default_value = "origin/main")]
        base: String,
        #[arg(long, default_value = "HEAD")]
        head: String,
        #[arg(long)]
        check: bool,
    },
    /// Generate diff-scoped RIPR review guidance under target/ripr/review/
    RiprReviewComments {
        #[arg(long, default_value = ".")]
        root: String,
        #[arg(long, default_value = "origin/main")]
        base: String,
        #[arg(long, default_value = "HEAD")]
        head: String,
        #[arg(long)]
        check: bool,
    },
    /// Generate the stable PR evidence summary from target/ripr artifacts
    RiprPrSummary {
        #[arg(long)]
        check: bool,
    },
    /// Emit non-blocking GitHub warning annotations from review comments[]
    RiprAnnotations {
        #[arg(long, default_value = "target/ripr/review/comments.json")]
        comments: String,
        #[arg(long, default_value = "target/ripr/review/annotations.txt")]
        out: String,
        #[arg(long)]
        check: bool,
    },
    /// Route mutation cost from PR evidence and labels without running mutation
    ImpactedEvidence {
        #[arg(long, default_value = "target/ripr/pr/repo-exposure.json")]
        pr_evidence: String,
        #[arg(long)]
        label: Vec<String>,
        #[arg(long)]
        labels: Option<String>,
        #[arg(long)]
        check: bool,
    },
    /// Panic-family allowlist tooling
    NoPanic {
        #[command(subcommand)]
        action: NoPanicAction,
    },
}

#[derive(Subcommand)]
enum NoPanicAction {
    /// Emit a proposed allowlist TOML for review (does not mutate policy/)
    Propose,
    /// Emit a per-(file, family) baseline TOML for review
    Baseline,
}

#[derive(Subcommand)]
enum ScaffoldKind {
    /// Create a new crate under crates/
    Crate {
        name: String,
        #[arg(long)]
        tier: String,
    },
    /// Create a new ADR under docs/adr/
    Adr { title: String },
    /// Create a new test scenario stub
    Scenario {
        name: String,
        #[arg(long = "crate")]
        crate_name: String,
    },
    /// Create a new doc page in the mdBook site
    Doc {
        title: String,
        #[arg(long)]
        section: String,
    },
}

fn run_cmd(contract: &str, cmd: &str, args: &[&str]) -> Result<()> {
    println!("=> {cmd} {}", args.join(" "));
    let status = std::process::Command::new(cmd)
        .args(args)
        .status()
        .map_err(|e| anyhow::anyhow!("failed to execute {cmd}: {e}"))?;
    if !status.success() {
        anyhow::bail!("contract broken: {contract}");
    }
    Ok(())
}

fn run_semver_checks(baseline_rev: Option<&str>) -> Result<()> {
    let mut semver_args = vec![
        "semver-checks",
        "-p",
        "faultline-types",
        "-p",
        "faultline-codes",
        "-p",
        "faultline-ports",
    ];
    if let Some(revision) = baseline_rev {
        // The prototype version was never fully published. Require unchanged
        // public APIs instead of inferring compatibility from that version.
        semver_args.extend(["--baseline-rev", revision, "--release-type", "patch"]);
    }
    run_cmd("semver compatibility", "cargo", &semver_args)
}

/// Load an `AnalysisReport` from a run directory or file path using the shared loader.
///
/// Uses `faultline_loader::locate_and_load_report()` which implements deterministic
/// precedence: `report.json` > `analysis.json` when given a directory.
/// Diagnostics are printed to stderr to avoid corrupting stdout output streams.
fn load_report(run_dir: &std::path::Path) -> Result<faultline_types::AnalysisReport> {
    let located =
        faultline_loader::locate_and_load_report(run_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    for diag in &located.diagnostics {
        eprintln!("[xtask] {diag}");
    }
    Ok(located.report)
}

/// Write content to a file or stdout.
fn write_output(content: &str, output: Option<&std::path::Path>) -> Result<()> {
    match output {
        Some(path) => {
            std::fs::write(path, content)
                .map_err(|e| anyhow::anyhow!("failed to write {}: {e}", path.display()))?;
            println!("wrote {}", path.display());
        }
        None => {
            print!("{content}");
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::CiFast => ci::ci_fast()?,
        Command::CiFull => ci::ci_full()?,

        Command::Smoke => smoke::run_smoke()?,

        Command::Golden => {
            tools::ensure_tool("cargo-insta", "cargo install cargo-insta");
            println!("=== golden ===\n");
            run_cmd(
                "golden snapshot update",
                "cargo",
                // The running xtask.exe cannot be overwritten on Windows, and
                // xtask has no snapshots.
                &[
                    "insta",
                    "test",
                    "--review",
                    "--workspace",
                    "--exclude",
                    "xtask",
                ],
            )?;
            println!("\n=== golden passed ===");
        }

        Command::Mutants { crate_name } => {
            tools::ensure_tool("cargo-mutants", "cargo install cargo-mutants");
            println!("=== mutants ===\n");
            let config = scaffold::workspace_root()?.join("mutants.toml");
            let config = config
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("non-UTF-8 path: {}", config.display()))?;
            run_cmd(
                "mutation testing",
                "cargo",
                &ci::mutants_args(config, crate_name.as_deref()),
            )?;
            println!("\n=== mutants passed ===");
        }

        Command::Fuzz { duration } => {
            tools::ensure_tool("cargo-fuzz", "cargo install cargo-fuzz");
            println!("=== fuzz (duration: {duration}s) ===\n");
            let dur = format!("{duration}");
            run_cmd(
                "fuzz testing",
                "cargo",
                &[
                    "fuzz",
                    "run",
                    "fuzz_analysis_report",
                    "--",
                    &format!("-max_total_time={dur}"),
                ],
            )?;
            println!("\n=== fuzz passed ===");
        }

        Command::DocsCheck => {
            println!("=== docs-check ===\n");

            let root = xtask::scaffold::workspace_root()?;

            // Step 1: Build mdBook (if mdbook is available) under target/ so
            // verification never dirties the checkout.
            if tools::has_tool("mdbook") {
                xtask::docs_check::build_book(&root)?;
            } else {
                println!("  mdbook not found, skipping book build");
            }

            // Step 2: Real link checking across all Markdown files
            println!("\n=> link check");
            xtask::docs_check::check_links(&root)?;

            println!("\n=== docs-check passed ===");
        }

        Command::ReleaseCheck { baseline_rev } => {
            tools::ensure_tool("cargo-deny", "cargo install cargo-deny");
            tools::ensure_tool("cargo-audit", "cargo install cargo-audit");
            tools::ensure_tool("cargo-semver-checks", "cargo install cargo-semver-checks");

            println!("=== release-check ===\n");
            run_cmd("supply-chain policy", "cargo", &["deny", "check"])?;
            run_cmd("security audit", "cargo", &["audit"])?;
            run_semver_checks(baseline_rev.as_deref())?;
            println!("\n=== release-check passed ===");
        }

        Command::ReleaseCompat { baseline_rev } => {
            tools::ensure_tool("cargo-semver-checks", "cargo install cargo-semver-checks");
            println!("=== release-compat ===\n");
            run_semver_checks(baseline_rev.as_deref())?;
            println!("\n=== release-compat passed ===");
        }

        Command::Scaffold { kind } => {
            let root = scaffold::workspace_root()?;
            match kind {
                ScaffoldKind::Crate { name, tier } => {
                    scaffold::scaffold_crate(&root, &name, &tier)?
                }
                ScaffoldKind::Adr { title } => scaffold::scaffold_adr(&root, &title)?,
                ScaffoldKind::Scenario { name, crate_name } => {
                    scaffold::scaffold_scenario(&root, &name, &crate_name)?
                }
                ScaffoldKind::Doc { title, section } => {
                    scaffold::scaffold_doc(&root, &title, &section)?
                }
            }
        }

        Command::GenerateSchema => schema::generate_schema()?,

        Command::CheckScenarios => {
            println!("=== check-scenarios ===\n");
            ci::check_scenarios()?;
            println!("\n=== check-scenarios passed ===");
        }

        Command::ExportMarkdown { run_dir, output } => {
            let report = load_report(&run_dir)?;
            #[cfg(feature = "export-adapters")]
            {
                let md = faultline_render::render_markdown(
                    &report,
                    &faultline_types::RedactionPolicy::default_safe(),
                );
                write_output(&md, output.as_deref())?;
            }
            #[cfg(not(feature = "export-adapters"))]
            {
                let _ = report;
                let _ = output;
                anyhow::bail!("export-markdown requires the `export-adapters` feature");
            }
        }

        Command::ExportSarif { run_dir, output } => {
            let report = load_report(&run_dir)?;
            #[cfg(feature = "export-adapters")]
            {
                let sarif = faultline_sarif::to_sarif(
                    &report,
                    &faultline_types::RedactionPolicy::default_safe(),
                )
                .map_err(|e| anyhow::anyhow!("SARIF serialization failed: {e}"))?;
                write_output(&sarif, output.as_deref())?;
            }
            #[cfg(not(feature = "export-adapters"))]
            {
                let _ = report;
                let _ = output;
                anyhow::bail!("export-sarif requires the `export-adapters` feature");
            }
        }

        Command::CheckLintPolicy => {
            let root = policy::workspace_root()?;
            policy::check_lint_policy(&root)?;
        }

        Command::CheckNoPanicFamily => {
            let root = policy::workspace_root()?;
            policy::check_no_panic_family(&root)?;
        }

        Command::CheckFilePolicy => {
            let root = policy::workspace_root()?;
            policy::check_file_policy(&root)?;
        }

        Command::PolicyReport => {
            let root = policy::workspace_root()?;
            policy::check_all(&root)?;
        }

        Command::Badges { check } => {
            ripr_verification::badges(check).map_err(anyhow::Error::msg)?
        }

        Command::RiprPr {
            root,
            base,
            head,
            check,
        } => ripr_verification::ripr_pr(&ripr_revision_args(root, base, head, check))
            .map_err(anyhow::Error::msg)?,

        Command::RiprReviewComments {
            root,
            base,
            head,
            check,
        } => ripr_verification::ripr_review_comments(&ripr_revision_args(root, base, head, check))
            .map_err(anyhow::Error::msg)?,

        Command::RiprPrSummary { check } => {
            let args = check_args(check);
            ripr_verification::ripr_pr_summary(&args).map_err(anyhow::Error::msg)?
        }

        Command::RiprAnnotations {
            comments,
            out,
            check,
        } => ripr_verification::ripr_annotations(&ripr_annotation_args(comments, out, check))
            .map_err(anyhow::Error::msg)?,

        Command::ImpactedEvidence {
            pr_evidence,
            label,
            labels,
            check,
        } => ripr_verification::impacted_evidence(&impacted_evidence_args(
            pr_evidence,
            label,
            labels,
            check,
        ))
        .map_err(anyhow::Error::msg)?,

        Command::NoPanic { action } => match action {
            NoPanicAction::Propose => {
                let root = policy::workspace_root()?;
                policy::no_panic_propose(&root)?;
            }
            NoPanicAction::Baseline => {
                let root = policy::workspace_root()?;
                policy::no_panic_baseline(&root)?;
            }
        },

        Command::ExportJunit { run_dir, output } => {
            let report = load_report(&run_dir)?;
            #[cfg(feature = "export-adapters")]
            {
                let junit = faultline_junit::to_junit_xml(
                    &report,
                    &faultline_types::RedactionPolicy::default_safe(),
                )
                .map_err(|e| anyhow::anyhow!("{e}"))?;
                write_output(&junit, output.as_deref())?;
            }
            #[cfg(not(feature = "export-adapters"))]
            {
                let _ = report;
                let _ = output;
                anyhow::bail!("export-junit requires the `export-adapters` feature");
            }
        }
    }

    Ok(())
}

fn ripr_revision_args(root: String, base: String, head: String, check: bool) -> Vec<String> {
    let mut args = vec![
        "--root".to_string(),
        root,
        "--base".to_string(),
        base,
        "--head".to_string(),
        head,
    ];
    if check {
        args.push("--check".to_string());
    }
    args
}

fn check_args(check: bool) -> Vec<String> {
    if check {
        vec!["--check".to_string()]
    } else {
        Vec::new()
    }
}

fn ripr_annotation_args(comments: String, out: String, check: bool) -> Vec<String> {
    let mut args = vec!["--comments".to_string(), comments, "--out".to_string(), out];
    if check {
        args.push("--check".to_string());
    }
    args
}

fn impacted_evidence_args(
    pr_evidence: String,
    label: Vec<String>,
    labels: Option<String>,
    check: bool,
) -> Vec<String> {
    let mut args = vec!["--pr-evidence".to_string(), pr_evidence];
    for value in label {
        args.push("--label".to_string());
        args.push(value);
    }
    if let Some(value) = labels {
        args.push("--labels".to_string());
        args.push(value);
    }
    if check {
        args.push("--check".to_string());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use clap::CommandFactory;

    // Feature: repo-operating-system, Property 43: Xtask Help Completeness
    // **Validates: Requirements 5.2, 5.5, 10.1**

    #[test]
    fn xtask_help_lists_all_subcommands() -> Result<()> {
        let mut cmd = Cli::command();
        let mut buf = Vec::new();
        cmd.write_long_help(&mut buf).context("write xtask help")?;
        let help = String::from_utf8(buf).context("help output must be UTF-8")?;

        let expected_subcommands = [
            "ci-fast",
            "ci-full",
            "smoke",
            "golden",
            "mutants",
            "fuzz",
            "docs-check",
            "release-check",
            "scaffold",
            "generate-schema",
            "check-scenarios",
            "export-markdown",
            "export-sarif",
            "export-junit",
            "check-lint-policy",
            "check-no-panic-family",
            "check-file-policy",
            "policy-report",
            "badges",
            "ripr-pr",
            "ripr-review-comments",
            "ripr-pr-summary",
            "ripr-annotations",
            "impacted-evidence",
            "no-panic",
        ];

        for name in &expected_subcommands {
            assert!(
                help.contains(name),
                "xtask --help missing subcommand: {name}\n--- help output ---\n{help}"
            );
        }
        Ok(())
    }

    #[test]
    fn documented_crate_flag_is_accepted() -> Result<()> {
        let cli = Cli::try_parse_from(["xtask", "mutants", "--crate", "faultline-app"])?;
        anyhow::ensure!(matches!(
            cli.command,
            Command::Mutants { crate_name: Some(name) } if name == "faultline-app"
        ));
        let cli = Cli::try_parse_from([
            "xtask",
            "scaffold",
            "scenario",
            "foo",
            "--crate",
            "faultline-app",
        ])?;
        anyhow::ensure!(matches!(
            cli.command,
            Command::Scaffold { kind: ScaffoldKind::Scenario { crate_name, .. } }
                if crate_name == "faultline-app"
        ));
        Ok(())
    }

    #[test]
    fn scaffold_help_lists_all_kinds() -> Result<()> {
        let cmd = Cli::command();
        let scaffold_cmd = cmd
            .get_subcommands()
            .find(|c| c.get_name() == "scaffold")
            .context("scaffold subcommand not found")?;

        let mut buf = Vec::new();
        scaffold_cmd
            .clone()
            .write_long_help(&mut buf)
            .context("write scaffold help")?;
        let help = String::from_utf8(buf).context("help output must be UTF-8")?;

        let expected_kinds = ["crate", "adr", "scenario", "doc"];

        for kind in &expected_kinds {
            assert!(
                help.contains(kind),
                "scaffold --help missing kind: {kind}\n--- help output ---\n{help}"
            );
        }
        Ok(())
    }
}
