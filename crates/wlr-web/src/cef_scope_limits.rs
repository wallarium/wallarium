//! How much memory and how many tasks a browser scope may hold with N open views,
//! and when a changed limit may be written (decision
//! `web/browser-scope-limits-follow-views`).
use crate::{WebError, cef_ipc::MAX_VIEWS, sandbox::ScopeProfile};
use std::time::{Duration, Instant};

/// Shared part of one instance: browser, GPU process, zygote and network service.
/// Below their measured share in one instance (about 348 MiB PSS), so each view
/// gets no less than the page part of a separate browser. With one view the limits
/// are the single-browser ones: 1 GiB, 1.75 GiB and 192 tasks.
const BASE: u64 = 256 * 1024 * 1024;
/// One view of a software-composited (CPU profile) browser.
const PER_VIEW_SOFTWARE: u64 = 768 * 1024 * 1024;
/// One view of a browser compositing on the GPU (either hardware profile), whose
/// composition and capture buffers are charged to the scope. Sakura at 2880×1800
/// and 60 fps holds 600–715 MiB of anon + shmem and peaks at up to 1160 MiB during
/// the startup captures; with `BASE` one view leaves at least 30% headroom over that
/// peak (decisions `web/cef-dmabuf-frame-path`, `web/shm-frames-gpu-compositing`).
const PER_VIEW_GPU: u64 = 1536 * 1024 * 1024;
/// Tasks of the shared part of one instance: the launch chain, the browser, GPU,
/// zygote and network processes, the audio service and Chromium's spare renderer.
/// CEF 158 holds 121 tasks with one silent page on 16 threads; a page that decodes
/// sound or video starts more, and a refused thread loses its sound silently.
const PIDS_BASE: u32 = 128;
/// Tasks of one view: its renderer and the threads it starts.
const PIDS_PER_VIEW: u32 = 64;
/// A pending lower reads the scope's usage at most this often.
const LOWER_CHECK: Duration = Duration::from_secs(1);

/// A number of open views of one instance, `1..=MAX_VIEWS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ViewCount(usize);
impl ViewCount {
    /// The launch view alone.
    pub(crate) const ONE: Self = Self(1);
    /// Every place of an instance taken.
    pub(crate) const MAX: Self = Self(MAX_VIEWS);

    pub(crate) fn new(views: usize) -> Option<Self> {
        (1..=MAX_VIEWS).contains(&views).then_some(Self(views))
    }

    pub(crate) fn get(self) -> usize {
        self.0
    }

    /// Every number of views an instance can hold, from one to `MAX`.
    pub(crate) fn all() -> impl Iterator<Item = Self> {
        (1..=MAX_VIEWS).map(Self)
    }
}

/// `memory.max` and `pids.max` of one browser scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScopeLimits {
    pub(crate) memory_max: u64,
    pub(crate) pids_max: u32,
}
impl ScopeLimits {
    /// The larger of each limit.
    fn componentwise_max(self, other: Self) -> Self {
        Self {
            memory_max: self.memory_max.max(other.memory_max),
            pids_max: self.pids_max.max(other.pids_max),
        }
    }
}

/// `memory.current` and `pids.current` of one browser scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Usage {
    pub(crate) memory_current: u64,
    pub(crate) pids_current: u32,
}

impl ScopeProfile {
    /// The limits of a scope holding `views` open views.
    pub(crate) fn limits(self, views: ViewCount) -> ScopeLimits {
        let per_view = match self {
            Self::SoftwareComposited => PER_VIEW_SOFTWARE,
            Self::GpuComposited => PER_VIEW_GPU,
        };
        let views = views.get();
        ScopeLimits {
            memory_max: BASE + views as u64 * per_view,
            pids_max: PIDS_BASE + views as u32 * PIDS_PER_VIEW,
        }
    }

    /// Size of the sandbox `/tmp` tmpfs, mounted once at launch: the largest
    /// `memory.max` the scope can get. Its pages are charged to the scope's
    /// `memory.max`, which stays the one bound (decision
    /// `web/browser-scope-limits-follow-views`).
    pub(crate) fn tmp_bytes(self) -> u64 {
        self.limits(ViewCount::MAX).memory_max
    }

    /// Whether `memory_max` is the `memory.max` of this profile's scope at some
    /// number of views: the values a `Budget` writes.
    pub(crate) fn holds_memory_max(self, memory_max: u64) -> bool {
        ViewCount::all().any(|views| self.limits(views).memory_max == memory_max)
    }

    /// Whether `pids_max` is the `pids.max` of this profile's scope at some number
    /// of views: the values a `Budget` writes.
    pub(crate) fn holds_pids_max(self, pids_max: u32) -> bool {
        ViewCount::all().any(|views| self.limits(views).pids_max == pids_max)
    }
}

/// The limits applied to one instance's scope and when a lower one may be written;
/// performs no I/O. The target is the limits of the views open now: a raise is
/// written before a view is created, a lower only once the scope's usage is under
/// it, since writing a limit below usage makes the kernel reclaim and then kill the
/// whole group, every view of the instance.
///
/// Each applied limit is that limit of `limits(n)` for some number of views `n`
/// (a raise takes the larger of two such values, a lower writes the target), so
/// the sandbox bootstrap, which may read the scope after the host raised it,
/// checks each limit against those values (decision
/// `web/bootstrap-checks-limits-a-view-count-can-hold`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Budget {
    profile: ScopeProfile,
    applied: ScopeLimits,
    last_check: Option<Instant>,
}
impl Budget {
    /// The budget of a launched instance: its scope holds the limits of one view.
    pub(crate) fn new(profile: ScopeProfile) -> Self {
        Self {
            profile,
            applied: profile.limits(ViewCount::ONE),
            last_check: None,
        }
    }

    /// The limits to write before `views` views are open, when the applied ones
    /// are lower in any limit; a limit is never lowered here.
    ///
    /// # Errors
    /// `Limit` for a number of views an instance never holds.
    pub(crate) fn raise(&self, views: usize) -> Result<Option<ScopeLimits>, WebError> {
        let views = ViewCount::new(views).ok_or(WebError::Limit("browser view limit reached"))?;
        let next = self.applied.componentwise_max(self.profile.limits(views));
        Ok((next != self.applied).then_some(next))
    }

    /// The `memory.max` written to the scope.
    pub(crate) fn memory_max(&self) -> u64 {
        self.applied.memory_max
    }

    /// `limits` are written to the scope.
    pub(crate) fn applied(&mut self, limits: ScopeLimits) {
        self.applied = limits;
    }

    /// Whether to read the scope's usage now: a lower to the limits of `views` is
    /// pending and the last check was at least a second before `now`.
    pub(crate) fn due_lower(&mut self, views: ViewCount, now: Instant) -> bool {
        let due = self.applied != self.profile.limits(views)
            && self
                .last_check
                .is_none_or(|last| now.saturating_duration_since(last) >= LOWER_CHECK);
        if due {
            self.last_check = Some(now);
        }
        due
    }

    /// The limits to write for `views` open views at `usage`: each limit above its
    /// target drops to the target once its usage is not above it.
    pub(crate) fn lower(&self, views: ViewCount, usage: Usage) -> Option<ScopeLimits> {
        let target = self.profile.limits(views);
        let next = ScopeLimits {
            memory_max: lowered(
                self.applied.memory_max,
                target.memory_max,
                usage.memory_current,
            ),
            pids_max: lowered(self.applied.pids_max, target.pids_max, usage.pids_current),
        };
        (next != self.applied).then_some(next)
    }
}

/// One limit after a lower check: the target once `current` usage is not above it.
fn lowered<T: Ord>(applied: T, target: T, current: T) -> T {
    if applied > target && current <= target {
        target
    } else {
        applied
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn views(views: usize) -> ViewCount {
        ViewCount::new(views).unwrap()
    }

    #[test]
    fn one_view_keeps_the_single_browser_limits() {
        assert_eq!(
            ScopeProfile::SoftwareComposited.limits(ViewCount::ONE),
            ScopeLimits {
                memory_max: 1_073_741_824,
                pids_max: 192
            }
        );
        assert_eq!(
            ScopeProfile::GpuComposited.limits(ViewCount::ONE),
            ScopeLimits {
                memory_max: 1_879_048_192,
                pids_max: 192
            }
        );
    }

    #[test]
    fn each_view_adds_one_view_budget() {
        for profile in [
            ScopeProfile::SoftwareComposited,
            ScopeProfile::GpuComposited,
        ] {
            for n in 1..MAX_VIEWS {
                let (fewer, more) = (profile.limits(views(n)), profile.limits(views(n + 1)));
                assert_eq!(more.pids_max - fewer.pids_max, 64);
                assert_eq!(
                    more.memory_max - fewer.memory_max,
                    match profile {
                        ScopeProfile::SoftwareComposited => 768 * 1024 * 1024,
                        ScopeProfile::GpuComposited => 1536 * 1024 * 1024,
                    }
                );
            }
        }
        assert_eq!(
            ScopeProfile::GpuComposited.limits(views(2)),
            ScopeLimits {
                memory_max: 256 * 1024 * 1024 + 2 * 1536 * 1024 * 1024,
                pids_max: 256
            }
        );
    }

    #[test]
    fn view_count_is_bounded_by_max_views() {
        assert_eq!(ViewCount::new(0), None);
        assert_eq!(ViewCount::new(1), Some(ViewCount::ONE));
        assert_eq!(ViewCount::new(MAX_VIEWS), Some(ViewCount::MAX));
        assert_eq!(ViewCount::new(MAX_VIEWS + 1), None);
        assert_eq!(ViewCount::MAX.get(), 5);
    }

    #[test]
    fn tmpfs_ceiling_is_the_largest_memory_limit() {
        assert_eq!(ScopeProfile::SoftwareComposited.tmp_bytes(), 4 * GIB);
        assert_eq!(
            ScopeProfile::GpuComposited.tmp_bytes(),
            7 * GIB + 3 * GIB / 4
        );
        for profile in [
            ScopeProfile::SoftwareComposited,
            ScopeProfile::GpuComposited,
        ] {
            for n in 1..=MAX_VIEWS {
                assert!(profile.limits(views(n)).memory_max <= profile.tmp_bytes());
            }
        }
    }

    #[test]
    fn budget_raises_before_create_and_keeps_a_pending_lower() {
        let profile = ScopeProfile::SoftwareComposited;
        let mut budget = Budget::new(profile);
        assert_eq!(
            budget.raise(1).unwrap(),
            None,
            "the launch limits hold one view"
        );
        let two = budget.raise(2).unwrap().expect("a second view raises");
        assert_eq!(two, profile.limits(views(2)));
        // Nothing is recorded until the write succeeded.
        assert_eq!(budget.raise(2).unwrap(), Some(two));
        budget.applied(two);
        assert_eq!(budget.raise(2).unwrap(), None);
        // The second view closed; its lower is pending while usage is above one view.
        let now = Instant::now();
        assert!(budget.due_lower(views(1), now));
        let busy = Usage {
            memory_current: profile.limits(views(1)).memory_max + 1,
            pids_current: 193,
        };
        assert_eq!(budget.lower(views(1), busy), None);
        // A view created meanwhile needs no write: the applied limits cover it.
        assert_eq!(budget.raise(2).unwrap(), None);
        assert!(!budget.due_lower(views(2), now + LOWER_CHECK));
    }

    #[test]
    fn budget_lowers_each_limit_only_when_its_usage_is_under_the_target() {
        let profile = ScopeProfile::GpuComposited;
        let mut budget = Budget::new(profile);
        budget.applied(budget.raise(3).unwrap().unwrap());
        let (three, one) = (profile.limits(views(3)), profile.limits(views(1)));
        let memory_only = Usage {
            memory_current: one.memory_max,
            pids_current: one.pids_max + 1,
        };
        let partial = budget.lower(views(1), memory_only).unwrap();
        assert_eq!(
            partial,
            ScopeLimits {
                memory_max: one.memory_max,
                pids_max: three.pids_max
            }
        );
        budget.applied(partial);
        let tasks_only = Usage {
            memory_current: three.memory_max,
            pids_current: one.pids_max,
        };
        assert_eq!(budget.lower(views(1), tasks_only), Some(one));
        budget.applied(one);
        assert_eq!(budget.lower(views(1), tasks_only), None);
        assert!(!budget.due_lower(views(1), Instant::now()));
    }

    #[test]
    fn budget_checks_usage_at_most_once_per_second() {
        let profile = ScopeProfile::SoftwareComposited;
        let mut budget = Budget::new(profile);
        let base = Instant::now();
        assert!(!budget.due_lower(ViewCount::ONE, base), "nothing pending");
        budget.applied(budget.raise(2).unwrap().unwrap());
        assert!(
            budget.due_lower(ViewCount::ONE, base),
            "the first check is at once"
        );
        assert!(!budget.due_lower(ViewCount::ONE, base + Duration::from_millis(999)));
        assert!(budget.due_lower(ViewCount::ONE, base + Duration::from_secs(1)));
        assert!(!budget.due_lower(ViewCount::ONE, base + Duration::from_millis(1500)));
        assert!(budget.due_lower(ViewCount::ONE, base + Duration::from_millis(2000)));
    }

    /// Every step a budget can take from `budget`: a raise for each number of
    /// views, and a lower to each number of views with each limit's usage at its
    /// target or above it.
    fn steps(budget: Budget) -> Vec<Budget> {
        let mut next = Vec::new();
        for views in ViewCount::all() {
            if let Some(limits) = budget.raise(views.get()).unwrap() {
                let mut raised = budget;
                raised.applied(limits);
                next.push(raised);
            }
            let target = budget.profile.limits(views);
            for memory_current in [target.memory_max, budget.applied.memory_max + 1] {
                for pids_current in [target.pids_max, budget.applied.pids_max + 1] {
                    let usage = Usage {
                        memory_current,
                        pids_current,
                    };
                    if let Some(limits) = budget.lower(views, usage) {
                        let mut lowered = budget;
                        lowered.applied(limits);
                        next.push(lowered);
                    }
                }
            }
        }
        next
    }

    /// The bootstrap check accepts every limit a budget writes, whatever raises
    /// and lowers came before it.
    #[test]
    fn budget_applies_only_limits_the_bootstrap_check_holds() {
        for profile in [
            ScopeProfile::SoftwareComposited,
            ScopeProfile::GpuComposited,
        ] {
            let mut seen = vec![Budget::new(profile).applied];
            let mut frontier = vec![Budget::new(profile)];
            for _ in 0..6 {
                frontier = frontier.into_iter().flat_map(steps).collect();
                frontier.retain(|budget| {
                    let new = !seen.contains(&budget.applied);
                    if new {
                        seen.push(budget.applied);
                    }
                    new
                });
            }
            assert!(frontier.is_empty(), "every reachable limit seen");
            assert!(seen.len() > MAX_VIEWS, "raised and lowered apart: {seen:?}");
            for limits in seen {
                assert!(profile.holds_memory_max(limits.memory_max), "{limits:?}");
                assert!(profile.holds_pids_max(limits.pids_max), "{limits:?}");
            }
        }
    }

    #[test]
    fn budget_refuses_a_view_beyond_the_maximum() {
        let profile = ScopeProfile::SoftwareComposited;
        let mut budget = Budget::new(profile);
        budget.applied(budget.raise(MAX_VIEWS).unwrap().unwrap());
        assert_eq!(budget.applied, profile.limits(ViewCount::MAX));
        for beyond in [0, MAX_VIEWS + 1] {
            assert!(matches!(
                budget.raise(beyond),
                Err(WebError::Limit("browser view limit reached"))
            ));
        }
        assert_eq!(budget.applied, profile.limits(ViewCount::MAX));
    }
}
