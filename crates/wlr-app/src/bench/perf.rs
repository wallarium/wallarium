//! Hardware instruction and cycle counters via `perf_event_open(2)`.
//!
//! Instructions retired do not depend on CPU or GPU frequency (DVFS), so they
//! separate code overhead from frequency noise that dominates CPU time on the
//! offscreen bench (решения `shared/cpu-compare-within-run`, `shared/bench-instructions-per-frame`).
//!
//! Choices:
//! - **user space only** (`exclude_kernel`, `exclude_hv`): works without root
//!   at `perf_event_paranoid` 2 (the distribution default) and counts the code
//!   this project controls; kernel work (driver ioctls, futex, scheduling)
//!   stays visible in CPU time.
//! - **process scope by inheritance**: the counter opened on the calling thread
//!   with `inherit` also counts every thread it (transitively) spawns later,
//!   and a read sums the live children. Threads that existed before the open
//!   and were spawned by other threads are not counted, so `bench cell` opens
//!   it first, on the thread that then builds everything. Child processes
//!   inherit it as well: the sum covers the script worker and FFmpeg, unlike the
//!   CPU time of `threads`, which is the bench process alone.
//! - **one event per core PMU** on hybrid CPUs (`cpu_core`, `cpu_atom`,
//!   `cpu_lowpower`): a generic hardware event counts only on one core type;
//!   per-PMU events are summed. Instructions are architectural and add up
//!   across core types; cycles of different core types do not mean the same
//!   work, so cycles are auxiliary.
//!
//! Any failure (no PMU in a VM, paranoid 3, seccomp) is returned as a reason;
//! the bench reports the metric as unavailable and keeps running.
#![allow(unsafe_code)]

use std::{
    fs::File,
    io::Read,
    os::fd::{FromRawFd, OwnedFd},
};

const PERF_TYPE_HARDWARE: u32 = 0;
const PERF_COUNT_HW_CPU_CYCLES: u64 = 0;
const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1 << 0;
const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;
const FLAG_INHERIT: u64 = 1 << 1;
const FLAG_EXCLUDE_KERNEL: u64 = 1 << 5;
const FLAG_EXCLUDE_HV: u64 = 1 << 6;

/// `struct perf_event_attr` up to `config1` (`PERF_ATTR_SIZE_VER0`, 64 bytes);
/// the kernel treats the missing tail as zero.
#[repr(C)]
#[derive(Default)]
struct Attr {
    kind: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events: u32,
    bp_type: u32,
    config1: u64,
}

const _: () = assert!(std::mem::size_of::<Attr>() == 64);

/// What a counter set covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// The calling thread and every thread it spawns afterwards.
    Process,
    /// The calling thread only.
    Thread,
}

/// Summed values of one counter set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Reading {
    pub instructions: u64,
    pub cycles: u64,
    /// Σ time the instruction events were enabled / scheduled on a PMU.
    pub enabled_ns: u64,
    pub running_ns: u64,
    /// Instructions and cycles per core PMU, in `Counters::pmu_names` order:
    /// where the work ran (P-, E- or LP E-cores) on a hybrid CPU.
    pub by_pmu: [(u64, u64); MAX_PMUS],
}

/// Core PMUs tracked separately; more are summed into the last slot.
pub(crate) const MAX_PMUS: usize = 4;

impl Reading {
    pub(crate) fn since(&self, start: &Self) -> Self {
        Self {
            instructions: self.instructions.saturating_sub(start.instructions),
            cycles: self.cycles.saturating_sub(start.cycles),
            enabled_ns: self.enabled_ns.saturating_sub(start.enabled_ns),
            running_ns: self.running_ns.saturating_sub(start.running_ns),
            by_pmu: std::array::from_fn(|index| {
                let (now, then) = (self.by_pmu[index], start.by_pmu[index]);
                (now.0.saturating_sub(then.0), now.1.saturating_sub(then.1))
            }),
        }
    }

    /// Fraction of the counted threads' on-CPU time that a PMU counted.
    /// On hybrid CPUs each PMU's event is enabled the whole time but runs only
    /// on its core type, so the sum of running over the per-PMU enabled time
    /// is ≈ 1 without multiplexing and lower with it.
    pub(crate) fn coverage(&self, pmus: usize) -> f64 {
        if self.enabled_ns == 0 {
            return 1.0;
        }
        self.running_ns as f64 * pmus as f64 / self.enabled_ns as f64
    }
}

/// Open counters: per core PMU, one instructions and one cycles event.
pub(crate) struct Counters {
    instructions: Vec<File>,
    cycles: Vec<File>,
    names: Vec<String>,
}

/// Core PMU names and type ids of a hybrid CPU, or `None` for a single
/// generic PMU.
fn core_pmus() -> Option<Vec<(String, u64)>> {
    let entries = std::fs::read_dir("/sys/bus/event_source/devices").ok()?;
    let mut types: Vec<(String, u64)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            if !name.starts_with("cpu_") {
                return None;
            }
            let kind = std::fs::read_to_string(entry.path().join("type"))
                .ok()?
                .trim()
                .parse()
                .ok()?;
            Some((name, kind))
        })
        .collect();
    types.sort_unstable_by_key(|(_, kind)| *kind);
    (!types.is_empty()).then_some(types)
}

fn open_event(config: u64, flags: u64) -> Result<File, String> {
    let attr = Attr {
        kind: PERF_TYPE_HARDWARE,
        size: std::mem::size_of::<Attr>() as u32,
        config,
        read_format: PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING,
        flags,
        ..Attr::default()
    };
    // SAFETY: `attr` is a live, initialised `repr(C)` prefix of
    // `perf_event_attr` whose `size` field states its length, so the kernel
    // reads only those 64 bytes; pid 0 / cpu -1 / group -1 select the calling
    // thread on any CPU, and the call touches no other memory of ours.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_perf_event_open,
            &raw const attr,
            0 as libc::pid_t,
            -1 as libc::c_int,
            -1 as libc::c_int,
            PERF_FLAG_FD_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let fd = libc::c_int::try_from(fd).map_err(|_| "perf fd out of range".to_owned())?;
    // SAFETY: a non-negative return of perf_event_open is a new file
    // descriptor that nothing else owns; `OwnedFd` takes sole ownership and
    // closes it on drop.
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// `{value, time_enabled, time_running}` as the read format requests.
fn read_event(mut file: &File) -> std::io::Result<[u64; 3]> {
    let mut bytes = [0_u8; 24];
    file.read_exact(&mut bytes)?;
    let field = |index: usize| {
        u64::from_ne_bytes(
            bytes[index * 8..index * 8 + 8]
                .try_into()
                .expect("an 8-byte slice of a 24-byte buffer"),
        )
    };
    Ok([field(0), field(1), field(2)])
}

impl Counters {
    /// Opens user-space instructions and cycles for `scope`; the error is a
    /// human-readable reason for the report.
    pub(crate) fn open(scope: Scope) -> Result<Self, String> {
        Self::open_with(scope, FLAG_EXCLUDE_KERNEL | FLAG_EXCLUDE_HV)
    }

    fn open_with(scope: Scope, exclude: u64) -> Result<Self, String> {
        let flags = exclude
            | match scope {
                Scope::Process => FLAG_INHERIT,
                Scope::Thread => 0,
            };
        let pmus = core_pmus();
        let configs = |event: u64| -> Vec<u64> {
            match &pmus {
                Some(types) => types.iter().map(|(_, pmu)| (pmu << 32) | event).collect(),
                None => vec![event],
            }
        };
        let open_all = |event: u64, name: &str| -> Result<Vec<File>, String> {
            configs(event)
                .into_iter()
                .map(|config| {
                    open_event(config, flags).map_err(|error| {
                        let paranoid = std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
                            .map_or_else(|_| "?".to_owned(), |value| value.trim().to_owned());
                        format!(
                            "perf_event_open({name}, config {config:#x}): {error} (perf_event_paranoid {paranoid})"
                        )
                    })
                })
                .collect()
        };
        Ok(Self {
            instructions: open_all(PERF_COUNT_HW_INSTRUCTIONS, "instructions")?,
            cycles: open_all(PERF_COUNT_HW_CPU_CYCLES, "cycles")?,
            names: pmus.map_or_else(
                || vec!["cpu".to_owned()],
                |types| types.into_iter().map(|(name, _)| name).collect(),
            ),
        })
    }

    /// Number of core PMUs counted (1 on a non-hybrid CPU).
    pub(crate) fn pmus(&self) -> usize {
        self.instructions.len()
    }

    /// Names of the counted PMUs (`cpu` on a non-hybrid CPU), at most
    /// `MAX_PMUS` (the last name stands for the rest).
    pub(crate) fn pmu_names(&self) -> &[String] {
        &self.names[..self.names.len().min(MAX_PMUS)]
    }

    /// Sums every PMU's events; `None` if a read fails.
    pub(crate) fn read(&self) -> Option<Reading> {
        let mut reading = Reading::default();
        for (index, file) in self.instructions.iter().enumerate() {
            let [value, enabled, running] = read_event(file).ok()?;
            reading.instructions += value;
            reading.enabled_ns += enabled;
            reading.running_ns += running;
            reading.by_pmu[index.min(MAX_PMUS - 1)].0 += value;
        }
        for (index, file) in self.cycles.iter().enumerate() {
            let value = read_event(file).ok()?[0];
            reading.cycles += value;
            reading.by_pmu[index.min(MAX_PMUS - 1)].1 += value;
        }
        Some(reading)
    }
}

#[cfg(test)]
mod tests {
    use super::{Counters, Scope};

    fn spin(iterations: u64) -> u64 {
        (0..iterations).fold(0_u64, |acc, value| {
            std::hint::black_box(acc.wrapping_mul(31).wrapping_add(value))
        })
    }

    /// Instructions of a fixed loop are stable, and a thread spawned after the
    /// open is counted by the process counter. Skipped (with the reason) where
    /// perf is unavailable, e.g. in a VM without a PMU.
    #[test]
    fn counts_spawned_threads_and_is_stable() {
        let counters = match Counters::open(Scope::Process) {
            Ok(counters) => counters,
            Err(reason) => {
                eprintln!("perf unavailable, test skipped: {reason}");
                return;
            }
        };
        let measure = |threads: usize| {
            let start = counters.read().expect("reading open counters");
            std::thread::scope(|scope| {
                for _ in 0..threads {
                    scope.spawn(|| spin(2_000_000));
                }
            });
            counters
                .read()
                .expect("reading open counters")
                .since(&start)
        };
        let one = measure(1);
        let two = measure(2);
        assert!(one.instructions >= 2_000_000, "{one:?}");
        let ratio = two.instructions as f64 / one.instructions as f64;
        assert!((1.8..2.2).contains(&ratio), "{ratio} {one:?} {two:?}");
        assert!(one.cycles > 0, "{one:?}");
    }

    /// Kernel counting needs perf_event_paranoid ≤ 1 or CAP_PERFMON; where it
    /// is refused, the failure is a reason string, not a panic.
    #[test]
    fn refusal_is_a_reason() {
        match Counters::open_with(Scope::Thread, 0) {
            Ok(_) => eprintln!("kernel counting allowed here; refusal not exercised"),
            Err(reason) => {
                eprintln!("refused as expected: {reason}");
                assert!(reason.contains("perf_event_open"), "{reason}");
            }
        }
    }
}
