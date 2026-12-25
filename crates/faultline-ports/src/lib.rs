use std::collections::HashMap;
use std::path::PathBuf;

use faultline_types::{
    AnalysisReport, AnalysisRequest, CheckedOutRevision, CommitId, FaultlineError, HistoryMode,
    IntegrationStrategy, PathChange, ProbeObservation, ProbeSpec, QueueEntry, Result,
    RevisionSequence, RevisionSpec, RunHandle,
};

/// Variables that bind Git to one particular repository, as listed by
/// `git rev-parse --local-env-vars`. A commit hook, for example, exports them
/// for its own repository, and an inherited `GIT_INDEX_FILE` would make a
/// scratch checkout overwrite the user's index. `GIT_CONFIG_PARAMETERS` and
/// `GIT_CONFIG_COUNT` stay inherited, as Git does for submodules: they carry
/// settings such as credentials and `safe.directory`, not a location.
/// The adapters also set `GIT_NO_REPLACE_OBJECTS=1` so a local replacement
/// cannot change which tree a recorded object ID denotes.
pub const REPOSITORY_GIT_VARIABLES: [&str; 12] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

pub trait HistoryPort {
    fn linearize(
        &self,
        good: &RevisionSpec,
        bad: &RevisionSpec,
        mode: HistoryMode,
    ) -> Result<RevisionSequence>;

    fn changed_paths(&self, from: &CommitId, to: &CommitId) -> Result<Vec<PathChange>>;

    /// Parse CODEOWNERS and return owner for each path. Returns empty map if no CODEOWNERS.
    fn codeowners_for_paths(&self, paths: &[String]) -> Result<HashMap<String, Option<String>>>;

    /// Derive owner from git-blame frequency (most-frequent committer in last 90 days).
    fn blame_frequency(&self, paths: &[String]) -> Result<HashMap<String, Option<String>>>;

    /// Absolute top level of the repository whose revisions are probed, when
    /// the adapter has resolved one. The caller's `repo_root` may be relative
    /// or name a subdirectory, while probes run at the repository top level.
    fn resolved_repo_root(&self) -> Option<PathBuf> {
        None
    }
}

pub trait CheckoutPort {
    fn checkout_revision(&self, commit: &CommitId) -> Result<CheckedOutRevision>;
    fn cleanup_checkout(&self, checkout: &CheckedOutRevision) -> Result<()>;
}

pub trait ProbePort {
    fn run(&self, checkout: &CheckedOutRevision, probe: &ProbeSpec) -> Result<ProbeObservation>;
}

/// Materialize cumulative synthetic states for an ordered subset of queue
/// entries without mutating the caller's checked-out branch.
///
/// The returned commits are in entry order: each commit represents the
/// baseline plus the entries up to and including that index, and its
/// first-parent chain adds exactly one entry per step. Materialization must
/// be deterministic for the same baseline, entry order, and heads so
/// observations can be reused safely by content identity.
pub trait QueueIntegrationPort {
    fn integrate(&self, base: &CommitId, entries: &[QueueEntry]) -> Result<Vec<CommitId>>;

    /// Materialize cumulative states using an explicit integration strategy.
    /// Adapters that only implement the legacy squash-style method can rely on
    /// this default; the controller records the declared strategy separately.
    fn integrate_with_strategy(
        &self,
        base: &CommitId,
        entries: &[QueueEntry],
        strategy: IntegrationStrategy,
    ) -> Result<Vec<CommitId>> {
        let _ = strategy;
        self.integrate(base, entries)
    }

    /// Resolve the Git tree identity for a commit, when the adapter can.
    fn tree_id(&self, _commit: &CommitId) -> Result<CommitId> {
        Err(FaultlineError::Integration(
            "adapter cannot resolve tree identity for commits".into(),
        ))
    }
}

pub trait RunStorePort {
    fn prepare_run(&self, request: &AnalysisRequest) -> Result<RunHandle>;
    fn load_observations(&self, run: &RunHandle) -> Result<Vec<ProbeObservation>>;
    fn save_observation(&self, run: &RunHandle, observation: &ProbeObservation) -> Result<()>;
    fn save_report(&self, run: &RunHandle, report: &AnalysisReport) -> Result<()>;
    fn load_report(&self, run: &RunHandle) -> Result<Option<AnalysisReport>>;
    /// Persist full probe stdout/stderr to per-commit log files.
    /// Called by the app layer when truncated output is detected.
    fn save_probe_logs(
        &self,
        run: &RunHandle,
        commit_sha: &str,
        stdout: &str,
        stderr: &str,
    ) -> Result<()>;
    /// Clear all cached observations for a run (used by --force).
    fn clear_observations(&self, run: &RunHandle) -> Result<()>;
    /// Delete the entire run directory (used by --fresh).
    fn delete_run(&self, run: &RunHandle) -> Result<()>;
}
