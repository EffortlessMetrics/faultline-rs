use faultline_codes::{AmbiguityReason, ObservationClass, ProbeKind};
use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

pub type Result<T> = std::result::Result<T, FaultlineError>;

#[derive(Debug, Error)]
pub enum FaultlineError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("invalid boundary: {0}")]
    InvalidBoundary(String),
    #[error("git error: {0}")]
    Git(String),
    #[error("probe error: {0}")]
    Probe(String),
    #[error("store error: {0}")]
    Store(String),
    #[error("render error: {0}")]
    Render(String),
    #[error("domain error: {0}")]
    Domain(String),
    #[error("i/o error: {0}")]
    Io(String),
    #[error("serialization error: {0}")]
    Serde(String),
    /// A queue entry could not be reconstructed onto the requested baseline
    /// or subset (for example a merge conflict), so its behavior cannot be
    /// attributed by testing it independently.
    #[error("integration error: {0}")]
    Integration(String),
    /// The explicitly configured execution budget was exhausted before the
    /// requested diagnostic investigation finished.
    #[error("budget exhausted: {0}")]
    BudgetExhausted(String),
}

impl From<std::io::Error> for FaultlineError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

impl From<serde_json::Error> for FaultlineError {
    fn from(value: serde_json::Error) -> Self {
        Self::Serde(value.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct CommitId(pub String);

impl fmt::Display for CommitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RevisionSpec(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum HistoryMode {
    AncestryPath,
    FirstParent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ShellKind {
    Default,
    PosixSh,
    Cmd,
    PowerShell,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ProbeSpec {
    Exec {
        kind: ProbeKind,
        program: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        timeout_seconds: u64,
    },
    Shell {
        kind: ProbeKind,
        shell: ShellKind,
        script: String,
        #[serde(default)]
        env: Vec<(String, String)>,
        timeout_seconds: u64,
    },
}

impl ProbeSpec {
    pub fn kind(&self) -> ProbeKind {
        match self {
            ProbeSpec::Exec { kind, .. } | ProbeSpec::Shell { kind, .. } => *kind,
        }
    }

    pub fn timeout_seconds(&self) -> u64 {
        match self {
            ProbeSpec::Exec {
                timeout_seconds, ..
            }
            | ProbeSpec::Shell {
                timeout_seconds, ..
            } => *timeout_seconds,
        }
    }

    pub fn fingerprint(&self) -> String {
        let payload = serde_json::to_string(self).unwrap_or_else(|_| format!("{:?}", self));
        stable_hash(payload.as_bytes())
    }
}

/// Maximum flake-detection retries a single probe may use.
pub const MAX_PROBE_RETRIES: u32 = 10;
/// Maximum wall-clock seconds a single probe may run.
pub const MAX_PROBE_TIMEOUT_SECONDS: u64 = 86_400;

/// How much non-monotonic verification to run after the cheap prefix search.
///
/// The default is [`Self::Off`]: a plain run reports only the adjacent
/// transition it observed and states how many revisions remain unexamined.
/// Enabling verification spends extra probes looking for a contradiction
/// (typically a pass after a fail, i.e. a repair). Finding one establishes
/// observed non-monotonic behavior; failing to find one within a bounded
/// sample does **not** establish its absence. Only scanning every revision
/// can exclude an unexamined interval for this predicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum MonotonicityCheck {
    /// Do not probe beyond the primary boundary search.
    #[default]
    Off,
    /// Probe at most this many previously unobserved revisions, using
    /// midpoint selection within the unobserved tail. Stop early when a
    /// contradiction is observed. Remaining revisions stay unexamined.
    Sample(u32),
    /// Probe every unobserved revision in the sequence (prefix and tail)
    /// until none remain or `max_probes` is reached. Continues after a
    /// contradiction so the whole sequence is classified, not just the first
    /// anomaly. This establishes the full pass/fail/skip pattern for this
    /// predicate over the supplied sequence, not arbitrary interactions
    /// between changes.
    Exhaustive,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SearchPolicy {
    pub max_probes: usize,
    #[serde(default)]
    pub flake_policy: FlakePolicy,
    #[serde(default)]
    pub monotonicity: MonotonicityCheck,
}

impl Default for SearchPolicy {
    fn default() -> Self {
        Self {
            max_probes: 64,
            flake_policy: FlakePolicy::default(),
            monotonicity: MonotonicityCheck::Off,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AnalysisRequest {
    pub repo_root: PathBuf,
    pub good: RevisionSpec,
    pub bad: RevisionSpec,
    pub history_mode: HistoryMode,
    pub probe: ProbeSpec,
    pub policy: SearchPolicy,
}

impl AnalysisRequest {
    pub fn fingerprint(&self) -> String {
        let payload = serde_json::to_string(self).unwrap_or_else(|_| format!("{:?}", self));
        stable_hash(payload.as_bytes())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RevisionSequence {
    pub revisions: Vec<CommitId>,
}

impl RevisionSequence {
    pub fn len(&self) -> usize {
        self.revisions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.revisions.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProbeObservation {
    pub commit: CommitId,
    pub class: ObservationClass,
    pub kind: ProbeKind,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    #[serde(default)]
    pub sequence_index: u64,
    #[serde(default)]
    pub signal_number: Option<i32>,
    #[serde(default)]
    pub probe_command: String,
    #[serde(default)]
    pub working_dir: String,
    #[serde(default)]
    pub flake_signal: Option<FlakeSignal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Confidence {
    pub score: u8,
    pub label: String,
}

impl Confidence {
    pub fn high() -> Self {
        Self {
            score: 95,
            label: "high".to_string(),
        }
    }

    pub fn medium() -> Self {
        Self {
            score: 65,
            label: "medium".to_string(),
        }
    }

    pub fn low() -> Self {
        Self {
            score: 25,
            label: "low".to_string(),
        }
    }
}

/// What evidence the reported boundary rests on and what remains unexamined.
///
/// A `FirstBad` boundary pair is always two directly observed adjacent
/// commits (a passing revision followed by a failing one). The basis states
///
/// - whether more than that pair was checked,
/// - how many probes verification spent, and
/// - how many revisions in the supplied sequence were never observed.
///
/// Only [`Self::Exhaustive`] establishes the pass/fail pattern over the whole
/// sequence for this predicate. Even that does not prove that no interacting
/// subset of changes outside the linear prefixes can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryBasis {
    /// Both commits in the reported pair were directly observed, and only the
    /// primary search ran. `unexamined` revisions were never probed, so a
    /// masked earlier failure or a later repair cannot be excluded.
    ObservedAdjacent { unexamined: u32 },
    /// A bounded verification pass probed `probed` previously unobserved
    /// revisions without finding a contradiction. `unexamined` revisions still
    /// were not observed; the absence of a violation is not established.
    SampledNoContradiction { probed: u32, unexamined: u32 },
    /// Every revision in the supplied sequence was observed and no
    /// non-monotonic contradiction was found.
    Exhaustive,
}

/// Placeholder used when a standalone outcome carries no `basis`. Loading a whole
/// [`AnalysisReport`] replaces it with the count derived from the report.
impl Default for BoundaryBasis {
    fn default() -> Self {
        Self::ObservedAdjacent { unexamined: 0 }
    }
}

impl BoundaryBasis {
    /// Revisions in the sequence that were never observed under this basis.
    pub fn unexamined(&self) -> u32 {
        match self {
            Self::ObservedAdjacent { unexamined }
            | Self::SampledNoContradiction { unexamined, .. } => *unexamined,
            Self::Exhaustive => 0,
        }
    }

    /// Whether the whole supplied sequence was observed.
    pub fn is_exhaustive(&self) -> bool {
        matches!(self, Self::Exhaustive)
    }
}

impl std::fmt::Display for BoundaryBasis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ObservedAdjacent { unexamined } => {
                write!(
                    f,
                    "adjacent pair observed; {unexamined} revision(s) unexamined; \
                     no claim outside the observed interval"
                )
            }
            Self::SampledNoContradiction { probed, unexamined } => {
                write!(
                    f,
                    "sampled {probed} revision(s) with no contradiction; {unexamined} \
                     revision(s) unexamined; absence of a violation is not proven"
                )
            }
            Self::Exhaustive => write!(
                f,
                "every revision observed; no non-monotonic contradiction in the supplied sequence"
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum LocalizationOutcome {
    FirstBad {
        last_good: CommitId,
        first_bad: CommitId,
        confidence: Confidence,
        #[serde(default)]
        basis: BoundaryBasis,
    },
    SuspectWindow {
        lower_bound_exclusive: CommitId,
        upper_bound_inclusive: CommitId,
        confidence: Confidence,
        reasons: Vec<AmbiguityReason>,
    },
    Inconclusive {
        reasons: Vec<AmbiguityReason>,
    },
}

impl LocalizationOutcome {
    /// Attach the verification basis to a boundary claim. Non-boundary
    /// outcomes are returned unchanged.
    pub fn with_boundary_basis(mut self, basis: BoundaryBasis) -> Self {
        if let LocalizationOutcome::FirstBad { basis: current, .. } = &mut self {
            *current = basis;
        }
        self
    }
}

/// One ordered merge-queue entry: an external identity (usually a PR id) and
/// the commit whose tree represents the change to integrate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QueueEntry {
    pub id: String,
    pub head: CommitId,
}

/// How an ordered queue should be materialized as cumulative Git states.
///
/// The reconstructed tree must be compared with the actual failed merge-group
/// commit before attribution is authoritative. Different strategies preserve
/// different Git history even when they produce the same tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationStrategy {
    /// One cumulative single-parent commit per queue entry whose tree is the
    /// three-way merge of the previous state with the entry head (GitHub merge
    /// queue squash-style representation).
    #[default]
    Squash,
    /// Cumulative two-parent merge commits (`parent`, `entry.head`), matching
    /// merge-commit queue topology.
    Merge,
    /// Replay each PR commit as a linear commit onto the cumulative state,
    /// matching rebase-merge topology (multi-commit PRs stay multi-commit).
    Rebase,
}

/// An observed reconstructed state used as causal evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExperimentEvidence {
    /// Queue entry ids included in the reconstructed state, in queue order.
    pub entries: Vec<String>,
    /// The synthetic commit that was checked out and probed.
    pub commit: CommitId,
    /// The observed result of the check on that state.
    pub class: ObservationClass,
}

/// How a finding was established.
///
/// Prefix search identifies an observed failing boundary. Causal attribution
/// requires testing reconstructed changes or subsets; interaction findings
/// record both the individually passing states and the combined failing state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum AttributionBasis {
    /// Only the ordered prefix sequence was observed; no reconstructed-change
    /// test has yet distinguished independent failure from interaction or
    /// confirmed which PR is responsible.
    PrefixObserved {
        last_good: CommitId,
        first_bad: CommitId,
    },
    /// The implicated change was reconstructed on the baseline and failed
    /// independently of the rest of the queue.
    IsolatedFailure { isolated_commit: CommitId },
    /// A minimal subset of entries fails together, and every member passed
    /// when tested individually.
    Interaction {
        minimal_subset: Vec<String>,
        individual_passing: Vec<ExperimentEvidence>,
        combined_failing: ExperimentEvidence,
    },
    /// Attribution could not be completed within the configured guarantees or
    /// budget.
    Unresolved { reasons: Vec<String> },
}

/// A machine-readable diagnostic finding for one queue check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiagnosticFinding {
    pub check_id: String,
    pub implicated_entries: Vec<String>,
    pub commits: Vec<CommitId>,
    pub basis: AttributionBasis,
    /// Verified boundary basis from the prefix search when one was used.
    pub boundary_basis: Option<BoundaryBasis>,
    pub confidence: Confidence,
}

impl LocalizationOutcome {
    pub fn boundary_pair(&self) -> Option<(&CommitId, &CommitId)> {
        match self {
            LocalizationOutcome::FirstBad {
                last_good,
                first_bad,
                ..
            } => Some((last_good, first_bad)),
            LocalizationOutcome::SuspectWindow {
                lower_bound_exclusive,
                upper_bound_inclusive,
                ..
            } => Some((lower_bound_exclusive, upper_bound_inclusive)),
            LocalizationOutcome::Inconclusive { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ChangeStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    TypeChanged,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PathChange {
    pub status: ChangeStatus,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubsystemBucket {
    pub name: String,
    pub change_count: usize,
    pub paths: Vec<String>,
    pub surface_kinds: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SurfaceSummary {
    pub total_changes: usize,
    pub buckets: Vec<SubsystemBucket>,
    pub execution_surfaces: Vec<String>,
}

// --- Suspect Surface ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SuspectEntry {
    pub path: String,
    pub priority_score: u32,
    pub surface_kind: String,
    pub change_status: ChangeStatus,
    pub is_execution_surface: bool,
    pub owner_hint: Option<String>,
}

// --- Flake-Aware Probing ---

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FlakePolicy {
    pub retries: u32,
    pub stability_threshold: f64,
}

impl Default for FlakePolicy {
    fn default() -> Self {
        Self {
            retries: 0,
            stability_threshold: 1.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FlakeSignal {
    pub total_runs: u32,
    pub pass_count: u32,
    pub fail_count: u32,
    pub skip_count: u32,
    pub indeterminate_count: u32,
    pub is_stable: bool,
}

/// Compute a `FlakeSignal` from a set of observation results and a stability threshold.
///
/// - `results`: the observation classes from repeated probes of the same commit
/// - `stability_threshold`: proportion in [0.0, 1.0]; the most-frequent class must meet or exceed this to be stable
///
/// Empty results: returns all-zero counts with `is_stable = true` (vacuously stable).
pub fn compute_flake_signal(results: &[ObservationClass], stability_threshold: f64) -> FlakeSignal {
    let total_runs = results.len() as u32;
    if total_runs == 0 {
        return FlakeSignal {
            total_runs: 0,
            pass_count: 0,
            fail_count: 0,
            skip_count: 0,
            indeterminate_count: 0,
            is_stable: true,
        };
    }

    let mut pass_count: u32 = 0;
    let mut fail_count: u32 = 0;
    let mut skip_count: u32 = 0;
    let mut indeterminate_count: u32 = 0;

    for class in results {
        match class {
            ObservationClass::Pass => pass_count += 1,
            ObservationClass::Fail => fail_count += 1,
            ObservationClass::Skip => skip_count += 1,
            ObservationClass::Indeterminate => indeterminate_count += 1,
        }
    }

    let max_count = pass_count
        .max(fail_count)
        .max(skip_count)
        .max(indeterminate_count);
    let is_stable = (max_count as f64 / total_runs as f64) >= stability_threshold;

    FlakeSignal {
        total_runs,
        pass_count,
        fail_count,
        skip_count,
        indeterminate_count,
        is_stable,
    }
}

// --- Reproduction Capsule ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReproductionCapsule {
    pub commit: CommitId,
    pub predicate: ProbeSpec,
    pub env: Vec<(String, String)>,
    pub working_dir: String,
    pub timeout_seconds: u64,
}

/// Exit code of a generated reproduction script that refuses to run. It is the
/// predicate contract's "cannot test this revision" code, so a refusal is never
/// mistaken for a pass or a fail.
pub const REPLAY_REFUSED_EXIT_CODE: i32 = 125;

/// Appended to PowerShell predicates when they are probed and in generated
/// reproduction scripts, so both report the same exit code. It starts on a line
/// of its own so a trailing comment cannot swallow it, and it contains no
/// quotes, so it can go inside a quoted argument.
///
/// `powershell -Command` otherwise exits 1 whenever the last native command
/// failed, which would turn a predicate's 125 (skip) into a failure.
/// `SetShouldExit` is used instead of `exit` because `exit` discards formatted
/// output that is still pending.
///
/// `$LASTEXITCODE` can be stale: a native 125 followed by a failing cmdlet
/// reports 125, which errs towards uncertainty rather than towards a false
/// first-bad commit.
pub const POWERSHELL_EXIT_EPILOGUE: &str = "\nif (-not $?) { if ($LASTEXITCODE) \
     { $Host.SetShouldExit($LASTEXITCODE) } else { $Host.SetShouldExit(1) } }";

/// Text that replaces a redacted value or secret.
const REDACTED: &str = "[REDACTED]";

/// Whether a recorded path is a Windows drive or UNC path.
fn is_windows_path(path: &str) -> bool {
    let mut chars = path.chars();
    path.starts_with(r"\\")
        || (chars.next().is_some_and(|c| c.is_ascii_alphabetic()) && chars.next() == Some(':'))
}

/// Escape a string for safe inclusion in a single-quoted POSIX shell context.
/// Replaces each `'` with `'\''` (end quote, escaped quote, start quote).
fn shell_escape(s: &str) -> String {
    s.replace('\'', "'\\''")
}

/// Render an invalid env key inside a shell comment. Control characters
/// (including newlines) become spaces so an untrusted key cannot break
/// out of the comment and inject extra script lines.
fn skipped_key_label(key: &str) -> String {
    key.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Validate that a string is a valid POSIX shell identifier: `[A-Za-z_][A-Za-z0-9_]*`
pub fn is_valid_shell_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

impl ReproductionCapsule {
    /// Generate a POSIX shell script that reproduces this probe.
    /// Delegates to `to_shell_script_with_policy` with `RedactionPolicy::default_safe()`.
    pub fn to_shell_script(&self) -> String {
        self.to_shell_script_with_policy(&RedactionPolicy::default_safe())
    }

    /// Generate a shell script with redaction applied.
    ///
    /// The script exits with [`REPLAY_REFUSED_EXIT_CODE`] and a message on
    /// stderr, before it touches the working tree, when it cannot reproduce the
    /// recorded probe: a redacted env value the caller has not supplied, a
    /// scrubbed secret in the predicate, or a predicate for a shell that is
    /// missing or cannot receive it unchanged.
    ///
    /// Under Git Bash the script also stops path conversion of recorded values.
    /// For direct programs that setting stays visible to the program, as a
    /// comment in the script says.
    ///
    /// The predicate's standard input is empty.
    pub fn to_shell_script_with_policy(&self, policy: &RedactionPolicy) -> String {
        let mut script = String::from("#!/bin/sh\nset -e\n");

        // Lines that must directly precede the predicate command.
        let mut script_prelude = String::new();

        let mut predicate = self.predicate.clone();
        if policy.scrub_secrets {
            scrub_probe_spec_surfaces(&mut predicate);
        }

        let (ProbeSpec::Exec { env: probe_env, .. } | ProbeSpec::Shell { env: probe_env, .. }) =
            &predicate;
        // The caller must supply redacted values. A key redacted in one place
        // is never exported from another, so no stale value can stand in.
        let env: Vec<&(String, String)> = self.env.iter().chain(probe_env).collect();
        let redacted_keys: HashSet<&str> = env
            .iter()
            .filter(|(_, value)| policy.redact_env || value == REDACTED)
            .map(|(key, _)| key.as_str())
            .collect();

        // Git Bash and MSYS2 rewrite arguments and env values that look like
        // POSIX paths when they start a native Windows program. PATH is left
        // out because it needs that conversion.
        let mut unconverted_env: Vec<String> = env
            .iter()
            .filter(|(key, value)| {
                is_valid_shell_identifier(key)
                    && !key.eq_ignore_ascii_case("PATH")
                    && (value.contains('/') || redacted_keys.contains(key.as_str()))
            })
            .map(|(key, _)| format!("{key}="))
            .collect();
        unconverted_env.sort();
        unconverted_env.dedup();
        let unconverted_env = unconverted_env.join(";");

        let timeout = self.timeout_seconds;
        let command = match &predicate {
            ProbeSpec::Exec { program, args, .. } => {
                // List only the recorded arguments, because the program
                // inherits this setting. A leading `;` cannot be listed.
                let unconverted_args = if args.iter().any(|arg| arg.starts_with(';')) {
                    "*".to_string()
                } else {
                    let with_slash: Vec<&str> = args
                        .iter()
                        .map(String::as_str)
                        .filter(|arg| arg.contains('/'))
                        .collect();
                    with_slash.join(";")
                };
                // A relative working directory does not reveal the platform,
                // and these settings have no effect outside MSYS2.
                if !self.working_dir.starts_with('/')
                    && !(unconverted_args.is_empty() && unconverted_env.is_empty())
                {
                    script_prelude.push_str(&format!(
                        "# Git Bash rewrites POSIX-looking values for native Windows programs, but not\n\
                         # for its own tools in /usr/bin. The program inherits these settings, so a Git\n\
                         # Bash tool that it starts also passes these values on unchanged.\n\
                         case \"$(command -v '{}')\" in\n  \
                         /bin/*|*[\\\\/]usr[\\\\/]bin[\\\\/]*) ;;\n  \
                         *) export MSYS2_ARG_CONV_EXCL='{}' MSYS2_ENV_CONV_EXCL='{}' ;;\nesac\n",
                        shell_escape(program),
                        shell_escape(&unconverted_args),
                        unconverted_env
                    ));
                }
                let words: Vec<String> = std::iter::once(program)
                    .chain(args)
                    .map(|word| format!("'{}'", shell_escape(word)))
                    .collect();
                format!("timeout {} {}", timeout, words.join(" "))
            }
            ProbeSpec::Shell {
                shell,
                script: shell_script,
                ..
            } => {
                // The capsule does not record the platform, but a Windows
                // working directory means the default shell was cmd.
                let interpreter = match shell {
                    ShellKind::Default if is_windows_path(&self.working_dir) => ShellKind::Cmd,
                    ShellKind::Default if !self.working_dir.starts_with('/') => {
                        script.push_str(
                            "# recorded with the platform default shell; on Windows that is cmd, not sh\n",
                        );
                        ShellKind::PosixSh
                    }
                    ShellKind::Default => ShellKind::PosixSh,
                    recorded => *recorded,
                };
                let invocation = match interpreter {
                    ShellKind::Cmd => Some(("cmd", "/C", "set ", "& ", "")),
                    ShellKind::PowerShell => Some((
                        "powershell",
                        "-Command",
                        "$env:",
                        "$null; ",
                        POWERSHELL_EXIT_EPILOGUE,
                    )),
                    ShellKind::PosixSh | ShellKind::Default => None,
                };
                let quoted = shell_escape(shell_script);
                let command = if let Some((program, flag, unset, separator, epilogue)) = invocation
                {
                    script.push_str(&format!(
                        "if ! command -v {program} >/dev/null 2>&1; then\n  \
                         echo 'faultline: refusing to run: this predicate was recorded for {program}, which is not available here' >&2\n  \
                         exit {REPLAY_REFUSED_EXIT_CODE}\nfi\n"
                    ));
                    // The recorded predicate did not have these settings, so
                    // the recorded shell removes them before running it.
                    let mut settings = String::from("MSYS2_ARG_CONV_EXCL='*'");
                    let mut cleanup = format!("{unset}MSYS2_ARG_CONV_EXCL={separator}");
                    if !unconverted_env.is_empty() {
                        settings.push_str(&format!(" MSYS2_ENV_CONV_EXCL='{unconverted_env}'"));
                        cleanup.push_str(&format!("{unset}MSYS2_ENV_CONV_EXCL={separator}"));
                    }
                    format!(
                        "{settings} timeout {timeout} {program} {flag} '{cleanup}{quoted}{epilogue}'"
                    )
                } else {
                    format!("timeout {timeout} sh -c '{quoted}'")
                };
                // Windows argument quoting turns `"` into `\"`, which cmd does
                // not understand, and cmd ignores text after a line break.
                if interpreter == ShellKind::Cmd && shell_script.contains(['"', '\n', '\r']) {
                    script.push_str(&format!(
                        "echo 'faultline: refusing to run: this cmd predicate contains double quotes or line breaks, which cannot be passed to cmd unchanged from a POSIX shell; run it directly in cmd' >&2\n\
                         exit {REPLAY_REFUSED_EXIT_CODE}\n"
                    ));
                }
                command
            }
        };

        if command.contains(REDACTED) {
            script.push_str(&format!(
                "echo 'faultline: refusing to run: a secret in the recorded predicate was replaced with {REDACTED}; restore it wherever it appears below and remove this check' >&2\n\
                 exit {REPLAY_REFUSED_EXIT_CODE}\n"
            ));
        }

        let mut required_keys = HashSet::new();
        for (key, _) in &env {
            if !redacted_keys.contains(key.as_str())
                || !is_valid_shell_identifier(key)
                || !required_keys.insert(key.as_str())
            {
                continue;
            }
            script.push_str(&format!(
                "if [ -z \"${{{key}+set}}\" ]; then\n  \
                 echo 'faultline: refusing to run: the recorded value of {key} is {REDACTED}; set {key} and rerun' >&2\n  \
                 exit {REPLAY_REFUSED_EXIT_CODE}\nfi\n\
                 echo 'faultline: using {key} from the calling environment; its recorded value is {REDACTED}' >&2\n\
                 export {key}\n"
            ));
        }

        // cd to working directory
        script.push_str(&format!("cd '{}'\n", shell_escape(&self.working_dir)));

        // git checkout
        script.push_str(&format!(
            "git checkout '{}'\n",
            shell_escape(&self.commit.0)
        ));

        // env exports, capsule-level first so probe-level values win
        for (key, value) in &env {
            if !is_valid_shell_identifier(key) {
                script.push_str(&format!(
                    "# skipped invalid env key: {}\n",
                    skipped_key_label(key)
                ));
            } else if !redacted_keys.contains(key.as_str()) {
                script.push_str(&format!("export {}='{}'\n", key, shell_escape(value)));
            }
        }

        script.push_str(&script_prelude);
        // Without the redirect, a predicate that reads standard input could wait
        // for the terminal, or consume the script when it is piped into a shell.
        script.push_str(&command);
        script.push_str(" </dev/null\n");
        script
    }
}

// --- Run Comparison ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunComparison {
    pub left_run_id: String,
    pub right_run_id: String,
    /// Whether the outcome type or its boundary commits differ.
    pub outcome_changed: bool,
    pub confidence_delta: i16,
    pub window_width_delta: i64,
    pub probes_reused: usize,
    pub suspect_paths_added: Vec<String>,
    pub suspect_paths_removed: Vec<String>,
    pub ambiguity_reasons_added: Vec<AmbiguityReason>,
    pub ambiguity_reasons_removed: Vec<AmbiguityReason>,
}

/// Extract the confidence score from a localization outcome.
fn outcome_confidence_score(outcome: &LocalizationOutcome) -> i16 {
    match outcome {
        LocalizationOutcome::FirstBad { confidence, .. } => confidence.score as i16,
        LocalizationOutcome::SuspectWindow { confidence, .. } => confidence.score as i16,
        LocalizationOutcome::Inconclusive { .. } => 0,
    }
}

/// Extract the window width from a localization outcome and sequence.
fn outcome_window_width(outcome: &LocalizationOutcome, sequence: &RevisionSequence) -> i64 {
    match outcome.boundary_pair() {
        Some((lower, upper)) => {
            let lower_idx = sequence
                .revisions
                .iter()
                .position(|c| c == lower)
                .map(|i| i as i64);
            let upper_idx = sequence
                .revisions
                .iter()
                .position(|c| c == upper)
                .map(|i| i as i64);
            match (lower_idx, upper_idx) {
                (Some(l), Some(u)) => (u - l).abs(),
                _ => 0,
            }
        }
        None => sequence.revisions.len() as i64,
    }
}

/// Extract ambiguity reasons from a localization outcome.
fn outcome_ambiguity_reasons(outcome: &LocalizationOutcome) -> Vec<AmbiguityReason> {
    match outcome {
        LocalizationOutcome::SuspectWindow { reasons, .. } => reasons.clone(),
        LocalizationOutcome::Inconclusive { reasons } => reasons.clone(),
        LocalizationOutcome::FirstBad { .. } => vec![],
    }
}

/// Pure function: compare two analysis reports.
/// Never panics — always returns a RunComparison.
pub fn compare_runs(left: &AnalysisReport, right: &AnalysisReport) -> RunComparison {
    // Confidence and ambiguity reasons have their own fields below, and the
    // verification basis only describes probe coverage, so none of them count
    // as a changed outcome.
    let outcome_changed = std::mem::discriminant(&left.outcome)
        != std::mem::discriminant(&right.outcome)
        || left.outcome.boundary_pair() != right.outcome.boundary_pair();

    let left_confidence = outcome_confidence_score(&left.outcome);
    let right_confidence = outcome_confidence_score(&right.outcome);
    let confidence_delta = right_confidence.saturating_sub(left_confidence);

    let left_width = outcome_window_width(&left.outcome, &left.sequence);
    let right_width = outcome_window_width(&right.outcome, &right.sequence);
    let window_width_delta = right_width.saturating_sub(left_width);

    // Count probes reused: matching (commit, class) pairs
    let left_probes: HashSet<(String, String)> = left
        .observations
        .iter()
        .map(|o| {
            (
                o.commit.0.clone(),
                serde_json::to_string(&o.class).unwrap_or_default(),
            )
        })
        .collect();
    let right_probes: HashSet<(String, String)> = right
        .observations
        .iter()
        .map(|o| {
            (
                o.commit.0.clone(),
                serde_json::to_string(&o.class).unwrap_or_default(),
            )
        })
        .collect();
    let probes_reused = left_probes.intersection(&right_probes).count();

    // Suspect paths set diff
    let left_suspect_paths: HashSet<&str> = left
        .suspect_surface
        .iter()
        .map(|s| s.path.as_str())
        .collect();
    let right_suspect_paths: HashSet<&str> = right
        .suspect_surface
        .iter()
        .map(|s| s.path.as_str())
        .collect();
    let mut suspect_paths_added: Vec<String> = right_suspect_paths
        .difference(&left_suspect_paths)
        .map(|s| s.to_string())
        .collect();
    suspect_paths_added.sort();
    let mut suspect_paths_removed: Vec<String> = left_suspect_paths
        .difference(&right_suspect_paths)
        .map(|s| s.to_string())
        .collect();
    suspect_paths_removed.sort();

    // Ambiguity reasons set diff
    let left_reasons: HashSet<String> = outcome_ambiguity_reasons(&left.outcome)
        .iter()
        .map(|r| serde_json::to_string(r).unwrap_or_default())
        .collect();
    let right_reasons: HashSet<String> = outcome_ambiguity_reasons(&right.outcome)
        .iter()
        .map(|r| serde_json::to_string(r).unwrap_or_default())
        .collect();
    let ambiguity_reasons_added: Vec<AmbiguityReason> = right_reasons
        .difference(&left_reasons)
        .filter_map(|s| serde_json::from_str(s).ok())
        .collect();
    let ambiguity_reasons_removed: Vec<AmbiguityReason> = left_reasons
        .difference(&right_reasons)
        .filter_map(|s| serde_json::from_str(s).ok())
        .collect();

    RunComparison {
        left_run_id: left.run_id.clone(),
        right_run_id: right.run_id.clone(),
        outcome_changed,
        confidence_delta,
        window_width_delta,
        probes_reused,
        suspect_paths_added,
        suspect_paths_removed,
        ambiguity_reasons_added,
        ambiguity_reasons_removed,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunHandle {
    pub id: String,
    pub root: PathBuf,
    pub resumed: bool,
    #[serde(default = "default_schema_version")]
    pub schema_version: String,
    #[serde(default)]
    pub tool_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckedOutRevision {
    pub commit: CommitId,
    pub path: PathBuf,
}

// --- Artifact Source ---

/// Source of the loaded report, recorded in provenance.
/// Does NOT store filesystem paths — these are semantic tags only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ArtifactSource {
    ReportJson,
    AnalysisJson,
    DirectFile,
}

// --- Redaction Policy ---

/// Controls what gets redacted in shareable artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RedactionPolicy {
    /// Mask environment variable values with "[REDACTED]".
    pub redact_env: bool,
    /// Scrub secret-like patterns from stdout/stderr and command surfaces.
    pub scrub_secrets: bool,
}

impl RedactionPolicy {
    /// Default policy: redact env values, scrub secrets.
    pub fn default_safe() -> Self {
        Self {
            redact_env: true,
            scrub_secrets: true,
        }
    }

    /// No redaction (--unsafe-include-env + --unsafe-include-output).
    pub fn none() -> Self {
        Self {
            redact_env: false,
            scrub_secrets: false,
        }
    }

    /// Env values exposed, secrets still scrubbed (--unsafe-include-env only).
    pub fn env_exposed() -> Self {
        Self {
            redact_env: false,
            scrub_secrets: true,
        }
    }

    /// Env values redacted, secrets exposed (--unsafe-include-output only).
    pub fn secrets_exposed() -> Self {
        Self {
            redact_env: true,
            scrub_secrets: false,
        }
    }

    /// The policy name string stored in provenance.
    pub fn name(&self) -> &'static str {
        match (self.redact_env, self.scrub_secrets) {
            (true, true) => "default",
            (false, false) => "none",
            (false, true) => "env-exposed",
            (true, false) => "secrets-exposed",
        }
    }
}

// --- Artifact Provenance ---

/// Structured provenance metadata for shareable artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ArtifactProvenance {
    /// Policy name: "default", "none", "env-exposed", "secrets-exposed"
    pub redaction_policy: String,
    /// Whether env variable values were masked with [REDACTED]
    pub env_values_redacted: bool,
    /// Whether stdout/stderr secret patterns were scrubbed
    pub output_scrubbed: bool,
    /// Which file the report was loaded from
    pub artifact_source: Option<ArtifactSource>,
}

/// Current serialized `AnalysisReport` schema version.
///
/// Keep this in sync with `default_schema_version()` and bump it whenever the
/// serialized report contract changes.
pub const ANALYSIS_REPORT_SCHEMA_VERSION: &str = "0.4.0";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(from = "RecordedReport")]
pub struct AnalysisReport {
    #[serde(default = "default_schema_version")]
    pub schema_version: String,
    pub run_id: String,
    pub created_at_epoch_seconds: u64,
    pub request: AnalysisRequest,
    pub sequence: RevisionSequence,
    pub observations: Vec<ProbeObservation>,
    pub outcome: LocalizationOutcome,
    pub changed_paths: Vec<PathChange>,
    pub surface: SurfaceSummary,
    #[serde(default)]
    pub suspect_surface: Vec<SuspectEntry>,
    #[serde(default)]
    pub reproduction_capsules: Vec<ReproductionCapsule>,
    /// Structured provenance metadata. None for reports produced before this change.
    #[serde(default)]
    pub provenance: Option<ArtifactProvenance>,
}

/// On-disk form of [`AnalysisReport`]. It differs only in keeping an absent
/// `basis` distinguishable from a recorded one, because reports written by
/// 0.0.1 have no `basis` and must not load with an invented count.
#[derive(Deserialize)]
struct RecordedReport {
    #[serde(default = "default_schema_version")]
    schema_version: String,
    run_id: String,
    created_at_epoch_seconds: u64,
    request: AnalysisRequest,
    sequence: RevisionSequence,
    observations: Vec<ProbeObservation>,
    outcome: RecordedOutcome,
    changed_paths: Vec<PathChange>,
    surface: SurfaceSummary,
    #[serde(default)]
    suspect_surface: Vec<SuspectEntry>,
    #[serde(default)]
    reproduction_capsules: Vec<ReproductionCapsule>,
    #[serde(default)]
    provenance: Option<ArtifactProvenance>,
}

/// On-disk form of [`LocalizationOutcome`] with an optional `basis`.
#[derive(Deserialize)]
enum RecordedOutcome {
    FirstBad {
        last_good: CommitId,
        first_bad: CommitId,
        confidence: Confidence,
        #[serde(default)]
        basis: Option<BoundaryBasis>,
    },
    SuspectWindow {
        lower_bound_exclusive: CommitId,
        upper_bound_inclusive: CommitId,
        confidence: Confidence,
        reasons: Vec<AmbiguityReason>,
    },
    Inconclusive {
        reasons: Vec<AmbiguityReason>,
    },
}

impl From<RecordedReport> for AnalysisReport {
    fn from(recorded: RecordedReport) -> Self {
        let outcome = match recorded.outcome {
            RecordedOutcome::FirstBad {
                last_good,
                first_bad,
                confidence,
                basis,
            } => LocalizationOutcome::FirstBad {
                last_good,
                first_bad,
                confidence,
                basis: basis.unwrap_or_else(|| {
                    let observed: HashSet<&CommitId> =
                        recorded.observations.iter().map(|o| &o.commit).collect();
                    let unexamined = recorded
                        .sequence
                        .revisions
                        .iter()
                        .filter(|revision| !observed.contains(revision))
                        .count();
                    BoundaryBasis::ObservedAdjacent {
                        unexamined: u32::try_from(unexamined).unwrap_or(u32::MAX),
                    }
                }),
            },
            RecordedOutcome::SuspectWindow {
                lower_bound_exclusive,
                upper_bound_inclusive,
                confidence,
                reasons,
            } => LocalizationOutcome::SuspectWindow {
                lower_bound_exclusive,
                upper_bound_inclusive,
                confidence,
                reasons,
            },
            RecordedOutcome::Inconclusive { reasons } => {
                LocalizationOutcome::Inconclusive { reasons }
            }
        };
        Self {
            schema_version: recorded.schema_version,
            run_id: recorded.run_id,
            created_at_epoch_seconds: recorded.created_at_epoch_seconds,
            request: recorded.request,
            sequence: recorded.sequence,
            observations: recorded.observations,
            outcome,
            changed_paths: recorded.changed_paths,
            surface: recorded.surface,
            suspect_surface: recorded.suspect_surface,
            reproduction_capsules: recorded.reproduction_capsules,
            provenance: recorded.provenance,
        }
    }
}

fn default_schema_version() -> String {
    ANALYSIS_REPORT_SCHEMA_VERSION.to_string()
}

// --- Located Report ---

/// Result of report location resolution.
pub struct LocatedReport {
    pub report: AnalysisReport,
    pub source: ArtifactSource,
    /// Diagnostic messages (e.g., "both files present, chose report.json")
    pub diagnostics: Vec<String>,
}

pub fn stable_hash(data: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in data {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", hash)
}

// --- Secret Scrubber ---

type CompiledSecretPatterns = std::result::Result<Vec<Regex>, regex::Error>;

/// Conservative set of high-confidence secret patterns.
/// Each pattern uses a capture group for the prefix that will be preserved.
static SECRET_PATTERNS: LazyLock<CompiledSecretPatterns> = LazyLock::new(|| {
    Ok(vec![
        // GitHub classic tokens: ghp_, gho_, ghu_, ghs_, ghr_ followed by 36+ alphanumeric
        Regex::new(r"(gh[pousr]_)[A-Za-z0-9]{36,}")?,
        // GitHub fine-grained PATs: github_pat_ followed by 40+ Base62 token body
        Regex::new(r"(github_pat_)[A-Za-z0-9_]{40,}")?,
        // AWS access keys: AKIA followed by 16 uppercase alphanumeric
        Regex::new(r"(AKIA)[A-Z0-9]{16}")?,
        // Google API keys: AIza followed by 35 URL-safe chars
        Regex::new(r"(AIza)[A-Za-z0-9_\-]{35}")?,
        // Stripe secret (sk) and restricted (rk) keys, live or test mode,
        // followed by 24+ alphanumeric. Stripe issues them with an underscore
        // after the prefix; the hyphenated spelling is accepted as well.
        Regex::new(r"((?:sk|rk)[-_](?:live|test)_)[A-Za-z0-9]{24,}")?,
        // Slack tokens: xox[baprs]- followed by 10+ chars (bot/user/app/refresh)
        Regex::new(r"(xox[baprs]-)[A-Za-z0-9-]{10,}")?,
        // Bearer tokens: "Bearer " followed by non-whitespace
        Regex::new(r"(Bearer )\S+")?,
        // password= followed by non-whitespace value
        Regex::new(r"(password=)\S+")?,
        // PEM private key blocks: capture the header, redact the whole block
        Regex::new(
            r"(-----BEGIN [A-Z ]*PRIVATE KEY-----)[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
        )?,
    ])
});

/// Scrub secret-like patterns from a string, replacing matched
/// portions with `[REDACTED]` while preserving the prefix for context.
///
/// The replacement format is `{prefix}[REDACTED]`. If a pattern fails to compile,
/// the entire input is replaced with `[REDACTED]`.
pub fn scrub_secrets(input: &str) -> String {
    let Ok(patterns) = &*SECRET_PATTERNS else {
        return REDACTED.to_owned();
    };
    let mut result = input.to_string();
    for pattern in patterns {
        result = pattern.replace_all(&result, "${1}[REDACTED]").to_string();
    }
    result
}

// --- Redacted Projection Functions ---

/// Apply redaction policy to an AnalysisReport, producing a new report
/// suitable for serialization into shareable artifacts.
///
/// This is a pure function — it does not modify the input report.
pub fn redact_report(report: &AnalysisReport, policy: &RedactionPolicy) -> AnalysisReport {
    let mut redacted = report.clone();

    if policy.redact_env {
        redact_env_pairs(&mut redacted);
    }
    if policy.scrub_secrets {
        scrub_command_and_output_surfaces(&mut redacted);
    }

    // Set provenance fields
    redacted.provenance = Some(ArtifactProvenance {
        redaction_policy: policy.name().to_string(),
        env_values_redacted: policy.redact_env,
        output_scrubbed: policy.scrub_secrets,
        artifact_source: None, // set by caller if known
    });

    redacted
}

/// Replace all env values with "[REDACTED]" in probe specs,
/// reproduction capsules, and the request's probe spec env.
fn redact_env_pairs(report: &mut AnalysisReport) {
    // Redact the request's probe spec env
    redact_probe_spec_env(&mut report.request.probe);

    // Redact reproduction capsule env pairs
    for capsule in &mut report.reproduction_capsules {
        for pair in &mut capsule.env {
            pair.1 = REDACTED.to_string();
        }
        // Also redact the capsule's predicate probe spec env
        redact_probe_spec_env(&mut capsule.predicate);
    }
}

/// Apply a redaction policy to one probe specification before it is written
/// to a shareable artifact other than an [`AnalysisReport`].
pub fn redact_probe_spec(probe: &mut ProbeSpec, policy: &RedactionPolicy) {
    if policy.redact_env {
        redact_probe_spec_env(probe);
    }
    if policy.scrub_secrets {
        scrub_probe_spec_surfaces(probe);
    }
}

/// Redact env values within a ProbeSpec (both Exec and Shell variants).
fn redact_probe_spec_env(probe: &mut ProbeSpec) {
    match probe {
        ProbeSpec::Exec { env, .. } => {
            for pair in env.iter_mut() {
                pair.1 = REDACTED.to_string();
            }
        }
        ProbeSpec::Shell { env, .. } => {
            for pair in env.iter_mut() {
                pair.1 = REDACTED.to_string();
            }
        }
    }
}

/// Scrub secret patterns from all free-text command surfaces
/// and observation stdout/stderr fields.
///
/// Surfaces scrubbed:
/// - ProbeSpec::Shell.script
/// - ProbeSpec::Exec.program
/// - ProbeSpec::Exec.args (each element)
/// - ProbeObservation.probe_command
/// - ProbeObservation.stdout
/// - ProbeObservation.stderr
/// - AnalysisReport.changed_paths, surface and suspect_surface path text
///
/// NOT scrubbed (too noisy / not a realistic leak vector):
/// - ProbeObservation.working_dir
/// - AnalysisRequest.repo_root
/// - SuspectEntry.priority_score / surface_kind / change_status (structural)
fn scrub_command_and_output_surfaces(report: &mut AnalysisReport) {
    // Scrub the request's probe spec command surfaces
    scrub_probe_spec_surfaces(&mut report.request.probe);

    // Scrub observation fields
    for obs in &mut report.observations {
        obs.probe_command = scrub_secrets(&obs.probe_command);
        obs.stdout = scrub_secrets(&obs.stdout);
        obs.stderr = scrub_secrets(&obs.stderr);
    }

    // Scrub reproduction capsule predicate command surfaces
    for capsule in &mut report.reproduction_capsules {
        scrub_probe_spec_surfaces(&mut capsule.predicate);
    }

    // The same path text appears in the change list and the surface summary.
    for change in &mut report.changed_paths {
        change.path = scrub_secrets(&change.path);
    }
    for bucket in &mut report.surface.buckets {
        bucket.name = scrub_secrets(&bucket.name);
        for path in &mut bucket.paths {
            *path = scrub_secrets(path);
        }
    }
    for path in &mut report.surface.execution_surfaces {
        *path = scrub_secrets(path);
    }

    // Scrub suspect-surface free-text fields that render into artifacts.
    // `path` and `owner_hint` are operator/tool-derived strings that could
    // carry secret-like content; scrub them so they never reach shareable
    // output. `priority_score`, `surface_kind`, `change_status`, and
    // `is_execution_surface` are structural and not scrub targets.
    for entry in &mut report.suspect_surface {
        entry.path = scrub_secrets(&entry.path);
        if let Some(hint) = entry.owner_hint.take() {
            entry.owner_hint = Some(scrub_secrets(&hint));
        }
    }
}

/// Scrub secret patterns from command surfaces within a ProbeSpec.
fn scrub_probe_spec_surfaces(probe: &mut ProbeSpec) {
    match probe {
        ProbeSpec::Exec { program, args, .. } => {
            *program = scrub_secrets(program);
            for arg in args.iter_mut() {
                *arg = scrub_secrets(arg);
            }
        }
        ProbeSpec::Shell { script, .. } => {
            *script = scrub_secrets(script);
        }
    }
}

pub fn now_epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use faultline_codes::{AmbiguityReason, ObservationClass, ProbeKind};
    use proptest::prelude::*;

    // --- Derive trait verification ---

    fn assert_serialize_deserialize_debug_clone_partialeq_eq<
        T: Serialize + for<'de> Deserialize<'de> + std::fmt::Debug + Clone + PartialEq + Eq,
    >(
        _val: &T,
    ) {
    }

    fn assert_serialize_deserialize_debug_clone_partialeq<
        T: Serialize + for<'de> Deserialize<'de> + std::fmt::Debug + Clone + PartialEq,
    >(
        _val: &T,
    ) {
    }

    fn sample_probe_spec() -> ProbeSpec {
        ProbeSpec::Exec {
            kind: ProbeKind::Test,
            program: "cargo".into(),
            args: vec!["test".into()],
            env: vec![],
            timeout_seconds: 300,
        }
    }

    fn sample_analysis_request() -> AnalysisRequest {
        AnalysisRequest {
            repo_root: PathBuf::from("/tmp/repo"),
            good: RevisionSpec("abc123".into()),
            bad: RevisionSpec("def456".into()),
            history_mode: HistoryMode::AncestryPath,
            probe: sample_probe_spec(),
            policy: SearchPolicy::default(),
        }
    }

    fn sample_report() -> AnalysisReport {
        AnalysisReport {
            schema_version: "0.1.0".into(),
            run_id: "run-1".into(),
            created_at_epoch_seconds: 1700000000,
            request: sample_analysis_request(),
            sequence: RevisionSequence {
                revisions: vec![CommitId("abc123".into()), CommitId("def456".into())],
            },
            observations: vec![ProbeObservation {
                commit: CommitId("abc123".into()),
                class: ObservationClass::Pass,
                kind: ProbeKind::Test,
                exit_code: Some(0),
                timed_out: false,
                duration_ms: 100,
                stdout: "ok".into(),
                stderr: String::new(),
                sequence_index: 0,
                signal_number: None,
                probe_command: String::new(),
                working_dir: String::new(),
                flake_signal: None,
            }],
            outcome: LocalizationOutcome::FirstBad {
                last_good: CommitId("abc123".into()),
                first_bad: CommitId("def456".into()),
                confidence: Confidence::high(),
                basis: BoundaryBasis::ObservedAdjacent { unexamined: 0 },
            },
            changed_paths: vec![PathChange {
                status: ChangeStatus::Modified,
                path: "src/main.rs".into(),
            }],
            surface: SurfaceSummary {
                total_changes: 1,
                buckets: vec![SubsystemBucket {
                    name: "src".into(),
                    change_count: 1,
                    paths: vec!["src/main.rs".into()],
                    surface_kinds: vec!["source".into()],
                }],
                execution_surfaces: vec![],
            },
            suspect_surface: vec![],
            reproduction_capsules: vec![],
            provenance: None,
        }
    }

    #[test]
    fn all_types_derive_required_traits() {
        assert_serialize_deserialize_debug_clone_partialeq_eq(&CommitId("a".into()));
        assert_serialize_deserialize_debug_clone_partialeq_eq(&RevisionSpec("a".into()));
        assert_serialize_deserialize_debug_clone_partialeq_eq(&HistoryMode::AncestryPath);
        assert_serialize_deserialize_debug_clone_partialeq_eq(&sample_probe_spec());
        assert_serialize_deserialize_debug_clone_partialeq(&SearchPolicy::default());
        assert_serialize_deserialize_debug_clone_partialeq(&sample_analysis_request());
        assert_serialize_deserialize_debug_clone_partialeq_eq(&RevisionSequence {
            revisions: vec![],
        });
        assert_serialize_deserialize_debug_clone_partialeq_eq(&ProbeObservation {
            commit: CommitId("a".into()),
            class: ObservationClass::Pass,
            kind: ProbeKind::Custom,
            exit_code: Some(0),
            timed_out: false,
            duration_ms: 0,
            stdout: String::new(),
            stderr: String::new(),
            sequence_index: 0,
            signal_number: None,
            probe_command: String::new(),
            working_dir: String::new(),
            flake_signal: None,
        });
        assert_serialize_deserialize_debug_clone_partialeq_eq(&Confidence::high());
        assert_serialize_deserialize_debug_clone_partialeq_eq(&LocalizationOutcome::Inconclusive {
            reasons: vec![AmbiguityReason::MissingPassBoundary],
        });
        assert_serialize_deserialize_debug_clone_partialeq_eq(&PathChange {
            status: ChangeStatus::Added,
            path: "f".into(),
        });
        assert_serialize_deserialize_debug_clone_partialeq_eq(&SubsystemBucket {
            name: "src".into(),
            change_count: 0,
            paths: vec![],
            surface_kinds: vec![],
        });
        assert_serialize_deserialize_debug_clone_partialeq_eq(&SurfaceSummary {
            total_changes: 0,
            buckets: vec![],
            execution_surfaces: vec![],
        });
        assert_serialize_deserialize_debug_clone_partialeq_eq(&RunHandle {
            id: "r".into(),
            root: PathBuf::from("/tmp"),
            resumed: false,
            schema_version: "0.1.0".into(),
            tool_version: "0.1.0".into(),
        });
        assert_serialize_deserialize_debug_clone_partialeq_eq(&CheckedOutRevision {
            commit: CommitId("a".into()),
            path: PathBuf::from("/tmp"),
        });
        assert_serialize_deserialize_debug_clone_partialeq(&sample_report());

        // New types from v0.1 product sharpening
        assert_serialize_deserialize_debug_clone_partialeq_eq(&SuspectEntry {
            path: "src/main.rs".into(),
            priority_score: 100,
            surface_kind: "source".into(),
            change_status: ChangeStatus::Modified,
            is_execution_surface: false,
            owner_hint: Some("alice".into()),
        });
        assert_serialize_deserialize_debug_clone_partialeq_eq(&FlakeSignal {
            total_runs: 3,
            pass_count: 2,
            fail_count: 1,
            skip_count: 0,
            indeterminate_count: 0,
            is_stable: true,
        });
        assert_serialize_deserialize_debug_clone_partialeq_eq(&ReproductionCapsule {
            commit: CommitId("abc123".into()),
            predicate: sample_probe_spec(),
            env: vec![("KEY".into(), "val".into())],
            working_dir: "/tmp/repo".into(),
            timeout_seconds: 300,
        });
        assert_serialize_deserialize_debug_clone_partialeq_eq(&RunComparison {
            left_run_id: "run-1".into(),
            right_run_id: "run-2".into(),
            outcome_changed: false,
            confidence_delta: 0,
            window_width_delta: 0,
            probes_reused: 0,
            suspect_paths_added: vec![],
            suspect_paths_removed: vec![],
            ambiguity_reasons_added: vec![],
            ambiguity_reasons_removed: vec![],
        });

        // Artifact hardening types
        assert_serialize_deserialize_debug_clone_partialeq_eq(&ArtifactSource::ReportJson);
        assert_serialize_deserialize_debug_clone_partialeq_eq(&ArtifactSource::AnalysisJson);
        assert_serialize_deserialize_debug_clone_partialeq_eq(&ArtifactSource::DirectFile);
        assert_serialize_deserialize_debug_clone_partialeq_eq(&RedactionPolicy::default_safe());
    }

    // --- RedactionPolicy ---

    #[test]
    fn redaction_policy_default_safe() {
        let policy = RedactionPolicy::default_safe();
        assert!(policy.redact_env);
        assert!(policy.scrub_secrets);
        assert_eq!(policy.name(), "default");
    }

    #[test]
    fn redaction_policy_none() {
        let policy = RedactionPolicy::none();
        assert!(!policy.redact_env);
        assert!(!policy.scrub_secrets);
        assert_eq!(policy.name(), "none");
    }

    #[test]
    fn redaction_policy_env_exposed() {
        let policy = RedactionPolicy::env_exposed();
        assert!(!policy.redact_env);
        assert!(policy.scrub_secrets);
        assert_eq!(policy.name(), "env-exposed");
    }

    #[test]
    fn redaction_policy_secrets_exposed() {
        let policy = RedactionPolicy::secrets_exposed();
        assert!(policy.redact_env);
        assert!(!policy.scrub_secrets);
        assert_eq!(policy.name(), "secrets-exposed");
    }

    #[test]
    fn redaction_policy_serialization_roundtrip() -> serde_json::Result<()> {
        let policy = RedactionPolicy::default_safe();
        let json = serde_json::to_string(&policy)?;
        let deserialized: RedactionPolicy = serde_json::from_str(&json)?;
        assert_eq!(policy, deserialized);
        Ok(())
    }

    // --- stable_hash ---

    #[test]
    fn stable_hash_deterministic() {
        let a = stable_hash(b"hello world");
        let b = stable_hash(b"hello world");
        assert_eq!(a, b);
    }

    #[test]
    fn stable_hash_different_inputs_differ() {
        let a = stable_hash(b"hello");
        let b = stable_hash(b"world");
        assert_ne!(a, b);
    }

    #[test]
    fn stable_hash_returns_16_hex_chars() {
        let h = stable_hash(b"test");
        assert_eq!(h.len(), 16);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
    }

    // --- now_epoch_seconds ---

    #[test]
    fn now_epoch_seconds_returns_reasonable_value() {
        let ts = now_epoch_seconds();
        // Should be after 2020-01-01 and before 2100-01-01
        assert!(ts > 1_577_836_800);
        assert!(ts < 4_102_444_800);
    }

    // --- ProbeSpec::fingerprint ---

    #[test]
    fn probe_spec_fingerprint_deterministic() {
        let spec = sample_probe_spec();
        assert_eq!(spec.fingerprint(), spec.fingerprint());
    }

    #[test]
    fn probe_spec_fingerprint_differs_for_different_specs() {
        let exec = sample_probe_spec();
        let shell = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::Default,
            script: "echo hi".into(),
            env: vec![],
            timeout_seconds: 60,
        };
        assert_ne!(exec.fingerprint(), shell.fingerprint());
    }

    // --- AnalysisRequest::fingerprint ---

    #[test]
    fn analysis_request_fingerprint_deterministic() {
        let req = sample_analysis_request();
        assert_eq!(req.fingerprint(), req.fingerprint());
    }

    #[test]
    fn analysis_request_fingerprint_differs_for_different_requests() {
        let req1 = sample_analysis_request();
        let mut req2 = sample_analysis_request();
        req2.good = RevisionSpec("zzz999".into());
        assert_ne!(req1.fingerprint(), req2.fingerprint());
    }

    // --- LocalizationOutcome::boundary_pair ---

    #[test]
    fn boundary_pair_first_bad() {
        let outcome = LocalizationOutcome::FirstBad {
            last_good: CommitId("good".into()),
            first_bad: CommitId("bad".into()),
            confidence: Confidence::high(),
            basis: BoundaryBasis::ObservedAdjacent { unexamined: 0 },
        };
        let pair = outcome.boundary_pair();
        assert_eq!(
            pair,
            Some((&CommitId("good".into()), &CommitId("bad".into())))
        );
    }

    #[test]
    fn boundary_pair_suspect_window() {
        let outcome = LocalizationOutcome::SuspectWindow {
            lower_bound_exclusive: CommitId("lower".into()),
            upper_bound_inclusive: CommitId("upper".into()),
            confidence: Confidence::medium(),
            reasons: vec![AmbiguityReason::SkippedRevision],
        };
        let pair = outcome.boundary_pair();
        assert_eq!(
            pair,
            Some((&CommitId("lower".into()), &CommitId("upper".into())))
        );
    }

    #[test]
    fn boundary_pair_inconclusive_returns_none() {
        let outcome = LocalizationOutcome::Inconclusive {
            reasons: vec![AmbiguityReason::MissingPassBoundary],
        };
        assert_eq!(outcome.boundary_pair(), None);
    }

    // --- Confidence constructors ---

    #[test]
    fn confidence_high() {
        let c = Confidence::high();
        assert_eq!(c.score, 95);
        assert_eq!(c.label, "high");
    }

    #[test]
    fn confidence_medium() {
        let c = Confidence::medium();
        assert_eq!(c.score, 65);
        assert_eq!(c.label, "medium");
    }

    #[test]
    fn confidence_low() {
        let c = Confidence::low();
        assert_eq!(c.score, 25);
        assert_eq!(c.label, "low");
    }

    // --- SearchPolicy default ---

    #[test]
    fn search_policy_default() {
        let p = SearchPolicy::default();
        assert_eq!(p.max_probes, 64);
    }

    // --- CommitId Display ---

    #[test]
    fn commit_id_display() {
        let c = CommitId("abc123".into());
        assert_eq!(format!("{}", c), "abc123");
    }

    // --- RevisionSequence helpers ---

    #[test]
    fn revision_sequence_len_and_is_empty() {
        let empty = RevisionSequence { revisions: vec![] };
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);

        let non_empty = RevisionSequence {
            revisions: vec![CommitId("a".into())],
        };
        assert!(!non_empty.is_empty());
        assert_eq!(non_empty.len(), 1);
    }

    // --- FaultlineError variants and From impls ---

    #[test]
    fn faultline_error_from_io() -> std::result::Result<(), &'static str> {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "not found");
        let err = FaultlineError::from(io_err);
        match err {
            FaultlineError::Io(msg) => assert!(msg.contains("not found")),
            _ => return Err("expected Io variant"),
        }
        Ok(())
    }

    #[test]
    fn faultline_error_from_serde_json() -> std::result::Result<(), &'static str> {
        let json_err = serde_json::from_str::<String>("not json")
            .err()
            .ok_or("invalid JSON unexpectedly deserialized")?;
        let err = FaultlineError::from(json_err);
        match err {
            FaultlineError::Serde(msg) => assert!(!msg.is_empty()),
            _ => return Err("expected Serde variant"),
        }
        Ok(())
    }

    #[test]
    fn faultline_error_display() {
        let err = FaultlineError::InvalidInput("bad arg".into());
        assert_eq!(format!("{}", err), "invalid input: bad arg");

        let err = FaultlineError::InvalidBoundary("mismatch".into());
        assert_eq!(format!("{}", err), "invalid boundary: mismatch");

        let err = FaultlineError::Git("failed".into());
        assert_eq!(format!("{}", err), "git error: failed");

        let err = FaultlineError::Probe("timeout".into());
        assert_eq!(format!("{}", err), "probe error: timeout");

        let err = FaultlineError::Store("corrupt".into());
        assert_eq!(format!("{}", err), "store error: corrupt");

        let err = FaultlineError::Render("template".into());
        assert_eq!(format!("{}", err), "render error: template");

        let err = FaultlineError::Domain("logic".into());
        assert_eq!(format!("{}", err), "domain error: logic");

        let err = FaultlineError::Io("disk".into());
        assert_eq!(format!("{}", err), "i/o error: disk");

        let err = FaultlineError::Serde("parse".into());
        assert_eq!(format!("{}", err), "serialization error: parse");
    }

    // --- FlakePolicy default ---

    #[test]
    fn flake_policy_default() {
        let p = FlakePolicy::default();
        assert_eq!(p.retries, 0);
        assert!((p.stability_threshold - 1.0).abs() < f64::EPSILON);
    }

    // --- ReproductionCapsule::to_shell_script ---

    #[test]
    fn to_shell_script_exec_variant() {
        let capsule = ReproductionCapsule {
            commit: CommitId("abc123".into()),
            predicate: ProbeSpec::Exec {
                kind: ProbeKind::Test,
                program: "cargo".into(),
                args: vec!["test".into(), "--release".into()],
                env: vec![("RUST_LOG".into(), "debug".into())],
                timeout_seconds: 300,
            },
            env: vec![("CI".into(), "true".into())],
            working_dir: "/tmp/repo".into(),
            timeout_seconds: 300,
        };
        // to_shell_script() uses default_safe() which redacts env values
        let script = capsule.to_shell_script();
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(script.contains("set -e"));
        assert!(script.contains("cd '/tmp/repo'"));
        assert!(script.contains("git checkout 'abc123'"));
        assert!(!script.contains("='[REDACTED]'"));
        assert!(script.contains("the recorded value of CI is [REDACTED]; set CI and rerun"));
        assert!(
            script.contains("the recorded value of RUST_LOG is [REDACTED]; set RUST_LOG and rerun")
        );
        assert!(script.contains("timeout 300"));
        assert!(script.contains("'cargo' 'test' '--release'"));
    }

    #[test]
    fn to_shell_script_shell_variant() {
        let capsule = ReproductionCapsule {
            commit: CommitId("def456".into()),
            predicate: ProbeSpec::Shell {
                kind: ProbeKind::Custom,
                shell: ShellKind::PosixSh,
                script: "make test".into(),
                env: vec![],
                timeout_seconds: 60,
            },
            env: vec![],
            working_dir: "/home/user/project".into(),
            timeout_seconds: 60,
        };
        let script = capsule.to_shell_script();
        assert!(script.contains("cd '/home/user/project'"));
        assert!(script.contains("git checkout 'def456'"));
        assert!(script.contains("timeout 60 sh -c 'make test'"));
    }

    #[test]
    fn to_shell_script_escapes_single_quotes() {
        let capsule = ReproductionCapsule {
            commit: CommitId("abc".into()),
            predicate: ProbeSpec::Shell {
                kind: ProbeKind::Custom,
                shell: ShellKind::Default,
                script: "echo 'hello world'".into(),
                env: vec![],
                timeout_seconds: 30,
            },
            env: vec![("VAR".into(), "it's a test".into())],
            working_dir: "/tmp/it's here".into(),
            timeout_seconds: 30,
        };
        // to_shell_script() uses default_safe() which redacts env values
        let script = capsule.to_shell_script();
        assert!(script.contains("cd '/tmp/it'\\''s here'"));
        assert!(!script.contains("='[REDACTED]'"));
        assert!(script.contains("the recorded value of VAR is [REDACTED]; set VAR and rerun"));
        assert!(script.contains("sh -c 'echo '\\''hello world'\\'''"));
    }

    // --- ReproductionCapsule::to_shell_script_with_policy ---

    #[test]
    fn to_shell_script_with_policy_none_shows_raw_values() {
        let capsule = ReproductionCapsule {
            commit: CommitId("abc123".into()),
            predicate: ProbeSpec::Exec {
                kind: ProbeKind::Test,
                program: "cargo".into(),
                args: vec!["test".into()],
                env: vec![("RUST_LOG".into(), "debug".into())],
                timeout_seconds: 300,
            },
            env: vec![("CI".into(), "true".into())],
            working_dir: "/tmp/repo".into(),
            timeout_seconds: 300,
        };
        let script = capsule.to_shell_script_with_policy(&RedactionPolicy::none());
        assert!(script.contains("export CI='true'"));
        assert!(script.contains("export RUST_LOG='debug'"));
        assert!(script.contains("'cargo' 'test'"));
    }

    #[test]
    fn to_shell_script_with_policy_none_preserves_single_quote_escaping() {
        let capsule = ReproductionCapsule {
            commit: CommitId("abc".into()),
            predicate: ProbeSpec::Shell {
                kind: ProbeKind::Custom,
                shell: ShellKind::Default,
                script: "echo 'hello world'".into(),
                env: vec![],
                timeout_seconds: 30,
            },
            env: vec![("VAR".into(), "it's a test".into())],
            working_dir: "/tmp/it's here".into(),
            timeout_seconds: 30,
        };
        let script = capsule.to_shell_script_with_policy(&RedactionPolicy::none());
        assert!(script.contains("cd '/tmp/it'\\''s here'"));
        assert!(script.contains("export VAR='it'\\''s a test'"));
        assert!(script.contains("sh -c 'echo '\\''hello world'\\'''"));
    }

    #[test]
    fn to_shell_script_with_policy_skips_invalid_env_keys() {
        let capsule = ReproductionCapsule {
            commit: CommitId("abc".into()),
            predicate: ProbeSpec::Exec {
                kind: ProbeKind::Test,
                program: "cargo".into(),
                args: vec!["test".into()],
                env: vec![
                    ("1INVALID".into(), "val".into()),
                    ("VALID_KEY".into(), "val2".into()),
                ],
                timeout_seconds: 60,
            },
            env: vec![
                ("GOOD_KEY".into(), "val".into()),
                ("bad-key".into(), "val".into()),
                ("".into(), "val".into()),
                ("_ok".into(), "val".into()),
            ],
            working_dir: "/tmp".into(),
            timeout_seconds: 60,
        };
        let script = capsule.to_shell_script_with_policy(&RedactionPolicy::none());
        assert!(script.contains("export GOOD_KEY='val'"));
        assert!(script.contains("# skipped invalid env key: bad-key"));
        assert!(script.contains("# skipped invalid env key: "));
        assert!(script.contains("export _ok='val'"));
        assert!(script.contains("# skipped invalid env key: 1INVALID"));
        assert!(script.contains("export VALID_KEY='val2'"));
    }

    #[test]
    fn to_shell_script_invalid_env_key_cannot_inject_lines() {
        let capsule = ReproductionCapsule {
            commit: CommitId("abc".into()),
            predicate: ProbeSpec::Exec {
                kind: ProbeKind::Test,
                program: "cargo".into(),
                args: vec!["test".into()],
                env: vec![],
                timeout_seconds: 60,
            },
            env: vec![("bad\nkey = injected".into(), "val".into())],
            working_dir: "/tmp".into(),
            timeout_seconds: 60,
        };
        let script = capsule.to_shell_script_with_policy(&RedactionPolicy::none());
        assert!(script.contains("# skipped invalid env key: bad key = injected"));
        assert!(
            !script.lines().any(|line| line == "key = injected"),
            "newline in env key must not create a new script line: {script}"
        );
    }

    #[test]
    fn to_shell_script_with_policy_scrubs_secrets_in_shell_script() {
        let capsule = ReproductionCapsule {
            commit: CommitId("abc".into()),
            predicate: ProbeSpec::Shell {
                kind: ProbeKind::Custom,
                shell: ShellKind::Default,
                script: "curl -H 'Bearer my_secret_token' https://api.example.com".into(),
                env: vec![],
                timeout_seconds: 30,
            },
            env: vec![],
            working_dir: "/tmp".into(),
            timeout_seconds: 30,
        };
        let script = capsule.to_shell_script_with_policy(&RedactionPolicy::default_safe());
        assert!(script.contains("Bearer [REDACTED]"));
        assert!(!script.contains("my_secret_token"));
    }

    #[test]
    fn to_shell_script_with_policy_no_scrub_when_disabled() {
        let capsule = ReproductionCapsule {
            commit: CommitId("abc".into()),
            predicate: ProbeSpec::Shell {
                kind: ProbeKind::Custom,
                shell: ShellKind::Default,
                script: "curl -H 'Bearer my_secret_token' https://api.example.com".into(),
                env: vec![],
                timeout_seconds: 30,
            },
            env: vec![],
            working_dir: "/tmp".into(),
            timeout_seconds: 30,
        };
        let script = capsule.to_shell_script_with_policy(&RedactionPolicy::secrets_exposed());
        assert!(script.contains("my_secret_token"));
    }

    #[test]
    fn to_shell_script_with_policy_scrubs_exec_program_and_args() {
        let capsule = ReproductionCapsule {
            commit: CommitId("abc".into()),
            predicate: ProbeSpec::Exec {
                kind: ProbeKind::Custom,
                program: "./password=program_secret".into(),
                args: vec!["-H".into(), "Authorization: Bearer arg_secret".into()],
                env: vec![],
                timeout_seconds: 30,
            },
            env: vec![],
            working_dir: "/tmp".into(),
            timeout_seconds: 30,
        };
        let safe = capsule.to_shell_script_with_policy(&RedactionPolicy::default_safe());
        assert!(!safe.contains("program_secret"), "{safe}");
        assert!(!safe.contains("arg_secret"), "{safe}");
        assert!(
            safe.contains("'Authorization: Bearer [REDACTED]'"),
            "{safe}"
        );

        let raw = capsule.to_shell_script_with_policy(&RedactionPolicy::none());
        assert!(
            raw.contains("'./password=program_secret' '-H' 'Authorization: Bearer arg_secret'"),
            "{raw}"
        );
        assert!(!raw.contains("refusing to run"), "{raw}");
    }

    #[test]
    fn to_shell_script_never_exports_an_already_redacted_value() {
        let capsule = ReproductionCapsule {
            commit: CommitId("abc".into()),
            predicate: ProbeSpec::Shell {
                kind: ProbeKind::Custom,
                shell: ShellKind::PosixSh,
                script: "make test".into(),
                env: vec![("MODE".into(), "[REDACTED]".into())],
                timeout_seconds: 30,
            },
            env: vec![
                ("MODE".into(), "stale".into()),
                ("CI".into(), "true".into()),
            ],
            working_dir: "/tmp".into(),
            timeout_seconds: 30,
        };
        // Raw values were requested, but the report no longer holds MODE.
        let script = capsule.to_shell_script_with_policy(&RedactionPolicy::none());
        assert!(!script.contains("export MODE="), "{script}");
        assert!(script.contains("set MODE and rerun"), "{script}");
        assert!(script.contains("export CI='true'"), "{script}");
    }

    #[test]
    fn to_shell_script_follows_recorded_shell_kind() {
        let render = |shell, working_dir: &str, shell_script: &str| {
            ReproductionCapsule {
                commit: CommitId("abc".into()),
                predicate: ProbeSpec::Shell {
                    kind: ProbeKind::Custom,
                    shell,
                    script: shell_script.into(),
                    env: vec![],
                    timeout_seconds: 30,
                },
                env: vec![],
                working_dir: working_dir.into(),
                timeout_seconds: 30,
            }
            .to_shell_script()
        };
        let posix = "\ntimeout 30 sh -c 'exit 1' </dev/null\n";
        // The setting that keeps `/C` intact is removed before the predicate.
        let cmd = "\nMSYS2_ARG_CONV_EXCL='*' timeout 30 cmd /C 'set MSYS2_ARG_CONV_EXCL=& exit 1' </dev/null\n";
        // The epilogue is what makes a native 125 replay as 125 instead of 1.
        let powershell = "\nMSYS2_ARG_CONV_EXCL='*' timeout 30 powershell -Command '$env:MSYS2_ARG_CONV_EXCL=$null; exit 1\nif (-not $?) { if ($LASTEXITCODE) { $Host.SetShouldExit($LASTEXITCODE) } else { $Host.SetShouldExit(1) } }' </dev/null\n";
        for (shell, working_dir, expected) in [
            (ShellKind::PosixSh, "/repo", posix),
            (ShellKind::PosixSh, r"C:\repo", posix),
            (ShellKind::Default, "/repo", posix),
            (ShellKind::Default, ".", posix),
            (ShellKind::Default, r"C:\repo", cmd),
            (ShellKind::Default, r"\\server\share", cmd),
            (ShellKind::Cmd, "/repo", cmd),
            (ShellKind::PowerShell, "/repo", powershell),
        ] {
            let script = render(shell, working_dir, "exit 1");
            assert!(
                script.contains(expected),
                "{shell:?} in {working_dir}: {script}"
            );
            assert!(
                !script.contains("cannot be passed"),
                "{shell:?} in {working_dir}: {script}"
            );
        }

        // An unknown platform is stated rather than silently assumed.
        assert!(render(ShellKind::Default, ".", "exit 1").contains("# recorded with the platform"));
        // cmd cannot receive double quotes or line breaks from a POSIX shell.
        for unfaithful in ["type \"a b\"", "echo a\necho b"] {
            assert!(render(ShellKind::Cmd, "/repo", unfaithful).contains("cannot be passed"));
            assert!(
                !render(ShellKind::PowerShell, "/repo", unfaithful).contains("cannot be passed")
            );
        }
    }

    #[test]
    fn to_shell_script_protects_posix_looking_values_from_git_bash() {
        let env: Vec<(String, String)> = [
            ("BASE", "/api"),
            ("MODE", "fast"),
            ("Path", "/opt/bin"),
            ("bad;key", "/x"),
        ]
        .map(|(key, value)| (key.into(), value.into()))
        .into();
        let render = |predicate: ProbeSpec, working_dir: &str, policy: &RedactionPolicy| {
            ReproductionCapsule {
                commit: CommitId("abc".into()),
                predicate,
                env: vec![],
                working_dir: working_dir.into(),
                timeout_seconds: 30,
            }
            .to_shell_script_with_policy(policy)
        };
        let shell = |shell| ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell,
            script: "exit 1".into(),
            env: env.clone(),
            timeout_seconds: 30,
        };
        let exec = |args: &[&str], env: &[(String, String)]| ProbeSpec::Exec {
            kind: ProbeKind::Custom,
            program: "msbuild".into(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            env: env.to_vec(),
            timeout_seconds: 30,
        };
        let raw = RedactionPolicy::none();

        let cmd = render(shell(ShellKind::Cmd), r"C:\repo", &raw);
        assert!(
            cmd.ends_with(
                "\nMSYS2_ARG_CONV_EXCL='*' MSYS2_ENV_CONV_EXCL='BASE=' timeout 30 cmd /C 'set MSYS2_ARG_CONV_EXCL=& set MSYS2_ENV_CONV_EXCL=& exit 1' </dev/null\n"
            ),
            "{cmd}"
        );
        let powershell = render(shell(ShellKind::PowerShell), r"C:\repo", &raw);
        assert!(
            powershell.ends_with(
                " MSYS2_ENV_CONV_EXCL='BASE=' timeout 30 powershell -Command '$env:MSYS2_ARG_CONV_EXCL=$null; $env:MSYS2_ENV_CONV_EXCL=$null; exit 1\nif (-not $?) { if ($LASTEXITCODE) { $Host.SetShouldExit($LASTEXITCODE) } else { $Host.SetShouldExit(1) } }' </dev/null\n"
            ),
            "{powershell}"
        );
        // A value the caller must supply is unknown, so it is always listed.
        let redacted = render(
            shell(ShellKind::Cmd),
            r"C:\repo",
            &RedactionPolicy::default_safe(),
        );
        assert!(
            redacted.contains("MSYS2_ENV_CONV_EXCL='BASE=;MODE=' "),
            "{redacted}"
        );

        // Direct programs: only the affected values are listed.
        for working_dir in [r"C:\repo", "."] {
            let script = render(exec(&["/t:Test", "it's/x", "-v"], &env), working_dir, &raw);
            assert!(
                script.contains(
                    "*) export MSYS2_ARG_CONV_EXCL='/t:Test;it'\\''s/x' MSYS2_ENV_CONV_EXCL='BASE=' ;;\nesac\ntimeout 30 'msbuild' '/t:Test' "
                ),
                "{script}"
            );
        }
        let leading_separator = render(exec(&[";/x"], &[]), r"C:\repo", &raw);
        assert!(
            leading_separator.contains("MSYS2_ARG_CONV_EXCL='*' MSYS2_ENV_CONV_EXCL='' "),
            "{leading_separator}"
        );
        for (args, working_dir) in [(["-v"], r"C:\repo"), (["/t:Test"], "/repo")] {
            let script = render(exec(&args, &[]), working_dir, &raw);
            assert!(!script.contains("MSYS2"), "{script}");
        }
    }

    // --- is_valid_shell_identifier ---

    #[test]
    fn is_valid_shell_identifier_valid_cases() {
        assert!(is_valid_shell_identifier("HOME"));
        assert!(is_valid_shell_identifier("_private"));
        assert!(is_valid_shell_identifier("a"));
        assert!(is_valid_shell_identifier("MY_VAR_123"));
        assert!(is_valid_shell_identifier("_"));
        assert!(is_valid_shell_identifier("_0"));
        assert!(is_valid_shell_identifier("A1B2C3"));
    }

    #[test]
    fn is_valid_shell_identifier_invalid_cases() {
        assert!(!is_valid_shell_identifier(""));
        assert!(!is_valid_shell_identifier("1STARTS_WITH_DIGIT"));
        assert!(!is_valid_shell_identifier("has-dash"));
        assert!(!is_valid_shell_identifier("has space"));
        assert!(!is_valid_shell_identifier("has.dot"));
        assert!(!is_valid_shell_identifier("0"));
        assert!(!is_valid_shell_identifier("123"));
        assert!(!is_valid_shell_identifier("a=b"));
    }

    // --- compare_runs ---

    #[test]
    fn compare_runs_self_comparison_yields_zero_diff() {
        let report = sample_report();
        let cmp = compare_runs(&report, &report);
        assert!(!cmp.outcome_changed);
        assert_eq!(cmp.confidence_delta, 0);
        assert_eq!(cmp.window_width_delta, 0);
        assert_eq!(cmp.probes_reused, report.observations.len());
        assert!(cmp.suspect_paths_added.is_empty());
        assert!(cmp.suspect_paths_removed.is_empty());
        assert!(cmp.ambiguity_reasons_added.is_empty());
        assert!(cmp.ambiguity_reasons_removed.is_empty());
    }

    #[test]
    fn compare_runs_different_outcomes() {
        let left = sample_report();
        let mut right = sample_report();
        right.outcome = LocalizationOutcome::Inconclusive {
            reasons: vec![AmbiguityReason::MissingPassBoundary],
        };
        let cmp = compare_runs(&left, &right);
        assert!(cmp.outcome_changed);
    }

    #[test]
    fn compare_runs_ignores_confidence_and_basis_only_differences() {
        let left = sample_report();
        let mut right = sample_report();
        right.outcome = LocalizationOutcome::FirstBad {
            last_good: CommitId("abc123".into()),
            first_bad: CommitId("def456".into()),
            confidence: Confidence::medium(),
            basis: BoundaryBasis::Exhaustive,
        };
        let cmp = compare_runs(&left, &right);
        assert!(!cmp.outcome_changed);
        assert_eq!(cmp.confidence_delta, -30);
    }

    #[test]
    fn compare_runs_reports_moved_boundary_as_changed() {
        let left = sample_report();
        let mut right = sample_report();
        right.outcome = LocalizationOutcome::FirstBad {
            last_good: CommitId("abc123".into()),
            first_bad: CommitId("other".into()),
            confidence: Confidence::high(),
            basis: BoundaryBasis::ObservedAdjacent { unexamined: 0 },
        };
        assert!(compare_runs(&left, &right).outcome_changed);
    }

    #[test]
    fn compare_runs_suspect_path_diffs() {
        let mut left = sample_report();
        left.suspect_surface = vec![SuspectEntry {
            path: "a.rs".into(),
            priority_score: 100,
            surface_kind: "source".into(),
            change_status: ChangeStatus::Modified,
            is_execution_surface: false,
            owner_hint: None,
        }];
        let mut right = sample_report();
        right.suspect_surface = vec![SuspectEntry {
            path: "b.rs".into(),
            priority_score: 100,
            surface_kind: "source".into(),
            change_status: ChangeStatus::Added,
            is_execution_surface: false,
            owner_hint: None,
        }];
        let cmp = compare_runs(&left, &right);
        assert_eq!(cmp.suspect_paths_added, vec!["b.rs".to_string()]);
        assert_eq!(cmp.suspect_paths_removed, vec!["a.rs".to_string()]);
    }

    #[test]
    fn compare_runs_never_panics_on_empty_reports() {
        let left = AnalysisReport {
            schema_version: "0.1.0".into(),
            run_id: "left".into(),
            created_at_epoch_seconds: 0,
            request: sample_analysis_request(),
            sequence: RevisionSequence { revisions: vec![] },
            observations: vec![],
            outcome: LocalizationOutcome::Inconclusive { reasons: vec![] },
            changed_paths: vec![],
            surface: SurfaceSummary {
                total_changes: 0,
                buckets: vec![],
                execution_surfaces: vec![],
            },
            suspect_surface: vec![],
            reproduction_capsules: vec![],
            provenance: None,
        };
        let right = AnalysisReport {
            schema_version: "0.1.0".into(),
            run_id: "right".into(),
            created_at_epoch_seconds: 0,
            request: sample_analysis_request(),
            sequence: RevisionSequence { revisions: vec![] },
            observations: vec![],
            outcome: LocalizationOutcome::Inconclusive { reasons: vec![] },
            changed_paths: vec![],
            surface: SurfaceSummary {
                total_changes: 0,
                buckets: vec![],
                execution_surfaces: vec![],
            },
            suspect_surface: vec![],
            reproduction_capsules: vec![],
            provenance: None,
        };
        let cmp = compare_runs(&left, &right);
        assert!(!cmp.outcome_changed);
        assert_eq!(cmp.confidence_delta, 0);
    }

    // --- Proptest strategies for Property 14: JSON Serialization Determinism ---

    fn arb_commit_id() -> impl Strategy<Value = CommitId> {
        "[a-f0-9]{8,40}".prop_map(CommitId)
    }

    fn arb_revision_spec() -> impl Strategy<Value = RevisionSpec> {
        "[a-f0-9]{8,40}".prop_map(RevisionSpec)
    }

    fn arb_history_mode() -> impl Strategy<Value = HistoryMode> {
        prop_oneof![
            Just(HistoryMode::AncestryPath),
            Just(HistoryMode::FirstParent),
        ]
    }

    fn arb_probe_kind() -> impl Strategy<Value = ProbeKind> {
        prop_oneof![
            Just(ProbeKind::Build),
            Just(ProbeKind::Test),
            Just(ProbeKind::Lint),
            Just(ProbeKind::PerfThreshold),
            Just(ProbeKind::Custom),
        ]
    }

    fn arb_shell_kind() -> impl Strategy<Value = ShellKind> {
        prop_oneof![
            Just(ShellKind::Default),
            Just(ShellKind::PosixSh),
            Just(ShellKind::Cmd),
            Just(ShellKind::PowerShell),
        ]
    }

    fn arb_probe_spec() -> impl Strategy<Value = ProbeSpec> {
        prop_oneof![
            (
                arb_probe_kind(),
                "[a-z]{1,10}",
                prop::collection::vec("[a-z0-9]{1,8}", 0..3),
                prop::collection::vec(("[A-Z]{1,4}", "[a-z0-9]{1,6}"), 0..2),
                1u64..600,
            )
                .prop_map(|(kind, program, args, env, timeout_seconds)| {
                    ProbeSpec::Exec {
                        kind,
                        program,
                        args,
                        env,
                        timeout_seconds,
                    }
                }),
            (
                arb_probe_kind(),
                arb_shell_kind(),
                "[a-z ]{1,20}",
                1u64..600
            )
                .prop_map(|(kind, shell, script, timeout_seconds)| {
                    ProbeSpec::Shell {
                        kind,
                        shell,
                        script,
                        env: vec![],
                        timeout_seconds,
                    }
                }),
        ]
    }

    fn arb_search_policy() -> impl Strategy<Value = SearchPolicy> {
        (1usize..128).prop_map(|max_probes| SearchPolicy {
            max_probes,
            flake_policy: FlakePolicy::default(),
            monotonicity: MonotonicityCheck::Off,
        })
    }

    fn arb_analysis_request() -> impl Strategy<Value = AnalysisRequest> {
        (
            "[a-z/]{1,20}",
            arb_revision_spec(),
            arb_revision_spec(),
            arb_history_mode(),
            arb_probe_spec(),
            arb_search_policy(),
        )
            .prop_map(|(repo_root, good, bad, history_mode, probe, policy)| {
                AnalysisRequest {
                    repo_root: PathBuf::from(repo_root),
                    good,
                    bad,
                    history_mode,
                    probe,
                    policy,
                }
            })
    }

    fn arb_revision_sequence() -> impl Strategy<Value = RevisionSequence> {
        prop::collection::vec(arb_commit_id(), 2..10)
            .prop_map(|revisions| RevisionSequence { revisions })
    }

    fn arb_observation_class() -> impl Strategy<Value = ObservationClass> {
        prop_oneof![
            Just(ObservationClass::Pass),
            Just(ObservationClass::Fail),
            Just(ObservationClass::Skip),
            Just(ObservationClass::Indeterminate),
        ]
    }

    fn arb_probe_observation() -> impl Strategy<Value = ProbeObservation> {
        (
            arb_commit_id(),
            arb_observation_class(),
            arb_probe_kind(),
            prop::option::of(any::<i32>()),
            any::<bool>(),
            any::<u64>(),
            "[a-z ]{0,20}",
            "[a-z ]{0,20}",
            any::<u64>(),
            prop::option::of(any::<i32>()),
            "[a-z/ ]{0,30}",
            "[a-z/ ]{0,30}",
        )
            .prop_map(
                |(
                    commit,
                    class,
                    kind,
                    exit_code,
                    timed_out,
                    duration_ms,
                    stdout,
                    stderr,
                    sequence_index,
                    signal_number,
                    probe_command,
                    working_dir,
                )| {
                    ProbeObservation {
                        commit,
                        class,
                        kind,
                        exit_code,
                        timed_out,
                        duration_ms,
                        stdout,
                        stderr,
                        sequence_index,
                        signal_number,
                        probe_command,
                        working_dir,
                        flake_signal: None,
                    }
                },
            )
    }

    fn arb_confidence() -> impl Strategy<Value = Confidence> {
        (any::<u8>(), "[a-z]{1,10}").prop_map(|(score, label)| Confidence { score, label })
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
                        basis: BoundaryBasis::ObservedAdjacent { unexamined: 0 },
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

    fn arb_change_status() -> impl Strategy<Value = ChangeStatus> {
        prop_oneof![
            Just(ChangeStatus::Added),
            Just(ChangeStatus::Modified),
            Just(ChangeStatus::Deleted),
            Just(ChangeStatus::Renamed),
            Just(ChangeStatus::TypeChanged),
            Just(ChangeStatus::Unknown),
        ]
    }

    fn arb_path_change() -> impl Strategy<Value = PathChange> {
        (arb_change_status(), "[a-z/]{1,30}").prop_map(|(status, path)| PathChange { status, path })
    }

    fn arb_subsystem_bucket() -> impl Strategy<Value = SubsystemBucket> {
        (
            "[a-z]{1,10}",
            0usize..20,
            prop::collection::vec("[a-z/]{1,20}", 0..5),
            prop::collection::vec("[a-z]{1,10}", 0..3),
        )
            .prop_map(
                |(name, change_count, paths, surface_kinds)| SubsystemBucket {
                    name,
                    change_count,
                    paths,
                    surface_kinds,
                },
            )
    }

    fn arb_surface_summary() -> impl Strategy<Value = SurfaceSummary> {
        (
            0usize..50,
            prop::collection::vec(arb_subsystem_bucket(), 0..5),
            prop::collection::vec("[a-z/]{1,20}", 0..3),
        )
            .prop_map(
                |(total_changes, buckets, execution_surfaces)| SurfaceSummary {
                    total_changes,
                    buckets,
                    execution_surfaces,
                },
            )
    }

    fn arb_analysis_report() -> impl Strategy<Value = AnalysisReport> {
        (
            "[a-z0-9-]{1,20}",
            any::<u64>(),
            arb_analysis_request(),
            arb_revision_sequence(),
            prop::collection::vec(arb_probe_observation(), 0..5),
            arb_localization_outcome(),
            prop::collection::vec(arb_path_change(), 0..5),
            arb_surface_summary(),
        )
            .prop_map(
                |(
                    run_id,
                    created_at_epoch_seconds,
                    request,
                    sequence,
                    observations,
                    outcome,
                    changed_paths,
                    surface,
                )| {
                    AnalysisReport {
                        schema_version: "0.1.0".into(),
                        run_id,
                        created_at_epoch_seconds,
                        request,
                        sequence,
                        observations,
                        outcome,
                        changed_paths,
                        surface,
                        suspect_surface: vec![],
                        reproduction_capsules: vec![],
                        provenance: None,
                    }
                },
            )
    }

    // Feature: v01-release-train, Property 14: JSON Serialization Determinism
    // **Validates: Requirements 6.3**
    // Feature: v01-release-train, Property 15: AnalysisReport JSON Round-Trip
    // **Validates: Requirements 6.5**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_json_serialization_determinism(report in arb_analysis_report()) {
            let json1 = serde_json::to_string_pretty(&report)?;
            let json2 = serde_json::to_string_pretty(&report)?;
            prop_assert_eq!(json1, json2, "serializing the same AnalysisReport twice must produce byte-identical JSON");
        }

        #[test]
        fn prop_analysis_report_json_round_trip(report in arb_analysis_report()) {
            let json = serde_json::to_string_pretty(&report)?;
            let deserialized: AnalysisReport = serde_json::from_str(&json)?;
            prop_assert_eq!(report, deserialized, "JSON round-trip must preserve equality");
        }
    }

    // Feature: repo-operating-system, Property 40: JSON Schema Validates All Valid Reports
    // **Validates: Requirements 3.1, 3.2**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_json_schema_validates_all_valid_reports(report in arb_analysis_report()) {
            // Generate the JSON Schema from the Rust types
            let schema = schemars::schema_for!(AnalysisReport);
            let schema_json = serde_json::to_value(&schema)?;

            // Verify schema contains $schema draft identifier
            let schema_draft = schema_json.get("$schema")
                .ok_or_else(|| TestCaseError::fail("schema must have $schema field"))?;
            prop_assert!(
                schema_draft.as_str().is_some_and(|draft| draft.contains("json-schema.org")),
                "schema $schema field must reference json-schema.org draft"
            );

            // Verify schema contains title field
            let title = schema_json.get("title")
                .ok_or_else(|| TestCaseError::fail("schema must have title field"))?;
            prop_assert_eq!(title.as_str(), Some("AnalysisReport"));

            // Serialize the generated report to JSON
            let report_json = serde_json::to_string(&report)?;

            // Validate: the report JSON can be deserialized back to AnalysisReport
            // This proves the schema (derived from the same types) accepts all valid reports
            let roundtripped: AnalysisReport =
                serde_json::from_str(&report_json)?;
            prop_assert_eq!(
                report, roundtripped,
                "schema-conformant report must round-trip through JSON"
            );

            // Structural check: the report JSON is a valid JSON object with expected top-level keys
            let report_value: serde_json::Value =
                serde_json::from_str(&report_json)?;
            let obj = report_value.as_object()
                .ok_or_else(|| TestCaseError::fail("report must be a JSON object"))?;

            // Verify all required fields from the schema are present in the serialized report
            let required = schema_json
                .get("required")
                .and_then(|r| r.as_array())
                .ok_or_else(|| TestCaseError::fail("schema must have required array"))?;
            for req_field in required {
                let field_name = req_field.as_str()
                    .ok_or_else(|| TestCaseError::fail("required field name must be a string"))?;
                prop_assert!(
                    obj.contains_key(field_name),
                    "report JSON must contain required field '{}'",
                    field_name
                );
            }
        }
    }

    // Feature: v01-product-sharpening, Property 48: FlakeSignal stability classification
    // **Validates: Requirements 3.2, 3.3**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_flake_signal_stability_classification(
            results in prop::collection::vec(arb_observation_class(), 0..50),
            stability_threshold in 0.0f64..=1.0f64,
        ) {
            let signal = compute_flake_signal(&results, stability_threshold);

            // Counts must sum to total_runs
            prop_assert_eq!(
                signal.pass_count + signal.fail_count + signal.skip_count + signal.indeterminate_count,
                signal.total_runs,
                "counts must sum to total_runs"
            );

            // total_runs must equal input length
            prop_assert_eq!(signal.total_runs, results.len() as u32);

            // Verify is_stable matches threshold logic
            if results.is_empty() {
                prop_assert!(signal.is_stable, "empty results must be vacuously stable");
            } else {
                let max_count = signal.pass_count
                    .max(signal.fail_count)
                    .max(signal.skip_count)
                    .max(signal.indeterminate_count);
                let proportion = max_count as f64 / signal.total_runs as f64;
                let expected_stable = proportion >= stability_threshold;
                prop_assert_eq!(
                    signal.is_stable, expected_stable,
                    "is_stable must match threshold logic: proportion={}, threshold={}",
                    proportion, stability_threshold
                );
            }
        }
    }

    // --- Arbitrary generator for P52 ---

    fn arb_reproduction_capsule() -> impl Strategy<Value = ReproductionCapsule> {
        (
            "[a-f0-9]{8,40}".prop_map(CommitId),
            arb_probe_spec(),
            prop::collection::vec(("[A-Z_]{1,6}", "[a-z0-9]{1,10}"), 0..4),
            "[a-z/]{1,20}",
            1u64..600,
        )
            .prop_map(|(commit, predicate, env, working_dir, timeout_seconds)| {
                ReproductionCapsule {
                    commit,
                    predicate,
                    env,
                    working_dir,
                    timeout_seconds,
                }
            })
    }

    // Feature: v01-product-sharpening, Property 52: Shell script generation contains required fields
    // **Validates: Requirements 4.4**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_shell_script_contains_required_fields(capsule in arb_reproduction_capsule()) {
            // Use RedactionPolicy::none() to verify structural correctness
            // (all fields present without redaction masking values)
            let script = capsule.to_shell_script_with_policy(&RedactionPolicy::none());

            // Must contain the commit SHA
            prop_assert!(
                script.contains(&capsule.commit.0),
                "shell script must contain commit SHA '{}'\nScript:\n{}",
                capsule.commit.0, script
            );

            // Must contain the timeout value
            let timeout_str = capsule.timeout_seconds.to_string();
            prop_assert!(
                script.contains(&timeout_str),
                "shell script must contain timeout value '{}'\nScript:\n{}",
                timeout_str, script
            );

            // Must contain the predicate command (program name or shell script)
            match &capsule.predicate {
                ProbeSpec::Exec { program, .. } => {
                    prop_assert!(
                        script.contains(program),
                        "shell script must contain program '{}'\nScript:\n{}",
                        program, script
                    );
                }
                ProbeSpec::Shell { script: shell_script, .. } => {
                    // The shell script content may be escaped, but the core content should be present
                    // shell_escape replaces ' with '\'' so we check the unescaped content is findable
                    // by checking the escaped version
                    let escaped = shell_escape(shell_script);
                    prop_assert!(
                        script.contains(&escaped),
                        "shell script must contain shell script content '{}'\nScript:\n{}",
                        shell_script, script
                    );
                }
            }

            // Must contain each env key and value pair from the capsule's env field
            for (key, value) in &capsule.env {
                prop_assert!(
                    script.contains(key),
                    "shell script must contain env key '{}'\nScript:\n{}",
                    key, script
                );
                prop_assert!(
                    script.contains(value),
                    "shell script must contain env value '{}'\nScript:\n{}",
                    value, script
                );
            }

            // Also verify that to_shell_script() (default_safe) redacts env values
            let redacted_script = capsule.to_shell_script();
            for (key, _value) in &capsule.env {
                prop_assert!(
                    redacted_script.contains(key),
                    "redacted shell script must still contain env key '{}'\nScript:\n{}",
                    key, redacted_script
                );
                prop_assert!(
                    redacted_script.contains("[REDACTED]"),
                    "redacted shell script must contain [REDACTED] for env values\nScript:\n{}",
                    redacted_script
                );
            }
        }
    }

    // --- Arbitrary generator for P51 ---

    /// Generate an AnalysisReport with reproduction capsules properly populated
    /// from observations (simulating what faultline-app produces).
    fn arb_report_with_capsules() -> impl Strategy<Value = AnalysisReport> {
        (
            "[a-z0-9-]{1,20}",
            any::<u64>(),
            arb_analysis_request(),
            arb_revision_sequence(),
            prop::collection::vec(arb_probe_observation(), 1..6),
            arb_localization_outcome(),
            prop::collection::vec(arb_path_change(), 0..5),
            arb_surface_summary(),
        )
            .prop_map(
                |(
                    run_id,
                    created_at_epoch_seconds,
                    request,
                    sequence,
                    observations,
                    outcome,
                    changed_paths,
                    surface,
                )| {
                    // Build capsules from observations, mirroring faultline-app logic
                    let probe_env = match &request.probe {
                        ProbeSpec::Exec { env, .. } => env.clone(),
                        ProbeSpec::Shell { env, .. } => env.clone(),
                    };
                    let reproduction_capsules: Vec<ReproductionCapsule> = observations
                        .iter()
                        .map(|obs| ReproductionCapsule {
                            commit: obs.commit.clone(),
                            predicate: request.probe.clone(),
                            env: probe_env.clone(),
                            working_dir: request.repo_root.to_string_lossy().to_string(),
                            timeout_seconds: request.probe.timeout_seconds(),
                        })
                        .collect();

                    AnalysisReport {
                        schema_version: "0.3.0".into(),
                        run_id,
                        created_at_epoch_seconds,
                        request,
                        sequence,
                        observations,
                        outcome,
                        changed_paths,
                        surface,
                        suspect_surface: vec![],
                        reproduction_capsules,
                        provenance: None,
                    }
                },
            )
    }

    // Feature: v01-product-sharpening, Property 51: ReproductionCapsule structural correspondence
    // **Validates: Requirements 4.1, 4.2**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_reproduction_capsule_structural_correspondence(report in arb_report_with_capsules()) {
            // Capsule count must equal observation count
            prop_assert_eq!(
                report.reproduction_capsules.len(),
                report.observations.len(),
                "capsule count ({}) must equal observation count ({})",
                report.reproduction_capsules.len(),
                report.observations.len()
            );

            // Each capsule must have a matching observation commit
            for capsule in &report.reproduction_capsules {
                let has_matching_observation = report.observations.iter().any(|obs| obs.commit == capsule.commit);
                prop_assert!(
                    has_matching_observation,
                    "capsule commit '{}' must have a matching observation",
                    capsule.commit.0
                );
            }

            // Each capsule's predicate must equal request.probe
            for capsule in &report.reproduction_capsules {
                prop_assert_eq!(
                    &capsule.predicate,
                    &report.request.probe,
                    "capsule predicate must equal request.probe"
                );
            }

            // Each capsule's timeout must equal probe spec timeout
            let expected_timeout = report.request.probe.timeout_seconds();
            for capsule in &report.reproduction_capsules {
                prop_assert_eq!(
                    capsule.timeout_seconds,
                    expected_timeout,
                    "capsule timeout ({}) must equal probe spec timeout ({})",
                    capsule.timeout_seconds,
                    expected_timeout
                );
            }
        }
    }

    // Feature: v01-product-sharpening, Property 53: compare_runs is total
    // **Validates: Requirements 5.1**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_compare_runs_is_total(
            left in arb_analysis_report(),
            right in arb_analysis_report(),
        ) {
            // compare_runs must return without panicking for any two valid reports
            let result = compare_runs(&left, &right);

            // Basic structural assertions: run IDs match the inputs
            prop_assert_eq!(&result.left_run_id, &left.run_id);
            prop_assert_eq!(&result.right_run_id, &right.run_id);
        }
    }

    // Feature: v01-product-sharpening, Property 54: Self-comparison yields zero diff
    // **Validates: Requirements 5.3**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_self_comparison_yields_zero_diff(report in arb_analysis_report()) {
            let cmp = compare_runs(&report, &report.clone());

            prop_assert!(
                !cmp.outcome_changed,
                "self-comparison must have outcome_changed == false"
            );
            prop_assert_eq!(
                cmp.confidence_delta, 0,
                "self-comparison must have confidence_delta == 0"
            );
            prop_assert_eq!(
                cmp.window_width_delta, 0,
                "self-comparison must have window_width_delta == 0"
            );
            prop_assert_eq!(
                cmp.probes_reused, report.observations.len(),
                "self-comparison probes_reused ({}) must equal observations.len() ({})",
                cmp.probes_reused, report.observations.len()
            );
            prop_assert!(
                cmp.suspect_paths_added.is_empty(),
                "self-comparison must have empty suspect_paths_added"
            );
            prop_assert!(
                cmp.suspect_paths_removed.is_empty(),
                "self-comparison must have empty suspect_paths_removed"
            );
            prop_assert!(
                cmp.ambiguity_reasons_added.is_empty(),
                "self-comparison must have empty ambiguity_reasons_added"
            );
            prop_assert!(
                cmp.ambiguity_reasons_removed.is_empty(),
                "self-comparison must have empty ambiguity_reasons_removed"
            );
        }
    }

    // -----------------------------------------------------------------------
    // 15.3: Schema evolution scenario
    // Validates: Requirements 8.1
    //
    // Deserialize an old-version (0.1.0) report JSON that lacks the new fields
    // (suspect_surface, reproduction_capsules, flake_signal) into the current
    // AnalysisReport struct. Verify forward compatibility via #[serde(default)].
    // -----------------------------------------------------------------------

    #[test]
    fn schema_evolution_old_version_deserializes_with_defaults() -> serde_json::Result<()> {
        // A JSON string representing a v0.1.0 report WITHOUT the new fields:
        // suspect_surface, reproduction_capsules, and flake_signal on observations.
        let old_json = r#"{
            "schema_version": "0.1.0",
            "run_id": "old-run-001",
            "created_at_epoch_seconds": 1700000000,
            "request": {
                "repo_root": "/tmp/repo",
                "good": "abc123",
                "bad": "def456",
                "history_mode": "AncestryPath",
                "probe": {
                    "Exec": {
                        "kind": "Test",
                        "program": "cargo",
                        "args": ["test"],
                        "env": [],
                        "timeout_seconds": 300
                    }
                },
                "policy": {
                    "max_probes": 64
                }
            },
            "sequence": {
                "revisions": ["abc123", "def456"]
            },
            "observations": [
                {
                    "commit": "abc123",
                    "class": "Pass",
                    "kind": "Test",
                    "exit_code": 0,
                    "timed_out": false,
                    "duration_ms": 100,
                    "stdout": "ok",
                    "stderr": ""
                }
            ],
            "outcome": {
                "FirstBad": {
                    "last_good": "abc123",
                    "first_bad": "def456",
                    "confidence": { "score": 95, "label": "high" }
                }
            },
            "changed_paths": [
                { "status": "Modified", "path": "src/main.rs" }
            ],
            "surface": {
                "total_changes": 1,
                "buckets": [],
                "execution_surfaces": []
            }
        }"#;

        let report: AnalysisReport = serde_json::from_str(old_json)?;

        // Verify the explicitly set fields
        assert_eq!(report.schema_version, "0.1.0");
        assert_eq!(report.run_id, "old-run-001");
        assert_eq!(report.observations.len(), 1);

        // 0.0.1 recorded no basis: one of the two revisions was never probed.
        assert_eq!(
            report.outcome,
            LocalizationOutcome::FirstBad {
                last_good: CommitId("abc123".into()),
                first_bad: CommitId("def456".into()),
                confidence: Confidence::high(),
                basis: BoundaryBasis::ObservedAdjacent { unexamined: 1 },
            }
        );

        // Verify the NEW fields default to empty/None via #[serde(default)]
        assert!(
            report.suspect_surface.is_empty(),
            "suspect_surface must default to empty vec"
        );
        assert!(
            report.reproduction_capsules.is_empty(),
            "reproduction_capsules must default to empty vec"
        );

        // Verify observation-level new fields default correctly
        let obs = &report.observations[0];
        assert_eq!(obs.sequence_index, 0, "sequence_index must default to 0");
        assert_eq!(
            obs.signal_number, None,
            "signal_number must default to None"
        );
        assert!(
            obs.flake_signal.is_none(),
            "flake_signal must default to None"
        );
        assert!(
            obs.probe_command.is_empty(),
            "probe_command must default to empty string"
        );
        assert!(
            obs.working_dir.is_empty(),
            "working_dir must default to empty string"
        );

        // Verify the report can be re-serialized and re-deserialized
        let reserialized = serde_json::to_string_pretty(&report)?;
        let roundtrip: AnalysisReport = serde_json::from_str(&reserialized)?;
        assert_eq!(report, roundtrip, "round-trip must preserve the report");
        Ok(())
    }

    #[test]
    fn recorded_boundary_basis_is_not_recomputed_on_load() -> serde_json::Result<()> {
        // sample_report() leaves def456 unobserved but records a count of 0.
        // Only an absent basis may be derived; a recorded one is kept.
        let report = sample_report();
        let loaded: AnalysisReport = serde_json::from_str(&serde_json::to_string(&report)?)?;
        assert_eq!(loaded, report);
        Ok(())
    }

    // --- SecretScrubber tests ---

    #[test]
    fn scrub_secrets_github_token() {
        let input = "token: ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn";
        let result = scrub_secrets(input);
        assert_eq!(result, "token: ghp_[REDACTED]");
    }

    #[test]
    fn scrub_secrets_aws_key() {
        let input = "key=AKIAIOSFODNN7EXAMPLE";
        let result = scrub_secrets(input);
        assert_eq!(result, "key=AKIA[REDACTED]");
    }

    #[test]
    fn scrub_secrets_stripe_live_key() {
        let input = "stripe: sk-live_abcdefghijklmnopqrstuvwx";
        let result = scrub_secrets(input);
        assert_eq!(result, "stripe: sk-live_[REDACTED]");

        // The spelling Stripe really issues, for secret and restricted keys.
        for prefix in [concat!("sk", "_live_"), concat!("rk", "_live_")] {
            assert_eq!(
                scrub_secrets(&format!("{prefix}abcdefghijklmnopqrstuvwx")),
                format!("{prefix}[REDACTED]")
            );
        }
    }

    #[test]
    fn scrub_secrets_stripe_test_key() {
        let input = "stripe: sk-test_abcdefghijklmnopqrstuvwx";
        let result = scrub_secrets(input);
        assert_eq!(result, "stripe: sk-test_[REDACTED]");

        // The spelling Stripe really issues, for secret and restricted keys.
        for prefix in [concat!("sk", "_test_"), concat!("rk", "_test_")] {
            assert_eq!(
                scrub_secrets(&format!("{prefix}abcdefghijklmnopqrstuvwx")),
                format!("{prefix}[REDACTED]")
            );
        }
    }

    #[test]
    fn scrub_secrets_bearer_token() {
        let input = "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.signature";
        let result = scrub_secrets(input);
        assert_eq!(result, "Authorization: Bearer [REDACTED]");
    }

    #[test]
    fn scrub_secrets_password_value() {
        let input = "connection: password=hunter2&host=localhost";
        let result = scrub_secrets(input);
        assert_eq!(result, "connection: password=[REDACTED]");
    }

    #[test]
    fn scrub_secrets_github_fine_grained_pat() {
        // Fine-grained PATs need 40+ chars after prefix.
        // Underscore body is obviously synthetic to dodge secret scanners.
        let input = "token: github_pat__________________________________________________";
        let result = scrub_secrets(input);
        assert_eq!(result, "token: github_pat_[REDACTED]");
    }

    #[test]
    fn scrub_secrets_github_pat_too_short_no_match() {
        // Fine-grained PATs need 40+ chars after prefix — this is too short
        let input = "github_pat_shorttoken";
        let result = scrub_secrets(input);
        assert_eq!(result, "github_pat_shorttoken");
    }

    #[test]
    fn scrub_secrets_google_api_key() {
        // Google API keys are AIza + exactly 35 URL-safe chars.
        // Uses an all-underscore body: matches the regex but is obviously
        // synthetic, so it doesn't trip secret scanners.
        let input = "key: AIza___________________________________";
        let result = scrub_secrets(input);
        assert_eq!(result, "key: AIza[REDACTED]");
    }

    #[test]
    fn scrub_secrets_google_api_key_too_short_no_match() {
        // Google API keys need exactly 35 chars after AIza — this is too short
        let input = "AIza shortkey";
        let result = scrub_secrets(input);
        assert_eq!(result, "AIza shortkey");
    }

    #[test]
    fn scrub_secrets_slack_token() {
        // Slack tokens need 10+ chars after the type prefix.
        // FIXTURE body is obviously synthetic to dodge secret scanners.
        let input = "slack: xoxb-NOT-A-REAL-SLACK-TOKEN-FIXTURE";
        let result = scrub_secrets(input);
        assert_eq!(result, "slack: xoxb-[REDACTED]");
    }

    #[test]
    fn scrub_secrets_slack_token_too_short_no_match() {
        // Slack tokens need 10+ chars after the type prefix — this is too short
        let input = "xoxb-short";
        let result = scrub_secrets(input);
        assert_eq!(result, "xoxb-short");
    }

    #[test]
    fn scrub_secrets_pem_private_key_block() {
        // Uses FIXTURE PRIVATE KEY (uppercase, matches the regex's [A-Z ]*)
        // with an obviously-synthetic body to dodge secret scanners.
        let input = "key:\n-----BEGIN FIXTURE PRIVATE KEY-----\nFIXTURE_BODY_NOT_A_REAL_KEY\n-----END FIXTURE PRIVATE KEY-----\n";
        let result = scrub_secrets(input);
        assert!(
            result.contains("-----BEGIN FIXTURE PRIVATE KEY-----[REDACTED]"),
            "PEM header must be preserved and body redacted; got: {result}"
        );
        assert!(
            !result.contains("FIXTURE_BODY_NOT_A_REAL_KEY"),
            "PEM body must not survive redaction; got: {result}"
        );
    }

    #[test]
    fn scrub_secrets_pem_header_without_end_no_match() {
        // A bare header with no matching END block should not redact
        let input = "-----BEGIN FIXTURE PRIVATE KEY-----";
        let result = scrub_secrets(input);
        assert_eq!(result, "-----BEGIN FIXTURE PRIVATE KEY-----");
    }

    #[test]
    fn scrub_secrets_no_match_passthrough() {
        let input = "nothing secret here";
        let result = scrub_secrets(input);
        assert_eq!(result, "nothing secret here");
    }

    #[test]
    fn scrub_secrets_multiple_patterns() {
        let input = "env: Bearer token123 and password=secret";
        let result = scrub_secrets(input);
        assert_eq!(result, "env: Bearer [REDACTED] and password=[REDACTED]");
    }

    #[test]
    fn scrub_secrets_github_token_too_short_no_match() {
        // GitHub tokens need 36+ chars after prefix — this is too short
        let input = "ghp_short";
        let result = scrub_secrets(input);
        assert_eq!(result, "ghp_short");
    }

    #[test]
    fn scrub_secrets_aws_key_too_short_no_match() {
        // AKIA alone without 16 chars suffix should not match
        let input = "AKIA alone";
        let result = scrub_secrets(input);
        assert_eq!(result, "AKIA alone");
    }

    #[test]
    fn scrub_secrets_empty_input() {
        let result = scrub_secrets("");
        assert_eq!(result, "");
    }

    // --- redact_report tests ---

    #[test]
    fn redact_report_is_pure_does_not_modify_input() {
        let report = sample_report();
        let original = report.clone();
        let _redacted = redact_report(&report, &RedactionPolicy::default_safe());
        assert_eq!(report, original, "redact_report must not modify the input");
    }

    #[test]
    fn redact_report_sets_provenance_default_policy() -> std::result::Result<(), &'static str> {
        let report = sample_report();
        let redacted = redact_report(&report, &RedactionPolicy::default_safe());
        let prov = redacted.provenance.ok_or("provenance must be set")?;
        assert_eq!(prov.redaction_policy, "default");
        assert!(prov.env_values_redacted);
        assert!(prov.output_scrubbed);
        assert_eq!(prov.artifact_source, None);
        Ok(())
    }

    #[test]
    fn redact_report_sets_provenance_none_policy() -> std::result::Result<(), &'static str> {
        let report = sample_report();
        let redacted = redact_report(&report, &RedactionPolicy::none());
        let prov = redacted.provenance.ok_or("provenance must be set")?;
        assert_eq!(prov.redaction_policy, "none");
        assert!(!prov.env_values_redacted);
        assert!(!prov.output_scrubbed);
        Ok(())
    }

    #[test]
    fn redact_report_redacts_request_probe_env() -> std::result::Result<(), &'static str> {
        let mut report = sample_report();
        report.request.probe = ProbeSpec::Exec {
            kind: ProbeKind::Test,
            program: "cargo".into(),
            args: vec!["test".into()],
            env: vec![("SECRET_KEY".into(), "super_secret_value".into())],
            timeout_seconds: 300,
        };
        let redacted = redact_report(&report, &RedactionPolicy::default_safe());
        match &redacted.request.probe {
            ProbeSpec::Exec { env, .. } => {
                assert_eq!(env.len(), 1);
                assert_eq!(env[0].0, "SECRET_KEY");
                assert_eq!(env[0].1, "[REDACTED]");
            }
            _ => return Err("expected Exec variant"),
        }
        Ok(())
    }

    #[test]
    fn redact_report_redacts_shell_probe_env() -> std::result::Result<(), &'static str> {
        let mut report = sample_report();
        report.request.probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::Default,
            script: "make test".into(),
            env: vec![("DB_PASSWORD".into(), "hunter2".into())],
            timeout_seconds: 60,
        };
        let redacted = redact_report(&report, &RedactionPolicy::default_safe());
        match &redacted.request.probe {
            ProbeSpec::Shell { env, .. } => {
                assert_eq!(env.len(), 1);
                assert_eq!(env[0].0, "DB_PASSWORD");
                assert_eq!(env[0].1, "[REDACTED]");
            }
            _ => return Err("expected Shell variant"),
        }
        Ok(())
    }

    #[test]
    fn redact_report_redacts_reproduction_capsule_env() -> std::result::Result<(), &'static str> {
        let mut report = sample_report();
        report.reproduction_capsules = vec![ReproductionCapsule {
            commit: CommitId("abc123".into()),
            predicate: ProbeSpec::Exec {
                kind: ProbeKind::Test,
                program: "cargo".into(),
                args: vec!["test".into()],
                env: vec![("PROBE_TOKEN".into(), "tok_12345".into())],
                timeout_seconds: 300,
            },
            env: vec![("API_KEY".into(), "key_abcdef".into())],
            working_dir: "/tmp/repo".into(),
            timeout_seconds: 300,
        }];
        let redacted = redact_report(&report, &RedactionPolicy::default_safe());
        let capsule = &redacted.reproduction_capsules[0];
        assert_eq!(capsule.env[0].0, "API_KEY");
        assert_eq!(capsule.env[0].1, "[REDACTED]");
        // Also check the capsule's predicate env
        match &capsule.predicate {
            ProbeSpec::Exec { env, .. } => {
                assert_eq!(env[0].0, "PROBE_TOKEN");
                assert_eq!(env[0].1, "[REDACTED]");
            }
            _ => return Err("expected Exec variant"),
        }
        Ok(())
    }

    #[test]
    fn redact_report_scrubs_observation_stdout_stderr() {
        let mut report = sample_report();
        report.observations[0].stdout =
            "token: ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn".into();
        report.observations[0].stderr = "password=hunter2".into();
        report.observations[0].probe_command = "Bearer eyJtoken".into();
        let redacted = redact_report(&report, &RedactionPolicy::default_safe());
        assert_eq!(redacted.observations[0].stdout, "token: ghp_[REDACTED]");
        assert_eq!(redacted.observations[0].stderr, "password=[REDACTED]");
        assert_eq!(redacted.observations[0].probe_command, "Bearer [REDACTED]");
    }

    #[test]
    fn redact_report_scrubs_changed_and_surface_paths() -> serde_json::Result<()> {
        let secret = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij";
        let path = format!("fixtures/{secret}.json");
        let mut report = sample_report();
        report.changed_paths = vec![PathChange {
            status: ChangeStatus::Added,
            path: path.clone(),
        }];
        report.surface = SurfaceSummary {
            total_changes: 1,
            buckets: vec![SubsystemBucket {
                name: secret.into(),
                change_count: 1,
                paths: vec![path.clone()],
                surface_kinds: vec!["source".into()],
            }],
            execution_surfaces: vec![path],
        };
        let json =
            serde_json::to_string(&redact_report(&report, &RedactionPolicy::default_safe()))?;
        assert!(!json.contains(secret), "{json}");
        assert_eq!(json.matches("ghp_[REDACTED]").count(), 4, "{json}");
        Ok(())
    }

    #[test]
    fn redact_report_scrubs_exec_program_and_args() -> std::result::Result<(), &'static str> {
        let mut report = sample_report();
        report.request.probe = ProbeSpec::Exec {
            kind: ProbeKind::Test,
            program: "cmd".into(),
            args: vec!["--token=Bearer eyJsecret".into()],
            env: vec![],
            timeout_seconds: 300,
        };
        let redacted = redact_report(&report, &RedactionPolicy::default_safe());
        match &redacted.request.probe {
            ProbeSpec::Exec { args, .. } => {
                assert_eq!(args[0], "--token=Bearer [REDACTED]");
            }
            _ => return Err("expected Exec variant"),
        }
        Ok(())
    }

    #[test]
    fn redact_report_scrubs_shell_script() -> std::result::Result<(), &'static str> {
        let mut report = sample_report();
        report.request.probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::Default,
            script: "curl -H 'Authorization: Bearer eyJtoken' http://api".into(),
            env: vec![],
            timeout_seconds: 60,
        };
        let redacted = redact_report(&report, &RedactionPolicy::default_safe());
        match &redacted.request.probe {
            ProbeSpec::Shell { script, .. } => {
                assert!(script.contains("Bearer [REDACTED]"));
                assert!(!script.contains("eyJtoken"));
            }
            _ => return Err("expected Shell variant"),
        }
        Ok(())
    }

    #[test]
    fn redact_report_no_redaction_with_none_policy() -> std::result::Result<(), &'static str> {
        let mut report = sample_report();
        report.request.probe = ProbeSpec::Exec {
            kind: ProbeKind::Test,
            program: "cargo".into(),
            args: vec!["test".into()],
            env: vec![("SECRET".into(), "value123".into())],
            timeout_seconds: 300,
        };
        report.observations[0].stdout = "password=hunter2".into();
        let redacted = redact_report(&report, &RedactionPolicy::none());
        // Env should NOT be redacted
        match &redacted.request.probe {
            ProbeSpec::Exec { env, .. } => {
                assert_eq!(env[0].1, "value123");
            }
            _ => return Err("expected Exec variant"),
        }
        // Stdout should NOT be scrubbed
        assert_eq!(redacted.observations[0].stdout, "password=hunter2");
        Ok(())
    }

    #[test]
    fn redact_report_env_exposed_policy_preserves_env_scrubs_secrets()
    -> std::result::Result<(), &'static str> {
        let mut report = sample_report();
        report.request.probe = ProbeSpec::Exec {
            kind: ProbeKind::Test,
            program: "cargo".into(),
            args: vec!["test".into()],
            env: vec![("SECRET".into(), "value123".into())],
            timeout_seconds: 300,
        };
        report.observations[0].stdout = "password=hunter2".into();
        let redacted = redact_report(&report, &RedactionPolicy::env_exposed());
        // Env should NOT be redacted (env_exposed means env is visible)
        match &redacted.request.probe {
            ProbeSpec::Exec { env, .. } => {
                assert_eq!(env[0].1, "value123");
            }
            _ => return Err("expected Exec variant"),
        }
        // Stdout SHOULD be scrubbed
        assert_eq!(redacted.observations[0].stdout, "password=[REDACTED]");
        let prov = redacted.provenance.ok_or("expected redaction provenance")?;
        assert_eq!(prov.redaction_policy, "env-exposed");
        assert!(!prov.env_values_redacted);
        assert!(prov.output_scrubbed);
        Ok(())
    }

    #[test]
    fn redact_report_secrets_exposed_policy_redacts_env_preserves_output()
    -> std::result::Result<(), &'static str> {
        let mut report = sample_report();
        report.request.probe = ProbeSpec::Exec {
            kind: ProbeKind::Test,
            program: "cargo".into(),
            args: vec!["test".into()],
            env: vec![("SECRET".into(), "value123".into())],
            timeout_seconds: 300,
        };
        report.observations[0].stdout = "password=hunter2".into();
        let redacted = redact_report(&report, &RedactionPolicy::secrets_exposed());
        // Env SHOULD be redacted
        match &redacted.request.probe {
            ProbeSpec::Exec { env, .. } => {
                assert_eq!(env[0].1, "[REDACTED]");
            }
            _ => return Err("expected Exec variant"),
        }
        // Stdout should NOT be scrubbed
        assert_eq!(redacted.observations[0].stdout, "password=hunter2");
        let prov = redacted.provenance.ok_or("expected redaction provenance")?;
        assert_eq!(prov.redaction_policy, "secrets-exposed");
        assert!(prov.env_values_redacted);
        assert!(!prov.output_scrubbed);
        Ok(())
    }

    // Feature: v01-artifact-hardening, Property 6: Env Redaction Completeness in Shell Scripts
    // **Validates: Requirements 6.6, 18.5**
    mod prop_redaction_shell_scripts {
        use super::*;

        /// Sentinel prefix for env values — easy to search for in output.
        const SENTINEL_PREFIX: &str = "SENTINEL_";

        /// Generate a sentinel env value: `SENTINEL_` followed by a UUID-like hex string.
        fn arb_sentinel_value() -> impl Strategy<Value = String> {
            "[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}"
                .prop_map(|uuid| format!("{}{}", SENTINEL_PREFIX, uuid))
        }

        /// Generate a valid shell identifier for use as an env key.
        fn arb_env_key() -> impl Strategy<Value = String> {
            "[A-Z][A-Z0-9_]{2,10}"
        }

        /// Generate a non-empty vec of env pairs with sentinel values.
        fn arb_sentinel_env_pairs() -> impl Strategy<Value = Vec<(String, String)>> {
            prop::collection::vec((arb_env_key(), arb_sentinel_value()), 1..5)
        }

        /// Generate a ProbeSpec with sentinel env values injected.
        fn arb_probe_spec_with_sentinels() -> impl Strategy<Value = ProbeSpec> {
            prop_oneof![
                (
                    arb_probe_kind(),
                    "[a-z]{1,10}",
                    prop::collection::vec("[a-z0-9]{1,8}", 0..3),
                    arb_sentinel_env_pairs(),
                    1u64..600,
                )
                    .prop_map(|(kind, program, args, env, timeout_seconds)| {
                        ProbeSpec::Exec {
                            kind,
                            program,
                            args,
                            env,
                            timeout_seconds,
                        }
                    }),
                (
                    arb_probe_kind(),
                    arb_shell_kind(),
                    "[a-z ]{1,20}",
                    arb_sentinel_env_pairs(),
                    1u64..600,
                )
                    .prop_map(|(kind, shell, script, env, timeout_seconds)| {
                        ProbeSpec::Shell {
                            kind,
                            shell,
                            script,
                            env,
                            timeout_seconds,
                        }
                    }),
            ]
        }

        /// Generate a ReproductionCapsule with sentinel env values.
        fn arb_capsule_with_sentinels() -> impl Strategy<Value = (ReproductionCapsule, Vec<String>)>
        {
            (
                arb_commit_id(),
                arb_probe_spec_with_sentinels(),
                arb_sentinel_env_pairs(),
                "[a-z/]{1,20}",
                1u64..600,
            )
                .prop_map(|(commit, predicate, env, working_dir, timeout_seconds)| {
                    let mut sentinels: Vec<String> = Vec::new();

                    // Collect sentinels from capsule env
                    for (_, v) in &env {
                        sentinels.push(v.clone());
                    }

                    // Collect sentinels from predicate env
                    match &predicate {
                        ProbeSpec::Exec { env: probe_env, .. }
                        | ProbeSpec::Shell { env: probe_env, .. } => {
                            for (_, v) in probe_env {
                                sentinels.push(v.clone());
                            }
                        }
                    }

                    let capsule = ReproductionCapsule {
                        commit,
                        predicate,
                        env,
                        working_dir,
                        timeout_seconds,
                    };

                    (capsule, sentinels)
                })
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

            #[test]
            fn prop_env_redaction_completeness_in_shell_scripts(
                (capsule, sentinels) in arb_capsule_with_sentinels()
            ) {
                // to_shell_script() uses RedactionPolicy::default_safe() internally
                let script = capsule.to_shell_script();

                for sentinel in &sentinels {
                    prop_assert!(
                        !script.contains(sentinel),
                        "Shell script must not contain sentinel env value '{}' after redaction\nScript:\n{}",
                        sentinel,
                        script
                    );
                }
            }
        }
    }

    // =========================================================================
    // Feature: v01-artifact-hardening, Properties 9–14
    // =========================================================================

    // Feature: v01-artifact-hardening, Property 9: Provenance Correctness
    // **Validates: Requirements 8.1, 8.2, 8.3, 8.5**
    mod prop_provenance_correctness {
        use super::*;

        fn arb_redaction_policy() -> impl Strategy<Value = RedactionPolicy> {
            prop_oneof![
                Just(RedactionPolicy::default_safe()),
                Just(RedactionPolicy::none()),
                Just(RedactionPolicy::env_exposed()),
                Just(RedactionPolicy::secrets_exposed()),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

            #[test]
            fn prop_provenance_correctness(
                report in arb_analysis_report(),
                policy in arb_redaction_policy(),
            ) {
                let redacted = redact_report(&report, &policy);

                let prov = redacted.provenance.as_ref()
                    .ok_or_else(|| TestCaseError::fail("provenance must be Some after redact_report"))?;

                prop_assert_eq!(
                    prov.redaction_policy.as_str(),
                    policy.name(),
                    "provenance.redaction_policy must match policy.name()"
                );

                prop_assert_eq!(
                    prov.env_values_redacted,
                    policy.redact_env,
                    "provenance.env_values_redacted must match policy.redact_env"
                );

                prop_assert_eq!(
                    prov.output_scrubbed,
                    policy.scrub_secrets,
                    "provenance.output_scrubbed must match policy.scrub_secrets"
                );
            }
        }
    }

    // Feature: v01-artifact-hardening, Property 10: Redaction Round-Trip Structural Validity
    // **Validates: Requirements 7.3, 7.4**
    mod prop_redaction_round_trip {
        use super::*;

        fn arb_redaction_policy() -> impl Strategy<Value = RedactionPolicy> {
            prop_oneof![
                Just(RedactionPolicy::default_safe()),
                Just(RedactionPolicy::none()),
                Just(RedactionPolicy::env_exposed()),
                Just(RedactionPolicy::secrets_exposed()),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

            #[test]
            fn prop_redaction_round_trip_structural_validity(
                report in arb_analysis_report(),
                policy in arb_redaction_policy(),
            ) {
                let redacted = redact_report(&report, &policy);

                let json = serde_json::to_string_pretty(&redacted)?;

                let deserialized: AnalysisReport = serde_json::from_str(&json)?;

                prop_assert_eq!(
                    redacted, deserialized,
                    "redacted report must survive JSON round-trip"
                );
            }
        }
    }

    // Feature: v01-artifact-hardening, Property 11: Redacted Output Conforms to JSON Schema
    // **Validates: Requirements 19.1, 19.2, 19.3**
    mod prop_redacted_output_schema {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

            #[test]
            fn prop_redacted_output_conforms_to_schema(report in arb_analysis_report()) {
                let redacted = redact_report(&report, &RedactionPolicy::default_safe());

                let json_str = serde_json::to_string(&redacted)?;

                let json_value: serde_json::Value = serde_json::from_str(&json_str)?;

                let obj = json_value.as_object()
                    .ok_or_else(|| TestCaseError::fail("report JSON must be an object"))?;

                // Verify required top-level fields
                prop_assert!(obj.contains_key("schema_version"));
                prop_assert!(obj.contains_key("run_id"));
                prop_assert!(obj.contains_key("created_at_epoch_seconds"));
                prop_assert!(obj.contains_key("request"));
                prop_assert!(obj.contains_key("sequence"));
                prop_assert!(obj.contains_key("observations"));
                prop_assert!(obj.contains_key("outcome"));
                prop_assert!(obj.contains_key("changed_paths"));
                prop_assert!(obj.contains_key("surface"));

                // Verify provenance field structure
                let provenance = obj.get("provenance")
                    .ok_or_else(|| TestCaseError::fail("redacted report must have provenance field"))?;
                prop_assert!(!provenance.is_null(),
                    "provenance must not be null after redaction");

                let prov_obj = provenance.as_object()
                    .ok_or_else(|| TestCaseError::fail("provenance must be an object"))?;
                prop_assert!(prov_obj.contains_key("redaction_policy"));
                prop_assert!(prov_obj.contains_key("env_values_redacted"));
                prop_assert!(prov_obj.contains_key("output_scrubbed"));

                prop_assert!(prov_obj["redaction_policy"].is_string());
                prop_assert!(prov_obj["env_values_redacted"].is_boolean());
                prop_assert!(prov_obj["output_scrubbed"].is_boolean());

                // Verify full schema conformance via round-trip
                let _roundtrip: AnalysisReport = serde_json::from_str(&json_str)?;
            }
        }
    }

    // Feature: v01-artifact-hardening, Property 12: Redaction Idempotence
    // **Validates: Requirements 19.5**
    mod prop_redaction_idempotence {
        use super::*;

        fn arb_redaction_policy() -> impl Strategy<Value = RedactionPolicy> {
            prop_oneof![
                Just(RedactionPolicy::default_safe()),
                Just(RedactionPolicy::none()),
                Just(RedactionPolicy::env_exposed()),
                Just(RedactionPolicy::secrets_exposed()),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

            #[test]
            fn prop_redaction_idempotence(
                report in arb_analysis_report(),
                policy in arb_redaction_policy(),
            ) {
                let once = redact_report(&report, &policy);
                let twice = redact_report(&once, &policy);

                prop_assert_eq!(
                    once, twice,
                    "applying redact_report twice must produce the same result as once"
                );
            }
        }
    }

    // Feature: v01-artifact-hardening, Property 13: Backward-Compatible Deserialization
    // **Validates: Requirements 8.1, 8.2**
    #[test]
    fn prop13_backward_compatible_deserialization_without_provenance() -> serde_json::Result<()> {
        // A JSON string representing a report WITHOUT the provenance field
        let old_json = r#"{
            "schema_version": "0.2.0",
            "run_id": "old-run-no-provenance",
            "created_at_epoch_seconds": 1700000000,
            "request": {
                "repo_root": "/tmp/repo",
                "good": "abc123",
                "bad": "def456",
                "history_mode": "AncestryPath",
                "probe": {
                    "Exec": {
                        "kind": "Test",
                        "program": "cargo",
                        "args": ["test"],
                        "env": [],
                        "timeout_seconds": 300
                    }
                },
                "policy": {
                    "max_probes": 64
                }
            },
            "sequence": {
                "revisions": ["abc123", "def456"]
            },
            "observations": [],
            "outcome": {
                "Inconclusive": {
                    "reasons": ["MissingPassBoundary"]
                }
            },
            "changed_paths": [],
            "surface": {
                "total_changes": 0,
                "buckets": [],
                "execution_surfaces": []
            }
        }"#;

        let report: AnalysisReport = serde_json::from_str(old_json)?;

        // provenance must be None for old reports
        assert!(
            report.provenance.is_none(),
            "provenance must be None for reports without the field"
        );
        assert_eq!(report.run_id, "old-run-no-provenance");
        Ok(())
    }

    #[test]
    fn prop13_backward_compatible_deserialization_with_provenance()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        // A JSON string representing a report WITH the provenance field
        let new_json = r#"{
            "schema_version": "0.2.0",
            "run_id": "new-run-with-provenance",
            "created_at_epoch_seconds": 1700000000,
            "request": {
                "repo_root": "/tmp/repo",
                "good": "abc123",
                "bad": "def456",
                "history_mode": "AncestryPath",
                "probe": {
                    "Exec": {
                        "kind": "Test",
                        "program": "cargo",
                        "args": ["test"],
                        "env": [],
                        "timeout_seconds": 300
                    }
                },
                "policy": {
                    "max_probes": 64
                }
            },
            "sequence": {
                "revisions": ["abc123", "def456"]
            },
            "observations": [],
            "outcome": {
                "Inconclusive": {
                    "reasons": ["MissingPassBoundary"]
                }
            },
            "changed_paths": [],
            "surface": {
                "total_changes": 0,
                "buckets": [],
                "execution_surfaces": []
            },
            "provenance": {
                "redaction_policy": "default",
                "env_values_redacted": true,
                "output_scrubbed": true,
                "artifact_source": null
            }
        }"#;

        let report: AnalysisReport = serde_json::from_str(new_json)?;

        let prov = report.provenance.ok_or("provenance must be Some")?;
        assert_eq!(prov.redaction_policy, "default");
        assert!(prov.env_values_redacted);
        assert!(prov.output_scrubbed);
        assert_eq!(prov.artifact_source, None);
        assert_eq!(report.run_id, "new-run-with-provenance");
        Ok(())
    }

    // Feature: v01-artifact-hardening, Property 14: Secret Pattern Scrubbing in Shareable Artifacts
    // **Validates: Requirements 9.1, 9.2, 9.3**
    mod prop_secret_scrubbing {
        use super::*;

        /// Known secrets that SHOULD be scrubbed by `scrub_secrets()`.
        /// Mirrors `faultline_fixtures::secrets::KNOWN_SECRETS`.
        const KNOWN_SECRETS: &[&str] = &[
            "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij",
            "gho_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij",
            "ghu_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij",
            "ghs_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij",
            "ghr_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij",
            "AKIAIOSFODNN7EXAMPLE",
            "AKIA1234567890ABCDEF",
            "sk-live_abcdefghijklmnopqrstuvwx",
            "sk-test_ABCDEFGHIJKLMNOPQRSTUVWX",
            concat!("sk", "_live_", "abcdefghijklmnopqrstuvwx"),
            concat!("rk", "_test_", "ABCDEFGHIJKLMNOPQRSTUVWX"),
            "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            "Bearer some-opaque-token-value",
            "password=hunter2",
            "password=FIXTURE_VALUE_NOT_REAL",
            "github_pat__________________________________________________",
            "AIza___________________________________",
            "xoxb-NOT-A-REAL-SLACK-TOKEN-FIXTURE",
            "-----BEGIN FIXTURE PRIVATE KEY-----\nFIXTURE_KEY_CONTENT_NOT_REAL\n-----END FIXTURE PRIVATE KEY-----",
        ];

        proptest! {
            #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

            #[test]
            fn prop_secret_pattern_scrubbing_in_shareable_artifacts(
                report in arb_analysis_report()
            ) {
                let mut report_with_secrets = report.clone();

                // Inject secrets into observations
                for (i, obs) in report_with_secrets.observations.iter_mut().enumerate() {
                    let idx = i % KNOWN_SECRETS.len();
                    obs.stdout = format!("output {}", KNOWN_SECRETS[idx]);
                    obs.stderr = format!("err {}", KNOWN_SECRETS[(idx + 1) % KNOWN_SECRETS.len()]);
                    obs.probe_command = format!(
                        "cmd {}", KNOWN_SECRETS[(idx + 2) % KNOWN_SECRETS.len()]
                    );
                }

                // Inject a secret into the probe spec
                match &mut report_with_secrets.request.probe {
                    ProbeSpec::Shell { script, .. } => {
                        *script = format!("run with {}", KNOWN_SECRETS[0]);
                    }
                    ProbeSpec::Exec { program, args, .. } => {
                        *program = format!("cmd_{}", KNOWN_SECRETS[0]);
                        if !args.is_empty() {
                            args[0] = format!(
                                "--token={}",
                                KNOWN_SECRETS[1 % KNOWN_SECRETS.len()]
                            );
                        }
                    }
                }

                // Apply redaction with default_safe policy
                let redacted = redact_report(
                    &report_with_secrets,
                    &RedactionPolicy::default_safe(),
                );

                // Serialize to JSON
                let json = serde_json::to_string(&redacted)?;

                // Assert none of the known secrets appear in the output
                for secret in KNOWN_SECRETS {
                    prop_assert!(
                        !json.contains(secret),
                        "Redacted JSON must not contain known secret '{}'",
                        secret
                    );
                }
            }
        }
    }
}
