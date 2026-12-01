use std::{num::NonZeroUsize, thread::available_parallelism};

#[cfg(target_os = "linux")]
#[path = "worker_set/linux.rs"]
mod platform;
#[cfg(not(target_os = "linux"))]
#[path = "worker_set/fallback.rs"]
mod platform;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Affinity {
    None,
    #[default]
    NoLowPower,
    FastOnly,
}

impl Affinity {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::NoLowPower => "nolp",
            Self::FastOnly => "fast",
        }
    }
}

/// A worker count and the optional CPU mask to apply to each worker.
#[derive(Debug)]
pub struct WorkerSet {
    /// Number of workers to create.
    pub threads: usize,
    /// Eligible CPU IDs. `worker_set` returns a nonempty list or `None` for inherited affinity.
    pub cpus: Option<Vec<usize>>,
}

impl WorkerSet {
    pub(crate) fn with_policy(
        max_threads: usize,
        policy: Affinity,
        threads_override: Option<usize>,
    ) -> Self {
        let cpus = platform::worker_cpus(policy);
        let threads = threads_override.unwrap_or_else(|| {
            let available = available_parallelism().map_or(1, NonZeroUsize::get);
            worker_thread_count(max_threads, available, cpus.as_ref().map_or(0, Vec::len))
        });
        Self { threads, cpus }
    }

    /// Restricts the calling worker's current affinity to the selected CPUs on Linux.
    ///
    /// A missing mask, an empty intersection, a non-Linux platform, or an
    /// affinity failure leaves the current mask in place. The first affinity
    /// failure is logged.
    pub fn pin_current_thread(&self) {
        if let Some(cpus) = &self.cpus {
            platform::pin_current_thread(cpus);
        }
    }
}

/// Selects up to `max_threads` workers, excluding known low-power CPUs when
/// Linux topology and the inherited affinity mask allow it. Otherwise workers
/// inherit affinity and leave one available CPU free when possible.
/// The count is also limited by available parallelism.
///
/// The scene loader includes itself in the limit and applies
/// [`WorkerSet::pin_current_thread`] only from its helpers.
/// A zero limit returns zero threads with no CPU mask.
pub fn worker_set(max_threads: usize) -> WorkerSet {
    if max_threads == 0 {
        return WorkerSet {
            threads: 0,
            cpus: None,
        };
    }
    WorkerSet::with_policy(max_threads, Affinity::default(), None)
}

fn worker_thread_count(max_threads: usize, available: usize, affinity_cpus: usize) -> usize {
    let threads = if affinity_cpus == 0 {
        available.saturating_sub(1).max(1)
    } else {
        affinity_cpus.min(available)
    };
    threads.min(max_threads)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_count_respects_available_parallelism_with_or_without_a_mask() {
        for (max_threads, available, affinity_cpus, expected) in [
            (4, 16, 6, 4),
            (4, 16, 14, 4),
            (4, 16, 0, 4),
            (4, 3, 2, 2),
            (4, 3, 3, 3),
            (4, 3, 0, 2),
            (4, 1, 0, 1),
            (4, 1, 14, 1),
            (4, 2, 6, 2),
        ] {
            assert_eq!(
                worker_thread_count(max_threads, available, affinity_cpus),
                expected,
                "limit {max_threads}, available {available}, affinity CPUs {affinity_cpus}"
            );
        }
    }

    #[test]
    fn worker_set_respects_the_limit_and_never_returns_an_empty_mask() {
        for max_threads in [0, 1, 2, 4, 8] {
            let workers = worker_set(max_threads);
            assert!(workers.threads <= max_threads);
            assert_eq!(workers.threads > 0, max_threads > 0);
            assert!(workers.cpus.is_none_or(|cpus| !cpus.is_empty()));
        }
    }
}
