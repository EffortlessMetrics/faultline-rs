use faultline_probe_exec::ExecProbeAdapter;
use faultline_types::FaultlineError;
use std::io::{self, Write};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

static CANCELLED: AtomicBool = AtomicBool::new(false);
/// The first signal received, or 0. Later signals do not change the exit code.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(signal: libc::c_int) {
    let _first = SIGNAL.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
    CANCELLED.store(true, Ordering::Relaxed);
}

/// Handles SIGINT, SIGTERM and SIGHUP only while the CLI owns a cancellable probe.
/// Holds the actions to restore on drop.
pub(super) struct Interrupt(Vec<(libc::c_int, libc::sigaction)>);

impl Interrupt {
    /// Install the handlers when probes run in their own process group, which
    /// a signal sent to the CLI does not reach. With terminal stdin the probe
    /// shares the foreground group, so the default actions stay in place.
    /// An ignored SIGHUP stays ignored, so a run under `nohup` survives a hangup.
    pub(super) fn install() -> io::Result<Option<Self>> {
        if !ExecProbeAdapter::uses_owned_process_group() {
            return Ok(None);
        }
        SIGNAL.store(0, Ordering::Relaxed);
        CANCELLED.store(false, Ordering::Relaxed);
        // SAFETY: Zero is valid for the POSIX action fields on Linux. The kernel
        // initializes the saved action when sigaction succeeds.
        let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
        action.sa_sigaction = on_signal as *const () as usize;
        // On a failed registration, dropping this restores the earlier ones.
        let mut installed = Self(Vec::with_capacity(3));
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let mut previous = MaybeUninit::<libc::sigaction>::uninit();
            // SAFETY: A null action only queries the current one, which is
            // written to storage for a sigaction.
            if unsafe { libc::sigaction(signal, std::ptr::null(), previous.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: Successful sigaction initialized the previous action.
            let previous = unsafe { previous.assume_init() };
            if signal == libc::SIGHUP && previous.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            // SAFETY: action is a valid sigaction. Its handler only writes
            // lock-free atomics and does not call into the CLI.
            if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            installed.0.push((signal, previous));
        }
        Ok(Some(installed))
    }

    pub(super) fn flag(&self) -> &'static AtomicBool {
        &CANCELLED
    }

    /// Restore the previous actions, then report an interrupted run and return
    /// its exit code, 128 plus the signal number. Callers must check this before
    /// using `result`: the queue controller can turn a Git child killed by the
    /// same signal into an ordinary inconclusive report.
    pub(super) fn finish<T>(self, result: &Result<T, FaultlineError>) -> Option<i32> {
        drop(self);
        let signal = SIGNAL.load(Ordering::Relaxed);
        if signal == 0 {
            return None;
        }
        // After a hangup, stderr can be a dead terminal. eprintln! would panic
        // on the failed write and replace the exit code.
        let _reported = match result {
            Ok(_) => writeln!(io::stderr(), "faultline-rs: interrupted"),
            Err(err) => writeln!(io::stderr(), "faultline-rs: interrupted: {err}"),
        };
        Some(128 + signal)
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        for (signal, previous) in &self.0 {
            // SAFETY: previous is the valid action saved by install. The old
            // action output is optional and is not needed when restoring.
            let _restored = unsafe { libc::sigaction(*signal, previous, std::ptr::null_mut()) };
        }
    }
}
