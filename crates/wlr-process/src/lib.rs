//! Process containment adapter for the trusted worker launchers on Unix.
//!
//! - [`foreign_exit`] (Linux): the exit status of a process that is nobody's
//!   child here, through a pidfd.
//! - [`limits`] (Unix): limits a worker applies to itself before reading
//!   untrusted input (rlimits that never raise an inherited budget; on Linux
//!   also `no_new_privs`).
//! - [`cgroup`] (Linux): exclusive cgroup2 groups beneath the current
//!   delegated service, held by descriptor and removed only after an identity
//!   re-check.
//! - [`seatbelt`]: the deny-default Seatbelt profile a macOS worker applies
//!   to itself before reading untrusted input. The profile text is pure and
//!   exists on every Unix (so workers test their profiles on Linux); applying
//!   it, `seatbelt::confine`, exists only on macOS.
//! - [`exit_watch`] (Unix; a watch on Linux and macOS): exit of an owned
//!   unreaped child, or of another process by PID, through a pidfd (Linux) or
//!   `kqueue` `NOTE_EXIT` (macOS).
//! - [`supervisor`] (Unix; spawns on Linux and macOS): the one host-side
//!   owner of a worker child, own process group, event-driven exit, group
//!   kill, bounded or blocking reap. Elsewhere it refuses with `Unsupported`.
//!
//! macOS has no counterpart of cgroup2: no aggregate memory limit and no
//! "kill the whole tree"; a worker's own process group is the tree, and
//! `RLIMIT_AS` is not offered there (see [`limits::Resource`]).
//!
//! This is a platform adapter, not portable core: a module exists only where
//! the OS provides the mechanism, so a consumer on another OS fails to compile
//! instead of getting a weaker guarantee. Consumers keep their own explicit
//! `Unsupported` branches for other operating systems.

#[cfg(target_os = "linux")]
pub mod cgroup;
#[cfg(unix)]
pub mod exit_watch;
#[cfg(target_os = "linux")]
pub mod foreign_exit;
#[cfg(unix)]
pub mod limits;
#[cfg(unix)]
pub mod seatbelt;
#[cfg(unix)]
pub mod supervisor;
