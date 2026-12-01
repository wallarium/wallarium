//! Per-thread kernel accounting from `/proc/self/task` (no perf needed).
use std::collections::BTreeMap;

/// Cumulative kernel facts for one thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ThreadSample {
    pub name: String,
    /// `schedstat` field 1: on-CPU nanoseconds.
    pub cpu_ns: u64,
    /// `schedstat` field 3: timeslices run (≈ wakeups).
    pub timeslices: u64,
    pub voluntary: u64,
    pub involuntary: u64,
    /// `stat` fields 14 and 15: user and kernel time in clock ticks.
    pub user_ticks: u64,
    pub system_ticks: u64,
}

/// User and kernel ticks from `/proc/.../stat`; the fields after `comm`,
/// which may itself contain spaces and parentheses.
fn stat_ticks(stat: &str) -> (u64, u64) {
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .map_or("", |(_, rest)| rest)
        .split_whitespace()
        .collect();
    let field = |index: usize| fields.get(index).and_then(|value| value.parse().ok());
    // `rest` starts at field 3 (state): utime is field 14, stime field 15.
    (field(11).unwrap_or(0), field(12).unwrap_or(0))
}

fn status_field(status: &str, key: &str) -> u64 {
    status
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|rest| rest.trim().parse().ok())
        .unwrap_or(0)
}

/// Reads every live thread of this process, keyed by tid.
pub(crate) fn sample() -> BTreeMap<u32, ThreadSample> {
    let mut threads = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
        return threads;
    };
    for entry in entries.flatten() {
        let Some(tid) = entry.file_name().to_str().and_then(|tid| tid.parse().ok()) else {
            continue;
        };
        let path = entry.path();
        let (Ok(schedstat), Ok(status), Ok(name), Ok(stat)) = (
            std::fs::read_to_string(path.join("schedstat")),
            std::fs::read_to_string(path.join("status")),
            std::fs::read_to_string(path.join("comm")),
            std::fs::read_to_string(path.join("stat")),
        ) else {
            continue; // Thread exited between listing and reading.
        };
        let fields: Vec<u64> = schedstat
            .split_whitespace()
            .filter_map(|value| value.parse().ok())
            .collect();
        let (user_ticks, system_ticks) = stat_ticks(&stat);
        threads.insert(
            tid,
            ThreadSample {
                name: name.trim().to_owned(),
                cpu_ns: fields.first().copied().unwrap_or(0),
                timeslices: fields.get(2).copied().unwrap_or(0),
                voluntary: status_field(&status, "voluntary_ctxt_switches:"),
                involuntary: status_field(&status, "nonvoluntary_ctxt_switches:"),
                user_ticks,
                system_ticks,
            },
        );
    }
    threads
}

/// Per-thread deltas over a window; threads born inside it count from zero.
pub(crate) fn delta(
    before: &BTreeMap<u32, ThreadSample>,
    after: &BTreeMap<u32, ThreadSample>,
) -> Vec<ThreadSample> {
    after
        .iter()
        .map(|(tid, now)| {
            let then = before.get(tid).cloned().unwrap_or_default();
            ThreadSample {
                name: now.name.clone(),
                cpu_ns: now.cpu_ns.saturating_sub(then.cpu_ns),
                timeslices: now.timeslices.saturating_sub(then.timeslices),
                voluntary: now.voluntary.saturating_sub(then.voluntary),
                involuntary: now.involuntary.saturating_sub(then.involuntary),
                user_ticks: now.user_ticks.saturating_sub(then.user_ticks),
                system_ticks: now.system_ticks.saturating_sub(then.system_ticks),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn stat_ticks_skip_a_comm_with_spaces_and_parentheses() {
        let stat = "42 (a b) c) S 1 2 3 4 5 6 7 8 9 10 120 34 0 0";
        assert_eq!(super::stat_ticks(stat), (120, 34));
    }

    #[test]
    fn own_thread_accumulates_cpu_and_slices() {
        let before = super::sample();
        let mut spin = 0_u64;
        let started = std::time::Instant::now();
        while started.elapsed() < std::time::Duration::from_millis(20) {
            spin = std::hint::black_box(spin.wrapping_add(1));
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
        let after = super::sample();
        let total: u64 = super::delta(&before, &after).iter().map(|t| t.cpu_ns).sum();
        assert!(total >= 10_000_000, "{total}");
        assert!(after.values().any(|thread| !thread.name.is_empty()));
    }
}
