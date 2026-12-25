use faultline_ports::RunStorePort;
use faultline_types::{
    AnalysisReport, AnalysisRequest, FaultlineError, ProbeObservation, Result, RunHandle, RunLease,
};
use std::collections::HashMap;
use std::fs::{self, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Use a unique file on the same volume, including for simultaneous writers.
/// Failed writes or replacements drop only their own temporary file.
fn atomic_write(target: &Path, content: &[u8]) -> std::io::Result<()> {
    let parent = target.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing output directory")
    })?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(content)?;
    tmp.persist(target).map_err(|err| err.error)?;
    Ok(())
}

/// Publish complete ignore rules. A failed write can leave only a temporary
/// file, and a concurrent creator or an operator's own file always wins.
fn ensure_ignore_file(root: &Path) -> Result<()> {
    let path = root.join(".gitignore");
    if !path.try_exists()? {
        let mut temp = tempfile::NamedTempFile::new_in(root)?;
        let fingerprint = "[0-9a-f]".repeat(16);
        writeln!(temp, "/.gitignore\n/{fingerprint}/\n/{fingerprint}.lock")?;
        match temp.persist_noclobber(&path) {
            Ok(_) => return Ok(()),
            Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.error.into()),
        }
    }
    if !fs::symlink_metadata(&path)?.is_file() {
        return Err(FaultlineError::Store(format!(
            "expected a regular ignore file at {}",
            path.display()
        )));
    }
    Ok(())
}

/// An exclusive operating-system lock on one run.
///
/// The operating system drops the lock when the owning process ends, however
/// it ends, so a lock can never be stale and PID liveness is never consulted.
#[derive(Debug)]
struct RunLock {
    file: same_file::Handle,
    lease: Option<RunLease>,
}

impl RunLock {
    /// A replacement directory can have exactly the same canonical path,
    /// yet use a different lock. Compare the live handle with the entry.
    fn require_current(&self, path: &Path) -> Result<()> {
        if !fs::symlink_metadata(path)?.is_file()
            || self.file != same_file::Handle::from_path(path)?
        {
            return Err(FaultlineError::Store(format!(
                "run lock was replaced at {}",
                path.display()
            )));
        }
        Ok(())
    }
}

impl Drop for RunLock {
    fn drop(&mut self) {
        // Closing the file is not enough on Unix while a child process that is
        // between fork and exec still shares the descriptor, so unlock first.
        let _unlocked = self.file.as_file().unlock();
    }
}

/// Filesystem run store rooted at one directory.
///
/// A run prepared by a store (or any of its clones) stays locked against every
/// other store and process until [`RunStorePort::save_report`] succeeds or the
/// last clone is dropped. Only the most recently prepared handle and its
/// clones may write. The operating-system lock covers one machine.
#[derive(Debug, Clone)]
pub struct FileRunStore {
    root: PathBuf,
    /// Locks held by this store, keyed by run id.
    locks: Arc<Mutex<HeldRuns>>,
}

type HeldRuns = HashMap<String, RunLock>;

fn require_directory(path: &Path) -> Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(FaultlineError::Store(format!(
            "expected a real directory at {}",
            path.display()
        )));
    }
    Ok(())
}

impl FileRunStore {
    /// Open the store at `root`, creating the directory if needed.
    ///
    /// Stored evidence is unredacted and `root` usually lies inside the
    /// analysed repository, so the store adds a `.gitignore` that ignores
    /// only run directories, sibling lock files and the generated ignore
    /// file itself. An existing file is kept as is.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = std::path::absolute(root.into())?;
        fs::create_dir_all(&root)?;
        require_directory(&root)?;
        // Pin aliases once, before opening any files, including when an
        // ancestor of the configured path is a symlink.
        let root = root.canonicalize()?;
        ensure_ignore_file(&root)?;
        Ok(Self {
            root,
            locks: Arc::default(),
        })
    }

    fn require_root(&self) -> Result<()> {
        require_directory(&self.root)?;
        if self.root.canonicalize()? != self.root {
            return Err(FaultlineError::Store("run store location changed".into()));
        }
        Ok(())
    }

    /// Lock the run for this store, or report who holds it. Preparing a run
    /// that this store already holds succeeds.
    ///
    fn lock_path(&self, run: &RunHandle) -> PathBuf {
        self.root.join(format!("{}.lock", run.id))
    }

    /// The locked file sits beside the run directory and is never deleted:
    /// `delete_run` must not drop the lock, and unlinking a locked file would
    /// let another process lock a new file of the same name. The owner's PID
    /// goes in a separate file because Windows denies reads of a locked one.
    fn acquire_lock(&self, run: &RunHandle, locks: &mut HeldRuns) -> Result<bool> {
        self.require_root()?;
        let path = self.lock_path(run);
        if let Some(lock) = locks.get(&run.id) {
            lock.require_current(&path)?;
            return Ok(false);
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.is_file() => {
                return Err(FaultlineError::Store(format!(
                    "expected a regular lock file at {}",
                    path.display()
                )));
            }
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
            _ => {}
        }
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => {
                let lock = RunLock {
                    file: same_file::Handle::from_file(file)?,
                    lease: None,
                };
                lock.require_current(&path)?;
                locks.insert(run.id.clone(), lock);
                Ok(true)
            }
            Err(TryLockError::WouldBlock) => {
                let owner = fs::read_to_string(self.owner_path(run))
                    .ok()
                    .and_then(|content| content.lines().next()?.trim().parse::<u32>().ok())
                    .map_or_else(
                        || "another process".to_string(),
                        |pid| format!("process {pid}"),
                    );
                Err(FaultlineError::Store(format!(
                    "run locked by {owner} (lock file: {}); wait for that faultline run to finish or stop it, then retry. The lock is released when its process exits",
                    path.display()
                )))
            }
            Err(TryLockError::Error(err)) => Err(FaultlineError::Store(format!(
                "cannot lock run (lock file: {}): {err}; the run store must be on a filesystem that supports file locks",
                path.display()
            ))),
        }
    }

    /// Release the lock if this store holds it. The owner record goes first,
    /// so it can never be the next owner's.
    fn release_lock(&self, run: &RunHandle, locks: &mut HeldRuns) {
        if run.root != self.run_root(&run.id)
            || !locks
                .get(&run.id)
                .is_some_and(|lock| run.lease == lock.lease)
        {
            return;
        }
        if let Some(lock) = locks.remove(&run.id) {
            if self.require_root().is_ok()
                && lock.require_current(&self.lock_path(run)).is_ok()
                && require_directory(&run.root).is_ok()
            {
                let _removed = fs::remove_file(self.owner_path(run));
            }
            drop(lock);
        }
    }

    /// Keep the guard through the whole mutation. Otherwise a clone can
    /// release the OS lock during a write or lose a read-modify-write update.
    fn require_ownership(&self, run: &RunHandle) -> Result<MutexGuard<'_, HeldRuns>> {
        let locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
        self.require_root()?;
        let Some(lock) = locks.get(&run.id).filter(|lock| {
            run.lease.is_some() && lock.lease == run.lease && run.root == self.run_root(&run.id)
        }) else {
            return Err(FaultlineError::Store(format!(
                "run {} is not held by this store at {}",
                run.id,
                run.root.display()
            )));
        };
        lock.require_current(&self.lock_path(run))?;
        require_directory(&run.root)?;
        Ok(locks)
    }

    fn run_root(&self, run_id: &str) -> PathBuf {
        self.root.join(run_id)
    }

    /// PID and start time of the process that last locked the run. This is
    /// information for error messages only; the operating system lock decides.
    fn owner_path(&self, run: &RunHandle) -> PathBuf {
        run.root.join(".lock")
    }

    fn observations_path(&self, run: &RunHandle) -> PathBuf {
        run.root.join("observations.json")
    }

    fn request_path(&self, run: &RunHandle) -> PathBuf {
        run.root.join("request.json")
    }

    fn report_path(&self, run: &RunHandle) -> PathBuf {
        run.root.join("report.json")
    }

    fn read_json_or_default<T>(&self, path: &Path) -> Result<T>
    where
        T: serde::de::DeserializeOwned + Default,
    {
        if !path.exists() {
            return Ok(T::default());
        }
        let raw = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Save captured probe stdout/stderr to per-commit log files in `{run_dir}/logs/`.
    ///
    /// These are bounded previews when the probe reached its capture limit.
    pub fn save_probe_logs(
        &self,
        run: &RunHandle,
        commit_sha: &str,
        stdout: &str,
        stderr: &str,
    ) -> Result<()> {
        let _held = self.require_ownership(run)?;
        if commit_sha.is_empty()
            || !commit_sha
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(FaultlineError::Store("invalid log file identifier".into()));
        }
        let logs_dir = run.root.join("logs");
        fs::create_dir_all(&logs_dir)?;
        require_directory(&logs_dir)?;
        atomic_write(
            &logs_dir.join(format!("{commit_sha}_stdout.log")),
            stdout.as_bytes(),
        )?;
        atomic_write(
            &logs_dir.join(format!("{commit_sha}_stderr.log")),
            stderr.as_bytes(),
        )?;
        Ok(())
    }
}

impl RunStorePort for FileRunStore {
    fn prepare_run(&self, request: &AnalysisRequest) -> Result<RunHandle> {
        let run_id = request.fingerprint();
        let root = self.run_root(&run_id);
        let mut handle = RunHandle {
            lease: None,
            id: run_id,
            root,
            resumed: false,
            schema_version: faultline_types::ANALYSIS_REPORT_SCHEMA_VERSION.into(),
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
        };
        let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
        let acquired = self.acquire_lock(&handle, &mut locks)?;
        let prepared = (|| -> Result<()> {
            // Look at the run directory only once no other process can change it.
            handle.resumed = handle.root.exists();
            fs::create_dir_all(&handle.root)?;
            require_directory(&handle.root)?;
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            atomic_write(
                &self.owner_path(&handle),
                format!("{}\n{timestamp}", std::process::id()).as_bytes(),
            )?;
            atomic_write(
                &self.request_path(&handle),
                serde_json::to_string_pretty(request)?.as_bytes(),
            )?;
            let metadata = serde_json::json!({
                "schema_version": &handle.schema_version,
                "tool_version": &handle.tool_version,
            });
            atomic_write(
                &handle.root.join("metadata.json"),
                serde_json::to_string_pretty(&metadata)?.as_bytes(),
            )?;
            Ok(())
        })();
        if let Err(error) = prepared {
            if acquired {
                self.release_lock(&handle, &mut locks);
            }
            return Err(error);
        }
        // Rotate authority only after all setup writes succeeded. This also
        // distinguishes two generations under the same OS lock during --fresh.
        let lock = locks.get_mut(&handle.id).ok_or_else(|| {
            FaultlineError::Store("run lock disappeared during preparation".into())
        })?;
        let lease = RunLease::default();
        lock.lease = Some(lease.clone());
        handle.lease = Some(lease);
        Ok(handle)
    }

    fn load_observations(&self, run: &RunHandle) -> Result<Vec<ProbeObservation>> {
        self.read_json_or_default(&self.observations_path(run))
    }

    fn save_observation(&self, run: &RunHandle, observation: &ProbeObservation) -> Result<()> {
        let _held = self.require_ownership(run)?;
        let mut observations: Vec<ProbeObservation> = self.load_observations(run)?;
        if let Some(existing) = observations
            .iter_mut()
            .find(|item| item.commit == observation.commit)
        {
            *existing = observation.clone();
        } else {
            observations.push(observation.clone());
        }
        observations.sort_by_key(|obs| obs.sequence_index);
        atomic_write(
            &self.observations_path(run),
            serde_json::to_string_pretty(&observations)?.as_bytes(),
        )?;
        Ok(())
    }

    fn save_report(&self, run: &RunHandle, report: &AnalysisReport) -> Result<()> {
        let mut locks = self.require_ownership(run)?;
        atomic_write(
            &self.report_path(run),
            serde_json::to_string_pretty(report)?.as_bytes(),
        )?;
        self.release_lock(run, &mut locks);
        Ok(())
    }

    fn load_report(&self, run: &RunHandle) -> Result<Option<AnalysisReport>> {
        let path = self.report_path(run);
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        Ok(Some(serde_json::from_str(&raw)?))
    }

    fn save_probe_logs(
        &self,
        run: &RunHandle,
        commit_sha: &str,
        stdout: &str,
        stderr: &str,
    ) -> Result<()> {
        self.save_probe_logs(run, commit_sha, stdout, stderr)
    }

    fn clear_observations(&self, run: &RunHandle) -> Result<()> {
        let _held = self.require_ownership(run)?;
        let path = self.observations_path(run);
        if path.exists() {
            fs::remove_file(&path)?;
        }
        Ok(())
    }

    fn delete_run(&self, run: &RunHandle) -> Result<()> {
        let _held = self.require_ownership(run)?;
        if run.root.exists() {
            fs::remove_dir_all(&run.root)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use faultline_codes::{AmbiguityReason, ObservationClass, ProbeKind};
    use faultline_types::{
        AnalysisReport, AnalysisRequest, ChangeStatus, CommitId, Confidence, FlakePolicy,
        HistoryMode, LocalizationOutcome, PathChange, ProbeObservation, ProbeSpec,
        RevisionSequence, RevisionSpec, SearchPolicy, ShellKind, SubsystemBucket, SurfaceSummary,
    };
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn sample_probe_spec() -> ProbeSpec {
        ProbeSpec::Exec {
            kind: ProbeKind::Test,
            program: "cargo".into(),
            args: vec!["test".into()],
            env: vec![],
            timeout_seconds: 300,
        }
    }

    fn sample_request() -> AnalysisRequest {
        AnalysisRequest {
            repo_root: PathBuf::from("/tmp/repo"),
            good: RevisionSpec("abc123".into()),
            bad: RevisionSpec("def456".into()),
            history_mode: HistoryMode::AncestryPath,
            probe: sample_probe_spec(),
            policy: SearchPolicy::default(),
        }
    }

    fn sample_observation(commit: &str, class: ObservationClass) -> ProbeObservation {
        ProbeObservation {
            commit: CommitId(commit.into()),
            class,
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
        }
    }

    fn sample_report() -> AnalysisReport {
        AnalysisReport {
            schema_version: "0.1.0".into(),
            run_id: "run-1".into(),
            created_at_epoch_seconds: 1700000000,
            request: sample_request(),
            sequence: RevisionSequence {
                revisions: vec![CommitId("abc123".into()), CommitId("def456".into())],
            },
            observations: vec![sample_observation("abc123", ObservationClass::Pass)],
            outcome: LocalizationOutcome::FirstBad {
                last_good: CommitId("abc123".into()),
                first_bad: CommitId("def456".into()),
                confidence: Confidence::high(),
                basis: Default::default(),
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

    // --- prepare_run tests ---

    #[test]
    fn prepare_run_creates_directory_and_request_json() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();

        let handle = store.prepare_run(&request)?;

        assert!(!handle.resumed);
        assert!(handle.root.exists());
        assert_eq!(handle.id, request.fingerprint());

        let request_path = handle.root.join("request.json");
        assert!(request_path.exists());
        let raw = fs::read_to_string(&request_path)?;
        let deserialized: AnalysisRequest = serde_json::from_str(&raw)?;
        assert_eq!(deserialized, request);
        Ok(())
    }

    #[test]
    fn old_checkout_observations_stay_readable_but_are_not_reused()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path())?;
        let request = sample_request();
        // 0.1.0 hashed the unversioned serialized request.
        let legacy_id = faultline_types::stable_hash(&serde_json::to_vec(&request)?);
        let legacy = tmp.path().join(&legacy_id);
        fs::create_dir(&legacy)?;
        let evidence = serde_json::to_vec(&[sample_observation("bad", ObservationClass::Fail)])?;
        fs::write(legacy.join("observations.json"), &evidence)?;
        let first = store.prepare_run(&request)?;
        faultline_fixtures::ensure!(!first.resumed && first.id != legacy_id);
        faultline_fixtures::ensure!(store.load_observations(&first)?.is_empty());
        let observed = sample_observation("bad", ObservationClass::Pass);
        store.save_observation(&first, &observed)?;
        store.save_report(&first, &sample_report())?;
        let warm = store.prepare_run(&request)?;
        faultline_fixtures::ensure!(warm.resumed);
        faultline_fixtures::ensure_eq!(store.load_observations(&warm)?, vec![observed]);
        faultline_fixtures::ensure_eq!(fs::read(legacy.join("observations.json"))?, evidence);
        Ok(())
    }

    #[test]
    fn prepare_run_sets_resumed_on_second_call() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();

        let handle1 = store.prepare_run(&request)?;
        assert!(!handle1.resumed);

        let handle2 = store.prepare_run(&request)?;
        assert!(handle2.resumed);
        assert_eq!(handle1.id, handle2.id);
        Ok(())
    }

    // --- load_observations tests ---

    #[test]
    fn load_observations_returns_empty_when_no_file() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();
        let handle = store.prepare_run(&request)?;

        let obs = store.load_observations(&handle)?;
        assert!(obs.is_empty());
        Ok(())
    }

    // --- save_observation tests ---

    #[test]
    fn save_and_load_single_observation() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();
        let handle = store.prepare_run(&request)?;

        let obs = sample_observation("abc123", ObservationClass::Pass);
        store.save_observation(&handle, &obs)?;

        let loaded = store.load_observations(&handle)?;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0], obs);
        Ok(())
    }

    #[test]
    fn save_observation_upserts_by_commit_id() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();
        let handle = store.prepare_run(&request)?;

        let obs1 = sample_observation("abc123", ObservationClass::Pass);
        store.save_observation(&handle, &obs1)?;

        // Save again with different class for same commit — should replace
        let obs2 = sample_observation("abc123", ObservationClass::Fail);
        store.save_observation(&handle, &obs2)?;

        let loaded = store.load_observations(&handle)?;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].class, ObservationClass::Fail);
        Ok(())
    }

    #[test]
    fn save_observation_sorts_by_sequence_index() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();
        let handle = store.prepare_run(&request)?;

        // Save in non-sequential order with explicit sequence indices
        let mut obs_c = sample_observation("ccc", ObservationClass::Pass);
        obs_c.sequence_index = 2;
        let mut obs_a = sample_observation("aaa", ObservationClass::Fail);
        obs_a.sequence_index = 0;
        let mut obs_b = sample_observation("bbb", ObservationClass::Skip);
        obs_b.sequence_index = 1;

        store.save_observation(&handle, &obs_c)?;
        store.save_observation(&handle, &obs_a)?;
        store.save_observation(&handle, &obs_b)?;

        let loaded = store.load_observations(&handle)?;
        assert_eq!(loaded.len(), 3);
        // Sorted by sequence_index, not by commit hash
        assert_eq!(loaded[0].commit.0, "aaa");
        assert_eq!(loaded[0].sequence_index, 0);
        assert_eq!(loaded[1].commit.0, "bbb");
        assert_eq!(loaded[1].sequence_index, 1);
        assert_eq!(loaded[2].commit.0, "ccc");
        assert_eq!(loaded[2].sequence_index, 2);
        Ok(())
    }

    // --- save_report tests ---

    #[test]
    fn save_and_read_report() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();
        let handle = store.prepare_run(&request)?;

        let report = sample_report();
        store.save_report(&handle, &report)?;

        let report_path = handle.root.join("report.json");
        assert!(report_path.exists());
        let raw = fs::read_to_string(&report_path)?;
        let deserialized: AnalysisReport = serde_json::from_str(&raw)?;
        assert_eq!(deserialized, report);
        Ok(())
    }

    // --- load_report tests ---

    #[test]
    fn load_report_returns_none_when_no_file() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();
        let handle = store.prepare_run(&request)?;

        let loaded = store.load_report(&handle)?;
        assert!(
            loaded.is_none(),
            "load_report should return None when report.json does not exist"
        );
        Ok(())
    }

    #[test]
    fn load_report_returns_saved_report() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();
        let handle = store.prepare_run(&request)?;

        let report = sample_report();
        store.save_report(&handle, &report)?;

        let loaded = store.load_report(&handle)?;
        assert_eq!(loaded, Some(report));
        Ok(())
    }

    // --- FileRunStore::new tests ---

    #[test]
    fn new_creates_root_directory() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path().join("deep").join("nested").join("runs");
        assert!(!root.exists());

        let _store = FileRunStore::new(&root)?;
        assert!(root.exists());
        Ok(())
    }

    #[test]
    fn new_keeps_stored_evidence_out_of_git() -> std::result::Result<(), Box<dyn std::error::Error>>
    {
        let tmp = TempDir::new()?;
        let git = |args: &[&str]| {
            let mut command = std::process::Command::new("git");
            for key in faultline_ports::REPOSITORY_GIT_VARIABLES {
                command.env_remove(key);
            }
            command
                .args(["-c", "core.excludesFile="])
                .args(args)
                .current_dir(tmp.path())
                .output()
        };
        faultline_fixtures::ensure!(git(&["init", "--quiet"])?.status.success());

        let root = tmp.path().join(".faultline").join("runs");
        let store = FileRunStore::new(&root)?;
        let handle = store.prepare_run(&sample_request())?;
        store.save_observation(&handle, &sample_observation("abc", ObservationClass::Pass))?;

        fs::write(root.join("ordinary.txt"), b"unrelated source")?;
        let status = git(&["status", "--porcelain", "--untracked-files=all"])?;
        faultline_fixtures::ensure!(status.status.success());
        faultline_fixtures::ensure_eq!(
            String::from_utf8(status.stdout)?,
            "?? .faultline/runs/ordinary.txt\n",
            "only unrelated source should appear as untracked"
        );
        Ok(())
    }

    #[test]
    fn concurrent_store_open_publishes_complete_ignore_rules()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let fingerprint = "[0-9a-f]".repeat(16);
        let rules = format!("/.gitignore\n/{fingerprint}/\n/{fingerprint}.lock\n");
        let start = std::sync::Barrier::new(6);
        std::thread::scope(
            |scope| -> std::result::Result<(), Box<dyn std::error::Error>> {
                let threads: Vec<_> = (0..6)
                    .map(|_| {
                        scope.spawn(|| -> Result<String> {
                            start.wait();
                            let _store = FileRunStore::new(tmp.path())?;
                            Ok(fs::read_to_string(tmp.path().join(".gitignore"))?)
                        })
                    })
                    .collect();
                for thread in threads {
                    let contents = thread.join().map_err(|_payload| "store opener failed")??;
                    faultline_fixtures::ensure_eq!(contents, rules);
                }
                Ok(())
            },
        )?;
        faultline_fixtures::ensure_eq!(fs::read_dir(tmp.path())?.count(), 1);
        let nonfile = tmp.path().join("other");
        fs::create_dir_all(nonfile.join(".gitignore"))?;
        faultline_fixtures::ensure!(FileRunStore::new(nonfile).is_err());
        Ok(())
    }

    #[test]
    fn new_keeps_existing_gitignore() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let ignore = tmp.path().join(".gitignore");
        fs::write(&ignore, "logs/\n")?;

        FileRunStore::new(tmp.path())?;

        faultline_fixtures::ensure_eq!(fs::read_to_string(&ignore)?, "logs/\n");
        Ok(())
    }

    // --- Lock file tests ---

    const LOCK_CHILD_ROOT: &str = "FAULTLINE_STORE_TEST_LOCK_ROOT";

    /// Call `prepare_run` on the store at `root` in a second process, which
    /// then exits without saving a report. Returns whether it got the lock,
    /// and its output.
    fn prepare_run_in_child(root: &Path) -> Result<(bool, String)> {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "tests::lock_child_process", "--nocapture"])
            .env(LOCK_CHILD_ROOT, root)
            .output()?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if output.status.success() && !text.contains("1 passed") {
            return Err(FaultlineError::Store(format!(
                "lock_child_process did not run: {text}"
            )));
        }
        Ok((output.status.success(), text))
    }

    /// Body of the second process; does nothing in a normal test run.
    #[test]
    fn lock_child_process() -> std::result::Result<(), Box<dyn std::error::Error>> {
        if let Some(root) = std::env::var_os(LOCK_CHILD_ROOT) {
            let store = FileRunStore::new(root)?;
            store.prepare_run(&sample_request())?;
            // Leave as a killed process would, without running destructors.
            let _until_process_exit = std::mem::ManuallyDrop::new(store);
        }
        Ok(())
    }

    #[test]
    fn prepare_run_creates_lock_file() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();

        let handle = store.prepare_run(&request)?;

        let lock_path = handle.root.join(".lock");
        assert!(
            lock_path.exists(),
            "lock file should be created by prepare_run"
        );

        let content = fs::read_to_string(&lock_path)?;
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2, "lock file should contain PID and timestamp");

        let pid: u32 = lines
            .first()
            .ok_or("lock file must contain a PID")?
            .parse()?;
        assert_eq!(
            pid,
            std::process::id(),
            "lock PID should match current process"
        );

        let _timestamp: u64 = lines
            .get(1)
            .ok_or("lock file must contain a timestamp")?
            .parse()?;
        Ok(())
    }

    #[test]
    fn prepare_run_allows_same_process_reentry() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();

        let handle1 = store.prepare_run(&request)?;
        assert!(handle1.root.join(".lock").exists());

        // Same process calling prepare_run again should succeed (re-entry)
        let handle2 = store.prepare_run(&request)?;
        assert!(handle2.root.join(".lock").exists());
        assert_eq!(handle1.id, handle2.id);
        Ok(())
    }

    #[test]
    fn prepare_run_rejects_lock_held_by_another_live_process()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let root = tmp.path().join("runs");
        let store = FileRunStore::new(&root)?;
        let handle = store.prepare_run(&sample_request())?;

        let (locked, output) = prepare_run_in_child(&root)?;
        faultline_fixtures::ensure!(!locked, "a second process must not get the lock");
        faultline_fixtures::ensure!(
            output.contains(&format!("run locked by process {}", std::process::id()))
                && output.contains(&format!("{}.lock", handle.id))
                && output.contains("then retry"),
            "error should name the owner, the lock file and a remedy, got: {output}"
        );

        store.save_report(&handle, &sample_report())?;
        let (locked, output) = prepare_run_in_child(&root)?;
        faultline_fixtures::ensure!(locked, "the lock must be free after save_report: {output}");
        Ok(())
    }

    #[test]
    fn delete_run_keeps_the_run_locked() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let root = tmp.path().join("runs");
        let store = FileRunStore::new(&root)?;
        let handle = store.prepare_run(&sample_request())?;

        // --fresh deletes the run and then prepares it again.
        store.delete_run(&handle)?;
        faultline_fixtures::ensure!(!handle.root.exists());
        let (locked, _) = prepare_run_in_child(&root)?;
        faultline_fixtures::ensure!(!locked, "no other process may enter between the two steps");

        faultline_fixtures::ensure!(!store.prepare_run(&sample_request())?.resumed);
        Ok(())
    }

    #[test]
    fn prepare_run_recovers_lock_of_process_that_exited_without_a_report()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let root = tmp.path().join("runs");
        let (locked, output) = prepare_run_in_child(&root)?;
        faultline_fixtures::ensure!(locked, "the child should lock the unused run: {output}");

        let handle = FileRunStore::new(&root)?.prepare_run(&sample_request())?;
        faultline_fixtures::ensure!(handle.resumed);
        Ok(())
    }

    #[test]
    fn prepare_run_ignores_leftover_owner_record_with_reused_pid()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();

        // A run that died left its PID behind, and PID 1 is alive on Unix.
        let run_dir = tmp.path().join("runs").join(request.fingerprint());
        fs::create_dir_all(&run_dir)?;
        fs::write(run_dir.join(".lock"), "1\n1700000000")?;

        let handle = store.prepare_run(&request)?;
        let content = fs::read_to_string(handle.root.join(".lock"))?;
        let pid: u32 = content
            .lines()
            .next()
            .ok_or("lock file must contain a PID")?
            .parse()?;
        assert_eq!(pid, std::process::id());
        Ok(())
    }

    #[test]
    fn prepare_run_cleans_stale_lock_from_dead_process()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();

        // Create the run directory and write a lock file with a very high PID
        // that is almost certainly not alive
        let run_id = request.fingerprint();
        let run_dir = tmp.path().join("runs").join(&run_id);
        fs::create_dir_all(&run_dir)?;
        let lock_path = run_dir.join(".lock");
        fs::write(&lock_path, "4294967295\n1700000000")?;

        // Should succeed — stale lock is cleaned up
        let handle = store.prepare_run(&request)?;
        assert!(handle.root.join(".lock").exists());

        // Verify the lock now contains our PID
        let content = fs::read_to_string(handle.root.join(".lock"))?;
        let pid: u32 = content
            .lines()
            .next()
            .ok_or("lock file must contain a PID")?
            .parse()?;
        assert_eq!(pid, std::process::id());
        Ok(())
    }

    #[test]
    fn save_report_releases_lock() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();

        let handle = store.prepare_run(&request)?;
        assert!(
            handle.root.join(".lock").exists(),
            "lock should exist after prepare_run"
        );

        let report = sample_report();
        store.save_report(&handle, &report)?;
        assert!(
            !handle.root.join(".lock").exists(),
            "lock should be released after save_report"
        );
        Ok(())
    }

    #[test]
    fn completion_and_fresh_preparation_invalidate_earlier_writers()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path())?;
        let clone = store.clone();
        let first = store.prepare_run(&sample_request())?;
        store.save_report(&first, &sample_report())?;
        let second = clone.prepare_run(&sample_request())?;
        faultline_fixtures::ensure!(store.delete_run(&first).is_err());
        faultline_fixtures::ensure!(store.save_report(&first, &sample_report()).is_err());
        clone.delete_run(&second)?;
        let fresh = store.prepare_run(&sample_request())?;
        faultline_fixtures::ensure!(clone.delete_run(&second).is_err());
        faultline_fixtures::ensure!(clone.save_report(&second, &sample_report()).is_err());
        let loaded: RunHandle = serde_json::from_slice(&serde_json::to_vec(&fresh)?)?;
        faultline_fixtures::ensure!(store.clear_observations(&loaded).is_err());
        let other = FileRunStore::new(tmp.path())?;
        faultline_fixtures::ensure!(other.prepare_run(&sample_request()).is_err());
        clone.save_report(&fresh, &sample_report())?;
        let _next = other.prepare_run(&sample_request())?;
        Ok(())
    }

    #[test]
    fn replaced_store_invalidates_held_locks() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("store");
        let request = sample_request();
        let original = FileRunStore::new(&root)?;
        let stale = original.prepare_run(&request)?;
        // Windows refuses to move a directory containing an open file,
        // but allows renaming that file itself when delete sharing is set.
        #[cfg(windows)]
        let target = original.lock_path(&stale);
        #[cfg(not(windows))]
        let target = &root;
        fs::rename(target, tmp.path().join("moved"))?;
        let other = FileRunStore::new(&root)?;
        let current = other.prepare_run(&request)?;
        let sentinel = current.root.join("sentinel");
        fs::write(&sentinel, b"kept")?;
        if original.prepare_run(&request).is_ok()
            || original.delete_run(&stale).is_ok()
            || fs::read(sentinel)? != b"kept"
            || !other.owner_path(&current).is_file()
        {
            return Err(FaultlineError::Store(
                "replaced lock still granted ownership".into(),
            ));
        }
        other.delete_run(&current)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn redirected_store_cannot_write_or_remove_another_run() -> Result<()> {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new()?;
        let root = tmp.path().join("runs");
        let sibling = tmp.path().join("elsewhere");
        fs::create_dir(&sibling)?;
        symlink(&sibling, &root)?;
        if FileRunStore::new(&root).is_ok() || sibling.join(".gitignore").exists() {
            return Err(FaultlineError::Store(
                "followed a redirected store root".into(),
            ));
        }
        fs::remove_file(&root)?;
        let store = FileRunStore::new(&root)?;
        let request = sample_request();
        let handle = store.prepare_run(&request)?;
        let other = sibling.join(&handle.id);
        fs::create_dir(&other)?;
        fs::write(other.join("sentinel"), b"kept")?;
        fs::rename(&root, tmp.path().join("original"))?;
        symlink(&sibling, &root)?;
        if store.delete_run(&handle).is_ok() || fs::read(other.join("sentinel"))? != b"kept" {
            return Err(FaultlineError::Store(
                "removed a run under a redirected root".into(),
            ));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn changing_a_store_parent_cannot_redirect_its_lock() -> Result<()> {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new()?;
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        let link = tmp.path().join("alias");
        fs::create_dir(&first)?;
        symlink(&first, &link)?;
        let original = FileRunStore::new(link.join("runs"))?;
        let target = FileRunStore::new(second.join("runs"))?;
        let request = sample_request();
        let handle = original.prepare_run(&request)?;
        let held = target.prepare_run(&request)?;
        fs::remove_file(&link)?;
        symlink(&second, &link)?;
        let sentinel = held.root.join("unrelated");
        fs::write(&sentinel, b"held by another store")?;
        let _attempt = original.delete_run(&handle);
        if fs::read(&sentinel)? != b"held by another store" {
            return Err(FaultlineError::Store(
                "retargeted ancestor allowed deletion".into(),
            ));
        }
        Ok(())
    }

    #[test]
    fn cloned_writers_preserve_every_observation() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let handle = store.prepare_run(&sample_request())?;
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| -> Result<()> {
            let mut threads = Vec::new();
            for index in 0..8 {
                let clone = store.clone();
                let run = &handle;
                let barrier = &barrier;
                threads.push(scope.spawn(move || {
                    let obs = sample_observation(&index.to_string(), ObservationClass::Pass);
                    barrier.wait();
                    clone.save_observation(run, &obs)
                }));
            }
            for thread in threads {
                thread.join().map_err(|_payload| {
                    FaultlineError::Store("observation writer failed".into())
                })??;
            }
            Ok(())
        })?;
        if store.load_observations(&handle)?.len() != 8 {
            return Err(FaultlineError::Store(
                "lost a concurrent observation".into(),
            ));
        }
        Ok(())
    }

    #[test]
    fn stale_handles_and_foreign_paths_cannot_delete_a_run() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path().join("runs");
        let store = FileRunStore::new(&root)?;
        let handle = store.prepare_run(&sample_request())?;
        let mut foreign = handle.clone();
        foreign.root = tmp.path().join("sibling");
        fs::create_dir(&foreign.root)?;
        fs::write(foreign.root.join("sentinel"), b"kept")?;
        if store.delete_run(&foreign).is_ok() || fs::read(foreign.root.join("sentinel"))? != b"kept"
        {
            return Err(FaultlineError::Store("foreign directory deleted".into()));
        }
        store.save_report(&handle, &sample_report())?;
        let next = FileRunStore::new(&root)?;
        let current = next.prepare_run(&sample_request())?;
        if store.delete_run(&handle).is_ok() || !current.root.is_dir() {
            return Err(FaultlineError::Store(
                "a stale handle removed another owner's run".into(),
            ));
        }
        Ok(())
    }

    #[test]
    fn atomic_write_preserves_preexisting_temporary_sibling() -> Result<()> {
        let tmp = TempDir::new()?;
        let target = tmp.path().join("report.json");
        let sibling = target.with_extension("tmp");
        fs::write(&sibling, b"unrelated")?;
        atomic_write(&target, b"first")?;
        atomic_write(&target, b"second")?;
        if fs::read(sibling)? != b"unrelated" || fs::read(target)? != b"second" {
            return Err(FaultlineError::Store(
                "atomic replacement changed another file".into(),
            ));
        }
        Ok(())
    }

    // --- atomic_write tests ---

    #[test]
    fn atomic_write_produces_correct_content_and_no_tmp_file() -> Result<()> {
        let tmp = TempDir::new()?;
        let target = tmp.path().join("data.json");

        let content = b"{\"key\": \"value\", \"number\": 42}";
        atomic_write(&target, content)?;

        // Verify the target file has the correct content
        let read_back = fs::read(&target)?;
        assert_eq!(
            read_back, content,
            "atomic_write must produce correct file content"
        );

        // Verify no .tmp file is left behind
        let tmp_path = target.with_extension("tmp");
        assert!(
            !tmp_path.exists(),
            "atomic_write must not leave a .tmp file behind after success"
        );
        Ok(())
    }

    // --- save_probe_logs tests ---

    #[test]
    fn save_probe_logs_creates_log_files() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();
        let handle = store.prepare_run(&request)?;

        store.save_probe_logs(
            &handle,
            "abc123",
            "full stdout output",
            "full stderr output",
        )?;

        let stdout_path = handle.root.join("logs").join("abc123_stdout.log");
        let stderr_path = handle.root.join("logs").join("abc123_stderr.log");
        assert!(stdout_path.exists(), "stdout log file should exist");
        assert!(stderr_path.exists(), "stderr log file should exist");
        assert_eq!(fs::read_to_string(&stdout_path)?, "full stdout output");
        assert_eq!(fs::read_to_string(&stderr_path)?, "full stderr output");
        Ok(())
    }

    #[test]
    fn save_probe_logs_creates_logs_directory() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();
        let handle = store.prepare_run(&request)?;

        let logs_dir = handle.root.join("logs");
        assert!(
            !logs_dir.exists(),
            "logs dir should not exist before save_probe_logs"
        );

        store.save_probe_logs(&handle, "abc123", "out", "err")?;
        assert!(
            logs_dir.exists(),
            "logs dir should be created by save_probe_logs"
        );
        Ok(())
    }

    #[test]
    fn save_probe_logs_overwrites_existing_logs() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();
        let handle = store.prepare_run(&request)?;

        store.save_probe_logs(&handle, "abc123", "first", "first")?;
        store.save_probe_logs(&handle, "abc123", "second", "second")?;

        let stdout_path = handle.root.join("logs").join("abc123_stdout.log");
        assert_eq!(fs::read_to_string(&stdout_path)?, "second");
        Ok(())
    }

    #[test]
    fn save_probe_logs_handles_multiple_commits() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = FileRunStore::new(tmp.path().join("runs"))?;
        let request = sample_request();
        let handle = store.prepare_run(&request)?;

        store.save_probe_logs(&handle, "aaa111", "out-a", "err-a")?;
        store.save_probe_logs(&handle, "bbb222", "out-b", "err-b")?;

        assert_eq!(
            fs::read_to_string(handle.root.join("logs").join("aaa111_stdout.log"))?,
            "out-a"
        );
        assert_eq!(
            fs::read_to_string(handle.root.join("logs").join("bbb222_stderr.log"))?,
            "err-b"
        );
        Ok(())
    }

    // --- Property tests: Property 11 — Run Store Round-Trip ---

    use proptest::prelude::*;

    fn arb_probe_kind() -> impl Strategy<Value = ProbeKind> {
        prop_oneof![
            Just(ProbeKind::Build),
            Just(ProbeKind::Test),
            Just(ProbeKind::Lint),
            Just(ProbeKind::PerfThreshold),
            Just(ProbeKind::Custom),
        ]
    }

    fn arb_observation_class() -> impl Strategy<Value = ObservationClass> {
        prop_oneof![
            Just(ObservationClass::Pass),
            Just(ObservationClass::Fail),
            Just(ObservationClass::Skip),
            Just(ObservationClass::Indeterminate),
        ]
    }

    fn arb_commit_id() -> impl Strategy<Value = CommitId> {
        "[a-f0-9]{8,40}".prop_map(CommitId)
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

    fn arb_revision_spec() -> impl Strategy<Value = RevisionSpec> {
        "[a-f0-9]{8,40}".prop_map(RevisionSpec)
    }

    fn arb_history_mode() -> impl Strategy<Value = HistoryMode> {
        prop_oneof![
            Just(HistoryMode::AncestryPath),
            Just(HistoryMode::FirstParent),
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
            monotonicity: Default::default(),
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

    fn arb_revision_sequence() -> impl Strategy<Value = RevisionSequence> {
        prop::collection::vec(arb_commit_id(), 2..10)
            .prop_map(|revisions| RevisionSequence { revisions })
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

    fn arb_analysis_report_with_custom_schema_version() -> impl Strategy<Value = AnalysisReport> {
        ("[a-z0-9\\.]{1,15}", arb_analysis_report()).prop_map(|(schema_version, mut report)| {
            report.schema_version = schema_version;
            report
        })
    }

    // Feature: v01-release-train, Property 11: Run Store Round-Trip
    // **Validates: Requirements 4.2, 4.5, 4.6**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_observation_round_trip(obs in arb_probe_observation()) {
            let tmp = TempDir::new()?;
            let store = FileRunStore::new(tmp.path().join("runs"))?;
            let request = sample_request();
            let handle = store.prepare_run(&request)?;

            store.save_observation(&handle, &obs)?;
            let loaded = store.load_observations(&handle)?;

            prop_assert!(
                loaded.iter().any(|o| *o == obs),
                "saved ProbeObservation must be present in loaded observations"
            );
        }

        #[test]
        fn prop_report_round_trip(report in arb_analysis_report()) {
            let tmp = TempDir::new()?;
            let store = FileRunStore::new(tmp.path().join("runs"))?;
            let request = sample_request();
            let handle = store.prepare_run(&request)?;

            store.save_report(&handle, &report)?;

            let report_path = handle.root.join("report.json");
            let raw = fs::read_to_string(&report_path)?;
            let deserialized: AnalysisReport = serde_json::from_str(&raw)?;
            prop_assert_eq!(report, deserialized, "AnalysisReport round-trip must preserve equality");
        }

        #[test]
        fn prop_request_round_trip(request in arb_analysis_request()) {
            let tmp = TempDir::new()?;
            let store = FileRunStore::new(tmp.path().join("runs"))?;

            let handle = store.prepare_run(&request)?;

            let request_path = handle.root.join("request.json");
            let raw = fs::read_to_string(&request_path)?;
            let deserialized: AnalysisRequest = serde_json::from_str(&raw)?;
            prop_assert_eq!(request, deserialized, "AnalysisRequest round-trip must preserve equality");
        }

        // Feature: v01-hardening, Property 29: Store Observation Sequence Order
        // **Validates: Requirements 3.3, 6.5**
        #[test]
        fn prop_store_observation_sequence_order(
            observations in prop::collection::vec(arb_probe_observation(), 2..=10)
                .prop_map(|mut obs| {
                    // Assign distinct sequence_index values and distinct commit IDs
                    // so upsert doesn't collapse entries.
                    for (i, o) in obs.iter_mut().enumerate() {
                        o.sequence_index = i as u64 * 3 + 1; // distinct, non-contiguous
                        o.commit = CommitId(format!("commit_{:04}", i));
                    }
                    obs
                })
                .prop_shuffle()
        ) {
            let tmp = TempDir::new()?;
            let store = FileRunStore::new(tmp.path().join("runs"))?;
            let request = sample_request();
            let handle = store.prepare_run(&request)?;

            // Save observations in shuffled order
            for obs in &observations {
                store.save_observation(&handle, obs)?;
            }

            // Load and verify ascending sequence_index order
            let loaded = store.load_observations(&handle)?;
            prop_assert_eq!(
                loaded.len(),
                observations.len(),
                "loaded count must match saved count"
            );

            for window in loaded.windows(2) {
                prop_assert!(
                    window[0].sequence_index < window[1].sequence_index,
                    "observations must be in ascending sequence_index order, got {} >= {}",
                    window[0].sequence_index,
                    window[1].sequence_index
                );
            }
        }

        // Feature: v01-release-train, Property 12: Run Store Resumability
        // **Validates: Requirements 4.3**
        #[test]
        fn prop_run_store_resumability(
            request in arb_analysis_request(),
            observations in prop::collection::vec(arb_probe_observation(), 1..=5),
        ) {
            let tmp = TempDir::new()?;
            let store = FileRunStore::new(tmp.path().join("runs"))?;

            // First prepare_run — should NOT be resumed
            let handle1 = store.prepare_run(&request)?;
            prop_assert!(!handle1.resumed, "first prepare_run must have resumed == false");

            // Save all observations via the first handle
            for obs in &observations {
                store.save_observation(&handle1, obs)?;
            }

            // Second prepare_run — should be resumed
            let handle2 = store.prepare_run(&request)?;
            prop_assert!(handle2.resumed, "second prepare_run must have resumed == true");
            prop_assert_eq!(&handle1.id, &handle2.id, "both handles must share the same run ID");

            // Load observations from the second handle
            let loaded = store.load_observations(&handle2)?;

            // Verify all saved observations are present in the loaded list.
            // Note: save_observation upserts by commit ID, so if multiple observations
            // share the same commit, only the last one is kept.
            let mut expected_by_commit: std::collections::HashMap<&str, &ProbeObservation> =
                std::collections::HashMap::new();
            for obs in &observations {
                expected_by_commit.insert(&obs.commit.0, obs);
            }

            for (commit_id, expected_obs) in &expected_by_commit {
                prop_assert!(
                    loaded.iter().any(|o| o == *expected_obs),
                    "observation for commit {} must be present in loaded observations after resume",
                    commit_id
                );
            }

            prop_assert_eq!(
                loaded.len(),
                expected_by_commit.len(),
                "loaded observation count must match unique commit count"
            );
        }

        // Feature: v01-hardening, Property 31: Report Load Round-Trip
        // **Validates: Requirement 6.11**
        #[test]
        fn prop_report_load_round_trip(report in arb_analysis_report()) {
            let tmp = TempDir::new()?;
            let store = FileRunStore::new(tmp.path().join("runs"))?;
            let request = sample_request();
            let handle = store.prepare_run(&request)?;

            store.save_report(&handle, &report)?;
            let loaded = store.load_report(&handle)?;

            prop_assert_eq!(
                loaded,
                Some(report),
                "load_report after save_report must return Some(original report)"
            );
        }

        // Feature: v01-hardening, Property 24: Schema Version Round-Trip
        // **Validates: Requirements 1.4, 1.6**
        #[test]
        fn prop_schema_version_round_trip(
            report in arb_analysis_report_with_custom_schema_version()
        ) {
            let tmp = TempDir::new()?;
            let store = FileRunStore::new(tmp.path().join("runs"))?;
            let request = sample_request();
            let handle = store.prepare_run(&request)?;

            let original_version = report.schema_version.clone();

            // Verify JSON serialization round-trip preserves schema_version
            let json = serde_json::to_string_pretty(&report)?;
            let deserialized: AnalysisReport = serde_json::from_str(&json)?;
            prop_assert_eq!(
                &deserialized.schema_version,
                &original_version,
                "JSON round-trip must preserve schema_version"
            );

            // Verify store save/load round-trip preserves schema_version
            store.save_report(&handle, &report)?;
            let loaded = store.load_report(&handle)?;
            prop_assert!(loaded.is_some(), "load_report must return Some after save_report");
            prop_assert_eq!(
                loaded.as_ref().map(|r| &r.schema_version),
                Some(&original_version),
                "store round-trip must preserve schema_version"
            );
        }

        // Feature: v01-hardening, Property 30: Version Metadata Persistence
        // **Validates: Requirement 6.4**
        #[test]
        fn prop_version_metadata_persistence(request in arb_analysis_request()) {
            let tmp = TempDir::new()?;
            let store = FileRunStore::new(tmp.path().join("runs"))?;

            let handle = store.prepare_run(&request)?;

            prop_assert_eq!(handle.schema_version.as_str(), faultline_types::ANALYSIS_REPORT_SCHEMA_VERSION);
            // Read metadata.json from the run directory
            let metadata_path = handle.root.join("metadata.json");
            prop_assert!(metadata_path.exists(), "metadata.json must exist after prepare_run");

            let raw = fs::read_to_string(&metadata_path)?;
            let metadata: serde_json::Value = serde_json::from_str(&raw)?;

            prop_assert_eq!(
                metadata.get("schema_version").and_then(serde_json::Value::as_str),
                Some(faultline_types::ANALYSIS_REPORT_SCHEMA_VERSION),
                "metadata must use the report schema version"
            );

            prop_assert_eq!(
                metadata.get("tool_version").and_then(serde_json::Value::as_str),
                Some(env!("CARGO_PKG_VERSION")),
                "tool_version in metadata.json must match workspace version"
            );
        }
    }

    // Feature: v01-artifact-hardening, Property 7: Run Store Retains Unredacted Values
    // **Validates: Requirements 6.7, 18.6**
    mod prop_store_fidelity {
        use super::*;
        use faultline_fixtures::secrets::arb_analysis_report_with_sentinels;

        proptest! {
            #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

            #[test]
            fn prop_run_store_retains_unredacted_values(
                (report, sentinels) in arb_analysis_report_with_sentinels()
            ) {
                // The store saves report.json via serde_json::to_string_pretty().
                // Verify that serializing the report preserves all sentinel env values.
                let json = serde_json::to_string_pretty(&report)?;

                for sentinel in &sentinels {
                    prop_assert!(
                        json.contains(sentinel),
                        "Run store JSON must retain unredacted sentinel env value '{}' \
                         (store NEVER applies redaction)",
                        sentinel
                    );
                }

                // Also verify via actual FileRunStore round-trip
                let tmp = TempDir::new()?;
                let store = FileRunStore::new(tmp.path().join("runs"))?;
                let request = sample_request();
                let handle = store.prepare_run(&request)?;

                store.save_report(&handle, &report)?;
                let loaded = store.load_report(&handle)?;
                prop_assert!(loaded.is_some(), "load_report must return Some after save_report");

                let loaded_report = loaded.ok_or_else(|| TestCaseError::fail("saved report must exist"))?;
                let loaded_json = serde_json::to_string_pretty(&loaded_report)?;

                for sentinel in &sentinels {
                    prop_assert!(
                        loaded_json.contains(sentinel),
                        "Loaded report JSON must retain unredacted sentinel env value '{}' \
                         after store round-trip",
                        sentinel
                    );
                }
            }
        }
    }
}
