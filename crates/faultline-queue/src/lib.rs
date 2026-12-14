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
    LocalizationOutcome, ProbeObservation, ProbeSpec, QueueEntry, Result, RevisionSpec, RunHandle,
    SearchPolicy,
};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;

pub const QUEUE_REPORT_SCHEMA_VERSION: &str = "0.1.0";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedCheck {
    pub id: String,
    pub probe: ProbeSpec,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueDiagnosisPolicy {
    pub search: SearchPolicy,
    pub max_subset_experiments: usize,
    pub max_total_probes: Option<usize>,
    pub max_diagnosis_rounds: usize,
    /// When true, a recovery plan is refused if an attribution rests only on
    /// an `observed_adjacent` boundary. Sampling or exhaustive verification
    /// is required before acting.
    pub require_verified_boundary: bool,
}

impl Default for QueueDiagnosisPolicy {
    fn default() -> Self {
        Self {
            search: SearchPolicy::default(),
            max_subset_experiments: 64,
            max_total_probes: Some(256),
            max_diagnosis_rounds: 32,
            require_verified_boundary: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueDiagnosisRequest {
    pub repo_root: PathBuf,
    pub base: CommitId,
    pub entries: Vec<QueueEntry>,
    pub checks: Vec<NamedCheck>,
    pub policy: QueueDiagnosisPolicy,
}

impl QueueDiagnosisRequest {
    /// Stable identity of the queue composition and check predicates. A plan
    /// is stale if this changes before the queue is reconstructed.
    pub fn evidence_fingerprint(&self) -> String {
        let payload = serde_json::json!({
            "base": self.base.0,
            "entries": self.entries,
            "checks": self.checks,
            "policy": self.policy,
        });
        faultline_types::stable_hash(payload.to_string().as_bytes())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueAccounting {
    pub predicate_executions: usize,
    pub prefix_search_executions: usize,
    pub cache_reuses: usize,
    pub checkouts: usize,
    pub integration_calls: usize,
    pub subset_experiments: usize,
    pub search_runs: usize,
}

/// Comparative compute measurements shipped with a recovery artifact so a
/// consumer can see what the diagnosis cost relative to elementary baselines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Probe results satisfied from the observation cache instead of re-run.
    pub faultline_cache_reuses: usize,
}

/// Ideal probe executions for binary narrowing over `n` revisions with known
/// endpoints (two endpoint probes plus one per level).
pub fn ideal_binary_probes(n: usize) -> usize {
    if n < 2 {
        return n;
    }
    let mut levels = 0usize;
    let mut width = n - 1;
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
        faultline_cache_reuses: accounting.cache_reuses,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentRecord {
    pub check_id: String,
    /// Queue entry ids in this reconstructed state (empty means baseline).
    pub entries: Vec<String>,
    pub commit: CommitId,
    pub class: ObservationClass,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum QueueDiagnosisStatus {
    Complete,
    QueuePasses,
    BaselineNotGood,
    Inconclusive,
    BudgetExhausted,
    UnapplicableChange,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecoveryPlanDecision {
    Proposed,
    NoAction,
    Refused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryPlan {
    pub schema_version: String,
    pub evidence_fingerprint: String,
    pub decision: RecoveryPlanDecision,
    pub quarantined_entries: Vec<String>,
    pub kept_entries: Vec<String>,
    pub reasons: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedCheck {
    pub check_id: String,
    pub commit: CommitId,
    pub class: ObservationClass,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RecoveryOutcome {
    Recovered {
        final_entries: Vec<String>,
        verified_checks: Vec<String>,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub schema_version: String,
    pub diagnosis: QueueDiagnosisReport,
    pub plan: RecoveryPlan,
    pub verification: Option<RecoveryVerification>,
    pub outcome: RecoveryOutcome,
    pub accounting: QueueAccounting,
    pub comparison: BaselineComparison,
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

struct Oracle<'a> {
    base: &'a CommitId,
    checkouts: &'a dyn CheckoutPort,
    checkout_count: &'a Cell<usize>,
    probe: &'a dyn ProbePort,
    integration: &'a dyn QueueIntegrationPort,
    cache: RefCell<HashMap<(String, String), ProbeObservation>>,
    materials: RefCell<HashMap<String, std::result::Result<Vec<CommitId>, String>>>,
    commit_entries: RefCell<HashMap<String, Vec<String>>>,
    experiments: RefCell<Vec<ExperimentRecord>>,
    accounting: RefCell<QueueAccounting>,
    in_prefix_search: Cell<bool>,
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

    fn materialize_entries(&self, entries: &[QueueEntry]) -> Result<Vec<CommitId>> {
        if entries.is_empty() {
            self.commit_entries
                .borrow_mut()
                .insert(self.base.0.clone(), Vec::new());
            return Ok(Vec::new());
        }
        let key = entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>()
            .join("\u{1f}");
        if let Some(cached) = self.materials.borrow().get(&key) {
            return match cached {
                Ok(states) => Ok(states.clone()),
                Err(message) => Err(FaultlineError::Integration(message.clone())),
            };
        }
        self.accounting.borrow_mut().integration_calls += 1;
        let result = self
            .integration
            .integrate(self.base, entries)
            .map_err(|err| err.to_string());
        if let Ok(states) = &result {
            let ids: Vec<String> = entries.iter().map(|entry| entry.id.clone()).collect();
            let mut map = self.commit_entries.borrow_mut();
            for (index, commit) in states.iter().enumerate() {
                map.insert(commit.0.clone(), ids[..=index].to_vec());
            }
        }
        self.materials.borrow_mut().insert(key, result.clone());
        match result {
            Ok(states) => Ok(states),
            Err(message) => Err(FaultlineError::Integration(message)),
        }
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
        }
        let observation = self.probe.run(checkout, &check.probe)?;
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

    fn observe_at_commit(&self, commit: &CommitId, check: &NamedCheck) -> Result<ObservationClass> {
        let key = (check.id.clone(), commit.0.clone());
        let cached_class = self
            .cache
            .borrow()
            .get(&key)
            .map(|observation| observation.class);
        if let Some(class) = cached_class {
            self.accounting.borrow_mut().cache_reuses += 1;
            return Ok(class);
        }
        let checkout = self.checkouts.checkout_revision(commit)?;
        let observed = self.observe_in_checkout(&checkout, check);
        let cleanup = self.checkouts.cleanup_checkout(&checkout);
        match (observed, cleanup) {
            (Ok(observation), Ok(())) => Ok(observation.class),
            (Err(err), _) | (Ok(_), Err(err)) => Err(err),
        }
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
        let class = self.observe_at_commit(&commit, check)?;
        Ok((class, commit))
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
                RecoveryOutcome::Recovered {
                    final_entries: plan.kept_entries.clone(),
                    verified_checks: Vec::new(),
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
            });
        }
        let verification = verify_recovery_with_oracle(request, &plan, &oracle)?;
        let outcome = match &verification {
            RecoveryVerification::Verified {
                reconstructed_entries,
                checks,
            } => RecoveryOutcome::Recovered {
                final_entries: reconstructed_entries.clone(),
                verified_checks: checks.iter().map(|check| check.check_id.clone()).collect(),
            },
            RecoveryVerification::Failed { failing_checks, .. } => {
                RecoveryOutcome::RecoveryFailed {
                    failing_checks: failing_checks.clone(),
                    reasons: vec!["reconstructed queue still fails the listed checks".to_string()],
                }
            }
            RecoveryVerification::StaleEvidence { expected, actual } => {
                RecoveryOutcome::StaleEvidence {
                    expected: expected.clone(),
                    actual: actual.clone(),
                }
            }
        };
        let accounting = oracle.snapshot_accounting();
        let comparison = baseline_comparison(request.entries.len(), &accounting);
        Ok(RecoveryReport {
            schema_version: QUEUE_REPORT_SCHEMA_VERSION.to_string(),
            diagnosis,
            plan,
            verification: Some(verification),
            outcome,
            accounting,
            comparison,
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

    fn make_oracle<'o>(
        &'o self,
        request: &'o QueueDiagnosisRequest,
        checking: &'o CountingCheckout<'o>,
        checkout_count: &'o Cell<usize>,
    ) -> Oracle<'o> {
        Oracle {
            base: &request.base,
            checkouts: checking,
            checkout_count,
            probe: self.probe,
            integration: self.integration,
            cache: RefCell::new(HashMap::new()),
            materials: RefCell::new(HashMap::new()),
            commit_entries: RefCell::new(HashMap::new()),
            experiments: RefCell::new(Vec::new()),
            accounting: RefCell::new(QueueAccounting::default()),
            in_prefix_search: Cell::new(false),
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

        // Materialize the full queue once up front; this also registers commit
        // identities so cached observations map back to entry subsets.
        if let Err(err) = oracle.materialize_entries(&request.entries) {
            unapplicable = true;
            status_reasons.push(err.to_string());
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
                let head_class = match oracle.observe_at_commit(&full_head, check) {
                    Ok(class) => class,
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
                if head_class == ObservationClass::Pass {
                    continue;
                }
                if head_class != ObservationClass::Fail {
                    any_satisfied_check = false;
                    inconclusive = true;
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
                    let run_request = AnalysisRequest {
                        repo_root: request.repo_root.clone(),
                        good: RevisionSpec(request.base.0.clone()),
                        bad: RevisionSpec(active_head.0.clone()),
                        history_mode: HistoryMode::AncestryPath,
                        probe: check.probe.clone(),
                        policy: request.policy.search.clone(),
                    };
                    let scoped_probe = ScopedProbe { oracle, check };
                    let store = MemoryRunStore;
                    let app =
                        FaultlineApp::new(self.history, oracle.checkouts, &scoped_probe, &store);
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
                                match attribute(oracle, check, &prefix, &entry, &request.entries) {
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
                                    check_done = true;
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
        })
    }
}

fn validate_request(request: &QueueDiagnosisRequest) -> Result<()> {
    if request.checks.is_empty() {
        return Err(FaultlineError::InvalidInput(
            "a queue diagnosis requires at least one check".into(),
        ));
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
    _all_entries: &[QueueEntry],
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
            return RecoveryPlan {
                schema_version: QUEUE_REPORT_SCHEMA_VERSION.to_string(),
                evidence_fingerprint: report.evidence_fingerprint.clone(),
                decision: RecoveryPlanDecision::NoAction,
                quarantined_entries: Vec::new(),
                kept_entries: kept_default,
                reasons: vec!["all checks already pass on the supplied queue".into()],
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
