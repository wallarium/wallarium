//! One optional, coalesced wake source for an asynchronous presenter lifetime.
#[cfg(target_os = "linux")]
use smithay_client_toolkit::reexports::calloop::ping::{Ping, PingSource, make_ping};
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::task::Wake;
use std::task::Waker;

/// Event source installed by Platform for one presenter. Ordinary presenters
/// return None and allocate no notification descriptor.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct PresentationWakeSource(pub(crate) PingSource);

/// Without a platform loop for the OS there is nothing to wake: uninhabited.
#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
pub struct PresentationWakeSource(std::convert::Infallible);

#[cfg(target_os = "linux")]
struct PresentationPing(Ping);
#[cfg(target_os = "linux")]
impl Wake for PresentationPing {
    fn wake(self: Arc<Self>) {
        self.0.ping();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.ping();
    }
}

/// Creates the concrete native-lane/Platform notification pair.
/// Waking is only a hint to service state, never compositor permission or ACK.
/// # Errors
/// Returns an error if the event-loop notification descriptor cannot be created.
#[cfg(target_os = "linux")]
pub fn presentation_wake() -> std::io::Result<(Waker, PresentationWakeSource)> {
    let (ping, source) = make_ping()?;
    Ok((
        Waker::from(Arc::new(PresentationPing(ping))),
        PresentationWakeSource(source),
    ))
}

/// No platform loop for this OS, so no presenter wake source (decision `platform/cfg-module-boundary`).
///
/// # Errors
/// Always `ErrorKind::Unsupported`.
#[cfg(not(target_os = "linux"))]
pub fn presentation_wake() -> std::io::Result<(Waker, PresentationWakeSource)> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "presentation wake source: no platform backend for this OS",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay_client_toolkit::reexports::calloop::EventLoop;
    use std::time::Duration;

    #[test]
    fn durable_pending_ping_before_deadline_or_after_control_dispatch_is_not_lost() {
        use crate::{
            PresentOutcome,
            schedule::{Backend, Schedule},
        };
        use std::{sync::mpsc, time::Instant};
        for before_deadline in [true, false] {
            let mut events = EventLoop::<bool>::try_new().expect("CPU loop");
            let (wake, source) = presentation_wake().expect("notification");
            events
                .handle()
                .insert_source(source.0, |(), &mut (), hint| *hint = true)
                .expect("register");
            let (send, receive) = mpsc::sync_channel(1);
            let now = Instant::now();
            let actual = now + Duration::from_millis(1);
            let mut schedule = Schedule::new(now, 60, Backend::Feedback);
            schedule.durable_receipt_wake = true; // Explicit native owner after registration.
            assert!(matches!(receive.try_recv(), Err(mpsc::TryRecvError::Empty)));
            let mut hint = false;
            if before_deadline {
                send.try_send(actual)
                    .expect("native result before Pending deadline");
                wake.wake_by_ref();
            }
            schedule.completed(now, now, PresentOutcome::Pending);
            assert_eq!(
                schedule.wait(now, Duration::from_secs(1)),
                Duration::from_millis(100)
            );
            if !before_deadline {
                wake.wake_by_ref(); // Control hint before the native queue is populated.
                events
                    .dispatch(Duration::ZERO, &mut hint)
                    .expect("control dispatch");
                assert!(std::mem::take(&mut hint));
                assert!(matches!(receive.try_recv(), Err(mpsc::TryRecvError::Empty)));
                assert!(
                    !schedule.ready(actual),
                    "empty control hint cannot advance Pending"
                );
                send.try_send(actual)
                    .expect("native enqueue after control dispatch");
                wake.wake_by_ref(); // Publish then signal, before any group ACK channel send.
            }
            events
                .dispatch(Duration::ZERO, &mut hint)
                .expect("native dispatch");
            assert!(
                std::mem::take(&mut hint),
                "pre-deadline and rearmed signals are durable"
            );
            schedule.receipt_ready(actual);
            assert!(
                schedule.ready(actual),
                "no4ms or100ms wait for an actual queued receipt"
            );
            let stamp = receive
                .try_recv()
                .expect("actual result exists before advancing poll");
            schedule.completed(stamp, actual, PresentOutcome::Presented);
            assert_eq!(
                schedule.next_frame,
                stamp + Duration::from_secs_f64(1.0 / 60.0)
            );
            assert!(
                !schedule.ready(actual),
                "receipt never invents another callback"
            );
            events
                .dispatch(Duration::ZERO, &mut hint)
                .expect("drained dispatch");
            assert!(!hint, "no spin after the native hint is drained");
        }
    }

    #[test]
    fn presentation_wake_is_durable_before_dispatch_coalesced_and_lifetime_local() {
        let mut events = EventLoop::<usize>::try_new().expect("CPU loop");
        let (old, source) = presentation_wake().expect("notification");
        old.wake_by_ref(); // Before registration: no lost initial edge.
        old.wake_by_ref();
        let token = events
            .handle()
            .insert_source(source.0, |(), &mut (), count| *count += 1)
            .expect("register");
        let mut count = 0;
        events
            .dispatch(Duration::ZERO, &mut count)
            .expect("dispatch");
        assert_eq!(count, 1);
        events
            .dispatch(Duration::ZERO, &mut count)
            .expect("drained dispatch");
        assert_eq!(count, 1, "no polling spin after drain");
        events.handle().remove(token);
        old.wake_by_ref();
        let (current, source) = presentation_wake().expect("new lifetime");
        events
            .handle()
            .insert_source(source.0, |(), &mut (), count| *count += 1)
            .expect("register new lifetime");
        events
            .dispatch(Duration::ZERO, &mut count)
            .expect("old wake cannot reach new source");
        assert_eq!(count, 1);
        current.wake_by_ref();
        events
            .dispatch(Duration::ZERO, &mut count)
            .expect("current source");
        assert_eq!(count, 2);
    }
}
