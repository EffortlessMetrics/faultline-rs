pub mod arb;
pub mod fallible;
pub mod merge_queue;
pub mod secrets;

pub use merge_queue::*;

use faultline_types::{CommitId, RevisionSequence, ShellKind};
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

#[derive(Debug, Default, Clone)]
pub struct RevisionSequenceBuilder {
    revisions: Vec<CommitId>,
}

impl RevisionSequenceBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(mut self, revision: impl Into<String>) -> Self {
        self.revisions.push(CommitId(revision.into()));
        self
    }

    pub fn build(self) -> RevisionSequence {
        RevisionSequence {
            revisions: self.revisions,
        }
    }

    /// Creates a sequence of `n` commits labeled "commit-0" through "commit-{n-1}".
    pub fn exact_boundary(n: usize) -> RevisionSequence {
        let revisions = (0..n).map(|i| CommitId(format!("commit-{}", i))).collect();
        RevisionSequence { revisions }
    }

    /// Creates a sequence from a list of labels.
    pub fn with_labels(labels: &[&str]) -> RevisionSequence {
        let revisions = labels.iter().map(|l| CommitId(l.to_string())).collect();
        RevisionSequence { revisions }
    }
}

// ---------------------------------------------------------------------------
// GitRepoBuilder — real temporary Git repositories for adapter-level tests
// ---------------------------------------------------------------------------

/// A file operation to apply within a single commit.
#[derive(Debug, Clone)]
pub enum FileOp {
    Write { path: String, content: String },
    Delete { path: String },
    Rename { from: String, to: String },
}

/// A single commit to be created by the builder.
#[derive(Debug, Clone)]
pub struct FixtureCommit {
    pub message: String,
    pub operations: Vec<FileOp>,
}

/// The result of building a fixture repository.
pub struct FixtureRepo {
    pub dir: TempDir,
    pub commits: Vec<CommitId>,
}

/// Describes a deferred action in the builder (either a normal commit or a merge).
enum BuilderAction {
    Commit(FixtureCommit),
    Merge { message: String, branch: String },
}

/// Builder that creates a real temporary Git repository with real commits.
pub struct GitRepoBuilder {
    dir: TempDir,
    actions: Vec<BuilderAction>,
}

impl GitRepoBuilder {
    /// Create a new builder with an initialised Git repository.
    pub fn new() -> Result<Self, String> {
        let dir = TempDir::new().map_err(|e| format!("failed to create temp dir: {e}"))?;
        let repo = dir.path();

        run_git(repo, &["init", "--initial-branch", "main"])?;
        run_git(repo, &["config", "user.email", "fixture@test.local"])?;
        run_git(repo, &["config", "user.name", "Fixture"])?;

        Ok(Self {
            dir,
            actions: Vec::new(),
        })
    }

    /// Queue a commit with the given message and file operations.
    pub fn commit(mut self, message: &str, ops: Vec<FileOp>) -> Self {
        self.actions.push(BuilderAction::Commit(FixtureCommit {
            message: message.to_string(),
            operations: ops,
        }));
        self
    }

    /// Queue a merge commit that merges `branch` into the current branch.
    pub fn merge(mut self, message: &str, branch: &str) -> Self {
        self.actions.push(BuilderAction::Merge {
            message: message.to_string(),
            branch: branch.to_string(),
        });
        self
    }

    /// Execute all queued actions and return the finished fixture repository.
    pub fn build(self) -> Result<FixtureRepo, String> {
        let repo = self.dir.path();
        let mut commits: Vec<CommitId> = Vec::new();

        for action in &self.actions {
            match action {
                BuilderAction::Commit(fc) => {
                    apply_file_ops(repo, &fc.operations)?;
                    run_git(repo, &["add", "."])?;
                    // Use --allow-empty so commits with no net change still work.
                    run_git(repo, &["commit", "--allow-empty", "-m", &fc.message])?;
                    let sha = rev_parse_head(repo)?;
                    commits.push(CommitId(sha));
                }
                BuilderAction::Merge { message, branch } => {
                    run_git(repo, &["merge", "--no-ff", "-m", message, branch])?;
                    let sha = rev_parse_head(repo)?;
                    commits.push(CommitId(sha));
                }
            }
        }

        Ok(FixtureRepo {
            dir: self.dir,
            commits,
        })
    }
}

// ---------------------------------------------------------------------------
// QueueFixtureBuilder — deterministic multi-commit queues with known ground truth
// ---------------------------------------------------------------------------

/// How one queue position behaves under the standard marker predicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueMark {
    Pass,
    Fail,
    /// The predicate hangs (sleeps long past any sane probe timeout):
    /// ground truth is an indeterminate, timed-out observation.
    Timeout,
    /// The predicate exits 125: ground truth is a skipped observation.
    Skip,
    /// The predicate follows the deterministic flaky pattern (see
    /// [`FLAKY_STATE_ENV`]): ground truth is an unstable observation.
    Flaky,
}

impl QueueMark {
    fn marker_content(self) -> &'static str {
        match self {
            QueueMark::Pass => "pass\n",
            QueueMark::Fail => "fail\n",
            QueueMark::Timeout => "timeout\n",
            QueueMark::Skip => "skip\n",
            QueueMark::Flaky => "flaky\n",
        }
    }
}

/// A built linear queue: real commits in a real repository, oldest first.
pub struct QueueFixture {
    pub dir: TempDir,
    pub commits: Vec<CommitId>,
    /// Ground truth for single-regression queues: index of the first `Fail`.
    /// `None` when the queue has no failing position.
    pub first_failing: Option<usize>,
}

/// Builds a linear queue where each commit writes a marker file whose
/// content is determined by that position's mark. The standard predicate
/// ([`queue_predicate_script`]) exits 0 on `pass`, 1 on `fail`, hangs on
/// `timeout`, and exits 125 on `skip` (a missing marker counts as failure,
/// so an untestable checkout never reads as passing), giving a
/// deterministic oracle for every position.
pub struct QueueFixtureBuilder {
    marks: Vec<QueueMark>,
    marker_path: String,
}

impl QueueFixtureBuilder {
    /// Single deterministic regression: positions `[0, failing_from)` pass,
    /// positions `[failing_from, n)` fail.
    pub fn single_regression(n: usize, failing_from: usize) -> Self {
        let marks = (0..n)
            .map(|i| {
                if i < failing_from {
                    QueueMark::Pass
                } else {
                    QueueMark::Fail
                }
            })
            .collect();
        Self {
            marks,
            marker_path: "queue-marker.txt".to_string(),
        }
    }

    /// Custom per-position marks.
    pub fn custom(marks: Vec<QueueMark>) -> Self {
        Self {
            marks,
            marker_path: "queue-marker.txt".to_string(),
        }
    }

    /// Override the marker file path.
    pub fn marker_path(mut self, path: &str) -> Self {
        self.marker_path = path.to_string();
        self
    }

    /// Marker path used by this builder.
    pub fn marker(&self) -> &str {
        &self.marker_path
    }

    /// Build the real repository. positional ground truth travels in the
    /// returned fixture; failures are I/O or git errors, never panics.
    pub fn build(self) -> Result<QueueFixture, String> {
        let mut builder = GitRepoBuilder::new()?;
        for (i, mark) in self.marks.iter().enumerate() {
            builder = builder.commit(
                &format!("queue position {i}"),
                vec![FileOp::Write {
                    path: self.marker_path.clone(),
                    content: mark.marker_content().to_string(),
                }],
            );
        }
        let repo = builder.build()?;
        let first_failing = self.marks.iter().position(|m| *m == QueueMark::Fail);
        Ok(QueueFixture {
            dir: repo.dir,
            commits: repo.commits,
            first_failing,
        })
    }
}

/// Predicate script implementing the marker oracle: exits 0 on `pass`,
/// 1 on `fail` (missing file counts as failure), hangs past any sane
/// probe timeout on `timeout`, exits 125 on `skip`, and follows the
/// deterministic flaky pattern on `flaky` (see [`FLAKY_STATE_ENV`]).
/// Single-quotes the marker path for sh and PowerShell; paths containing
/// a single quote are not supported. The `Cmd` variant implements only the
/// `pass`/`fail` marks: `timeout`, `skip`, and `flaky` marks read as plain
/// failures under `Cmd`, so queue scenarios using them must use `PosixSh`
/// or `PowerShell`.
pub fn queue_predicate_script(shell: ShellKind, marker_path: &str) -> String {
    let flaky_counter = match shell {
        ShellKind::PosixSh => format!(
            "state_file=\"${FLAKY_STATE_ENV}\"; \
             n=$(cat \"$state_file\" 2>/dev/null || echo 0); \
             n=$((n + 1)); echo \"$n\" > \"$state_file\"; \
             if [ $((n % 3)) -eq 1 ]; then exit 1; else exit 0; fi"
        ),
        ShellKind::Cmd => "exit 0".to_string(),
        _ => format!(
            "$state = $env:{FLAKY_STATE_ENV}; $n = 0; \
             if (Test-Path $state) {{ $n = [int](Get-Content $state -Raw) }}; \
             $n = $n + 1; Set-Content $state $n -NoNewline; \
             if ($n % 3 -eq 1) {{ exit 1 }} else {{ exit 0 }}"
        ),
    };
    match shell {
        ShellKind::PosixSh => format!(
            "content=$(cat '{marker_path}' 2>/dev/null); \
             if [ \"$content\" = flaky ]; then {flaky_counter}; fi; \
             if [ \"$content\" = timeout ]; then sleep 120; fi; \
             if [ \"$content\" = skip ]; then exit 125; fi; \
             test \"$content\" = pass"
        ),
        ShellKind::Cmd => format!("findstr /R /C:\"^pass$\" \"{marker_path}\" >NUL 2>&1",),
        _ => format!(
            "$content = Get-Content '{marker_path}' -Raw -ErrorAction SilentlyContinue; \
             if ($content -and $content.Trim() -eq 'flaky') {{ {flaky_counter} }}; \
             if ($content -and $content.Trim() -eq 'timeout') {{ Start-Sleep -Seconds 120 }}; \
             if ($content -and $content.Trim() -eq 'skip') {{ exit 125 }}; \
             if ($content -and $content.Trim() -eq 'pass') {{ exit 0 }} else {{ exit 1 }}"
        ),
    }
}

/// Environment variable naming the flaky-probe counter file, shared by all
/// retries of one observation (it lives outside every checkout so the
/// pattern in [`queue_predicate_script`] is deterministic: with
/// `retries: 2` the three consecutive executions always read
/// [fail, pass, pass]).
pub const FLAKY_STATE_ENV: &str = "FAULTLINE_FLAKE_STATE";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub(crate) fn run_git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .map_err(|e| format!("failed to run git {}: {e}", args.join(" ")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "git {} failed (exit {:?}): {}",
            args.join(" "),
            output.status.code(),
            stderr.trim()
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub(crate) fn rev_parse_head(repo: &Path) -> Result<String, String> {
    run_git(repo, &["rev-parse", "HEAD"])
}

pub(crate) fn apply_file_ops(repo: &Path, ops: &[FileOp]) -> Result<(), String> {
    for op in ops {
        match op {
            FileOp::Write { path, content } => {
                let full = repo.join(path);
                if let Some(parent) = full.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
                }
                std::fs::write(&full, content)
                    .map_err(|e| format!("write {}: {e}", full.display()))?;
            }
            FileOp::Delete { path } => {
                let full = repo.join(path);
                if full.exists() {
                    std::fs::remove_file(&full)
                        .map_err(|e| format!("delete {}: {e}", full.display()))?;
                }
            }
            FileOp::Rename { from, to } => {
                let src = repo.join(from);
                let dst = repo.join(to);
                if let Some(parent) = dst.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
                }
                std::fs::rename(&src, &dst)
                    .map_err(|e| format!("rename {} → {}: {e}", src.display(), dst.display()))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use proptest::test_runner::TestCaseError;

    #[test]
    fn push_and_build_produces_correct_sequence() {
        let seq = RevisionSequenceBuilder::new()
            .push("aaa")
            .push("bbb")
            .push("ccc")
            .build();

        assert_eq!(seq.revisions.len(), 3);
        assert_eq!(seq.revisions[0], CommitId("aaa".into()));
        assert_eq!(seq.revisions[1], CommitId("bbb".into()));
        assert_eq!(seq.revisions[2], CommitId("ccc".into()));
    }

    #[test]
    fn exact_boundary_produces_n_commits() {
        let seq = RevisionSequenceBuilder::exact_boundary(5);
        assert_eq!(seq.revisions.len(), 5);
        for i in 0..5 {
            assert_eq!(seq.revisions[i], CommitId(format!("commit-{}", i)));
        }
    }

    #[test]
    fn exact_boundary_zero_produces_empty_sequence() {
        let seq = RevisionSequenceBuilder::exact_boundary(0);
        assert!(seq.revisions.is_empty());
    }

    #[test]
    fn with_labels_produces_correct_sequence() {
        let seq = RevisionSequenceBuilder::with_labels(&["good", "mid", "bad"]);
        assert_eq!(seq.revisions.len(), 3);
        assert_eq!(seq.revisions[0], CommitId("good".into()));
        assert_eq!(seq.revisions[1], CommitId("mid".into()));
        assert_eq!(seq.revisions[2], CommitId("bad".into()));
    }

    #[test]
    fn with_labels_empty_produces_empty_sequence() {
        let seq = RevisionSequenceBuilder::with_labels(&[]);
        assert!(seq.revisions.is_empty());
    }

    #[test]
    fn build_with_fewer_than_two_commits_still_works() {
        let empty = RevisionSequenceBuilder::new().build();
        assert!(empty.revisions.is_empty());

        let single = RevisionSequenceBuilder::new().push("only-one").build();
        assert_eq!(single.revisions.len(), 1);
        assert_eq!(single.revisions[0], CommitId("only-one".into()));
    }

    // Feature: v01-release-train, Property 3: Revision Sequence Boundary Invariant
    // **Validates: Requirements 1.4, 1.5**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_revision_sequence_boundary_invariant(
            good in "[a-f0-9]{8,40}",
            bad in "[a-f0-9]{8,40}",
            intermediates in prop::collection::vec("[a-f0-9]{8,40}", 0..20),
        ) {
            let mut builder = RevisionSequenceBuilder::new().push(good.clone());
            for mid in &intermediates {
                builder = builder.push(mid.clone());
            }
            builder = builder.push(bad.clone());
            let seq = builder.build();

            // First element is the good commit
            let first = seq.revisions.first()
                .ok_or_else(|| TestCaseError::fail("sequence must contain the good commit"))?;
            prop_assert_eq!(&first.0, &good,
                "first element must be the good commit");
            // Last element is the bad commit
            let last = seq.revisions.last()
                .ok_or_else(|| TestCaseError::fail("sequence must contain the bad commit"))?;
            prop_assert_eq!(&last.0, &bad,
                "last element must be the bad commit");
            // Length >= 2 (at minimum good + bad)
            prop_assert!(seq.revisions.len() >= 2,
                "sequence must contain at least 2 elements, got {}", seq.revisions.len());
        }
    }

    // -----------------------------------------------------------------------
    // GitRepoBuilder tests
    // -----------------------------------------------------------------------

    #[test]
    fn git_repo_builder_creates_repo_with_commits() -> Result<(), String> {
        let repo = GitRepoBuilder::new()?
            .commit(
                "first",
                vec![FileOp::Write {
                    path: "hello.txt".into(),
                    content: "hello".into(),
                }],
            )
            .commit(
                "second",
                vec![FileOp::Write {
                    path: "hello.txt".into(),
                    content: "world".into(),
                }],
            )
            .build()?;

        assert_eq!(repo.commits.len(), 2);
        // Each commit SHA should be a 40-char hex string
        for c in &repo.commits {
            assert_eq!(c.0.len(), 40, "expected 40-char SHA, got: {}", c.0);
        }
        // Commits should be distinct
        assert_ne!(repo.commits[0], repo.commits[1]);
        Ok(())
    }

    #[test]
    fn git_repo_builder_supports_delete() -> Result<(), String> {
        let repo = GitRepoBuilder::new()?
            .commit(
                "add file",
                vec![FileOp::Write {
                    path: "remove_me.txt".into(),
                    content: "bye".into(),
                }],
            )
            .commit(
                "delete file",
                vec![FileOp::Delete {
                    path: "remove_me.txt".into(),
                }],
            )
            .build()?;

        assert_eq!(repo.commits.len(), 2);
        // The file should no longer exist in the working tree
        assert!(!repo.dir.path().join("remove_me.txt").exists());
        Ok(())
    }

    #[test]
    fn git_repo_builder_supports_rename() -> Result<(), String> {
        let repo = GitRepoBuilder::new()?
            .commit(
                "add file",
                vec![FileOp::Write {
                    path: "old_name.txt".into(),
                    content: "data".into(),
                }],
            )
            .commit(
                "rename file",
                vec![FileOp::Rename {
                    from: "old_name.txt".into(),
                    to: "new_name.txt".into(),
                }],
            )
            .build()?;

        assert_eq!(repo.commits.len(), 2);
        assert!(!repo.dir.path().join("old_name.txt").exists());
        assert!(repo.dir.path().join("new_name.txt").exists());
        Ok(())
    }

    #[test]
    fn git_repo_builder_merge() -> Result<(), String> {
        // Create a repo, branch off, then merge back
        let builder = GitRepoBuilder::new()?;
        let dir = builder.dir.path().to_path_buf();

        // We need to do the branch creation manually since the builder
        // queues actions. Build a base commit first, then create a branch,
        // add a commit on it, switch back, and merge.
        let repo = GitRepoBuilder::new()?
            .commit(
                "initial",
                vec![FileOp::Write {
                    path: "main.txt".into(),
                    content: "main".into(),
                }],
            )
            .build()?;

        let repo_path = repo.dir.path();

        // Create and populate a feature branch
        run_git(repo_path, &["checkout", "-b", "feature"])?;
        let feature_path = repo_path.join("feature.txt");
        std::fs::write(&feature_path, "feature work")
            .map_err(|e| format!("write {}: {e}", feature_path.display()))?;
        run_git(repo_path, &["add", "."])?;
        run_git(repo_path, &["commit", "-m", "feature commit"])?;
        run_git(repo_path, &["checkout", "main"])?;

        // Now merge
        run_git(
            repo_path,
            &["merge", "--no-ff", "-m", "merge feature", "feature"],
        )?;

        let merge_sha = rev_parse_head(repo_path)?;
        assert_eq!(merge_sha.len(), 40);

        // Verify it's actually a merge commit (two parents)
        let parents = run_git(repo_path, &["rev-list", "--parents", "-1", "HEAD"])?;
        let parent_count = parents.split_whitespace().skip(1).count(); // first token is the commit itself
        assert_eq!(parent_count, 2, "merge commit should have 2 parents");

        drop(dir); // keep the builder's dir alive until here
        Ok(())
    }

    #[test]
    fn git_repo_builder_subdirectories() -> Result<(), String> {
        let repo = GitRepoBuilder::new()?
            .commit(
                "nested",
                vec![FileOp::Write {
                    path: "src/lib/mod.rs".into(),
                    content: "// module".into(),
                }],
            )
            .build()?;

        assert_eq!(repo.commits.len(), 1);
        assert!(repo.dir.path().join("src/lib/mod.rs").exists());
        Ok(())
    }

    // -----------------------------------------------------------------------
    // QueueFixtureBuilder tests
    // -----------------------------------------------------------------------

    #[test]
    fn queue_single_regression_ground_truth() -> Result<(), String> {
        let fixture = QueueFixtureBuilder::single_regression(20, 14).build()?;

        assert_eq!(fixture.commits.len(), 20);
        assert_eq!(fixture.first_failing, Some(14));
        // Working tree sits at the head, which fails.
        let head_marker = std::fs::read_to_string(fixture.dir.path().join("queue-marker.txt"))
            .map_err(|e| format!("read head marker: {e}"))?;
        assert_eq!(head_marker, "fail\n");
        // SHAs are distinct 40-char revisions.
        for c in &fixture.commits {
            assert_eq!(c.0.len(), 40, "expected 40-char SHA, got: {}", c.0);
        }
        Ok(())
    }

    #[test]
    fn queue_custom_marks_ground_truth() -> Result<(), String> {
        let fixture =
            QueueFixtureBuilder::custom(vec![QueueMark::Pass, QueueMark::Fail, QueueMark::Pass])
                .build()?;

        assert_eq!(fixture.commits.len(), 3);
        assert_eq!(fixture.first_failing, Some(1));
        Ok(())
    }

    #[test]
    fn queue_empty_has_no_failing_position() -> Result<(), String> {
        let fixture = QueueFixtureBuilder::single_regression(0, 0).build()?;

        assert!(fixture.commits.is_empty());
        assert_eq!(fixture.first_failing, None);
        Ok(())
    }

    #[test]
    fn queue_predicate_script_shape() {
        let sh = queue_predicate_script(ShellKind::PosixSh, "queue-marker.txt");
        assert!(sh.contains("pass"), "sh oracle must test for pass: {sh}");
        assert!(
            sh.contains("timeout") && sh.contains("125"),
            "sh oracle must handle timeout and skip marks: {sh}"
        );
        assert!(
            sh.contains(FLAKY_STATE_ENV),
            "sh oracle must handle the flaky mark via a counter file: {sh}"
        );
        let ps = queue_predicate_script(ShellKind::PowerShell, "queue-marker.txt");
        assert!(
            ps.contains("exit 0") && ps.contains("exit 1"),
            "powershell oracle must branch on pass: {ps}"
        );
        assert!(
            ps.contains("timeout") && ps.contains("125"),
            "powershell oracle must handle timeout and skip marks: {ps}"
        );
        assert!(
            ps.contains(FLAKY_STATE_ENV),
            "powershell oracle must handle the flaky mark via a counter file: {ps}"
        );
    }

    #[test]
    fn queue_predicate_timeout_skip_and_flaky_marks() -> Result<(), String> {
        let fixture = QueueFixtureBuilder::custom(vec![
            QueueMark::Pass,
            QueueMark::Timeout,
            QueueMark::Skip,
            QueueMark::Flaky,
        ])
        .build()?;

        assert_eq!(fixture.first_failing, None);

        // The marker file is the oracle's ground truth: verify what each
        // commit actually wrote, not just that the builder accepted a mark.
        let expected = ["pass", "timeout", "skip", "flaky"];
        for (commit, want) in fixture.commits.iter().zip(expected) {
            let content = run_git(
                fixture.dir.path(),
                &["show", &format!("{}:queue-marker.txt", commit.0)],
            )?;
            assert_eq!(
                content.trim(),
                want,
                "commit {} marker must be {want:?}",
                commit.0
            );
        }

        // Execute the generated sh oracle against each mark. The timeout
        // mark sleeps for two minutes, so its execution is covered by the
        // live qualification probes rather than here.
        #[cfg(unix)]
        {
            let script = queue_predicate_script(ShellKind::PosixSh, "queue-marker.txt");
            let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
            let marker = dir.path().join("queue-marker.txt");
            let run = |value: &str, state: Option<&std::path::Path>| {
                std::fs::write(&marker, value).map_err(|err| err.to_string())?;
                let mut command = std::process::Command::new("sh");
                command.args(["-c", &script]).current_dir(dir.path());
                match state {
                    Some(state) => command.env(FLAKY_STATE_ENV, state),
                    None => command.env_remove(FLAKY_STATE_ENV),
                };
                let status = command.status().map_err(|err| err.to_string())?;
                Ok::<Option<i32>, String>(status.code())
            };

            assert_eq!(run("pass", None)?, Some(0));
            assert_eq!(run("fail", None)?, Some(1));
            assert_eq!(run("skip", None)?, Some(125));
            let state = dir.path().join("flaky-state");
            let codes = vec![
                run("flaky", Some(&state))?,
                run("flaky", Some(&state))?,
                run("flaky", Some(&state))?,
            ];
            assert_eq!(codes, vec![Some(1), Some(0), Some(0)]);
        }

        Ok(())
    }
}
