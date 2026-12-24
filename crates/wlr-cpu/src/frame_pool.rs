//! Process-wide worker pool and chunking for per-frame CPU work.

use std::{
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use crate::worker_set::{Affinity, WorkerSet};

/// Workers the shared pool is created with.
pub const THREADS: usize = 4;
/// A worker on a fast core takes the chunks a slow one has not got to.
const CHUNKS_PER_THREAD: usize = 3;

/// A pool for frame work. Use [`shared`] to obtain the process-wide instance.
#[derive(Debug)]
pub struct FramePool(rayon::ThreadPool);

impl FramePool {
    /// Returns the number of workers in the pool.
    pub fn current_num_threads(&self) -> usize {
        self.0.current_num_threads()
    }

    /// Items of equal work that make one chunk of `len` of them.
    pub fn chunk_len(&self, len: usize) -> usize {
        len.div_ceil(self.current_num_threads() * CHUNKS_PER_THREAD)
            .max(1)
    }

    /// Processes all parts on the workers and waits for them. Every part is a job
    /// of its own, so work that does not wait for all parts gets its turn.
    ///
    /// The caller takes the parts from the iterator and queues them: a worker would
    /// put them before all others. The iterator may wait for earlier parts, so do
    /// not call this on a worker.
    pub fn run<P: Send>(&self, parts: impl IntoIterator<Item = P>, process: impl Fn(P) + Sync) {
        let process = &process;
        self.0.in_place_scope(|scope| {
            for part in parts {
                scope.spawn(move |_| process(part));
            }
        });
    }

    /// Runs `job` on a worker without waiting for it.
    pub fn spawn(&self, job: impl FnOnce() + Send + 'static) {
        self.0.spawn(job);
    }
}

/// Returns the process-wide frame pool, creating it on the first positive limit.
///
/// The first such call supplies the worker limit for the life of the process.
/// The `WLR_DIAG_PARTICLE_POOL` override can replace the worker count and affinity
/// policy. Returns `None` for a zero limit or if pool creation failed.
pub fn shared(max_threads: usize) -> Option<&'static FramePool> {
    static SHARED: OnceLock<Option<FramePool>> = OnceLock::new();
    if max_threads == 0 {
        return None;
    }
    SHARED.get_or_init(|| create_pool(max_threads)).as_ref()
}

/// Builds an independent pool with inherited affinity for tests and benchmarks.
///
/// # Panics
///
/// Panics if Rayon fails to create the pool.
#[doc(hidden)]
pub fn test_pool(threads: usize) -> FramePool {
    FramePool(
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .expect("test pool requires dedicated workers"),
    )
}

#[derive(Debug, Default, PartialEq, Eq)]
struct PoolOverride {
    threads: Option<usize>,
    affinity: Option<Affinity>,
}

impl PoolOverride {
    fn parse(text: &str) -> Option<Self> {
        let mut options = Self::default();
        for setting in text.split(',') {
            let (key, value) = setting.split_once('=')?;
            let value = value.trim();
            match key.trim() {
                "threads" if options.threads.is_none() => {
                    options.threads = Some(value.parse::<i64>().ok()?.clamp(1, 8) as usize);
                }
                "affinity" if options.affinity.is_none() => {
                    options.affinity = Some(match value {
                        "none" => Affinity::None,
                        "nolp" => Affinity::NoLowPower,
                        "fast" => Affinity::FastOnly,
                        _ => return None,
                    });
                }
                _ => return None,
            }
        }
        Some(options)
    }
}

fn create_pool(max_threads: usize) -> Option<FramePool> {
    const DIAG_ENV: &str = "WLR_DIAG_PARTICLE_POOL";
    let options = match std::env::var(DIAG_ENV) {
        Err(std::env::VarError::NotPresent) => PoolOverride::default(),
        value => value
            .ok()
            .as_deref()
            .and_then(PoolOverride::parse)
            .unwrap_or_else(|| {
                eprintln!("ignoring invalid {DIAG_ENV}");
                PoolOverride::default()
            }),
    };
    let policy = options.affinity.unwrap_or_default();
    let workers = WorkerSet::with_policy(max_threads, policy, options.threads);
    let threads = workers.threads;
    let (policy, cpu_list) = if let Some(cpus) = &workers.cpus {
        let cpu_list = cpus
            .chunk_by(|&left, &right| left + 1 == right)
            .map(|range| {
                let first = range[0];
                let last = range[range.len() - 1];
                if first == last {
                    first.to_string()
                } else {
                    format!("{first}-{last}")
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        (policy, cpu_list)
    } else {
        (Affinity::None, "inherited".to_owned())
    };
    let builder = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|index| format!("particles-{index}"));
    let builder = if workers.cpus.is_some() {
        builder.start_handler(move |_| workers.pin_current_thread())
    } else {
        builder
    };
    let pool = builder.build().ok()?;
    eprintln!(
        "frame pool: {threads} threads, affinity {} (cpus {cpu_list})",
        policy.name()
    );
    Some(FramePool(pool))
}

/// Wait time and total worker processing time for one or more broadcasts.
#[derive(Debug, Default, Clone, Copy)]
pub struct PoolTiming {
    waiting: Duration,
    processing: Duration,
}

impl PoolTiming {
    /// Accumulates measurements from another broadcast.
    pub fn add(&mut self, timing: Self) {
        self.waiting += timing.waiting;
        self.processing += timing.processing;
    }

    /// Replaces time spent waiting for broadcasts with summed worker processing time.
    pub fn solve_cost(self, elapsed: Duration) -> Duration {
        elapsed.saturating_sub(self.waiting) + self.processing
    }
}

/// Each broadcast worker claims whole chunks until the shared queue is empty.
pub fn broadcast_chunks<C: Send>(
    pool: &FramePool,
    chunks: impl IntoIterator<Item = C>,
    timed: bool,
    process: impl Fn(C) + Sync,
) -> PoolTiming {
    let chunks: Vec<_> = chunks
        .into_iter()
        .map(|chunk| Mutex::new(Some(chunk)))
        .collect();
    let next = AtomicUsize::new(0);
    let processing_nanos = AtomicU64::new(0);
    let waiting = timed.then(Instant::now);
    // The broadcast joins all workers before the caller reads the output slots
    // and summed processing time.
    pool.0.broadcast(|_| {
        while let Some(slot) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) {
            let chunk = slot
                .lock()
                .expect("claiming a frame chunk cannot panic while holding the lock")
                .take()
                .expect("a frame chunk index is claimed only once");
            let started = timed.then(Instant::now);
            process(chunk);
            if let Some(started) = started {
                processing_nanos.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
        }
    });
    PoolTiming {
        waiting: waiting.map_or(Duration::ZERO, |started| started.elapsed()),
        processing: Duration::from_nanos(processing_nanos.into_inner()),
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    #[test]
    fn frame_work_goes_before_queued_parts() {
        const PARTS: usize = 64;
        let pool = test_pool(2);
        let done = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                pool.run(0..PARTS, |_| {
                    std::thread::sleep(Duration::from_millis(5));
                    done.fetch_add(1, Ordering::Relaxed);
                });
            });
            while done.load(Ordering::Relaxed) == 0 {
                std::thread::yield_now();
            }
            broadcast_chunks(&pool, 0..2, false, |_| {});
            assert!(done.load(Ordering::Relaxed) < PARTS / 2);
        });
    }

    #[test]
    fn every_worker_gets_three_chunks_and_few_items_get_one_each() {
        let pool = test_pool(4);
        assert_eq!(pool.chunk_len(1200), 100);
        assert_eq!(pool.chunk_len(1201), 101);
        assert_eq!(pool.chunk_len(5), 1);
        assert_eq!(pool.chunk_len(0), 1);
    }

    #[test]
    fn pool_override_accepts_optional_keys_and_clamps_thread_count() {
        assert_eq!(
            PoolOverride::parse("affinity=nolp, threads=12"),
            Some(PoolOverride {
                threads: Some(8),
                affinity: Some(Affinity::NoLowPower),
            })
        );
        assert_eq!(
            PoolOverride::parse("threads=0"),
            Some(PoolOverride {
                threads: Some(1),
                affinity: None,
            })
        );
        assert_eq!(
            PoolOverride::parse("affinity=none"),
            Some(PoolOverride {
                threads: None,
                affinity: Some(Affinity::None),
            })
        );
        assert_eq!(
            PoolOverride::parse("affinity=fast").unwrap().affinity,
            Some(Affinity::FastOnly)
        );
        for invalid in [
            "",
            "threads=x",
            "threads=3,affinity=e",
            "threads=1,threads=2",
        ] {
            assert_eq!(PoolOverride::parse(invalid), None);
        }
    }
}
