use faultline_codes::ObservationClass;
use faultline_localization::LocalizationSession;
use faultline_ports::{CheckoutPort, HistoryPort, ProbePort, RunStorePort};
use faultline_surface::SurfaceAnalyzer;
use faultline_types::{
    AnalysisReport, AnalysisRequest, FaultlineError, MAX_PROBE_RETRIES, MAX_PROBE_TIMEOUT_SECONDS,
    ProbeObservation, ReproductionCapsule, Result, RunHandle, compute_flake_signal,
    now_epoch_seconds,
};

/// Options controlling the behavior of `FaultlineApp::localize`.
#[derive(Debug, Clone, Default)]
pub struct LocalizeOptions {
    /// If true, clear cached observations before starting (--force).
    pub force: bool,
    /// If true, delete the entire run directory before prepare_run (--fresh).
    pub fresh: bool,
    /// If true, skip rendering (--no-render). The app layer does not own
    /// rendering, but this flag is threaded through for the caller's use.
    pub no_render: bool,
}

#[derive(Debug, Clone)]
pub struct LocalizedRun {
    pub run: RunHandle,
    pub report: AnalysisReport,
}

pub struct FaultlineApp<'a> {
    history: &'a dyn HistoryPort,
    checkout: &'a dyn CheckoutPort,
    probe: &'a dyn ProbePort,
    store: &'a dyn RunStorePort,
    surface: SurfaceAnalyzer,
}

impl<'a> FaultlineApp<'a> {
    pub fn new(
        history: &'a dyn HistoryPort,
        checkout: &'a dyn CheckoutPort,
        probe: &'a dyn ProbePort,
        store: &'a dyn RunStorePort,
    ) -> Self {
        Self {
            history,
            checkout,
            probe,
            store,
            surface: SurfaceAnalyzer,
        }
    }

    pub fn localize(&self, request: AnalysisRequest) -> Result<LocalizedRun> {
        self.localize_with_options(request, LocalizeOptions::default())
    }

    pub fn localize_with_options(
        &self,
        request: AnalysisRequest,
        options: LocalizeOptions,
    ) -> Result<LocalizedRun> {
        // Defence in depth behind the CLI bounds: library callers get the
        // same limits, so a huge retry count cannot abort on allocation
        // and a zero probe budget cannot be silently bypassed.
        if request.policy.flake_policy.retries > MAX_PROBE_RETRIES {
            return Err(FaultlineError::InvalidInput(format!(
                "retries {} exceeds maximum of {MAX_PROBE_RETRIES}",
                request.policy.flake_policy.retries
            )));
        }
        if request.policy.max_probes == 0 {
            return Err(FaultlineError::InvalidInput(
                "max_probes must be at least 1".to_string(),
            ));
        }
        let timeout_seconds = request.probe.timeout_seconds();
        if timeout_seconds == 0 || timeout_seconds > MAX_PROBE_TIMEOUT_SECONDS {
            return Err(FaultlineError::InvalidInput(format!(
                "timeout_seconds {timeout_seconds} must be between 1 and {MAX_PROBE_TIMEOUT_SECONDS}"
            )));
        }
        let stability_threshold = request.policy.flake_policy.stability_threshold;
        if !(0.0..=1.0).contains(&stability_threshold) {
            return Err(FaultlineError::InvalidInput(format!(
                "stability_threshold {stability_threshold} must be between 0.0 and 1.0"
            )));
        }
        if matches!(
            request.policy.monotonicity,
            faultline_types::MonotonicityCheck::Sample(0)
        ) {
            return Err(FaultlineError::InvalidInput(
                "monotonicity sample must be at least 1".to_string(),
            ));
        }
        // --fresh: get the run handle first to know the root, then delete and re-create
        if options.fresh {
            // First prepare to discover the run directory path
            let handle = self.store.prepare_run(&request)?;
            self.store.delete_run(&handle)?;
            // Fall through — prepare_run below will create it fresh
        }

        let run = self.store.prepare_run(&request)?;

        // --force: clear cached observations before starting the loop
        if options.force {
            self.store.clear_observations(&run)?;
        }

        let sequence = self
            .history
            .linearize(&request.good, &request.bad, request.history_mode)?;

        let mut session = LocalizationSession::new(sequence.clone(), request.policy.clone())?;

        // Replay cached observations, preserving their existing sequence_index values.
        let cached = self.store.load_observations(&run)?;
        let mut next_sequence_index: u64 = if cached.is_empty() {
            0
        } else {
            let max_index = cached.iter().map(|o| o.sequence_index).max().unwrap_or(0);
            max_index.checked_add(1).ok_or_else(|| {
                FaultlineError::Domain("cached sequence_index overflow".to_string())
            })?
        };
        // The run is keyed by the revision text, so after a branch or `HEAD~N`
        // moves the cache can hold commits outside the current range. They say
        // nothing about this search, but stay in the store because the ref may
        // move back.
        for observation in cached {
            if sequence.revisions.contains(&observation.commit) {
                session.record(observation)?;
            }
        }

        self.ensure_boundary(
            &run,
            &request,
            &mut session,
            0,
            ObservationClass::Pass,
            "known-good",
            &mut next_sequence_index,
        )?;
        self.ensure_boundary(
            &run,
            &request,
            &mut session,
            sequence.len() - 1,
            ObservationClass::Fail,
            "known-bad",
            &mut next_sequence_index,
        )?;

        let mut probe_count = 0usize;
        let max_probes = session.max_probes();
        let retries = request.policy.flake_policy.retries;

        self.narrow(
            &run,
            &request,
            &mut session,
            &mut next_sequence_index,
            &mut probe_count,
        )?;

        // Optional escalation: the cheap search stops at the first adjacent
        // pass/fail pair, so a regression repaired later in the queue is
        // invisible. Sample mode spends a bounded number of extra probes in
        // the unobserved tail; exhaustive mode covers every unobserved
        // revision in the sequence (prefix and tail). An observed
        // contradiction stops sampling, because the outcome can no longer be
        // `FirstBad`. It also raises the pass boundary, so narrowing resumes
        // within `max_probes` to close the new gap; otherwise the outcome
        // would be `Inconclusive` instead of a non-monotonic window.
        let mut verification_probes = 0u32;
        match request.policy.monotonicity {
            faultline_types::MonotonicityCheck::Off => {}
            faultline_types::MonotonicityCheck::Sample(limit) => {
                while verification_probes < limit
                    && probe_count < max_probes
                    && !session.has_non_monotonic_evidence()
                {
                    let Some(commit) = session.next_tail_probe() else {
                        break;
                    };
                    self.probe_and_record(
                        &run,
                        &request,
                        &mut session,
                        &commit,
                        &mut next_sequence_index,
                        retries,
                    )?;
                    probe_count += 1;
                    verification_probes += 1;
                }
                if session.has_non_monotonic_evidence() {
                    self.narrow(
                        &run,
                        &request,
                        &mut session,
                        &mut next_sequence_index,
                        &mut probe_count,
                    )?;
                }
            }
            faultline_types::MonotonicityCheck::Exhaustive => {
                while probe_count < max_probes {
                    let Some(commit) = session.next_unobserved_probe() else {
                        break;
                    };
                    self.probe_and_record(
                        &run,
                        &request,
                        &mut session,
                        &commit,
                        &mut next_sequence_index,
                        retries,
                    )?;
                    probe_count += 1;
                    verification_probes += 1;
                    // Exhaustive mode keeps going after a contradiction so
                    // the full sequence is classified, not just the first
                    // anomaly. Budget bounds the scan.
                }
            }
        }

        // The basis states exactly what was and was not observed. A bounded
        // sample (or an exhaustive scan cut short by max_probes) records the
        // remaining unexamined revisions instead of implying proof.
        let unexamined = session.unobserved_count();
        let basis = if session.all_observed() {
            faultline_types::BoundaryBasis::Exhaustive
        } else if verification_probes > 0 {
            faultline_types::BoundaryBasis::SampledNoContradiction {
                probed: verification_probes,
                unexamined,
            }
        } else {
            faultline_types::BoundaryBasis::ObservedAdjacent { unexamined }
        };
        let outcome = session.outcome().with_boundary_basis(basis);
        let changed_paths = if let Some((from, to)) = outcome.boundary_pair() {
            self.history.changed_paths(from, to)?
        } else {
            Vec::new()
        };
        let surface = self.surface.summarize(&changed_paths);

        // Resolve owner hints: try CODEOWNERS first, fall back to blame
        // frequency when the repository has none (an empty map) or the lookup
        // failed. Paths a CODEOWNERS file leaves unmatched stay unowned.
        let path_strings: Vec<String> = changed_paths.iter().map(|p| p.path.clone()).collect();
        let owners = if path_strings.is_empty() {
            std::collections::HashMap::new()
        } else {
            let codeowners = self
                .history
                .codeowners_for_paths(&path_strings)
                .unwrap_or_else(|_| {
                    eprintln!("warning: CODEOWNERS lookup failed, falling back to blame frequency");
                    std::collections::HashMap::new()
                });
            if codeowners.is_empty() {
                self.history
                    .blame_frequency(&path_strings)
                    .unwrap_or_else(|_| {
                        eprintln!("warning: blame frequency lookup failed, using empty owners");
                        std::collections::HashMap::new()
                    })
            } else {
                codeowners
            }
        };
        let suspect_surface = self.surface.rank_suspect_surface(&changed_paths, &owners);

        let observations = session.observation_list();

        // Generate one ReproductionCapsule per observation
        let probe_env = match &request.probe {
            faultline_types::ProbeSpec::Exec { env, .. } => env.clone(),
            faultline_types::ProbeSpec::Shell { env, .. } => env.clone(),
        };
        // Probes run at the repository top level, so capsules record that
        // rather than the caller's possibly relative or nested path.
        // `request.repo_root` itself is part of the run fingerprint.
        let capsule_dir = self
            .history
            .resolved_repo_root()
            .unwrap_or_else(|| request.repo_root.clone())
            .to_string_lossy()
            .to_string();
        let reproduction_capsules: Vec<ReproductionCapsule> = observations
            .iter()
            .map(|obs| ReproductionCapsule {
                commit: obs.commit.clone(),
                predicate: request.probe.clone(),
                env: probe_env.clone(),
                working_dir: capsule_dir.clone(),
                timeout_seconds: request.probe.timeout_seconds(),
            })
            .collect();

        let report = AnalysisReport {
            schema_version: faultline_types::ANALYSIS_REPORT_SCHEMA_VERSION.into(),
            run_id: run.id.clone(),
            created_at_epoch_seconds: now_epoch_seconds(),
            request,
            sequence,
            observations,
            outcome,
            changed_paths,
            surface,
            suspect_surface,
            reproduction_capsules,
            provenance: None,
        };
        self.store.save_report(&run, &report)?;
        Ok(LocalizedRun { run, report })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Boundary helper threads orchestration state through a single seam; splitting the signature would fragment the orchestrator without changing behavior."
    )]
    fn ensure_boundary(
        &self,
        run: &RunHandle,
        request: &AnalysisRequest,
        session: &mut LocalizationSession,
        index: usize,
        expected: ObservationClass,
        label: &str,
        next_sequence_index: &mut u64,
    ) -> Result<()> {
        let commit = session
            .sequence()
            .revisions
            .get(index)
            .ok_or_else(|| FaultlineError::Domain("missing boundary index".to_string()))?
            .clone();

        let reused = session.has_observation(&commit);
        if !reused {
            let retries = request.policy.flake_policy.retries;
            self.probe_and_record(run, request, session, &commit, next_sequence_index, retries)?;
        }

        let observed = session
            .get_observation(&commit)
            .ok_or_else(|| FaultlineError::Domain("boundary observation missing".to_string()))?;
        if observed.class != expected {
            let ending = if observed.timed_out {
                "timed out".to_string()
            } else if let Some(code) = observed.exit_code {
                format!("exit code {code}")
            } else if let Some(signal) = observed.signal_number {
                format!("signal {signal}")
            } else {
                "no exit code".to_string()
            };
            // Captured output is not repeated here: callers copy this message
            // into artifacts, outside the redaction policy.
            let reuse_hint = if reused {
                format!(
                    "; this is a cached result from an earlier run, recorded with its output \
                     under {}. Rerun with --force to probe again",
                    run.root.display()
                )
            } else {
                String::new()
            };
            return Err(FaultlineError::InvalidBoundary(format!(
                "{label} boundary {} evaluated as {:?} ({ending}); expected {:?}{reuse_hint}",
                commit.0, observed.class, expected
            )));
        }
        Ok(())
    }

    /// Probe between the current pass and fail boundaries until they converge
    /// or the shared `max_probes` budget is spent.
    fn narrow(
        &self,
        run: &RunHandle,
        request: &AnalysisRequest,
        session: &mut LocalizationSession,
        next_sequence_index: &mut u64,
        probe_count: &mut usize,
    ) -> Result<()> {
        let retries = request.policy.flake_policy.retries;
        while *probe_count < session.max_probes() {
            let Some(commit) = session.next_probe() else {
                break;
            };
            self.probe_and_record(run, request, session, &commit, next_sequence_index, retries)?;
            *probe_count += 1;
        }
        Ok(())
    }

    /// Probe one commit, reserve its sequence index, persist and record it.
    ///
    /// Shared by boundary probes, narrowing probes, and tail verification so
    /// index reservation and flake aggregation stay identical on every path.
    fn probe_and_record(
        &self,
        run: &RunHandle,
        request: &AnalysisRequest,
        session: &mut LocalizationSession,
        commit: &faultline_types::CommitId,
        next_sequence_index: &mut u64,
        retries: u32,
    ) -> Result<()> {
        let sequence_index = reserve_sequence_index(next_sequence_index)?;

        let observation = if retries > 0 {
            let total_attempts = 1 + retries as usize;
            let mut results: Vec<ProbeObservation> = Vec::with_capacity(total_attempts);
            for _ in 0..total_attempts {
                results.push(self.probe_commit(request, commit)?);
            }
            Self::aggregate_retries(results, request.policy.flake_policy.stability_threshold)?
        } else {
            self.probe_commit(request, commit)?
        };

        let mut observation = observation;
        observation.sequence_index = sequence_index;
        self.persist_truncated_logs(run, &observation);
        self.store.save_observation(run, &observation)?;
        session.record(observation)
    }

    /// If stdout or stderr ends with "[truncated]", persist the (truncated)
    /// output to per-commit log files via the store. In the current architecture
    /// the probe adapter truncates in-memory and the full output is not available
    /// at the app layer — this call saves what we have so the log files exist
    /// for diagnostic purposes.
    fn persist_truncated_logs(
        &self,
        run: &RunHandle,
        observation: &faultline_types::ProbeObservation,
    ) {
        let stdout_truncated = observation.stdout.ends_with("[truncated]");
        let stderr_truncated = observation.stderr.ends_with("[truncated]");
        if stdout_truncated || stderr_truncated {
            let _ = self.store.save_probe_logs(
                run,
                &observation.commit.0,
                &observation.stdout,
                &observation.stderr,
            );
        }
    }

    fn probe_commit(
        &self,
        request: &AnalysisRequest,
        commit: &faultline_types::CommitId,
    ) -> Result<faultline_types::ProbeObservation> {
        let checkout = self.checkout.checkout_revision(commit)?;
        let result = self.probe.run(&checkout, &request.probe);
        let cleanup = self.checkout.cleanup_checkout(&checkout);
        match (result, cleanup) {
            (Ok(observation), Ok(())) => Ok(observation),
            (Err(err), Ok(())) => Err(err),
            (Ok(_), Err(cleanup_err)) => Err(cleanup_err),
            (Err(err), Err(_cleanup_err)) => Err(err),
        }
    }

    /// Collapse a retry batch into one attempt of the majority class, so its
    /// exit code, output and timeout flag describe the class it reports.
    fn aggregate_retries(
        results: Vec<ProbeObservation>,
        stability_threshold: f64,
    ) -> Result<ProbeObservation> {
        let classes: Vec<_> = results
            .iter()
            .map(|observation| observation.class)
            .collect();
        let majority = Self::majority_class(&classes);
        let mut observation = results
            .into_iter()
            .find(|observation| observation.class == majority)
            .ok_or_else(|| {
                FaultlineError::Domain("retry batch contained no observations".into())
            })?;
        observation.flake_signal = Some(compute_flake_signal(&classes, stability_threshold));
        Ok(observation)
    }

    /// Determine the majority class from a set of observation classes.
    /// Ties are broken by preferring Fail > Pass > Skip > Indeterminate.
    fn majority_class(classes: &[ObservationClass]) -> ObservationClass {
        let mut pass = 0u32;
        let mut fail = 0u32;
        let mut skip = 0u32;
        let mut indeterminate = 0u32;

        for class in classes {
            match class {
                ObservationClass::Pass => pass += 1,
                ObservationClass::Fail => fail += 1,
                ObservationClass::Skip => skip += 1,
                ObservationClass::Indeterminate => indeterminate += 1,
            }
        }

        // Find the maximum count, break ties: Fail > Pass > Skip > Indeterminate
        let max_count = pass.max(fail).max(skip).max(indeterminate);
        if fail == max_count {
            ObservationClass::Fail
        } else if pass == max_count {
            ObservationClass::Pass
        } else if skip == max_count {
            ObservationClass::Skip
        } else {
            ObservationClass::Indeterminate
        }
    }
}

/// Reserve the next observation sequence index before running a probe.
///
/// Sequence indices order observations for deterministic reporting and for
/// resume, so they must never wrap. Reserving up front means a probe is not
/// executed at all when its result could not be indexed; the run fails with
/// `Domain` instead of saving an observation that would sort ahead of a
/// cached one.
fn reserve_sequence_index(next: &mut u64) -> Result<u64> {
    let reserved = *next;
    *next = reserved.checked_add(1).ok_or_else(|| {
        FaultlineError::Domain("observation sequence_index exhausted".to_string())
    })?;
    Ok(reserved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use faultline_codes::{ObservationClass, ProbeKind};
    use faultline_ports::{CheckoutPort, HistoryPort, ProbePort, RunStorePort};
    use faultline_types::{
        AnalysisReport, AnalysisRequest, CheckedOutRevision, CommitId, FlakePolicy, HistoryMode,
        PathChange, ProbeObservation, ProbeSpec, RevisionSequence, RevisionSpec, RunHandle,
        SearchPolicy, ShellKind,
    };
    use proptest::prelude::*;
    use std::cell::Cell;
    use std::path::PathBuf;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn empty_retry_batch_returns_domain_error() {
        assert!(matches!(
            FaultlineApp::aggregate_retries(Vec::new(), 1.0),
            Err(FaultlineError::Domain(message)) if message == "retry batch contained no observations"
        ));
    }

    fn observation(commit: &str, class: ObservationClass, sequence_index: u64) -> ProbeObservation {
        ProbeObservation {
            commit: CommitId(commit.into()),
            class,
            kind: ProbeKind::Test,
            exit_code: Some(match class {
                ObservationClass::Pass => 0,
                ObservationClass::Skip => 125,
                _ => 1,
            }),
            timed_out: false,
            duration_ms: 1,
            stdout: format!("{class:?} output"),
            stderr: String::new(),
            sequence_index,
            signal_number: None,
            probe_command: String::new(),
            working_dir: String::new(),
            flake_signal: None,
        }
    }

    // The representative attempt must have the reported class, or the report
    // pairs a Fail verdict with a passing run's exit code and output.
    #[test]
    fn retry_aggregation_keeps_metadata_of_the_majority_class() -> TestResult {
        use ObservationClass::{Fail, Indeterminate, Pass};

        for (first, majority) in [(Pass, Fail), (Fail, Pass), (Indeterminate, Pass)] {
            let mut minority = observation("c1", first, 0);
            minority.timed_out = first == Indeterminate;
            let attempts = vec![
                minority,
                observation("c1", majority, 0),
                observation("c1", majority, 0),
                observation("c1", majority, 0),
            ];

            let aggregated = FaultlineApp::aggregate_retries(attempts, 0.75)?;

            let mut expected = observation("c1", majority, 0);
            expected.flake_signal = aggregated.flake_signal.clone();
            assert_eq!(aggregated, expected);
            let signal = aggregated.flake_signal.ok_or("missing flake signal")?;
            assert_eq!(signal.total_runs, 4);
            assert!(signal.is_stable);
        }
        Ok(())
    }

    // ── Mock HistoryPort ──────────────────────────────────────────────
    struct MockHistory {
        sequence: RevisionSequence,
    }

    impl HistoryPort for MockHistory {
        fn linearize(
            &self,
            _good: &RevisionSpec,
            _bad: &RevisionSpec,
            _mode: HistoryMode,
        ) -> faultline_types::Result<RevisionSequence> {
            Ok(self.sequence.clone())
        }

        fn changed_paths(
            &self,
            _from: &CommitId,
            _to: &CommitId,
        ) -> faultline_types::Result<Vec<PathChange>> {
            Ok(Vec::new())
        }

        fn codeowners_for_paths(
            &self,
            _paths: &[String],
        ) -> faultline_types::Result<std::collections::HashMap<String, Option<String>>> {
            Ok(std::collections::HashMap::new())
        }

        fn blame_frequency(
            &self,
            _paths: &[String],
        ) -> faultline_types::Result<std::collections::HashMap<String, Option<String>>> {
            Ok(std::collections::HashMap::new())
        }
    }

    // ── Mock CheckoutPort ─────────────────────────────────────────────
    struct MockCheckout;

    impl CheckoutPort for MockCheckout {
        fn checkout_revision(
            &self,
            commit: &CommitId,
        ) -> faultline_types::Result<CheckedOutRevision> {
            Ok(CheckedOutRevision {
                commit: commit.clone(),
                path: PathBuf::from("/tmp/mock"),
            })
        }

        fn cleanup_checkout(&self, _checkout: &CheckedOutRevision) -> faultline_types::Result<()> {
            Ok(())
        }
    }

    // ── Mock ProbePort (tracks call count) ────────────────────────────
    struct MockProbe {
        /// Tracks total probe invocations.
        call_count: Cell<usize>,
    }

    impl ProbePort for MockProbe {
        fn run(
            &self,
            checkout: &CheckedOutRevision,
            _probe: &ProbeSpec,
        ) -> faultline_types::Result<ProbeObservation> {
            self.call_count.set(self.call_count.get() + 1);

            // First commit → Pass, last commit → Fail, everything else → Fail
            // (keeps narrowing going as long as possible)
            let commit_num: usize = checkout
                .commit
                .0
                .strip_prefix("c")
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);

            let class = if commit_num == 0 {
                ObservationClass::Pass
            } else {
                ObservationClass::Fail
            };

            Ok(ProbeObservation {
                commit: checkout.commit.clone(),
                class,
                kind: ProbeKind::Test,
                exit_code: Some(if class == ObservationClass::Pass {
                    0
                } else {
                    1
                }),
                timed_out: false,
                duration_ms: 1,
                stdout: String::new(),
                stderr: String::new(),
                sequence_index: 0,
                signal_number: None,
                probe_command: String::new(),
                working_dir: String::new(),
                flake_signal: None,
            })
        }
    }

    // ── Mock RunStorePort ─────────────────────────────────────────────
    struct MockRunStore;

    impl RunStorePort for MockRunStore {
        fn prepare_run(&self, _request: &AnalysisRequest) -> faultline_types::Result<RunHandle> {
            Ok(RunHandle {
                id: "mock-run".to_string(),
                root: PathBuf::from("/tmp/mock-run"),
                resumed: false,
                schema_version: "0.1.0".into(),
                tool_version: String::new(),
            })
        }

        fn load_observations(
            &self,
            _run: &RunHandle,
        ) -> faultline_types::Result<Vec<ProbeObservation>> {
            Ok(Vec::new())
        }

        fn save_observation(
            &self,
            _run: &RunHandle,
            _observation: &ProbeObservation,
        ) -> faultline_types::Result<()> {
            Ok(())
        }

        fn save_report(
            &self,
            _run: &RunHandle,
            _report: &AnalysisReport,
        ) -> faultline_types::Result<()> {
            Ok(())
        }

        fn load_report(&self, _run: &RunHandle) -> faultline_types::Result<Option<AnalysisReport>> {
            Ok(None)
        }

        fn save_probe_logs(
            &self,
            _run: &RunHandle,
            _commit_sha: &str,
            _stdout: &str,
            _stderr: &str,
        ) -> faultline_types::Result<()> {
            Ok(())
        }

        fn clear_observations(&self, _run: &RunHandle) -> faultline_types::Result<()> {
            Ok(())
        }

        fn delete_run(&self, _run: &RunHandle) -> faultline_types::Result<()> {
            Ok(())
        }
    }

    /// Build a revision sequence of `n` commits labelled c0..c{n-1}.
    fn make_sequence(n: usize) -> RevisionSequence {
        RevisionSequence {
            revisions: (0..n).map(|i| CommitId(format!("c{i}"))).collect(),
        }
    }

    fn make_request(max_probes: usize) -> AnalysisRequest {
        AnalysisRequest {
            repo_root: PathBuf::from("/tmp/repo"),
            good: RevisionSpec("c0".into()),
            bad: RevisionSpec("c19".into()),
            history_mode: HistoryMode::AncestryPath,
            probe: ProbeSpec::Shell {
                kind: ProbeKind::Test,
                shell: ShellKind::Default,
                script: "true".into(),
                env: vec![],
                timeout_seconds: 60,
            },
            policy: SearchPolicy {
                max_probes,
                flake_policy: FlakePolicy::default(),
                monotonicity: Default::default(),
            },
        }
    }

    // ── Configurable MockProbePort (returns specific classes per commit) ─
    struct ConfigurableMockProbe {
        /// Maps commit ID string → ObservationClass to return.
        overrides: std::collections::HashMap<String, ObservationClass>,
        /// Default class for commits not in overrides.
        default_class: ObservationClass,
    }

    impl ProbePort for ConfigurableMockProbe {
        fn run(
            &self,
            checkout: &CheckedOutRevision,
            _probe: &ProbeSpec,
        ) -> faultline_types::Result<ProbeObservation> {
            let class = self
                .overrides
                .get(&checkout.commit.0)
                .copied()
                .unwrap_or(self.default_class);

            Ok(ProbeObservation {
                commit: checkout.commit.clone(),
                class,
                kind: ProbeKind::Test,
                exit_code: Some(if class == ObservationClass::Pass {
                    0
                } else {
                    1
                }),
                timed_out: false,
                duration_ms: 1,
                stdout: String::new(),
                stderr: String::new(),
                sequence_index: 0,
                signal_number: None,
                probe_command: String::new(),
                working_dir: String::new(),
                flake_signal: None,
            })
        }
    }

    fn make_request_for_sequence(n: usize, max_probes: usize) -> AnalysisRequest {
        AnalysisRequest {
            repo_root: PathBuf::from("/tmp/repo"),
            good: RevisionSpec("c0".into()),
            bad: RevisionSpec(format!("c{}", n - 1)),
            history_mode: HistoryMode::AncestryPath,
            probe: ProbeSpec::Shell {
                kind: ProbeKind::Test,
                shell: ShellKind::Default,
                script: "true".into(),
                env: vec![],
                timeout_seconds: 60,
            },
            policy: SearchPolicy {
                max_probes,
                flake_policy: FlakePolicy::default(),
                monotonicity: Default::default(),
            },
        }
    }

    #[test]
    fn monotonicity_sample_zero_is_rejected_before_probing() -> TestResult {
        let sequence = make_sequence(5);
        let history = MockHistory { sequence };
        let checkout = MockCheckout;
        let probe = MockProbe {
            call_count: Cell::new(0),
        };
        let store = MockRunStore;
        let app = FaultlineApp::new(&history, &checkout, &probe, &store);
        let mut request = make_request_for_sequence(5, 20);
        request.policy.monotonicity = faultline_types::MonotonicityCheck::Sample(0);
        match app.localize(request) {
            Err(FaultlineError::InvalidInput(message)) => {
                assert!(
                    message.contains("monotonicity sample"),
                    "error should name the invalid sample setting, got: {message}"
                );
            }
            other => {
                return Err(
                    format!("expected InvalidInput for zero sample, got: {other:?}").into(),
                );
            }
        }
        assert_eq!(
            probe.call_count.get(),
            0,
            "validation must reject before any probe executes"
        );
        Ok(())
    }

    // ── Tracking ProbePort (records probed commits) ─────────────────
    struct TrackingProbe {
        /// Maps commit ID string → ObservationClass to return.
        overrides: std::collections::HashMap<String, ObservationClass>,
        default_class: ObservationClass,
        /// Records which commits were actually probed (in order).
        probed: std::cell::RefCell<Vec<String>>,
    }

    impl ProbePort for TrackingProbe {
        fn run(
            &self,
            checkout: &CheckedOutRevision,
            _probe: &ProbeSpec,
        ) -> faultline_types::Result<ProbeObservation> {
            self.probed.borrow_mut().push(checkout.commit.0.clone());

            let class = self
                .overrides
                .get(&checkout.commit.0)
                .copied()
                .unwrap_or(self.default_class);

            Ok(ProbeObservation {
                commit: checkout.commit.clone(),
                class,
                kind: ProbeKind::Test,
                exit_code: Some(match class {
                    ObservationClass::Pass => 0,
                    ObservationClass::Skip => 125,
                    _ => 1,
                }),
                timed_out: false,
                duration_ms: 1,
                stdout: String::new(),
                stderr: String::new(),
                sequence_index: 0,
                signal_number: None,
                probe_command: String::new(),
                working_dir: String::new(),
                flake_signal: None,
            })
        }
    }

    // ── Mock RunStorePort that returns cached observations (resumed run) ─
    struct CachedRunStore {
        cached_observations: Vec<ProbeObservation>,
    }

    impl RunStorePort for CachedRunStore {
        fn prepare_run(&self, _request: &AnalysisRequest) -> faultline_types::Result<RunHandle> {
            Ok(RunHandle {
                id: "resumed-run".to_string(),
                root: PathBuf::from("/tmp/resumed-run"),
                resumed: true,
                schema_version: "0.1.0".into(),
                tool_version: String::new(),
            })
        }

        fn load_observations(
            &self,
            _run: &RunHandle,
        ) -> faultline_types::Result<Vec<ProbeObservation>> {
            Ok(self.cached_observations.clone())
        }

        fn save_observation(
            &self,
            _run: &RunHandle,
            _observation: &ProbeObservation,
        ) -> faultline_types::Result<()> {
            Ok(())
        }

        fn save_report(
            &self,
            _run: &RunHandle,
            _report: &AnalysisReport,
        ) -> faultline_types::Result<()> {
            Ok(())
        }

        fn load_report(&self, _run: &RunHandle) -> faultline_types::Result<Option<AnalysisReport>> {
            Ok(None)
        }

        fn save_probe_logs(
            &self,
            _run: &RunHandle,
            _commit_sha: &str,
            _stdout: &str,
            _stderr: &str,
        ) -> faultline_types::Result<()> {
            Ok(())
        }

        fn clear_observations(&self, _run: &RunHandle) -> faultline_types::Result<()> {
            Ok(())
        }

        fn delete_run(&self, _run: &RunHandle) -> faultline_types::Result<()> {
            Ok(())
        }
    }

    // ── Integration test: cached-resume scenario ─────────────────────
    // Validates: Requirements 4.3, 4.4, 12.7
    //
    // Simulates a resumed run where boundary observations (c0=Pass, c4=Fail)
    // and some intermediate observations are already cached. Verifies that:
    // - Cached commits are NOT re-probed
    // - The localization loop only probes uncached commits
    // - The final outcome is FirstBad with the correct boundary pair
    #[test]
    fn integration_cached_resume_skips_cached_commits() -> TestResult {
        // Sequence: c0, c1, c2, c3, c4 (5 commits)
        let sequence = make_sequence(5);
        let history = MockHistory {
            sequence: sequence.clone(),
        };
        let checkout = MockCheckout;

        // Pre-cached observations: boundaries + c2 (the midpoint)
        let cached_observations = vec![
            ProbeObservation {
                commit: CommitId("c0".into()),
                class: ObservationClass::Pass,
                kind: ProbeKind::Test,
                exit_code: Some(0),
                timed_out: false,
                duration_ms: 10,
                stdout: String::new(),
                stderr: String::new(),
                sequence_index: 0,
                signal_number: None,
                probe_command: String::new(),
                working_dir: String::new(),
                flake_signal: None,
            },
            ProbeObservation {
                commit: CommitId("c4".into()),
                class: ObservationClass::Fail,
                kind: ProbeKind::Test,
                exit_code: Some(1),
                timed_out: false,
                duration_ms: 10,
                stdout: String::new(),
                stderr: String::new(),
                sequence_index: 1,
                signal_number: None,
                probe_command: String::new(),
                working_dir: String::new(),
                flake_signal: None,
            },
            ProbeObservation {
                commit: CommitId("c2".into()),
                class: ObservationClass::Fail,
                kind: ProbeKind::Test,
                exit_code: Some(1),
                timed_out: false,
                duration_ms: 10,
                stdout: String::new(),
                stderr: String::new(),
                sequence_index: 2,
                signal_number: None,
                probe_command: String::new(),
                working_dir: String::new(),
                flake_signal: None,
            },
        ];

        // The probe should return Pass for c1 (so we get FirstBad at c1→c2)
        let mut overrides = std::collections::HashMap::new();
        overrides.insert("c1".into(), ObservationClass::Pass);
        overrides.insert("c3".into(), ObservationClass::Fail);

        let probe = TrackingProbe {
            overrides,
            default_class: ObservationClass::Fail,
            probed: std::cell::RefCell::new(Vec::new()),
        };

        let store = CachedRunStore {
            cached_observations,
        };

        let app = FaultlineApp::new(&history, &checkout, &probe, &store);
        let request = make_request_for_sequence(5, 20);

        let result = app.localize(request)?;

        // Verify cached commits were NOT re-probed
        let probed_commits = probe.probed.borrow();
        assert!(
            !probed_commits.contains(&"c0".to_string()),
            "c0 was cached (Pass) and should not have been re-probed"
        );
        assert!(
            !probed_commits.contains(&"c4".to_string()),
            "c4 was cached (Fail) and should not have been re-probed"
        );
        assert!(
            !probed_commits.contains(&"c2".to_string()),
            "c2 was cached (Fail) and should not have been re-probed"
        );

        // Verify the outcome is FirstBad with last_good=c1, first_bad=c2
        match &result.report.outcome {
            faultline_types::LocalizationOutcome::FirstBad {
                last_good,
                first_bad,
                ..
            } => {
                assert_eq!(last_good.0, "c1", "last_good should be c1");
                assert_eq!(first_bad.0, "c2", "first_bad should be c2");
            }
            other => return Err(format!("expected FirstBad outcome, got: {other:?}").into()),
        }

        // Verify schema_version is set on the report (Task 13.9)
        assert_eq!(
            result.report.schema_version,
            faultline_types::ANALYSIS_REPORT_SCHEMA_VERSION,
            "schema_version should match the current report contract on resumed run"
        );

        // Verify the run handle indicates resumed
        assert!(result.run.resumed, "run should be marked as resumed");

        // Verify sequence indices from cached observations are preserved (Task 13.7)
        let obs_c0 = result
            .report
            .observations
            .iter()
            .find(|o| o.commit.0 == "c0")
            .ok_or("c0 must be in observations")?;
        assert_eq!(
            obs_c0.sequence_index, 0,
            "cached c0 sequence_index must be preserved as 0"
        );
        let obs_c4 = result
            .report
            .observations
            .iter()
            .find(|o| o.commit.0 == "c4")
            .ok_or("c4 must be in observations")?;
        assert_eq!(
            obs_c4.sequence_index, 1,
            "cached c4 sequence_index must be preserved as 1"
        );
        let obs_c2 = result
            .report
            .observations
            .iter()
            .find(|o| o.commit.0 == "c2")
            .ok_or("c2 must be in observations")?;
        assert_eq!(
            obs_c2.sequence_index, 2,
            "cached c2 sequence_index must be preserved as 2"
        );

        // Verify newly probed commits get sequence indices > max cached (2)
        let obs_c1 = result
            .report
            .observations
            .iter()
            .find(|o| o.commit.0 == "c1")
            .ok_or("c1 must be in observations")?;
        assert!(
            obs_c1.sequence_index > 2,
            "newly probed c1 sequence_index ({}) must be > max cached index (2)",
            obs_c1.sequence_index
        );
        Ok(())
    }

    // ── Integration tests: boundary validation with mock ports ──────
    // Validates: Requirements 10.1, 10.2, 10.3, 10.4, 10.5

    #[test]
    fn integration_good_boundary_fail_yields_invalid_boundary() -> TestResult {
        let sequence = make_sequence(5);
        let history = MockHistory {
            sequence: sequence.clone(),
        };
        let checkout = MockCheckout;

        let mut overrides = std::collections::HashMap::new();
        overrides.insert("c0".to_string(), ObservationClass::Fail); // mismatch
        overrides.insert("c4".to_string(), ObservationClass::Fail);

        let probe = ConfigurableMockProbe {
            overrides,
            default_class: ObservationClass::Fail,
        };
        let store = MockRunStore;

        let app = FaultlineApp::new(&history, &checkout, &probe, &store);
        let request = make_request_for_sequence(5, 20);

        match app.localize(request) {
            Err(FaultlineError::InvalidBoundary(msg)) => {
                assert!(
                    msg.contains("known-good"),
                    "error should mention known-good, got: {msg}"
                );
                assert!(
                    msg.contains("Fail") && msg.contains("Pass"),
                    "error should mention expected Pass and actual Fail, got: {msg}"
                );
            }
            other => return Err(format!("expected InvalidBoundary error, got: {other:?}").into()),
        }
        Ok(())
    }

    #[test]
    fn integration_bad_boundary_pass_yields_invalid_boundary() -> TestResult {
        let sequence = make_sequence(5);
        let history = MockHistory {
            sequence: sequence.clone(),
        };
        let checkout = MockCheckout;

        let mut overrides = std::collections::HashMap::new();
        overrides.insert("c0".to_string(), ObservationClass::Pass);
        overrides.insert("c4".to_string(), ObservationClass::Pass); // mismatch

        let probe = ConfigurableMockProbe {
            overrides,
            default_class: ObservationClass::Pass,
        };
        let store = MockRunStore;

        let app = FaultlineApp::new(&history, &checkout, &probe, &store);
        let request = make_request_for_sequence(5, 20);

        match app.localize(request) {
            Err(FaultlineError::InvalidBoundary(msg)) => {
                assert!(
                    msg.contains("known-bad"),
                    "error should mention known-bad, got: {msg}"
                );
                assert!(
                    msg.contains("Pass") && msg.contains("Fail"),
                    "error should mention expected Fail and actual Pass, got: {msg}"
                );
            }
            other => return Err(format!("expected InvalidBoundary error, got: {other:?}").into()),
        }
        Ok(())
    }

    // Validates: Requirement 10.5
    //
    // Pre-caches boundary observations (c0=Pass, c{n-1}=Fail) via CachedRunStore.
    // Uses TrackingProbe to verify that boundaries are NOT re-probed when cached.
    // The localization should complete successfully using the cached boundary data.
    #[test]
    fn integration_cached_boundary_observations_reused_no_reprobe() -> TestResult {
        // Sequence: c0, c1, c2, c3, c4 (5 commits)
        let sequence = make_sequence(5);
        let history = MockHistory {
            sequence: sequence.clone(),
        };
        let checkout = MockCheckout;

        // Pre-cache ONLY the boundary observations
        let cached_observations = vec![
            ProbeObservation {
                commit: CommitId("c0".into()),
                class: ObservationClass::Pass,
                kind: ProbeKind::Test,
                exit_code: Some(0),
                timed_out: false,
                duration_ms: 10,
                stdout: String::new(),
                stderr: String::new(),
                sequence_index: 0,
                signal_number: None,
                probe_command: String::new(),
                working_dir: String::new(),
                flake_signal: None,
            },
            ProbeObservation {
                commit: CommitId("c4".into()),
                class: ObservationClass::Fail,
                kind: ProbeKind::Test,
                exit_code: Some(1),
                timed_out: false,
                duration_ms: 10,
                stdout: String::new(),
                stderr: String::new(),
                sequence_index: 1,
                signal_number: None,
                probe_command: String::new(),
                working_dir: String::new(),
                flake_signal: None,
            },
        ];

        // Interior commits: c1=Pass, c2=Fail → FirstBad at c1→c2
        let mut overrides = std::collections::HashMap::new();
        overrides.insert("c1".into(), ObservationClass::Pass);
        overrides.insert("c2".into(), ObservationClass::Fail);
        overrides.insert("c3".into(), ObservationClass::Fail);

        let probe = TrackingProbe {
            overrides,
            default_class: ObservationClass::Fail,
            probed: std::cell::RefCell::new(Vec::new()),
        };

        let store = CachedRunStore {
            cached_observations,
        };

        let app = FaultlineApp::new(&history, &checkout, &probe, &store);
        let request = make_request_for_sequence(5, 20);

        let result = app.localize(request)?;

        // Verify boundary commits were NOT re-probed
        let probed_commits = probe.probed.borrow();
        assert!(
            !probed_commits.contains(&"c0".to_string()),
            "c0 was cached (Pass boundary) and should not have been re-probed"
        );
        assert!(
            !probed_commits.contains(&"c4".to_string()),
            "c4 was cached (Fail boundary) and should not have been re-probed"
        );

        // Verify interior commits WERE probed (they were not cached)
        assert!(
            probed_commits.contains(&"c2".to_string()),
            "c2 was not cached and should have been probed"
        );

        // Verify localization completed successfully with correct outcome
        match &result.report.outcome {
            faultline_types::LocalizationOutcome::FirstBad {
                last_good,
                first_bad,
                ..
            } => {
                assert_eq!(last_good.0, "c1", "last_good should be c1");
                assert_eq!(first_bad.0, "c2", "first_bad should be c2");
            }
            other => return Err(format!("expected FirstBad outcome, got: {other:?}").into()),
        }

        // Verify schema_version is set on the report (Task 13.9)
        assert_eq!(
            result.report.schema_version,
            faultline_types::ANALYSIS_REPORT_SCHEMA_VERSION,
            "schema_version should match the current report contract"
        );
        Ok(())
    }

    // Feature: v01-release-train, Property 9: Probe Count Respects Max Probes
    // **Validates: Requirements 3.8**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_probe_count_respects_max_probes(max_probes in 1usize..=10) {
            let num_commits = 20;
            let sequence = make_sequence(num_commits);
            let history = MockHistory { sequence: sequence.clone() };
            let checkout = MockCheckout;
            let probe = MockProbe {
                call_count: Cell::new(0),
            };
            let store = MockRunStore;

            let app = FaultlineApp::new(&history, &checkout, &probe, &store);
            let request = make_request(max_probes);

            let _result = app.localize(request);

            let total_probes = probe.call_count.get();
            // The +2 accounts for the two boundary validation probes
            // (good boundary + bad boundary) which are separate from the
            // narrowing loop's max_probes budget.
            prop_assert!(
                total_probes <= max_probes + 2,
                "total probe executions ({}) exceeded max_probes ({}) + 2 boundary probes = {}",
                total_probes,
                max_probes,
                max_probes + 2,
            );
        }
    }

    // Feature: v01-release-train, Property 20: Boundary Validation Rejects Mismatched Classes
    // **Validates: Requirements 10.1, 10.2, 10.3, 10.4**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_good_boundary_fail_yields_invalid_boundary(n in 3usize..=20) {
            // Good boundary (c0) returns Fail instead of Pass → InvalidBoundary
            let sequence = make_sequence(n);
            let history = MockHistory { sequence };
            let checkout = MockCheckout;

            let mut overrides = std::collections::HashMap::new();
            // Good boundary returns Fail (mismatch)
            overrides.insert("c0".to_string(), ObservationClass::Fail);
            // Bad boundary returns Fail (correct)
            overrides.insert(format!("c{}", n - 1), ObservationClass::Fail);

            let probe = ConfigurableMockProbe {
                overrides,
                default_class: ObservationClass::Fail,
            };
            let store = MockRunStore;

            let app = FaultlineApp::new(&history, &checkout, &probe, &store);
            let request = make_request_for_sequence(n, 10);

            let result = app.localize(request);
            match result {
                Err(FaultlineError::InvalidBoundary(msg)) => {
                    prop_assert!(
                        msg.contains("known-good"),
                        "error message should mention known-good boundary, got: {}", msg
                    );
                    prop_assert!(
                        msg.contains("Fail") && msg.contains("Pass"),
                        "error message should mention expected (Pass) and actual (Fail) classes, got: {}", msg
                    );
                }
                other => {
                    prop_assert!(false, "expected InvalidBoundary error, got: {:?}", other);
                }
            }
        }

        #[test]
        fn prop_bad_boundary_pass_yields_invalid_boundary(n in 3usize..=20) {
            // Bad boundary (c{n-1}) returns Pass instead of Fail → InvalidBoundary
            let sequence = make_sequence(n);
            let history = MockHistory { sequence };
            let checkout = MockCheckout;

            let mut overrides = std::collections::HashMap::new();
            // Good boundary returns Pass (correct)
            overrides.insert("c0".to_string(), ObservationClass::Pass);
            // Bad boundary returns Pass (mismatch)
            overrides.insert(format!("c{}", n - 1), ObservationClass::Pass);

            let probe = ConfigurableMockProbe {
                overrides,
                default_class: ObservationClass::Pass,
            };
            let store = MockRunStore;

            let app = FaultlineApp::new(&history, &checkout, &probe, &store);
            let request = make_request_for_sequence(n, 10);

            let result = app.localize(request);
            match result {
                Err(FaultlineError::InvalidBoundary(msg)) => {
                    prop_assert!(
                        msg.contains("known-bad"),
                        "error message should mention known-bad boundary, got: {}", msg
                    );
                    prop_assert!(
                        msg.contains("Pass") && msg.contains("Fail"),
                        "error message should mention expected (Fail) and actual (Pass) classes, got: {}", msg
                    );
                }
                other => {
                    prop_assert!(false, "expected InvalidBoundary error, got: {:?}", other);
                }
            }
        }
    }

    // ── Integration test: full localization loop with mock ports ─────
    // Validates: Requirements 3.1, 3.2, 3.8, 3.9
    //
    // Sets up 10 commits (c0–c9) with a known transition at c5:
    //   c0–c4 = Pass, c5–c9 = Fail
    // Wires FaultlineApp with mock ports (fresh run, no cache).
    // Verifies:
    //   1. FirstBad outcome with last_good=c4, first_bad=c5
    //   2. Report contains all expected fields
    //   3. Observation count is reasonable (≤ log2(10) + 2 boundary probes)
    #[test]
    fn integration_full_localization_loop_with_mock_ports() -> TestResult {
        let n = 10;
        let sequence = make_sequence(n);
        let history = MockHistory {
            sequence: sequence.clone(),
        };
        let checkout = MockCheckout;

        // c0–c4 = Pass, c5–c9 = Fail
        let mut overrides = std::collections::HashMap::new();
        for i in 0..5 {
            overrides.insert(format!("c{i}"), ObservationClass::Pass);
        }
        for i in 5..10 {
            overrides.insert(format!("c{i}"), ObservationClass::Fail);
        }

        let probe = TrackingProbe {
            overrides,
            default_class: ObservationClass::Fail,
            probed: std::cell::RefCell::new(Vec::new()),
        };
        let store = MockRunStore;

        let app = FaultlineApp::new(&history, &checkout, &probe, &store);
        let request = make_request_for_sequence(n, 30);

        let result = app.localize(request)?;
        let report = &result.report;

        // 1. Verify FirstBad outcome with correct boundary pair
        match &report.outcome {
            faultline_types::LocalizationOutcome::FirstBad {
                last_good,
                first_bad,
                confidence,
                ..
            } => {
                assert_eq!(last_good.0, "c4", "last_good should be c4");
                assert_eq!(first_bad.0, "c5", "first_bad should be c5");
                // Req 3.9: both boundaries backed by direct observations
                let has_pass = report
                    .observations
                    .iter()
                    .any(|o| o.commit.0 == "c4" && o.class == ObservationClass::Pass);
                let has_fail = report
                    .observations
                    .iter()
                    .any(|o| o.commit.0 == "c5" && o.class == ObservationClass::Fail);
                assert!(has_pass, "last_good c4 must have a direct Pass observation");
                assert!(has_fail, "first_bad c5 must have a direct Fail observation");
                assert!(
                    confidence.score > 0,
                    "confidence score should be positive for FirstBad"
                );
            }
            other => return Err(format!("expected FirstBad outcome, got: {other:?}").into()),
        }

        // 2. Verify report contains all expected fields
        assert_eq!(report.run_id, "mock-run", "run_id should match mock");
        assert!(
            report.created_at_epoch_seconds > 0,
            "created_at should be set"
        );
        assert_eq!(
            report.schema_version,
            faultline_types::ANALYSIS_REPORT_SCHEMA_VERSION,
            "schema_version should match the current report contract"
        );
        assert_eq!(
            report.sequence.revisions.len(),
            n,
            "sequence should have {n} commits"
        );
        assert!(
            !report.observations.is_empty(),
            "observations should not be empty"
        );

        // 3. Verify observation count is reasonable: ≤ log2(n) + 2 boundary probes
        //    For n=10: log2(10) ≈ 3.32, ceil → 4, plus 2 boundary = 6
        //    We allow a small margin: log2(n) + 2 boundary probes + 1 extra
        let max_expected = (n as f64).log2().ceil() as usize + 2 + 1;
        let probed_commits = probe.probed.borrow();
        assert!(
            probed_commits.len() <= max_expected,
            "probe count ({}) should be ≤ log2({n}) + 2 + 1 = {max_expected}",
            probed_commits.len(),
        );

        // Also verify total observations in the report are reasonable
        assert!(
            report.observations.len() <= max_expected,
            "observation count ({}) should be ≤ {max_expected}",
            report.observations.len(),
        );
        Ok(())
    }

    // ── Flake retry loop tests ──────────────────────────────────────

    /// Mock probe that returns different classes on successive calls for the same commit.
    /// Used to test flake retry logic.
    struct FlakyProbe {
        /// Maps commit ID → list of classes to return on successive calls.
        /// Each call pops from the front.
        schedule: std::cell::RefCell<std::collections::HashMap<String, Vec<ObservationClass>>>,
        /// Default class when schedule is exhausted or commit not in schedule.
        default_class: ObservationClass,
        /// Tracks total probe invocations.
        call_count: Cell<usize>,
    }

    impl ProbePort for FlakyProbe {
        fn run(
            &self,
            checkout: &CheckedOutRevision,
            _probe: &ProbeSpec,
        ) -> faultline_types::Result<ProbeObservation> {
            self.call_count.set(self.call_count.get() + 1);

            let class = {
                let mut schedule = self.schedule.borrow_mut();
                if let Some(classes) = schedule.get_mut(&checkout.commit.0) {
                    if !classes.is_empty() {
                        classes.remove(0)
                    } else {
                        self.default_class
                    }
                } else {
                    self.default_class
                }
            };

            Ok(ProbeObservation {
                commit: checkout.commit.clone(),
                class,
                kind: ProbeKind::Test,
                exit_code: Some(match class {
                    ObservationClass::Pass => 0,
                    ObservationClass::Skip => 125,
                    _ => 1,
                }),
                timed_out: false,
                duration_ms: 1,
                stdout: String::new(),
                stderr: String::new(),
                sequence_index: 0,
                signal_number: None,
                probe_command: String::new(),
                working_dir: String::new(),
                flake_signal: None,
            })
        }
    }

    fn make_request_with_flake_policy(
        n: usize,
        max_probes: usize,
        retries: u32,
        stability_threshold: f64,
    ) -> AnalysisRequest {
        AnalysisRequest {
            repo_root: PathBuf::from("/tmp/repo"),
            good: RevisionSpec("c0".into()),
            bad: RevisionSpec(format!("c{}", n - 1)),
            history_mode: HistoryMode::AncestryPath,
            probe: ProbeSpec::Shell {
                kind: ProbeKind::Test,
                shell: ShellKind::Default,
                script: "true".into(),
                env: vec![],
                timeout_seconds: 60,
            },
            policy: SearchPolicy {
                max_probes,
                flake_policy: FlakePolicy {
                    retries,
                    stability_threshold,
                },
                monotonicity: Default::default(),
            },
        }
    }

    // Validates: Requirements 3.1, 3.4, 3.5
    // When retries > 0, each observation should have a FlakeSignal attached.
    #[test]
    fn integration_flake_retries_attach_flake_signal() -> TestResult {
        let n = 5;
        let sequence = make_sequence(n);
        let history = MockHistory {
            sequence: sequence.clone(),
        };
        let checkout = MockCheckout;

        // All probes return consistent results: c0=Pass, rest=Fail
        let mut schedule = std::collections::HashMap::new();
        // 3 attempts each (1 + 2 retries)
        schedule.insert("c0".into(), vec![ObservationClass::Pass; 3]);
        schedule.insert("c1".into(), vec![ObservationClass::Pass; 3]);
        schedule.insert("c2".into(), vec![ObservationClass::Fail; 3]);
        schedule.insert("c3".into(), vec![ObservationClass::Fail; 3]);
        schedule.insert("c4".into(), vec![ObservationClass::Fail; 3]);

        let probe = FlakyProbe {
            schedule: std::cell::RefCell::new(schedule),
            default_class: ObservationClass::Fail,
            call_count: Cell::new(0),
        };
        let store = MockRunStore;

        let app = FaultlineApp::new(&history, &checkout, &probe, &store);
        let request = make_request_with_flake_policy(n, 20, 2, 1.0);

        let result = app.localize(request)?;

        // All observations should have flake_signal attached (boundaries + interior)
        for obs in &result.report.observations {
            assert!(
                obs.flake_signal.is_some(),
                "observation for {} should have flake_signal when retries > 0",
                obs.commit.0
            );
            let signal = obs
                .flake_signal
                .as_ref()
                .ok_or("retried observation must have a flake signal")?;
            assert_eq!(
                signal.total_runs, 3,
                "total_runs should be 3 (1 + 2 retries) for {}",
                obs.commit.0
            );
            assert!(
                signal.is_stable,
                "all-consistent results should be stable for {}",
                obs.commit.0
            );
        }
        Ok(())
    }

    // Validates: Requirements 3.6
    // When retries == 0 (default), no FlakeSignal should be attached.
    #[test]
    fn integration_default_retries_no_flake_signal() -> TestResult {
        let n = 5;
        let sequence = make_sequence(n);
        let history = MockHistory {
            sequence: sequence.clone(),
        };
        let checkout = MockCheckout;

        let mut overrides = std::collections::HashMap::new();
        overrides.insert("c0".into(), ObservationClass::Pass);
        overrides.insert("c1".into(), ObservationClass::Pass);
        overrides.insert("c2".into(), ObservationClass::Fail);
        overrides.insert("c3".into(), ObservationClass::Fail);
        overrides.insert("c4".into(), ObservationClass::Fail);

        let probe = ConfigurableMockProbe {
            overrides,
            default_class: ObservationClass::Fail,
        };
        let store = MockRunStore;

        let app = FaultlineApp::new(&history, &checkout, &probe, &store);
        // retries=0 (default)
        let request = make_request_for_sequence(n, 20);

        let result = app.localize(request)?;

        // No observation should have flake_signal
        for obs in &result.report.observations {
            assert!(
                obs.flake_signal.is_none(),
                "observation for {} should NOT have flake_signal when retries == 0",
                obs.commit.0
            );
        }
        Ok(())
    }

    // Validates: Requirements 3.1, 3.4
    // When a commit is flaky (mixed results), majority vote determines the class
    // and FlakeSignal.is_stable should be false when below threshold.
    #[test]
    fn integration_flaky_commit_majority_vote() -> TestResult {
        let n = 5;
        let sequence = make_sequence(n);
        let history = MockHistory {
            sequence: sequence.clone(),
        };
        let checkout = MockCheckout;

        // c2 is flaky: 2 Fail, 1 Pass out of 3 attempts
        let mut schedule = std::collections::HashMap::new();
        schedule.insert("c0".into(), vec![ObservationClass::Pass; 3]);
        schedule.insert("c1".into(), vec![ObservationClass::Pass; 3]);
        schedule.insert(
            "c2".into(),
            vec![
                ObservationClass::Fail,
                ObservationClass::Pass,
                ObservationClass::Fail,
            ],
        );
        schedule.insert("c3".into(), vec![ObservationClass::Fail; 3]);
        schedule.insert("c4".into(), vec![ObservationClass::Fail; 3]);

        let probe = FlakyProbe {
            schedule: std::cell::RefCell::new(schedule),
            default_class: ObservationClass::Fail,
            call_count: Cell::new(0),
        };
        let store = MockRunStore;

        let app = FaultlineApp::new(&history, &checkout, &probe, &store);
        // retries=2, stability_threshold=1.0 (requires unanimity)
        let request = make_request_with_flake_policy(n, 20, 2, 1.0);

        let result = app.localize(request)?;

        // Find the observation for c2
        let obs_c2 = result
            .report
            .observations
            .iter()
            .find(|o| o.commit.0 == "c2")
            .ok_or("c2 must be in observations")?;

        // Majority vote: 2 Fail vs 1 Pass → Fail
        assert_eq!(
            obs_c2.class,
            ObservationClass::Fail,
            "c2 majority should be Fail (2 Fail vs 1 Pass)"
        );

        let signal = obs_c2
            .flake_signal
            .as_ref()
            .ok_or("c2 should have flake_signal")?;
        assert_eq!(signal.total_runs, 3);
        assert_eq!(signal.fail_count, 2);
        assert_eq!(signal.pass_count, 1);
        // With stability_threshold=1.0, 2/3 < 1.0 → not stable
        assert!(
            !signal.is_stable,
            "c2 should be unstable (2/3 < 1.0 threshold)"
        );
        Ok(())
    }

    /// The run directory is keyed by revision text, so a moved ref resumes a
    /// cache holding commits that are no longer in the range.
    #[test]
    fn cached_observations_outside_the_current_range_are_ignored() -> TestResult {
        let history = MockHistory {
            sequence: make_sequence(5),
        };
        let probe = TrackingProbe {
            overrides: std::collections::HashMap::from([
                ("c0".into(), ObservationClass::Pass),
                ("c1".into(), ObservationClass::Pass),
            ]),
            default_class: ObservationClass::Fail,
            probed: std::cell::RefCell::new(Vec::new()),
        };
        let store = CachedRunStore {
            cached_observations: vec![
                observation("old-good", ObservationClass::Pass, 0),
                observation("c2", ObservationClass::Fail, 1),
                observation("old-bad", ObservationClass::Fail, 7),
            ],
        };
        let app = FaultlineApp::new(&history, &MockCheckout, &probe, &store);

        let report = app.localize(make_request_for_sequence(5, 20))?.report;

        assert_eq!(
            report
                .outcome
                .boundary_pair()
                .map(|(good, bad)| (good.0.as_str(), bad.0.as_str())),
            Some(("c1", "c2"))
        );
        assert!(
            !probe.probed.borrow().contains(&"c2".to_string()),
            "a cached commit still in range must be reused"
        );
        assert!(
            report
                .observations
                .iter()
                .all(|obs| report.sequence.revisions.contains(&obs.commit)),
            "the report must only cite commits in its own sequence"
        );
        assert!(
            report
                .observations
                .iter()
                .all(|obs| obs.commit.0 == "c2" || obs.sequence_index > 7),
            "new indices must not collide with entries that stay in the store"
        );
        Ok(())
    }

    /// c0-c9 pass, c10-c11 fail, c12-c15 pass, c16-c19 fail. The first tail
    /// sample (c15) passes, which leaves c16-c18 unobserved below c19.
    #[test]
    fn sampled_contradiction_narrows_to_a_window_that_survives_a_warm_rerun() -> TestResult {
        let history = MockHistory {
            sequence: make_sequence(20),
        };
        let probe = TrackingProbe {
            overrides: (0..=9)
                .chain(12..=15)
                .map(|i| (format!("c{i}"), ObservationClass::Pass))
                .collect(),
            default_class: ObservationClass::Fail,
            probed: std::cell::RefCell::new(Vec::new()),
        };
        let mut request = make_request_for_sequence(20, 64);
        request.policy.monotonicity = faultline_types::MonotonicityCheck::Sample(8);

        let cold = FaultlineApp::new(&history, &MockCheckout, &probe, &MockRunStore)
            .localize(request.clone())?
            .report;
        match &cold.outcome {
            faultline_types::LocalizationOutcome::SuspectWindow {
                lower_bound_exclusive,
                upper_bound_inclusive,
                reasons,
                ..
            } => {
                assert_eq!(lower_bound_exclusive.0, "c15");
                assert_eq!(upper_bound_inclusive.0, "c16");
                assert!(
                    reasons.contains(&faultline_codes::AmbiguityReason::NonMonotonicEvidence),
                    "got: {reasons:?}"
                );
            }
            other => return Err(format!("expected SuspectWindow, got: {other:?}").into()),
        }

        probe.probed.borrow_mut().clear();
        let store = CachedRunStore {
            cached_observations: cold.observations.clone(),
        };
        let warm = FaultlineApp::new(&history, &MockCheckout, &probe, &store)
            .localize(request)?
            .report;
        assert_eq!(warm.outcome, cold.outcome);
        assert_eq!(
            *probe.probed.borrow(),
            Vec::<String>::new(),
            "a known contradiction needs no further tail samples"
        );
        Ok(())
    }

    #[test]
    fn rejected_boundary_reports_how_the_probe_ended_and_cache_reuse() -> TestResult {
        let history = MockHistory {
            sequence: make_sequence(5),
        };
        let probe = ConfigurableMockProbe {
            overrides: std::collections::HashMap::new(),
            default_class: ObservationClass::Fail,
        };
        let localize = |store: &dyn RunStorePort| match FaultlineApp::new(
            &history,
            &MockCheckout,
            &probe,
            store,
        )
        .localize(make_request_for_sequence(5, 20))
        {
            Err(FaultlineError::InvalidBoundary(message)) => Ok(message),
            other => Err(format!("expected InvalidBoundary, got: {other:?}")),
        };

        let first = localize(&MockRunStore)?;
        assert!(first.contains("exit code 1"), "got: {first}");
        assert!(!first.contains("cached"), "got: {first}");

        let mut timed_out = observation("c0", ObservationClass::Indeterminate, 0);
        timed_out.timed_out = true;
        timed_out.exit_code = None;
        let cached = localize(&CachedRunStore {
            cached_observations: vec![timed_out],
        })?;
        for expected in ["timed out", "cached result", "resumed-run", "--force"] {
            assert!(
                cached.contains(expected),
                "missing {expected:?}, got: {cached}"
            );
        }
        assert!(
            !cached.contains("Indeterminate output"),
            "captured output must stay out of the message, got: {cached}"
        );
        Ok(())
    }

    /// History with one changed path and configurable owner and root lookups.
    struct OwnerHistory {
        codeowners: std::collections::HashMap<String, Option<String>>,
        root: Option<PathBuf>,
    }

    impl HistoryPort for OwnerHistory {
        fn linearize(
            &self,
            _good: &RevisionSpec,
            _bad: &RevisionSpec,
            _mode: HistoryMode,
        ) -> faultline_types::Result<RevisionSequence> {
            Ok(make_sequence(2))
        }

        fn changed_paths(
            &self,
            _from: &CommitId,
            _to: &CommitId,
        ) -> faultline_types::Result<Vec<PathChange>> {
            Ok(vec![PathChange {
                status: faultline_types::ChangeStatus::Modified,
                path: "src/lib.rs".into(),
            }])
        }

        fn codeowners_for_paths(
            &self,
            _paths: &[String],
        ) -> faultline_types::Result<std::collections::HashMap<String, Option<String>>> {
            Ok(self.codeowners.clone())
        }

        fn blame_frequency(
            &self,
            paths: &[String],
        ) -> faultline_types::Result<std::collections::HashMap<String, Option<String>>> {
            Ok(paths
                .iter()
                .map(|path| (path.clone(), Some("Blame Author".to_string())))
                .collect())
        }

        fn resolved_repo_root(&self) -> Option<PathBuf> {
            self.root.clone()
        }
    }

    #[test]
    fn owner_hints_use_blame_only_without_codeowners() -> TestResult {
        let path = "src/lib.rs".to_string();
        let cases = [
            // Empty map: the repository has no CODEOWNERS file.
            (std::collections::HashMap::new(), Some("Blame Author")),
            // A CODEOWNERS file that leaves the path unmatched is an answer.
            (
                std::collections::HashMap::from([(path.clone(), None)]),
                None,
            ),
            (
                std::collections::HashMap::from([(path, Some("@team".to_string()))]),
                Some("@team"),
            ),
        ];
        for (codeowners, expected) in cases {
            let history = OwnerHistory {
                codeowners,
                root: None,
            };
            let probe = MockProbe {
                call_count: Cell::new(0),
            };
            let report = FaultlineApp::new(&history, &MockCheckout, &probe, &MockRunStore)
                .localize(make_request_for_sequence(2, 20))?
                .report;
            let hints: Vec<_> = report
                .suspect_surface
                .iter()
                .map(|entry| entry.owner_hint.as_deref())
                .collect();
            assert_eq!(hints, [expected]);
        }
        Ok(())
    }

    #[test]
    fn capsules_record_the_resolved_repository_root() -> TestResult {
        for (root, expected) in [
            (Some(PathBuf::from("/work/repo")), "/work/repo"),
            (None, "."),
        ] {
            let history = OwnerHistory {
                codeowners: std::collections::HashMap::new(),
                root,
            };
            let probe = MockProbe {
                call_count: Cell::new(0),
            };
            let mut request = make_request_for_sequence(2, 20);
            request.repo_root = PathBuf::from(".");
            let report = FaultlineApp::new(&history, &MockCheckout, &probe, &MockRunStore)
                .localize(request)?
                .report;

            assert_eq!(report.reproduction_capsules.len(), 2);
            assert!(
                report
                    .reproduction_capsules
                    .iter()
                    .all(|capsule| capsule.working_dir == expected),
                "expected {expected}, got: {:?}",
                report.reproduction_capsules
            );
            assert_eq!(
                report.request.repo_root,
                PathBuf::from("."),
                "the request is the run fingerprint and must not change"
            );
        }
        Ok(())
    }

    #[test]
    fn reserve_sequence_index_refuses_to_wrap() {
        let mut next = 41u64;
        assert_eq!(reserve_sequence_index(&mut next).ok(), Some(41));
        assert_eq!(next, 42);

        // At the last representable index the cursor cannot advance; the
        // allocator must fail before a probe runs, not wrap to zero and let
        // the next observation sort ahead of cached ones.
        let mut exhausted = u64::MAX;
        assert!(matches!(
            reserve_sequence_index(&mut exhausted),
            Err(FaultlineError::Domain(_))
        ));
        assert_eq!(exhausted, u64::MAX);
    }
}
