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
//!    that each member passes individually (an interaction).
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
    IntegrationStrategy, LocalizationOutcome, MAX_PROBE_RETRIES, MAX_PROBE_TIMEOUT_SECONDS,
    MonotonicityCheck, PathChange, ProbeObservation, ProbeSpec, QueueEntry, Result,
    RevisionSequence, RevisionSpec, RunHandle, SearchPolicy,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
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
    /// The diagnosis stopped before reproduction could be assessed (for
    /// example budget exhaustion or an unapplicable change).
    Incomplete { reasons: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct QueueDiagnosisRequest {
    #[serde(default = "default_queue_request_schema_version")]
    pub schema_version: String,
    #[serde(default = "default_repo_root")]
    pub repo_root: PathBuf,
    /// Known-good baseline commit the queue starts from.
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

/// Memory-only run store used by the controller's internal localization
/// searches; the controller's own oracle provides cross-run reuse.
struct MemoryRunStore;

impl RunStorePort for MemoryRunStore {
    fn prepare_run(&self, request: &AnalysisRequest) -> Result<RunHandle> {
        Ok(RunHandle {
            lease: None,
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

// The integration adapter already resolved one state per entry. Traversing
// Git ancestry again would include side branches or intermediate PR commits.
struct QueueHistory<'a> {
    history: &'a dyn HistoryPort,
    base: &'a CommitId,
    states: &'a [CommitId],
}

impl HistoryPort for QueueHistory<'_> {
    fn linearize(
        &self,
        good: &RevisionSpec,
        bad: &RevisionSpec,
        _mode: HistoryMode,
    ) -> Result<RevisionSequence> {
        if good.0 != self.base.0 || self.states.last().map(|c| &c.0) != Some(&bad.0) {
            return Err(FaultlineError::InvalidBoundary(
                "queue endpoints changed".into(),
            ));
        }
        Ok(RevisionSequence {
            revisions: std::iter::once(self.base)
                .chain(self.states)
                .cloned()
                .collect(),
        })
    }

    fn changed_paths(&self, from: &CommitId, to: &CommitId) -> Result<Vec<PathChange>> {
        self.history.changed_paths(from, to)
    }

    fn codeowners_for_paths(&self, paths: &[String]) -> Result<HashMap<String, Option<String>>> {
        self.history.codeowners_for_paths(paths)
    }

    fn blame_frequency(&self, paths: &[String]) -> Result<HashMap<String, Option<String>>> {
        self.history.blame_frequency(paths)
    }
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

type MaterializedStates = std::result::Result<Vec<CommitId>, String>;

struct Oracle<'a> {
    request: &'a QueueDiagnosisRequest,
    base: &'a CommitId,
    checkouts: &'a dyn CheckoutPort,
    checkout_count: &'a Cell<usize>,
    probe: &'a dyn ProbePort,
    integration: &'a dyn QueueIntegrationPort,
    cache: RefCell<HashMap<(String, String), ProbeObservation>>,
    supplied_sources: RefCell<HashMap<(String, String), SuppliedObservation>>,
    materials: RefCell<HashMap<Vec<String>, MaterializedStates>>,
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
        // Entry IDs are unique within this immutable request.
        let key: Vec<_> = entries.iter().map(|entry| entry.id.clone()).collect();
        if let Some(cached) = self.materials.borrow().get(&key) {
            return match cached {
                Ok(states) => Ok(states.clone()),
                Err(message) => Err(FaultlineError::Integration(message.clone())),
            };
        }
        self.accounting.borrow_mut().integration_calls += 1;
        let result = self
            .integration
            .integrate_with_strategy(self.base, entries, self.request.integration_strategy)
            .map_err(|err| err.to_string())
            .and_then(|states| {
                let distinct = std::iter::once(self.base)
                    .chain(&states)
                    .collect::<HashSet<_>>();
                if states.len() != entries.len() || distinct.len() != entries.len() + 1 {
                    return Err("expected one distinct cumulative state per queue entry".into());
                }
                Ok(states)
            });
        if let Ok(states) = &result {
            let mut map = self.commit_entries.borrow_mut();
            for (index, commit) in states.iter().enumerate() {
                if let Some(prefix) = key.get(..=index) {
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
        let mut eligible = Vec::new();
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
                && (observation.repository.trim().is_empty()
                    || self.request.repository_identity.as_deref()
                        != Some(observation.repository.as_str()))
            {
                rejection = Some(format!(
                    "repository identity mismatch: manifest has {:?}, observation has '{}'",
                    self.request.repository_identity, observation.repository
                ));
            } else if rejection.is_none()
                && (observation.environment_fingerprint.trim().is_empty()
                    || self.request.environment_fingerprint.as_deref()
                        != Some(observation.environment_fingerprint.as_str()))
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
            if rejection.is_none()
                && observation.class == ObservationClass::Fail
                && let Some(expected_signature) = &check.expected_failure_signature
            {
                match &observation.failure_signature {
                    Some(actual)
                        if actual == expected_signature || actual.contains(expected_signature) => {}
                    Some(_) => rejection = Some("failure signature mismatch".into()),
                    None => {
                        rejection =
                            Some("failing supplied observation has no failure_signature".into());
                    }
                }
            }
            if let Some(reason) = rejection {
                self.record_rejected(&observation, reason);
                continue;
            }
            eligible.push(observation);
        }
        if let Some(observation) = eligible.first() {
            // Input order must never decide whether a queue is red. A single
            // supplied observation also cannot stand in for a batch of retries.
            let conflict = eligible
                .iter()
                .any(|other| other.class != observation.class);
            if conflict || self.request.policy.search.flake_policy.retries > 0 {
                let reason = if conflict {
                    "conflicting observations for the same state and check"
                } else {
                    "retry policy requires fresh attempts"
                };
                for item in &eligible {
                    self.record_rejected(item, reason.into());
                }
                return Ok(None);
            }
            let observation = observation.clone();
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

    fn execute(
        &self,
        checkout: &CheckedOutRevision,
        check: &NamedCheck,
    ) -> Result<ProbeObservation> {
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

    fn execute_fresh(&self, commit: &CommitId, check: &NamedCheck) -> Result<ProbeObservation> {
        let checkout = self.checkouts.checkout_revision(commit)?;
        let observed = self.execute(&checkout, check);
        let cleanup = self.checkouts.cleanup_checkout(&checkout);
        let result = observed?;
        cleanup?;
        Ok(result)
    }

    fn observe(
        &self,
        commit: &CommitId,
        check: &NamedCheck,
        checkout: Option<&CheckedOutRevision>,
    ) -> Result<ProbeObservation> {
        let key = (check.id.clone(), commit.0.clone());
        if let Some(observation) = self.cache.borrow().get(&key).cloned() {
            self.accounting.borrow_mut().cache_reuses += 1;
            return Ok(observation);
        }
        if let Some(supplied) = self.try_supplied(commit, check)? {
            return Ok(supplied);
        }
        let mut observation = match checkout {
            Some(checkout) => self.execute(checkout, check)?,
            None => self.execute_fresh(commit, check)?,
        };
        // Cache a completed batch, never a single attempt replayed as its own
        // retries. Mixed outcomes cannot authorize an automatic recovery.
        for _ in 0..self.request.policy.search.flake_policy.retries {
            let retry = self.execute_fresh(commit, check)?;
            if retry.class != observation.class {
                observation.class = ObservationClass::Indeterminate;
            } else if retry.class == ObservationClass::Fail
                && let Some(signature) = &check.expected_failure_signature
                && !retry.stdout.contains(signature)
                && !retry.stderr.contains(signature)
            {
                // Preserve a counterexample to the expected mechanism.
                observation = retry;
            }
        }
        self.cache.borrow_mut().insert(key, observation.clone());
        Ok(observation)
    }

    fn observe_at_commit(&self, commit: &CommitId, check: &NamedCheck) -> Result<ObservationClass> {
        Ok(self.observe(commit, check, None)?.class)
    }

    // A failure of a different kind is neither a pass nor evidence of the
    // target transition. Keep the raw class in the experiment record.
    fn attribution_class(
        &self,
        observation: &ProbeObservation,
        check: &NamedCheck,
    ) -> ObservationClass {
        if observation.class == ObservationClass::Fail
            && self.failure_signature_matches(&observation.commit, check) == Some(false)
        {
            ObservationClass::Indeterminate
        } else {
            observation.class
        }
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
    ) -> Result<(ObservationClass, CommitId)> {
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
        let states = self.materialize_entries(entries)?;
        let commit = states.last().cloned().unwrap_or_else(|| self.base.clone());
        let class = self.attribution_class(&self.observe(&commit, check, None)?, check);
        Ok((class, commit))
    }
}

struct ScopedProbe<'a> {
    oracle: &'a Oracle<'a>,
    check: &'a NamedCheck,
}

impl ProbePort for ScopedProbe<'_> {
    fn run(&self, checkout: &CheckedOutRevision, _probe: &ProbeSpec) -> Result<ProbeObservation> {
        let mut observation = self
            .oracle
            .observe(&checkout.commit, self.check, Some(checkout))?;
        observation.class = self.oracle.attribution_class(&observation, self.check);
        Ok(observation)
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
        let mut diagnosis = self.diagnose_with_oracle(request, &oracle)?;
        let mut plan = propose_recovery(&diagnosis);
        let verification = if plan.decision == RecoveryPlanDecision::Proposed {
            match verify_recovery_with_oracle(request, &plan, &oracle) {
                Ok(verification) => Some(verification),
                Err(
                    err @ (FaultlineError::BudgetExhausted(_) | FaultlineError::Integration(_)),
                ) => {
                    diagnosis.status = if matches!(err, FaultlineError::BudgetExhausted(_)) {
                        QueueDiagnosisStatus::BudgetExhausted
                    } else {
                        QueueDiagnosisStatus::UnapplicableChange
                    };
                    diagnosis.status_reasons.push(err.to_string());
                    plan = propose_recovery(&diagnosis);
                    None
                }
                Err(err) => return Err(err),
            }
        } else {
            None
        };
        let outcome = match &verification {
            None if plan.decision == RecoveryPlanDecision::NoAction => RecoveryOutcome::NoAction {
                reasons: plan.reasons.clone(),
            },
            None => RecoveryOutcome::Refused {
                reasons: plan.reasons.clone(),
            },
            Some(RecoveryVerification::Verified {
                reconstructed_entries,
                checks,
            }) => RecoveryOutcome::Recovered {
                final_entries: reconstructed_entries.clone(),
                verified_checks: checks.iter().map(|check| check.check_id.clone()).collect(),
            },
            Some(RecoveryVerification::Failed { failing_checks, .. }) => {
                RecoveryOutcome::RecoveryFailed {
                    failing_checks: failing_checks.clone(),
                    reasons: vec!["reconstructed queue still fails the listed checks".to_string()],
                }
            }
            Some(RecoveryVerification::StaleEvidence { expected, actual }) => {
                RecoveryOutcome::StaleEvidence {
                    expected: expected.clone(),
                    actual: actual.clone(),
                }
            }
        };
        // The reconstructed head can be the first place a secondary check
        // encounters supplied evidence. Keep that evidence with the counts,
        // including attempts made before an interrupted verification budget.
        let accounting = oracle.snapshot_accounting();
        diagnosis.accounting = accounting.clone();
        diagnosis.experiments = oracle.experiments();
        diagnosis.reused_evidence = oracle.reused_evidence();
        diagnosis.rejected_evidence = oracle.rejected_evidence();
        let comparison = baseline_comparison(request.entries.len(), &accounting);
        Ok(RecoveryReport {
            schema_version: QUEUE_REPORT_SCHEMA_VERSION.to_string(),
            diagnosis,
            plan,
            verification,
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
        let checkout_count = Cell::new(0usize);
        let counting = CountingCheckout {
            inner: self.checkout,
            count: &checkout_count,
        };
        let oracle = self.make_oracle(request, &counting, &checkout_count);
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
        let mut mechanism_unverified = false;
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
            Err(err) => {
                unapplicable = true;
                status_reasons.push(err.to_string());
                fidelity.status = FidelityStatus::Unreadable;
                fidelity
                    .reasons
                    .push("full queue could not be reconstructed".into());
            }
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
                    baseline_not_good = true;
                    any_satisfied_check = false;
                    baseline_failing_checks.push(check.id.clone());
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
                let head_observation = match oracle.observe(&full_head, check, None) {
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
                head_failing_checks.push(check.id.clone());
                if signature_checked && signature_matched != Some(true) {
                    mechanism_unverified = true;
                    any_satisfied_check = false;
                    inconclusive = true;
                    let reason = format!(
                        "check '{}' failed but observed output did not establish the expected failure signature",
                        check.id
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
                any_failing_check = true;

                let mut active_entries = request.entries.clone();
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
                        Err(err) => {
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
                    };
                    let active_head = states
                        .last()
                        .cloned()
                        .unwrap_or_else(|| request.base.clone());
                    let active_head_class = match oracle.observe(&active_head, check, None) {
                        Ok(observed) => oracle.attribution_class(&observed, check),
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
                    if active_head_class != ObservationClass::Fail {
                        any_satisfied_check = false;
                        inconclusive = true;
                        status_reasons.push(format!(
                            "remaining queue head evaluated as {:?} for check '{}'",
                            active_head_class, check.id
                        ));
                        findings.push(unresolved_finding(
                            &check.id,
                            active_entries
                                .iter()
                                .map(|entry| entry.id.clone())
                                .collect(),
                            vec![active_head],
                            vec![format!(
                                "remaining queue head observation is {active_head_class:?}"
                            )],
                            Confidence::low(),
                        ));
                        break;
                    }

                    oracle.accounting.borrow_mut().search_runs += 1;
                    let mut run_request = AnalysisRequest {
                        repo_root: request.repo_root.clone(),
                        good: RevisionSpec(request.base.0.clone()),
                        bad: RevisionSpec(active_head.0.clone()),
                        history_mode: HistoryMode::AncestryPath,
                        probe: check.probe.clone(),
                        policy: request.policy.search.clone(),
                    };
                    // The oracle applies retries to every state (including
                    // endpoints, subsets and verification) under one budget.
                    run_request.policy.flake_policy.retries = 0;
                    let scoped_probe = ScopedProbe { oracle, check };
                    let store = MemoryRunStore;
                    let history = QueueHistory {
                        history: self.history,
                        base: &request.base,
                        states: &states,
                    };
                    let app = FaultlineApp::new(&history, oracle.checkouts, &scoped_probe, &store);
                    oracle.in_prefix_search.set(true);
                    let result = app.localize(run_request);
                    oracle.in_prefix_search.set(false);
                    let localized = match result {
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
                            let attribution = match attribute(oracle, check, &prefix, &entry) {
                                Ok(result) => result,
                                Err(FaultlineError::BudgetExhausted(message)) => {
                                    budget_exhausted = true;
                                    status_reasons.push(message);
                                    let mut finding = unresolved_finding(
                                        &check.id,
                                        vec![entry.id.clone()],
                                        vec![last_good.clone(), first_bad.clone()],
                                        vec!["budget exhausted during causal attribution".into()],
                                        Confidence::low(),
                                    );
                                    finding.boundary_basis = Some(basis);
                                    findings.push(finding);
                                    break;
                                }
                                Err(FaultlineError::Integration(message)) => {
                                    unapplicable = true;
                                    status_reasons.push(message.clone());
                                    findings.push(unresolved_finding(
                                        &check.id,
                                        vec![entry.id.clone()],
                                        vec![last_good, first_bad],
                                        vec![message],
                                        Confidence::low(),
                                    ));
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
        } else if mechanism_unverified {
            ReproductionAssessment::MechanismUnverified {
                failing_checks: head_failing_checks,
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
                .any(|observation| observation.class != ObservationClass::Pass)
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
    // A symbolic ref could change between diagnosis and verification while
    // the manifest fingerprint stayed identical. Only accept full object IDs.
    let mut commits = std::iter::once(&request.base)
        .chain(request.entries.iter().map(|entry| &entry.head))
        .chain(request.expected_failed_commit.iter());
    if commits.any(|commit| {
        !matches!(commit.0.len(), 40 | 64)
            || commit.0.len() != request.base.0.len()
            || !commit.0.bytes().all(|b| b.is_ascii_hexdigit())
    }) {
        return Err(FaultlineError::InvalidInput(
            "queue base, entry heads and expected failed commit require full Git commit IDs".into(),
        ));
    }
    // Validate before the first endpoint probe, even for a passing queue
    // that never enters FaultlineApp's localization loop.
    let search = &request.policy.search;
    if search.max_probes == 0
        || search.flake_policy.retries > MAX_PROBE_RETRIES
        || !(0.0..=1.0).contains(&search.flake_policy.stability_threshold)
        || matches!(search.monotonicity, MonotonicityCheck::Sample(0))
    {
        return Err(FaultlineError::InvalidInput(format!(
            "queue search requires a positive probe and sample budget, at most {MAX_PROBE_RETRIES} retries and stability_threshold in [0, 1]"
        )));
    }
    let mut supplied_ids = HashSet::new();
    for observation in &request.supplied_observations {
        if observation.id.trim().is_empty() || !supplied_ids.insert(&observation.id) {
            return Err(FaultlineError::InvalidInput(format!(
                "empty or duplicate supplied observation id '{}'",
                observation.id
            )));
        }
    }
    let mut entry_ids = HashSet::new();
    for entry in &request.entries {
        if entry.id.trim().is_empty() || !entry_ids.insert(&entry.id) {
            return Err(FaultlineError::InvalidInput(format!(
                "empty or duplicate queue entry id '{}'",
                entry.id
            )));
        }
    }
    let mut check_ids = HashSet::new();
    for check in &request.checks {
        if check.id.trim().is_empty() || !check_ids.insert(&check.id) {
            return Err(FaultlineError::InvalidInput(format!(
                "empty or duplicate check id '{}'",
                check.id
            )));
        }
        if !(1..=MAX_PROBE_TIMEOUT_SECONDS).contains(&check.probe.timeout_seconds()) {
            return Err(FaultlineError::InvalidInput(format!(
                "queue check '{}' timeout_seconds must be between 1 and {MAX_PROBE_TIMEOUT_SECONDS}",
                check.id
            )));
        }
        if check
            .expected_failure_signature
            .as_ref()
            .is_some_and(|s| s.trim().is_empty())
        {
            return Err(FaultlineError::InvalidInput(format!(
                "queue check '{}' requires a nonblank expected failure signature when set",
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

fn attribute(
    oracle: &Oracle<'_>,
    check: &NamedCheck,
    prefix: &[QueueEntry],
    implicated: &QueueEntry,
) -> Result<AttributionResult> {
    let (isolated_class, isolated_commit) =
        oracle.evaluate_entries(std::slice::from_ref(implicated), check, true)?;
    match isolated_class {
        ObservationClass::Fail => {
            return Ok(AttributionResult::Independent {
                entry_id: implicated.id.clone(),
                isolated_commit,
            });
        }
        ObservationClass::Pass => {}
        other => {
            return Ok(AttributionResult::Unresolved {
                reasons: vec![format!(
                    "isolated change '{}' evaluated as {other:?}, not a usable pass/fail result",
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
            let (class, _commit) = oracle.evaluate_entries(&subset, check, true)?;
            if class == ObservationClass::Fail {
                candidate = subset;
                granularity = granularity.saturating_sub(1).max(2);
                reduced = true;
                break;
            } else if class != ObservationClass::Pass {
                return Ok(AttributionResult::Unresolved {
                    reasons: vec![format!(
                        "subset observation {class:?} cannot establish a minimal interaction"
                    )],
                });
            }
        }
        if reduced {
            continue;
        }
        if granularity >= candidate.len() {
            break;
        }
        granularity = (granularity * 2).min(candidate.len());
    }

    if candidate.len() == 1 {
        let only = &candidate[0];
        let (class, commit) = oracle.evaluate_entries(&candidate, check, true)?;
        if class == ObservationClass::Fail {
            return Ok(AttributionResult::Independent {
                entry_id: only.id.clone(),
                isolated_commit: commit,
            });
        }
        return Ok(AttributionResult::Unresolved {
            reasons: vec![format!(
                "minimal candidate '{}' no longer fails deterministically",
                only.id
            )],
        });
    }

    let mut individual_passing = Vec::with_capacity(candidate.len());
    for entry in &candidate {
        let (class, commit) = oracle.evaluate_entries(std::slice::from_ref(entry), check, true)?;
        match class {
            ObservationClass::Pass => individual_passing.push(ExperimentEvidence {
                entries: vec![entry.id.clone()],
                commit,
                class,
            }),
            ObservationClass::Fail => {
                return Ok(AttributionResult::Independent {
                    entry_id: entry.id.clone(),
                    isolated_commit: commit,
                });
            }
            other => {
                return Ok(AttributionResult::Unresolved {
                    reasons: vec![format!(
                        "individual interaction member '{}' evaluated as {other:?}",
                        entry.id
                    )],
                });
            }
        }
    }
    let (combined_class, combined_commit) = oracle.evaluate_entries(&candidate, check, true)?;
    if combined_class != ObservationClass::Fail {
        return Ok(AttributionResult::Unresolved {
            reasons: vec![format!(
                "minimal subset no longer fails deterministically (observed {combined_class:?})"
            )],
        });
    }
    let minimal_subset = candidate.iter().map(|entry| entry.id.clone()).collect();
    Ok(AttributionResult::Interaction {
        minimal_subset,
        individual_passing,
        combined_failing: ExperimentEvidence {
            entries: candidate.iter().map(|entry| entry.id.clone()).collect(),
            commit: combined_commit,
            class: combined_class,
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
    validate_request(request)?;
    if plan.schema_version != QUEUE_REPORT_SCHEMA_VERSION {
        return Err(FaultlineError::InvalidInput(
            "unsupported recovery plan schema_version".into(),
        ));
    }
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
    // Rebuild the partition from the original order. A current fingerprint
    // alone says nothing about deleted, duplicated or reordered plan entries.
    let removed: HashSet<_> = plan.quarantined_entries.iter().collect();
    let (quarantined, reconstructed): (Vec<_>, Vec<_>) = request
        .entries
        .iter()
        .cloned()
        .partition(|entry| removed.contains(&entry.id));
    if removed.is_empty()
        || !plan.reasons.is_empty()
        || quarantined
            .iter()
            .map(|e| &e.id)
            .ne(&plan.quarantined_entries)
        || reconstructed.iter().map(|e| &e.id).ne(&plan.kept_entries)
    {
        return Err(FaultlineError::InvalidInput(
            "proposed recovery must partition the current queue in order with at least one quarantine and no refusal reasons".into()
        ));
    }
    // A standalone plan can be supplied without its original report. Bind
    // verification to the actual failed commit as well as the request hash.
    // In recover(), the full materialization and both trees are cached.
    let full_states = oracle.materialize_entries(&request.entries)?;
    let full_head = full_states.last().unwrap_or(&request.base);
    let faithful = request.expected_failed_commit.as_ref().is_some_and(|expected| {
        matches!((oracle.tree_of(expected), oracle.tree_of(full_head)), (Ok(a), Ok(b)) if a == b)
    });
    if !faithful {
        return Ok(RecoveryVerification::Failed {
            reconstructed_entries: plan.kept_entries.clone(),
            checks: Vec::new(),
            failing_checks: vec!["cannot verify the original failed queue tree".into()],
        });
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
