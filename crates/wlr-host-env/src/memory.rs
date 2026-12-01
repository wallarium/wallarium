//! Memory and GPU memory readings of the machine and of one process tree
//! (decision `platform/host-memory-readings`): typed snapshots, no policy.
//!
//! - [`system_memory`]: `MemTotal` and `MemAvailable`.
//! - [`memory_pressure`]: `some avg10` of memory pressure (PSI).
//! - [`process_tree_memory`]: PSS of a process and its descendants.
//! - [`process_gpu_memory`]: GPU memory held by a process's DRM clients.
//! - [`discrete_vram`]: total and used VRAM of the discrete card with the most VRAM.
//!
//! Per OS:
//! - Linux: `/proc/meminfo`, `/proc/pressure/memory`, `/proc/PID/smaps_rollup`
//!   with `/proc/PID/task/*/children`, DRM `/proc/PID/fdinfo/*` (`drm-total-*`),
//!   amdgpu `/sys/class/drm/cardN/device/mem_info_vram_{total,used}`. Every file
//!   is opened without following a final symlink, must be a regular file and is
//!   read up to a fixed size limit before anything is allocated beyond it.
//! - Elsewhere: every reading is [`SysError::Unsupported`]; callers decide what
//!   an unknown budget means.
//!
//! The kernel roots are passed as [`Roots`], so fixture trees stand in for
//! `/proc` and `/sys` in tests.

use std::path::PathBuf;

use crate::SysError;

#[cfg(target_os = "linux")]
#[path = "memory/linux.rs"]
mod imp;
#[cfg(not(target_os = "linux"))]
#[path = "memory/unsupported.rs"]
mod imp;

/// Processes summed in one tree beyond its root.
pub const MAX_TREE_PROCESSES: usize = 256;
/// File descriptors inspected for one process.
pub const MAX_FDS: usize = 4096;

/// Where the kernel's process and device trees are: `/proc` and `/sys`, or
/// fixture directories in tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roots {
    proc: PathBuf,
    sys: PathBuf,
}

impl Roots {
    /// The live system: `/proc` and `/sys`.
    #[must_use]
    pub fn system() -> Self {
        Self::at("/proc", "/sys")
    }

    /// Explicit roots, for fixture trees.
    #[must_use]
    pub fn at(proc: impl Into<PathBuf>, sys: impl Into<PathBuf>) -> Self {
        Self {
            proc: proc.into(),
            sys: sys.into(),
        }
    }
}

/// System RAM in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemMemory {
    /// `MemTotal`.
    pub total: u64,
    /// `MemAvailable`.
    pub available: u64,
}

/// Memory pressure.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemoryPressure {
    /// Share of the last 10 s in which some task stalled on memory, percent.
    pub some_avg10: f64,
}

/// PSS of a process tree in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessTreeMemory {
    /// PSS of the root process.
    pub root_pss: u64,
    /// PSS of its descendants; one that exits mid-read counts as zero.
    pub descendants_pss: u64,
    /// Descendants found (at most [`MAX_TREE_PROCESSES`]).
    pub descendants: usize,
    /// The tree had more descendants (or threads) than were walked.
    pub truncated: bool,
}

impl ProcessTreeMemory {
    /// PSS of the root and every descendant read.
    #[must_use]
    pub fn pss(self) -> u64 {
        self.root_pss.saturating_add(self.descendants_pss)
    }
}

/// GPU memory a process's DRM clients hold, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProcessGpuMemory {
    /// `drm-total-*` over every region: allocated, resident or not.
    pub total: u64,
    /// The part in `drm-total-vram*` regions.
    pub vram: u64,
    /// DRM clients counted, each `(drm-driver, drm-client-id)` once.
    pub clients: usize,
    /// The process had more than [`MAX_FDS`] descriptors; the rest was not read.
    pub truncated: bool,
}

/// VRAM of one discrete card, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceVram {
    /// `mem_info_vram_total`.
    pub total: u64,
    /// `mem_info_vram_used`.
    pub used: u64,
}

impl DeviceVram {
    /// `total − used`, never below zero.
    #[must_use]
    pub fn free(self) -> u64 {
        self.total.saturating_sub(self.used)
    }
}

/// `MemTotal` and `MemAvailable`.
///
/// # Errors
/// [`SysError::Unsupported`] outside Linux; the file is unreadable, too large,
/// not a regular file, or lacks either field.
pub fn system_memory(roots: &Roots) -> Result<SystemMemory, SysError> {
    imp::system_memory(roots)
}

/// `some avg10` of memory pressure; `Ok(None)` when the kernel has no PSI
/// (built without it, or disabled at boot).
///
/// # Errors
/// [`SysError::Unsupported`] outside Linux; the file is unreadable for another
/// reason, too large, not a regular file, or malformed.
pub fn memory_pressure(roots: &Roots) -> Result<Option<MemoryPressure>, SysError> {
    imp::memory_pressure(roots)
}

/// PSS of `pid` and its descendants (breadth bounded by [`MAX_TREE_PROCESSES`]).
///
/// # Errors
/// [`SysError::Unsupported`] outside Linux; the root's own PSS is unreadable
/// or malformed. A descendant that cannot be read counts as zero.
pub fn process_tree_memory(roots: &Roots, pid: u32) -> Result<ProcessTreeMemory, SysError> {
    imp::process_tree_memory(roots, pid)
}

/// GPU memory of `pid`'s DRM clients. A descriptor closed or replaced mid-read
/// is skipped.
///
/// # Errors
/// [`SysError::Unsupported`] outside Linux; the descriptor list of `pid` is
/// unreadable (the process is gone or foreign).
pub fn process_gpu_memory(roots: &Roots, pid: u32) -> Result<ProcessGpuMemory, SysError> {
    imp::process_gpu_memory(roots, pid)
}

/// VRAM of the discrete card with the most VRAM; `Ok(None)` without such a
/// card (UMA, or a driver that does not report VRAM).
///
/// # Errors
/// [`SysError::Unsupported`] outside Linux; the DRM class directory is
/// unreadable or over its entry budget, or a card's VRAM attribute is malformed.
pub fn discrete_vram(roots: &Roots) -> Result<Option<DeviceVram>, SysError> {
    imp::discrete_vram(roots)
}

/// The non-Linux implementation answers every reading with `Unsupported`.
/// Compiled on Linux as well, so the test runs where tests run; the
/// cross-check compiles the facade above against it.
#[cfg(test)]
#[path = "memory/unsupported.rs"]
mod unsupported;

#[cfg(test)]
mod tests {
    use super::*;

    fn is_unsupported<T: std::fmt::Debug>(result: Result<T, SysError>) -> bool {
        matches!(result, Err(SysError::Unsupported(_)))
    }

    #[test]
    fn unsupported_os_answers_every_reading_unsupported() {
        let roots = Roots::system();
        assert!(is_unsupported(unsupported::system_memory(&roots)));
        assert!(is_unsupported(unsupported::memory_pressure(&roots)));
        assert!(is_unsupported(unsupported::process_tree_memory(&roots, 1)));
        assert!(is_unsupported(unsupported::process_gpu_memory(&roots, 1)));
        assert!(is_unsupported(unsupported::discrete_vram(&roots)));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn facade_is_unsupported_outside_linux() {
        let roots = Roots::system();
        assert!(is_unsupported(system_memory(&roots)));
        assert!(is_unsupported(memory_pressure(&roots)));
        assert!(is_unsupported(process_tree_memory(&roots, 1)));
        assert!(is_unsupported(process_gpu_memory(&roots, 1)));
        assert!(is_unsupported(discrete_vram(&roots)));
    }

    #[test]
    fn free_vram_never_underflows() {
        let vram = DeviceVram {
            total: 10,
            used: 12,
        };
        assert_eq!(vram.free(), 0);
    }
}
