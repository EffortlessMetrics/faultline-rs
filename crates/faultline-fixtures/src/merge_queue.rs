//! Real Git fixtures for merge-queue diagnosis and recovery qualification.
//!
//! A fixture has one known-good baseline commit and ordered PR branches. Each
//! PR branch is built from the baseline with one or more commits; the
//! controller reconstructs arbitrary subsets with `git merge-tree`, so PRs
//! must touch compatible trees (a deliberately incompatible fixture uses
//! conflicting edits to exercise the unapplicable-change path).

use crate::{FileOp, apply_file_ops, rev_parse_head, run_git};
use faultline_types::{CommitId, QueueEntry, ShellKind};
use tempfile::TempDir;

#[derive(Debug, Clone)]
pub struct MergeQueuePr {
    pub id: String,
    /// One entry per commit on the PR branch, each a list of file operations.
    pub commits: Vec<(String, Vec<FileOp>)>,
}

impl MergeQueuePr {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            commits: Vec::new(),
        }
    }

    pub fn commit(mut self, message: impl Into<String>, ops: Vec<FileOp>) -> Self {
        self.commits.push((message.into(), ops));
        self
    }

    pub fn write(self, message: impl Into<String>, path: &str, content: &str) -> Self {
        self.commit(
            message,
            vec![FileOp::Write {
                path: path.to_string(),
                content: content.to_string(),
            }],
        )
    }
}

pub struct MergeQueueFixture {
    pub dir: TempDir,
    pub base: CommitId,
    pub entries: Vec<QueueEntry>,
    pub prs: Vec<MergeQueuePr>,
}

impl MergeQueueFixture {
    pub fn repo_path(&self) -> &std::path::Path {
        self.dir.path()
    }
}

pub struct MergeQueueFixtureBuilder {
    base_ops: Vec<FileOp>,
    prs: Vec<MergeQueuePr>,
}

impl Default for MergeQueueFixtureBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl MergeQueueFixtureBuilder {
    pub fn new() -> Self {
        Self {
            base_ops: vec![FileOp::Write {
                path: "baseline.txt".into(),
                content: "baseline\n".into(),
            }],
            prs: Vec::new(),
        }
    }

    pub fn base_file(mut self, path: &str, content: &str) -> Self {
        self.base_ops.push(FileOp::Write {
            path: path.to_string(),
            content: content.to_string(),
        });
        self
    }

    pub fn pr(mut self, pr: MergeQueuePr) -> Self {
        self.prs.push(pr);
        self
    }

    /// Build a neutral passing PR that adds its own distinct file.
    pub fn neutral_pr(self, id: impl Into<String>) -> Self {
        let id = id.into();
        let path = format!("neutral-{id}.txt");
        self.pr(MergeQueuePr::new(id.clone()).write("neutral change", &path, "ok\n"))
    }

    pub fn build(self) -> Result<MergeQueueFixture, String> {
        let dir = TempDir::new().map_err(|err| format!("tempdir: {err}"))?;
        let repo = dir.path();
        run_git(repo, &["init", "--initial-branch", "main"])?;
        run_git(repo, &["config", "user.email", "fixture@test.local"])?;
        run_git(repo, &["config", "user.name", "Fixture"])?;
        apply_file_ops(repo, &self.base_ops)?;
        run_git(repo, &["add", "."])?;
        run_git(repo, &["commit", "-m", "queue baseline"])?;
        let base = CommitId(rev_parse_head(repo)?);

        let mut entries = Vec::new();
        for (index, pr) in self.prs.iter().enumerate() {
            let branch = format!("pr-{index}");
            run_git(repo, &["checkout", "-q", "-B", &branch, &base.0])?;
            if pr.commits.is_empty() {
                return Err(format!("PR '{}' has no commits", pr.id));
            }
            for (message, ops) in &pr.commits {
                apply_file_ops(repo, ops)?;
                run_git(repo, &["add", "."])?;
                run_git(repo, &["commit", "--allow-empty", "-m", message])?;
            }
            let head = CommitId(rev_parse_head(repo)?);
            entries.push(QueueEntry {
                id: pr.id.clone(),
                head,
            });
        }
        run_git(repo, &["checkout", "-q", "main"])?;
        Ok(MergeQueueFixture {
            dir,
            base,
            entries,
            prs: self.prs,
        })
    }
}

/// Predicate that fails when any file matching `{prefix}*.txt` exists in the
/// current checkout. Used for independent-regression fixtures.
pub fn fail_if_any_marker_script(shell: ShellKind, prefix: &str) -> String {
    match shell {
        ShellKind::PosixSh => {
            format!("for f in '{prefix}'*.txt; do if [ -e \"$f\" ]; then exit 1; fi; done; exit 0")
        }
        _ => format!(
            "if (Get-ChildItem -Name '{prefix}*.txt' -ErrorAction SilentlyContinue) {{ exit 1 }} else {{ exit 0 }}"
        ),
    }
}

/// Predicate that fails only when every named file exists in the checkout.
/// Used for interaction fixtures where each PR creates one required gate file.
pub fn fail_if_all_markers_script(shell: ShellKind, names: &[String]) -> String {
    match shell {
        ShellKind::PosixSh => {
            let tests = names
                .iter()
                .map(|name| format!("[ -e '{name}' ]"))
                .collect::<Vec<_>>()
                .join(" && ");
            format!("if {tests}; then exit 1; else exit 0; fi")
        }
        _ => {
            let tests = names
                .iter()
                .map(|name| format!("(Test-Path '{name}')"))
                .collect::<Vec<_>>()
                .join(" -and ");
            format!("if ({tests}) {{ exit 1 }} else {{ exit 0 }}")
        }
    }
}
