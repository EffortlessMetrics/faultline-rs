//! Reference merge-queue diagnosis and recovery controller.
//!
//! The controller keeps diagnostic authority separate from authority to
//! mutate a queue: it observes a requested baseline + ordered entries +
//! checks, produces evidence-backed findings, proposes a recovery plan, and
//! verifies the reconstructed queue. It never mutates an external queue or
//! merges anything on its own.
//!
//! Strategy:
//! 1. Evaluate the baseline and queue head for every check.
//! 2. For a failing check, run Faultline's prefix localization on the
//!    cumulative synthetic queue states.
//! 3. Reconstruct the implicated change alone on the baseline. An isolated
//!    failure is causal attribution; otherwise run bounded delta debugging
//!    over the failing prefix to find a minimal failing subset and verify
//!    that each member passes individually (an interaction). A subset that
//!    fails without the implicated change is a dependency effect, because the
//!    queue passed until that change was added; it is never attributed.
//! 4. Remove attributed entries and continue on the remaining queue so
//!    multiple independent faults are found without starting over. Observed
//!    states, materializations, and probe results are cached by content
//!    identity.
//! 5. Propose a recovery plan only when policy permits it, and verify the
//!    reconstructed queue against the same evidence fingerprint.

use faultline_app::FaultlineApp;
use faultline_codes::ObservationClass;
use faultline_ports::{CheckoutPort, HistoryPort, ProbePort, QueueIntegrationPort, RunStorePort};
use faultline_types::{
    AnalysisReport, AnalysisRequest, AttributionBasis, BoundaryBasis, CheckedOutRevision, CommitId,
    Confidence, DiagnosticFinding, ExperimentEvidence, FaultlineError, HistoryMode,
    IntegrationStrategy, LocalizationOutcome, PathChange, ProbeObservation, ProbeSpec, QueueEntry,
    RedactionPolicy, Result, RevisionSequence, RevisionSpec, RunHandle, SearchPolicy,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

/// Version of the serialized queue manifest (`QueueDiagnosisRequest`).
pub const QUEUE_REQUEST_SCHEMA_VERSION: &str = "0.1.0";
/// Version of serialized queue diagnosis, recovery, and verification artifacts.
pub const QUEUE_REPORT_SCHEMA_VERSION: &str = "0.2.0";

fn default_queue_request_schema_version() -> String {
    QUEUE_REQUEST_SCHEMA_VERSION.to_string()
}

fn default_repo_root() -> PathBuf {
    PathBuf::from(".")
}

fn default_require_reproduction_fidelity() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NamedCheck {
    pub id: String,
    pub probe: ProbeSpec,
    /// Optional literal substring expected in a failing probe's output (or in
    /// a supplied failing observation's `failure_signature`) to establish that
    /// the investigated failure mechanism was reproduced.
    #[serde(default)]
    pub expected_failure_signature: Option<String>,
}

impl NamedCheck {
    /// Stable identity of the check definition, independent of its queue
    /// position. Supplied CI observations must match this and the probe spec.
    pub fn check_fingerprint(&self) -> String {
        let payload = serde_json::json!({
            "id": self.id,
            "probe": self.probe,
            "expected_failure_signature": self.expected_failure_signature,
        });
        faultline_types::stable_hash(payload.to_string().as_bytes())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct QueueDiagnosisPolicy {
    /// Prefix-search policy. Queue diagnosis runs each check once per queue
    /// state, so `flake_policy.retries` must be 0.
    pub search: SearchPolicy,
    pub max_subset_experiments: usize,
    pub max_total_probes: Option<usize>,
    pub max_diagnosis_rounds: usize,
    /// When true, a recovery plan is refused if an attribution rests only on
    /// an `observed_adjacent` boundary. Sampling or exhaustive verification
    /// is required before acting.
    #[serde(default)]
    pub require_verified_boundary: bool,
    /// When true (default), authoritative attribution requires the
    /// reconstructed full queue tree to match the supplied failed merge-group
    /// commit when one is provided, and refuses when none is provided.
    #[serde(default = "default_require_reproduction_fidelity")]
    pub require_reproduction_fidelity: bool,
    /// When true, a check with an `expected_failure_signature` that cannot be
    /// matched is refused instead of merely reporting mechanism uncertainty.
    #[serde(default)]
    pub require_failure_signature_match: bool,
}

impl Default for QueueDiagnosisPolicy {
    fn default() -> Self {
        Self {
            search: SearchPolicy::default(),
            max_subset_experiments: 64,
            max_total_probes: Some(256),
            max_diagnosis_rounds: 32,
            require_verified_boundary: false,
            require_reproduction_fidelity: true,
            require_failure_signature_match: false,
        }
    }
}

/// Prior CI evidence that may be reused instead of executing an equivalent
/// predicate again. Every material identity dimension is explicit so a
/// different repository, tree, check definition, or environment cannot
/// silently stand in for the observation being investigated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SuppliedObservation {
    /// Stable identifier of this supplied evidence record (for example a CI
    /// run/job or check-run identifier).
    pub id: String,
    /// Human/traceable origin such as `github-actions:run:123:job:456`.
    pub source: String,
    pub repository: String,
    pub commit: CommitId,
    pub tree: CommitId,
    pub check_id: String,
    pub check_fingerprint: String,
    pub environment_fingerprint: String,
    pub class: ObservationClass,
    /// Observed failure signature for failing observations. Must be present
    /// and match the check's expected signature when one is configured.
    #[serde(default)]
    pub failure_signature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReusedEvidence {
    pub supplied_id: String,
    pub source: String,
    pub check_id: String,
    pub supplied_commit: CommitId,
    pub observed_commit: CommitId,
    pub class: ObservationClass,
    /// `exact_commit` or `tree_equivalent_expected_head`.
    pub equivalence: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RejectedEvidence {
    pub supplied_id: String,
    pub check_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FidelityStatus {
    /// Reconstructed full-queue tree equals the supplied failed merge-group
    /// commit tree under the declared integration strategy.
    Verified,
    /// Reconstructed and expected trees differ; no authoritative attribution.
    Mismatch,
    /// No failed merge-group commit was supplied.
    NotProvided,
    /// Expected or reconstructed commit/tree could not be resolved.
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FidelityAssessment {
    pub strategy: IntegrationStrategy,
    pub expected_commit: Option<CommitId>,
    pub expected_tree: Option<CommitId>,
    pub reconstructed_commit: Option<CommitId>,
    pub reconstructed_tree: Option<CommitId>,
    pub status: FidelityStatus,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckObservationSummary {
    pub check_id: String,
    pub class: ObservationClass,
    pub failure_signature_checked: bool,
    pub failure_signature_matched: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ReproductionAssessment {
    /// The reconstructed full queue reproduced a failing check. Whether the
    /// failure mechanism was verified depends on the expected signature.
    Reproduced {
        failing_checks: Vec<String>,
        mechanism_verified: bool,
    },
    /// The reconstructed queue passed the supplied checks when its tree
    /// matched the failed commit tree. This is inability to reproduce, not
    /// proof that the original failure was transient.
    NotReproduced {
        observed_checks: Vec<CheckObservationSummary>,
        reasons: Vec<String>,
    },
    /// The reconstructed queue failed, but the failure output/signature did
    /// not establish equivalence with the failure being investigated.
    MechanismUnverified {
        failing_checks: Vec<String>,
        reasons: Vec<String>,
    },
    /// Reproduction fidelity was not established (missing or mismatched
    /// failed merge-group commit/tree).
    FidelityNotEstablished { reasons: Vec<String> },
    /// The known-good baseline itself failed one or more checks.
    BaselineNotGood { failing_checks: Vec<String> },
    /// Reproduction could not be assessed (for example budget exhaustion, an
    /// unapplicable change, or a queue head check that was skipped or timed
    /// out).
    Incomplete { reasons: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct QueueDiagnosisRequest {
    #[serde(default = "default_queue_request_schema_version")]
    pub schema_version: String,
    #[serde(default = "default_repo_root")]
    pub repo_root: PathBuf,
    /// Known-good baseline commit the queue starts from. This, every entry
    /// head, and `expected_failed_commit` must be full object ids: a branch
    /// or tag name could move without making a plan stale.
    pub base: CommitId,
    /// Ordered queue entries; order is part of the queue identity.
    pub entries: Vec<QueueEntry>,
    pub checks: Vec<NamedCheck>,
    pub policy: QueueDiagnosisPolicy,
    /// Actual failed merge-group/queue commit from CI. Required for
    /// authoritative attribution under the default policy.
    #[serde(default)]
    pub expected_failed_commit: Option<CommitId>,
    /// Representation to materialize for the queue.
    #[serde(default)]
    pub integration_strategy: IntegrationStrategy,
    /// Repository identity (for example `github.com/org/repo`). Required to
    /// accept supplied CI observations.
    #[serde(default)]
    pub repository_identity: Option<String>,
    /// Toolchain/OS/run-environment identity for supplied observations.
    #[serde(default)]
    pub environment_fingerprint: Option<String>,
    /// External queue generation/composition identity for stale-generation
    /// detection and deduplication.
    #[serde(default)]
    pub queue_generation: Option<String>,
    /// Prior CI observations available for reuse after identity validation.
    #[serde(default)]
    pub supplied_observations: Vec<SuppliedObservation>,
}

impl QueueDiagnosisRequest {
    /// Stable identity of the queue composition, failed commit, strategy,
    /// checks, policy, and supplied evidence. A plan is stale if this changes
    /// before the queue is reconstructed.
    pub fn evidence_fingerprint(&self) -> String {
        let payload = serde_json::json!({
            "base": self.base.0,
            "entries": self.entries,
            "checks": self.checks,
            "policy": self.policy,
            "expected_failed_commit": self.expected_failed_commit,
            "integration_strategy": self.integration_strategy,
            "repository_identity": self.repository_identity,
            "environment_fingerprint": self.environment_fingerprint,
            "queue_generation": self.queue_generation,
            "supplied_observations": self.supplied_observations,
        });
        faultline_types::stable_hash(payload.to_string().as_bytes())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QueueAccounting {
    /// Total executions of a probe predicate during this investigation.
    pub predicate_executions: usize,
    /// Subset of executions spent verifying the reconstructed queue.
    pub verification_executions: usize,
    /// Subset of executions spent in Faultline prefix searches.
    pub prefix_search_executions: usize,
    /// In-investigation observation cache hits.
    pub cache_reuses: usize,
    /// Supplied CI observations reused without executing the predicate.
    pub reused_observations: usize,
    /// Supplied observations rejected by identity/signature validation.
    pub rejected_supplied_observations: usize,
    pub checkouts: usize,
    /// Queue reconstruction/integration calls (includes cached misses only).
    pub integration_calls: usize,
    pub subset_experiments: usize,
    pub search_runs: usize,
    /// Sum of raw probe durations for newly executed predicates.
    pub total_probe_duration_ms: u64,
}

/// Comparative compute measurements shipped with a recovery artifact so a
/// consumer can see what the diagnosis cost relative to elementary baselines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BaselineComparison {
    pub queue_entries: usize,
    /// One predicate execution per queue entry (naive sequential testing).
    pub naive_sequential_probes: usize,
    /// Ideal binary-narrowing executions for one transition over this queue:
    /// two endpoint probes plus one midpoint per level.
    pub ideal_binary_probes: usize,
    /// Actual predicate executions for the whole recovery investigation.
    pub faultline_predicate_executions: usize,
    /// Subset of executions attributable to Faultline's prefix searches.
    pub faultline_prefix_search_executions: usize,
    /// Subset of executions spent verifying the reconstructed queue.
    pub faultline_verification_executions: usize,
    /// Probe results satisfied from the in-investigation observation cache.
    pub faultline_cache_reuses: usize,
    /// Supplied CI observations reused instead of executing the predicate.
    pub faultline_reused_observations: usize,
    /// Queue reconstruction calls (synthetic states / subset states).
    pub faultline_queue_reconstruction_calls: usize,
    pub faultline_subset_experiments: usize,
    pub faultline_search_runs: usize,
}

/// Ideal probe executions for binary narrowing over `n` revisions with known
/// endpoints (two endpoint probes plus one per level).
pub fn ideal_binary_probes(n: usize) -> usize {
    if n < 2 {
        return n;
    }
    let mut width = n - 1;
    let mut levels = 0usize;
    while width > 1 {
        width = width.div_ceil(2);
        levels += 1;
    }
    2 + levels
}

pub fn naive_sequential_probes(n: usize) -> usize {
    n
}

fn baseline_comparison(queue_entries: usize, accounting: &QueueAccounting) -> BaselineComparison {
    BaselineComparison {
        queue_entries,
        naive_sequential_probes: naive_sequential_probes(queue_entries),
        ideal_binary_probes: ideal_binary_probes(queue_entries),
        faultline_predicate_executions: accounting.predicate_executions,
        faultline_prefix_search_executions: accounting.prefix_search_executions,
        faultline_verification_executions: accounting.verification_executions,
        faultline_cache_reuses: accounting.cache_reuses,
        faultline_reused_observations: accounting.reused_observations,
        faultline_queue_reconstruction_calls: accounting.integration_calls,
        faultline_subset_experiments: accounting.subset_experiments,
        faultline_search_runs: accounting.search_runs,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExperimentRecord {
    pub check_id: String,
    /// Queue entry ids in this reconstructed state (empty means baseline).
    pub entries: Vec<String>,
    pub commit: CommitId,
    pub class: ObservationClass,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum QueueDiagnosisStatus {
    Complete,
    QueuePasses,
    BaselineNotGood,
    Inconclusive,
    BudgetExhausted,
    UnapplicableChange,
    /// Reconstructed tree does not match the supplied failed merge-group
    /// commit tree, so attribution would not be authoritative.
    FidelityMismatch,
    /// No usable failed merge-group commit/fidelity was supplied or readable.
    FidelityUnverified,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct QueueDiagnosisReport {
    pub schema_version: String,
    pub evidence_fingerprint: String,
    pub base: CommitId,
    pub entries: Vec<QueueEntry>,
    pub checks: Vec<NamedCheck>,
    pub policy: QueueDiagnosisPolicy,
    pub status: QueueDiagnosisStatus,
    pub status_reasons: Vec<String>,
    pub findings: Vec<DiagnosticFinding>,
    pub experiments: Vec<ExperimentRecord>,
    pub accounting: QueueAccounting,
    pub fidelity: FidelityAssessment,
    pub reproduction: ReproductionAssessment,
    pub reused_evidence: Vec<ReusedEvidence>,
    pub rejected_evidence: Vec<RejectedEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecoveryPlanDecision {
    Proposed,
    NoAction,
    Refused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecoveryPlan {
    pub schema_version: String,
    pub evidence_fingerprint: String,
    pub decision: RecoveryPlanDecision,
    pub quarantined_entries: Vec<String>,
    pub kept_entries: Vec<String>,
    pub reasons: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VerifiedCheck {
    pub check_id: String,
    pub commit: CommitId,
    pub class: ObservationClass,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RecoveryVerification {
    Verified {
        reconstructed_entries: Vec<String>,
        checks: Vec<VerifiedCheck>,
    },
    Failed {
        reconstructed_entries: Vec<String>,
        checks: Vec<VerifiedCheck>,
        failing_checks: Vec<String>,
    },
    StaleEvidence {
        expected: String,
        actual: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecoveryVerificationArtifact {
    pub schema_version: String,
    pub plan_evidence_fingerprint: String,
    pub current_evidence_fingerprint: String,
    pub verification: RecoveryVerification,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RecoveryOutcome {
    Recovered {
        final_entries: Vec<String>,
        verified_checks: Vec<String>,
    },
    NoAction {
        reasons: Vec<String>,
    },
    Refused {
        reasons: Vec<String>,
    },
    StaleEvidence {
        expected: String,
        actual: String,
    },
    RecoveryFailed {
        failing_checks: Vec<String>,
        reasons: Vec<String>,
    },
    DiagnosisInconclusive {
        status: QueueDiagnosisStatus,
        reasons: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RecoveryReport {
    pub schema_version: String,
    pub diagnosis: QueueDiagnosisReport,
    pub plan: RecoveryPlan,
    pub verification: Option<RecoveryVerification>,
    pub outcome: RecoveryOutcome,
    pub accounting: QueueAccounting,
    pub comparison: BaselineComparison,
    #[serde(default)]
    pub wall_clock_ms: u64,
}

impl RecoveryReport {
    /// Copy of this report for writing to a shareable artifact.
    ///
    /// Check definitions and free-text reasons are redacted. The plan's
    /// entries, decision, and evidence fingerprint are kept, so the result
    /// can still be verified against the original manifest.
    pub fn redacted(&self, policy: &RedactionPolicy) -> Self {
        let mut report = self.clone();
        for check in &mut report.diagnosis.checks {
            faultline_types::redact_probe_spec(&mut check.probe, policy);
        }
        if !policy.scrub_secrets {
            return report;
        }
        let scrub = |texts: &mut Vec<String>| {
            for text in texts {
                *text = faultline_types::scrub_secrets(text);
            }
        };
        let diagnosis = &mut report.diagnosis;
        for signature in diagnosis
            .checks
            .iter_mut()
            .filter_map(|check| check.expected_failure_signature.as_mut())
        {
            *signature = faultline_types::scrub_secrets(signature);
        }
        for rejected in &mut diagnosis.rejected_evidence {
            rejected.reason = faultline_types::scrub_secrets(&rejected.reason);
        }
        for finding in &mut diagnosis.findings {
            if let AttributionBasis::Unresolved { reasons } = &mut finding.basis {
                scrub(reasons);
            }
        }
        scrub(&mut diagnosis.status_reasons);
        scrub(&mut diagnosis.fidelity.reasons);
        match &mut diagnosis.reproduction {
            ReproductionAssessment::NotReproduced { reasons, .. }
            | ReproductionAssessment::MechanismUnverified { reasons, .. }
            | ReproductionAssessment::FidelityNotEstablished { reasons }
            | ReproductionAssessment::Incomplete { reasons } => scrub(reasons),
            ReproductionAssessment::Reproduced { .. }
            | ReproductionAssessment::BaselineNotGood { .. } => {}
        }
        scrub(&mut report.plan.reasons);
        scrub(&mut report.plan.notes);
        match &mut report.outcome {
            RecoveryOutcome::NoAction { reasons }
            | RecoveryOutcome::Refused { reasons }
            | RecoveryOutcome::RecoveryFailed { reasons, .. }
            | RecoveryOutcome::DiagnosisInconclusive { reasons, .. } => scrub(reasons),
            RecoveryOutcome::Recovered { .. } | RecoveryOutcome::StaleEvidence { .. } => {}
        }
        report
    }
}

/// Memory-only run store used by the controller's internal localization
/// searches; the controller's own oracle provides cross-run reuse.
struct MemoryRunStore;

impl RunStorePort for MemoryRunStore {
    fn prepare_run(&self, request: &AnalysisRequest) -> Result<RunHandle> {
        Ok(RunHandle {
            id: request.fingerprint(),
            root: PathBuf::from("/memory/faultline-queue"),
            resumed: false,
            schema_version: faultline_types::ANALYSIS_REPORT_SCHEMA_VERSION.into(),
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
        })
    }

    fn load_observations(&self, _run: &RunHandle) -> Result<Vec<ProbeObservation>> {
        Ok(Vec::new())
    }

    fn save_observation(&self, _run: &RunHandle, _observation: &ProbeObservation) -> Result<()> {
        Ok(())
    }

    fn save_report(&self, _run: &RunHandle, _report: &AnalysisReport) -> Result<()> {
        Ok(())
    }

    fn load_report(&self, _run: &RunHandle) -> Result<Option<AnalysisReport>> {
        Ok(None)
    }

    fn save_probe_logs(
        &self,
        _run: &RunHandle,
        _commit_sha: &str,
        _stdout: &str,
        _stderr: &str,
    ) -> Result<()> {
        Ok(())
    }

    fn clear_observations(&self, _run: &RunHandle) -> Result<()> {
        Ok(())
    }

    fn delete_run(&self, _run: &RunHandle) -> Result<()> {
        Ok(())
    }
}

struct CountingCheckout<'a> {
    inner: &'a dyn CheckoutPort,
    count: &'a Cell<usize>,
}

impl CheckoutPort for CountingCheckout<'_> {
    fn checkout_revision(&self, commit: &CommitId) -> Result<CheckedOutRevision> {
        self.count.set(self.count.get() + 1);
        self.inner.checkout_revision(commit)
    }

    fn cleanup_checkout(&self, checkout: &CheckedOutRevision) -> Result<()> {
        self.inner.cleanup_checkout(checkout)
    }
}

/// History limited to the baseline and one synthetic state per queue entry.
///
/// Walking the synthetic commits with Git would also visit PR-side commits
/// under the merge strategy and intermediate commits under rebase. Neither is
/// a state the queue would land, and neither maps to an entry.
struct QueueStateHistory<'a> {
    inner: &'a dyn HistoryPort,
    revisions: Vec<CommitId>,
}

impl HistoryPort for QueueStateHistory<'_> {
    fn linearize(
        &self,
        _good: &RevisionSpec,
        _bad: &RevisionSpec,
        _mode: HistoryMode,
    ) -> Result<RevisionSequence> {
        Ok(RevisionSequence {
            revisions: self.revisions.clone(),
        })
    }

    fn changed_paths(&self, from: &CommitId, to: &CommitId) -> Result<Vec<PathChange>> {
        self.inner.changed_paths(from, to)
    }

    fn codeowners_for_paths(&self, paths: &[String]) -> Result<HashMap<String, Option<String>>> {
        self.inner.codeowners_for_paths(paths)
    }

    /// Owner hints appear only in localization reports, which the queue
    /// discards, so it does not read the history for them.
    fn blame_frequency(&self, _paths: &[String]) -> Result<HashMap<String, Option<String>>> {
        Ok(HashMap::new())
    }
}

/// What one reconstructed entry subset says about the investigated failure.
enum StateEvaluation {
    Passed(CommitId),
    /// Failed, with the expected failure signature when one is declared.
    Failed(CommitId),
    /// Neither a pass nor the investigated failure; the text completes a
    /// sentence whose subject is the subset.
    Unusable(String),
}

struct Oracle<'a> {
    request: &'a QueueDiagnosisRequest,
    base: &'a CommitId,
    checkouts: &'a dyn CheckoutPort,
    checkout_count: &'a Cell<usize>,
    probe: &'a dyn ProbePort,
    integration: &'a dyn QueueIntegrationPort,
    cache: RefCell<HashMap<(String, String), ProbeObservation>>,
    supplied_sources: RefCell<HashMap<(String, String), SuppliedObservation>>,
    materials: RefCell<HashMap<String, std::result::Result<Vec<CommitId>, String>>>,
    tree_cache: RefCell<HashMap<String, std::result::Result<CommitId, String>>>,
    commit_entries: RefCell<HashMap<String, Vec<String>>>,
    experiments: RefCell<Vec<ExperimentRecord>>,
    reused_evidence: RefCell<Vec<ReusedEvidence>>,
    rejected_evidence: RefCell<Vec<RejectedEvidence>>,
    rejected_keys: RefCell<std::collections::HashSet<(String, String, String)>>,
    accounting: RefCell<QueueAccounting>,
    in_prefix_search: Cell<bool>,
    in_verification: Cell<bool>,
    max_total_probes: Option<usize>,
    max_subset_experiments: usize,
}

impl<'a> Oracle<'a> {
    fn snapshot_accounting(&self) -> QueueAccounting {
        let mut accounting = self.accounting.borrow().clone();
        accounting.checkouts = self.checkout_count.get();
        accounting
    }

    fn experiments(&self) -> Vec<ExperimentRecord> {
        self.experiments.borrow().clone()
    }

    fn reused_evidence(&self) -> Vec<ReusedEvidence> {
        self.reused_evidence.borrow().clone()
    }

    fn rejected_evidence(&self) -> Vec<RejectedEvidence> {
        self.rejected_evidence.borrow().clone()
    }

    fn tree_of(&self, commit: &CommitId) -> Result<CommitId> {
        if let Some(cached) = self.tree_cache.borrow().get(&commit.0) {
            return match cached {
                Ok(tree) => Ok(tree.clone()),
                Err(message) => Err(FaultlineError::Git(message.clone())),
            };
        }
        let result = self
            .integration
            .tree_id(commit)
            .map_err(|err| err.to_string());
        self.tree_cache
            .borrow_mut()
            .insert(commit.0.clone(), result.clone());
        result.map_err(FaultlineError::Git)
    }

    fn materialize_entries(&self, entries: &[QueueEntry]) -> Result<Vec<CommitId>> {
        if entries.is_empty() {
            self.commit_entries
                .borrow_mut()
                .insert(self.base.0.clone(), Vec::new());
            return Ok(Vec::new());
        }
        let key = entries
            .iter()
            .map(|entry| format!("{}:{}", entry.id, entry.head.0))
            .collect::<Vec<_>>()
            .join("\u{1f}");
        if let Some(cached) = self.materials.borrow().get(&key) {
            return match cached {
                Ok(states) => Ok(states.clone()),
                Err(message) => Err(FaultlineError::Integration(message.clone())),
            };
        }
        self.accounting.borrow_mut().integration_calls += 1;
        let result = self.integration.integrate_with_strategy(
            self.base,
            entries,
            self.request.integration_strategy,
        );
        // Only a change that does not apply says something about the queue. Any
        // other failure is environmental and must keep its kind.
        let result = match result {
            Ok(states) => Ok(states),
            Err(FaultlineError::Integration(message)) => Err(message),
            Err(err) => return Err(err),
        };
        if let Ok(states) = &result {
            let ids: Vec<String> = entries.iter().map(|entry| entry.id.clone()).collect();
            let mut map = self.commit_entries.borrow_mut();
            for (index, commit) in states.iter().enumerate() {
                if let Some(prefix) = ids.get(..=index) {
                    map.insert(commit.0.clone(), prefix.to_vec());
                }
            }
        }
        self.materials.borrow_mut().insert(key, result.clone());
        match result {
            Ok(states) => Ok(states),
            Err(message) => Err(FaultlineError::Integration(message)),
        }
    }

    fn record_rejected(&self, observation: &SuppliedObservation, reason: String) {
        let key = (
            observation.id.clone(),
            observation.check_id.clone(),
            observation.commit.0.clone(),
        );
        if self.rejected_keys.borrow_mut().insert(key) {
            self.accounting.borrow_mut().rejected_supplied_observations += 1;
            self.rejected_evidence.borrow_mut().push(RejectedEvidence {
                supplied_id: observation.id.clone(),
                check_id: observation.check_id.clone(),
                reason,
            });
        }
    }

    fn is_full_queue_head(&self, commit: &CommitId) -> bool {
        let expected_ids: Vec<String> = self
            .request
            .entries
            .iter()
            .map(|entry| entry.id.clone())
            .collect();
        if expected_ids.is_empty() {
            return commit == self.base;
        }
        self.commit_entries
            .borrow()
            .get(&commit.0)
            .is_some_and(|ids| ids == &expected_ids)
    }

    fn try_supplied(
        &self,
        commit: &CommitId,
        check: &NamedCheck,
    ) -> Result<Option<ProbeObservation>> {
        if self.request.supplied_observations.is_empty() {
            return Ok(None);
        }
        let candidates: Vec<SuppliedObservation> = self
            .request
            .supplied_observations
            .iter()
            .filter(|observation| observation.check_id == check.id)
            .cloned()
            .collect();
        if candidates.is_empty() {
            return Ok(None);
        }
        let actual_tree = match self.tree_of(commit) {
            Ok(tree) => tree,
            Err(err) => {
                for observation in &candidates {
                    self.record_rejected(
                        observation,
                        format!("cannot resolve tree for {commit:?}: {err}"),
                    );
                }
                return Ok(None);
            }
        };
        let check_fingerprint = check.check_fingerprint();
        let expected_failed = self.request.expected_failed_commit.as_ref();
        let full_head = self.is_full_queue_head(commit);
        let mut identified = Vec::new();
        let mut accepted = None;
        for observation in candidates {
            let mut rejection = None;
            if observation.commit != *commit {
                let expected_head_equivalence =
                    expected_failed == Some(&observation.commit) && full_head;
                if expected_head_equivalence {
                    // Tree equality below must still hold before reuse.
                } else if full_head && observation.tree == actual_tree {
                    rejection = Some(format!(
                        "commit identity mismatch: observing {}, observation is for {} (tree-equivalent substitution is allowed only for the full queue head matching the failed merge-group commit)",
                        commit.0, observation.commit.0
                    ));
                } else {
                    // Observation belongs to a different queue state; it is not
                    // a candidate for this commit and is not a rejection.
                    continue;
                }
            }
            if rejection.is_none()
                && self.request.repository_identity.as_deref()
                    != Some(observation.repository.as_str())
            {
                rejection = Some(format!(
                    "repository identity mismatch: manifest has {:?}, observation has '{}'",
                    self.request.repository_identity, observation.repository
                ));
            } else if rejection.is_none()
                && self.request.environment_fingerprint.as_deref()
                    != Some(observation.environment_fingerprint.as_str())
            {
                rejection = Some(format!(
                    "environment fingerprint mismatch: manifest has {:?}, observation has '{}'",
                    self.request.environment_fingerprint, observation.environment_fingerprint
                ));
            } else if rejection.is_none() && observation.check_fingerprint != check_fingerprint {
                rejection = Some(format!(
                    "check definition fingerprint mismatch: expected '{check_fingerprint}', observation has '{}'",
                    observation.check_fingerprint
                ));
            } else if rejection.is_none() && observation.tree != actual_tree {
                rejection = Some(format!(
                    "tree identity mismatch: reconstructed state has {}, observation has {}",
                    actual_tree.0, observation.tree.0
                ));
            }
            if rejection.is_none() {
                identified.push(observation.clone());
            }
            if rejection.is_none()
                && observation.class == ObservationClass::Fail
                && let Some(expected_signature) = &check.expected_failure_signature
            {
                match &observation.failure_signature {
                    Some(actual)
                        if actual == expected_signature || actual.contains(expected_signature) => {}
                    Some(actual) => {
                        rejection = Some(format!(
                            "failure signature mismatch: expected '{expected_signature}', observation has '{actual}'"
                        ));
                    }
                    None => {
                        rejection = Some(format!(
                            "failing supplied observation has no failure_signature; expected '{expected_signature}'"
                        ));
                    }
                }
            }
            if let Some(reason) = rejection {
                self.record_rejected(&observation, reason);
                continue;
            }
            if accepted.is_none() {
                accepted = Some(observation);
            }
        }
        // Records for one state that disagree prove nothing about it, whatever
        // order they were supplied in; the predicate has to run.
        if let Some(first) = identified.first()
            && identified.iter().any(|other| other.class != first.class)
        {
            let classes = identified
                .iter()
                .map(|observation| format!("'{}' is {:?}", observation.id, observation.class))
                .collect::<Vec<_>>()
                .join(", ");
            for observation in &identified {
                self.record_rejected(
                    observation,
                    format!(
                        "conflicting supplied observations for check '{}' at {}: {classes}",
                        check.id, commit.0
                    ),
                );
            }
            return Ok(None);
        }
        if let Some(observation) = accepted {
            let key = (check.id.clone(), commit.0.clone());
            let equivalence = if observation.commit == *commit {
                "exact_commit"
            } else {
                "tree_equivalent_expected_head"
            };
            let synthetic = ProbeObservation {
                commit: commit.clone(),
                class: observation.class,
                kind: check.probe.kind(),
                exit_code: None,
                timed_out: false,
                duration_ms: 0,
                stdout: String::new(),
                stderr: String::new(),
                sequence_index: 0,
                signal_number: None,
                probe_command: String::new(),
                working_dir: String::new(),
                flake_signal: None,
            };
            self.accounting.borrow_mut().reused_observations += 1;
            self.reused_evidence.borrow_mut().push(ReusedEvidence {
                supplied_id: observation.id.clone(),
                source: observation.source.clone(),
                check_id: check.id.clone(),
                supplied_commit: observation.commit.clone(),
                observed_commit: commit.clone(),
                class: observation.class,
                equivalence: equivalence.to_string(),
            });
            self.supplied_sources
                .borrow_mut()
                .insert(key.clone(), observation);
            self.cache.borrow_mut().insert(key, synthetic.clone());
            return Ok(Some(synthetic));
        }
        Ok(None)
    }

    fn observe_in_checkout(
        &self,
        checkout: &CheckedOutRevision,
        check: &NamedCheck,
    ) -> Result<ProbeObservation> {
        let key = (check.id.clone(), checkout.commit.0.clone());
        if let Some(observation) = self.cache.borrow().get(&key).cloned() {
            self.accounting.borrow_mut().cache_reuses += 1;
            return Ok(observation);
        }
        if let Some(max) = self.max_total_probes {
            let used = self.accounting.borrow().predicate_executions;
            if used >= max {
                return Err(FaultlineError::BudgetExhausted(format!(
                    "predicate execution budget {max} exhausted before probing check '{}' at {}",
                    check.id, checkout.commit.0
                )));
            }
        }
        {
            let mut accounting = self.accounting.borrow_mut();
            accounting.predicate_executions += 1;
            if self.in_prefix_search.get() {
                accounting.prefix_search_executions += 1;
            }
            if self.in_verification.get() {
                accounting.verification_executions += 1;
            }
        }
        let observation = self.probe.run(checkout, &check.probe)?;
        self.accounting.borrow_mut().total_probe_duration_ms += observation.duration_ms;
        self.cache.borrow_mut().insert(key, observation.clone());
        let entries = self
            .commit_entries
            .borrow()
            .get(&checkout.commit.0)
            .cloned()
            .unwrap_or_default();
        self.experiments.borrow_mut().push(ExperimentRecord {
            check_id: check.id.clone(),
            entries,
            commit: checkout.commit.clone(),
            class: observation.class,
        });
        Ok(observation)
    }

    fn observe_observation_at_commit(
        &self,
        commit: &CommitId,
        check: &NamedCheck,
    ) -> Result<ProbeObservation> {
        let key = (check.id.clone(), commit.0.clone());
        if let Some(observation) = self.cache.borrow().get(&key).cloned() {
            self.accounting.borrow_mut().cache_reuses += 1;
            return Ok(observation);
        }
        if let Some(supplied) = self.try_supplied(commit, check)? {
            return Ok(supplied);
        }
        let checkout = self.checkouts.checkout_revision(commit)?;
        let observed = self.observe_in_checkout(&checkout, check);
        let cleanup = self.checkouts.cleanup_checkout(&checkout);
        match (observed, cleanup) {
            (Ok(observation), Ok(())) => Ok(observation),
            (Err(err), _) | (Ok(_), Err(err)) => Err(err),
        }
    }

    fn observe_at_commit(&self, commit: &CommitId, check: &NamedCheck) -> Result<ObservationClass> {
        Ok(self.observe_observation_at_commit(commit, check)?.class)
    }

    fn failure_signature_matches(&self, commit: &CommitId, check: &NamedCheck) -> Option<bool> {
        let expected = check.expected_failure_signature.as_ref()?;
        let key = (check.id.clone(), commit.0.clone());
        if let Some(supplied) = self.supplied_sources.borrow().get(&key) {
            return Some(
                supplied
                    .failure_signature
                    .as_deref()
                    .is_some_and(|actual| actual == expected || actual.contains(expected)),
            );
        }
        let cache = self.cache.borrow();
        let observation = cache.get(&key)?;
        Some(observation.stdout.contains(expected) || observation.stderr.contains(expected))
    }

    fn evaluate_entries(
        &self,
        entries: &[QueueEntry],
        check: &NamedCheck,
        count_subset: bool,
    ) -> Result<StateEvaluation> {
        if count_subset {
            let mut accounting = self.accounting.borrow_mut();
            if accounting.subset_experiments >= self.max_subset_experiments {
                return Err(FaultlineError::BudgetExhausted(format!(
                    "subset experiment budget {} exhausted before checking '{}'",
                    self.max_subset_experiments, check.id
                )));
            }
            accounting.subset_experiments += 1;
        }
        let states = match self.materialize_entries(entries) {
            Ok(states) => states,
            Err(FaultlineError::Integration(message)) => {
                return Ok(StateEvaluation::Unusable(format!(
                    "could not be reconstructed: {message}"
                )));
            }
            Err(err) => return Err(err),
        };
        let commit = states.last().cloned().unwrap_or_else(|| self.base.clone());
        Ok(match self.observe_at_commit(&commit, check)? {
            ObservationClass::Pass => StateEvaluation::Passed(commit),
            ObservationClass::Fail
                if self.failure_signature_matches(&commit, check) == Some(false) =>
            {
                StateEvaluation::Unusable("failed without the expected failure signature".into())
            }
            ObservationClass::Fail => StateEvaluation::Failed(commit),
            other => StateEvaluation::Unusable(format!("evaluated as {other:?}")),
        })
    }
}

struct ScopedProbe<'a> {
    oracle: &'a Oracle<'a>,
    check: &'a NamedCheck,
}

impl ProbePort for ScopedProbe<'_> {
    fn run(&self, checkout: &CheckedOutRevision, _probe: &ProbeSpec) -> Result<ProbeObservation> {
        self.oracle.observe_in_checkout(checkout, self.check)
    }
}

#[derive(Debug)]
enum AttributionResult {
    Independent {
        entry_id: String,
        isolated_commit: CommitId,
    },
    Interaction {
        minimal_subset: Vec<String>,
        individual_passing: Vec<ExperimentEvidence>,
        combined_failing: ExperimentEvidence,
    },
    Unresolved {
        reasons: Vec<String>,
    },
}

pub struct QueueController<'a> {
    history: &'a dyn HistoryPort,
    checkout: &'a dyn CheckoutPort,
    probe: &'a dyn ProbePort,
    integration: &'a dyn QueueIntegrationPort,
}

impl<'a> QueueController<'a> {
    pub fn new(
        history: &'a dyn HistoryPort,
        checkout: &'a dyn CheckoutPort,
        probe: &'a dyn ProbePort,
        integration: &'a dyn QueueIntegrationPort,
    ) -> Self {
        Self {
            history,
            checkout,
            probe,
            integration,
        }
    }

    pub fn diagnose(&self, request: &QueueDiagnosisRequest) -> Result<QueueDiagnosisReport> {
        let checkout_count = Cell::new(0usize);
        let counting = CountingCheckout {
            inner: self.checkout,
            count: &checkout_count,
        };
        let oracle = self.make_oracle(request, &counting, &checkout_count);
        self.diagnose_with_oracle(request, &oracle)
    }

    pub fn recover(&self, request: &QueueDiagnosisRequest) -> Result<RecoveryReport> {
        let started = Instant::now();
        let checkout_count = Cell::new(0usize);
        let counting = CountingCheckout {
            inner: self.checkout,
            count: &checkout_count,
        };
        let oracle = self.make_oracle(request, &counting, &checkout_count);
        let diagnosis = self.diagnose_with_oracle(request, &oracle)?;
        let plan = propose_recovery(&diagnosis);
        if plan.decision != RecoveryPlanDecision::Proposed {
            let reasons = if plan.reasons.is_empty() {
                vec!["no recovery action proposed".to_string()]
            } else {
                plan.reasons.clone()
            };
            let outcome = if plan.decision == RecoveryPlanDecision::NoAction {
                RecoveryOutcome::NoAction { reasons }
            } else if diagnosis.status == QueueDiagnosisStatus::Inconclusive {
                RecoveryOutcome::DiagnosisInconclusive {
                    status: diagnosis.status.clone(),
                    reasons: diagnosis.status_reasons.clone(),
                }
            } else {
                RecoveryOutcome::Refused { reasons }
            };
            let accounting = oracle.snapshot_accounting();
            let comparison = baseline_comparison(request.entries.len(), &accounting);
            return Ok(RecoveryReport {
                schema_version: QUEUE_REPORT_SCHEMA_VERSION.to_string(),
                diagnosis,
                plan,
                verification: None,
                outcome,
                accounting,
                comparison,
                wall_clock_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            });
        }
        // A verification that cannot finish must not discard the diagnosis.
        let verification = match verify_recovery_with_oracle(request, &plan, &oracle) {
            Ok(verification) => Ok(verification),
            Err(FaultlineError::BudgetExhausted(message)) => Err(RecoveryOutcome::Refused {
                reasons: vec![format!(
                    "recovery verification could not complete: {message}"
                )],
            }),
            Err(FaultlineError::Integration(message)) => Err(RecoveryOutcome::RecoveryFailed {
                failing_checks: Vec::new(),
                reasons: vec![format!("kept queue could not be reconstructed: {message}")],
            }),
            Err(err) => return Err(err),
        };
        let outcome = match &verification {
            Ok(RecoveryVerification::Verified {
                reconstructed_entries,
                checks,
            }) => RecoveryOutcome::Recovered {
                final_entries: reconstructed_entries.clone(),
                verified_checks: checks.iter().map(|check| check.check_id.clone()).collect(),
            },
            Ok(RecoveryVerification::Failed { failing_checks, .. }) => {
                RecoveryOutcome::RecoveryFailed {
                    failing_checks: failing_checks.clone(),
                    reasons: vec![
                        "the listed checks did not pass on the reconstructed queue".to_string(),
                    ],
                }
            }
            Ok(RecoveryVerification::StaleEvidence { expected, actual }) => {
                RecoveryOutcome::StaleEvidence {
                    expected: expected.clone(),
                    actual: actual.clone(),
                }
            }
            Err(outcome) => outcome.clone(),
        };
        let accounting = oracle.snapshot_accounting();
        let comparison = baseline_comparison(request.entries.len(), &accounting);
        Ok(RecoveryReport {
            schema_version: QUEUE_REPORT_SCHEMA_VERSION.to_string(),
            diagnosis,
            plan,
            verification: verification.ok(),
            outcome,
            accounting,
            comparison,
            wall_clock_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }

    pub fn verify_recovery(
        &self,
        request: &QueueDiagnosisRequest,
        plan: &RecoveryPlan,
    ) -> Result<RecoveryVerification> {
        validate_request(request)?;
        let checkout_count = Cell::new(0usize);
        let counting = CountingCheckout {
            inner: self.checkout,
            count: &checkout_count,
        };
        let oracle = self.make_oracle(request, &counting, &checkout_count);
        oracle.in_verification.set(true);
        verify_recovery_with_oracle(request, plan, &oracle)
    }

    pub fn verify_recovery_artifact(
        &self,
        request: &QueueDiagnosisRequest,
        plan: &RecoveryPlan,
    ) -> Result<RecoveryVerificationArtifact> {
        let verification = self.verify_recovery(request, plan)?;
        Ok(RecoveryVerificationArtifact {
            schema_version: QUEUE_REPORT_SCHEMA_VERSION.to_string(),
            plan_evidence_fingerprint: plan.evidence_fingerprint.clone(),
            current_evidence_fingerprint: request.evidence_fingerprint(),
            verification,
        })
    }

    fn make_oracle<'o>(
        &'o self,
        request: &'o QueueDiagnosisRequest,
        checking: &'o CountingCheckout<'o>,
        checkout_count: &'o Cell<usize>,
    ) -> Oracle<'o> {
        Oracle {
            request,
            base: &request.base,
            checkouts: checking,
            checkout_count,
            probe: self.probe,
            integration: self.integration,
            cache: RefCell::new(HashMap::new()),
            supplied_sources: RefCell::new(HashMap::new()),
            materials: RefCell::new(HashMap::new()),
            tree_cache: RefCell::new(HashMap::new()),
            commit_entries: RefCell::new(HashMap::new()),
            experiments: RefCell::new(Vec::new()),
            reused_evidence: RefCell::new(Vec::new()),
            rejected_evidence: RefCell::new(Vec::new()),
            rejected_keys: RefCell::new(std::collections::HashSet::new()),
            accounting: RefCell::new(QueueAccounting::default()),
            in_prefix_search: Cell::new(false),
            in_verification: Cell::new(false),
            max_total_probes: request.policy.max_total_probes,
            max_subset_experiments: request.policy.max_subset_experiments,
        }
    }

    fn diagnose_with_oracle(
        &self,
        request: &QueueDiagnosisRequest,
        oracle: &Oracle<'_>,
    ) -> Result<QueueDiagnosisReport> {
        validate_request(request)?;
        let fingerprint = request.evidence_fingerprint();
        let mut findings = Vec::new();
        let mut status_reasons = Vec::new();
        let mut budget_exhausted = false;
        let mut inconclusive = false;
        let mut baseline_not_good = false;
        let mut unapplicable = false;
        let mut any_failing_check = false;
        let mut any_satisfied_check = true;
        let mut head_observations: Vec<CheckObservationSummary> = Vec::new();
        let mut head_failing_checks: Vec<String> = Vec::new();
        let mut baseline_failing_checks: Vec<String> = Vec::new();
        let mut mechanism_unverified_checks: Vec<String> = Vec::new();
        let mut mechanism_reasons: Vec<String> = Vec::new();
        let mut fidelity = FidelityAssessment {
            strategy: request.integration_strategy,
            expected_commit: request.expected_failed_commit.clone(),
            expected_tree: None,
            reconstructed_commit: None,
            reconstructed_tree: None,
            status: FidelityStatus::NotProvided,
            reasons: Vec::new(),
        };

        // Materialize the full queue once up front; this also registers commit
        // identities so cached observations map back to entry subsets, and
        // establishes tree-content fidelity against the actual failed commit.
        match oracle.materialize_entries(&request.entries) {
            Ok(states) => {
                let full_head = states
                    .last()
                    .cloned()
                    .unwrap_or_else(|| request.base.clone());
                fidelity.reconstructed_commit = Some(full_head.clone());
                fidelity.reconstructed_tree = oracle.tree_of(&full_head).ok();
                if fidelity.reconstructed_tree.is_none() {
                    fidelity.status = FidelityStatus::Unreadable;
                    fidelity
                        .reasons
                        .push("cannot resolve reconstructed queue head tree identity".into());
                } else if let Some(expected) = &request.expected_failed_commit {
                    match oracle.tree_of(expected) {
                        Ok(expected_tree) => {
                            fidelity.expected_tree = Some(expected_tree.clone());
                            if fidelity.reconstructed_tree.as_ref() == Some(&expected_tree) {
                                fidelity.status = FidelityStatus::Verified;
                                fidelity.reasons.push(format!(
                                    "reconstructed queue tree {} matches failed commit {} under {:?} integration",
                                    expected_tree.0, expected.0, request.integration_strategy
                                ));
                            } else {
                                fidelity.status = FidelityStatus::Mismatch;
                                let reconstructed = fidelity
                                    .reconstructed_tree
                                    .as_ref()
                                    .map(|tree| tree.0.as_str())
                                    .unwrap_or("<unknown>");
                                fidelity.reasons.push(format!(
                                    "reconstructed queue tree {reconstructed} does not match failed commit {} tree {} under {:?} integration",
                                    expected.0, expected_tree.0, request.integration_strategy
                                ));
                            }
                        }
                        Err(err) => {
                            fidelity.status = FidelityStatus::Unreadable;
                            fidelity.reasons.push(format!(
                                "cannot resolve expected failed commit {}: {err}",
                                expected.0
                            ));
                        }
                    }
                } else {
                    let reconstructed = fidelity
                        .reconstructed_tree
                        .as_ref()
                        .map(|tree| tree.0.as_str())
                        .unwrap_or("<unknown>");
                    fidelity.reasons.push(format!(
                        "no failed merge-group commit supplied; reconstructed tree is {reconstructed}"
                    ));
                }
            }
            Err(err @ FaultlineError::Integration(_)) => {
                unapplicable = true;
                status_reasons.push(err.to_string());
                fidelity.status = FidelityStatus::Unreadable;
                fidelity
                    .reasons
                    .push("full queue could not be reconstructed".into());
            }
            Err(err) => return Err(err),
        }

        let fidelity_blocks = if unapplicable {
            false
        } else {
            match fidelity.status {
                FidelityStatus::Verified => false,
                FidelityStatus::NotProvided => request.policy.require_reproduction_fidelity,
                FidelityStatus::Mismatch | FidelityStatus::Unreadable => true,
            }
        };
        if fidelity_blocks {
            let status = if fidelity.status == FidelityStatus::Mismatch {
                QueueDiagnosisStatus::FidelityMismatch
            } else {
                QueueDiagnosisStatus::FidelityUnverified
            };
            status_reasons.extend(fidelity.reasons.clone());
            return Ok(QueueDiagnosisReport {
                schema_version: QUEUE_REPORT_SCHEMA_VERSION.to_string(),
                evidence_fingerprint: fingerprint,
                base: request.base.clone(),
                entries: request.entries.clone(),
                checks: request.checks.clone(),
                policy: request.policy.clone(),
                status,
                status_reasons,
                findings: Vec::new(),
                experiments: oracle.experiments(),
                accounting: oracle.snapshot_accounting(),
                reproduction: ReproductionAssessment::FidelityNotEstablished {
                    reasons: fidelity.reasons.clone(),
                },
                fidelity,
                reused_evidence: oracle.reused_evidence(),
                rejected_evidence: oracle.rejected_evidence(),
            });
        }

        if !unapplicable {
            for check in &request.checks {
                let base_class = match oracle.observe_at_commit(&request.base, check) {
                    Ok(class) => class,
                    Err(FaultlineError::BudgetExhausted(message)) => {
                        budget_exhausted = true;
                        status_reasons.push(message);
                        findings.push(unresolved_finding(
                            &check.id,
                            Vec::new(),
                            Vec::new(),
                            vec!["execution budget exhausted before baseline check".into()],
                            Confidence::low(),
                        ));
                        break;
                    }
                    Err(err) => return Err(err),
                };
                if base_class != ObservationClass::Pass {
                    any_satisfied_check = false;
                    if base_class == ObservationClass::Fail {
                        baseline_not_good = true;
                        baseline_failing_checks.push(check.id.clone());
                    } else {
                        inconclusive = true;
                    }
                    status_reasons.push(format!(
                        "baseline {} evaluated as {:?} for check '{}'",
                        request.base.0, base_class, check.id
                    ));
                    findings.push(unresolved_finding(
                        &check.id,
                        Vec::new(),
                        vec![request.base.clone()],
                        vec![format!(
                            "baseline evaluated as {base_class:?}, expected Pass"
                        )],
                        Confidence::low(),
                    ));
                    continue;
                }

                let full_states = oracle.materialize_entries(&request.entries)?;
                let full_head = full_states
                    .last()
                    .cloned()
                    .unwrap_or_else(|| request.base.clone());
                let head_observation = match oracle.observe_observation_at_commit(&full_head, check)
                {
                    Ok(observation) => observation,
                    Err(FaultlineError::BudgetExhausted(message)) => {
                        budget_exhausted = true;
                        status_reasons.push(message);
                        findings.push(unresolved_finding(
                            &check.id,
                            Vec::new(),
                            vec![full_head],
                            vec!["execution budget exhausted before queue head check".into()],
                            Confidence::low(),
                        ));
                        break;
                    }
                    Err(err) => return Err(err),
                };
                let head_class = head_observation.class;
                if head_class == ObservationClass::Pass {
                    head_observations.push(CheckObservationSummary {
                        check_id: check.id.clone(),
                        class: head_class,
                        failure_signature_checked: false,
                        failure_signature_matched: None,
                    });
                    continue;
                }
                if head_class != ObservationClass::Fail {
                    any_satisfied_check = false;
                    inconclusive = true;
                    head_observations.push(CheckObservationSummary {
                        check_id: check.id.clone(),
                        class: head_class,
                        failure_signature_checked: false,
                        failure_signature_matched: None,
                    });
                    status_reasons.push(format!(
                        "queue head evaluated as {:?} for check '{}'; cannot localize an unusable observation",
                        head_class, check.id
                    ));
                    findings.push(unresolved_finding(
                        &check.id,
                        Vec::new(),
                        vec![full_head],
                        vec![format!(
                            "queue head observation is {head_class:?}, not a failing observation"
                        )],
                        Confidence::low(),
                    ));
                    continue;
                }
                let signature_checked = check.expected_failure_signature.is_some();
                let signature_matched = if signature_checked {
                    oracle.failure_signature_matches(&full_head, check)
                } else {
                    None
                };
                head_observations.push(CheckObservationSummary {
                    check_id: check.id.clone(),
                    class: head_class,
                    failure_signature_checked: signature_checked,
                    failure_signature_matched: signature_matched,
                });
                if signature_checked && signature_matched != Some(true) {
                    mechanism_unverified_checks.push(check.id.clone());
                    any_satisfied_check = false;
                    inconclusive = true;
                    let reason = format!(
                        "check '{}' failed but observed output did not establish the expected failure signature '{}'",
                        check.id,
                        check
                            .expected_failure_signature
                            .as_deref()
                            .unwrap_or_default()
                    );
                    mechanism_reasons.push(reason.clone());
                    status_reasons.push(reason.clone());
                    findings.push(unresolved_finding(
                        &check.id,
                        Vec::new(),
                        vec![full_head.clone()],
                        vec![reason],
                        Confidence::low(),
                    ));
                    continue;
                }
                head_failing_checks.push(check.id.clone());
                any_failing_check = true;

                let mut active_entries = request.entries.clone();
                let mut held_interactions: Vec<Vec<String>> = Vec::new();
                let mut rounds = 0usize;
                let mut check_done = false;
                while !check_done {
                    if active_entries.is_empty() {
                        break;
                    }
                    if rounds >= request.policy.max_diagnosis_rounds {
                        budget_exhausted = true;
                        status_reasons.push(format!(
                            "diagnosis round limit {} reached for check '{}'",
                            request.policy.max_diagnosis_rounds, check.id
                        ));
                        findings.push(unresolved_finding(
                            &check.id,
                            active_entries
                                .iter()
                                .map(|entry| entry.id.clone())
                                .collect(),
                            Vec::new(),
                            vec![
                                "diagnosis round limit reached before attribution completed".into(),
                            ],
                            Confidence::low(),
                        ));
                        break;
                    }
                    rounds += 1;

                    let states = match oracle.materialize_entries(&active_entries) {
                        Ok(states) => states,
                        Err(err @ FaultlineError::Integration(_)) => {
                            unapplicable = true;
                            any_satisfied_check = false;
                            status_reasons.push(err.to_string());
                            findings.push(unresolved_finding(
                                &check.id,
                                active_entries
                                    .iter()
                                    .map(|entry| entry.id.clone())
                                    .collect(),
                                Vec::new(),
                                vec!["remaining queue could not be reconstructed".into()],
                                Confidence::low(),
                            ));
                            break;
                        }
                        Err(err) => return Err(err),
                    };
                    let active_head = states
                        .last()
                        .cloned()
                        .unwrap_or_else(|| request.base.clone());
                    let active_head_class = match oracle.observe_at_commit(&active_head, check) {
                        Ok(class) => class,
                        Err(FaultlineError::BudgetExhausted(message)) => {
                            budget_exhausted = true;
                            status_reasons.push(message);
                            findings.push(unresolved_finding(
                                &check.id,
                                active_entries
                                    .iter()
                                    .map(|entry| entry.id.clone())
                                    .collect(),
                                vec![active_head],
                                vec![
                                    "execution budget exhausted while checking remaining queue"
                                        .into(),
                                ],
                                Confidence::low(),
                            ));
                            break;
                        }
                        Err(err) => return Err(err),
                    };
                    if active_head_class == ObservationClass::Pass {
                        break;
                    }
                    let unusable_head = if active_head_class != ObservationClass::Fail {
                        Some(format!("evaluated as {active_head_class:?}"))
                    } else if oracle.failure_signature_matches(&active_head, check) == Some(false) {
                        Some("failed without the expected failure signature".to_string())
                    } else {
                        None
                    };
                    if let Some(description) = unusable_head {
                        any_satisfied_check = false;
                        inconclusive = true;
                        status_reasons.push(format!(
                            "remaining queue head {description} for check '{}'",
                            check.id
                        ));
                        findings.push(unresolved_finding(
                            &check.id,
                            active_entries
                                .iter()
                                .map(|entry| entry.id.clone())
                                .collect(),
                            vec![active_head],
                            vec![format!("remaining queue head {description}")],
                            Confidence::low(),
                        ));
                        break;
                    }

                    oracle.accounting.borrow_mut().search_runs += 1;
                    let run_request = AnalysisRequest {
                        repo_root: request.repo_root.clone(),
                        good: RevisionSpec(request.base.0.clone()),
                        bad: RevisionSpec(active_head.0.clone()),
                        history_mode: HistoryMode::FirstParent,
                        probe: check.probe.clone(),
                        policy: request.policy.search.clone(),
                    };
                    let scoped_probe = ScopedProbe { oracle, check };
                    let store = MemoryRunStore;
                    let history = QueueStateHistory {
                        inner: self.history,
                        revisions: std::iter::once(&request.base)
                            .chain(&states)
                            .cloned()
                            .collect(),
                    };
                    let app = FaultlineApp::new(&history, oracle.checkouts, &scoped_probe, &store);
                    let localized = match app.localize(run_request) {
                        Ok(localized) => localized,
                        Err(FaultlineError::BudgetExhausted(message)) => {
                            budget_exhausted = true;
                            status_reasons.push(message);
                            findings.push(unresolved_finding(
                                &check.id,
                                active_entries
                                    .iter()
                                    .map(|entry| entry.id.clone())
                                    .collect(),
                                Vec::new(),
                                vec!["execution budget exhausted during localization".into()],
                                Confidence::low(),
                            ));
                            break;
                        }
                        Err(FaultlineError::InvalidBoundary(message)) => {
                            any_satisfied_check = false;
                            inconclusive = true;
                            status_reasons.push(format!(
                                "boundary validation failed for check '{}': {message}",
                                check.id
                            ));
                            findings.push(unresolved_finding(
                                &check.id,
                                Vec::new(),
                                Vec::new(),
                                vec![format!("boundary validation failed: {message}")],
                                Confidence::low(),
                            ));
                            break;
                        }
                        Err(err) => return Err(err),
                    };

                    match localized.report.outcome {
                        LocalizationOutcome::FirstBad {
                            last_good,
                            first_bad,
                            confidence,
                            basis,
                        } => {
                            let Some(index) = states.iter().position(|commit| commit == &first_bad)
                            else {
                                any_satisfied_check = false;
                                inconclusive = true;
                                status_reasons.push(format!(
                                    "localized boundary {} does not map to a synthetic queue state for check '{}'",
                                    first_bad.0, check.id
                                ));
                                findings.push(unresolved_finding(
                                    &check.id,
                                    Vec::new(),
                                    vec![last_good, first_bad],
                                    vec!["boundary did not map to a queue entry".into()],
                                    confidence,
                                ));
                                break;
                            };
                            let entry = active_entries[index].clone();
                            let prefix = active_entries[..=index].to_vec();
                            let attribution =
                                match attribute(oracle, check, &prefix, &entry, &held_interactions)
                                {
                                    Ok(result) => result,
                                    Err(FaultlineError::BudgetExhausted(message)) => {
                                        budget_exhausted = true;
                                        status_reasons.push(message);
                                        let mut finding = unresolved_finding(
                                            &check.id,
                                            vec![entry.id.clone()],
                                            vec![last_good.clone(), first_bad.clone()],
                                            vec![
                                                "budget exhausted during causal attribution".into(),
                                            ],
                                            Confidence::low(),
                                        );
                                        finding.boundary_basis = Some(basis);
                                        findings.push(finding);
                                        break;
                                    }
                                    Err(err) => return Err(err),
                                };
                            match attribution {
                                AttributionResult::Independent {
                                    entry_id,
                                    isolated_commit,
                                } => {
                                    findings.push(DiagnosticFinding {
                                        check_id: check.id.clone(),
                                        implicated_entries: vec![entry_id.clone()],
                                        commits: vec![
                                            last_good,
                                            first_bad,
                                            isolated_commit.clone(),
                                        ],
                                        basis: AttributionBasis::IsolatedFailure {
                                            isolated_commit,
                                        },
                                        boundary_basis: Some(basis),
                                        confidence: Confidence::high(),
                                    });
                                    if let Some(position) = active_entries
                                        .iter()
                                        .position(|candidate| candidate.id == entry_id)
                                    {
                                        active_entries.remove(position);
                                    } else {
                                        active_entries.retain(|candidate| candidate.id != entry_id);
                                    }
                                }
                                AttributionResult::Interaction {
                                    minimal_subset,
                                    individual_passing,
                                    combined_failing,
                                } => {
                                    let mut commits = vec![last_good, first_bad];
                                    commits.push(combined_failing.commit.clone());
                                    findings.push(DiagnosticFinding {
                                        check_id: check.id.clone(),
                                        implicated_entries: minimal_subset.clone(),
                                        commits,
                                        basis: AttributionBasis::Interaction {
                                            minimal_subset: minimal_subset.clone(),
                                            individual_passing,
                                            combined_failing,
                                        },
                                        boundary_basis: Some(basis),
                                        confidence: Confidence::high(),
                                    });
                                    // Interaction entries are removed as a set for
                                    // residual diagnosis; they are never blamed
                                    // individually.
                                    active_entries.retain(|candidate| {
                                        !minimal_subset.contains(&candidate.id)
                                    });
                                    held_interactions.push(minimal_subset);
                                }
                                AttributionResult::Unresolved { reasons } => {
                                    any_satisfied_check = false;
                                    inconclusive = true;
                                    status_reasons.push(format!(
                                        "attribution unresolved for check '{}' on entry '{}'",
                                        check.id, entry.id
                                    ));
                                    let mut finding = unresolved_finding(
                                        &check.id,
                                        vec![entry.id.clone()],
                                        vec![last_good, first_bad],
                                        reasons,
                                        Confidence::low(),
                                    );
                                    finding.boundary_basis = Some(basis);
                                    findings.push(finding);
                                    check_done = true;
                                }
                            }
                        }
                        LocalizationOutcome::SuspectWindow {
                            lower_bound_exclusive,
                            upper_bound_inclusive,
                            confidence,
                            reasons,
                        } => {
                            any_satisfied_check = false;
                            inconclusive = true;
                            let reason_texts: Vec<String> =
                                reasons.iter().map(|reason| reason.to_string()).collect();
                            status_reasons.push(format!(
                                "prefix search returned a suspect window for check '{}': {}",
                                check.id,
                                reason_texts.join(", ")
                            ));
                            findings.push(unresolved_finding(
                                &check.id,
                                Vec::new(),
                                vec![lower_bound_exclusive, upper_bound_inclusive],
                                reason_texts,
                                confidence,
                            ));
                            check_done = true;
                        }
                        LocalizationOutcome::Inconclusive { reasons } => {
                            any_satisfied_check = false;
                            inconclusive = true;
                            let reason_texts: Vec<String> =
                                reasons.iter().map(|reason| reason.to_string()).collect();
                            status_reasons.push(format!(
                                "prefix search was inconclusive for check '{}': {}",
                                check.id,
                                reason_texts.join(", ")
                            ));
                            findings.push(unresolved_finding(
                                &check.id,
                                Vec::new(),
                                Vec::new(),
                                reason_texts,
                                Confidence::low(),
                            ));
                            check_done = true;
                        }
                    }
                }
            }
        }

        let status = if budget_exhausted {
            QueueDiagnosisStatus::BudgetExhausted
        } else if unapplicable {
            QueueDiagnosisStatus::UnapplicableChange
        } else if baseline_not_good {
            QueueDiagnosisStatus::BaselineNotGood
        } else if inconclusive {
            QueueDiagnosisStatus::Inconclusive
        } else if !any_failing_check && any_satisfied_check {
            QueueDiagnosisStatus::QueuePasses
        } else {
            QueueDiagnosisStatus::Complete
        };

        let reproduction = if baseline_not_good {
            ReproductionAssessment::BaselineNotGood {
                failing_checks: baseline_failing_checks,
            }
        } else if !mechanism_unverified_checks.is_empty() {
            ReproductionAssessment::MechanismUnverified {
                failing_checks: mechanism_unverified_checks,
                reasons: mechanism_reasons,
            }
        } else if !head_failing_checks.is_empty()
            && head_failing_checks.iter().all(|id| {
                request
                    .checks
                    .iter()
                    .find(|check| &check.id == id)
                    .is_some_and(|check| {
                        check.expected_failure_signature.is_some()
                            && oracle.failure_signature_matches(
                                fidelity
                                    .reconstructed_commit
                                    .as_ref()
                                    .unwrap_or(&request.base),
                                check,
                            ) == Some(true)
                    })
            })
        {
            ReproductionAssessment::Reproduced {
                failing_checks: head_failing_checks,
                mechanism_verified: true,
            }
        } else if !head_failing_checks.is_empty() {
            ReproductionAssessment::Reproduced {
                failing_checks: head_failing_checks,
                mechanism_verified: false,
            }
        } else if budget_exhausted
            || unapplicable
            || head_observations.len() < request.checks.len()
            || head_observations
                .iter()
                .any(|observed| observed.class != ObservationClass::Pass)
        {
            ReproductionAssessment::Incomplete {
                reasons: status_reasons.clone(),
            }
        } else {
            ReproductionAssessment::NotReproduced {
                observed_checks: head_observations,
                reasons: vec![
                    "reconstructed queue head passed every supplied check; the original failure was not reproduced (this does not by itself prove it was transient)".into(),
                ],
            }
        };

        Ok(QueueDiagnosisReport {
            schema_version: QUEUE_REPORT_SCHEMA_VERSION.to_string(),
            evidence_fingerprint: fingerprint,
            base: request.base.clone(),
            entries: request.entries.clone(),
            checks: request.checks.clone(),
            policy: request.policy.clone(),
            status,
            status_reasons,
            findings,
            experiments: oracle.experiments(),
            accounting: oracle.snapshot_accounting(),
            fidelity,
            reproduction,
            reused_evidence: oracle.reused_evidence(),
            rejected_evidence: oracle.rejected_evidence(),
        })
    }
}

fn validate_request(request: &QueueDiagnosisRequest) -> Result<()> {
    if request.schema_version != QUEUE_REQUEST_SCHEMA_VERSION {
        return Err(FaultlineError::InvalidInput(format!(
            "unsupported queue manifest schema_version '{}'; this build accepts '{}'",
            request.schema_version, QUEUE_REQUEST_SCHEMA_VERSION
        )));
    }
    if request.checks.is_empty() {
        return Err(FaultlineError::InvalidInput(
            "a queue diagnosis requires at least one check".into(),
        ));
    }
    let retries = request.policy.search.flake_policy.retries;
    if retries > 0 {
        return Err(FaultlineError::InvalidInput(format!(
            "queue diagnosis runs each check once per queue state; \
             policy.search.flake_policy.retries must be 0, not {retries}"
        )));
    }
    let named_commits = std::iter::once(("base".to_string(), &request.base))
        .chain(
            request
                .entries
                .iter()
                .map(|entry| (format!("head of entry '{}'", entry.id), &entry.head)),
        )
        .chain(
            request
                .expected_failed_commit
                .iter()
                .map(|commit| ("expected_failed_commit".to_string(), commit)),
        );
    for (field, commit) in named_commits {
        let id = commit.0.as_str();
        if !matches!(id.len(), 40 | 64) || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(FaultlineError::InvalidInput(format!(
                "{field} must be a full 40- or 64-character commit id, not '{id}'; \
                 a name could move after diagnosis"
            )));
        }
    }
    let mut supplied_ids = std::collections::HashSet::new();
    for observation in &request.supplied_observations {
        if !supplied_ids.insert(observation.id.clone()) {
            return Err(FaultlineError::InvalidInput(format!(
                "duplicate supplied observation id '{}'",
                observation.id
            )));
        }
    }
    let mut entry_ids = std::collections::HashSet::new();
    for entry in &request.entries {
        if !entry_ids.insert(entry.id.clone()) {
            return Err(FaultlineError::InvalidInput(format!(
                "duplicate queue entry id '{}'",
                entry.id
            )));
        }
    }
    let mut check_ids = std::collections::HashSet::new();
    for check in &request.checks {
        if !check_ids.insert(check.id.clone()) {
            return Err(FaultlineError::InvalidInput(format!(
                "duplicate check id '{}'",
                check.id
            )));
        }
        if check
            .expected_failure_signature
            .as_deref()
            .is_some_and(|signature| signature.trim().is_empty())
        {
            return Err(FaultlineError::InvalidInput(format!(
                "check '{}' has an empty expected_failure_signature, which would match any \
                 failure; omit the field instead",
                check.id
            )));
        }
    }
    Ok(())
}

fn unresolved_finding(
    check_id: &str,
    implicated_entries: Vec<String>,
    commits: Vec<CommitId>,
    reasons: Vec<String>,
    confidence: Confidence,
) -> DiagnosticFinding {
    DiagnosticFinding {
        check_id: check_id.to_string(),
        implicated_entries,
        commits,
        basis: AttributionBasis::Unresolved { reasons },
        boundary_basis: None,
        confidence,
    }
}

/// Why the failure of `failing` may come from holding out a change that one of
/// its entries is stacked on, if it may.
///
/// Members of an interaction are innocent alone, so an entry that needs one of
/// them fails in the remaining queue only because that member was held out.
/// All held interactions are put back together, each without one member so that
/// none is complete, and in every combination. They join the whole `prefix`,
/// because an entry may also need changes that `failing` dropped, and `failing`
/// alone, because `prefix` may hold a change that fails with the restored ones.
/// Only entries queued ahead of `implicated` are put back.
///
/// A restored state that fails confirms the attribution only if it is the whole
/// `prefix` and passes without each entry of `failing`. Otherwise something
/// else may break it, and it says nothing about those entries. A restored
/// `failing` alone may still lack a predecessor, so it can only clear them.
fn held_out_dependency(
    oracle: &Oracle<'_>,
    check: &NamedCheck,
    prefix: &[QueueEntry],
    failing: &[QueueEntry],
    implicated: &QueueEntry,
    held_interactions: &[Vec<String>],
) -> Result<Option<String>> {
    if held_interactions.is_empty() {
        return Ok(None);
    }
    let combinations = held_interactions
        .iter()
        .fold(1usize, |count, members| count.saturating_mul(members.len()));
    let mut tried = std::collections::HashSet::new();
    for combination in 0..combinations {
        // Read `combination` as one digit per interaction: the member left out.
        let mut digits = combination;
        let mut restored: Vec<&String> = Vec::new();
        for interaction in held_interactions {
            let left_out = digits % interaction.len();
            digits /= interaction.len();
            restored.extend(
                interaction
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| *index != left_out)
                    .map(|(_, id)| id),
            );
        }
        let mut restored_prefix = None;
        for (kept, is_prefix) in [(prefix, true), (failing, false)] {
            let mut state: Vec<QueueEntry> = oracle
                .request
                .entries
                .iter()
                .take_while(|entry| entry.id != implicated.id)
                .filter(|entry| {
                    kept.iter().any(|member| member.id == entry.id) || restored.contains(&&entry.id)
                })
                .cloned()
                .collect();
            state.push(implicated.clone());
            if state.len() == kept.len() || !tried.insert(entry_ids(&state)) {
                continue;
            }
            let description = match oracle.evaluate_entries(&state, check, true)? {
                StateEvaluation::Failed(_) => {
                    if is_prefix {
                        restored_prefix = Some(state);
                    }
                    continue;
                }
                StateEvaluation::Passed(_) => "passed".to_string(),
                StateEvaluation::Unusable(description) => description,
            };
            return Ok(Some(format!(
                "[{}] fails while an earlier interaction is held out, but [{}] {description}; \
                 it may depend on a held-out change",
                entry_ids(failing),
                entry_ids(&state)
            )));
        }
        let Some(state) = restored_prefix else {
            continue;
        };
        if let Some((member, description)) =
            unrepaired_removal(oracle, check, &state, failing.iter())?
        {
            return Ok(Some(format!(
                "[{}] fails while an earlier interaction is held out, but [{}] without \
                 '{member}' {description}; a dependency of '{member}' on a held-out change \
                 cannot be ruled out",
                entry_ids(failing),
                entry_ids(&state)
            )));
        }
    }
    Ok(None)
}

/// The first of `members` whose removal does not make the failing `state` pass,
/// with the result observed without it.
fn unrepaired_removal<'e>(
    oracle: &Oracle<'_>,
    check: &NamedCheck,
    state: &[QueueEntry],
    members: impl Iterator<Item = &'e QueueEntry>,
) -> Result<Option<(&'e str, String)>> {
    for member in members {
        let rest: Vec<QueueEntry> = state
            .iter()
            .filter(|entry| entry.id != member.id)
            .cloned()
            .collect();
        let description = match oracle.evaluate_entries(&rest, check, true)? {
            StateEvaluation::Passed(_) => continue,
            StateEvaluation::Failed(_) => "still fails".to_string(),
            StateEvaluation::Unusable(description) => description,
        };
        return Ok(Some((member.id.as_str(), description)));
    }
    Ok(None)
}

/// Why a member of the failing `subset` may be innocent, if one may be.
///
/// `subset` was tested without the rest of `prefix`, so it can fail because a
/// predecessor is missing. A member that takes part in the investigated failure
/// is also needed for it with every other entry in place: `prefix` without that
/// member passes.
fn unconfirmed_member(
    oracle: &Oracle<'_>,
    check: &NamedCheck,
    prefix: &[QueueEntry],
    subset: &[QueueEntry],
    implicated: &QueueEntry,
) -> Result<Option<String>> {
    if subset.len() == prefix.len() {
        // Nothing was dropped, and the reduction saw each removal pass.
        return Ok(None);
    }
    // The prefix search already saw `prefix` pass without `implicated`.
    let others = subset.iter().filter(|entry| entry.id != implicated.id);
    Ok(
        unrepaired_removal(oracle, check, prefix, others)?.map(|(member, description)| {
            format!(
                "[{}] fails without the other entries, but the queue up to '{}' without \
                 '{member}' {description}; '{member}' may depend on an entry ahead of it",
                entry_ids(subset),
                implicated.id
            )
        }),
    )
}

fn entry_ids(entries: &[QueueEntry]) -> String {
    let ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
    ids.join(", ")
}

/// `subset` fails although the queue it was drawn from passed until
/// `implicated` was added, so its failure is not the investigated one.
fn dependency_effect(subset: &[QueueEntry], implicated: &QueueEntry) -> AttributionResult {
    AttributionResult::Unresolved {
        reasons: vec![format!(
            "[{}] fails without the other entries, but the queue passed until '{}' was added; \
             it may depend on an entry ahead of it",
            entry_ids(subset),
            implicated.id
        )],
    }
}

/// Attribute the failure that adding `implicated` to the passing rest of
/// `prefix` introduced. Every result either blames `implicated` alone or an
/// interaction that includes it.
fn attribute(
    oracle: &Oracle<'_>,
    check: &NamedCheck,
    prefix: &[QueueEntry],
    implicated: &QueueEntry,
    held_interactions: &[Vec<String>],
) -> Result<AttributionResult> {
    let isolated = std::slice::from_ref(implicated);
    match oracle.evaluate_entries(isolated, check, true)? {
        StateEvaluation::Failed(isolated_commit) => {
            if let Some(reason) = held_out_dependency(
                oracle,
                check,
                prefix,
                isolated,
                implicated,
                held_interactions,
            )? {
                return Ok(AttributionResult::Unresolved {
                    reasons: vec![reason],
                });
            }
            return Ok(AttributionResult::Independent {
                entry_id: implicated.id.clone(),
                isolated_commit,
            });
        }
        StateEvaluation::Passed(_) => {}
        StateEvaluation::Unusable(description) => {
            return Ok(AttributionResult::Unresolved {
                reasons: vec![format!(
                    "isolated change '{}' {description}, not a usable pass/fail result",
                    implicated.id
                )],
            });
        }
    }

    // Delta-debug the failing prefix to a 1-minimal failing subset.
    let mut candidate: Vec<QueueEntry> = prefix.to_vec();
    let mut granularity = 2usize;
    while candidate.len() >= 2 {
        let chunk_size = candidate.len().div_ceil(granularity);
        let chunk_count = candidate.len().div_ceil(chunk_size);
        let mut reduced = false;
        let mut unusable = Vec::new();
        for chunk_index in 0..chunk_count {
            let subset: Vec<QueueEntry> = candidate
                .iter()
                .enumerate()
                .filter(|(index, _)| index / chunk_size != chunk_index)
                .map(|(_, entry)| entry.clone())
                .collect();
            if subset.is_empty() {
                continue;
            }
            match oracle.evaluate_entries(&subset, check, true)? {
                StateEvaluation::Failed(_)
                    if !subset.iter().any(|entry| entry.id == implicated.id) =>
                {
                    return Ok(dependency_effect(&subset, implicated));
                }
                StateEvaluation::Failed(_) => {
                    candidate = subset;
                    granularity = granularity.saturating_sub(1).max(2);
                    reduced = true;
                    break;
                }
                StateEvaluation::Passed(_) => {}
                StateEvaluation::Unusable(description) => {
                    unusable.push(format!(
                        "cannot establish a minimal failing subset: [{}] {description}",
                        entry_ids(&subset)
                    ));
                }
            }
        }
        if reduced {
            continue;
        }
        if granularity >= candidate.len() {
            // This pass removed each member in turn. An unusable result leaves
            // the removed member neither cleared nor implicated.
            if !unusable.is_empty() {
                return Ok(AttributionResult::Unresolved { reasons: unusable });
            }
            break;
        }
        granularity = (granularity * 2).min(candidate.len());
    }

    let mut individual_passing = Vec::with_capacity(candidate.len());
    for entry in &candidate {
        match oracle.evaluate_entries(std::slice::from_ref(entry), check, true)? {
            StateEvaluation::Passed(commit) => individual_passing.push(ExperimentEvidence {
                entries: vec![entry.id.clone()],
                commit,
                class: ObservationClass::Pass,
            }),
            // `implicated` passed alone above, so this is another member.
            StateEvaluation::Failed(_) => {
                return Ok(dependency_effect(std::slice::from_ref(entry), implicated));
            }
            StateEvaluation::Unusable(description) => {
                return Ok(AttributionResult::Unresolved {
                    reasons: vec![format!(
                        "individual interaction member '{}' {description}",
                        entry.id
                    )],
                });
            }
        }
    }
    let combined_commit = match oracle.evaluate_entries(&candidate, check, true)? {
        StateEvaluation::Failed(commit) => commit,
        StateEvaluation::Passed(_) => {
            return Ok(AttributionResult::Unresolved {
                reasons: vec!["minimal subset no longer fails deterministically".into()],
            });
        }
        StateEvaluation::Unusable(description) => {
            return Ok(AttributionResult::Unresolved {
                reasons: vec![format!("minimal failing subset {description}")],
            });
        }
    };
    if let Some(reason) = unconfirmed_member(oracle, check, prefix, &candidate, implicated)? {
        return Ok(AttributionResult::Unresolved {
            reasons: vec![reason],
        });
    }
    if let Some(reason) = held_out_dependency(
        oracle,
        check,
        prefix,
        &candidate,
        implicated,
        held_interactions,
    )? {
        return Ok(AttributionResult::Unresolved {
            reasons: vec![reason],
        });
    }
    let minimal_subset = candidate.iter().map(|entry| entry.id.clone()).collect();
    Ok(AttributionResult::Interaction {
        minimal_subset,
        individual_passing,
        combined_failing: ExperimentEvidence {
            entries: candidate.iter().map(|entry| entry.id.clone()).collect(),
            commit: combined_commit,
            class: ObservationClass::Fail,
        },
    })
}

pub fn propose_recovery(report: &QueueDiagnosisReport) -> RecoveryPlan {
    let kept_default: Vec<String> = report
        .entries
        .iter()
        .map(|entry| entry.id.clone())
        .collect();
    let mut reasons = Vec::new();
    let mut notes = Vec::new();
    match report.status {
        QueueDiagnosisStatus::QueuePasses => {
            let reason = match &report.reproduction {
                ReproductionAssessment::NotReproduced { .. } => {
                    "reconstructed queue head passed every supplied check; the original failure was not reproduced, which does not by itself prove it was transient".to_string()
                }
                _ => "all checks already pass on the supplied queue".to_string(),
            };
            return RecoveryPlan {
                schema_version: QUEUE_REPORT_SCHEMA_VERSION.to_string(),
                evidence_fingerprint: report.evidence_fingerprint.clone(),
                decision: RecoveryPlanDecision::NoAction,
                quarantined_entries: Vec::new(),
                kept_entries: kept_default,
                reasons: vec![reason],
                notes: Vec::new(),
            };
        }
        QueueDiagnosisStatus::Complete => {}
        ref other => {
            reasons.push(format!("diagnosis status is {other:?}, not Complete"));
            return RecoveryPlan {
                schema_version: QUEUE_REPORT_SCHEMA_VERSION.to_string(),
                evidence_fingerprint: report.evidence_fingerprint.clone(),
                decision: RecoveryPlanDecision::Refused,
                quarantined_entries: Vec::new(),
                kept_entries: kept_default,
                reasons,
                notes,
            };
        }
    }

    if report.fidelity.status != FidelityStatus::Verified {
        reasons.push(format!(
            "reproduction fidelity is {:?}: {}",
            report.fidelity.status,
            report.fidelity.reasons.join("; ")
        ));
    }
    if report.policy.require_failure_signature_match
        && !matches!(
            report.reproduction,
            ReproductionAssessment::Reproduced {
                mechanism_verified: true,
                ..
            }
        )
    {
        reasons.push(
            "policy requires a verified failure-mechanism signature match before acting".into(),
        );
    }
    if matches!(
        report.reproduction,
        ReproductionAssessment::Reproduced {
            mechanism_verified: false,
            ..
        }
    ) {
        notes.push(
            "failure mechanism equivalence was not verified (no expected failure signature matched); attribution rests on check outcome only"
                .into(),
        );
    }

    let mut quarantined = Vec::new();
    for finding in &report.findings {
        if finding.confidence.label == "low" {
            reasons.push(format!(
                "check '{}' has a low-confidence finding; refusing to act automatically",
                finding.check_id
            ));
            continue;
        }
        if report.policy.require_verified_boundary {
            if let Some(BoundaryBasis::ObservedAdjacent { unexamined }) = finding.boundary_basis {
                reasons.push(format!(
                    "check '{}' rests only on an observed adjacent boundary with {unexamined} \
                     unexamined revision(s); policy requires verification",
                    finding.check_id
                ));
                continue;
            }
        }
        match &finding.basis {
            AttributionBasis::IsolatedFailure { .. } => {
                for entry in &finding.implicated_entries {
                    if !quarantined.contains(entry) {
                        quarantined.push(entry.clone());
                    }
                }
            }
            AttributionBasis::Interaction { minimal_subset, .. } => {
                for entry in minimal_subset {
                    if !quarantined.contains(entry) {
                        quarantined.push(entry.clone());
                    }
                }
                notes.push(format!(
                    "check '{}': entries [{}] are individually passing but fail together; \
                     the plan holds the interaction set out rather than blaming one member alone",
                    finding.check_id,
                    minimal_subset.join(", ")
                ));
            }
            AttributionBasis::Unresolved { reasons: inner } => {
                reasons.push(format!(
                    "check '{}' has unresolved attribution: {}",
                    finding.check_id,
                    inner.join("; ")
                ));
            }
            AttributionBasis::PrefixObserved { .. } => {
                reasons.push(format!(
                    "check '{}' has only prefix boundary evidence, not causal attribution",
                    finding.check_id
                ));
            }
        }
    }
    if reasons.is_empty() && quarantined.is_empty() {
        reasons.push("no actionable attribution finding was produced".into());
    }
    let quarantined_entries: Vec<String> = report
        .entries
        .iter()
        .filter(|entry| quarantined.contains(&entry.id))
        .map(|entry| entry.id.clone())
        .collect();
    let kept_entries: Vec<String> = report
        .entries
        .iter()
        .filter(|entry| !quarantined.contains(&entry.id))
        .map(|entry| entry.id.clone())
        .collect();
    let decision = if reasons.is_empty() {
        RecoveryPlanDecision::Proposed
    } else {
        RecoveryPlanDecision::Refused
    };
    RecoveryPlan {
        schema_version: QUEUE_REPORT_SCHEMA_VERSION.to_string(),
        evidence_fingerprint: report.evidence_fingerprint.clone(),
        decision,
        quarantined_entries,
        kept_entries,
        reasons,
        notes,
    }
}

fn verify_recovery_with_oracle(
    request: &QueueDiagnosisRequest,
    plan: &RecoveryPlan,
    oracle: &Oracle<'_>,
) -> Result<RecoveryVerification> {
    oracle.in_verification.set(true);
    let actual = request.evidence_fingerprint();
    if actual != plan.evidence_fingerprint {
        return Ok(RecoveryVerification::StaleEvidence {
            expected: plan.evidence_fingerprint.clone(),
            actual,
        });
    }
    if plan.decision != RecoveryPlanDecision::Proposed {
        return Ok(RecoveryVerification::Failed {
            reconstructed_entries: plan.kept_entries.clone(),
            checks: Vec::new(),
            failing_checks: vec!["no proposed recovery plan to verify".into()],
        });
    }
    let entries_by_id: HashMap<&str, &QueueEntry> = request
        .entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    let mut reconstructed = Vec::with_capacity(plan.kept_entries.len());
    for id in &plan.kept_entries {
        let Some(entry) = entries_by_id.get(id.as_str()) else {
            return Err(FaultlineError::InvalidInput(format!(
                "recovery plan references entry '{id}' that is not in the current queue"
            )));
        };
        reconstructed.push((*entry).clone());
    }
    let states = oracle.materialize_entries(&reconstructed)?;
    let head = states
        .last()
        .cloned()
        .unwrap_or_else(|| request.base.clone());
    let mut checks = Vec::new();
    let mut failing_checks = Vec::new();
    for check in &request.checks {
        let class = oracle.observe_at_commit(&head, check)?;
        checks.push(VerifiedCheck {
            check_id: check.id.clone(),
            commit: head.clone(),
            class,
        });
        if class != ObservationClass::Pass {
            failing_checks.push(check.id.clone());
        }
    }
    if failing_checks.is_empty() {
        Ok(RecoveryVerification::Verified {
            reconstructed_entries: plan.kept_entries.clone(),
            checks,
        })
    } else {
        Ok(RecoveryVerification::Failed {
            reconstructed_entries: plan.kept_entries.clone(),
            checks,
            failing_checks,
        })
    }
}
