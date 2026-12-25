use clap::{Parser, Subcommand};
use faultline_app::{FaultlineApp, LocalizeOptions};
use faultline_codes::{ObservationClass, OperatorCode, ProbeKind};
use faultline_git::GitAdapter;
use faultline_probe_exec::ExecProbeAdapter;
use faultline_queue::{
    QUEUE_REPORT_SCHEMA_VERSION, QueueController, QueueDiagnosisRequest, RecoveryOutcome,
    RecoveryPlan, RecoveryPlanDecision, RecoveryReport, RecoveryVerification,
    RecoveryVerificationArtifact, ReproductionAssessment, propose_recovery,
};
use faultline_render::ReportRenderer;
use faultline_store::FileRunStore;
use faultline_types::{
    AnalysisRequest, FaultlineError, FlakePolicy, HistoryMode, LocalizationOutcome,
    MonotonicityCheck, ProbeSpec, RedactionPolicy, RevisionSpec, RunComparison, SearchPolicy,
    ShellKind, scrub_secrets,
};
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
mod interrupt;

#[derive(Debug, Parser)]
#[command(name = "faultline-rs")]
#[command(version)]
#[command(about = "Local-first regression localization for Git repos")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    #[arg(long, default_value = ".")]
    repo: PathBuf,

    #[arg(long)]
    good: Option<String>,

    #[arg(long)]
    bad: Option<String>,

    #[arg(long, default_value_t = false)]
    first_parent: bool,

    #[arg(long)]
    cmd: Option<String>,

    #[arg(long)]
    program: Option<String>,

    #[arg(long = "arg", allow_hyphen_values = true)]
    args: Vec<String>,

    #[arg(long, default_value = "custom")]
    kind: String,

    #[arg(long, default_value_t = 300)]
    timeout_seconds: u64,

    #[arg(long, default_value = "faultline-report")]
    output_dir: PathBuf,

    #[arg(long, default_value_t = 64)]
    max_probes: usize,

    /// Alias for `--monotonicity sample` (at most 8 extra probes). Off by
    /// default so a plain boundary search stays cheap. Conflicts with an
    /// explicit `--monotonicity`.
    #[arg(long, default_value_t = false)]
    verify_monotonicity: bool,

    /// Non-monotonic verification mode: off (default), sample (8 probes),
    /// sample:N (at most N probes), or exhaustive (probe every unobserved
    /// revision). Finding a contradiction reports an explicit non-monotonic
    /// window; sampling without one does not prove its absence.
    #[arg(long, value_parser = parse_monotonicity)]
    monotonicity: Option<MonotonicityCheck>,

    /// Explicit resume from cached observations (default behavior)
    #[arg(long, default_value_t = false)]
    resume: bool,

    /// Discard cached observations and re-probe
    #[arg(long, default_value_t = false)]
    force: bool,

    /// Delete entire run directory and start from scratch
    #[arg(long, default_value_t = false)]
    fresh: bool,

    /// Skip HTML report generation
    #[arg(long, default_value_t = false)]
    no_render: bool,

    /// Shell to use for --cmd predicates (sh, cmd, powershell)
    #[arg(long)]
    shell: Option<String>,

    /// Environment variable injection (KEY=VALUE), repeatable
    #[arg(long = "env")]
    envs: Vec<String>,

    /// Number of probe retries for flake detection (0 = no retries)
    #[arg(long, default_value_t = 0)]
    retries: u32,

    /// Minimum proportion of consistent results to classify as stable (0.0–1.0)
    #[arg(long, default_value_t = 1.0)]
    stability_threshold: f64,

    /// Also write a Markdown dossier alongside HTML/JSON
    #[arg(long, default_value_t = false)]
    markdown: bool,

    /// Include raw environment variable values in shareable artifacts
    /// (UNSAFE: may leak secrets)
    #[arg(long, default_value_t = false)]
    unsafe_include_env: bool,

    /// Include raw stdout/stderr output without secret scrubbing
    /// (UNSAFE: may leak tokens)
    #[arg(long, default_value_t = false)]
    unsafe_include_output: bool,
}

#[derive(Debug, Clone, clap::ValueEnum)]
enum BundleFormat {
    Dir,
    #[value(name = "tar-gz")]
    TarGz,
}

impl std::fmt::Display for BundleFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BundleFormat::Dir => write!(f, "dir"),
            BundleFormat::TarGz => write!(f, "tar-gz"),
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Extract a reproduction capsule from a completed run
    Reproduce {
        /// Path to the run directory containing report.json
        #[arg(long)]
        run_dir: PathBuf,

        /// Target commit SHA (defaults to boundary commits)
        #[arg(long)]
        commit: Option<String>,

        /// Emit shell script to stdout instead of summary
        #[arg(long, default_value_t = false)]
        shell: bool,
    },
    /// Compare two analysis runs side-by-side
    DiffRuns {
        /// Path to the left (baseline) report JSON file
        #[arg(long)]
        left: PathBuf,

        /// Path to the right (new) report JSON file
        #[arg(long)]
        right: PathBuf,

        /// Emit JSON output instead of human-readable summary
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Export a Markdown dossier from a completed run
    ExportMarkdown {
        /// Path to the run directory containing report.json
        #[arg(long)]
        run_dir: PathBuf,
    },
    /// Explain the layout of a completed run directory
    InspectRun {
        /// Path to the run directory
        #[arg(long)]
        run_dir: PathBuf,

        /// Emit JSON output instead of human-readable text
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Package shareable artifacts from a run into a directory or archive
    Bundle {
        /// Path to a run directory, report.json, or analysis.json
        #[arg(long)]
        source: PathBuf,

        /// Output destination (directory or .tar.gz path)
        #[arg(long)]
        output: PathBuf,

        /// Include SARIF output in the bundle
        #[arg(long, default_value_t = false)]
        include_sarif: bool,

        /// Include JUnit XML output in the bundle
        #[arg(long, default_value_t = false)]
        include_junit: bool,

        /// Output format
        #[arg(long, default_value_t = BundleFormat::Dir, value_enum)]
        format: BundleFormat,
    },
    /// Diagnose a merge-queue failure from a versioned JSON manifest
    Queue {
        #[command(subcommand)]
        command: QueueCommands,
    },
}

#[derive(Debug, Subcommand)]
enum QueueCommands {
    /// Investigate a failed queue manifest and write a recovery report
    Diagnose {
        /// Queue diagnosis manifest JSON (schema_version, base, entries, checks)
        #[arg(long)]
        manifest: PathBuf,

        /// Output path for the machine-readable RecoveryReport JSON
        #[arg(long)]
        output: PathBuf,
    },
    /// Verify a previously proposed recovery plan against the current queue
    Verify {
        /// Queue diagnosis manifest JSON
        #[arg(long)]
        manifest: PathBuf,

        /// RecoveryPlan JSON or a RecoveryReport JSON containing a plan
        #[arg(long)]
        plan: PathBuf,

        /// Output path for the machine-readable verification artifact JSON
        #[arg(long)]
        output: PathBuf,
    },
}

/// Map an error to the documented operator exit code: invalid input
/// (bad flags, invalid boundaries) is 4, everything else is 2. Only
/// domain InvalidInput/InvalidBoundary errors count as bad input; a
/// plain io error from execution stays an execution error even when
/// its kind happens to be InvalidInput.
fn operator_code_for_error(err: &(dyn std::error::Error + 'static)) -> OperatorCode {
    let faultline_invalid = err.downcast_ref::<FaultlineError>().is_some_and(|e| {
        matches!(
            e,
            FaultlineError::InvalidInput(_) | FaultlineError::InvalidBoundary(_)
        )
    });
    if faultline_invalid {
        OperatorCode::InvalidInput
    } else {
        OperatorCode::ExecutionError
    }
}

fn main() {
    match try_main() {
        Ok(code) => {
            std::process::exit(code);
        }
        Err(err) => {
            // InvalidBoundary errors already have detailed output from try_main;
            // other errors get a generic prefix
            let already_reported = err
                .downcast_ref::<FaultlineError>()
                .is_some_and(|e| matches!(e, FaultlineError::InvalidBoundary(_)));
            if !already_reported {
                eprintln!("faultline-rs: {err}");
            }
            std::process::exit(exit_code_for_operator_code(operator_code_for_error(&*err)));
        }
    }
}

fn outcome_to_operator_code(outcome: &LocalizationOutcome) -> OperatorCode {
    match outcome {
        LocalizationOutcome::FirstBad { .. } => OperatorCode::Success,
        LocalizationOutcome::SuspectWindow { .. } => OperatorCode::SuspectWindow,
        LocalizationOutcome::Inconclusive { .. } => OperatorCode::Inconclusive,
    }
}

fn exit_code_for_operator_code(code: OperatorCode) -> i32 {
    match code {
        OperatorCode::Success => 0,
        OperatorCode::SuspectWindow => 1,
        OperatorCode::ExecutionError => 2,
        OperatorCode::Inconclusive => 3,
        OperatorCode::InvalidInput => 4,
    }
}

#[derive(Debug)]
enum ProbeCommand {
    Shell(String),
    Exec(String),
}

fn select_probe_command(
    cmd: Option<String>,
    program: Option<String>,
) -> std::result::Result<ProbeCommand, FaultlineError> {
    match (cmd, program) {
        (Some(script), None) => Ok(ProbeCommand::Shell(script)),
        (None, Some(program)) => Ok(ProbeCommand::Exec(program)),
        (Some(_), Some(_)) => Err(FaultlineError::InvalidInput(
            "only one of --cmd or --program is allowed".to_string(),
        )),
        (None, None) => Err(FaultlineError::InvalidInput(
            "one of --cmd or --program is required".to_string(),
        )),
    }
}

fn validate_run_mode(
    resume: bool,
    force: bool,
    fresh: bool,
) -> std::result::Result<(), FaultlineError> {
    if resume && force {
        return Err(FaultlineError::InvalidInput(
            "--resume and --force are mutually exclusive".to_string(),
        ));
    }
    if resume && fresh {
        return Err(FaultlineError::InvalidInput(
            "--resume and --fresh are mutually exclusive".to_string(),
        ));
    }
    if force && fresh {
        return Err(FaultlineError::InvalidInput(
            "--force and --fresh are mutually exclusive".to_string(),
        ));
    }
    Ok(())
}

fn parse_env_vars(envs: &[String]) -> std::result::Result<Vec<(String, String)>, FaultlineError> {
    let mut pairs = Vec::with_capacity(envs.len());
    for entry in envs {
        let (key, value) = entry.split_once('=').ok_or_else(|| {
            FaultlineError::InvalidInput(format!(
                "invalid --env value '{entry}': expected KEY=VALUE format"
            ))
        })?;
        pairs.push((key.to_owned(), value.to_owned()));
    }
    Ok(pairs)
}

fn parse_shell(shell: Option<&str>) -> std::result::Result<ShellKind, FaultlineError> {
    match shell {
        None => Ok(ShellKind::Default),
        Some("sh") => Ok(ShellKind::PosixSh),
        Some("cmd") => Ok(ShellKind::Cmd),
        Some("powershell") => Ok(ShellKind::PowerShell),
        Some(s) => Err(FaultlineError::InvalidInput(format!(
            "invalid --shell '{s}': expected one of sh, cmd, powershell"
        ))),
    }
}

fn parse_monotonicity(value: &str) -> std::result::Result<MonotonicityCheck, String> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("off") {
        return Ok(MonotonicityCheck::Off);
    }
    if trimmed.eq_ignore_ascii_case("sample") {
        return Ok(MonotonicityCheck::Sample(8));
    }
    if trimmed.eq_ignore_ascii_case("exhaustive") {
        return Ok(MonotonicityCheck::Exhaustive);
    }
    if let Some(limit) = trimmed.strip_prefix("sample:").or_else(|| {
        trimmed
            .strip_prefix("sample(")
            .and_then(|rest| rest.strip_suffix(')'))
    }) {
        let parsed: u32 = limit.parse().map_err(|_| {
            format!("invalid --monotonicity '{value}': sample count must be a positive integer")
        })?;
        if parsed == 0 {
            return Err("invalid --monotonicity: sample count must be at least 1".to_string());
        }
        return Ok(MonotonicityCheck::Sample(parsed));
    }
    Err(format!(
        "invalid --monotonicity '{value}': expected off, sample, sample:<n>, or exhaustive"
    ))
}

pub(crate) const MAX_RETRIES: u32 = faultline_types::MAX_PROBE_RETRIES;
pub(crate) const MAX_TIMEOUT_SECONDS: u64 = faultline_types::MAX_PROBE_TIMEOUT_SECONDS;

/// Bound the probe-driving flags so a typo cannot start an effectively
/// unbounded run or abort on a huge retry allocation.
fn validate_probe_bounds(
    timeout_seconds: u64,
    max_probes: usize,
    retries: u32,
) -> std::result::Result<(), FaultlineError> {
    if timeout_seconds == 0 || timeout_seconds > MAX_TIMEOUT_SECONDS {
        return Err(FaultlineError::InvalidInput(format!(
            "invalid --timeout-seconds '{timeout_seconds}': must be between 1 and {MAX_TIMEOUT_SECONDS}"
        )));
    }
    if max_probes == 0 {
        return Err(FaultlineError::InvalidInput(
            "invalid --max-probes '0': must be at least 1".to_string(),
        ));
    }
    if retries > MAX_RETRIES {
        return Err(FaultlineError::InvalidInput(format!(
            "invalid --retries '{retries}': must be at most {MAX_RETRIES}"
        )));
    }
    Ok(())
}

fn validate_stability_threshold(value: f64) -> std::result::Result<(), FaultlineError> {
    if !(0.0..=1.0).contains(&value) {
        return Err(FaultlineError::InvalidInput(format!(
            "invalid --stability-threshold '{}': must be between 0.0 and 1.0",
            value
        )));
    }
    Ok(())
}

fn try_main() -> Result<i32, Box<dyn std::error::Error>> {
    // Parse errors are bad invocations (exit 4), not execution failures;
    // help and version are successful exits (0).
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            use clap::error::ErrorKind;
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                let _ = err.print();
                return Ok(0);
            }
            // clap prints argument errors to stderr itself.
            let _ = err.print();
            return Ok(exit_code_for_operator_code(OperatorCode::InvalidInput));
        }
    };

    // Construct redaction policy from CLI flags
    let policy = RedactionPolicy {
        redact_env: !cli.unsafe_include_env,
        scrub_secrets: !cli.unsafe_include_output,
    };

    // Validate probe bounds before dispatch so top-level flags are
    // rejected even when a subcommand follows them.
    validate_probe_bounds(cli.timeout_seconds, cli.max_probes, cli.retries)?;

    // Dispatch subcommands
    if let Some(command) = cli.command {
        return match command {
            Commands::Reproduce {
                run_dir,
                commit,
                shell,
            } => run_reproduce(run_dir, commit, shell, &policy),
            Commands::DiffRuns { left, right, json } => run_diff_runs(left, right, json),
            Commands::ExportMarkdown { run_dir } => run_export_markdown(run_dir, &policy),
            Commands::InspectRun { run_dir, json } => run_inspect_run(run_dir, json),
            Commands::Bundle {
                source,
                output,
                include_sarif,
                include_junit,
                format,
            } => run_bundle(
                source,
                output,
                include_sarif,
                include_junit,
                format,
                &policy,
            ),
            Commands::Queue { command } => run_queue(cli.repo, command, &policy),
        };
    }

    // Default: localize flow (requires --good and --bad)
    let good = cli.good.ok_or_else(|| {
        FaultlineError::InvalidInput("--good is required for localization".into())
    })?;
    let bad = cli
        .bad
        .ok_or_else(|| FaultlineError::InvalidInput("--bad is required for localization".into()))?;

    let command = select_probe_command(cli.cmd, cli.program)?;
    validate_run_mode(cli.resume, cli.force, cli.fresh)?;
    let env_pairs = parse_env_vars(&cli.envs)?;
    let shell_kind = parse_shell(cli.shell.as_deref())?;
    validate_stability_threshold(cli.stability_threshold)?;

    let probe_kind = cli.kind.parse::<ProbeKind>().map_err(|_| {
        FaultlineError::InvalidInput(format!(
            "invalid --kind '{}': expected one of build, test, lint, perf-threshold, custom",
            cli.kind
        ))
    })?;

    let probe = match command {
        ProbeCommand::Shell(script) => ProbeSpec::Shell {
            kind: probe_kind,
            shell: shell_kind,
            script,
            env: env_pairs,
            timeout_seconds: cli.timeout_seconds,
        },
        ProbeCommand::Exec(program) => ProbeSpec::Exec {
            kind: probe_kind,
            program,
            args: cli.args,
            env: env_pairs,
            timeout_seconds: cli.timeout_seconds,
        },
    };

    let monotonicity = match (cli.verify_monotonicity, cli.monotonicity) {
        (true, Some(_)) => {
            return Err(FaultlineError::InvalidInput(
                "--verify-monotonicity conflicts with --monotonicity".to_string(),
            )
            .into());
        }
        (true, None) => MonotonicityCheck::Sample(8),
        (false, Some(mode)) => mode,
        (false, None) => MonotonicityCheck::Off,
    };

    let request = AnalysisRequest {
        repo_root: cli.repo.clone(),
        good: RevisionSpec(good),
        bad: RevisionSpec(bad),
        history_mode: if cli.first_parent {
            HistoryMode::FirstParent
        } else {
            HistoryMode::AncestryPath
        },
        probe,
        policy: SearchPolicy {
            max_probes: cli.max_probes,
            flake_policy: FlakePolicy {
                retries: cli.retries,
                stability_threshold: cli.stability_threshold,
            },
            monotonicity,
        },
    };

    let history_mode_label = if cli.first_parent {
        "first-parent"
    } else {
        "ancestry-path"
    };

    let git = GitAdapter::new(&cli.repo)?;
    let store = FileRunStore::new(cli.repo.join(".faultline").join("runs"))?;
    #[cfg(target_os = "linux")]
    let interrupt = interrupt::Interrupt::for_probe()?;
    #[cfg(target_os = "linux")]
    let probe =
        ExecProbeAdapter::with_cancellation(interrupt.as_ref().map(interrupt::Interrupt::flag));
    #[cfg(not(target_os = "linux"))]
    let probe = ExecProbeAdapter;
    let app = FaultlineApp::new(&git, &git, &probe, &store);
    let options = LocalizeOptions {
        force: cli.force,
        fresh: cli.fresh,
        no_render: cli.no_render,
    };
    let result = app.localize_with_options(request, options);
    #[cfg(target_os = "linux")]
    if let Some(code) = interrupt::finish(interrupt, &result) {
        return Ok(code);
    }
    let localized = match result {
        Ok(result) => result,
        Err(err) => {
            if let FaultlineError::InvalidBoundary(msg) = &err {
                eprintln!("faultline-rs: boundary validation failed");
                eprintln!("  {}", msg);
            }
            return Err(err.into());
        }
    };

    let renderer = ReportRenderer::new(&cli.output_dir);
    let rendered_html = if cli.no_render {
        renderer.render_json_only_with_policy(&localized.report, &policy)?;
        false
    } else if cli.markdown {
        renderer.render_with_markdown_and_policy(&localized.report, &policy)?;
        true
    } else {
        renderer.render_with_policy(&localized.report, &policy)?;
        true
    };

    let analysis_path = renderer.output_dir().join("analysis.json");
    let html_path = renderer.output_dir().join("index.html");
    let md_path = renderer.output_dir().join("dossier.md");

    println!("run-id       {}", localized.report.run_id);
    println!("observations {}", localized.report.observations.len());
    println!("output-dir   {}", renderer.output_dir().display());
    println!("artifacts    {}", analysis_path.display());
    if rendered_html {
        println!("             {}", html_path.display());
    }
    if rendered_html && cli.markdown {
        println!("             {}", md_path.display());
    }
    println!("history      {}", history_mode_label);
    println!("outcome      {}", format_outcome(&localized.report.outcome));
    let code = exit_code_for_operator_code(outcome_to_operator_code(&localized.report.outcome));
    Ok(code)
}

fn write_json<T: serde::Serialize>(
    path: &Path,
    value: &T,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut json = serde_json::to_string_pretty(value)
        .map_err(|err| FaultlineError::Serde(err.to_string()))?;
    json.push('\n');
    std::fs::write(path, json)?;
    Ok(())
}

fn load_queue_manifest(
    path: &Path,
    repo_override: &Path,
) -> Result<QueueDiagnosisRequest, Box<dyn std::error::Error>> {
    let raw = std::fs::read_to_string(path)?;
    let mut request: QueueDiagnosisRequest = serde_json::from_str(&raw).map_err(|err| {
        FaultlineError::InvalidInput(format!("invalid queue manifest {}: {err}", path.display()))
    })?;
    if repo_override != Path::new(".") {
        request.repo_root = repo_override.to_path_buf();
    }
    Ok(request)
}

/// Validate the recorded decision without comparing fields redacted for sharing.
/// A new verification still runs against the operator's current manifest.
fn consistent_outcome(report: &RecoveryReport) -> bool {
    let diagnosis = &report.diagnosis;
    if report.plan.decision == RecoveryPlanDecision::Proposed {
        let fidelity = &diagnosis.fidelity;
        let ReproductionAssessment::Reproduced { failing_checks, .. } = &diagnosis.reproduction
        else {
            return false;
        };
        if failing_checks.is_empty()
            || failing_checks
                .iter()
                .any(|id| !diagnosis.checks.iter().any(|check| &check.id == id))
            || fidelity.expected_tree.is_none()
            || fidelity.expected_tree != fidelity.reconstructed_tree
            || fidelity.expected_commit.is_none()
            || fidelity.reconstructed_commit.is_none()
        {
            return false;
        }
    }

    let checks_match = |checks: &[faultline_queue::VerifiedCheck]| {
        checks
            .first()
            .is_some_and(|head| checks.iter().all(|c| c.commit == head.commit))
            && checks
                .iter()
                .map(|c| &c.check_id)
                .eq(diagnosis.checks.iter().map(|c| &c.id))
    };
    match (&report.plan.decision, &report.outcome, &report.verification) {
        (
            RecoveryPlanDecision::Proposed,
            RecoveryOutcome::Recovered {
                final_entries,
                verified_checks,
            },
            Some(RecoveryVerification::Verified {
                reconstructed_entries,
                checks,
            }),
        ) => {
            *final_entries == report.plan.kept_entries
                && reconstructed_entries == final_entries
                && checks_match(checks)
                && checks.iter().all(|c| c.class == ObservationClass::Pass)
                && checks.iter().map(|c| &c.check_id).eq(verified_checks)
        }
        (
            RecoveryPlanDecision::Proposed,
            RecoveryOutcome::RecoveryFailed { failing_checks, .. },
            Some(RecoveryVerification::Failed {
                reconstructed_entries,
                checks,
                failing_checks: recorded,
            }),
        ) => {
            *reconstructed_entries == report.plan.kept_entries
                && checks_match(checks)
                && !failing_checks.is_empty()
                && failing_checks == recorded
                && checks
                    .iter()
                    .filter(|c| c.class != ObservationClass::Pass)
                    .map(|c| &c.check_id)
                    .eq(recorded)
        }
        (
            RecoveryPlanDecision::Proposed,
            RecoveryOutcome::StaleEvidence { expected, actual },
            Some(RecoveryVerification::StaleEvidence {
                expected: old,
                actual: new,
            }),
        ) => expected == old && actual == new && old != new,
        (RecoveryPlanDecision::Refused, RecoveryOutcome::Refused { .. }, None)
        | (RecoveryPlanDecision::NoAction, RecoveryOutcome::NoAction { .. }, None) => true,
        _ => false,
    }
}

fn load_recovery_plan(path: &Path) -> Result<RecoveryPlan, Box<dyn std::error::Error>> {
    let raw = std::fs::read_to_string(path)?;
    let invalid = |err: serde_json::Error| {
        FaultlineError::InvalidInput(format!("invalid recovery plan {}: {err}", path.display()))
    };
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(invalid)?;
    let plan: RecoveryPlan = if value.get("plan").is_some() {
        let report: RecoveryReport = serde_json::from_value(value).map_err(invalid)?;
        if report.schema_version != QUEUE_REPORT_SCHEMA_VERSION
            || report.diagnosis.schema_version != QUEUE_REPORT_SCHEMA_VERSION
        {
            return Err(FaultlineError::InvalidInput(format!(
                "unsupported report or diagnosis schema_version, expected {QUEUE_REPORT_SCHEMA_VERSION}"
            ))
            .into());
        }
        // Require the action to agree with both the supplied diagnosis and
        // its recorded outcome. Free-text explanations may be redacted.
        let expected = propose_recovery(&report.diagnosis);
        if !consistent_outcome(&report)
            || expected.evidence_fingerprint != report.plan.evidence_fingerprint
            || expected.decision != report.plan.decision
            || expected.kept_entries != report.plan.kept_entries
            || expected.quarantined_entries != report.plan.quarantined_entries
        {
            return Err(FaultlineError::InvalidInput(
                "recovery report is inconsistent with its plan".into(),
            )
            .into());
        }
        report.plan
    } else {
        serde_json::from_value(value).map_err(invalid)?
    };
    if plan.schema_version != QUEUE_REPORT_SCHEMA_VERSION {
        return Err(FaultlineError::InvalidInput(format!(
            "unsupported recovery plan schema_version '{}'; this build accepts '{}'",
            plan.schema_version, QUEUE_REPORT_SCHEMA_VERSION
        ))
        .into());
    }
    Ok(plan)
}

fn queue_outcome_exit_code(outcome: &RecoveryOutcome) -> i32 {
    match outcome {
        RecoveryOutcome::Recovered { .. } => exit_code_for_operator_code(OperatorCode::Success),
        RecoveryOutcome::Refused { .. }
        | RecoveryOutcome::StaleEvidence { .. }
        | RecoveryOutcome::RecoveryFailed { .. } => {
            exit_code_for_operator_code(OperatorCode::SuspectWindow)
        }
        RecoveryOutcome::NoAction { .. } | RecoveryOutcome::DiagnosisInconclusive { .. } => {
            exit_code_for_operator_code(OperatorCode::Inconclusive)
        }
    }
}

fn queue_verification_exit_code(artifact: &RecoveryVerificationArtifact) -> i32 {
    match &artifact.verification {
        faultline_queue::RecoveryVerification::Verified { .. } => {
            exit_code_for_operator_code(OperatorCode::Success)
        }
        faultline_queue::RecoveryVerification::Failed { .. }
        | faultline_queue::RecoveryVerification::StaleEvidence { .. } => {
            exit_code_for_operator_code(OperatorCode::SuspectWindow)
        }
    }
}

/// Project only the finished report. Probes, evidence identity and the ordered
/// plan use the original manifest. Signature mismatches can also appear in
/// several diagnostic fields, so scrubbing the check definition alone is insufficient.
fn redact_queue_report(report: &mut RecoveryReport, policy: &RedactionPolicy) {
    let scrub = |text: &mut String| {
        if policy.scrub_secrets {
            *text = scrub_secrets(text);
        }
    };
    let diagnosis = &mut report.diagnosis;
    for check in &mut diagnosis.checks {
        let env = match &mut check.probe {
            ProbeSpec::Exec {
                program, args, env, ..
            } => {
                scrub(program);
                args.iter_mut().for_each(scrub);
                env
            }
            ProbeSpec::Shell { script, env, .. } => {
                scrub(script);
                env
            }
        };
        if policy.redact_env {
            for (_, value) in env {
                *value = "[REDACTED]".into();
            }
        }
        if let Some(signature) = &mut check.expected_failure_signature {
            scrub(signature);
        }
    }
    diagnosis.status_reasons.iter_mut().for_each(scrub);
    diagnosis.fidelity.reasons.iter_mut().for_each(scrub);
    for evidence in &mut diagnosis.rejected_evidence {
        scrub(&mut evidence.reason);
    }
    for evidence in &mut diagnosis.reused_evidence {
        scrub(&mut evidence.source);
    }
    for finding in &mut diagnosis.findings {
        if let faultline_types::AttributionBasis::Unresolved { reasons } = &mut finding.basis {
            reasons.iter_mut().for_each(scrub);
        }
    }
    if let ReproductionAssessment::MechanismUnverified { reasons, .. }
    | ReproductionAssessment::FidelityNotEstablished { reasons }
    | ReproductionAssessment::Incomplete { reasons }
    | ReproductionAssessment::NotReproduced { reasons, .. } = &mut diagnosis.reproduction
    {
        reasons.iter_mut().for_each(scrub);
    }
    report.plan.reasons.iter_mut().for_each(scrub);
    report.plan.notes.iter_mut().for_each(scrub);
    if let RecoveryOutcome::NoAction { reasons }
    | RecoveryOutcome::Refused { reasons }
    | RecoveryOutcome::RecoveryFailed { reasons, .. }
    | RecoveryOutcome::DiagnosisInconclusive { reasons, .. } = &mut report.outcome
    {
        reasons.iter_mut().for_each(scrub);
    }
}

/// Run `queue diagnose` or `queue verify` without mutating any external queue.
fn run_queue(
    repo_override: PathBuf,
    command: QueueCommands,
    policy: &RedactionPolicy,
) -> Result<i32, Box<dyn std::error::Error>> {
    let (manifest, plan, output) = match command {
        QueueCommands::Diagnose { manifest, output } => (manifest, None, output),
        QueueCommands::Verify {
            manifest,
            plan,
            output,
        } => (manifest, Some(plan), output),
    };
    let request = load_queue_manifest(&manifest, &repo_override)?;
    let plan = plan.as_deref().map(load_recovery_plan).transpose()?;
    let git = GitAdapter::new(&request.repo_root)?;
    #[cfg(target_os = "linux")]
    let interrupt = interrupt::Interrupt::for_probe()?;
    #[cfg(target_os = "linux")]
    let probe =
        ExecProbeAdapter::with_cancellation(interrupt.as_ref().map(interrupt::Interrupt::flag));
    #[cfg(not(target_os = "linux"))]
    let probe = ExecProbeAdapter;
    let controller = QueueController::new(&git, &git, &probe, &git);
    match plan {
        None => {
            let result = controller.recover(&request);
            #[cfg(target_os = "linux")]
            if let Some(code) = interrupt::finish(interrupt, &result) {
                return Ok(code);
            }
            let mut report = result?;
            redact_queue_report(&mut report, policy);
            write_json(&output, &report)?;
            println!("schema       {}", report.schema_version);
            println!("fingerprint  {}", report.diagnosis.evidence_fingerprint);
            println!("status       {:?}", report.diagnosis.status);
            println!("plan         {:?}", report.plan.decision);
            println!("outcome      {:?}", report.outcome);
            println!("probes       {}", report.accounting.predicate_executions);
            println!(
                "reused       {} supplied, {} cache",
                report.accounting.reused_observations, report.accounting.cache_reuses
            );
            println!("output       {}", output.display());
            Ok(queue_outcome_exit_code(&report.outcome))
        }
        Some(plan) => {
            let result = controller.verify_recovery_artifact(&request, &plan);
            #[cfg(target_os = "linux")]
            if let Some(code) = interrupt::finish(interrupt, &result) {
                return Ok(code);
            }
            let artifact = result?;
            write_json(&output, &artifact)?;
            println!("schema       {}", artifact.schema_version);
            println!("fingerprint  {}", artifact.current_evidence_fingerprint);
            println!("verification {:?}", artifact.verification);
            println!("output       {}", output.display());
            Ok(queue_verification_exit_code(&artifact))
        }
    }
}

/// Run the `reproduce` subcommand.
fn run_reproduce(
    run_dir: PathBuf,
    commit: Option<String>,
    shell: bool,
    policy: &RedactionPolicy,
) -> Result<i32, Box<dyn std::error::Error>> {
    let located = faultline_loader::locate_and_load_report(&run_dir)?;
    for diag in &located.diagnostics {
        eprintln!("faultline-rs: {}", diag);
    }
    // The local store intentionally holds unredacted commands. Project
    // them before formatting either a summary or a reproduction script.
    let report = faultline_types::redact_report(&located.report, policy);

    if report.reproduction_capsules.is_empty() {
        eprintln!("faultline-rs: no reproduction capsules in report");
        return Ok(exit_code_for_operator_code(OperatorCode::ExecutionError));
    }

    let capsules: Vec<&faultline_types::ReproductionCapsule> = if let Some(ref sha) = commit {
        // Find capsule(s) matching the given commit
        report
            .reproduction_capsules
            .iter()
            .filter(|c| c.commit.0 == *sha)
            .collect()
    } else {
        // Default: boundary commits
        match report.outcome.boundary_pair() {
            Some((good, bad)) => report
                .reproduction_capsules
                .iter()
                .filter(|c| c.commit == *good || c.commit == *bad)
                .collect(),
            None => {
                // Inconclusive — emit all capsules
                report.reproduction_capsules.iter().collect()
            }
        }
    };

    if capsules.is_empty() {
        let msg = if let Some(sha) = commit {
            format!("no capsule found for commit {}", sha)
        } else {
            "no capsule found for boundary commits".to_string()
        };
        eprintln!("faultline-rs: {}", msg);
        return Ok(exit_code_for_operator_code(OperatorCode::ExecutionError));
    }

    for capsule in &capsules {
        if shell {
            print!("{}", capsule.to_shell_script_with_policy(policy));
        } else {
            println!("commit    {}", capsule.commit);
            println!("timeout   {}s", capsule.timeout_seconds);
            println!("work-dir  {}", capsule.working_dir);
            match &capsule.predicate {
                ProbeSpec::Exec { program, args, .. } => {
                    let cmd_str = if args.is_empty() {
                        program.clone()
                    } else {
                        format!("{} {}", program, args.join(" "))
                    };
                    println!("predicate {}", cmd_str);
                }
                ProbeSpec::Shell { script, .. } => {
                    println!("predicate sh -c '{}'", script);
                }
            }
            if !capsule.env.is_empty() {
                for (key, value) in &capsule.env {
                    let display_value = if policy.redact_env {
                        "[REDACTED]".to_string()
                    } else {
                        value.clone()
                    };
                    println!("env       {}={}", key, display_value);
                }
            }
            println!();
        }
    }

    Ok(0)
}

/// Run the `diff-runs` subcommand.
fn run_diff_runs(
    left_path: PathBuf,
    right_path: PathBuf,
    json: bool,
) -> Result<i32, Box<dyn std::error::Error>> {
    let left_located = faultline_loader::locate_and_load_report(&left_path)?;
    let right_located = faultline_loader::locate_and_load_report(&right_path)?;

    for diag in &left_located.diagnostics {
        eprintln!("faultline-rs: {}", diag);
    }
    for diag in &right_located.diagnostics {
        eprintln!("faultline-rs: {}", diag);
    }

    let cmp = faultline_types::compare_runs(&left_located.report, &right_located.report);

    if json {
        let output = serde_json::to_string_pretty(&cmp)?;
        println!("{}", output);
    } else {
        print_run_comparison(&cmp);
    }

    Ok(0)
}

/// Run the `export-markdown` subcommand.
fn run_export_markdown(
    run_dir: PathBuf,
    policy: &RedactionPolicy,
) -> Result<i32, Box<dyn std::error::Error>> {
    let located = faultline_loader::locate_and_load_report(&run_dir)?;
    // Print diagnostics to stderr to avoid corrupting stdout output stream
    for diag in &located.diagnostics {
        eprintln!("faultline-rs: {}", diag);
    }
    let md = faultline_render::render_markdown(&located.report, policy);
    print!("{}", md);
    Ok(0)
}

/// Structured output for `inspect-run --json`.
#[derive(serde::Serialize)]
struct InspectRunOutput {
    discovered_files: Vec<FileEntry>,
    report_summary: Option<ReportSummary>,
    report_parse_error: Option<String>,
    observation_count: Option<usize>,
    log_file_count: Option<usize>,
}

/// A file discovered in the run directory.
#[derive(serde::Serialize)]
struct FileEntry {
    name: String,
    description: String,
}

/// Summary extracted from a successfully parsed report.json.
#[derive(serde::Serialize)]
struct ReportSummary {
    run_id: String,
    schema_version: String,
    outcome_type: String,
    observation_count: usize,
    created_at_epoch_seconds: u64,
}

/// Run the `bundle` subcommand.
fn run_bundle(
    source: PathBuf,
    output: PathBuf,
    include_sarif: bool,
    include_junit: bool,
    format: BundleFormat,
    policy: &RedactionPolicy,
) -> Result<i32, Box<dyn std::error::Error>> {
    // Load report via faultline-loader (accepts run directory, report.json, or analysis.json)
    let located = match faultline_loader::locate_and_load_report(&source) {
        Ok(l) => l,
        Err(_) => {
            eprintln!(
                "faultline-rs: no loadable report found in source: {}",
                source.display()
            );
            return Ok(exit_code_for_operator_code(OperatorCode::ExecutionError));
        }
    };
    for diag in &located.diagnostics {
        eprintln!("faultline-rs: {}", diag);
    }
    let report = located.report;

    // Create temporary staging directory
    let staging = tempfile::TempDir::new()
        .map_err(|e| FaultlineError::Store(format!("failed to create staging directory: {e}")))?;
    let staging_path = staging.path();

    // Generate ALL core artifacts fresh from loaded report: analysis.json, index.html, dossier.md
    let renderer = ReportRenderer::new(staging_path);
    renderer.render_with_markdown_and_policy(&report, policy)?;

    let mut artifact_count: usize = 3; // analysis.json, index.html, dossier.md

    // If --include-sarif passed, generate SARIF fresh into staging
    if include_sarif {
        let sarif_content = faultline_sarif::to_sarif(&report, policy)?;
        std::fs::write(staging_path.join("results.sarif.json"), sarif_content)?;
        artifact_count += 1;
    }

    // If --include-junit passed, generate JUnit XML fresh into staging
    if include_junit {
        let junit_content = faultline_junit::to_junit_xml(&report, policy)?;
        std::fs::write(staging_path.join("results.junit.xml"), junit_content)?;
        artifact_count += 1;
    }

    // Output based on format
    match format {
        BundleFormat::Dir => {
            // Copy staging to output directory
            std::fs::create_dir_all(&output)?;
            copy_dir_contents(staging_path, &output)?;
        }
        BundleFormat::TarGz => {
            // Create gzip-compressed tar archive at output path
            if let Some(parent) = output.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let file = std::fs::File::create(&output).map_err(|e| {
                FaultlineError::Store(format!(
                    "failed to create archive at {}: {e}",
                    output.display()
                ))
            })?;
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut archive = tar::Builder::new(encoder);

            // Add all files from staging into the archive
            for entry in std::fs::read_dir(staging_path)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_file() {
                    let file_name = entry.file_name();
                    archive.append_path_with_name(&path, file_name.to_string_lossy().as_ref())?;
                }
            }

            archive.into_inner()?.finish()?;
        }
    }

    println!("output    {}", output.display());
    println!("artifacts {artifact_count}");

    Ok(0)
}

/// Copy all files from src directory to dst directory.
fn copy_dir_contents(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        if src_path.is_file() {
            let dst_path = dst.join(entry.file_name());
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

/// Run the `inspect-run` subcommand.
fn run_inspect_run(run_dir: PathBuf, json: bool) -> Result<i32, Box<dyn std::error::Error>> {
    // Error with exit code 2 if run directory does not exist
    if !run_dir.exists() {
        return Err(FaultlineError::Store(format!(
            "run directory does not exist: {}",
            run_dir.display()
        ))
        .into());
    }

    if !run_dir.is_dir() {
        return Err(FaultlineError::Store(format!(
            "path is not a directory: {}",
            run_dir.display()
        ))
        .into());
    }

    // Known files and their descriptions
    let known_files: &[(&str, &str)] = &[
        ("request.json", "Original analysis request parameters"),
        ("observations.json", "Cached probe observations"),
        ("report.json", "Full unredacted AnalysisReport"),
        ("metadata.json", "Schema version and tool version"),
        (".lock", "Process lock file"),
        ("analysis.json", "Redacted AnalysisReport for sharing"),
        ("index.html", "Human-readable HTML report"),
        ("dossier.md", "Markdown dossier"),
    ];

    // Discover which files exist
    let mut discovered_files: Vec<FileEntry> = Vec::new();
    for (filename, description) in known_files {
        let path = run_dir.join(filename);
        if path.exists() {
            discovered_files.push(FileEntry {
                name: filename.to_string(),
                description: description.to_string(),
            });
        }
    }

    // Check logs/ directory
    let logs_dir = run_dir.join("logs");
    let log_file_count = if logs_dir.is_dir() {
        let count = std::fs::read_dir(&logs_dir)
            .map(|entries| entries.filter_map(|e| e.ok()).count())
            .unwrap_or(0);
        discovered_files.push(FileEntry {
            name: "logs/".to_string(),
            description: format!("Full probe stdout/stderr logs ({count} files)"),
        });
        Some(count)
    } else {
        None
    };

    // Try to parse report.json for summary
    let report_path = run_dir.join("report.json");
    let mut report_summary: Option<ReportSummary> = None;
    let mut report_parse_error: Option<String> = None;

    if report_path.exists() {
        match std::fs::read_to_string(&report_path) {
            Ok(content) => {
                match serde_json::from_str::<faultline_types::AnalysisReport>(&content) {
                    Ok(report) => {
                        let outcome_type = match &report.outcome {
                            LocalizationOutcome::FirstBad { .. } => "FirstBad",
                            LocalizationOutcome::SuspectWindow { .. } => "SuspectWindow",
                            LocalizationOutcome::Inconclusive { .. } => "Inconclusive",
                        };
                        report_summary = Some(ReportSummary {
                            run_id: report.run_id.clone(),
                            schema_version: report.schema_version.clone(),
                            outcome_type: outcome_type.to_string(),
                            observation_count: report.observations.len(),
                            created_at_epoch_seconds: report.created_at_epoch_seconds,
                        });
                    }
                    Err(e) => {
                        report_parse_error = Some(format!("failed to parse report.json: {e}"));
                    }
                }
            }
            Err(e) => {
                report_parse_error = Some(format!("failed to parse report.json: {e}"));
            }
        }
    }

    // Try to parse observations.json for count
    let observations_path = run_dir.join("observations.json");
    let observation_count = if observations_path.exists() {
        match std::fs::read_to_string(&observations_path) {
            Ok(content) => match serde_json::from_str::<Vec<serde_json::Value>>(&content) {
                Ok(observations) => Some(observations.len()),
                Err(e) => {
                    if !json {
                        eprintln!("faultline-rs: warning: failed to parse observations.json: {e}");
                    }
                    None
                }
            },
            Err(e) => {
                if !json {
                    eprintln!("faultline-rs: warning: failed to read observations.json: {e}");
                }
                None
            }
        }
    } else {
        None
    };

    if json {
        // JSON mode: always emit well-formed JSON, exit 0
        let output = InspectRunOutput {
            discovered_files,
            report_summary,
            report_parse_error,
            observation_count,
            log_file_count,
        };
        let json_str = serde_json::to_string_pretty(&output)
            .map_err(|e| FaultlineError::Store(format!("failed to serialize output: {e}")))?;
        println!("{json_str}");
    } else {
        // Text mode
        println!("run-dir  {}", run_dir.display());
        println!();

        // Walk known files
        for entry in &discovered_files {
            println!("  {}  — {}", entry.name, entry.description);
        }

        println!();

        // Report summary or warning
        if let Some(ref summary) = report_summary {
            println!("report summary:");
            println!("  run-id          {}", summary.run_id);
            println!("  schema-version  {}", summary.schema_version);
            println!("  outcome         {}", summary.outcome_type);
            println!("  observations    {}", summary.observation_count);
            println!("  created-at      {}", summary.created_at_epoch_seconds);
        } else if let Some(ref err) = report_parse_error {
            eprintln!("faultline-rs: warning: {err}");
        }

        // Observation count
        if let Some(count) = observation_count {
            println!("  cached-observations  {count}");
        }
    }

    Ok(0)
}

// Keep untrusted paths and imported run IDs on a single terminal line.
// JSON serialization separately preserves the original strings.
fn comparison_text(value: &str) -> String {
    let mut text = String::new();
    for ch in value.chars() {
        if ch.is_control() {
            text.extend(ch.escape_debug());
        } else {
            text.push(ch);
        }
    }
    text
}

fn comparison_paths(paths: &[String]) -> String {
    paths
        .iter()
        .map(|path| comparison_text(path))
        .collect::<Vec<_>>()
        .join(", ")
}

fn print_run_comparison(cmp: &RunComparison) {
    println!("left-run     {}", comparison_text(&cmp.left_run_id));
    println!("right-run    {}", comparison_text(&cmp.right_run_id));
    println!(
        "outcome      {}",
        if cmp.outcome_changed {
            "CHANGED"
        } else {
            "unchanged"
        }
    );
    println!("confidence   {:+}", cmp.confidence_delta);
    println!("window       {:+}", cmp.window_width_delta);
    println!("probes-reused {}", cmp.probes_reused);
    if !cmp.suspect_paths_added.is_empty() {
        println!(
            "paths-added  {}",
            comparison_paths(&cmp.suspect_paths_added)
        );
    }
    if !cmp.suspect_paths_removed.is_empty() {
        println!(
            "paths-removed {}",
            comparison_paths(&cmp.suspect_paths_removed)
        );
    }
    if !cmp.ambiguity_reasons_added.is_empty() {
        let reasons: Vec<String> = cmp
            .ambiguity_reasons_added
            .iter()
            .map(|r| r.to_string())
            .collect();
        println!("reasons-added {}", reasons.join(", "));
    }
    if !cmp.ambiguity_reasons_removed.is_empty() {
        let reasons: Vec<String> = cmp
            .ambiguity_reasons_removed
            .iter()
            .map(|r| r.to_string())
            .collect();
        println!("reasons-removed {}", reasons.join(", "));
    }
}

fn format_outcome(outcome: &LocalizationOutcome) -> String {
    match outcome {
        LocalizationOutcome::FirstBad {
            last_good,
            first_bad,
            confidence,
            ..
        } => {
            format!(
                "FirstBad  last_good={} first_bad={} confidence={}({})",
                last_good, first_bad, confidence.score, confidence.label
            )
        }
        LocalizationOutcome::SuspectWindow {
            lower_bound_exclusive,
            upper_bound_inclusive,
            confidence,
            reasons,
        } => {
            let reasons_str: Vec<String> = reasons.iter().map(|r| r.to_string()).collect();
            format!(
                "SuspectWindow  lower={} upper={} confidence={}({}) reasons=[{}]",
                lower_bound_exclusive,
                upper_bound_inclusive,
                confidence.score,
                confidence.label,
                reasons_str.join(", ")
            )
        }
        LocalizationOutcome::Inconclusive { reasons } => {
            let reasons_str: Vec<String> = reasons.iter().map(|r| r.to_string()).collect();
            format!("Inconclusive  reasons=[{}]", reasons_str.join(", "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use faultline_codes::AmbiguityReason;
    use faultline_types::Confidence;
    use proptest::prelude::*;

    #[test]
    fn rejects_both_cmd_and_program() {
        let err = select_probe_command(Some("echo ok".into()), Some("./test".into()))
            .expect_err("should reject both --cmd and --program");
        assert!(
            err.to_string().contains("only one of --cmd or --program"),
            "unexpected error message: {}",
            err
        );
    }

    #[test]
    fn rejects_neither_cmd_nor_program() {
        let err = select_probe_command(None, None)
            .expect_err("should reject neither --cmd nor --program");
        assert!(
            err.to_string()
                .contains("one of --cmd or --program is required"),
            "unexpected error message: {}",
            err
        );
    }

    #[test]
    fn probe_bounds_accept_defaults() {
        assert!(validate_probe_bounds(300, 64, 0).is_ok());
        assert!(validate_probe_bounds(1, 1, MAX_RETRIES).is_ok());
        assert!(validate_probe_bounds(MAX_TIMEOUT_SECONDS, 64, 0).is_ok());
    }

    #[test]
    fn probe_bounds_reject_unbounded_values() {
        assert!(validate_probe_bounds(0, 64, 0).is_err());
        assert!(validate_probe_bounds(MAX_TIMEOUT_SECONDS + 1, 64, 0).is_err());
        assert!(validate_probe_bounds(300, 0, 0).is_err());
        assert!(validate_probe_bounds(300, 64, MAX_RETRIES + 1).is_err());
        assert!(validate_probe_bounds(300, 64, u32::MAX).is_err());
    }

    #[test]
    fn invalid_input_errors_map_to_exit_four() {
        // A plain io error is an execution failure even when its kind
        // is InvalidInput; only domain invalid-input errors map to 4.
        let io_err = std::io::Error::new(std::io::ErrorKind::InvalidInput, "store failed");
        assert_eq!(
            exit_code_for_operator_code(operator_code_for_error(&io_err)),
            2
        );
        let domain_err = FaultlineError::InvalidInput("bad flag".into());
        assert_eq!(
            exit_code_for_operator_code(operator_code_for_error(&domain_err)),
            4
        );
        let boundary_err = FaultlineError::InvalidBoundary("bad boundary".into());
        assert_eq!(
            exit_code_for_operator_code(operator_code_for_error(&boundary_err)),
            4
        );
        let exec_err = FaultlineError::Probe("probe failed".into());
        assert_eq!(
            exit_code_for_operator_code(operator_code_for_error(&exec_err)),
            2
        );
    }

    #[test]
    fn monotonicity_mode_parser_accepts_off_sample_and_exhaustive() {
        assert_eq!(parse_monotonicity("off"), Ok(MonotonicityCheck::Off));
        assert_eq!(
            parse_monotonicity("sample"),
            Ok(MonotonicityCheck::Sample(8))
        );
        assert_eq!(
            parse_monotonicity("sample:3"),
            Ok(MonotonicityCheck::Sample(3))
        );
        assert_eq!(
            parse_monotonicity("sample(4)"),
            Ok(MonotonicityCheck::Sample(4))
        );
        assert_eq!(
            parse_monotonicity("exhaustive"),
            Ok(MonotonicityCheck::Exhaustive)
        );
        assert!(parse_monotonicity("sample:0").is_err());
        assert!(parse_monotonicity("sample:many").is_err());
        assert!(parse_monotonicity("sometimes").is_err());
    }

    #[test]
    fn help_output_describes_all_flags() -> Result<(), Box<dyn std::error::Error>> {
        let mut cmd = Cli::command();
        let mut buf = Vec::new();
        cmd.write_long_help(&mut buf)?;
        let help = String::from_utf8(buf)?;

        let expected_flags = [
            "--good",
            "--bad",
            "--repo",
            "--cmd",
            "--program",
            "--arg",
            "--kind",
            "--first-parent",
            "--timeout-seconds",
            "--output-dir",
            "--max-probes",
            "--monotonicity",
            "--verify-monotonicity",
            "--resume",
            "--force",
            "--fresh",
            "--no-render",
            "--shell",
            "--env",
            "--retries",
            "--stability-threshold",
            "--markdown",
        ];

        for flag in &expected_flags {
            assert!(
                help.contains(flag),
                "--help output missing expected flag '{flag}'.\nFull help:\n{help}"
            );
        }
        Ok(())
    }

    #[test]
    fn help_output_describes_reproduce_subcommand() -> Result<(), Box<dyn std::error::Error>> {
        let mut cmd = Cli::command();
        let mut buf = Vec::new();
        cmd.write_long_help(&mut buf)?;
        let help = String::from_utf8(buf)?;

        assert!(
            help.contains("reproduce"),
            "--help output missing 'reproduce' subcommand.\nFull help:\n{help}"
        );
        assert!(
            help.contains("diff-runs"),
            "--help output missing 'diff-runs' subcommand.\nFull help:\n{help}"
        );
        assert!(
            help.contains("export-markdown"),
            "--help output missing 'export-markdown' subcommand.\nFull help:\n{help}"
        );
        Ok(())
    }

    // Req 3.4: Golden snapshot test for CLI --help text
    #[test]
    fn golden_cli_help() -> Result<(), Box<dyn std::error::Error>> {
        let mut cmd = Cli::command();
        let mut buf = Vec::new();
        cmd.write_long_help(&mut buf)?;
        let help = String::from_utf8(buf)?;
        insta::assert_snapshot!("cli_help", help);
        Ok(())
    }

    #[test]
    fn exit_code_0_for_first_bad() {
        let outcome = LocalizationOutcome::FirstBad {
            last_good: faultline_types::CommitId("aaa".into()),
            first_bad: faultline_types::CommitId("bbb".into()),
            confidence: Confidence::high(),
            basis: Default::default(),
        };
        assert_eq!(outcome_to_operator_code(&outcome), OperatorCode::Success);
        assert_eq!(exit_code_for_operator_code(OperatorCode::Success), 0);
    }

    #[test]
    fn exit_code_1_for_suspect_window() {
        let outcome = LocalizationOutcome::SuspectWindow {
            lower_bound_exclusive: faultline_types::CommitId("aaa".into()),
            upper_bound_inclusive: faultline_types::CommitId("bbb".into()),
            confidence: Confidence::medium(),
            reasons: vec![AmbiguityReason::NonMonotonicEvidence],
        };
        assert_eq!(
            outcome_to_operator_code(&outcome),
            OperatorCode::SuspectWindow
        );
        assert_eq!(exit_code_for_operator_code(OperatorCode::SuspectWindow), 1);
    }

    #[test]
    fn exit_code_3_for_inconclusive() {
        let outcome = LocalizationOutcome::Inconclusive {
            reasons: vec![AmbiguityReason::MissingPassBoundary],
        };
        assert_eq!(
            outcome_to_operator_code(&outcome),
            OperatorCode::Inconclusive
        );
        assert_eq!(exit_code_for_operator_code(OperatorCode::Inconclusive), 3);
    }

    #[test]
    fn exit_code_2_for_execution_error() {
        assert_eq!(exit_code_for_operator_code(OperatorCode::ExecutionError), 2);
    }

    #[test]
    fn exit_code_4_for_invalid_input() {
        assert_eq!(exit_code_for_operator_code(OperatorCode::InvalidInput), 4);
    }

    #[test]
    fn all_exit_codes_are_distinct() {
        let codes = [
            exit_code_for_operator_code(OperatorCode::Success),
            exit_code_for_operator_code(OperatorCode::SuspectWindow),
            exit_code_for_operator_code(OperatorCode::ExecutionError),
            exit_code_for_operator_code(OperatorCode::Inconclusive),
            exit_code_for_operator_code(OperatorCode::InvalidInput),
        ];
        let mut unique = codes.to_vec();
        unique.sort();
        unique.dedup();
        assert_eq!(
            codes.len(),
            unique.len(),
            "exit codes must be distinct: {:?}",
            codes
        );
    }

    // --- Run mode mutual exclusion tests ---

    #[test]
    fn rejects_resume_and_force() {
        let err =
            validate_run_mode(true, true, false).expect_err("should reject --resume + --force");
        assert!(
            err.to_string()
                .contains("--resume and --force are mutually exclusive"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn rejects_resume_and_fresh() {
        let err =
            validate_run_mode(true, false, true).expect_err("should reject --resume + --fresh");
        assert!(
            err.to_string()
                .contains("--resume and --fresh are mutually exclusive"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn rejects_force_and_fresh() {
        let err =
            validate_run_mode(false, true, true).expect_err("should reject --force + --fresh");
        assert!(
            err.to_string()
                .contains("--force and --fresh are mutually exclusive"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn accepts_single_run_modes() {
        assert!(validate_run_mode(true, false, false).is_ok());
        assert!(validate_run_mode(false, true, false).is_ok());
        assert!(validate_run_mode(false, false, true).is_ok());
        assert!(validate_run_mode(false, false, false).is_ok());
    }

    // --- --env validation tests ---

    #[test]
    fn accepts_valid_env_vars() -> Result<(), FaultlineError> {
        let pairs = parse_env_vars(&[
            "FOO=bar".into(),
            "BAZ=123".into(),
            "FOO=".into(),
            "=v".into(),
        ])?;
        assert_eq!(
            pairs,
            [
                ("FOO".into(), "bar".into()),
                ("BAZ".into(), "123".into()),
                ("FOO".into(), "".into()),
                ("".into(), "v".into())
            ]
        );
        Ok(())
    }

    #[test]
    fn accepts_env_var_with_equals_in_value() -> Result<(), FaultlineError> {
        assert_eq!(
            parse_env_vars(&["FOO=bar=baz".into()])?,
            [("FOO".into(), "bar=baz".into())]
        );
        Ok(())
    }

    #[test]
    fn rejects_env_var_missing_equals() {
        let err = parse_env_vars(&["FOOBAR".into()]).expect_err("should reject --env without =");
        assert!(
            err.to_string().contains("expected KEY=VALUE format"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn accepts_empty_env_list() -> Result<(), FaultlineError> {
        assert!(parse_env_vars(&[])?.is_empty());
        Ok(())
    }

    // --- --shell validation tests ---

    #[test]
    fn accepts_valid_shell_kinds() -> Result<(), FaultlineError> {
        assert_eq!(parse_shell(Some("sh"))?, ShellKind::PosixSh);
        assert_eq!(parse_shell(Some("cmd"))?, ShellKind::Cmd);
        assert_eq!(parse_shell(Some("powershell"))?, ShellKind::PowerShell);
        Ok(())
    }

    #[test]
    fn accepts_no_shell() -> Result<(), FaultlineError> {
        assert_eq!(parse_shell(None)?, ShellKind::Default);
        Ok(())
    }

    #[test]
    fn rejects_unknown_shell() {
        let err = parse_shell(Some("fish")).expect_err("should reject unknown shell");
        assert!(
            err.to_string()
                .contains("expected one of sh, cmd, powershell"),
            "unexpected error: {}",
            err
        );
    }

    // --- Proptest strategies for P32 ---

    fn arb_commit_id() -> impl Strategy<Value = faultline_types::CommitId> {
        "[a-f0-9]{8,40}".prop_map(faultline_types::CommitId)
    }

    fn arb_confidence() -> impl Strategy<Value = Confidence> {
        prop_oneof![
            Just(Confidence::high()),
            Just(Confidence::medium()),
            Just(Confidence::low()),
        ]
    }

    fn arb_ambiguity_reason() -> impl Strategy<Value = AmbiguityReason> {
        prop_oneof![
            Just(AmbiguityReason::MissingPassBoundary),
            Just(AmbiguityReason::MissingFailBoundary),
            Just(AmbiguityReason::NonMonotonicEvidence),
            Just(AmbiguityReason::SkippedRevision),
            Just(AmbiguityReason::IndeterminateRevision),
            Just(AmbiguityReason::UntestableWindow),
            Just(AmbiguityReason::BoundaryValidationFailed),
            Just(AmbiguityReason::NeedsMoreProbes),
            Just(AmbiguityReason::MaxProbesExhausted),
        ]
    }

    fn arb_localization_outcome() -> impl Strategy<Value = LocalizationOutcome> {
        prop_oneof![
            (arb_commit_id(), arb_commit_id(), arb_confidence()).prop_map(
                |(last_good, first_bad, confidence)| {
                    LocalizationOutcome::FirstBad {
                        last_good,
                        first_bad,
                        confidence,
                        basis: Default::default(),
                    }
                }
            ),
            (
                arb_commit_id(),
                arb_commit_id(),
                arb_confidence(),
                prop::collection::vec(arb_ambiguity_reason(), 1..4),
            )
                .prop_map(
                    |(lower_bound_exclusive, upper_bound_inclusive, confidence, reasons)| {
                        LocalizationOutcome::SuspectWindow {
                            lower_bound_exclusive,
                            upper_bound_inclusive,
                            confidence,
                            reasons,
                        }
                    }
                ),
            prop::collection::vec(arb_ambiguity_reason(), 1..4)
                .prop_map(|reasons| LocalizationOutcome::Inconclusive { reasons }),
        ]
    }

    // Feature: v01-hardening, Property 32: OperatorCode Exit Code Mapping
    // **Validates: Requirement 8.1**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_operator_code_exit_code_mapping(outcome in arb_localization_outcome()) {
            let code = outcome_to_operator_code(&outcome);
            let exit = exit_code_for_operator_code(code);

            // Verify correct mapping per outcome variant
            match &outcome {
                LocalizationOutcome::FirstBad { .. } => {
                    prop_assert_eq!(code, OperatorCode::Success);
                    prop_assert_eq!(exit, 0);
                }
                LocalizationOutcome::SuspectWindow { .. } => {
                    prop_assert_eq!(code, OperatorCode::SuspectWindow);
                    prop_assert_eq!(exit, 1);
                }
                LocalizationOutcome::Inconclusive { .. } => {
                    prop_assert_eq!(code, OperatorCode::Inconclusive);
                    prop_assert_eq!(exit, 3);
                }
            }

            // Verify all exit codes are distinct from each other and from error codes
            let all_codes = [
                exit_code_for_operator_code(OperatorCode::Success),
                exit_code_for_operator_code(OperatorCode::SuspectWindow),
                exit_code_for_operator_code(OperatorCode::ExecutionError),
                exit_code_for_operator_code(OperatorCode::Inconclusive),
                exit_code_for_operator_code(OperatorCode::InvalidInput),
            ];
            let mut unique = all_codes.to_vec();
            unique.sort();
            unique.dedup();
            prop_assert_eq!(
                all_codes.len(),
                unique.len(),
                "all exit codes must be distinct: {:?}",
                all_codes
            );
        }
    }

    // --- BundleFormat parse tests (Requirement 5.5) ---

    #[test]
    fn bundle_format_dir_parses_from_clap() -> Result<(), String> {
        use clap::ValueEnum;
        let parsed = BundleFormat::from_str("dir", true);
        assert!(parsed.is_ok(), "BundleFormat should parse 'dir'");
        assert_eq!(parsed?.to_string(), "dir");
        Ok(())
    }

    #[test]
    fn bundle_format_tar_gz_parses_from_clap() -> Result<(), String> {
        use clap::ValueEnum;
        let parsed = BundleFormat::from_str("tar-gz", true);
        assert!(parsed.is_ok(), "BundleFormat should parse 'tar-gz'");
        assert_eq!(parsed?.to_string(), "tar-gz");
        Ok(())
    }

    #[test]
    fn bundle_format_rejects_invalid_value() {
        use clap::ValueEnum;
        let parsed = BundleFormat::from_str("zip", true);
        assert!(
            parsed.is_err(),
            "BundleFormat should reject invalid value 'zip'"
        );
    }

    // Feature: v01-hardening, Property 36: CLI Help Flag Completeness
    // **Validates: Requirement 9.6**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_cli_help_flag_completeness(_seed in any::<u32>()) {
            let mut cmd = Cli::command();
            let mut buf = Vec::new();
            cmd.write_long_help(&mut buf)?;
            let help = String::from_utf8(buf)?;

            // All flags added in the hardening pass
            let hardening_flags = [
                "--resume",
                "--force",
                "--fresh",
                "--no-render",
                "--shell",
                "--env",
                "--retries",
                "--stability-threshold",
                "--markdown",
            ];

            // All pre-existing flags
            let preexisting_flags = [
                "--good",
                "--bad",
                "--repo",
                "--cmd",
                "--program",
                "--arg",
                "--kind",
                "--first-parent",
                "--timeout-seconds",
                "--output-dir",
                "--max-probes",
            ];

            for flag in hardening_flags.iter().chain(preexisting_flags.iter()) {
                prop_assert!(
                    help.contains(flag),
                    "--help output missing expected flag '{}'\nFull help:\n{}",
                    flag,
                    help,
                );
            }
        }
    }
}
