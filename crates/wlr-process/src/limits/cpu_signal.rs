//! POSIX signal setup for the soft CPU limit.

#![allow(
    unsafe_code,
    reason = "rustix does not expose these POSIX signal operations"
)]

use std::{ffi::c_int, io, mem::MaybeUninit, ptr};

use rustix::process::Signal;

// The platform libc's sigset_t. Only libc reads and writes its contents.
#[cfg(target_os = "linux")]
type SigSet = [std::ffi::c_ulong; 1024 / std::ffi::c_ulong::BITS as usize];
#[cfg(target_os = "macos")]
type SigSet = u32;

const SIG_DFL: usize = 0;
const SIG_ERR: usize = usize::MAX;
#[cfg(any(
    target_os = "macos",
    target_arch = "mips",
    target_arch = "mips32r6",
    target_arch = "mips64",
    target_arch = "mips64r6",
    target_arch = "sparc",
    target_arch = "sparc64",
))]
const SIG_UNBLOCK: c_int = 2;
#[cfg(not(any(
    target_os = "macos",
    target_arch = "mips",
    target_arch = "mips32r6",
    target_arch = "mips64",
    target_arch = "mips64r6",
    target_arch = "sparc",
    target_arch = "sparc64",
)))]
const SIG_UNBLOCK: c_int = 1;

// SAFETY: These declarations match the platform libc ABI for signals.
unsafe extern "C" {
    fn signal(number: c_int, disposition: usize) -> usize;
    fn sigemptyset(set: *mut SigSet) -> c_int;
    fn sigaddset(set: *mut SigSet, number: c_int) -> c_int;
    fn pthread_sigmask(how: c_int, set: *const SigSet, old: *mut SigSet) -> c_int;
}

/// Restores the default SIGXCPU disposition and unblocks SIGXCPU on the
/// calling thread so the kernel can enforce the soft CPU limit.
///
/// # Errors
/// The OS refused to set the disposition or update the signal mask.
pub fn restore_cpu_signal() -> io::Result<()> {
    configure_cpu_signal(SIG_DFL, SIG_UNBLOCK)
}

fn configure_cpu_signal(disposition: usize, how: c_int) -> io::Result<()> {
    let number = Signal::XCPU.as_raw();
    let mut set = MaybeUninit::<SigSet>::uninit();
    // SAFETY: The only dispositions supplied are SIG_DFL and SIG_IGN. The
    // native signal set has the platform's size and alignment, and sigemptyset
    // initializes it before sigaddset or pthread_sigmask uses it.
    unsafe {
        if signal(number, disposition) == SIG_ERR
            || sigemptyset(set.as_mut_ptr()) != 0
            || sigaddset(set.as_mut_ptr(), number) != 0
        {
            return Err(io::Error::last_os_error());
        }
        match pthread_sigmask(how, set.as_ptr(), ptr::null_mut()) {
            0 => Ok(()),
            errno => Err(io::Error::from_raw_os_error(errno)),
        }
    }
}

/// Test support: sets the ignored disposition and blocks SIGXCPU in the
/// forked child before exec. Both settings survive exec.
#[cfg(all(target_os = "linux", feature = "test-support"))]
#[doc(hidden)]
pub fn inherit_ignored_cpu_signal_for_test(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt as _;

    const SIG_IGN: usize = 1;
    const SIG_BLOCK: c_int = SIG_UNBLOCK - 1;
    // SAFETY: The closure calls only async-signal-safe POSIX functions and
    // returns errors from raw errno values without allocating or locking.
    unsafe {
        command.pre_exec(|| configure_cpu_signal(SIG_IGN, SIG_BLOCK));
    }
}
