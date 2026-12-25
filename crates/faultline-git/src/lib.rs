mod scratch;

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use faultline_ports::{CheckoutPort, HistoryPort, QueueIntegrationPort};
use faultline_types::{
    ChangeStatus, CheckedOutRevision, CommitId, FaultlineError, HistoryMode, IntegrationStrategy,
    PathChange, QueueEntry, Result, RevisionSequence, RevisionSpec,
};
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static WORKTREE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A crash can leave a child running briefly after the file lock is
/// released. Even unlocked records wait longer than the longest probe.
const OWNED_WORKTREE_GRACE: Duration =
    Duration::from_secs(faultline_types::MAX_PROBE_TIMEOUT_SECONDS + 60 * 60);

/// Settings for populating a probe checkout: repository hooks must not alter
/// or veto the tree, and the user's sparse-checkout cone must not hide files
/// of the probed commit. `-c` affects only the one command.
const CHECKOUT_SETTINGS: [&str; 6] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.sparseCheckout=false",
    "-c",
    "core.fsmonitor=false",
];

/// Every Git invocation starts here so that it acts on the repository found
/// from `dir`, whatever repository the caller's environment names.
fn git_command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(dir);
    for variable in faultline_ports::REPOSITORY_GIT_VARIABLES {
        command.env_remove(variable);
    }
    // Report and probe the object named by the recorded commit, even if
    // the operator has local replacement refs.
    command.env("GIT_NO_REPLACE_OBJECTS", "1");
    command
}

fn epoch_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[derive(Debug, Clone)]
pub struct GitAdapter {
    repo_root: PathBuf,
    scratch_root: PathBuf,
    submodule_warning_shown: Arc<AtomicBool>,
    leases: scratch::Leases,
}

impl GitAdapter {
    pub fn new(repo_root: impl Into<PathBuf>) -> Result<Self> {
        let repo_root = repo_root.into();
        Self::verify_git_available()?;
        let repo_root = Self::repository_root(&repo_root)?;
        let scratch_root = Self::prepare_scratch(&repo_root)?;
        Self::cleanup_stale_worktrees(&repo_root, &scratch_root);
        Ok(Self {
            repo_root,
            scratch_root,
            submodule_warning_shown: Arc::default(),
            leases: scratch::Leases::default(),
        })
    }

    fn verify_git_available() -> Result<()> {
        Command::new("git")
            .arg("--version")
            .output()
            .map_err(|err| FaultlineError::Git(format!("git binary not found on PATH: {err}")))?;
        Ok(())
    }

    /// Strip a Windows verbatim (`\\?\` or `\\?\UNC\`) prefix, returning the
    /// plain path. `std::canonicalize` produces verbatim paths, which Rust
    /// accepts but git-for-Windows rejects as arguments (EINVAL on creation).
    /// Operates on the raw wide-character units so non-UTF-8 paths survive
    /// unchanged when they carry no verbatim prefix.
    #[cfg(windows)]
    fn strip_verbatim_prefix(path: &Path) -> PathBuf {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        const VERBATIM: &[u16] = &[0x5C, 0x5C, 0x3F, 0x5C]; // `\\?\`
        const UNC: &[u16] = &[0x5C, 0x5C, 0x3F, 0x5C, 0x55, 0x4E, 0x43, 0x5C]; // `\\?\UNC\`
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if let Some(rest) = wide.strip_prefix(UNC) {
            // `\\?\UNC\server\share` -> `\\server\share`.
            let mut plain = vec![0x5C, 0x5C];
            plain.extend_from_slice(rest);
            return PathBuf::from(OsString::from_wide(&plain));
        }
        if let Some(rest) = wide.strip_prefix(VERBATIM) {
            return PathBuf::from(OsString::from_wide(rest));
        }
        path.to_path_buf()
    }

    #[cfg(not(windows))]
    fn strip_verbatim_prefix(path: &Path) -> PathBuf {
        path.to_path_buf()
    }

    fn repository_root(path: &Path) -> Result<PathBuf> {
        let output = git_command(path)
            .args(["rev-parse", "--is-inside-work-tree", "--show-cdup"])
            .output()
            .map_err(|err| {
                FaultlineError::Git(format!("not a git repository: {}: {err}", path.display()))
            })?;
        // Git prints only "../" components for --show-cdup, so even non-UTF-8
        // repository names stay in the original OS path.
        let stdout = std::str::from_utf8(&output.stdout)
            .map_err(|err| FaultlineError::Git(err.to_string()))?;
        let mut lines = stdout.lines();
        if !output.status.success() || lines.next() != Some("true") {
            return Err(FaultlineError::Git(format!(
                "not a git repository: {}",
                path.display()
            )));
        }
        let ascent = lines.next().ok_or_else(|| {
            FaultlineError::Git("git did not return the path to the worktree root".into())
        })?;
        // `canonicalize` resolves the `../` ascent against the filesystem,
        // but on Windows it returns a verbatim (`\\?\`) path that git itself
        // rejects (e.g. `git worktree add` fails with EINVAL). Strip the
        // prefix so every consumer — git arguments included — sees a path
        // the whole toolchain accepts. The join itself stays in OS-native
        // form, so non-UTF-8 repository names keep working.
        Ok(Self::strip_verbatim_prefix(
            &path.join(ascent).canonicalize()?,
        ))
    }

    fn git_bytes(&self, args: Vec<OsString>) -> Result<Vec<u8>> {
        let output = git_command(&self.repo_root)
            .args(args)
            .output()
            .map_err(|err| FaultlineError::Git(err.to_string()))?;

        if !output.status.success() {
            return Err(FaultlineError::Git(
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }

        Ok(output.stdout)
    }

    fn git_output(&self, args: Vec<OsString>) -> Result<String> {
        let bytes = self.git_bytes(args)?;
        // PathChange stores UTF-8 text. Replacing invalid bytes could merge
        // two different names and assign both to the same owner.
        let stdout = std::str::from_utf8(&bytes).map_err(|err| {
            FaultlineError::Git(format!(
                "cannot represent non-UTF-8 Git output in a report: {err}"
            ))
        })?;
        Ok(stdout.trim().to_owned())
    }

    fn git_status(&self, args: Vec<OsString>) -> Result<()> {
        self.git_bytes(args).map(|_| ())
    }

    fn resolve_revision(&self, spec: &RevisionSpec) -> Result<CommitId> {
        let verify = |expression: &str| {
            self.git_output(vec![
                OsString::from("rev-parse"),
                OsString::from("--verify"),
                OsString::from("--end-of-options"),
                OsString::from(expression),
            ])
        };
        // Suffixes on a :/message search are part of the search pattern.
        let object_id = verify(&spec.0)?;
        let commit_id = verify(&format!("{object_id}^{{commit}}"))?;
        Ok(CommitId(commit_id))
    }

    fn ensure_ancestor(&self, good: &CommitId, bad: &CommitId) -> Result<()> {
        self.git_status(vec![
            OsString::from("merge-base"),
            OsString::from("--is-ancestor"),
            OsString::from(good.0.clone()),
            OsString::from(bad.0.clone()),
        ])
        .map_err(|_| {
            FaultlineError::InvalidInput(format!(
                "good revision {} must be an ancestor of bad revision {}",
                good.0, bad.0
            ))
        })
    }

    fn unique_worktree_path(&self, commit: &CommitId) -> PathBuf {
        let counter = WORKTREE_COUNTER.fetch_add(1, Ordering::Relaxed);
        // No revision text becomes a path component. The reservation below
        // uses exclusive creation even if two processes choose the same name.
        use std::hash::{BuildHasher, RandomState};
        let nonce = RandomState::new().hash_one((&commit.0, std::process::id(), counter));
        self.scratch_root
            .join(format!("probe-{nonce:016x}-{counter}"))
    }

    /// Run a git command with deterministic author/committer identity and
    /// timestamps so synthetic queue states hash identically across runs.
    fn git_deterministic_output(&self, args: Vec<OsString>) -> Result<Output> {
        git_command(&self.repo_root)
            .args(args)
            .env("GIT_AUTHOR_NAME", "faultline")
            .env("GIT_AUTHOR_EMAIL", "faultline@local")
            .env("GIT_COMMITTER_NAME", "faultline")
            .env("GIT_COMMITTER_EMAIL", "faultline@local")
            .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
            .output()
            .map_err(|err| FaultlineError::Git(err.to_string()))
    }

    fn git_deterministic(&self, args: Vec<OsString>) -> Result<String> {
        let output = self.git_deterministic_output(args)?;
        if !output.status.success() {
            return Err(FaultlineError::Git(
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Read the last 90 days of history with one `git log`, starting at HEAD
    /// and keeping only the names in `paths`. The paths stay off the command line,
    /// which Windows limits to 32K characters, and the output is read as a
    /// stream because it names every file changed in the period.
    ///
    /// Skewed dates can list a parent before its child. `--topo-order` must not
    /// be used against that: with it, `--since` also drops the recent ancestors
    /// of an old commit.
    fn recent_changes<'a>(&self, paths: &HashSet<&'a str>) -> Result<Vec<LoggedCommit<'a>>> {
        let mut child = git_command(&self.repo_root)
            .args([
                "log",
                "--since=90 days ago",
                // Include the identity of parents outside the window. Git
                // omits diffs against parents with the merge's tree.
                "--boundary",
                // One record per parent that a merge differs from.
                "--diff-merges=separate",
                "--root",
                "--name-only",
                "-z",
                // The leading NUL marks a new record: file names are not empty.
                "--format=%x00%m%x00%H%x00%T%x00%P%x00%aN",
                // User settings must not change what is listed.
                "--no-renames",
                "--no-relative",
                "--ignore-submodules=none",
                "--no-show-signature",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            // Not captured, so a full pipe cannot block Git.
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|err| FaultlineError::Git(err.to_string()))?;
        let commits = match child.stdout.take() {
            Some(stdout) => parse_changes(BufReader::new(stdout), paths),
            None => Ok(Vec::new()),
        };
        let status = child
            .wait()
            .map_err(|err| FaultlineError::Git(err.to_string()))?;
        if !status.success() {
            return Err(FaultlineError::Git(format!("git log failed: {status}")));
        }
        commits.map_err(|err| FaultlineError::Git(err.to_string()))
    }
}

/// A commit from [`GitAdapter::recent_changes`].
struct LoggedCommit<'a> {
    boundary: bool,
    id: String,
    tree: String,
    /// One empty id for a root commit, which Git compares with an empty tree.
    parents: Vec<String>,
    author: String,
    /// Requested paths that differ from a parent, in parent order. Git leaves
    /// out parents whose tree is the same.
    changes: Vec<Vec<&'a str>>,
}

fn parse_changes<'a>(
    mut log: impl BufRead,
    paths: &HashSet<&'a str>,
) -> std::io::Result<Vec<LoggedCommit<'a>>> {
    let mut next_field = || -> std::io::Result<Option<Vec<u8>>> {
        let mut field = Vec::new();
        if log.read_until(0, &mut field)? == 0 {
            return Ok(None);
        }
        if field.last() == Some(&0) {
            field.pop();
        }
        Ok(Some(field))
    };
    let mut commits: Vec<LoggedCommit<'a>> = Vec::new();
    let mut first_name = false;
    while let Some(field) = next_field()? {
        if field.is_empty() {
            let mut header = || -> std::io::Result<String> {
                Ok(String::from_utf8_lossy(&next_field()?.unwrap_or_default()).into_owned())
            };
            let boundary = header()? == "-";
            let (id, tree, parents, author) = (header()?, header()?, header()?, header()?);
            if commits.last().is_none_or(|commit| commit.id != id) {
                commits.push(LoggedCommit {
                    boundary,
                    id,
                    tree,
                    parents: parents.split(' ').map(String::from).collect(),
                    author: author.trim().to_string(),
                    changes: Vec::new(),
                });
            }
            first_name = true;
        } else if let Some(commit) = commits.last_mut() {
            let mut name = field.as_slice();
            if first_name {
                // Git separates the names from the header with a line feed.
                name = name.strip_prefix(b"\n").unwrap_or(name);
                commit.changes.push(Vec::new());
                first_name = false;
            }
            let requested = std::str::from_utf8(name)
                .ok()
                .and_then(|name| paths.get(name));
            if let (Some(path), Some(changed)) = (requested, commit.changes.last_mut()) {
                changed.push(*path);
            }
        }
    }
    Ok(commits)
}

/// Count each author's commits per path as `git log -- <path>` lists them. At
/// a merge that command follows only the first parent whose version of the path
/// the merge kept, so commits whose work was discarded do not count. A merge
/// counts itself only when it kept no parent's version.
fn count_authors<'a, 'c>(
    commits: &'c [LoggedCommit<'a>],
    paths: HashSet<&'a str>,
) -> HashMap<&'a str, HashMap<&'c str, usize>> {
    let by_id: HashMap<&str, &'c LoggedCommit<'a>> = commits
        .iter()
        .map(|commit| (commit.id.as_str(), commit))
        .collect();
    let mut unvisited_children: HashMap<&str, usize> = HashMap::new();
    for parent in commits
        .iter()
        .filter(|commit| !commit.boundary)
        .flat_map(|commit| &commit.parents)
    {
        *unvisited_children.entry(parent).or_insert(0) += 1;
    }
    let mut counts: HashMap<&'a str, HashMap<&'c str, usize>> = HashMap::new();
    // Paths whose history reaches a commit not visited yet. A commit is ready
    // after all its children, so its set is complete when its turn comes.
    let mut reached: HashMap<&str, HashSet<&'a str>> = HashMap::new();
    let mut ready: Vec<&'c LoggedCommit<'a>> = Vec::new();
    if let Some(head) = commits.first() {
        reached.insert(&head.id, paths);
        ready.push(head);
    }
    while let Some(commit) = ready.pop() {
        // Boundary records supply tree identities only. Their authors and
        // ancestors fall outside the requested history.
        if commit.boundary {
            continue;
        }
        for parent in &commit.parents {
            if let Some(children) = unvisited_children.get_mut(parent.as_str()) {
                *children = children.saturating_sub(1);
                if *children == 0 {
                    ready.extend(by_id.get(parent.as_str()));
                }
            }
        }
        let Some(mut remaining) = reached.remove(commit.id.as_str()) else {
            continue;
        };
        // Compare the actual trees, including those at the cutoff.
        // The number of omitted diffs alone cannot identify their parents.
        let mut changes = commit.changes.iter();
        for parent in &commit.parents {
            let changed = if by_id
                .get(parent.as_str())
                .is_some_and(|p| p.tree == commit.tree)
            {
                None
            } else {
                changes.next()
            };
            let differing: HashSet<&'a str> = changed
                .into_iter()
                .flatten()
                .copied()
                .filter(|path| remaining.remove(path))
                .collect();
            reach(&mut reached, parent, remaining);
            remaining = differing;
        }
        for path in &remaining {
            if !commit.author.is_empty() {
                *counts
                    .entry(path)
                    .or_default()
                    .entry(&commit.author)
                    .or_insert(0) += 1;
            }
        }
        for parent in &commit.parents {
            reach(&mut reached, parent, remaining.clone());
        }
    }
    counts
}

/// Add `paths` to the set of `commit`, moving the smaller set so that a long
/// history does not copy every path at every commit.
fn reach<'c, 'a>(
    reached: &mut HashMap<&'c str, HashSet<&'a str>>,
    commit: &'c str,
    mut paths: HashSet<&'a str>,
) {
    match reached.entry(commit) {
        Entry::Vacant(entry) => {
            entry.insert(paths);
        }
        Entry::Occupied(mut entry) => {
            let known = entry.get_mut();
            if known.len() < paths.len() {
                std::mem::swap(known, &mut paths);
            }
            known.extend(paths);
        }
    }
}

// ---------------------------------------------------------------------------
// CODEOWNERS parsing (public for testability)
// ---------------------------------------------------------------------------

/// A single parsed CODEOWNERS rule: a gitignore-style pattern and its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeownersRule {
    pub pattern: String,
    pub owner: String,
}

/// Parse CODEOWNERS file content into a list of rules.
/// Lines starting with `#` are comments. Empty lines are ignored.
/// Each non-comment line is `<pattern> <owner> [<owner>...]`.
/// Malformed lines (no owner) are skipped with a warning.
pub fn parse_codeowners(content: &str) -> Vec<CodeownersRule> {
    let mut rules = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(pattern), Some(owner)) = (parts.next(), parts.next()) else {
            eprintln!("warning: malformed CODEOWNERS line (no owner): {trimmed}");
            continue;
        };
        rules.push(CodeownersRule {
            pattern: pattern.into(),
            owner: owner.into(),
        });
    }
    rules
}

/// Match a file path against a CODEOWNERS pattern.
/// Supports:
/// - `*` matches anything except `/`
/// - `**` matches everything including `/`
/// - Leading `/` anchors to repo root; without leading `/`, matches anywhere
/// - Trailing `/` matches directories (we treat as prefix match)
/// - Without a trailing `/`, a pattern whose last segment has no wildcard also
///   names a directory and owns everything below it (`docs/*` does not)
fn codeowners_pattern_matches(pattern: &str, path: &str) -> bool {
    let pat = pattern.trim();
    let p = path;

    if pat.is_empty() || p.is_empty() {
        return false;
    }

    // Handle trailing `/` — matches as a directory prefix
    let (pat_str, is_dir_pattern) = if let Some(stripped) = pat.strip_suffix('/') {
        (stripped, true)
    } else {
        (pat, false)
    };

    // Handle leading `/` — anchored to root
    let (pat_str, anchored) = if let Some(stripped) = pat_str.strip_prefix('/') {
        (stripped, true)
    } else {
        (pat_str, false)
    };

    let matches = |candidate: &str| {
        // A pattern without `/` matches a name at any depth.
        glob_match(pat_str, candidate)
            || (!anchored
                && !pat_str.contains('/')
                && glob_match(pat_str, candidate.rsplit('/').next().unwrap_or(candidate)))
    };
    if !is_dir_pattern && matches(p) {
        return true;
    }
    let last_segment = pat_str.rsplit('/').next().unwrap_or(pat_str);
    (is_dir_pattern || !last_segment.contains(['*', '?']))
        && p.match_indices('/')
            .any(|(end, _)| p.get(..end).is_some_and(matches))
}

/// Track which character prefixes of `text` match each successive token.
/// Each token takes one pass, including on a long run of wildcards. No
/// recursion or indexing into a potentially multibyte file name is needed.
fn glob_match(mut pattern: &str, text: &str) -> bool {
    if !pattern.contains(['*', '?']) {
        return pattern == text;
    }
    let mut empty = true;
    let mut prefixes = vec![false; text.chars().count()];
    while let Some(token) = pattern.chars().next() {
        if let Some(rest) = pattern.strip_prefix("**/") {
            // This token can consume zero or more complete directories.
            // It cannot stop inside a name, e.g. **/logs in catalogs/.
            let mut reachable = empty;
            for (matched, ch) in prefixes.iter_mut().zip(text.chars()) {
                let before = *matched;
                *matched |= reachable && ch == '/';
                reachable |= before;
            }
            pattern = rest;
        } else if let Some(rest) = pattern.strip_prefix('*') {
            let across_directories = rest.starts_with('*');
            let mut previous = empty;
            for (matched, ch) in prefixes.iter_mut().zip(text.chars()) {
                *matched |= previous && (across_directories || ch != '/');
                previous = *matched;
            }
            pattern = rest.strip_prefix('*').unwrap_or(rest);
        } else {
            let mut previous = std::mem::take(&mut empty);
            for (matched, ch) in prefixes.iter_mut().zip(text.chars()) {
                let accepts = if token == '?' { ch != '/' } else { token == ch };
                previous = std::mem::replace(matched, previous && accepts);
            }
            let mut chars = pattern.chars();
            chars.next();
            pattern = chars.as_str();
        }
    }
    prefixes.last().copied().unwrap_or(empty)
}

/// Given parsed CODEOWNERS rules and a file path, return the matching owner.
/// CODEOWNERS uses LAST-match-wins semantics.
pub fn match_codeowners(rules: &[CodeownersRule], path: &str) -> Option<String> {
    let mut matched_owner: Option<String> = None;
    for rule in rules {
        if codeowners_pattern_matches(&rule.pattern, path) {
            matched_owner = Some(rule.owner.clone());
        }
    }
    matched_owner
}

impl HistoryPort for GitAdapter {
    fn linearize(
        &self,
        good: &RevisionSpec,
        bad: &RevisionSpec,
        mode: HistoryMode,
    ) -> Result<RevisionSequence> {
        let good_resolved = self.resolve_revision(good)?;
        let bad_resolved = self.resolve_revision(bad)?;
        self.ensure_ancestor(&good_resolved, &bad_resolved)?;

        let traversal = match mode {
            HistoryMode::AncestryPath => "--ancestry-path",
            HistoryMode::FirstParent => "--first-parent",
        };
        let range = format!("{}..{}", good_resolved.0, bad_resolved.0);
        // Read each commit's own parent IDs. Asking rev-list for --parents
        // enables parent rewriting, which can hide gaps in a filtered walk.
        let args = [
            "rev-list",
            "--reverse",
            "--topo-order",
            "--no-commit-header",
            "--format=%H %P",
            traversal,
            &range,
            "--",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();

        let output = self.git_output(args)?;
        let mut revisions = vec![good_resolved.clone()];
        let mut previous = good_resolved.0.as_str();
        for line in output.lines() {
            let mut fields = line.split_whitespace();
            let Some(commit) = fields.next() else {
                continue;
            };
            match mode {
                HistoryMode::AncestryPath if !fields.any(|parent| parent == previous) => {
                    return Err(FaultlineError::InvalidInput(format!(
                        "ambiguous ancestry path: {previous} is not a parent of {commit}. \
                         Use --first-parent with a good revision on that chain."
                    )));
                }
                HistoryMode::FirstParent if fields.next() != Some(previous) => {
                    return Err(FaultlineError::InvalidInput(format!(
                        "good revision {} must be on the first-parent chain of bad revision {}",
                        good_resolved.0, bad_resolved.0
                    )));
                }
                _ => {}
            }
            revisions.push(CommitId(commit.to_string()));
            previous = commit;
        }

        if revisions.len() < 2 || previous != bad_resolved.0 {
            return Err(FaultlineError::InvalidInput(
                "history range must contain distinct good and bad endpoints".to_string(),
            ));
        }

        Ok(RevisionSequence { revisions })
    }

    fn changed_paths(&self, from: &CommitId, to: &CommitId) -> Result<Vec<PathChange>> {
        let output = self.git_output(vec![
            OsString::from("diff"),
            OsString::from("--name-status"),
            // Without -z, Git C-quotes non-ASCII and special characters.
            OsString::from("-z"),
            OsString::from(from.0.clone()),
            OsString::from(to.0.clone()),
        ])?;
        let mut changes = Vec::new();
        let mut fields = output.split('\0');
        while let Some(status_code) = fields.next().filter(|code| !code.is_empty()) {
            let status = if status_code.starts_with('A') {
                ChangeStatus::Added
            } else if status_code.starts_with('M') {
                ChangeStatus::Modified
            } else if status_code.starts_with('D') {
                ChangeStatus::Deleted
            } else if status_code.starts_with('R') {
                ChangeStatus::Renamed
            } else if status_code.starts_with('C') {
                ChangeStatus::Unknown
            } else if status_code.starts_with('T') {
                ChangeStatus::TypeChanged
            } else {
                ChangeStatus::Unknown
            };
            let mut path = fields.next().unwrap_or_default();
            // Rename (R###) and copy (C###) entries have two paths, source
            // then destination. Use the destination path for both.
            if status_code.starts_with(['R', 'C']) {
                path = fields.next().unwrap_or(path);
            }
            if !path.is_empty() {
                changes.push(PathChange {
                    status,
                    path: path.to_string(),
                });
            }
        }
        Ok(changes)
    }

    fn codeowners_for_paths(&self, paths: &[String]) -> Result<HashMap<String, Option<String>>> {
        // Try .github/CODEOWNERS first, then CODEOWNERS at repo root
        let candidates = [
            self.repo_root.join(".github").join("CODEOWNERS"),
            self.repo_root.join("CODEOWNERS"),
        ];

        let content = candidates.iter().find_map(|p| fs::read_to_string(p).ok());

        let rules = match content {
            Some(text) => parse_codeowners(&text),
            None => {
                // No CODEOWNERS file — return empty map
                return Ok(HashMap::new());
            }
        };

        let mut result = HashMap::new();
        for path in paths {
            let owner = match_codeowners(&rules, path);
            result.insert(path.clone(), owner);
        }
        Ok(result)
    }

    fn blame_frequency(&self, paths: &[String]) -> Result<HashMap<String, Option<String>>> {
        if paths.is_empty() {
            return Ok(HashMap::new());
        }
        let requested: HashSet<&str> = paths.iter().map(String::as_str).collect();
        let commits = self.recent_changes(&requested).unwrap_or_else(|err| {
            eprintln!("warning: git log for blame frequency failed: {err}");
            Vec::new()
        });
        let counts = count_authors(&commits, requested);
        Ok(paths
            .iter()
            .map(|path| {
                let author = counts
                    .get(path.as_str())
                    .into_iter()
                    .flatten()
                    // Break ties by name so the same history always yields the same hint.
                    .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
                    .map(|(name, _)| name.to_string());
                (path.clone(), author)
            })
            .collect())
    }

    fn resolved_repo_root(&self) -> Option<PathBuf> {
        Some(self.repo_root.clone())
    }
}

impl GitAdapter {
    fn merge_tree(
        &self,
        left: &CommitId,
        right: &CommitId,
        merge_base: Option<&CommitId>,
        label: &str,
        state: &CommitId,
    ) -> Result<String> {
        let mut args = ["-c", "core.quotePath=false", "merge-tree", "--write-tree"]
            .map(OsString::from)
            .to_vec();
        if let Some(base) = merge_base {
            args.push(OsString::from(format!("--merge-base={}", base.0)));
        }
        args.push(OsString::from(left.0.clone()));
        args.push(OsString::from(right.0.clone()));
        let output = self.git_deterministic_output(args)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        // A conflict exits 1 after printing the partly merged tree. A missing
        // commit also exits 1 but prints no tree, so it is a Git failure.
        if output.status.code() == Some(1) && !stdout.trim().is_empty() {
            let (_, messages) = stdout.split_once("\n\n").unwrap_or(("", &stdout));
            return Err(FaultlineError::Integration(format!(
                "entry '{label}' cannot be integrated onto queue state {}: {}",
                state.0,
                messages.trim().lines().collect::<Vec<_>>().join("; ")
            )));
        }
        if !output.status.success() {
            return Err(FaultlineError::Git(format!(
                "cannot merge {} for entry '{label}' onto queue state {}: {} \
                 (queue commands need Git 2.38 or later, 2.40 for the rebase strategy, \
                 and every queued commit and its history present locally)",
                right.0,
                state.0,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let tree = stdout.lines().next().unwrap_or_default().trim().to_string();
        if tree.is_empty() {
            return Err(FaultlineError::Integration(format!(
                "entry '{label}' produced no merged tree"
            )));
        }
        Ok(tree)
    }

    fn commit_state(&self, tree: &str, parents: &[CommitId], message: String) -> Result<CommitId> {
        let mut args = vec![OsString::from("commit-tree"), OsString::from(tree)];
        for parent in parents {
            args.push(OsString::from("-p"));
            args.push(OsString::from(parent.0.clone()));
        }
        args.push(OsString::from("-m"));
        args.push(OsString::from(message));
        Ok(CommitId(self.git_deterministic(args)?))
    }

    fn commit_range(&self, base: &CommitId, head: &CommitId) -> Result<Vec<CommitId>> {
        let merge_base = self
            .git_deterministic(vec![
                OsString::from("merge-base"),
                OsString::from(base.0.clone()),
                OsString::from(head.0.clone()),
            ])
            .map_err(|err| {
                FaultlineError::Git(format!(
                    "no common history between queue base {} and head {} \
                     (are both commits and their history present locally?): {err}",
                    base.0, head.0
                ))
            })?;
        let output = self.git_deterministic(vec![
            OsString::from("rev-list"),
            OsString::from("--reverse"),
            OsString::from("--first-parent"),
            OsString::from(format!("{merge_base}..{}", head.0)),
        ])?;
        Ok(output
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| CommitId(line.trim().to_string()))
            .collect())
    }
}

impl QueueIntegrationPort for GitAdapter {
    fn integrate(&self, base: &CommitId, entries: &[QueueEntry]) -> Result<Vec<CommitId>> {
        self.integrate_with_strategy(base, entries, IntegrationStrategy::Squash)
    }

    fn integrate_with_strategy(
        &self,
        base: &CommitId,
        entries: &[QueueEntry],
        strategy: IntegrationStrategy,
    ) -> Result<Vec<CommitId>> {
        let mut parent = base.clone();
        let mut states = Vec::with_capacity(entries.len());
        for entry in entries {
            match strategy {
                IntegrationStrategy::Squash => {
                    let tree = self.merge_tree(&parent, &entry.head, None, &entry.id, &parent)?;
                    let commit = self.commit_state(
                        &tree,
                        &[parent.clone()],
                        format!("faultline queue: {}", entry.id),
                    )?;
                    states.push(commit.clone());
                    parent = commit;
                }
                IntegrationStrategy::Merge => {
                    let tree = self.merge_tree(&parent, &entry.head, None, &entry.id, &parent)?;
                    let commit = self.commit_state(
                        &tree,
                        &[parent.clone(), entry.head.clone()],
                        format!("faultline queue: {} (merge)", entry.id),
                    )?;
                    states.push(commit.clone());
                    parent = commit;
                }
                IntegrationStrategy::Rebase => {
                    let commits = self.commit_range(base, &entry.head)?;
                    if commits.is_empty() {
                        let tree =
                            self.merge_tree(&parent, &entry.head, None, &entry.id, &parent)?;
                        let commit = self.commit_state(
                            &tree,
                            &[parent.clone()],
                            format!("faultline queue: {} (rebase)", entry.id),
                        )?;
                        states.push(commit.clone());
                        parent = commit;
                        continue;
                    }
                    for commit in &commits {
                        let parent_of_commit = self.git_deterministic(vec![
                            OsString::from("rev-parse"),
                            OsString::from(format!("{}^{{commit}}", commit.0)),
                        ])?;
                        let parent_commit = CommitId(parent_of_commit);
                        let merge_base = self.git_deterministic(vec![
                            OsString::from("rev-parse"),
                            OsString::from(format!("{}^1", parent_commit.0)),
                        ])?;
                        let merge_base = CommitId(merge_base);
                        let tree = self.merge_tree(
                            &parent,
                            &parent_commit,
                            Some(&merge_base),
                            &entry.id,
                            &parent,
                        )?;
                        let rebased = self.commit_state(
                            &tree,
                            &[parent.clone()],
                            format!("faultline queue: {} (rebase {})", entry.id, commit.0),
                        )?;
                        parent = rebased;
                    }
                    states.push(parent.clone());
                }
            }
        }
        Ok(states)
    }

    fn tree_id(&self, commit: &CommitId) -> Result<CommitId> {
        let tree = self.git_output(vec![
            OsString::from("rev-parse"),
            OsString::from("--verify"),
            OsString::from("--end-of-options"),
            // A bare tree object cannot attest to a failed merge-group commit.
            OsString::from(format!("{}^{{commit}}^{{tree}}", commit.0)),
        ])?;
        Ok(CommitId(tree))
    }
}

impl GitAdapter {
    /// Git 2.54 also reads hooks from configuration. Clear each event list
    /// for this command only. Resolve includes in the target context each
    /// time: a linked worktree can have different config from its parent.
    fn checkout_settings(&self, mut context: Vec<OsString>) -> Result<Vec<OsString>> {
        context.extend(CHECKOUT_SETTINGS.map(OsString::from));
        let names = self.git_bytes(
            context
                .iter()
                .cloned()
                .chain(["config", "--null", "--name-only", "--list"].map(OsString::from))
                .collect(),
        )?;
        let mut seen = HashSet::new();
        for raw in names.split(|&byte| byte == 0) {
            // An unrelated branch or remote name may be arbitrary bytes.
            if raw.starts_with(b"hook.") && raw.ends_with(b".event") && seen.insert(raw) {
                let key = std::str::from_utf8(raw).map_err(|error| {
                    FaultlineError::Git(format!(
                        "cannot safely disable a non-UTF-8 Git hook: {error}"
                    ))
                })?;
                if key.contains('=') || key.contains(['\r', '\n']) {
                    return Err(FaultlineError::Git(
                        "cannot safely disable a configured Git hook".to_owned(),
                    ));
                }
                context.extend([OsString::from("-c"), OsString::from(format!("{key}="))]);
            }
        }
        Ok(context)
    }

    fn populate_checkout(&self, checkout: &CheckedOutRevision) -> Result<()> {
        // Register first so the reset below can use the new worktree's config.
        let mut add = self.checkout_settings(Vec::new())?;
        add.extend(["worktree", "add", "--no-checkout", "--detach", "--"].map(OsString::from));
        add.push(checkout.path.as_os_str().to_os_string());
        add.push(OsString::from(checkout.commit.0.clone()));
        self.git_status(add)?;
        self.bind_registration(checkout)?;

        // Then fill it as `worktree add` does. Naming the directories, as Git
        // does internally, avoids an ownership check on the new directory.
        let mut git_dir = OsString::from("--git-dir=");
        git_dir.push(checkout.path.join(".git"));
        let mut work_tree = OsString::from("--work-tree=");
        work_tree.push(&checkout.path);
        let mut reset = self.checkout_settings(vec![git_dir, work_tree])?;
        reset.extend(["reset", "--hard", "--quiet", "--no-recurse-submodules"].map(OsString::from));
        self.git_status(reset)
    }
}

impl CheckoutPort for GitAdapter {
    fn checkout_revision(&self, commit: &CommitId) -> Result<CheckedOutRevision> {
        let worktree_path = self.unique_worktree_path(commit);
        let checkout = CheckedOutRevision {
            commit: commit.clone(),
            path: worktree_path,
        };
        self.reserve(&checkout)?;
        if let Err(err) = self.populate_checkout(&checkout) {
            if let Err(cleanup) = self.cleanup_checkout(&checkout) {
                return Err(FaultlineError::Git(format!(
                    "{err}. Checkout cleanup failed: {cleanup}"
                )));
            }
            return Err(err);
        }
        // Submodules stay empty. Say so, because a predicate that needs one
        // fails from the commit that introduced it, not from the regression.
        if checkout.path.join(".gitmodules").is_file()
            && !self.submodule_warning_shown.swap(true, Ordering::Relaxed)
        {
            eprintln!(
                "warning: {} has submodules, which are not populated in probe checkouts; \
                 a predicate that needs them must initialize them itself and exit 125 \
                 if that fails",
                commit.0
            );
        }
        Ok(checkout)
    }

    fn cleanup_checkout(&self, checkout: &CheckedOutRevision) -> Result<()> {
        self.release(checkout)
    }
}

#[cfg(test)]
mod test_support {
    use std::path::Path;

    pub(super) type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    pub(super) fn git_cmd(dir: &Path, args: &[&str]) -> TestResult<String> {
        let out = super::git_command(dir).args(args).output()?;
        if !out.status.success() {
            return Err(format!(
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(out.stdout)?.trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::TestResult;
    use super::test_support::git_cmd;
    use super::*;
    use proptest::prelude::*;

    // Feature: v01-release-train, Property 19: Worktree Path Uniqueness
    // **Validates: Requirements 9.4**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_worktree_path_uniqueness(
            sha_a in "[a-f0-9]{8,40}",
            sha_b in "[a-f0-9]{8,40}",
        ) {
            let tmp = tempfile::tempdir()?;
            let adapter = GitAdapter {
                repo_root: tmp.path().to_path_buf(),
                scratch_root: tmp.path().join("scratch"),
                submodule_warning_shown: Arc::default(),
            leases: scratch::Leases::default(),
            };

            let commit_a = CommitId(sha_a);
            let commit_b = CommitId(sha_b);

            let path_a = adapter.unique_worktree_path(&commit_a);
            let path_b = adapter.unique_worktree_path(&commit_b);

            prop_assert_ne!(path_a, path_b, "two calls to unique_worktree_path must return distinct paths, even for the same commit");
        }
    }

    // Feature: v01-product-sharpening, Property 55: CODEOWNERS parser determinism
    // **Validates: Requirements 1.3**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_codeowners_parser_determinism(
            lines in prop::collection::vec(
                (
                    prop_oneof![
                        Just("*".to_string()),
                        Just("*.rs".to_string()),
                        Just("*.js".to_string()),
                        Just("src/".to_string()),
                        Just("/docs/".to_string()),
                        Just("**/*.py".to_string()),
                        "[a-z/.*]{1,20}".prop_map(|s| s),
                    ],
                    prop_oneof![
                        Just("@team-alpha".to_string()),
                        Just("@team-beta".to_string()),
                        Just("user@example.com".to_string()),
                        "@[a-z]{1,8}".prop_map(|s| s),
                    ],
                ),
                0..15,
            ),
            paths in prop::collection::vec("[a-z][a-z0-9/._]{0,25}", 1..10),
        ) {
            // Build CODEOWNERS content from generated lines
            let content: String = lines
                .iter()
                .map(|(pattern, owner)| format!("{} {}", pattern, owner))
                .collect::<Vec<_>>()
                .join("\n");

            // Parse twice and match each path twice — results must be identical
            let rules_a = parse_codeowners(&content);
            let rules_b = parse_codeowners(&content);
            prop_assert_eq!(&rules_a, &rules_b, "parsing the same content must produce identical rules");

            for path in &paths {
                let owner_a = match_codeowners(&rules_a, path);
                let owner_b = match_codeowners(&rules_b, path);
                prop_assert_eq!(
                    &owner_a, &owner_b,
                    "matching path '{}' must produce deterministic results", path
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // CODEOWNERS unit tests
    // -----------------------------------------------------------------------

    #[test]
    fn codeowners_parse_valid_file() {
        let content =
            "# Comment line\n\n*.rs @rust-team\n/docs/ @docs-team\nsrc/lib.rs user@example.com\n";
        let rules = parse_codeowners(content);
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].pattern, "*.rs");
        assert_eq!(rules[0].owner, "@rust-team");
        assert_eq!(rules[1].pattern, "/docs/");
        assert_eq!(rules[1].owner, "@docs-team");
        assert_eq!(rules[2].pattern, "src/lib.rs");
        assert_eq!(rules[2].owner, "user@example.com");
    }

    #[test]
    fn codeowners_parse_empty_file() {
        let rules = parse_codeowners("");
        assert!(rules.is_empty());
    }

    #[test]
    fn codeowners_parse_comments_only() {
        let rules = parse_codeowners("# just a comment\n# another\n");
        assert!(rules.is_empty());
    }

    #[test]
    fn codeowners_parse_malformed_line_skipped() {
        let content = "*.rs @team\nmalformed-no-owner\n*.js @js-team\n";
        let rules = parse_codeowners(content);
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern, "*.rs");
        assert_eq!(rules[1].pattern, "*.js");
    }

    #[test]
    fn codeowners_last_match_wins() {
        let content = "* @default\n*.rs @rust-team\n";
        let rules = parse_codeowners(content);
        // For a .rs file, the last matching rule should win
        let owner = match_codeowners(&rules, "src/main.rs");
        assert_eq!(owner, Some("@rust-team".to_string()));
    }

    #[test]
    fn codeowners_wildcard_matches_all() {
        let content = "* @default-owner\n";
        let rules = parse_codeowners(content);
        assert_eq!(
            match_codeowners(&rules, "anything.txt"),
            Some("@default-owner".to_string())
        );
        assert_eq!(
            match_codeowners(&rules, "src/deep/file.rs"),
            Some("@default-owner".to_string())
        );
    }

    #[test]
    fn codeowners_directory_pattern() {
        let content = "/docs/ @docs-team\n";
        let rules = parse_codeowners(content);
        assert_eq!(
            match_codeowners(&rules, "docs/readme.md"),
            Some("@docs-team".to_string())
        );
        assert_eq!(match_codeowners(&rules, "src/main.rs"), None);
    }

    #[test]
    fn codeowners_directory_without_trailing_slash_owns_its_contents() -> TestResult {
        let owner = |pattern: &str, path: &str| {
            let rules = parse_codeowners(&format!("* @default\n{pattern} @team\n"));
            match_codeowners(&rules, path)
        };
        for (pattern, path, matches) in [
            ("/crates/payments", "crates/payments/src/lib.rs", true),
            ("crates/payments", "crates/payments/src/lib.rs", true),
            ("/crates/*/src", "crates/payments/src/a/b.rs", true),
            ("docs", "docs/guide.md", true),
            ("docs", "crates/x/docs/deep/guide.md", true),
            ("**/logs", "build/logs/today/a.txt", true),
            ("**/logs", "logs/guide.md", true),
            ("**/logs", "catalogs/guide.md", false),
            ("build/**/logs", "build/catalogs/guide.md", false),
            ("build/**/logs", "build/logs/guide.md", true),
            ("**/logs/", "tools/logs/guide.md", true),
            ("**/logs/", "tools/catalogs/guide.md", false),
            ("crates/?/docs", "crates/é/docs/guide.md", true),
            ("docs", " docs/guide.md", false),
            ("/crates/payments", "crates/payments2/src/lib.rs", false),
            ("/docs", "crates/x/docs/guide.md", false),
            ("docs/*", "docs/a.md", true),
            ("docs/*", "docs/a/b.md", false),
        ] {
            let expected = if matches { "@team" } else { "@default" };
            let actual = owner(pattern, path);
            faultline_fixtures::ensure_eq!(
                actual.as_deref(),
                Some(expected),
                "pattern {pattern} against {path}"
            );
        }
        Ok(())
    }

    #[test]
    fn codeowners_doublestar_pattern() {
        let content = "**/*.py @python-team\n";
        let rules = parse_codeowners(content);
        assert_eq!(
            match_codeowners(&rules, "scripts/test.py"),
            Some("@python-team".to_string())
        );
        assert_eq!(
            match_codeowners(&rules, "deep/nested/dir/file.py"),
            Some("@python-team".to_string())
        );
        assert_eq!(
            match_codeowners(&rules, "test.py"),
            Some("@python-team".to_string())
        );
    }

    #[test]
    fn codeowners_no_match_returns_none() {
        let content = "*.rs @rust-team\n";
        let rules = parse_codeowners(content);
        assert_eq!(match_codeowners(&rules, "readme.md"), None);
    }

    #[test]
    fn canonical_root_and_checkout_from_nested_paths()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let cwd = std::env::current_dir()?;
        let tmp = tempfile::Builder::new()
            .prefix("git root ")
            .tempdir_in(&cwd)?;
        // The adapter strips the Windows verbatim (`\\?\`) prefix that
        // `canonicalize` produces, because git rejects it; expect the same
        // normalized root here so the comparison is meaningful on Windows.
        let root = GitAdapter::strip_verbatim_prefix(&tmp.path().canonicalize()?);
        let nested = tmp.path().join("one").join("two");
        fs::create_dir_all(&nested)?;
        git_cmd(tmp.path(), &["init"])?;
        fs::write(tmp.path().join("marker"), "tracked")?;
        git_cmd(tmp.path(), &["add", "marker"])?;
        git_cmd(
            tmp.path(),
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "initial",
            ],
        )?;
        let head = CommitId(git_cmd(tmp.path(), &["rev-parse", "HEAD"])?);
        for input in [
            tmp.path().strip_prefix(&cwd)?,
            nested.strip_prefix(&cwd)?,
            tmp.path(),
            nested.as_path(),
        ] {
            let adapter = GitAdapter::new(input)?;
            assert_eq!(adapter.repo_root, root);
            let checkout = adapter.checkout_revision(&head)?;
            assert!(checkout.path.is_absolute());
            assert!(checkout.path.starts_with(root.join(".faultline/scratch")));
            assert_eq!(fs::read_to_string(checkout.path.join("marker"))?, "tracked");
            adapter.cleanup_checkout(&checkout)?;
            assert!(!checkout.path.exists());
        }
        Ok(())
    }

    #[test]
    fn changed_paths_detects_add_modify_delete_rename() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();

        // Init repo with an initial commit containing two files.
        git_cmd(repo, &["init"])?;
        git_cmd(repo, &["config", "user.email", "test@test.com"])?;
        git_cmd(repo, &["config", "user.name", "Test"])?;

        std::fs::write(repo.join("keep.txt"), "keep")?;
        std::fs::write(repo.join("to_modify.txt"), "original")?;
        std::fs::write(repo.join("to_delete.txt"), "delete me")?;
        std::fs::write(repo.join("to_rename.txt"), "rename me")?;
        git_cmd(repo, &["add", "."])?;
        git_cmd(repo, &["commit", "-m", "initial"])?;
        let from_sha = git_cmd(repo, &["rev-parse", "HEAD"])?;

        // Second commit: add, modify, delete, rename.
        std::fs::write(repo.join("added.txt"), "new file")?;
        std::fs::write(repo.join("to_modify.txt"), "changed")?;
        std::fs::remove_file(repo.join("to_delete.txt"))?;
        std::fs::rename(repo.join("to_rename.txt"), repo.join("renamed.txt"))?;
        git_cmd(repo, &["add", "."])?;
        git_cmd(repo, &["commit", "-m", "changes"])?;
        let to_sha = git_cmd(repo, &["rev-parse", "HEAD"])?;

        let adapter = GitAdapter::new(repo)?;
        let changes = adapter.changed_paths(&CommitId(from_sha), &CommitId(to_sha))?;

        // Verify we got the expected changes.
        let added: Vec<_> = changes
            .iter()
            .filter(|c| c.status == ChangeStatus::Added)
            .collect();
        assert!(
            added.iter().any(|c| c.path == "added.txt"),
            "should detect added.txt, got: {:?}",
            added
        );

        let modified: Vec<_> = changes
            .iter()
            .filter(|c| c.status == ChangeStatus::Modified)
            .collect();
        assert!(
            modified.iter().any(|c| c.path == "to_modify.txt"),
            "should detect to_modify.txt as modified, got: {:?}",
            modified
        );

        let deleted: Vec<_> = changes
            .iter()
            .filter(|c| c.status == ChangeStatus::Deleted)
            .collect();
        assert!(
            deleted.iter().any(|c| c.path == "to_delete.txt"),
            "should detect to_delete.txt as deleted, got: {:?}",
            deleted
        );

        // Rename detection: git may detect as rename (R) or as delete+add.
        // If detected as rename, the path should be the destination.
        let renamed: Vec<_> = changes
            .iter()
            .filter(|c| c.status == ChangeStatus::Renamed)
            .collect();
        if !renamed.is_empty() {
            assert!(
                renamed.iter().any(|c| c.path == "renamed.txt"),
                "rename entry should use destination path, got: {:?}",
                renamed
            );
        }
        Ok(())
    }

    #[test]
    fn changed_paths_reports_non_ascii_names_verbatim() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();
        git_cmd(repo, &["init"])?;
        git_cmd(repo, &["config", "user.email", "test@test.com"])?;
        git_cmd(repo, &["config", "user.name", "Test"])?;
        fs::create_dir_all(repo.join("scripts"))?;
        fs::write(
            repo.join("naïve.txt"),
            "a line that is kept by the rename\n",
        )?;
        git_cmd(repo, &["add", "."])?;
        git_cmd(repo, &["commit", "-m", "initial"])?;
        let from = CommitId(git_cmd(repo, &["rev-parse", "HEAD"])?);

        fs::write(repo.join("scripts/déploy.sh"), "echo hi\n")?;
        let mut expected = vec![
            PathChange {
                status: ChangeStatus::Renamed,
                path: "éclair.txt".into(),
            },
            PathChange {
                status: ChangeStatus::Added,
                path: "scripts/déploy.sh".into(),
            },
        ];
        // Windows does not allow these characters in file names.
        #[cfg(unix)]
        {
            fs::write(repo.join("tab\t\"quote\".txt"), "special\n")?;
            expected.push(PathChange {
                status: ChangeStatus::Added,
                path: "tab\t\"quote\".txt".into(),
            });
        }
        fs::rename(repo.join("naïve.txt"), repo.join("éclair.txt"))?;
        git_cmd(repo, &["add", "."])?;
        git_cmd(repo, &["commit", "-m", "changes"])?;
        let to = CommitId(git_cmd(repo, &["rev-parse", "HEAD"])?);

        let mut changes = GitAdapter::new(repo)?.changed_paths(&from, &to)?;
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        expected.sort_by(|a, b| a.path.cmp(&b.path));
        faultline_fixtures::ensure_eq!(changes, expected);
        Ok(())
    }

    #[test]
    fn changed_paths_refuses_lossy_file_names() -> TestResult {
        use std::io::Write;
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();
        git_cmd(repo, &["init"])?;
        git_cmd(repo, &["config", "user.email", "test@test.com"])?;
        git_cmd(repo, &["config", "user.name", "Test"])?;
        git_cmd(repo, &["commit", "--allow-empty", "-m", "initial"])?;
        let from = CommitId(git_cmd(repo, &["rev-parse", "HEAD"])?);
        // Write tree records directly. Host filesystems need not accept these names.
        let blob = git_cmd(repo, &["hash-object", "-w", "--stdin"])?;
        let mut child = git_command(repo)
            .args(["mktree", "-z"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut tree = child.stdin.take().ok_or("mktree needs stdin")?;
        for name in [b"file-\xfe", b"file-\xff"] {
            write!(tree, "100644 blob {blob}\t")?;
            tree.write_all(name)?;
            tree.write_all(&[0])?;
        }
        drop(tree);
        let result = child.wait_with_output()?;
        faultline_fixtures::ensure!(result.status.success(), "mktree failed");
        let tree_id = String::from_utf8(result.stdout)?;
        let to = CommitId(git_cmd(
            repo,
            &[
                "commit-tree",
                tree_id.trim(),
                "-p",
                &from.0,
                "-m",
                "raw paths",
            ],
        )?);
        let result = GitAdapter::new(repo)?.changed_paths(&from, &to);
        faultline_fixtures::ensure!(
            matches!(&result, Err(FaultlineError::Git(message)) if message.contains("UTF-8")),
            "a lossy diff cannot identify the two paths: {result:?}"
        );
        Ok(())
    }

    #[test]
    fn changed_paths_empty_diff_returns_empty_vec() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();

        git_cmd(repo, &["init"])?;
        git_cmd(repo, &["config", "user.email", "test@test.com"])?;
        git_cmd(repo, &["config", "user.name", "Test"])?;
        std::fs::write(repo.join("file.txt"), "content")?;
        git_cmd(repo, &["add", "."])?;
        git_cmd(repo, &["commit", "-m", "initial"])?;
        let sha = git_cmd(repo, &["rev-parse", "HEAD"])?;

        let adapter = GitAdapter::new(repo)?;
        let changes = adapter.changed_paths(&CommitId(sha.clone()), &CommitId(sha))?;
        assert!(changes.is_empty(), "same commit should yield no changes");
        Ok(())
    }
}

#[cfg(test)]
mod env_validation_tests {
    use super::test_support::TestResult;
    use super::*;
    use faultline_fixtures::{FileOp, GitRepoBuilder};
    use faultline_ports::CheckoutPort;
    use faultline_types::CheckedOutRevision;

    #[test]
    fn rejects_non_repo_path() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let result = GitAdapter::new(tmp.path());
        let err = result
            .err()
            .ok_or("expected rejection of a non-git directory")?;
        let msg = format!("{}", err);
        assert!(
            msg.contains("not a git repository"),
            "error should mention 'not a git repository', got: {}",
            msg
        );
        Ok(())
    }

    #[test]
    fn unowned_scratch_directories_survive_startup_and_cleanup() -> TestResult {
        let repo = GitRepoBuilder::new()?
            .commit(
                "initial",
                vec![FileOp::Write {
                    path: "file.txt".into(),
                    content: "hello".into(),
                }],
            )
            .build()?;
        let root = repo.dir.path();
        for marker in [None, Some("corrupt\n"), Some("1\n0\n")] {
            let path = root.join(".faultline/scratch/probe-unrelated");
            fs::create_dir_all(&path)?;
            fs::write(path.join("sentinel"), "preserve")?;
            if let Some(contents) = marker {
                fs::write(GitAdapter::owner_marker_path(&path), contents)?;
            }
            let adapter = GitAdapter::new(root)?;
            if fs::read_to_string(path.join("sentinel"))? != "preserve" {
                return Err("unowned scratch directory changed on startup".into());
            }
            let foreign = CheckedOutRevision {
                path: path.clone(),
                commit: CommitId("abc".into()),
            };
            if adapter.cleanup_checkout(&foreign).is_ok()
                || fs::read_to_string(path.join("sentinel"))? != "preserve"
            {
                return Err("an adapter must refuse to remove a foreign checkout".into());
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let scratch = root.join(".faultline/scratch");
            let original = fs::metadata(&scratch)?.permissions();
            fs::set_permissions(&scratch, fs::Permissions::from_mode(0o300))?;
            let opened = GitAdapter::new(root);
            fs::set_permissions(&scratch, original)?;
            opened?;
        }
        Ok(())
    }

    /// Validates: Requirements 4.6
    #[test]
    fn cleanup_checkout_returns_ok_on_missing_directory() -> TestResult {
        let repo = GitRepoBuilder::new()?
            .commit(
                "initial",
                vec![FileOp::Write {
                    path: "file.txt".into(),
                    content: "hello".into(),
                }],
            )
            .build()?;

        let adapter = GitAdapter::new(repo.dir.path())?;

        // Create a CheckedOutRevision pointing to a non-existent path.
        let fake_checkout = CheckedOutRevision {
            commit: CommitId("deadbeef".to_string()),
            path: repo.dir.path().join("nonexistent-worktree"),
        };

        let result = adapter.cleanup_checkout(&fake_checkout);
        assert!(
            result.is_ok(),
            "cleanup_checkout should return Ok(()) for a missing directory, got: {:?}",
            result
        );
        Ok(())
    }
}

#[cfg(test)]
mod fixture_scenario_tests {
    use super::test_support::TestResult;
    use super::test_support::git_cmd;
    use super::*;
    use faultline_codes::{ObservationClass, ProbeKind};
    use faultline_fixtures::{FileOp, GitRepoBuilder};
    use faultline_localization::LocalizationSession;
    use faultline_ports::HistoryPort;
    use faultline_types::{
        Confidence, LocalizationOutcome, ProbeObservation, RevisionSpec, SearchPolicy,
    };

    fn make_obs(commit: &CommitId, class: ObservationClass, seq_idx: u64) -> ProbeObservation {
        ProbeObservation {
            commit: commit.clone(),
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
            sequence_index: seq_idx,
            signal_number: None,
            probe_command: String::new(),
            working_dir: String::new(),
            flake_signal: None,
        }
    }

    /// Fixture scenario: exact-first-bad-commit (real Git)
    /// A linear 5-commit repo where commit 3 (index 3) introduces a failing change.
    /// Commits 0–2 pass, commits 3–4 fail. End-to-end with GitAdapter::linearize
    /// + LocalizationSession verifies FirstBad outcome with correct boundary pair.
    /// **Validates: Requirements 7.4**
    #[test]
    fn exact_first_bad_commit_real_git() -> TestResult {
        // Build a 5-commit linear repo; commit 3 introduces the "bug".
        let repo = GitRepoBuilder::new()?
            .commit(
                "commit-0: initial good",
                vec![FileOp::Write {
                    path: "src/main.rs".into(),
                    content: "fn main() { println!(\"v0\"); }".into(),
                }],
            )
            .commit(
                "commit-1: still good",
                vec![FileOp::Write {
                    path: "src/main.rs".into(),
                    content: "fn main() { println!(\"v1\"); }".into(),
                }],
            )
            .commit(
                "commit-2: last good",
                vec![FileOp::Write {
                    path: "src/main.rs".into(),
                    content: "fn main() { println!(\"v2\"); }".into(),
                }],
            )
            .commit(
                "commit-3: introduces bug",
                vec![FileOp::Write {
                    path: "src/main.rs".into(),
                    content: concat!(
                        "// The regression starts in this revision.\n",
                        "fn main() -> std::process::ExitCode {\n",
                        "    std::process::ExitCode::from(1)\n",
                        "}\n",
                    )
                    .into(),
                }],
            )
            .commit(
                "commit-4: still bad",
                vec![FileOp::Write {
                    path: "src/main.rs".into(),
                    content: concat!(
                        "// The regression persists in this revision.\n",
                        "fn main() -> std::process::ExitCode {\n",
                        "    std::process::ExitCode::from(1)\n",
                        "}\n",
                    )
                    .into(),
                }],
            )
            .build()?;

        assert_eq!(repo.commits.len(), 5);

        // Use both tag kinds as endpoints and expect the underlying commits.
        let repo_path = repo.dir.path();
        git_cmd(repo_path, &["tag", "good", &repo.commits[0].0])?;
        git_cmd(repo_path, &["tag", "-a", "bad", "-m", "known bad"])?;
        let adapter = GitAdapter::new(repo_path)?;
        let good = RevisionSpec("good".to_string());
        let bad = RevisionSpec("bad".to_string());
        let sequence = adapter.linearize(&good, &bad, HistoryMode::AncestryPath)?;

        // The sequence should contain all 5 commits in order.
        assert_eq!(sequence.revisions, repo.commits);

        let searched = adapter.linearize(
            &RevisionSpec(":/^commit-1:".into()),
            &RevisionSpec(":/^commit-3:".into()),
            HistoryMode::AncestryPath,
        )?;
        assert_eq!(searched.revisions, repo.commits[1..=3]);

        for spec in [
            "HEAD^{tree}",
            "HEAD:src/main.rs",
            ":/^no such commit$",
            "--all",
        ] {
            assert!(
                adapter
                    .linearize(
                        &good,
                        &RevisionSpec(spec.to_string()),
                        HistoryMode::AncestryPath
                    )
                    .is_err(),
                "only a commit revision may be used as an endpoint: {spec}"
            );
        }

        // Create a LocalizationSession and simulate probing.
        let policy = SearchPolicy::default();
        let mut session = LocalizationSession::new(sequence, policy)?;

        // Record observations: commits 0–2 pass, commits 3–4 fail.
        for i in 0..5u64 {
            let class = if i <= 2 {
                ObservationClass::Pass
            } else {
                ObservationClass::Fail
            };
            session.record(make_obs(&repo.commits[i as usize], class, i))?;
        }

        // Verify the outcome is FirstBad with last_good=commit-2, first_bad=commit-3.
        match session.outcome() {
            LocalizationOutcome::FirstBad {
                last_good,
                first_bad,
                confidence,
                ..
            } => {
                assert_eq!(last_good, repo.commits[2], "last_good should be commit-2");
                assert_eq!(first_bad, repo.commits[3], "first_bad should be commit-3");
                assert_eq!(
                    confidence,
                    Confidence::high(),
                    "exact boundary should have high confidence"
                );
            }
            other => return Err(format!("expected FirstBad outcome, got: {other:?}").into()),
        }
        Ok(())
    }

    /// Fixture scenario: first-parent-merge-history (real Git)
    /// A merge diamond is ambiguous in ancestry-path mode. First-parent mode
    /// can use the main chain but requires its known-good commit to be on it.
    /// **Validates: Requirements 7.8**
    #[test]
    fn first_parent_merge_history_real_git() -> TestResult {
        // Build a repo with an initial commit on main.
        let repo = GitRepoBuilder::new()?
            .commit(
                "initial on main",
                vec![FileOp::Write {
                    path: "main.txt".into(),
                    content: "v0".into(),
                }],
            )
            .build()?;

        let repo_path = repo.dir.path();
        let initial_sha = repo.commits[0].0.clone();

        // Create a feature branch with two commits.
        git_cmd(repo_path, &["checkout", "-b", "feature"])?;
        std::fs::write(repo_path.join("feature.txt"), "feature-1")?;
        git_cmd(repo_path, &["add", "."])?;
        git_cmd(repo_path, &["commit", "-m", "feature commit 1"])?;

        std::fs::write(repo_path.join("feature.txt"), "feature-2")?;
        git_cmd(repo_path, &["add", "."])?;
        git_cmd(repo_path, &["commit", "-m", "feature commit 2"])?;
        let feature_sha = git_cmd(repo_path, &["rev-parse", "HEAD"])?;

        // Switch back to main and add a commit so the merge is non-trivial.
        git_cmd(repo_path, &["checkout", "main"])?;
        std::fs::write(repo_path.join("main.txt"), "v1")?;
        git_cmd(repo_path, &["add", "."])?;
        git_cmd(repo_path, &["commit", "-m", "main commit after branch"])?;
        let main_sha = git_cmd(repo_path, &["rev-parse", "HEAD"])?;

        // Merge feature into main with --no-ff to force a merge commit.
        git_cmd(
            repo_path,
            &["merge", "--no-ff", "-m", "merge feature", "feature"],
        )?;
        let merge_sha = git_cmd(repo_path, &["rev-parse", "HEAD"])?;

        let adapter = GitAdapter::new(repo_path)?;
        let good = RevisionSpec(initial_sha.clone());
        let bad = RevisionSpec(merge_sha.clone());
        let side_good = RevisionSpec(feature_sha.clone());

        let ancestry = adapter
            .linearize(&good, &bad, HistoryMode::AncestryPath)
            .expect_err("ancestry-path must reject the merge diamond before search");
        assert!(
            matches!(&ancestry, FaultlineError::InvalidInput(message) if message.contains("ambiguous ancestry path")),
            "expected an ambiguity diagnostic, got {ancestry}"
        );

        let first_parent = adapter.linearize(&good, &bad, HistoryMode::FirstParent)?;
        assert_eq!(
            first_parent.revisions,
            [
                CommitId(initial_sha),
                CommitId(main_sha),
                CommitId(merge_sha.clone())
            ]
        );

        let side_first_parent = adapter
            .linearize(&side_good, &bad, HistoryMode::FirstParent)
            .expect_err("a side-branch good commit must not start a first-parent chain");
        assert!(
            matches!(&side_first_parent, FaultlineError::InvalidInput(message) if message.contains("first-parent chain")),
            "expected a first-parent diagnostic, got {side_first_parent}"
        );

        let side_ancestry = adapter.linearize(&side_good, &bad, HistoryMode::AncestryPath)?;
        assert_eq!(
            side_ancestry.revisions,
            [CommitId(feature_sha), CommitId(merge_sha)]
        );

        // With no intervening main commit, the bounded first-parent walk lists
        // just the merge. Its second parent is good, but its first parent is not.
        git_cmd(repo_path, &["checkout", "--detach", &good.0])?;
        git_cmd(
            repo_path,
            &["merge", "--no-ff", "-m", "merge at branch point", "feature"],
        )?;
        let tip = RevisionSpec(git_cmd(repo_path, &["rev-parse", "HEAD"])?);
        assert!(matches!(
            adapter.linearize(&side_good, &tip, HistoryMode::FirstParent),
            Err(FaultlineError::InvalidInput(message)) if message.contains("first-parent chain")
        ));
        Ok(())
    }

    /// Fixture scenario: rename-and-delete (real Git)
    /// A repository where files are renamed and deleted between boundary commits.
    /// Verifies `GitAdapter::changed_paths` returns correct `PathChange` entries
    /// with the expected statuses (Renamed, Deleted).
    /// **Validates: Requirements 7.9**
    #[test]
    fn rename_and_delete_real_git() -> TestResult {
        // First commit: add several files.
        let repo = GitRepoBuilder::new()?
            .commit(
                "initial: add files",
                vec![
                    FileOp::Write {
                        path: "keep.txt".into(),
                        content: "stays the same".into(),
                    },
                    FileOp::Write {
                        path: "to_rename.txt".into(),
                        content: "I will be renamed".into(),
                    },
                    FileOp::Write {
                        path: "to_delete.txt".into(),
                        content: "I will be deleted".into(),
                    },
                    FileOp::Write {
                        path: "another.txt".into(),
                        content: "also stays".into(),
                    },
                ],
            )
            .commit(
                "rename one file and delete another",
                vec![
                    FileOp::Rename {
                        from: "to_rename.txt".into(),
                        to: "renamed.txt".into(),
                    },
                    FileOp::Delete {
                        path: "to_delete.txt".into(),
                    },
                ],
            )
            .build()?;

        assert_eq!(repo.commits.len(), 2);

        let adapter = GitAdapter::new(repo.dir.path())?;
        let changes = adapter.changed_paths(&repo.commits[0], &repo.commits[1])?;

        // Verify deleted file is detected.
        let deleted: Vec<_> = changes
            .iter()
            .filter(|c| c.status == ChangeStatus::Deleted)
            .collect();
        assert!(
            deleted.iter().any(|c| c.path == "to_delete.txt"),
            "should detect to_delete.txt as Deleted, got: {:?}",
            deleted
        );

        // Verify renamed file is detected.
        // Git may detect the rename as Renamed (R) or as Delete+Add depending on
        // similarity detection. Check for Renamed first; if not present, verify
        // the old path is Deleted and the new path is Added.
        let renamed: Vec<_> = changes
            .iter()
            .filter(|c| c.status == ChangeStatus::Renamed)
            .collect();
        if !renamed.is_empty() {
            assert!(
                renamed.iter().any(|c| c.path == "renamed.txt"),
                "rename entry should use destination path 'renamed.txt', got: {:?}",
                renamed
            );
        } else {
            // Fallback: git detected as delete + add instead of rename.
            let has_old_deleted = changes
                .iter()
                .any(|c| c.status == ChangeStatus::Deleted && c.path == "to_rename.txt");
            let has_new_added = changes
                .iter()
                .any(|c| c.status == ChangeStatus::Added && c.path == "renamed.txt");
            assert!(
                has_old_deleted && has_new_added,
                "if not detected as Renamed, should see to_rename.txt Deleted and renamed.txt Added, got: {:?}",
                changes
            );
        }

        // Verify unchanged files are NOT in the diff.
        let unchanged_paths: Vec<_> = changes.iter().map(|c| c.path.as_str()).collect();
        assert!(
            !unchanged_paths.contains(&"keep.txt"),
            "keep.txt should not appear in changed_paths"
        );
        assert!(
            !unchanged_paths.contains(&"another.txt"),
            "another.txt should not appear in changed_paths"
        );
        Ok(())
    }

    /// Fixture scenario: invalid-boundaries (real Git)
    /// A repository where the good commit is not an ancestor of the bad commit.
    /// Two divergent branches with no ancestor relationship between their tips.
    /// Verifies `GitAdapter::linearize` returns an error.
    /// **Validates: Requirements 7.10**
    #[test]
    fn invalid_boundaries_real_git() -> TestResult {
        // Build a repo with an initial commit on main.
        let repo = GitRepoBuilder::new()?
            .commit(
                "initial on main",
                vec![FileOp::Write {
                    path: "main.txt".into(),
                    content: "main content".into(),
                }],
            )
            .build()?;

        let repo_path = repo.dir.path();
        let initial_sha = repo.commits[0].0.clone();

        // Create branch-a from initial and add a commit.
        git_cmd(repo_path, &["checkout", "-b", "branch-a"])?;
        std::fs::write(repo_path.join("a.txt"), "branch-a work")?;
        git_cmd(repo_path, &["add", "."])?;
        git_cmd(repo_path, &["commit", "-m", "commit on branch-a"])?;
        let branch_a_sha = git_cmd(repo_path, &["rev-parse", "HEAD"])?;

        // Go back to initial and create branch-b with a divergent commit.
        git_cmd(repo_path, &["checkout", &initial_sha])?;
        git_cmd(repo_path, &["checkout", "-b", "branch-b"])?;
        std::fs::write(repo_path.join("b.txt"), "branch-b work")?;
        git_cmd(repo_path, &["add", "."])?;
        git_cmd(repo_path, &["commit", "-m", "commit on branch-b"])?;
        let branch_b_sha = git_cmd(repo_path, &["rev-parse", "HEAD"])?;

        // branch-a tip is NOT an ancestor of branch-b tip (and vice versa).
        let adapter = GitAdapter::new(repo_path)?;

        // Try linearize with branch-a as good and branch-b as bad.
        let good = RevisionSpec(branch_a_sha.clone());
        let bad = RevisionSpec(branch_b_sha.clone());
        let result = adapter.linearize(&good, &bad, HistoryMode::AncestryPath);

        let err_msg = result
            .err()
            .ok_or("expected rejection of unrelated commits")?
            .to_string();
        assert!(
            err_msg.contains("must be an ancestor"),
            "error should mention ancestor relationship, got: {}",
            err_msg
        );

        // Also verify the reverse direction fails.
        let good_rev = RevisionSpec(branch_b_sha);
        let bad_rev = RevisionSpec(branch_a_sha);
        let result_rev = adapter.linearize(&good_rev, &bad_rev, HistoryMode::AncestryPath);

        assert!(
            result_rev.is_err(),
            "linearize should also fail in the reverse direction"
        );
        Ok(())
    }
}

#[cfg(test)]
mod codeowners_integration_tests {
    use super::test_support::{TestResult, git_cmd};
    use super::*;
    use faultline_fixtures::{FileOp, GitRepoBuilder};
    use faultline_ports::HistoryPort;

    #[test]
    fn codeowners_from_github_dir() -> TestResult {
        let repo = GitRepoBuilder::new()?
            .commit(
                "initial with CODEOWNERS",
                vec![
                    FileOp::Write {
                        path: ".github/CODEOWNERS".into(),
                        content: "*.rs @rust-team\n*.md @docs-team\n".into(),
                    },
                    FileOp::Write {
                        path: "src/main.rs".into(),
                        content: "fn main() {}".into(),
                    },
                    FileOp::Write {
                        path: "README.md".into(),
                        content: "# Hello".into(),
                    },
                ],
            )
            .build()?;

        let adapter = GitAdapter::new(repo.dir.path())?;
        let paths = vec![
            "src/main.rs".to_string(),
            "README.md".to_string(),
            "unknown.txt".to_string(),
        ];
        let owners = adapter.codeowners_for_paths(&paths)?;

        assert_eq!(
            owners
                .get("src/main.rs")
                .ok_or("missing src/main.rs result")?,
            &Some("@rust-team".to_string())
        );
        assert_eq!(
            owners.get("README.md").ok_or("missing README.md result")?,
            &Some("@docs-team".to_string())
        );
        assert_eq!(owners.get("unknown.txt"), Some(&None));
        Ok(())
    }

    #[test]
    fn codeowners_from_repo_root() -> TestResult {
        let repo = GitRepoBuilder::new()?
            .commit(
                "initial with root CODEOWNERS",
                vec![
                    FileOp::Write {
                        path: "CODEOWNERS".into(),
                        content: "* @default-owner\n".into(),
                    },
                    FileOp::Write {
                        path: "file.txt".into(),
                        content: "content".into(),
                    },
                ],
            )
            .build()?;

        let adapter = GitAdapter::new(repo.dir.path())?;
        let paths = vec!["file.txt".to_string()];
        let owners = adapter.codeowners_for_paths(&paths)?;

        assert_eq!(
            owners.get("file.txt").ok_or("missing file.txt result")?,
            &Some("@default-owner".to_string())
        );
        Ok(())
    }

    #[test]
    fn codeowners_missing_returns_none_owners() -> TestResult {
        let repo = GitRepoBuilder::new()?
            .commit(
                "no codeowners",
                vec![FileOp::Write {
                    path: "file.txt".into(),
                    content: "content".into(),
                }],
            )
            .build()?;

        let adapter = GitAdapter::new(repo.dir.path())?;
        let paths = vec!["file.txt".to_string()];
        let owners = adapter.codeowners_for_paths(&paths)?;

        faultline_fixtures::ensure!(owners.is_empty(), "no CODEOWNERS file, got {owners:?}");
        Ok(())
    }

    #[test]
    fn blame_frequency_returns_most_frequent_author() -> TestResult {
        let repo = GitRepoBuilder::new()?
            .commit(
                "first",
                vec![FileOp::Write {
                    path: "file.txt".into(),
                    content: "v1".into(),
                }],
            )
            .commit(
                "second",
                vec![FileOp::Write {
                    path: "file.txt".into(),
                    content: "v2".into(),
                }],
            )
            .build()?;

        let adapter = GitAdapter::new(repo.dir.path())?;
        let paths = vec!["file.txt".to_string()];
        let result = adapter.blame_frequency(&paths)?;

        // The GitRepoBuilder uses "Fixture" as the author name
        let owner = result.get("file.txt").ok_or("missing file.txt result")?;
        assert!(owner.is_some(), "should find an author for file.txt");
        assert_eq!(owner.as_deref(), Some("Fixture"));
        Ok(())
    }

    #[test]
    fn blame_frequency_breaks_ties_by_name() -> TestResult {
        let repo = GitRepoBuilder::new()?
            .commit(
                "unrelated",
                vec![FileOp::Write {
                    path: "other.txt".into(),
                    content: "content".into(),
                }],
            )
            .build()?;
        for author in ["Dana", "Alex", "Casey", "Blake"] {
            fs::write(repo.dir.path().join("file.txt"), author)?;
            git_cmd(repo.dir.path(), &["add", "file.txt"])?;
            git_cmd(
                repo.dir.path(),
                &[
                    "-c",
                    &format!("user.name={author}"),
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "-m",
                    author,
                ],
            )?;
        }

        let adapter = GitAdapter::new(repo.dir.path())?;
        let paths = vec!["file.txt".to_string(), "file.txt".to_string()];
        // Hash map order differs per map, so an unstable tie-break shows up
        // across repeated lookups.
        for _ in 0..16 {
            let result = adapter.blame_frequency(&paths)?;
            faultline_fixtures::ensure_eq!(result.get("file.txt"), Some(&Some("Alex".to_string())));
        }
        Ok(())
    }

    #[test]
    fn blame_frequency_no_commits_returns_none() -> TestResult {
        let repo = GitRepoBuilder::new()?
            .commit(
                "initial",
                vec![FileOp::Write {
                    path: "other.txt".into(),
                    content: "content".into(),
                }],
            )
            .build()?;

        let adapter = GitAdapter::new(repo.dir.path())?;
        let paths = vec!["nonexistent.txt".to_string()];
        let result = adapter.blame_frequency(&paths)?;

        assert_eq!(result.get("nonexistent.txt"), Some(&None));
        Ok(())
    }

    /// Commit everything in the working tree as `author`, `days` ago.
    fn commit_as(dir: &Path, author: &str, days: u64) -> TestResult {
        git_cmd(dir, &["add", "-A"])?;
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() - days * 86_400;
        let output = git_command(dir)
            .args(["commit", "--allow-empty", "-m", author])
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", author)
            .env("GIT_COMMITTER_DATE", format!("@{seconds} +0000"))
            .output()?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into());
        }
        Ok(())
    }

    /// The owner according to a separate `git log` for one path.
    fn owner_from_path_log(dir: &Path, path: &str) -> TestResult<Option<String>> {
        let log = git_cmd(
            dir,
            &[
                "--literal-pathspecs",
                "log",
                "--no-show-signature",
                "--since=90 days ago",
                "--format=%aN",
                "--",
                path,
            ],
        )?;
        let mut names: Vec<&str> = log.lines().collect();
        names.sort_unstable();
        let mut best: Option<(&str, usize)> = None;
        for group in names.chunk_by(|a, b| a == b) {
            if let Some(name) = group.first()
                && best.is_none_or(|(_, count)| group.len() > count)
            {
                best = Some((name, group.len()));
            }
        }
        Ok(best.map(|(name, _)| name.to_string()))
    }

    #[test]
    fn blame_frequency_identifies_the_omitted_octopus_parent_across_the_cutoff() -> TestResult {
        let repo = GitRepoBuilder::new()?.build()?;
        let dir = repo.dir.path();
        fs::write(dir.join("f"), "original")?;
        commit_as(dir, "FirstOld", 200)?;
        let first = git_cmd(dir, &["rev-parse", "HEAD"])?;
        fs::write(dir.join("f"), "kept")?;
        fs::write(dir.join("other"), "recent")?;
        commit_as(dir, "Recent", 2)?;
        let second = git_cmd(dir, &["rev-parse", "HEAD"])?;
        git_cmd(dir, &["switch", "--detach", &first])?;
        fs::write(dir.join("f"), "kept")?;
        fs::write(dir.join("other"), "third")?;
        commit_as(dir, "ThirdOld", 130)?;
        let third = git_cmd(dir, &["rev-parse", "HEAD"])?;
        // Only the third parent has the identical tree. Only the second is
        // recent. Both have the merge's version of f, so Git follows the second.
        let merge = git_cmd(
            dir,
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                &first,
                "-p",
                &second,
                "-p",
                &third,
                "-m",
                "three parents",
            ],
        )?;
        git_cmd(dir, &["switch", "--detach", &merge])?;
        let expected = owner_from_path_log(dir, "f")?;
        faultline_fixtures::ensure_eq!(expected.as_deref(), Some("Recent"));
        let owners = GitAdapter::new(dir)?.blame_frequency(&["f".into(), "other".into()])?;
        faultline_fixtures::ensure_eq!(owners.get("f"), Some(&expected));
        faultline_fixtures::ensure_eq!(owners.get("other"), Some(&None));
        Ok(())
    }

    #[test]
    fn blame_frequency_matches_a_separate_log_for_each_path() -> TestResult {
        let repo = GitRepoBuilder::new()?.build()?;
        let dir = repo.dir.path();
        let merge = |author: &str, args: &[&str]| -> TestResult {
            let name = format!("user.name={author}");
            let mut command = vec!["-c", name.as_str(), "merge", "--no-ff", "-m", "merge"];
            command.extend(args);
            git_cmd(dir, &command)?;
            Ok(())
        };
        // Settings that would change the listed names.
        git_cmd(dir, &["config", "diff.renames", "copies"])?;
        git_cmd(dir, &["config", "log.showRoot", "false"])?;

        fs::write(dir.join("old.txt"), "0")?;
        fs::write(dir.join("discarded.txt"), "0")?;
        fs::write(dir.join("both.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n")?;
        commit_as(dir, "Ancient", 200)?;

        // Discarded side work, first onto a commit older than the period.
        for round in ["one", "two"] {
            git_cmd(dir, &["switch", "-c", round])?;
            for edit in ["a", "b", "c"] {
                fs::write(dir.join("discarded.txt"), format!("{round} {edit}"))?;
                commit_as(dir, "Discarded", 20)?;
            }
            git_cmd(dir, &["switch", "main"])?;
            merge("Merger", &["-s", "ours", round])?;
            fs::write(dir.join("discarded.txt"), format!("kept {round}"))?;
            commit_as(dir, "Kept", 19)?;
        }

        // Kept side work, with one file edited on both sides.
        git_cmd(dir, &["switch", "-c", "side"])?;
        fs::write(dir.join("both.txt"), "side\n2\n3\n4\n5\n6\n7\n8\n9\n")?;
        fs::write(dir.join("side.txt"), "1")?;
        fs::write(dir.join("r\u{e9}sum\u{e9}.txt"), "1")?;
        commit_as(dir, "Side", 10)?;
        // A change undone on its branch leaves no trace in the path's log.
        fs::write(dir.join("old.txt"), "undone")?;
        commit_as(dir, "Undone", 9)?;
        fs::write(dir.join("old.txt"), "0")?;
        commit_as(dir, "Undone", 9)?;
        git_cmd(dir, &["switch", "main"])?;
        merge("Merger", &["side"])?;
        git_cmd(dir, &["switch", "-c", "other", "HEAD^1"])?;
        fs::write(dir.join("both.txt"), "1\n2\n3\n4\n5\n6\n7\n8\nother\n")?;
        commit_as(dir, "Other", 8)?;
        git_cmd(dir, &["switch", "main"])?;
        merge("Aaron", &["other"])?;

        fs::write(dir.join("glob[1].txt"), "1")?;
        fs::write(dir.join("glob1.txt"), "1")?;
        commit_as(dir, "Glob", 3)?;
        fs::rename(dir.join("side.txt"), dir.join("renamed.txt"))?;
        fs::remove_file(dir.join("glob1.txt"))?;
        commit_as(dir, "Renamer", 2)?;

        // Branch commits dated before their parent, as a rebase that keeps the
        // author dates leaves them: one in the period and one older than it.
        for edit in ["a", "b", "c"] {
            fs::write(dir.join("below.txt"), edit)?;
            commit_as(dir, "Below", 2)?;
        }
        git_cmd(dir, &["switch", "-c", "skewed"])?;
        fs::write(dir.join("below.txt"), "skewed")?;
        commit_as(dir, "Skewed", 20)?;
        git_cmd(dir, &["switch", "-c", "stale", "main"])?;
        fs::write(dir.join("stale.txt"), "1")?;
        commit_as(dir, "Stale", 120)?;
        git_cmd(dir, &["switch", "main"])?;
        fs::write(dir.join("above.txt"), "1")?;
        commit_as(dir, "Above", 1)?;
        merge("Merger", &["skewed"])?;
        merge("Merger", &["stale"])?;
        commit_as(dir, "Empty", 1)?;

        let paths = [
            "old.txt",
            "discarded.txt",
            "both.txt",
            "side.txt",
            "renamed.txt",
            "r\u{e9}sum\u{e9}.txt",
            "glob[1].txt",
            "glob1.txt",
            "below.txt",
            "above.txt",
            "stale.txt",
            "missing.txt",
        ]
        .map(String::from);
        let result = GitAdapter::new(dir)?.blame_frequency(&paths)?;
        for path in &paths {
            let expected = owner_from_path_log(dir, path)?;
            faultline_fixtures::ensure_eq!(result.get(path), Some(&expected), "{path}");
        }
        for (path, owner) in [
            ("old.txt", None),
            ("discarded.txt", Some("Kept")),
            ("both.txt", Some("Aaron")),
            ("side.txt", Some("Renamer")),
            ("renamed.txt", Some("Renamer")),
            ("r\u{e9}sum\u{e9}.txt", Some("Side")),
            ("below.txt", Some("Below")),
            ("above.txt", Some("Above")),
            ("stale.txt", None),
        ] {
            faultline_fixtures::ensure_eq!(
                result.get(path),
                Some(&owner.map(String::from)),
                "{path}"
            );
        }
        Ok(())
    }

    #[test]
    fn blame_frequency_accepts_more_paths_than_a_command_line_holds() -> TestResult {
        let repo = GitRepoBuilder::new()?
            .commit(
                "initial",
                vec![FileOp::Write {
                    path: "file.txt".into(),
                    content: "content".into(),
                }],
            )
            .build()?;
        let mut paths: Vec<String> = (0..20_000)
            .map(|index| format!("{}/{index}.txt", "directory".repeat(15)))
            .collect();
        paths.push("file.txt".to_string());

        let result = GitAdapter::new(repo.dir.path())?.blame_frequency(&paths)?;

        faultline_fixtures::ensure_eq!(result.len(), paths.len());
        faultline_fixtures::ensure_eq!(result.get("file.txt"), Some(&Some("Fixture".to_string())));
        faultline_fixtures::ensure_eq!(result.values().flatten().count(), 1);
        Ok(())
    }
}

#[cfg(test)]
mod merge_queue_integration_tests {
    use super::test_support::{TestResult, git_cmd};
    use super::*;
    use faultline_fixtures::{MergeQueueFixtureBuilder, MergeQueuePr};
    use faultline_ports::QueueIntegrationPort;

    #[test]
    fn integration_strategies_share_trees_but_preserve_topology() -> TestResult {
        let fixture = MergeQueueFixtureBuilder::new()
            .pr(MergeQueuePr::new("pr-a")
                .write("first", "a.txt", "a1\n")
                .write("second", "b.txt", "b1\n"))
            .pr(MergeQueuePr::new("pr-b").write("third", "c.txt", "c1\n"))
            .build()
            .map_err(std::io::Error::other)?;
        let adapter = GitAdapter::new(fixture.dir.path())?;

        let squash = adapter.integrate_with_strategy(
            &fixture.base,
            &fixture.entries,
            IntegrationStrategy::Squash,
        )?;
        let merge = adapter.integrate_with_strategy(
            &fixture.base,
            &fixture.entries,
            IntegrationStrategy::Merge,
        )?;
        let rebase = adapter.integrate_with_strategy(
            &fixture.base,
            &fixture.entries,
            IntegrationStrategy::Rebase,
        )?;
        assert_eq!(squash.len(), 2);
        assert_eq!(merge.len(), 2);
        assert_eq!(rebase.len(), 2);

        let squash_head = squash.last().ok_or("squash head")?;
        let merge_head = merge.last().ok_or("merge head")?;
        let rebase_head = rebase.last().ok_or("rebase head")?;
        let squash_tree = adapter.tree_id(squash_head)?;
        assert_eq!(squash_tree, adapter.tree_id(merge_head)?);
        assert_eq!(squash_tree, adapter.tree_id(rebase_head)?);

        let merge_parents = git_cmd(
            fixture.dir.path(),
            &["rev-list", "--parents", "-n", "1", &merge_head.0],
        )?;
        assert_eq!(
            merge_parents.split_whitespace().count(),
            3,
            "merge head must have two parents"
        );
        let rebase_count = git_cmd(
            fixture.dir.path(),
            &[
                "rev-list",
                "--count",
                &format!("{}..{}", fixture.base.0, rebase_head.0),
            ],
        )?;
        assert_eq!(
            rebase_count, "3",
            "multi-commit PR adds two linear commits under rebase, not one squash commit"
        );
        Ok(())
    }

    #[test]
    fn conflicts_name_the_file_and_missing_commits_are_git_errors() -> TestResult {
        let fixture = MergeQueueFixtureBuilder::new()
            .pr(MergeQueuePr::new("pr-a").write("a", "baseline.txt", "version-a\n"))
            .pr(MergeQueuePr::new("pr-b").write("b", "baseline.txt", "version-b\n"))
            .build()?;
        let adapter = GitAdapter::new(fixture.dir.path())?;
        let mut unfetched = fixture.entries.clone();
        if let Some(entry) = unfetched.first_mut() {
            entry.head = CommitId("0123456789012345678901234567890123456789".into());
        }

        for strategy in [
            IntegrationStrategy::Squash,
            IntegrationStrategy::Merge,
            IntegrationStrategy::Rebase,
        ] {
            let conflict =
                adapter.integrate_with_strategy(&fixture.base, &fixture.entries, strategy);
            faultline_fixtures::ensure!(
                matches!(
                    &conflict,
                    Err(FaultlineError::Integration(message))
                        if message.contains("pr-b") && message.contains("baseline.txt")
                ),
                "{strategy:?} conflict must name the entry and file: {conflict:?}"
            );

            let missing = adapter.integrate_with_strategy(&fixture.base, &unfetched, strategy);
            faultline_fixtures::ensure!(
                matches!(
                    &missing,
                    Err(FaultlineError::Git(message))
                        if message.contains("0123456789") && message.contains("present locally")
                ),
                "{strategy:?} with an unfetched head is not a conflict: {missing:?}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod checkout_fidelity_tests {
    use super::test_support::{TestResult, git_cmd};
    use super::*;
    use faultline_fixtures::{FileOp, FixtureRepo, GitRepoBuilder};

    fn two_directory_repo() -> TestResult<(FixtureRepo, CommitId)> {
        let write = |path: &str| FileOp::Write {
            path: path.into(),
            content: "tracked\n".into(),
        };
        let repo = GitRepoBuilder::new()?
            .commit("initial", vec![write("a/one.txt"), write("b/two.txt")])
            .build()?;
        let head = repo.commits.first().cloned().ok_or("fixture commit")?;
        Ok((repo, head))
    }

    /// The variables must be set for a whole process, so the test runs itself
    /// again as a child that only performs the checkout.
    #[test]
    fn live_checkout_is_exclusive_and_a_clone_can_clean_it() -> TestResult {
        let (repo, head) = two_directory_repo()?;
        let root = repo.dir.path();
        let adapter = GitAdapter::new(root)?;
        let checkout = adapter.checkout_revision(&head)?;
        let other = GitAdapter::new(root)?;
        if other.cleanup_checkout(&checkout).is_ok() || !checkout.path.join("a/one.txt").exists() {
            return Err("another adapter removed a live checkout".into());
        }
        adapter.clone().cleanup_checkout(&checkout)?;
        if checkout.path.exists() {
            return Err("owner failed to remove checkout".into());
        }
        Ok(())
    }

    #[test]
    fn locked_worktree_survives_a_failed_cleanup() -> TestResult {
        let (repo, head) = two_directory_repo()?;
        let root = repo.dir.path();
        let adapter = GitAdapter::new(root)?;
        let checkout = adapter.checkout_revision(&head)?;
        let path = checkout.path.to_str().ok_or("non-UTF8 test path")?;
        git_cmd(root, &["worktree", "lock", path])?;
        if adapter.cleanup_checkout(&checkout).is_ok()
            || !checkout.path.join("a/one.txt").is_file()
            || !GitAdapter::owner_marker_path(&checkout.path).is_file()
        {
            return Err("cleanup discarded a locked worktree or its marker".into());
        }
        git_cmd(root, &["worktree", "unlock", path])?;
        adapter.cleanup_checkout(&checkout)?;
        Ok(())
    }

    #[test]
    fn inherited_repository_variables_do_not_redirect_checkouts() -> TestResult {
        const CHILD_REPO: &str = "FAULTLINE_TEST_CHILD_REPO";
        const CHILD_COMMIT: &str = "FAULTLINE_TEST_CHILD_COMMIT";
        if let (Some(repo), Ok(commit)) =
            (std::env::var_os(CHILD_REPO), std::env::var(CHILD_COMMIT))
        {
            let adapter = GitAdapter::new(PathBuf::from(repo))?;
            let checkout = adapter.checkout_revision(&CommitId(commit))?;
            faultline_fixtures::ensure!(checkout.path.join("b/two.txt").is_file());
            adapter.cleanup_checkout(&checkout)?;
            return Ok(());
        }

        let (repo, head) = two_directory_repo()?;
        let (other, _) = two_directory_repo()?;
        let root = repo.dir.path();
        fs::write(root.join("a/one.txt"), "staged by the user\n")?;
        git_cmd(root, &["add", "."])?;
        let index = root.join(".git/index");
        let before = fs::read(&index)?;

        let other_root = other.dir.path().to_path_buf();
        for variables in [
            vec![("GIT_INDEX_FILE", index.clone())],
            vec![
                ("GIT_DIR", other_root.join(".git")),
                ("GIT_WORK_TREE", other_root.clone()),
                ("GIT_OBJECT_DIRECTORY", other_root.join(".git/objects")),
            ],
        ] {
            let child = Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "checkout_fidelity_tests::inherited_repository_variables_do_not_redirect_checkouts",
                ])
                .env(CHILD_REPO, root)
                .env(CHILD_COMMIT, &head.0)
                .envs(variables.iter().cloned())
                .output()?;
            let stdout = String::from_utf8_lossy(&child.stdout);
            faultline_fixtures::ensure!(
                child.status.success() && stdout.contains("1 passed"),
                "checkout with {variables:?} failed: {stdout}"
            );
            faultline_fixtures::ensure_eq!(
                fs::read(&index)?,
                before,
                "{variables:?} must not let a checkout rewrite the user's index"
            );
        }
        Ok(())
    }

    #[test]
    fn checkout_uses_the_original_object_despite_local_replacement_refs() -> TestResult {
        let (repo, original) = two_directory_repo()?;
        let root = repo.dir.path();
        fs::write(root.join("a/one.txt"), "replacement\n")?;
        git_cmd(root, &["commit", "-am", "replacement"])?;
        git_cmd(root, &["replace", &original.0, "HEAD"])?;
        let adapter = GitAdapter::new(root)?;
        let checkout = adapter.checkout_revision(&original)?;
        let contents = fs::read_to_string(checkout.path.join("a/one.txt"))?;
        adapter.cleanup_checkout(&checkout)?;
        faultline_fixtures::ensure_eq!(contents.trim(), "tracked");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn checkout_ignores_unrelated_non_utf8_config_keys() -> TestResult {
        use std::io::Write;
        let (repo, head) = two_directory_repo()?;
        let root = repo.dir.path();
        let mut config = fs::OpenOptions::new()
            .append(true)
            .open(root.join(".git/config"))?;
        config.write_all(b"[branch \"old-\xff\"]\n\tremote = origin\n")?;
        drop(config);
        let adapter = GitAdapter::new(root)?;
        let checkout = adapter.checkout_revision(&head)?;
        adapter.cleanup_checkout(&checkout)?;
        Ok(())
    }

    #[test]
    fn repository_hooks_do_not_run_in_probe_checkouts() -> TestResult {
        let (repo, head) = two_directory_repo()?;
        let root = repo.dir.path();
        let hook = root.join(".git/hooks/post-checkout");
        fs::create_dir_all(root.join(".git/hooks"))?;
        fs::write(&hook, "#!/bin/sh\necho changed > a/one.txt\nexit 1\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
        }
        // Git 2.54 and later also run hooks defined in configuration, which
        // `core.hooksPath` does not disable. Older versions ignore these keys.
        git_cmd(root, &["config", "hook.probe.event", "post-checkout"])?;
        git_cmd(root, &["config", "hook.probe.command", "false"])?;
        // A multi-event configured hook also observes reset --hard. A
        // post-index-change hook can change files even when Git exits zero.
        git_cmd(root, &["config", "hook.probe.index.event", "post-checkout"])?;
        git_cmd(
            root,
            &[
                "config",
                "--add",
                "hook.probe.index.event",
                "post-index-change",
            ],
        )?;
        git_cmd(
            root,
            &[
                "config",
                "hook.probe.index.command",
                "echo changed > a/one.txt",
            ],
        )?;

        let adapter = GitAdapter::new(root)?;
        let checkout = adapter.checkout_revision(&head)?;
        let tracked = fs::read_to_string(checkout.path.join("a/one.txt"))?;
        faultline_fixtures::ensure_eq!(tracked.trim(), "tracked");
        faultline_fixtures::ensure_eq!(
            git_cmd(
                &checkout.path,
                &["--no-optional-locks", "status", "--porcelain"]
            )?,
            ""
        );
        faultline_fixtures::ensure_eq!(git_cmd(&checkout.path, &["rev-parse", "HEAD"])?, head.0);
        adapter.cleanup_checkout(&checkout)?;
        faultline_fixtures::ensure!(hook.is_file(), "the user's hook must stay installed");
        Ok(())
    }

    #[test]
    fn failed_checkout_leaves_no_worktree_behind() -> TestResult {
        let (repo, _) = two_directory_repo()?;
        let root = repo.dir.path();
        // A required filter that fails lets Git register the worktree and
        // then fail while writing its files.
        fs::write(root.join(".gitattributes"), "*.txt filter=broken\n")?;
        git_cmd(root, &["add", "."])?;
        git_cmd(root, &["commit", "-m", "require a filter"])?;
        let head = CommitId(git_cmd(root, &["rev-parse", "HEAD"])?);
        git_cmd(root, &["config", "filter.broken.smudge", "false"])?;
        git_cmd(root, &["config", "filter.broken.required", "true"])?;

        let adapter = GitAdapter::new(root)?;
        faultline_fixtures::ensure!(matches!(
            adapter.checkout_revision(&head),
            Err(FaultlineError::Git(_))
        ));
        faultline_fixtures::ensure_eq!(fs::read_dir(&adapter.scratch_root)?.count(), 0);
        let worktrees = git_cmd(root, &["worktree", "list", "--porcelain"])?;
        faultline_fixtures::ensure_eq!(worktrees.matches("worktree ").count(), 1, "{worktrees}");
        Ok(())
    }

    #[test]
    fn sparse_checkout_does_not_hide_files_from_probes() -> TestResult {
        let (repo, head) = two_directory_repo()?;
        let root = repo.dir.path();
        git_cmd(root, &["sparse-checkout", "set", "a"])?;
        faultline_fixtures::ensure!(!root.join("b/two.txt").exists());

        let adapter = GitAdapter::new(root)?;
        let checkout = adapter.checkout_revision(&head)?;
        faultline_fixtures::ensure!(checkout.path.join("b/two.txt").is_file());
        // A predicate that resets its own checkout must not narrow it again.
        git_cmd(&checkout.path, &["reset", "--hard"])?;
        faultline_fixtures::ensure!(checkout.path.join("b/two.txt").is_file());
        adapter.cleanup_checkout(&checkout)?;

        faultline_fixtures::ensure!(!root.join("b/two.txt").exists());
        faultline_fixtures::ensure_eq!(git_cmd(root, &["config", "core.sparseCheckout"])?, "true");
        faultline_fixtures::ensure_eq!(git_cmd(root, &["sparse-checkout", "list"])?, "a");
        Ok(())
    }

    #[test]
    fn checkout_with_submodules_is_flagged_once() -> TestResult {
        let (repo, plain) = two_directory_repo()?;
        let root = repo.dir.path();
        fs::write(
            root.join(".gitmodules"),
            "[submodule \"vendor\"]\n\tpath = vendor\n\turl = ./vendor\n",
        )?;
        git_cmd(root, &["add", ".gitmodules"])?;
        let gitlink = format!("160000,{},vendor", plain.0);
        git_cmd(root, &["update-index", "--add", "--cacheinfo", &gitlink])?;
        git_cmd(root, &["commit", "-m", "add submodule"])?;
        let with_submodule = CommitId(git_cmd(root, &["rev-parse", "HEAD"])?);

        let adapter = GitAdapter::new(root)?;
        for (commit, warned) in [(&plain, false), (&with_submodule, true)] {
            let checkout = adapter.checkout_revision(commit)?;
            adapter.cleanup_checkout(&checkout)?;
            faultline_fixtures::ensure_eq!(
                adapter.submodule_warning_shown.load(Ordering::Relaxed),
                warned
            );
        }
        Ok(())
    }

    /// The documented way to keep tools that search parent directories from
    /// finding files of the user's working copy.
    #[test]
    fn clone_without_checkout_isolates_probes_from_parent_files() -> TestResult {
        let (repo, head) = two_directory_repo()?;
        let tmp = tempfile::tempdir()?;
        let clone = tmp.path().join("clone");
        let source = repo.dir.path().to_string_lossy().into_owned();
        git_cmd(
            tmp.path(),
            &["clone", "--no-checkout", "--quiet", &source, "clone"],
        )?;

        let adapter = GitAdapter::new(&clone)?;
        let checkout = adapter.checkout_revision(&head)?;
        faultline_fixtures::ensure!(checkout.path.join("a/one.txt").is_file());
        faultline_fixtures::ensure!(!clone.join("a").exists());
        adapter.cleanup_checkout(&checkout)?;
        Ok(())
    }
}
