use faultline_codes::ObservationClass;
use faultline_ports::ProbePort;
use faultline_types::FaultlineError;
use faultline_types::{
    CheckedOutRevision, POWERSHELL_EXIT_EPILOGUE, ProbeObservation, ProbeSpec, Result, ShellKind,
};
#[cfg(target_os = "linux")]
use std::io::IsTerminal;
use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// Campaign-wide bound on detached probe stream-reader threads. A normal
/// probe drops to zero readers promptly; a daemonized descendant holding a
/// pipe open would otherwise accumulate two threads per probe without limit.
/// When the bound is reached, new probes fail explicitly instead of consuming
/// unbounded threads and pipe handles.
const MAX_ACTIVE_READER_THREADS: usize = 32;
static ACTIVE_READER_THREADS: AtomicUsize = AtomicUsize::new(0);

/// Number of detached stream-reader threads currently alive in this process.
pub fn active_reader_threads() -> usize {
    ACTIVE_READER_THREADS.load(Ordering::Acquire)
}

struct ReaderSlot<'a> {
    counter: &'a AtomicUsize,
}

impl Drop for ReaderSlot<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn acquire_reader_slot_with<'a>(counter: &'a AtomicUsize, limit: usize) -> Result<ReaderSlot<'a>> {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        if current >= limit {
            return Err(FaultlineError::Probe(format!(
                "probe reader thread budget exhausted (active={current}, limit={limit})"
            )));
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Ok(ReaderSlot { counter }),
            Err(next) => current = next,
        }
    }
}

fn acquire_reader_slot(limit: usize) -> Result<ReaderSlot<'static>> {
    acquire_reader_slot_with(&ACTIVE_READER_THREADS, limit)
}

#[cfg(target_os = "linux")]
mod unix;

struct CapturedProbe {
    /// `None` when the child could not be reaped within the post-kill bound;
    /// the caller reports the timeout observation instead of hanging.
    status: Option<ExitStatus>,
    timed_out: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    /// Whether bytes past the capture cap were discarded. The preview needs
    /// this because a stream can be dropped to exactly the limit with no
    /// length-visible difference, yet still need the `[truncated]` marker.
    stdout_dropped: bool,
    stderr_dropped: bool,
}

const DEFAULT_TRUNCATION_LIMIT: usize = 64 * 1024; // 64 KiB
const TRUNCATION_MARKER: &str = "[truncated]";
/// How long output is drained after the child exits or is killed.
/// A grandchild can hold the pipes open after its parent dies; the
/// probe must return instead of waiting for that grandchild.
const READER_GRACE: Duration = Duration::from_secs(2);
/// How long the abandoned `taskkill` helper (Windows fallback only) may
/// take before it is abandoned in turn for `child.kill()`.
#[cfg(windows)]
const TASKKILL_GRACE: Duration = Duration::from_secs(10);
/// How long to wait for a killed child to be reaped before returning the
/// timeout observation anyway. Tree termination (job termination on
/// Windows, process-group SIGKILL on Unix) is already issued by then; this
/// bound keeps a wedged reaping path from defeating the probe timeout.
const POST_KILL_WAIT: Duration = Duration::from_secs(5);
/// Variables that bind Git to one particular repository, as listed by
/// `git rev-parse --local-env-vars`. A caller such as a commit hook exports
/// them for its own repository, and a predicate that inherited them would
/// read or write that repository and index instead of the checkout under
/// test. `GIT_CONFIG_PARAMETERS` and `GIT_CONFIG_COUNT` are left inherited,
/// as Git does for submodules: they carry settings such as credentials and
/// `safe.directory`, not a repository location.
const REPOSITORY_GIT_VARIABLES: [&str; 13] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// Truncate output to at most `limit` bytes and append a marker when it exceeds the limit.
/// The truncation point backs up to a UTF-8 boundary rather than splitting a codepoint.
/// `ProbeObservation` stores this bounded preview; it is not a complete retained process log.
fn truncate_output(output: &str, limit: usize) -> String {
    if output.len() <= limit {
        return output.to_string();
    }

    let mut end = limit.min(output.len());
    while end > 0 && !output.is_char_boundary(end) {
        end -= 1;
    }

    let mut truncated = output[..end].to_string();
    truncated.push_str(TRUNCATION_MARKER);
    truncated
}

/// Render the bounded preview of one captured stream. `dropped` records
/// that bytes past the cap were discarded, which is invisible in the
/// retained bytes when the stream landed exactly on the cap.
fn preview_output(raw: &[u8], limit: usize, dropped: bool) -> String {
    let mut preview = truncate_output(&String::from_utf8_lossy(raw), limit);
    if dropped && !preview.ends_with(TRUNCATION_MARKER) {
        preview.push_str(TRUNCATION_MARKER);
    }
    preview
}

/// Bounded accumulation of probe output. Bytes past the cap are drained
/// and discarded, so a predicate that spews output cannot grow this
/// buffer without limit while it runs.
struct CappedOutput {
    bytes: Vec<u8>,
    cap: usize,
    dropped: bool,
}

impl CappedOutput {
    fn new(cap: usize) -> Self {
        Self {
            bytes: Vec::new(),
            cap,
            dropped: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        let keep = self.cap.saturating_sub(self.bytes.len()).min(chunk.len());
        if keep < chunk.len() {
            self.dropped = true;
        }
        self.bytes.extend_from_slice(&chunk[..keep]);
    }
}

/// Spawn a pipe reader that forwards 8 KiB chunks over a bounded channel.
/// Threads are intentionally detached: a reader exits when its pipe reaches
/// EOF or every receiver is dropped. A reader blocked in `read` on a pipe
/// held open by a surviving grandchild therefore lingers until that holder
/// exits — at most two such threads per probe run, and normally unblocked
/// promptly (Windows kill-on-close, Unix timeout group-kill). This design
/// bounds `run`, not reader-thread lifetime: a deliberately daemonized
/// grandchild outliving a normally-exiting probe keeps its readers until
/// it exits.
fn spawn_stream_reader<R>(
    stream: R,
    stream_name: &'static str,
) -> Result<Receiver<std::io::Result<Vec<u8>>>>
where
    R: Read + Send + 'static,
{
    spawn_stream_reader_with_limit(stream, stream_name, MAX_ACTIVE_READER_THREADS)
}

fn spawn_stream_reader_with_limit<R>(
    stream: R,
    stream_name: &'static str,
    max_reader_threads: usize,
) -> Result<Receiver<std::io::Result<Vec<u8>>>>
where
    R: Read + Send + 'static,
{
    let slot = acquire_reader_slot(max_reader_threads)?;
    // Bounded queue: a fast-spewing probe must apply backpressure to
    // the reader instead of queuing chunks without limit in memory.
    let (sender, receiver) = mpsc::sync_channel::<std::io::Result<Vec<u8>>>(16);
    thread::Builder::new()
        .name(format!("faultline-{stream_name}-reader"))
        .spawn(move || {
            let _slot = slot;
            let mut stream = stream;
            let mut chunk = [0u8; 8192];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => {
                        if sender.send(Ok(chunk[..read].to_vec())).is_err() {
                            break;
                        }
                    }
                    // A signal can interrupt a blocking read without
                    // producing data or EOF; retry instead of failing a
                    // probe that would otherwise have completed.
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(err) => {
                        let _ = sender.send(Err(err));
                        break;
                    }
                }
            }
        })
        .map_err(|err| {
            FaultlineError::Probe(format!("failed to start probe {stream_name} reader: {err}"))
        })?;
    Ok(receiver)
}

#[cfg(target_os = "linux")]
fn terminate_after_setup_failure(child: &mut Child) {
    // Spawn succeeded but a setup step (pipe capture or reader spawn)
    // failed: kill the tree and reap within a bound so the caller can
    // return the setup error for a child that is already gone.
    kill_child_tree(child);
    let _ = wait_bounded(child, POST_KILL_WAIT);
}

#[cfg(windows)]
fn terminate_after_setup_failure(child: &mut Child, job: Option<&job::JobGuard>) {
    // Spawn succeeded but a setup step (pipe capture or reader spawn)
    // failed: kill the tree and reap within a bound so the caller can
    // return the setup error for a child that is already gone.
    kill_child_tree(child, job);
    let _ = wait_bounded(child, POST_KILL_WAIT);
}

/// Last-resort setup-failure path for platforms without a tree-kill
/// primitive: signal the direct child and reap within a bound.
#[cfg(not(any(target_os = "linux", windows)))]
fn terminate_after_setup_failure(child: &mut Child) {
    kill_child_tree(child);
    let _ = wait_bounded(child, POST_KILL_WAIT);
}

fn record_chunk(
    message: std::io::Result<Vec<u8>>,
    stream_name: &str,
    output: &mut CappedOutput,
    reader_error: &mut Option<String>,
) {
    match message {
        Ok(chunk) => output.push(&chunk),
        Err(err) => {
            if reader_error.is_none() {
                *reader_error = Some(format!("failed to read probe {stream_name}: {err}"));
            }
        }
    }
}

/// Collect queued chunks without blocking, but at most a bounded
/// number per call: a fast spewer can refill the queue as fast as it
/// is drained, and the caller must return to its timeout check.
fn drain_available(
    receiver: &Receiver<std::io::Result<Vec<u8>>>,
    stream_name: &str,
    output: &mut CappedOutput,
    reader_error: &mut Option<String>,
) {
    for _ in 0..64 {
        match receiver.try_recv() {
            Ok(message) => record_chunk(message, stream_name, output, reader_error),
            Err(_) => break,
        }
    }
}

/// Collect chunks until the reader disconnects or the deadline passes.
/// Returns promptly at the deadline even if a surviving grandchild
/// still holds the pipe open. Returns whether the reader disconnected
/// (no more chunks will ever arrive) as opposed to hitting the deadline.
fn drain_until_deadline(
    receiver: &Receiver<std::io::Result<Vec<u8>>>,
    stream_name: &str,
    output: &mut CappedOutput,
    reader_error: &mut Option<String>,
    deadline: Instant,
) -> bool {
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        match receiver.recv_timeout(remaining.min(Duration::from_millis(50))) {
            Ok(message) => record_chunk(message, stream_name, output, reader_error),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return true,
        }
    }
}

/// Windows process-tree containment via Job Objects.
///
/// `std::process::Command` cannot place a child in a Job Object, so the
/// small kernel32 surface needed here is declared directly instead of
/// taking a new dependency. The probe child is created suspended, assigned
/// to a per-run job, and only then resumed. Descendants created by the child
/// join the same job automatically (unless they request breakaway, which the
/// job does not grant), so no descendant can run outside the job even when
/// the child would otherwise spawn a grandchild and exit immediately.
/// `taskkill /T` remains only as a fallback when job setup fails.
#[cfg(windows)]
mod job {
    use std::os::raw::{c_int, c_void};

    /// Creation flag for spawning a process whose primary thread is
    /// suspended until containment is established.
    pub(super) const CREATE_SUSPENDED: u32 = 0x0000_0004;
    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
    const THREAD_SUSPEND_RESUME: u32 = 0x0000_0002;
    /// Kill remaining job members when the last job handle closes. This is
    /// the backstop for paths that return while a detached descendant is
    /// still alive: normal completion drains output first, so members still
    /// alive at close time are definitionally stragglers, and the timeout
    /// path terminates the job explicitly before close.
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: c_int = 9;

    type Handle = *mut c_void;

    #[repr(C)]
    struct ThreadEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_thread_id: u32,
        th32_owner_process_id: u32,
        tp_base_pri: i32,
        tp_delta_pri: i32,
        dw_flags: u32,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<ThreadEntry32>() == 28);
    };

    /// Mirrors `JOBOBJECT_BASIC_LIMIT_INFORMATION`. `PriorityClass` and
    /// `SchedulingClass` are part of the SDK layout: omitting them shortens
    /// the extended structure (136 instead of 144 bytes on x64), so
    /// `SetInformationJobObject` rejects the buffer with `ERROR_BAD_LENGTH`
    /// and containment silently degrades to the `taskkill` fallback.
    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    // Compile-time layout verification against the Windows SDK definitions.
    // A wrong size or field offset here is exactly the failure that silently
    // disabled native containment, so it must not compile instead of
    // degrading at runtime. Only x64 is asserted: that is the architecture
    // this workspace ships and tests.
    #[cfg(target_pointer_width = "64")]
    const _: () = {
        use std::mem::offset_of;
        assert!(size_of::<JobObjectBasicLimitInformation>() == 64);
        assert!(align_of::<JobObjectBasicLimitInformation>() == 8);
        assert!(offset_of!(JobObjectBasicLimitInformation, limit_flags) == 16);
        assert!(offset_of!(JobObjectBasicLimitInformation, minimum_working_set_size) == 24);
        assert!(offset_of!(JobObjectBasicLimitInformation, active_process_limit) == 40);
        assert!(offset_of!(JobObjectBasicLimitInformation, affinity) == 48);
        assert!(offset_of!(JobObjectBasicLimitInformation, priority_class) == 56);
        assert!(offset_of!(JobObjectBasicLimitInformation, scheduling_class) == 60);
        assert!(size_of::<IoCounters>() == 48);
        assert!(size_of::<JobObjectExtendedLimitInformation>() == 144);
        assert!(offset_of!(JobObjectExtendedLimitInformation, io_info) == 64);
        assert!(offset_of!(JobObjectExtendedLimitInformation, process_memory_limit) == 112);
        assert!(offset_of!(JobObjectExtendedLimitInformation, peak_job_memory_used) == 136);
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            class: c_int,
            info: *const c_void,
            info_len: u32,
        ) -> c_int;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> c_int;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> c_int;
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
        fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry32) -> c_int;
        fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry32) -> c_int;
        fn OpenThread(desired_access: u32, inherit_handle: c_int, thread_id: u32) -> Handle;
        fn ResumeThread(thread: Handle) -> u32;
        fn CloseHandle(object: Handle) -> c_int;
    }

    /// Resume every thread of a freshly spawned suspended process. The
    /// process has not executed user code yet, so it has only its primary
    /// thread; enumerating by PID avoids relying on undocumented creation
    /// info. Returns an error if no thread could be resumed so the caller
    /// fails closed instead of returning a stuck probe.
    pub(super) fn resume_process(pid: u32) -> std::io::Result<()> {
        // SAFETY: Snapshot with no attributes returns a handle or the invalid
        // sentinel; the sentinel is checked before use and the handle closed
        // on every path below.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot as isize == -1 {
            return Err(std::io::Error::last_os_error());
        }
        let mut entry = ThreadEntry32 {
            dw_size: u32::try_from(size_of::<ThreadEntry32>()).unwrap_or(u32::MAX),
            cnt_usage: 0,
            th32_thread_id: 0,
            th32_owner_process_id: 0,
            tp_base_pri: 0,
            tp_delta_pri: 0,
            dw_flags: 0,
        };
        let mut resumed = 0usize;
        let mut failure: Option<std::io::Error> = None;
        // SAFETY: `entry` is a properly sized THREADENTRY32 owned by this
        // function; dw_size was set before the first call.
        let mut has_entry = unsafe { Thread32First(snapshot, &mut entry) } != 0;
        while has_entry {
            if entry.th32_owner_process_id == pid {
                // SAFETY: thread id comes from the system snapshot; a null
                // return is checked and reported if no thread was resumed.
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32_thread_id) };
                if thread.is_null() {
                    failure = Some(std::io::Error::last_os_error());
                } else {
                    // SAFETY: `thread` is a live handle with SUSPEND_RESUME.
                    let previous = unsafe { ResumeThread(thread) };
                    if previous == u32::MAX && failure.is_none() {
                        failure = Some(std::io::Error::last_os_error());
                    } else if previous != u32::MAX {
                        resumed += 1;
                    }
                    // SAFETY: `thread` is owned by this scope.
                    unsafe {
                        CloseHandle(thread);
                    }
                }
            }
            // SAFETY: snapshot and entry remain valid for the enumeration.
            has_entry = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
        }
        // SAFETY: `snapshot` is a live snapshot handle owned by this scope.
        unsafe {
            CloseHandle(snapshot);
        }
        if resumed == 0 {
            return Err(failure.unwrap_or_else(|| {
                std::io::Error::other(format!("no suspended thread found for probe process {pid}"))
            }));
        }
        Ok(())
    }

    pub(super) struct JobGuard {
        handle: Handle,
    }

    // Test-only observability: the regression this guards against was a
    // silently failing setup that still made every timeout test pass via
    // the `taskkill` fallback. Recording the outcome per call lets a test
    // assert native containment was actually established.
    #[cfg(test)]
    thread_local! {
        static LAST_ASSIGNMENT: std::cell::Cell<Option<bool>> =
            const { std::cell::Cell::new(None) };
        static FAIL_NEXT_ASSIGNMENT: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    /// Force the next job assignment attempted on this thread to fail,
    /// exercising the `taskkill` fallback independently of native
    /// containment.
    #[cfg(test)]
    pub(super) fn force_next_assignment_failure() {
        FAIL_NEXT_ASSIGNMENT.with(|flag| flag.set(true));
    }

    /// Whether the last assignment attempted on this thread established the
    /// job. `None` means assignment was never attempted.
    #[cfg(test)]
    pub(super) fn last_assignment_succeeded() -> Option<bool> {
        LAST_ASSIGNMENT.with(std::cell::Cell::get)
    }

    #[cfg(test)]
    fn record_assignment(outcome: bool) {
        LAST_ASSIGNMENT.with(|cell| cell.set(Some(outcome)));
    }

    impl JobGuard {
        /// Create a kill-on-close job and assign the freshly spawned child.
        /// Returns `None` when any step fails; the caller falls back to the
        /// `taskkill` path. A `None` here never blocks the probe: every
        /// failure mode below still ends in `child.kill()` plus a bounded
        /// wait.
        pub(super) fn assign(child: &std::process::Child) -> Option<Self> {
            use std::os::windows::io::AsRawHandle;
            #[cfg(test)]
            {
                record_assignment(false);
                if FAIL_NEXT_ASSIGNMENT.with(|flag| flag.replace(false)) {
                    return None;
                }
            }
            // SAFETY: null attributes and name request a default unnamed job;
            // a null return signals failure and is checked below.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return None;
            }
            let guard = Self { handle };
            let mut limits = JobObjectExtendedLimitInformation::default();
            limits.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let info_len = match u32::try_from(size_of::<JobObjectExtendedLimitInformation>()) {
                Ok(len) => len,
                Err(_) => return None,
            };
            // SAFETY: `handle` is a live job handle owned by `guard`, and
            // `limits` outlives the call. A zero return signals failure.
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    &limits as *const JobObjectExtendedLimitInformation as *const c_void,
                    info_len,
                )
            };
            if ok == 0 {
                return None;
            }
            let process = child.as_raw_handle() as Handle;
            // SAFETY: `process` is the live child's handle as reported by
            // std; the child was just spawned and has not been waited on.
            // A zero return (e.g. faultline itself already runs inside a
            // job that forbids nesting) signals failure.
            let ok = unsafe { AssignProcessToJobObject(handle, process) };
            if ok == 0 {
                return None;
            }
            #[cfg(test)]
            record_assignment(true);
            Some(guard)
        }

        /// Terminate every process currently in the job. Returns whether the
        /// call was accepted; processes die asynchronously, so the caller
        /// still reaps the direct child with a bounded wait.
        pub(super) fn terminate(&self) -> bool {
            // SAFETY: `handle` is a live job handle owned by this guard.
            unsafe { TerminateJobObject(self.handle, 1) != 0 }
        }
    }

    impl Drop for JobGuard {
        fn drop(&mut self) {
            // SAFETY: `handle` is a live job handle owned by this guard and
            // is never closed elsewhere.
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// Drain both streams after the child exits, sharing one grace-period
/// deadline in alternating quanta. A grandchild spewing (or silently
/// holding) stdout cannot consume the whole grace period and starve
/// already-queued stderr chunks.
///
/// Returns whether each stream reached EOF. A stream that is still held
/// open at the deadline lost whatever it wrote after the last collected
/// chunk, so the caller treats "not at EOF" as dropped output rather than
/// silently presenting a short preview as complete.
fn drain_remaining(
    stdout_reader: &Receiver<std::io::Result<Vec<u8>>>,
    stderr_reader: &Receiver<std::io::Result<Vec<u8>>>,
    stdout_output: &mut CappedOutput,
    stderr_output: &mut CappedOutput,
    reader_error: &mut Option<String>,
) -> (bool, bool) {
    let deadline = Instant::now() + READER_GRACE;
    let mut stdout_done = false;
    let mut stderr_done = false;
    while !(stdout_done && stderr_done) {
        if Instant::now() >= deadline {
            break;
        }
        // Each stream gets a freshly computed quantum: a quantum that went
        // stale while the other stream drained would make
        // `drain_until_deadline` return without touching queued chunks.
        if !stdout_done {
            let quantum = (Instant::now() + Duration::from_millis(100)).min(deadline);
            stdout_done = drain_until_deadline(
                stdout_reader,
                "stdout",
                stdout_output,
                reader_error,
                quantum,
            );
        }
        if !stderr_done {
            if Instant::now() >= deadline {
                break;
            }
            let quantum = (Instant::now() + Duration::from_millis(100)).min(deadline);
            stderr_done = drain_until_deadline(
                stderr_reader,
                "stderr",
                stderr_output,
                reader_error,
                quantum,
            );
        }
    }
    // One last nonblocking sweep of both queues: a chunk can be queued
    // during the final quantum of the other stream, and hitting the shared
    // deadline must not discard an already-produced diagnostic. This does
    // not extend the grace period; it only collects what is already there.
    drain_available(stdout_reader, "stdout", stdout_output, reader_error);
    drain_available(stderr_reader, "stderr", stderr_output, reader_error);
    (stdout_done, stderr_done)
}

/// Kill the probe and its descendants so timeouts do not leave
/// grandchildren running against a removed worktree.
///
/// Linux kills the child's process group; a descendant that escapes the
/// group via `setsid`/`setpgid` escapes this kill (Windows job
/// containment has no equivalent gap). Windows terminates the job the
/// child was assigned to at spawn (see `job`); when job setup failed, it
/// falls back to a bounded `taskkill /T` invocation. Other platforms
/// signal the direct child only. Either way the direct child is also
/// signalled via `child.kill()`.
///
/// On Windows this deliberately goes further than Unix: the job handle is
/// kill-on-close, so descendants that outlive even a normally-exiting
/// probe are reaped when the run completes instead of lingering against
/// the worktree. Unix leaves normally-exiting grandchildren alone.
#[cfg(target_os = "linux")]
fn kill_child_tree(child: &mut Child) {
    {
        let pid = child.id() as i32;
        // SAFETY: `pid` is the live child's id and the child was spawned
        // in its own process group, so `-pid` names exactly that group.
        let rc = unsafe { libc::kill(-pid, libc::SIGKILL) };
        if rc == 0 {
            return;
        }
    }
    let _ = child.kill();
}

/// Last-resort tree kill for platforms without a group or job primitive:
/// signal the direct child; descendants are out of reach here.
#[cfg(not(any(target_os = "linux", windows)))]
fn kill_child_tree(child: &mut Child) {
    let _ = child.kill();
}

/// Windows half of `kill_child_tree`: prefer job termination, fall back to
/// a bounded `taskkill /T` when no job is assigned, and always signal the
/// direct child as well.
#[cfg(windows)]
fn kill_child_tree(child: &mut Child, job: Option<&job::JobGuard>) {
    match job {
        Some(job) => {
            // Terminating the job kills the whole descendant tree at once.
            // Only processes that escaped before assignment (see `job`) can
            // survive this; the direct child is reaped below.
            let _ = job.terminate();
        }
        None => run_taskkill_bounded(child.id()),
    }
    let _ = child.kill();
}

/// Best-effort `taskkill /PID <pid> /T /F` with a deadline. `taskkill` has
/// no timeout flag of its own, so a wedged helper is abandoned (leaking at
/// most one helper process) rather than allowed to wedge the probe.
#[cfg(windows)]
fn run_taskkill_bounded(pid: u32) {
    let mut taskkill = match Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return,
    };
    let deadline = Instant::now() + TASKKILL_GRACE;
    loop {
        match taskkill.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return,
        }
    }
    // Abandon the wedged helper; `Drop` closes our handle to it.
    let _ = taskkill.kill();
}

/// Hand an unreaped child to a detached waiter so a late exit is reaped
/// instead of lingering as a zombie in a long-lived caller. The probe's
/// deadline has already expired, so this never blocks the caller. If the
/// waiter cannot be started, dropping the child is no worse than the
/// previous behavior.
fn reap_in_background(mut child: Child) {
    let _ = thread::Builder::new()
        .name("faultline-probe-late-reaper".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
}

/// Wait for `child` until `grace` elapses. Returns the exit status when the
/// child is reaped in time and `None` when it is not; the caller then
/// returns the timeout observation instead of hanging forever. I/O errors
/// from `try_wait` itself are still reported.
fn wait_bounded(child: &mut Child, grace: Duration) -> Result<Option<std::process::ExitStatus>> {
    let deadline = Instant::now() + grace;
    loop {
        match child
            .try_wait()
            .map_err(|err| FaultlineError::Probe(err.to_string()))?
        {
            Some(status) => return Ok(Some(status)),
            None => {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn capture_foreground(
    command: &mut Command,
    started: Instant,
    timeout: Duration,
) -> Result<CapturedProbe> {
    #[cfg(windows)]
    let (mut child, job) = {
        use std::os::windows::process::CommandExt;
        command.creation_flags(job::CREATE_SUSPENDED);
        let mut child = command
            .spawn()
            .map_err(|err| FaultlineError::Probe(err.to_string()))?;
        // Contain the suspended child before its first instruction executes;
        // then resume it. `None` (job setup failed) selects the bounded
        // `taskkill` fallback at kill time but the child still runs.
        let job = job::JobGuard::assign(&child);
        if let Err(err) = job::resume_process(child.id()) {
            terminate_after_setup_failure(&mut child, job.as_ref());
            return Err(FaultlineError::Probe(format!(
                "failed to resume contained probe process: {err}"
            )));
        }
        (child, job)
    };
    #[cfg(not(windows))]
    let mut child = command
        .spawn()
        .map_err(|err| FaultlineError::Probe(err.to_string()))?;

    // Drain both pipes while the child is running. Waiting for the child before
    // reading can deadlock once either operating-system pipe buffer fills.
    // A capture failure returns early, so the live child is terminated
    // here instead of being left running against the worktree.
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            #[cfg(windows)]
            terminate_after_setup_failure(&mut child, job.as_ref());
            #[cfg(not(windows))]
            terminate_after_setup_failure(&mut child);
            return Err(FaultlineError::Probe(
                "failed to capture probe stdout".to_string(),
            ));
        }
    };
    let stderr = match child.stderr.take() {
        Some(stderr) => stderr,
        None => {
            #[cfg(windows)]
            terminate_after_setup_failure(&mut child, job.as_ref());
            #[cfg(not(windows))]
            terminate_after_setup_failure(&mut child);
            return Err(FaultlineError::Probe(
                "failed to capture probe stderr".to_string(),
            ));
        }
    };
    let stdout_reader = match spawn_stream_reader(stdout, "stdout") {
        Ok(reader) => reader,
        Err(err) => {
            #[cfg(windows)]
            terminate_after_setup_failure(&mut child, job.as_ref());
            #[cfg(not(windows))]
            terminate_after_setup_failure(&mut child);
            return Err(err);
        }
    };
    let stderr_reader = match spawn_stream_reader(stderr, "stderr") {
        Ok(reader) => reader,
        Err(err) => {
            #[cfg(windows)]
            terminate_after_setup_failure(&mut child, job.as_ref());
            #[cfg(not(windows))]
            terminate_after_setup_failure(&mut child);
            return Err(err);
        }
    };

    // Bounded accumulation: a fast-spewing probe must apply backpressure
    // to the readers instead of growing this buffer without limit. The
    // observation truncates to the preview limit afterwards.
    let mut stdout_output = CappedOutput::new(DEFAULT_TRUNCATION_LIMIT);
    let mut stderr_output = CappedOutput::new(DEFAULT_TRUNCATION_LIMIT);
    let mut reader_error: Option<String> = None;

    let mut timed_out = false;
    let status: Option<ExitStatus> = loop {
        drain_available(
            &stdout_reader,
            "stdout",
            &mut stdout_output,
            &mut reader_error,
        );
        drain_available(
            &stderr_reader,
            "stderr",
            &mut stderr_output,
            &mut reader_error,
        );
        if let Some(status) = child
            .try_wait()
            .map_err(|err| FaultlineError::Probe(err.to_string()))?
        {
            break Some(status);
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            #[cfg(windows)]
            kill_child_tree(&mut child, job.as_ref());
            #[cfg(not(windows))]
            kill_child_tree(&mut child);
            // The tree kill is already issued; a child that cannot be
            // reaped in time yields `None` and the timeout observation
            // below instead of hanging `run` past its deadline.
            break wait_bounded(&mut child, POST_KILL_WAIT)?;
        }
        thread::sleep(Duration::from_millis(20));
    };

    // Drain what is left, but only for a bounded grace period: a
    // grandchild that inherited the pipes must not hang the probe.
    let (stdout_eof, stderr_eof) = drain_remaining(
        &stdout_reader,
        &stderr_reader,
        &mut stdout_output,
        &mut stderr_output,
        &mut reader_error,
    );
    // A stream still held open at the deadline may have written content we
    // never saw; mark it so the preview is not presented as complete.
    stdout_output.dropped |= !stdout_eof;
    stderr_output.dropped |= !stderr_eof;
    // A child that survived the bounded post-kill wait is still owned by
    // this process. Dropping it would leave a zombie on its eventual exit,
    // so hand it to a detached waiter while still returning the timeout
    // observation promptly. This must happen before any early return.
    if status.is_none() {
        reap_in_background(child);
    }
    if let Some(message) = reader_error {
        return Err(FaultlineError::Probe(message));
    }
    Ok(CapturedProbe {
        status,
        timed_out,
        stdout: stdout_output.bytes,
        stderr: stderr_output.bytes,
        stdout_dropped: stdout_output.dropped,
        stderr_dropped: stderr_output.dropped,
    })
}

#[derive(Debug, Default, Clone)]
pub struct ExecProbeAdapter;

#[cfg(target_os = "linux")]
struct CancellableProbe<'a>(Option<&'a AtomicBool>);

#[cfg(target_os = "linux")]
impl ProbePort for CancellableProbe<'_> {
    fn run(&self, checkout: &CheckedOutRevision, probe: &ProbeSpec) -> Result<ProbeObservation> {
        match self.0 {
            Some(cancelled) => ExecProbeAdapter.run_cancellable(checkout, probe, cancelled),
            None => ExecProbeAdapter.run(checkout, probe),
        }
    }
}

impl ExecProbeAdapter {
    /// Whether inherited stdin allows Linux group cleanup without changing terminal job control.
    #[cfg(target_os = "linux")]
    pub fn uses_owned_process_group() -> bool {
        !std::io::stdin().is_terminal()
    }

    /// Bind a cancellation flag for nonterminal runs. With no flag, use normal probe dispatch.
    #[cfg(target_os = "linux")]
    pub fn with_cancellation(cancelled: Option<&AtomicBool>) -> impl ProbePort + '_ {
        CancellableProbe(cancelled)
    }

    /// Run a Linux probe in an owned group with a cooperative cancellation flag.
    ///
    /// This is the explicit grouped entry point for callers with nonterminal stdin.
    /// Use the default probe port to preserve inherited terminal input. A caller may
    /// set `cancelled` from another thread to request the bounded shutdown path.
    #[cfg(target_os = "linux")]
    pub fn run_cancellable(
        &self,
        checkout: &CheckedOutRevision,
        probe: &ProbeSpec,
        cancelled: &AtomicBool,
    ) -> Result<ProbeObservation> {
        self.run_with_limit(
            checkout,
            probe,
            DEFAULT_TRUNCATION_LIMIT,
            |command, started, timeout| {
                unix::capture(command, started, timeout, || {
                    cancelled.load(Ordering::Relaxed)
                })
            },
        )
    }

    fn capture_default(
        command: &mut Command,
        started: Instant,
        timeout: Duration,
    ) -> Result<CapturedProbe> {
        // A probe reading a terminal must stay in the inherited foreground group.
        #[cfg(target_os = "linux")]
        if Self::uses_owned_process_group() {
            return unix::capture(command, started, timeout, || false);
        }
        capture_foreground(command, started, timeout)
    }

    /// Run a probe with a custom truncation limit. Used internally and for testing.
    fn run_with_limit(
        &self,
        checkout: &CheckedOutRevision,
        probe: &ProbeSpec,
        truncation_limit: usize,
        capture: impl FnOnce(&mut Command, Instant, Duration) -> Result<CapturedProbe>,
    ) -> Result<ProbeObservation> {
        let kind = probe.kind();
        let timeout = Duration::from_secs(probe.timeout_seconds());
        #[cfg(windows)]
        reject_cmd_on_network_path(&checkout.path, probe)?;
        let mut command = build_command(probe);
        command
            .current_dir(&checkout.path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Probes are non-interactive predicates; on Windows a shared
        // console stdin would let a probe stall on operator input. (On
        // Linux the foreground path deliberately inherits a terminal
        // stdin so interactive job control keeps working; the owned-group
        // path configures its own process group and stdin in unix.rs.)
        #[cfg(windows)]
        command.stdin(Stdio::null());

        let started = Instant::now();
        let CapturedProbe {
            status,
            timed_out,
            stdout,
            stderr,
            stdout_dropped,
            stderr_dropped,
        } = capture(&mut command, started, timeout)?;
        let exit_code = status.as_ref().and_then(|status| status.code());

        #[cfg(unix)]
        let signal_number = {
            use std::os::unix::process::ExitStatusExt;
            status.as_ref().and_then(|status| status.signal())
        };
        #[cfg(not(unix))]
        let signal_number: Option<i32> = None;

        let class = classify(exit_code, timed_out, signal_number);

        Ok(ProbeObservation {
            commit: checkout.commit.clone(),
            class,
            kind,
            exit_code,
            timed_out,
            duration_ms: started.elapsed().as_millis() as u64,
            stdout: preview_output(&stdout, truncation_limit, stdout_dropped),
            stderr: preview_output(&stderr, truncation_limit, stderr_dropped),
            sequence_index: 0,
            signal_number,
            probe_command: format_probe_command(probe),
            working_dir: checkout.path.display().to_string(),
            flake_signal: None,
        })
    }
}

impl ProbePort for ExecProbeAdapter {
    fn run(&self, checkout: &CheckedOutRevision, probe: &ProbeSpec) -> Result<ProbeObservation> {
        self.run_with_limit(
            checkout,
            probe,
            DEFAULT_TRUNCATION_LIMIT,
            Self::capture_default,
        )
    }
}

/// Returns the effective command string for diagnostic reproducibility.
///
/// For `Exec` probes, returns the program followed by its arguments (e.g., `"cargo test --lib"`).
/// For `Shell` probes, returns the shell invocation with the script (e.g., `"sh -c 'cargo test'"`).
pub fn format_probe_command(probe: &ProbeSpec) -> String {
    match probe {
        ProbeSpec::Exec { program, args, .. } => {
            if args.is_empty() {
                program.clone()
            } else {
                format!("{} {}", program, args.join(" "))
            }
        }
        ProbeSpec::Shell { shell, script, .. } => {
            let (program, flag): (&str, &str) = match shell {
                ShellKind::Default => {
                    if cfg!(windows) {
                        ("cmd", "/C")
                    } else {
                        ("sh", "-c")
                    }
                }
                ShellKind::PosixSh => ("sh", "-c"),
                ShellKind::Cmd => ("cmd", "/C"),
                ShellKind::PowerShell => ("powershell", "-Command"),
            };
            format!("{} {} '{}'", program, flag, script)
        }
    }
}

/// cmd.exe cannot start in a network directory. It falls back to the Windows
/// directory, where a predicate would test, or modify, the wrong files.
#[cfg(windows)]
fn reject_cmd_on_network_path(checkout: &std::path::Path, probe: &ProbeSpec) -> Result<()> {
    use std::path::{Component, Prefix};
    let runs_cmd = matches!(
        probe,
        ProbeSpec::Shell {
            shell: ShellKind::Default | ShellKind::Cmd,
            ..
        }
    );
    let on_network = matches!(
        checkout.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
    );
    if runs_cmd && on_network {
        return Err(FaultlineError::Probe(format!(
            "cmd.exe cannot run in the network directory {}; \
             use --shell powershell or a clone on a local drive",
            checkout.display()
        )));
    }
    Ok(())
}

fn build_command(probe: &ProbeSpec) -> Command {
    let (mut command, env) = match probe {
        ProbeSpec::Exec {
            program, args, env, ..
        } => {
            let mut command = Command::new(program);
            command.args(args);
            (command, env)
        }
        ProbeSpec::Shell {
            shell, script, env, ..
        } => {
            let command = match shell {
                ShellKind::Default if cfg!(windows) => cmd_command(script),
                ShellKind::Cmd => cmd_command(script),
                ShellKind::Default | ShellKind::PosixSh => {
                    let mut command = Command::new("sh");
                    command.args(["-c", script]);
                    command
                }
                ShellKind::PowerShell => {
                    let mut command = Command::new("powershell");
                    command
                        .arg("-Command")
                        .arg(format!("{script}{POWERSHELL_EXIT_EPILOGUE}"));
                    command
                }
            };
            (command, env)
        }
    };
    for variable in REPOSITORY_GIT_VARIABLES {
        command.env_remove(variable);
    }
    // The operator's explicit variables win over the removals above.
    for (key, value) in env {
        command.env(key, value);
    }
    command
}

/// Build a `cmd.exe` invocation that runs `script` verbatim.
///
/// `Command::arg` escapes embedded double quotes as `\"`, which cmd.exe does
/// not understand. With `/S`, cmd strips exactly the outer quote pair and
/// leaves the rest of the line alone, so nothing inside it may be escaped.
fn cmd_command(script: &str) -> Command {
    let mut command = Command::new("cmd");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.raw_arg(format!("/S /C \"{script}\""));
    }
    #[cfg(not(windows))]
    command.args(["/C", script]);
    command
}

pub fn classify(
    exit_code: Option<i32>,
    timed_out: bool,
    signal_number: Option<i32>,
) -> ObservationClass {
    if timed_out {
        ObservationClass::Indeterminate
    } else {
        match exit_code {
            Some(0) => ObservationClass::Pass,
            Some(125) => ObservationClass::Skip,
            Some(_) => ObservationClass::Fail,
            None if signal_number.is_some() => {
                // Signal kill without timeout — Indeterminate
                ObservationClass::Indeterminate
            }
            None => {
                // Unknown termination — Indeterminate
                ObservationClass::Indeterminate
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use faultline_codes::{ObservationClass, ProbeKind};
    use faultline_types::{CheckedOutRevision, CommitId, ShellKind};
    use proptest::prelude::*;
    use std::error::Error;

    // Feature: v01-release-train, Property 1: Exit Code Classification
    // **Validates: Requirements 2.3, 2.4, 2.5, 2.6**
    fn exit_code_strategy() -> impl Strategy<Value = Option<i32>> {
        prop_oneof![Just(None), any::<i32>().prop_map(Some),]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        #[test]
        fn prop_exit_code_classification(exit_code in exit_code_strategy(), timed_out in any::<bool>()) {
            let result = classify(exit_code, timed_out, None);

            let expected = if timed_out {
                ObservationClass::Indeterminate
            } else {
                match exit_code {
                    Some(0) => ObservationClass::Pass,
                    Some(125) => ObservationClass::Skip,
                    Some(_) => ObservationClass::Fail,
                    None => ObservationClass::Indeterminate,
                }
            };

            prop_assert_eq!(result, expected,
                "classify({:?}, {}) returned {:?}, expected {:?}",
                exit_code, timed_out, result, expected
            );
        }
    }

    // Feature: v01-hardening, Property 27: Signal-Aware Exit Code Classification
    // **Validates: Requirements 5.1, 5.2**
    fn signal_number_strategy() -> impl Strategy<Value = Option<i32>> {
        prop_oneof![Just(None), any::<i32>().prop_map(Some),]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        #[test]
        fn prop_signal_aware_exit_code_classification(
            exit_code in exit_code_strategy(),
            timed_out in any::<bool>(),
            signal_number in signal_number_strategy(),
        ) {
            let result = classify(exit_code, timed_out, signal_number);

            let expected = if timed_out {
                ObservationClass::Indeterminate
            } else {
                match exit_code {
                    Some(0) => ObservationClass::Pass,
                    Some(125) => ObservationClass::Skip,
                    Some(_) => ObservationClass::Fail,
                    None if signal_number.is_some() => ObservationClass::Indeterminate,
                    None => ObservationClass::Indeterminate,
                }
            };

            prop_assert_eq!(result, expected,
                "classify({:?}, {}, {:?}) returned {:?}, expected {:?}",
                exit_code, timed_out, signal_number, result, expected
            );
        }
    }

    // Feature: v01-release-train, Property 2: Observation Structural Completeness
    // Feature: v01-hardening, Property 28: Observation Structural Completeness (Extended)
    // **Validates: Requirements 2.7, 4.7, 5.4**

    fn arb_commit_id() -> impl Strategy<Value = CommitId> {
        "[a-f0-9]{8,40}".prop_map(CommitId)
    }

    fn arb_probe_kind() -> impl Strategy<Value = ProbeKind> {
        prop_oneof![
            Just(ProbeKind::Build),
            Just(ProbeKind::Test),
            Just(ProbeKind::Lint),
            Just(ProbeKind::PerfThreshold),
            Just(ProbeKind::Custom),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        #[test]
        fn prop_observation_structural_completeness(
            commit_id in arb_commit_id(),
            kind in arb_probe_kind(),
        ) {
            let tmp_dir = tempfile::tempdir()
                .map_err(|err| TestCaseError::fail(format!("failed to create temp dir: {err}")))?;

            let probe = ProbeSpec::Shell {
                kind,
                shell: ShellKind::Default,
                script: "echo hello".to_string(),
                env: vec![],
                timeout_seconds: 30,
            };

            let checkout = CheckedOutRevision {
                commit: commit_id.clone(),
                path: tmp_dir.path().to_path_buf(),
            };

            let adapter = ExecProbeAdapter;
            let obs = adapter
                .run(&checkout, &probe)
                .map_err(|err| TestCaseError::fail(format!("probe should succeed: {err}")))?;

            // commit is non-empty
            prop_assert!(!obs.commit.0.is_empty(), "commit must be non-empty");
            // commit matches the input
            prop_assert_eq!(&obs.commit, &commit_id, "commit must match input");

            // exit_code is Some (process exited normally, no timeout)
            prop_assert!(obs.exit_code.is_some(), "exit_code must be Some for a normally exiting process");

            // timed_out is false (echo hello completes well within 30s)
            prop_assert!(!obs.timed_out, "timed_out must be false for a fast command");

            // duration_ms is non-negative (always true for u64, but verify it was set)
            // duration_ms >= 0 is trivially true for u64

            // stdout and stderr are captured strings
            // stdout should contain "hello" from echo
            prop_assert!(obs.stdout.contains("hello"), "stdout must capture echo output, got: {:?}", obs.stdout);
            // stderr is a String (may be empty, that's fine)

            // class matches the exit code classification
            let expected_class = classify(obs.exit_code, obs.timed_out, obs.signal_number);
            prop_assert_eq!(obs.class, expected_class,
                "class must match classify(exit_code={:?}, timed_out={}, signal_number={:?})",
                obs.exit_code, obs.timed_out, obs.signal_number
            );

            // kind matches the input probe kind
            prop_assert_eq!(obs.kind, kind, "kind must match the probe spec kind");

            // Property 28 (Extended): probe_command is non-empty
            prop_assert!(!obs.probe_command.is_empty(), "probe_command must be non-empty for diagnostic reproducibility");

            // Property 28 (Extended): working_dir is non-empty
            prop_assert!(!obs.working_dir.is_empty(), "working_dir must be non-empty for diagnostic reproducibility");

            // Property 28 (Extended): working_dir matches the checkout path
            prop_assert_eq!(obs.working_dir, checkout.path.display().to_string(),
                "working_dir must match the checkout path");
        }
    }

    #[test]
    fn truncate_output_under_limit_unchanged() {
        let input = "short output";
        let result = truncate_output(input, DEFAULT_TRUNCATION_LIMIT);
        assert_eq!(result, input);
    }

    #[test]
    fn truncate_output_at_limit_unchanged() {
        let input = "a".repeat(DEFAULT_TRUNCATION_LIMIT);
        let result = truncate_output(&input, DEFAULT_TRUNCATION_LIMIT);
        assert_eq!(result, input);
    }

    #[test]
    fn preview_marks_dropped_output_even_at_exact_cap() {
        // 65_537 bytes written into a 65_536 cap leaves exactly the cap
        // retained: the loss is invisible in the bytes, so only the dropped
        // flag can justify the marker.
        let retained = vec![b'a'; DEFAULT_TRUNCATION_LIMIT];
        let marked = preview_output(&retained, DEFAULT_TRUNCATION_LIMIT, true);
        assert!(
            marked.ends_with(TRUNCATION_MARKER),
            "dropped bytes must be marked even when the retained length is exactly the cap"
        );
        let unmarked = preview_output(&retained, DEFAULT_TRUNCATION_LIMIT, false);
        assert_eq!(unmarked, "a".repeat(DEFAULT_TRUNCATION_LIMIT));
        assert!(!unmarked.ends_with(TRUNCATION_MARKER));
    }

    #[test]
    fn truncate_output_over_limit_truncated() {
        let input = "a".repeat(DEFAULT_TRUNCATION_LIMIT + 100);
        let result = truncate_output(&input, DEFAULT_TRUNCATION_LIMIT);
        assert_eq!(
            result.len(),
            DEFAULT_TRUNCATION_LIMIT + TRUNCATION_MARKER.len()
        );
        assert!(result.ends_with(TRUNCATION_MARKER));
        assert_eq!(
            &result[..DEFAULT_TRUNCATION_LIMIT],
            &"a".repeat(DEFAULT_TRUNCATION_LIMIT)
        );

        // The byte limit falls inside this four-byte crab emoji. Truncation must
        // back up to the preceding character boundary instead of panicking.
        let utf8_input = format!("{}🦀tail", "a".repeat(62));
        let utf8_result = truncate_output(&utf8_input, 64);
        assert_eq!(
            utf8_result,
            format!("{}{}", "a".repeat(62), TRUNCATION_MARKER)
        );
    }

    #[test]
    fn truncate_output_empty_string() {
        let result = truncate_output("", DEFAULT_TRUNCATION_LIMIT);
        assert_eq!(result, "");
    }

    // Task 9.6: Probe executor hardening unit tests

    #[cfg(unix)]
    #[test]
    fn signal_termination_sets_signal_number() -> std::result::Result<(), Box<dyn Error>> {
        use faultline_codes::ProbeKind;

        let tmp_dir = tempfile::tempdir()?;
        let checkout = CheckedOutRevision {
            commit: CommitId("abc123".to_string()),
            path: tmp_dir.path().to_path_buf(),
        };

        // Spawn a shell probe that sleeps long enough for us to kill it.
        // The probe adapter polls every 50ms and has a 30s timeout, so
        // we use a short sleep (60s) and rely on the timeout being 1s to
        // trigger a kill. Instead, we use a trick: spawn a process that
        // sends itself SIGTERM immediately.
        let probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::PosixSh,
            script: "kill -TERM $$".to_string(),
            env: vec![],
            timeout_seconds: 10,
        };

        let adapter = ExecProbeAdapter;
        let obs = adapter.run(&checkout, &probe)?;

        // The process killed itself with SIGTERM (signal 15).
        assert!(
            obs.signal_number.is_some(),
            "signal_number should be set when process is killed by a signal, got: {:?}",
            obs.signal_number
        );
        assert_eq!(
            obs.signal_number,
            Some(15),
            "signal_number should be SIGTERM (15)"
        );
        assert_eq!(
            obs.class,
            ObservationClass::Indeterminate,
            "signal-killed process should be classified as Indeterminate"
        );
        assert!(!obs.timed_out, "should not be marked as timed out");
        Ok(())
    }

    #[test]
    fn reader_thread_budget_rejects_excess_and_releases_slots()
    -> std::result::Result<(), Box<dyn Error>> {
        let counter = AtomicUsize::new(0);
        let first = acquire_reader_slot_with(&counter, 2)?;
        let second = acquire_reader_slot_with(&counter, 2)?;
        assert_eq!(counter.load(Ordering::Acquire), 2);
        let rejected = acquire_reader_slot_with(&counter, 2);
        assert!(
            matches!(rejected, Err(FaultlineError::Probe(ref message)) if message.contains("reader thread budget exhausted")),
            "third slot must be rejected with a bounded-resource error"
        );
        drop(first);
        assert_eq!(counter.load(Ordering::Acquire), 1);
        let third = acquire_reader_slot_with(&counter, 2)?;
        drop(second);
        drop(third);
        assert_eq!(counter.load(Ordering::Acquire), 0);
        Ok(())
    }

    #[test]
    fn probe_output_exceeding_limit_is_truncated() -> std::result::Result<(), Box<dyn Error>> {
        // Generate substantially more data than an operating-system pipe can
        // ordinarily buffer on both stdout and stderr. The adapter must drain
        // both streams while the child runs rather than false-timeout waiting
        // for a producer blocked on a full pipe.
        use faultline_codes::ProbeKind;

        let tmp_dir = tempfile::tempdir()?;
        let checkout = CheckedOutRevision {
            commit: CommitId("def456".to_string()),
            path: tmp_dir.path().to_path_buf(),
        };

        let stdout_chunk = "A".repeat(1024);
        let stderr_chunk = "B".repeat(1024);
        let (shell, script) = if cfg!(windows) {
            (
                ShellKind::PowerShell,
                format!(
                    "$outChunk='{stdout_chunk}'; $errChunk='{stderr_chunk}'; \
                     1..2048 | ForEach-Object {{ \
                     [Console]::Out.Write($outChunk); \
                     [Console]::Error.Write($errChunk) }}"
                ),
            )
        } else {
            (
                ShellKind::PosixSh,
                format!(
                    "i=0; while [ \"$i\" -lt 2048 ]; do \
                     printf '%s' '{stdout_chunk}'; \
                     printf '%s' '{stderr_chunk}' >&2; \
                     i=$((i + 1)); done"
                ),
            )
        };

        let probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell,
            script,
            env: vec![],
            timeout_seconds: 30,
        };

        let small_limit: usize = 256;
        let adapter = ExecProbeAdapter;
        let obs = adapter.run_with_limit(
            &checkout,
            &probe,
            small_limit,
            ExecProbeAdapter::capture_default,
        )?;

        assert!(
            !obs.timed_out,
            "large output should not cause a false timeout"
        );
        assert_eq!(obs.class, ObservationClass::Pass);
        assert!(
            obs.stdout.ends_with(TRUNCATION_MARKER),
            "stdout should end with the truncation marker"
        );
        assert!(
            obs.stderr.ends_with(TRUNCATION_MARKER),
            "stderr should end with the truncation marker"
        );
        assert_eq!(
            obs.stdout.len(),
            small_limit + TRUNCATION_MARKER.len(),
            "stdout preview should be exactly limit + marker length"
        );
        assert_eq!(
            obs.stderr.len(),
            small_limit + TRUNCATION_MARKER.len(),
            "stderr preview should be exactly limit + marker length"
        );
        Ok(())
    }

    #[test]
    fn probe_timeout_enforced_for_continuous_output() {
        use faultline_codes::ProbeKind;
        use std::time::Instant;

        let tmp_dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => {
                assert!(false, "tempdir must be created, got: {err:?}");
                return;
            }
        };
        let checkout = CheckedOutRevision {
            commit: CommitId("feed01".to_string()),
            path: tmp_dir.path().to_path_buf(),
        };
        let (shell, script) = if cfg!(windows) {
            (
                ShellKind::PowerShell,
                "while ($true) { [Console]::Out.Write('AAAAAAAAAAAAAAAA') }".to_string(),
            )
        } else {
            (
                ShellKind::PosixSh,
                "while :; do printf 'AAAAAAAAAAAAAAAA'; done".to_string(),
            )
        };
        let probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell,
            script,
            env: vec![],
            timeout_seconds: 1,
        };

        let started = Instant::now();
        let Some(obs) = run_probe(&checkout, &probe) else {
            return;
        };
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "spewing probe must be killed near its timeout, took {:?}",
            started.elapsed()
        );
        assert!(obs.timed_out, "continuous spewer must time out");
        assert_eq!(obs.class, ObservationClass::Indeterminate);
    }

    #[test]
    fn capped_output_discards_beyond_cap() {
        let mut output = CappedOutput::new(10);
        output.push(b"12345");
        output.push(b"67890abc");
        output.push(b"more data that must be drained and discarded");
        assert_eq!(output.bytes, b"1234567890");
    }

    #[test]
    fn drain_remaining_preserves_queued_stderr_when_stdout_held_open() {
        // Simulate a silent grandchild holding stdout open: the stdout
        // sender stays alive but never sends, while a stderr chunk is
        // already queued. The shared grace period must still serve stderr.
        let (stdout_sender, stdout_reader) = mpsc::sync_channel(16);
        let (stderr_sender, stderr_reader) = mpsc::sync_channel(16);
        let _ = stderr_sender.send(Ok(b"err-marker".to_vec()));
        drop(stderr_sender);

        let mut stdout_output = CappedOutput::new(1024);
        let mut stderr_output = CappedOutput::new(1024);
        let mut reader_error: Option<String> = None;
        let started = Instant::now();
        let (stdout_eof, stderr_eof) = drain_remaining(
            &stdout_reader,
            &stderr_reader,
            &mut stdout_output,
            &mut stderr_output,
            &mut reader_error,
        );
        // The stdout holder keeps its sender alive, so the drain runs to the
        // grace deadline; it must still return near it, not hang.
        // No process is spawned here (pure channel simulation), so 8s of
        // headroom over the 2s grace is ample while still catching a hang.
        assert!(
            started.elapsed() < READER_GRACE + Duration::from_secs(8),
            "drain must return near its grace, took {:?}",
            started.elapsed()
        );
        assert!(reader_error.is_none(), "got: {reader_error:?}");
        assert!(
            stderr_output.bytes == b"err-marker",
            "queued stderr must survive a held-open stdout, got: {:?}",
            stderr_output.bytes
        );
        // The held-open stream did not reach EOF, so its preview must be
        // marked incomplete; the closed stream did.
        assert!(!stdout_eof, "held-open stdout must not report EOF");
        assert!(stderr_eof, "closed stderr must report EOF");
        drop(stdout_sender);
    }

    #[test]
    fn wait_bounded_gives_up_on_live_child() {
        use std::process::{Command, Stdio};

        // A live child that is never killed: the bounded wait must return
        // `None` instead of blocking forever. The child is reaped afterwards
        // so the test never leaks it.
        let mut command = if cfg!(windows) {
            let mut command = Command::new("powershell");
            command.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep 120",
            ]);
            command
        } else {
            let mut command = Command::new("sleep");
            command.arg("120");
            command
        };
        let mut child = match command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                assert!(false, "test helper process must spawn, got: {err:?}");
                return;
            }
        };
        let started = Instant::now();
        let status = match wait_bounded(&mut child, Duration::from_millis(500)) {
            Ok(status) => status,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                assert!(false, "wait_bounded must not error, got: {err:?}");
                return;
            }
        };
        assert!(
            status.is_none(),
            "bounded wait must give up on a live child, took {:?}",
            started.elapsed()
        );
        // No process startup is involved (the sleeper is already spawned),
        // so a 10s ceiling leaves wide headroom over the 500ms grace while
        // still catching a hang.
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "bounded wait must return near its grace, took {:?}",
            started.elapsed()
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    fn run_probe(checkout: &CheckedOutRevision, probe: &ProbeSpec) -> Option<ProbeObservation> {
        let adapter = ExecProbeAdapter;
        match adapter.run(checkout, probe) {
            Ok(obs) => Some(obs),
            Err(err) => {
                assert!(false, "probe should complete, got: {err:?}");
                None
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn probe_returns_when_grandchild_holds_stdout_open() {
        use faultline_codes::ProbeKind;

        let tmp_dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => {
                assert!(false, "tempdir must be created, got: {err:?}");
                return;
            }
        };
        let checkout = CheckedOutRevision {
            commit: CommitId("abc999".to_string()),
            path: tmp_dir.path().to_path_buf(),
        };
        // The background subshell inherits stdout and outlives its
        // parent by 30s; the probe must not wait for it.
        let probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::PosixSh,
            script: "(sleep 30) & echo ready".to_string(),
            env: vec![],
            timeout_seconds: 30,
        };

        let started = Instant::now();
        let Some(obs) = run_probe(&checkout, &probe) else {
            return;
        };
        // The 2s post-exit grace dominates the expected ~3-5s; 15s leaves
        // headroom for slow process startup while catching hangs and gross
        // regressions against the 30s sleepers.
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "probe must return promptly, took {:?}",
            started.elapsed()
        );
        assert!(!obs.timed_out);
        assert!(obs.stdout.contains("ready"), "got: {:?}", obs.stdout);
    }

    #[cfg(windows)]
    #[test]
    fn probe_returns_when_grandchild_holds_stdout_open() {
        use faultline_codes::ProbeKind;

        let tmp_dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => {
                assert!(false, "tempdir must be created, got: {err:?}");
                return;
            }
        };
        let checkout = CheckedOutRevision {
            commit: CommitId("abc999".to_string()),
            path: tmp_dir.path().to_path_buf(),
        };
        // The detached grandchild inherits stdout (Start-Process
        // -NoNewWindow shares the parent's pipes; the default new-window
        // mode does not) and outlives its parent; the probe must not wait
        // for it. Kill-on-close reaps the straggler when the run completes.
        let probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::PowerShell,
            script: "$sleeper = Start-Process powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep 30' -PassThru -NoNewWindow; 'ready'; exit 0".to_string(),
            env: vec![],
            timeout_seconds: 30,
        };

        let started = Instant::now();
        let Some(obs) = run_probe(&checkout, &probe) else {
            return;
        };
        // The 2s post-exit grace dominates the expected ~3-5s; 15s leaves
        // headroom for slow process startup while catching hangs and gross
        // regressions against the 30s sleepers.
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "probe must return promptly, took {:?}",
            started.elapsed()
        );
        assert!(!obs.timed_out);
        assert!(obs.stdout.contains("ready"), "got: {:?}", obs.stdout);
    }

    #[cfg(unix)]
    #[test]
    fn probe_stderr_survives_grandchild_holding_stdout_open() {
        use faultline_codes::ProbeKind;

        let tmp_dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => {
                assert!(false, "tempdir must be created, got: {err:?}");
                return;
            }
        };
        let checkout = CheckedOutRevision {
            commit: CommitId("abc998".to_string()),
            path: tmp_dir.path().to_path_buf(),
        };
        // The background subshell holds stdout open silently while stderr
        // already carries data. Both streams share one post-exit grace
        // period in alternating quanta, so the stderr chunk must survive.
        let probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::PosixSh,
            script: "(sleep 30) & echo err-marker >&2".to_string(),
            env: vec![],
            timeout_seconds: 30,
        };

        let started = Instant::now();
        let Some(obs) = run_probe(&checkout, &probe) else {
            return;
        };
        // The 2s post-exit grace dominates the expected ~3-5s; 15s leaves
        // headroom for slow process startup while catching hangs and gross
        // regressions against the 30s sleepers.
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "probe must return promptly, took {:?}",
            started.elapsed()
        );
        assert!(!obs.timed_out);
        assert!(
            obs.stderr.contains("err-marker"),
            "stderr held by stdout grace must not be dropped, got: {:?}",
            obs.stderr
        );
    }

    #[cfg(windows)]
    #[test]
    fn probe_stderr_survives_grandchild_holding_stdout_open() {
        use faultline_codes::ProbeKind;

        let tmp_dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => {
                assert!(false, "tempdir must be created, got: {err:?}");
                return;
            }
        };
        let checkout = CheckedOutRevision {
            commit: CommitId("abc998".to_string()),
            path: tmp_dir.path().to_path_buf(),
        };
        // The detached grandchild inherits stdout (Start-Process
        // -NoNewWindow shares the parent's pipes; the default new-window
        // mode does not) while stderr already carries data. Both streams
        // share one post-exit grace period in alternating quanta, so the
        // stderr chunk must survive.
        let probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::PowerShell,
            script: "$sleeper = Start-Process powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep 30' -PassThru -NoNewWindow; [Console]::Error.WriteLine('err-marker'); exit 0".to_string(),
            env: vec![],
            timeout_seconds: 30,
        };

        let started = Instant::now();
        let Some(obs) = run_probe(&checkout, &probe) else {
            return;
        };
        // The 2s post-exit grace dominates the expected ~3-5s; 15s leaves
        // headroom for slow process startup while catching hangs and gross
        // regressions against the 30s sleepers.
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "probe must return promptly, took {:?}",
            started.elapsed()
        );
        assert!(!obs.timed_out);
        assert!(
            obs.stderr.contains("err-marker"),
            "stderr held by stdout grace must not be dropped, got: {:?}",
            obs.stderr
        );
    }

    #[cfg(windows)]
    #[test]
    fn probe_kills_descendant_tree_on_timeout() {
        use faultline_codes::ProbeKind;
        use std::process::Command;

        fn descendant_running(pid: u32) -> bool {
            let output = match Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output()
            {
                Ok(output) => output,
                Err(_) => return true,
            };
            // A failed lookup says nothing about the descendant: treat it as
            // still running so the test cannot pass on a broken tasklist.
            if !output.status.success() {
                return true;
            }
            // Compare the PID column exactly: a substring match could catch
            // an unrelated process whose PID merely contains ours.
            let needle = pid.to_string();
            let text = String::from_utf8_lossy(&output.stdout);
            text.lines().any(|line| {
                let mut columns = line.split_whitespace();
                columns.next();
                columns.next() == Some(needle.as_str())
            })
        }

        let tmp_dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => {
                assert!(false, "tempdir must be created, got: {err:?}");
                return;
            }
        };
        let pid_file = tmp_dir.path().join("descendant.pid");
        let pid_file_value = match pid_file.to_str() {
            Some(value) => value.to_string(),
            None => {
                assert!(false, "pid file path must be UTF-8");
                return;
            }
        };
        let checkout = CheckedOutRevision {
            commit: CommitId("abc997".to_string()),
            path: tmp_dir.path().to_path_buf(),
        };
        // The probe spawns a detached 60s sleeper, records its PID, then
        // spews until the timeout. Job termination must kill the
        // grandchild: it is still in the job when the timeout fires, so no
        // PID-recycling race applies to the reaping itself. The 15s budget
        // covers slow PowerShell cold starts (including under parallel test
        // load) while still firing well before the 60s sleeper.
        let probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::PowerShell,
            script: "$sleeper = Start-Process powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep 60' -PassThru -WindowStyle Hidden; $sleeper.Id | Out-File -FilePath $env:FAULTLINE_DESCENDANT_PID -Encoding ascii -NoNewline; while ($true) { [Console]::Out.Write('AAAAAAAAAAAAAAAA') }".to_string(),
            env: vec![(
                "FAULTLINE_DESCENDANT_PID".to_string(),
                pid_file_value,
            )],
            timeout_seconds: 15,
        };

        let started = Instant::now();
        let Some(obs) = run_probe(&checkout, &probe) else {
            return;
        };
        assert!(obs.timed_out, "spewing probe must time out");
        assert_eq!(obs.class, ObservationClass::Indeterminate);
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "timed-out probe must return promptly, took {:?}",
            started.elapsed()
        );

        let pid_contents = match std::fs::read_to_string(&pid_file) {
            Ok(contents) => contents,
            Err(err) => {
                assert!(false, "probe must record descendant pid, got: {err:?}");
                return;
            }
        };
        let pid: u32 = match pid_contents.trim().parse() {
            Ok(pid) => pid,
            Err(_) => {
                assert!(false, "pid file must hold a PID, got: {pid_contents:?}");
                return;
            }
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        while descendant_running(pid) {
            if Instant::now() >= deadline {
                assert!(false, "descendant {pid} must die with the timed-out probe");
                return;
            }
            thread::sleep(Duration::from_millis(250));
        }
    }

    /// The script must reach cmd.exe verbatim: MSVCRT-style escaping turns
    /// `"` into `\"`, which cmd.exe treats as different text.
    #[cfg(windows)]
    #[test]
    fn cmd_scripts_preserve_double_quotes() -> std::result::Result<(), Box<dyn Error>> {
        let tmp_dir = tempfile::tempdir()?;
        std::fs::write(tmp_dir.path().join("my file.txt"), "foo bar\r\n")?;
        let checkout = CheckedOutRevision {
            commit: CommitId("abc993".to_string()),
            path: tmp_dir.path().to_path_buf(),
        };
        for shell in [ShellKind::Default, ShellKind::Cmd] {
            for (script, expected) in [
                (r#"if exist "my file.txt" (exit 0) else (exit 1)"#, 0),
                (r#"if exist "no file.txt" (exit 0) else (exit 1)"#, 1),
                (r#"findstr /C:"foo bar" "my file.txt""#, 0),
                (r#""findstr" /C:"foo baz" "my file.txt""#, 1),
                (r#"if exist "my file.txt" exit 125"#, 125),
                ("exit 7", 7),
            ] {
                let probe = ProbeSpec::Shell {
                    kind: ProbeKind::Custom,
                    shell,
                    script: script.to_string(),
                    env: vec![],
                    timeout_seconds: 60,
                };
                let obs = ExecProbeAdapter.run(&checkout, &probe)?;
                assert_eq!(
                    obs.exit_code,
                    Some(expected),
                    "{shell:?} {script}: stdout={:?} stderr={:?}",
                    obs.stdout,
                    obs.stderr
                );
            }
        }
        Ok(())
    }

    /// `powershell -Command` reports 1 for any failed native command, so the
    /// skip code 125 used to be recorded as a failure.
    #[cfg(windows)]
    #[test]
    fn powershell_propagates_native_exit_codes() -> std::result::Result<(), Box<dyn Error>> {
        let tmp_dir = tempfile::tempdir()?;
        let checkout = CheckedOutRevision {
            commit: CommitId("abc992".to_string()),
            path: tmp_dir.path().to_path_buf(),
        };
        for (script, code, class) in [
            ("cmd /c exit 125", 125, ObservationClass::Skip),
            ("cmd /c exit 125 # untestable", 125, ObservationClass::Skip),
            ("exit 125", 125, ObservationClass::Skip),
            ("cmd /c exit 7", 7, ObservationClass::Fail),
            ("cmd /c exit 0", 0, ObservationClass::Pass),
            ("cmd /c exit 3; 'recovered'", 0, ObservationClass::Pass),
            ("Get-Item no-such-file", 1, ObservationClass::Fail),
            ("throw 'broken'", 1, ObservationClass::Fail),
        ] {
            let probe = ProbeSpec::Shell {
                kind: ProbeKind::Custom,
                shell: ShellKind::PowerShell,
                script: script.to_string(),
                env: vec![],
                timeout_seconds: 60,
            };
            let obs = ExecProbeAdapter.run(&checkout, &probe)?;
            assert_eq!(
                (obs.exit_code, obs.class),
                (Some(code), class),
                "{script}: stderr={:?}",
                obs.stderr
            );
            assert!(
                !obs.probe_command.contains("LASTEXITCODE"),
                "the recorded command must stay the operator's own script"
            );
        }

        // Exit-code propagation must not discard formatted output that is
        // still pending when the script ends.
        let probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::PowerShell,
            script: "[pscustomobject]@{ reason = 'pending-marker' }; cmd /c exit 125".to_string(),
            env: vec![],
            timeout_seconds: 60,
        };
        let obs = ExecProbeAdapter.run(&checkout, &probe)?;
        assert_eq!(obs.class, ObservationClass::Skip);
        assert!(
            obs.stdout.contains("pending-marker"),
            "got: {:?}",
            obs.stdout
        );
        Ok(())
    }

    /// Native containment must actually be established. The previous
    /// regression here was invisible to timeout tests: a rejected job
    /// buffer silently fell back to `taskkill`, so every behavioral test
    /// still passed while the job handle was never used.
    #[cfg(windows)]
    #[test]
    fn probe_establishes_native_job_containment() {
        let tmp_dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => {
                assert!(false, "tempdir must be created, got: {err:?}");
                return;
            }
        };
        let checkout = CheckedOutRevision {
            commit: CommitId("abc996".to_string()),
            path: tmp_dir.path().to_path_buf(),
        };
        let probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::PowerShell,
            script: "exit 0".to_string(),
            env: vec![],
            timeout_seconds: 30,
        };

        let Some(obs) = run_probe(&checkout, &probe) else {
            return;
        };
        assert_eq!(obs.class, ObservationClass::Pass);
        assert_eq!(
            job::last_assignment_succeeded(),
            Some(true),
            "probe must be assigned to a native Job Object, not silently downgraded to taskkill"
        );
    }

    /// Native containment outlives the probe: a descendant spawned during
    /// the probe must not keep running (or mutating the checkout) after the
    /// probe reports its verdict and the job handle closes.
    #[cfg(windows)]
    #[test]
    fn probe_job_contains_descendant_after_normal_exit() {
        let tmp_dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => {
                assert!(false, "tempdir must be created, got: {err:?}");
                return;
            }
        };
        let beat = tmp_dir.path().join("beat.txt");
        let beat_value = match beat.to_str() {
            Some(value) => value.to_string(),
            None => {
                assert!(false, "beat path must be UTF-8");
                return;
            }
        };
        let checkout = CheckedOutRevision {
            commit: CommitId("abc995".to_string()),
            path: tmp_dir.path().to_path_buf(),
        };
        // The descendant is spawned after job assignment, so it belongs to
        // the job. It writes outside the inherited pipes, which is the case
        // pipe EOF cannot detect: the leader exits, both streams close, and
        // only the job handle can stop the worker.
        let probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::PowerShell,
            script: "Start-Process powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','while ($true) { Add-Content -LiteralPath $env:FAULTLINE_BEAT -Value beat; Start-Sleep -Milliseconds 50 }' -WindowStyle Hidden | Out-Null; for ($i = 0; $i -lt 1000 -and -not (Test-Path $env:FAULTLINE_BEAT); $i++) { Start-Sleep -Milliseconds 10 }; exit 0".to_string(),
            env: vec![("FAULTLINE_BEAT".to_string(), beat_value)],
            timeout_seconds: 30,
        };

        let Some(obs) = run_probe(&checkout, &probe) else {
            return;
        };
        assert!(!obs.timed_out);
        assert_eq!(job::last_assignment_succeeded(), Some(true));

        // Let any in-flight write land, then require the file to stop
        // growing. A surviving descendant appends every 50ms, so a 600ms
        // window is decisive.
        thread::sleep(Duration::from_millis(400));
        let settled = std::fs::metadata(&beat).map(|meta| meta.len()).unwrap_or(0);
        thread::sleep(Duration::from_millis(600));
        let later = std::fs::metadata(&beat).map(|meta| meta.len()).unwrap_or(0);
        assert!(
            settled > 0,
            "the descendant must have written before the probe returned; otherwise this test is vacuous"
        );
        assert_eq!(
            settled, later,
            "descendant kept writing after the probe returned: native job containment failed"
        );
    }

    /// The `taskkill` fallback is a weaker guarantee, and the test
    /// exercises it explicitly: it contains a *timed-out* probe's
    /// descendant tree, but it cannot reach detached descendants of a
    /// normally-exiting probe (the child is reaped before any tree walk
    /// could safely target it).
    #[cfg(windows)]
    #[test]
    fn probe_taskkill_fallback_contains_timeout_tree() {
        let tmp_dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => {
                assert!(false, "tempdir must be created, got: {err:?}");
                return;
            }
        };
        let beat = tmp_dir.path().join("beat.txt");
        let beat_value = match beat.to_str() {
            Some(value) => value.to_string(),
            None => {
                assert!(false, "beat path must be UTF-8");
                return;
            }
        };
        let checkout = CheckedOutRevision {
            commit: CommitId("abc994".to_string()),
            path: tmp_dir.path().to_path_buf(),
        };
        let probe = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::PowerShell,
            script: "Start-Process powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','while ($true) { Add-Content -LiteralPath $env:FAULTLINE_BEAT -Value beat; Start-Sleep -Milliseconds 50 }' -WindowStyle Hidden | Out-Null; while ($true) { [Console]::Out.Write('AAAAAAAAAAAAAAAA') }".to_string(),
            env: vec![("FAULTLINE_BEAT".to_string(), beat_value)],
            timeout_seconds: 10,
        };

        job::force_next_assignment_failure();
        let Some(obs) = run_probe(&checkout, &probe) else {
            return;
        };
        assert_eq!(job::last_assignment_succeeded(), Some(false));
        assert!(obs.timed_out, "spewing probe must time out");

        thread::sleep(Duration::from_millis(400));
        let settled = std::fs::metadata(&beat).map(|meta| meta.len()).unwrap_or(0);
        thread::sleep(Duration::from_millis(600));
        let later = std::fs::metadata(&beat).map(|meta| meta.len()).unwrap_or(0);
        assert!(
            settled > 0,
            "the descendant must have written before the probe timed out; otherwise this test is vacuous"
        );
        assert_eq!(
            settled, later,
            "taskkill fallback failed to contain the timed-out probe's descendant tree"
        );
    }
}

#[cfg(all(test, windows))]
mod network_path_tests {
    use super::*;
    use faultline_codes::ProbeKind;
    use faultline_types::CommitId;

    #[test]
    fn cmd_predicates_are_rejected_in_network_checkouts() {
        for (path, shell, rejected) in [
            (r"\\server\share\repo", ShellKind::Default, true),
            (r"\\server\share\repo", ShellKind::Cmd, true),
            (r"\\?\UNC\server\share\repo", ShellKind::Cmd, true),
            (r"\\server\share\repo", ShellKind::PowerShell, false),
            (r"C:\repo", ShellKind::Cmd, false),
        ] {
            let checkout = CheckedOutRevision {
                commit: CommitId("abc".into()),
                path: path.into(),
            };
            let probe = ProbeSpec::Shell {
                kind: ProbeKind::Test,
                shell,
                script: "exit 0".into(),
                env: vec![],
                timeout_seconds: 5,
            };
            // Stop before anything is started, so no network path is needed.
            let result = ExecProbeAdapter.run_with_limit(
                &checkout,
                &probe,
                DEFAULT_TRUNCATION_LIMIT,
                |_, _, _| Err(FaultlineError::Probe("started".into())),
            );
            let message = result.err().map(|err| err.to_string()).unwrap_or_default();
            assert_eq!(
                message.contains("network directory"),
                rejected,
                "{shell:?} in {path}: {message}"
            );
        }
    }
}
