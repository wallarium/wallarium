use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use crate::ScriptError;

/// Reads run on the VM owner thread, including from the QuickJS interrupt.
/// A future platform provider must measure that thread, never the whole process.
pub(crate) trait BudgetClock {
    fn wall_now(&self) -> Instant;
    fn thread_cpu_now(&self) -> Result<Duration, ScriptError>;
}

pub(crate) struct SystemClock;

impl BudgetClock for SystemClock {
    fn wall_now(&self) -> Instant {
        Instant::now()
    }

    fn thread_cpu_now(&self) -> Result<Duration, ScriptError> {
        thread_cpu_now()
    }
}

#[cfg(target_os = "linux")]
fn thread_cpu_now() -> Result<Duration, ScriptError> {
    use rustix::time::{ClockId, DynamicClockId};

    // The fallible API also reports kernel/provider failure for known clock IDs.
    let time = rustix::time::clock_gettime_dynamic(DynamicClockId::Known(ClockId::ThreadCPUTime))
        .map_err(|_| ScriptError::BudgetClockUnavailable)?;
    checked_cpu_time(time)
}

#[cfg(target_os = "linux")]
fn checked_cpu_time(time: rustix::time::Timespec) -> Result<Duration, ScriptError> {
    if time.tv_sec < 0 || !(0..1_000_000_000).contains(&time.tv_nsec) {
        return Err(ScriptError::BudgetClockUnavailable);
    }
    Duration::try_from(time).map_err(|_| ScriptError::BudgetClockUnavailable)
}

#[cfg(not(target_os = "linux"))]
fn thread_cpu_now() -> Result<Duration, ScriptError> {
    // No wall-time fallback: new platforms must supply their owner-thread clock.
    Err(ScriptError::BudgetClockUnavailable)
}

#[derive(Clone, Copy)]
enum Deadline {
    Wall(Instant),
    Cpu {
        start: Duration,
        last: Duration,
        allowance: Duration,
    },
}

/// Shared only between the VM and its synchronous interrupt callback.
/// A clock fault or exceeded budget stays terminal through the final check.
pub(crate) struct Budget {
    clock: Rc<dyn BudgetClock>,
    deadline: Cell<Deadline>,
    fault: Cell<Option<ScriptError>>,
}

impl Budget {
    pub(crate) fn initial(
        allowance: Duration,
        clock: Rc<dyn BudgetClock>,
    ) -> Result<Self, ScriptError> {
        let end = clock
            .wall_now()
            .checked_add(allowance)
            .ok_or(ScriptError::InvalidLimits)?;
        Ok(Self {
            clock,
            deadline: Cell::new(Deadline::Wall(end)),
            fault: Cell::new(None),
        })
    }

    pub(crate) fn begin_tick(&self, allowance: Duration) -> Result<(), ScriptError> {
        if let Some(error) = self.fault.get() {
            return Err(error);
        }
        let start = self.clock.thread_cpu_now().inspect_err(|error| {
            self.fault.set(Some(*error));
        })?;
        if let Deadline::Cpu { last, .. } = self.deadline.get()
            && start < last
        {
            self.fault.set(Some(ScriptError::BudgetClockUnavailable));
            return Err(ScriptError::BudgetClockUnavailable);
        }
        self.deadline.set(Deadline::Cpu {
            start,
            last: start,
            allowance,
        });
        Ok(())
    }

    pub(crate) fn check(&self) -> Result<(), ScriptError> {
        if let Some(error) = self.fault.get() {
            return Err(error);
        }
        let result = self.check_current();
        if let Err(error) = result {
            self.fault.set(Some(error));
        }
        result
    }

    fn check_current(&self) -> Result<(), ScriptError> {
        let exceeded = match self.deadline.get() {
            Deadline::Wall(end) => self.clock.wall_now() >= end,
            Deadline::Cpu {
                start,
                last,
                allowance,
            } => {
                let now = self.clock.thread_cpu_now()?;
                if now < last {
                    return Err(ScriptError::BudgetClockUnavailable);
                }
                self.deadline.set(Deadline::Cpu {
                    start,
                    last: now,
                    allowance,
                });
                now - start >= allowance
            }
        };
        if exceeded {
            Err(ScriptError::BudgetExceeded)
        } else {
            Ok(())
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use rustix::time::Timespec;

    #[test]
    fn cpu_clock_conversion_refuses_invalid_timespecs() {
        for (tv_sec, tv_nsec) in [(-1, 0), (0, -1), (0, 1_000_000_000)] {
            assert_eq!(
                checked_cpu_time(Timespec { tv_sec, tv_nsec }),
                Err(ScriptError::BudgetClockUnavailable),
            );
        }
        assert_eq!(
            checked_cpu_time(Timespec {
                tv_sec: 7,
                tv_nsec: 5_000_000
            }),
            Ok(Duration::from_millis(7005)),
        );
    }
}
