use std::io;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, Ordering};

static CANCELLED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_: libc::c_int) {
    CANCELLED.store(true, Ordering::Relaxed);
}

/// Install the CLI's handler only while an investigation owns a cancellable probe.
pub(super) struct Interrupt(libc::sigaction);

impl Interrupt {
    pub(super) fn for_probe() -> io::Result<Option<Self>> {
        if !faultline_probe_exec::ExecProbeAdapter::uses_owned_process_group() {
            return Ok(None);
        }
        CANCELLED.store(false, Ordering::Relaxed);
        // SAFETY: Zero is valid for the POSIX action fields on Linux. The kernel
        // initializes the saved action when sigaction succeeds.
        let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
        action.sa_sigaction = on_sigint as *const () as usize;
        let mut previous = MaybeUninit::uninit();
        // SAFETY: Both pointers refer to storage for a sigaction. The handler
        // only writes a lock-free atomic flag and does not call into the CLI.
        if unsafe { libc::sigaction(libc::SIGINT, &action, previous.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Successful sigaction initialized the previous action.
        Ok(Some(Self(unsafe { previous.assume_init() })))
    }

    pub(super) fn flag(&self) -> &'static AtomicBool {
        &CANCELLED
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        // SAFETY: self.0 is the valid action saved by install. The old action
        // output is optional and is not needed when restoring.
        let _restored = unsafe { libc::sigaction(libc::SIGINT, &self.0, std::ptr::null_mut()) };
    }
}

/// Restore the prior handler before reporting an interruption or rendering a result.
pub(super) fn finish<T>(
    interrupt: Option<Interrupt>,
    result: &faultline_types::Result<T>,
) -> Option<i32> {
    drop(interrupt?);
    if !CANCELLED.load(Ordering::Relaxed) {
        return None;
    }
    match result {
        Ok(_) => eprintln!("faultline-rs: interrupted"),
        Err(err) => eprintln!("faultline-rs: interrupted: {err}"),
    }
    Some(128 + libc::SIGINT)
}
