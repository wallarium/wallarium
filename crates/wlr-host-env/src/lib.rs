//! Trusted host system resources found by fixed rules, shared by the media adapters.
//!
//! - [`TrustedExecutable`]: an external tool (FFmpeg, bubblewrap, systemd) taken
//!   from an explicit absolute setting or from a fixed list of system directories,
//!   never from `PATH`, and admitted only when the file and every directory on its
//!   resolution path belong to root and are not group/world-writable.
//! - [`clock`]: a clock that keeps counting while the machine sleeps
//!   (Linux `CLOCK_BOOTTIME`, macOS `CLOCK_MONOTONIC`; `Instant` elsewhere).
//! - [`drm`]: DRM render nodes verified as kernel character devices.
//! - [`memory`]: memory, memory pressure and GPU memory readings of the
//!   machine and of a process tree (Linux; Unsupported elsewhere).
//! - [`boot`]: the kernel boot ID (Linux; Unsupported elsewhere).
//! - [`user_dirs`]: per-user cache and config directories by the rules of each
//!   OS, and a private directory below such a base, opened without symlinks (Unix).
//! - [`locale`]: the language of the system's messages.
//! - [`untrusted_file`]: a regular file opened without waiting on a FIFO or device.
//! - [`steam`]: Steam libraries and the Wallpaper Engine content in them.
//! - [`wallpapers`]: the directory of a wallpaper named by its Workshop number,
//!   its folder name or a path.
//! - [`scene_cache`]: the disk cache of scene-load results, owned by the
//!   display process (Unix; Unsupported elsewhere).
//!
//! Per OS:
//! - Linux: everything above.
//! - macOS: the same Unix owner/mode rule. Tools installed by Homebrew
//!   (`/opt/homebrew`, or `/usr/local` on Intel) belong to the installing user
//!   and are refused, as is anything under the admin-group-writable
//!   `/Applications`; a found but refused candidate is an error, not a skip.
//!   Helpers the product ships (workers, later FFmpeg) are trusted by their
//!   place in the app bundle ([`TrustedExecutable::verify_bundled`]: the
//!   bundle and everything beneath it belong to root or the user and are not
//!   group/world-writable; above the bundle the host executable's own trust
//!   applies). DRM, memory readings and the kernel boot ID are Unsupported.
//! - Windows: every lookup is [`SysError::Unsupported`] (no owner/ACL rule
//!   yet), including DRM, memory readings and the kernel boot ID.
//!
//! Resolution is done once by the owner (a session configuration or a process-wide
//! cell) and the result is passed down; nothing here searches per spawn.

pub mod boot;
pub mod clock;
pub mod drm;
mod executable;
mod install;
#[cfg(target_os = "linux")]
mod kernel_file;
pub mod locale;
pub mod memory;
pub mod scene_cache;
mod service_start;
pub mod steam;
pub mod timezone;
pub mod untrusted_file;
pub mod user_dirs;
pub mod wallpapers;

use std::path::PathBuf;

pub use boot::boot_id;
pub use executable::{
    BUNDLE_HELPER_DIRS, ExecutableSource, SYSTEM_BIN_DIRS, TrustedExecutable, Visibility,
    bundle_root,
};
pub use install::{
    INSTALL_SCHEMA, InstallCandidates, InstallError, InstallRecord, InstallSource, InstallWorkers,
    LoadedInstall, MAX_INSTALL_BYTES, MAX_PATH_BYTES, MAX_UNIT_BYTES, RecordError,
    SYSTEM_INSTALL_FILE, SelectedInstall, ServiceNaming, USER_INSTALL_FILE, read_install_record,
    user_install_file,
};
pub use service_start::{LaunchAgent, ServiceStart};

/// Why a host resource was not admitted.
#[derive(Debug, thiserror::Error)]
pub enum SysError {
    /// The resource kind does not exist on this operating system.
    #[error("{0} is unsupported on this operating system")]
    Unsupported(&'static str),
    /// No candidate exists in the fixed search locations.
    #[error("{name} not found in {searched}")]
    NotFound {
        /// Resource name, for example `ffmpeg`.
        name: String,
        /// Locations that were searched, for diagnostics.
        searched: String,
    },
    /// A candidate exists but fails the trust policy.
    #[error("{path}: {reason}")]
    Untrusted {
        /// The candidate as found or configured.
        path: PathBuf,
        /// The violated rule.
        reason: &'static str,
    },
    /// An explicit setting is malformed; it never falls back to discovery.
    #[error("setting {setting}: {reason}")]
    InvalidSetting {
        /// Environment variable name.
        setting: &'static str,
        /// The violated rule.
        reason: &'static str,
    },
    /// The file system refused an inspection.
    #[error("{path}: {source}")]
    Io {
        /// Inspected path.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
}

impl SysError {
    fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
