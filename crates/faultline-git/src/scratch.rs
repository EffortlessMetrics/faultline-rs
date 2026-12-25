//! Checkout ownership. A path or a timestamp alone never authorizes removal.
use super::{GitAdapter, OWNED_WORKTREE_GRACE, epoch_millis, git_command};
use faultline_types::{CheckedOutRevision, CommitId, FaultlineError, Result};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

const MAGIC: &str = "faultline-checkout-v2";

/// On Unix another thread can fork while the lease is held. Unlock
/// explicitly before close, even if a child still shares the descriptor.
#[derive(Debug)]
struct CheckoutLease(File, u128);

impl Drop for CheckoutLease {
    fn drop(&mut self) {
        let _unlocked = self.0.unlock();
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct Leases(Arc<Mutex<HashMap<PathBuf, (CommitId, CheckoutLease)>>>);

fn checkout_name(name: &str) -> bool {
    let Some((nonce, sequence)) = name.strip_prefix("probe-").and_then(|s| s.split_once('-'))
    else {
        return false;
    };
    nonce.len() == 16
        && nonce.bytes().all(|b| b.is_ascii_hexdigit())
        && !sequence.is_empty()
        && sequence.bytes().all(|b| b.is_ascii_digit())
        && sequence.parse::<u64>().is_ok()
}

fn ensure_directory(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(FaultlineError::Git(format!(
            "expected a real scratch directory at {}",
            path.display()
        )));
    }
    Ok(())
}

/// The private admin directory belongs to a Git worktree registration.
/// Moving a worktree keeps that directory, while adding another (even at
/// the same path and at the same commit) creates a new registration.
fn registration_marker(path: &Path) -> Result<PathBuf> {
    if !fs::symlink_metadata(path)?.is_dir() || !fs::symlink_metadata(path.join(".git"))?.is_file()
    {
        return Err(FaultlineError::Git("expected a linked worktree".into()));
    }
    let output = git_command(path)
        .args(["rev-parse", "--absolute-git-dir"])
        .output()?;
    if !output.status.success() {
        return Err(FaultlineError::Git(
            "cannot identify Git worktree registration".into(),
        ));
    }
    let mut bytes = output.stdout;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    #[cfg(unix)]
    let dir = {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(bytes))
    };
    #[cfg(not(unix))]
    let dir = PathBuf::from(
        String::from_utf8(bytes)
            .map_err(|error| FaultlineError::Git(format!("invalid Git admin directory: {error}")))?
            .trim_end_matches('\r'),
    );
    if !dir.is_absolute()
        || !fs::symlink_metadata(&dir)?.is_dir()
        || dir.parent().and_then(Path::file_name) != Some(std::ffi::OsStr::new("worktrees"))
    {
        return Err(FaultlineError::Git(
            "unexpected Git worktree registration".into(),
        ));
    }
    Ok(dir.join("faultline-owner"))
}

fn marker_matches(marker: &Path, expected: &str) -> bool {
    if !fs::symlink_metadata(marker).is_ok_and(|m| m.is_file() && m.len() <= 256) {
        return false;
    }
    let mut record = String::new();
    File::open(marker)
        .and_then(|file| file.take(257).read_to_string(&mut record))
        .is_ok()
        && record == expected
}

fn remove_registered(repo: &Path, path: &Path, expected: &str) -> Result<()> {
    if !marker_matches(&registration_marker(path)?, expected) {
        return Err(FaultlineError::Git(format!(
            "refusing to remove an unrecognized checkout at {}",
            path.display()
        )));
    }
    let result = git_command(repo)
        .args(["worktree", "remove", "--force", "--"])
        .arg(path)
        .output()?;
    if !result.status.success() {
        return Err(FaultlineError::Git(format!(
            "could not remove checkout {}: {}. Inspect git worktree list before retrying",
            path.display(),
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    Ok(())
}

impl GitAdapter {
    pub(super) fn prepare_scratch(repo: &Path) -> Result<PathBuf> {
        let root = repo.join(".faultline");
        ensure_directory(&root)?;
        let scratch = root.join("scratch");
        ensure_directory(&scratch)?;
        Ok(scratch)
    }

    pub(super) fn owner_marker_path(worktree: &Path) -> PathBuf {
        worktree.with_extension("owner")
    }

    fn marker_contents(worktree: &Path, since: u128) -> String {
        let name = worktree.file_name().unwrap_or_default().to_string_lossy();
        format!("{MAGIC}\n{name}\n{since}\n")
    }

    pub(super) fn reserve(&self, checkout: &CheckedOutRevision) -> Result<()> {
        let path = &checkout.path;
        Self::prepare_scratch(&self.repo_root)?;
        // Acquire before publishing the record. A competing startup requires
        // the lock, a complete matching record and an expired grace period.
        let marker = Self::owner_marker_path(path);
        let mut file = File::create_new(&marker)?;
        let created = epoch_millis();
        let reserved = file
            .lock()
            .and_then(|()| file.write_all(Self::marker_contents(path, created).as_bytes()))
            .and_then(|()| fs::create_dir(path));
        if let Err(err) = reserved {
            drop(file);
            let _removed = fs::remove_file(&marker);
            return Err(err.into());
        }
        self.leases
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                path.clone(),
                (checkout.commit.clone(), CheckoutLease(file, created)),
            );
        Ok(())
    }

    pub(super) fn bind_registration(&self, checkout: &CheckedOutRevision) -> Result<()> {
        let leases = self.leases.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (_, lease) = leases
            .get(&checkout.path)
            .ok_or_else(|| FaultlineError::Git("checkout reservation is missing".into()))?;
        let marker = registration_marker(&checkout.path)?;
        File::create_new(marker)?
            .write_all(Self::marker_contents(&checkout.path, lease.1).as_bytes())?;
        Ok(())
    }

    pub(super) fn release(&self, checkout: &CheckedOutRevision) -> Result<()> {
        let path = &checkout.path;
        let mut leases = self.leases.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some((commit, lease)) = leases.get(path) else {
            if !path.try_exists()? {
                return Ok(());
            }
            return Err(FaultlineError::Git(format!(
                "this adapter does not own checkout {}",
                path.display()
            )));
        };
        let expected = Self::marker_contents(path, lease.1);
        if commit != &checkout.commit {
            return Err(FaultlineError::Git("checkout identity changed".into()));
        }
        if path.try_exists()? {
            if !fs::symlink_metadata(self.repo_root.join(".faultline"))?.is_dir()
                || !fs::symlink_metadata(&self.scratch_root)?.is_dir()
                || !fs::symlink_metadata(path)?.is_dir()
            {
                return Err(FaultlineError::Git(
                    "checkout path changed during the probe".into(),
                ));
            }
            if path.join(".git").try_exists()? {
                remove_registered(&self.repo_root, path, &expected)?;
            } else {
                // git worktree add may have failed before registration. Only
                // remove our empty reservation, never a nonempty directory.
                fs::remove_dir(path)?;
            }
        }
        leases.remove(path);
        let marker = Self::owner_marker_path(path);
        if marker_matches(&marker, &expected) {
            fs::remove_file(marker)?;
        }
        Ok(())
    }

    pub(super) fn cleanup_stale_worktrees(repo: &Path, scratch: &Path) {
        // Cleanup is opportunistic. A search-only directory can still admit
        // new reservations even when it cannot be enumerated.
        let entries = match fs::read_dir(scratch) {
            Ok(entries) => entries,
            Err(err) => {
                eprintln!(
                    "warning: cannot scan scratch directory {}: {err}",
                    scratch.display()
                );
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    eprintln!("warning: cannot inspect scratch entry: {err}");
                    continue;
                }
            };
            let path = entry.path();
            if !entry.file_name().to_str().is_some_and(checkout_name)
                || !entry.file_type().is_ok_and(|kind| kind.is_dir())
            {
                continue;
            }
            let marker = Self::owner_marker_path(&path);
            if !fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file() && m.len() <= 256) {
                continue;
            }
            let Ok(file) = OpenOptions::new().read(true).write(true).open(&marker) else {
                continue;
            };
            if file.try_lock().is_err() {
                continue;
            }
            let lease = CheckoutLease(file, 0);
            let mut contents = String::new();
            if (&lease.0).take(257).read_to_string(&mut contents).is_err() {
                continue;
            }
            let Some(created) = contents.lines().nth(2).and_then(|s| s.parse::<u128>().ok()) else {
                continue;
            };
            if contents != Self::marker_contents(&path, created)
                || epoch_millis().saturating_sub(created) < OWNED_WORKTREE_GRACE.as_millis()
            {
                continue;
            }
            match remove_registered(repo, &path, &contents) {
                Ok(()) => {
                    drop(lease);
                    if marker_matches(&marker, &contents)
                        && let Err(err) = fs::remove_file(&marker)
                    {
                        eprintln!(
                            "warning: cannot remove stale marker {}: {err}",
                            marker.display()
                        );
                    }
                }
                Err(error) => eprintln!("warning: retained stale checkout: {error}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, git_cmd};
    use faultline_fixtures::{FileOp, GitRepoBuilder};
    use faultline_ports::CheckoutPort;

    #[test]
    fn moving_a_checkout_does_not_authorize_removing_its_replacement() -> TestResult {
        let repo = GitRepoBuilder::new()?
            .commit(
                "initial",
                vec![FileOp::Write {
                    path: "file.txt".into(),
                    content: "tracked".into(),
                }],
            )
            .build()?;
        let root = repo.dir.path();
        let adapter = GitAdapter::new(root)?;
        let head = CommitId(git_cmd(root, &["rev-parse", "HEAD"])?);
        let checkout = adapter.checkout_revision(&head)?;
        let path = checkout.path.to_str().ok_or("fixture path")?;
        let marker = GitAdapter::owner_marker_path(&checkout.path);
        git_cmd(root, &["worktree", "move", "--", path, "parked"])?;
        git_cmd(root, &["worktree", "add", "--detach", "--", path, "HEAD"])?;
        let sentinel = checkout.path.join("file.txt");
        fs::write(&sentinel, b"user changes")?;
        faultline_fixtures::ensure!(adapter.cleanup_checkout(&checkout).is_err());
        drop(adapter);
        fs::write(&marker, GitAdapter::marker_contents(&checkout.path, 0))?;
        let _recovered = GitAdapter::new(root)?;
        faultline_fixtures::ensure_eq!(fs::read(&sentinel)?, b"user changes");
        faultline_fixtures::ensure!(root.join("parked/.git").is_file());
        Ok(())
    }

    #[test]
    fn stale_owned_worktree_is_reclaimed_on_construction() -> TestResult {
        let repo = GitRepoBuilder::new()?
            .commit(
                "initial",
                vec![FileOp::Write {
                    path: "file.txt".into(),
                    content: "tracked".into(),
                }],
            )
            .build()?;
        let root = repo.dir.path();
        let adapter = GitAdapter::new(root)?;
        let head = CommitId(git_cmd(root, &["rev-parse", "HEAD"])?);
        let checkout = adapter.checkout_revision(&head)?;
        let marker = GitAdapter::owner_marker_path(&checkout.path);
        drop(adapter);
        // The OS releases the lease when its last owner goes away. A recent
        // checkout still gets the grace period even when its parent exited.
        let _other = GitAdapter::new(root)?;
        if !checkout.path.is_dir() {
            return Err("a recent checkout was reclaimed".into());
        }
        fs::write(&marker, GitAdapter::marker_contents(&checkout.path, 0))?;
        fs::write(
            registration_marker(&checkout.path)?,
            GitAdapter::marker_contents(&checkout.path, 0),
        )?;
        let lock = OpenOptions::new().write(true).open(&marker)?;
        lock.lock()?;
        let lock = CheckoutLease(lock, 0);
        let _concurrent = GitAdapter::new(root)?;
        if !checkout.path.is_dir() {
            return Err("an old but locked checkout was reclaimed".into());
        }
        // A concurrent fork temporarily shares the open file description
        // until the child execs. Closing our descriptor alone is insufficient.
        #[cfg(unix)]
        let _inherited_descriptor = lock.0.try_clone()?;
        drop(lock);
        let _recovered = GitAdapter::new(root)?;
        if checkout.path.exists()
            || marker.exists()
            || git_cmd(root, &["worktree", "list", "--porcelain"])?
                .matches("worktree ")
                .count()
                != 1
        {
            return Err("stale checkout or registration remains".into());
        }
        Ok(())
    }
}
