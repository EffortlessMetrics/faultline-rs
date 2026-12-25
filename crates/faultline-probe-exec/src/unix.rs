use super::{CapturedProbe, DEFAULT_TRUNCATION_LIMIT};
use faultline_types::{FaultlineError, Result};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(5);
/// How long shutdown keeps draining output once the leader has been reaped.
/// An unreaped leader gets the longer `POST_KILL_WAIT` instead.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(1);
/// How long output is drained after the group leader exits while a
/// surviving grandchild still holds the pipes. The leader's verdict is
/// already known at that point; the alternative — holding the full probe
/// timeout for detached detritus — burns campaign time and reports a
/// Timeout for a probe whose predicate actually completed.
const POST_EXIT_GRACE: Duration = Duration::from_secs(1);
/// How long to keep draining after the owned group has been signalled.
/// Descendants die on SIGKILL, so the pipes close promptly; the bound only
/// protects against an out-of-group process that still holds a descriptor.
const POST_SIGNAL_DRAIN: Duration = Duration::from_secs(1);

struct Pipe<R> {
    reader: R,
    bytes: Vec<u8>,
    cap: usize,
    dropped: bool,
    eof: bool,
}

impl<R: AsRawFd + Read> Pipe<R> {
    fn new(reader: R, cap: usize) -> io::Result<Self> {
        let fd = reader.as_raw_fd();
        // SAFETY: The reader owns a live pipe descriptor. F_GETFL takes no extra argument.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The descriptor is still live. F_SETFL takes an integer flags argument.
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            reader,
            bytes: Vec::new(),
            cap,
            dropped: false,
            eof: false,
        })
    }

    fn poll_fd(&self) -> libc::pollfd {
        libc::pollfd {
            fd: if self.eof {
                -1
            } else {
                self.reader.as_raw_fd()
            },
            events: libc::POLLIN,
            revents: 0,
        }
    }

    fn drain_chunk(&mut self) -> io::Result<bool> {
        if self.eof {
            return Ok(false);
        }
        // Read one chunk per pipe so active writers cannot starve each other or the deadline.
        let mut buffer = [0; 16 * 1024];
        match self.reader.read(&mut buffer) {
            Ok(0) => self.eof = true,
            Ok(size) => {
                let keep = self.cap.saturating_sub(self.bytes.len()).min(size);
                if keep < size {
                    self.dropped = true;
                }
                self.bytes.extend_from_slice(&buffer[..keep]);
                return Ok(true);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(err),
        }
        Ok(false)
    }
}

struct Pipes {
    stdout: Pipe<ChildStdout>,
    stderr: Pipe<ChildStderr>,
}

impl Pipes {
    fn new(child: &mut Child) -> io::Result<Self> {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("probe stdout pipe missing"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("probe stderr pipe missing"))?;
        Ok(Self {
            stdout: Pipe::new(stdout, DEFAULT_TRUNCATION_LIMIT)?,
            stderr: Pipe::new(stderr, DEFAULT_TRUNCATION_LIMIT)?,
        })
    }
}

trait DrainOutput {
    fn drain_chunk(&mut self) -> io::Result<bool>;
    fn wait_for_output(&self, remaining: Duration) -> io::Result<()>;
    fn finished(&self) -> bool;
}

impl DrainOutput for Pipes {
    fn drain_chunk(&mut self) -> io::Result<bool> {
        let stdout_progress = self.stdout.drain_chunk()?;
        let stderr_progress = self.stderr.drain_chunk()?;
        Ok(stdout_progress || stderr_progress)
    }

    fn wait_for_output(&self, remaining: Duration) -> io::Result<()> {
        let interval = remaining.min(POLL_INTERVAL);
        let mut fds = [self.stdout.poll_fd(), self.stderr.poll_fd()];
        let millis = i32::try_from(interval.as_millis()).unwrap_or(0);
        // SAFETY: The array contains two initialized descriptors and remains live
        // throughout poll. Negative descriptors are ignored.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, millis) } < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
        Ok(())
    }

    fn finished(&self) -> bool {
        self.stdout.eof && self.stderr.eof
    }
}

enum Outcome {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
}

/// Observe whether the group leader has terminated without reaping it.
///
/// `WNOWAIT` is the load-bearing flag: the leader stays a zombie, so its PID
/// — and therefore the process-group id this probe owns — cannot be recycled
/// while a later `kill(-pid)` still has to target it. `Child::try_wait()`
/// would reap, silently reintroducing the PID-reuse race that lets a group
/// signal reach an unrelated group.
fn leader_terminated(pid: u32) -> io::Result<bool> {
    let pid = libc::pid_t::try_from(pid)
        .ok()
        .filter(|pid| *pid > 1)
        .ok_or_else(|| io::Error::other("invalid probe group leader PID"))?;
    // SAFETY: `siginfo_t` is plain old data; zeroing is a valid initial
    // state, and `waitid` writes only through the provided pointer.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `P_PID` with this live child PID, `WEXITED`, `WNOHANG` and
    // `WNOWAIT` is a valid `waitid` request; `WNOWAIT` leaves the child
    // unreaped so the caller keeps the PID ownership anchor.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            // No state change was observed; the next poll retries.
            return Ok(false);
        }
        return Err(err);
    }
    // SAFETY: `waitid` returned success, so it initialized the `siginfo_t`;
    // `si_pid` is an unsafe accessor over that plain-old-data value.
    let exited = unsafe { info.si_pid() } == pid;
    Ok(exited)
}

/// Drain output until both pipes reach EOF or `limit` elapses. Used only
/// after the group has been signalled: EOF is evidence the drain is
/// complete, never evidence that the probe's group has exited.
fn drain_for(pipes: &mut Pipes, limit: Duration) -> io::Result<()> {
    let deadline = Instant::now() + limit;
    loop {
        let progress = pipes.drain_chunk()?;
        if pipes.finished() {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        if !progress {
            pipes.wait_for_output(remaining.min(POLL_INTERVAL))?;
        }
    }
}

fn observe(
    child: &mut Child,
    pipes: &mut Pipes,
    started: Instant,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> io::Result<Outcome> {
    // Once the leader exits its verdict is known, but the probe's process
    // group may still own descendants: a worker can close both inherited
    // streams and keep mutating the checkout. Pipe EOF therefore proves
    // nothing about group lifetime. After the leader exits we drain briefly
    // (so a writer that still holds the pipes is captured), then always
    // SIGKILL the owned group before reporting the verdict. The leader is
    // deliberately left unreaped until after that signal so its PID can
    // never be recycled into an unrelated group.
    let mut leader_exited = false;
    let mut post_exit_deadline: Option<Instant> = None;
    loop {
        let progress = pipes.drain_chunk()?;
        if !leader_exited && leader_terminated(child.id())? {
            leader_exited = true;
            post_exit_deadline = Some(Instant::now() + POST_EXIT_GRACE);
        }
        if let Some(deadline) = post_exit_deadline {
            // Closing the streams early is not a reason to skip the group
            // kill; it only means there is no buffered tail left to chase.
            if pipes.finished() || Instant::now() >= deadline {
                // Best effort: `kill(-pgid)` returns EPERM if *any* member is
                // unsignallable (a setuid helper, another uid in a shared
                // namespace), even though the signal still reaches the rest.
                // The leader's verdict is already known and must not be
                // discarded because a member outside our privilege boundary
                // resisted the signal.
                let _ = kill_group(child);
                drain_for(pipes, POST_SIGNAL_DRAIN)?;
                let status = child.wait()?;
                return Ok(Outcome::Exited(status));
            }
            if !progress {
                pipes.wait_for_output(POLL_INTERVAL)?;
            }
        } else {
            if cancelled() {
                return Ok(Outcome::Cancelled);
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Ok(Outcome::TimedOut);
            }
            if !progress {
                pipes.wait_for_output(remaining)?;
            }
        }
    }
}

fn kill_group(child: &Child) -> io::Result<()> {
    let leader = libc::pid_t::try_from(child.id())
        .ok()
        .filter(|pid| *pid > 1)
        .ok_or_else(|| io::Error::other("invalid probe group leader PID"))?;
    // SAFETY: process_group(0) created this group. We haven't reaped its leader,
    // so its PID can't be recycled in this runner. Values below 2 are rejected
    // because kill(0, ...) and kill(-1, ...) would signal outside the probe group.
    if unsafe { libc::kill(-leader, libc::SIGKILL) } == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        // The leader and any remaining group members have already exited.
        return Ok(());
    }
    Err(err)
}

/// Signal the owned group, reap its leader within `limit`, and drain output.
///
/// A process that left the group (`setsid`) can hold the pipes open after
/// every owned process is dead. That only makes the output incomplete, which
/// the caller sees from the missing EOF, so it is not a shutdown failure. A
/// failed signal, a failed read, or an unreaped leader still is: owned
/// processes might be running.
fn shutdown(
    child: &mut Child,
    mut pipes: Option<&mut dyn DrainOutput>,
    terminate_group: impl FnOnce(&Child) -> io::Result<()>,
    limit: Duration,
) -> io::Result<ExitStatus> {
    let started = Instant::now();
    let mut failure = terminate_group(child).err().map(|err| {
        // Still try to reap the immediate child when the group signal fails.
        let fallback = child.kill();
        match fallback {
            Ok(()) => io::Error::other(format!("group termination failed: {err}")),
            Err(direct) => io::Error::other(format!(
                "group termination failed ({err}); direct termination failed ({direct})"
            )),
        }
    });

    let mut status = None;
    let mut abandoned = false;
    loop {
        if status.is_none() {
            status = match child.try_wait() {
                Ok(status) => status,
                Err(err) => return Err(with_abandoned_output(failure.unwrap_or(err), abandoned)),
            };
        }
        let mut progress = false;
        if let Some(active) = pipes.as_mut() {
            match active.drain_chunk() {
                Ok(drained) => progress = drained,
                Err(err) => {
                    failure.get_or_insert(err);
                    pipes = None;
                    abandoned = true;
                }
            }
        }
        if let Some(status) = status
            && pipes.as_ref().is_none_or(|pipes| pipes.finished())
        {
            return match failure {
                Some(err) => Err(with_abandoned_output(err, abandoned)),
                None => Ok(status),
            };
        }
        let bound = if status.is_some() {
            limit.min(SHUTDOWN_LIMIT)
        } else {
            limit
        };
        let remaining = bound.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            if let (Some(status), None) = (status, &failure) {
                return Ok(status);
            }
            let output = match pipes.as_ref() {
                Some(pipes) if pipes.finished() => "drained",
                Some(_) => "incomplete",
                None if abandoned => "abandoned",
                None => "unavailable",
            };
            return Err(io::Error::other(format!(
                "shutdown deadline elapsed (child reaped: {}, output: {output}, error: {failure:?})",
                status.is_some()
            )));
        }
        if !progress {
            if let Some(active) = pipes.as_ref() {
                if let Err(err) = active.wait_for_output(remaining) {
                    failure.get_or_insert(err);
                    pipes = None;
                    abandoned = true;
                }
            } else {
                thread::sleep(POLL_INTERVAL.min(remaining));
            }
        }
    }
}

fn with_abandoned_output(err: io::Error, abandoned: bool) -> io::Error {
    if abandoned {
        io::Error::other(format!("{err}; output abandoned before EOF"))
    } else {
        err
    }
}

pub(super) fn capture(
    command: &mut Command,
    started: Instant,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> Result<CapturedProbe> {
    if cancelled() {
        return Err(FaultlineError::Probe(
            "probe cancelled before launch".into(),
        ));
    }
    // Reserve a waiter before launching a probe so a failed thread start cannot
    // leave a live child without an owner at the shutdown deadline.
    let (reaper, _worker) = start_reaper()
        .map_err(|err| FaultlineError::Probe(format!("failed to start probe reaper: {err}")))?;
    let mut child = command
        .process_group(0)
        .spawn()
        .map_err(|err| FaultlineError::Probe(err.to_string()))?;

    let mut pipes = match Pipes::new(&mut child) {
        Ok(pipes) => pipes,
        Err(err) => {
            cleanup(child, None, "output setup failure", reaper)?;
            return Err(FaultlineError::Probe(format!(
                "probe output setup failed: {err}"
            )));
        }
    };
    let (status, timed_out) = match observe(&mut child, &mut pipes, started, timeout, cancelled) {
        Ok(Outcome::Exited(status)) => (status, false),
        Ok(Outcome::TimedOut) => (cleanup(child, Some(&mut pipes), "timeout", reaper)?, true),
        Ok(Outcome::Cancelled) => {
            cleanup(child, Some(&mut pipes), "cancellation", reaper)?;
            return Err(FaultlineError::Probe("probe cancelled".into()));
        }
        Err(err) if err.raw_os_error() == Some(libc::ECHILD) => {
            // A foreign child reaper invalidates the leader PID as an ownership anchor.
            return Err(FaultlineError::Probe(format!(
                "incomplete probe cleanup: lost child ownership: {err}"
            )));
        }
        Err(err) => {
            cleanup(child, None, "observation failure", reaper)?;
            return Err(FaultlineError::Probe(format!(
                "probe observation failed: {err}"
            )));
        }
    };
    Ok(CapturedProbe {
        status: Some(status),
        timed_out,
        // Accumulation is capped at the same preview limit used on Windows,
        // so a verbose or daemonized probe cannot grow this buffer without
        // bound. A pipe still open when the bounded drain ended, or bytes
        // discarded past the cap, both mark the preview as incomplete rather
        // than presenting it as the whole stream.
        stdout_dropped: !pipes.stdout.eof || pipes.stdout.dropped,
        stderr_dropped: !pipes.stderr.eof || pipes.stderr.dropped,
        stdout: pipes.stdout.bytes,
        stderr: pipes.stderr.bytes,
    })
}

fn start_reaper() -> io::Result<(Sender<Child>, JoinHandle<io::Result<()>>)> {
    let (sender, receiver) = mpsc::channel::<Child>();
    let worker = thread::Builder::new()
        .name("faultline-probe-reaper".into())
        .spawn(move || {
            if let Ok(mut child) = receiver.recv() {
                child.wait()?;
            }
            Ok(())
        })?;
    Ok((sender, worker))
}

fn finish_shutdown(
    mut child: Child,
    pipes: Option<&mut dyn DrainOutput>,
    terminate_group: impl FnOnce(&Child) -> io::Result<()>,
    limit: Duration,
    reaper: Sender<Child>,
) -> io::Result<ExitStatus> {
    let result = shutdown(&mut child, pipes, terminate_group, limit);
    if result.is_err() {
        match child.try_wait() {
            Ok(Some(_)) => {}
            Err(err) if err.raw_os_error() == Some(libc::ECHILD) => {}
            // The waiter owns only the original Child handle. It never issues a signal
            // or waits on another process, and the caller still returns the shutdown error.
            _ => reaper
                .send(child)
                .map_err(|_| io::Error::other("probe reaper stopped before accepting the child"))?,
        }
    }
    result
}

fn cleanup(
    child: Child,
    pipes: Option<&mut dyn DrainOutput>,
    reason: &str,
    reaper: Sender<Child>,
) -> Result<ExitStatus> {
    finish_shutdown(child, pipes, kill_group, super::POST_KILL_WAIT, reaper).map_err(|err| {
        FaultlineError::Probe(format!("incomplete probe cleanup after {reason}: {err}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;

    #[test]
    fn pipe_accumulation_is_capped_and_marks_dropped() -> io::Result<()> {
        let (reader, mut writer) = UnixStream::pair()?;
        let mut pipe = Pipe::new(reader, 8)?;
        std::io::Write::write_all(&mut writer, b"abcdefghijklmnop")?;
        drop(writer);
        while pipe.drain_chunk()? {}
        assert_eq!(pipe.bytes, b"abcdefgh");
        assert!(
            pipe.dropped,
            "bytes past the cap must mark the stream dropped"
        );
        assert!(pipe.eof);
        Ok(())
    }

    fn require_already_reaped(pid: u32) -> io::Result<()> {
        let pid = libc::pid_t::try_from(pid).map_err(io::Error::other)?;
        // SAFETY: pid is from the test-owned child. The wait is nonblocking,
        // and passing a null status pointer requests no exit status.
        let waited = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        if waited == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "child was not already reaped; waitpid returned {waited}"
        )))
    }

    /// A descendant that closes both inherited streams must still be
    /// terminated. Before this, pipe EOF was treated as proof the owned
    /// group had exited, so a background worker could keep mutating the
    /// checkout after the probe reported its verdict.
    #[test]
    fn descendant_with_closed_pipes_cannot_outlive_probe()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let beat = dir.path().join("beat.txt");
        // The worker detaches its stdio, so the probe's pipes reach EOF as
        // soon as the leader exits. Only a group signal can stop it.
        let script = format!(
            "sh -c 'while true; do echo beat >> \"{beat}\"; sleep 0.05; done' \
             >/dev/null 2>&1 & \
             i=0; while [ ! -s \"{beat}\" ] && [ $i -lt 500 ]; do sleep 0.01; i=$((i+1)); done; \
             exit 0",
            beat = beat.display()
        );
        let mut command = Command::new("sh");
        command
            .args(["-c", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let captured = capture(
            &mut command,
            Instant::now(),
            Duration::from_secs(10),
            || false,
        )?;
        assert!(!captured.timed_out, "leader exits immediately");
        assert!(captured.status.is_some(), "leader must be reaped");

        // Let any in-flight append land, then require the file to stop
        // growing. A surviving worker appends every 50ms.
        thread::sleep(Duration::from_millis(300));
        let settled = std::fs::metadata(&beat).map(|meta| meta.len()).unwrap_or(0);
        thread::sleep(Duration::from_millis(500));
        let later = std::fs::metadata(&beat).map(|meta| meta.len()).unwrap_or(0);
        assert!(
            settled > 0,
            "the worker must have written before the probe returned; otherwise this test is vacuous"
        );
        assert_eq!(
            settled, later,
            "descendant kept writing after the probe returned: pipe EOF was mistaken for group exit"
        );
        Ok(())
    }

    /// A timeout stays an indeterminate observation when a process outside the
    /// owned group still holds the output pipes, instead of aborting the run.
    #[test]
    fn timeout_with_escaped_pipe_holder_is_indeterminate()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use faultline_codes::{ObservationClass, ProbeKind};
        use faultline_types::{CheckedOutRevision, CommitId, ProbeSpec, ShellKind};

        let dir = tempfile::tempdir()?;
        let checkout = CheckedOutRevision {
            commit: CommitId("escaped-fixture".into()),
            path: dir.path().to_owned(),
        };
        // The escapee cannot be signalled through the group; it exits by itself.
        let probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::PosixSh,
            script: "setsid sh -c ': > escaped; exec sleep 8' & \
                     while [ ! -e escaped ]; do sleep 0.01; done; \
                     printf marker; sleep 30"
                .into(),
            env: vec![],
            timeout_seconds: 2,
        };
        let started = Instant::now();
        let observation = crate::ExecProbeAdapter.run_cancellable(
            &checkout,
            &probe,
            &std::sync::atomic::AtomicBool::new(false),
        )?;
        let elapsed = started.elapsed();
        assert!(dir.path().join("escaped").exists(), "fixture must escape");
        assert!(observation.timed_out);
        assert_eq!(observation.class, ObservationClass::Indeterminate);
        assert_eq!(observation.signal_number, Some(libc::SIGKILL));
        assert_eq!(
            observation.stdout, "marker[truncated]",
            "output without EOF must be kept and marked incomplete"
        );
        assert!(
            elapsed < Duration::from_secs(6),
            "probe must not wait for the escaped process, took {elapsed:?}"
        );
        Ok(())
    }

    #[test]
    fn shutdown_reports_failed_group_signal() -> io::Result<()> {
        let mut child = Command::new("sleep").arg("2").process_group(0).spawn()?;
        let result = shutdown(
            &mut child,
            None,
            |_| Err(io::Error::from_raw_os_error(libc::EPERM)),
            SHUTDOWN_LIMIT,
        );
        let reaped = require_already_reaped(child.id());
        // Clean up the finite fixture even if a regression leaves the child live.
        let status = child.wait();
        reaped?;
        assert!(matches!(
            result,
            Err(err) if err.to_string().contains("group termination failed")
        ));
        assert_eq!(status?.signal(), Some(libc::SIGKILL));
        Ok(())
    }

    #[test]
    fn incomplete_shutdown_transfers_child_to_reaper() -> io::Result<()> {
        let (reaper, worker) = start_reaper()?;
        let mut child = Command::new("sh")
            .args(["-c", "read line"])
            .stdin(std::process::Stdio::piped())
            .process_group(0)
            .spawn()?;
        let input = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("fixture stdin missing"))?;
        let pid = child.id();
        // Simulate a child that remains alive after group signalling. The held stdin
        // keeps it live until this test releases it, independent of scheduling.
        let result = finish_shutdown(child, None, |_| Ok(()), Duration::ZERO, reaper);
        drop(input);
        worker
            .join()
            .map_err(|_| io::Error::other("probe reaper panicked"))??;
        let reaped = require_already_reaped(pid);
        if reaped.is_err() {
            // Reclaim the finite fixture even when testing a missing handoff.
            let deadline = Instant::now() + Duration::from_secs(2);
            let pid = libc::pid_t::try_from(pid).map_err(io::Error::other)?;
            while Instant::now() < deadline {
                // SAFETY: pid identifies the same test-owned child. WNOHANG
                // limits every wait, and its exit status is not needed.
                if unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) } != 0 {
                    break;
                }
                thread::sleep(POLL_INTERVAL);
            }
        }
        reaped?;
        assert!(matches!(result, Err(err) if err.to_string().contains("child reaped: false")));
        Ok(())
    }

    struct BrokenOutput {
        fail_on_read: bool,
    }

    impl DrainOutput for BrokenOutput {
        fn drain_chunk(&mut self) -> io::Result<bool> {
            if self.fail_on_read {
                Err(io::Error::other("fixture read error"))
            } else {
                Ok(false)
            }
        }

        fn wait_for_output(&self, _: Duration) -> io::Result<()> {
            Err(io::Error::other("fixture poll error"))
        }

        fn finished(&self) -> bool {
            false
        }
    }

    #[test]
    fn shutdown_distinguishes_abandoned_output_from_eof() -> io::Result<()> {
        let mut child = Command::new("sh").args(["-c", "exit 0"]).spawn()?;
        child.wait()?;
        let mut output = BrokenOutput {
            fail_on_read: false,
        };
        let result = shutdown(&mut child, Some(&mut output), |_| Ok(()), SHUTDOWN_LIMIT);
        assert!(matches!(
            result,
            Err(err) if err.to_string() == "fixture poll error; output abandoned before EOF"
        ));

        let mut child = Command::new("sh")
            .args(["-c", "read line"])
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        let input = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("fixture stdin missing"))?;
        let mut output = BrokenOutput { fail_on_read: true };
        let result = shutdown(&mut child, Some(&mut output), |_| Ok(()), Duration::ZERO);
        drop(input);
        child.wait()?;
        assert!(matches!(
            result,
            Err(err) if err.to_string().contains("output: abandoned")
                && err.to_string().contains("fixture read error")
        ));
        Ok(())
    }
}
