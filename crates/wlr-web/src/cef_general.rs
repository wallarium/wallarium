//! Fixed configured FPS notifications, independent of paint/user-property state.
use crate::WebError;
use std::time::Duration;

const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(250);
pub(crate) const MAX_RETRY_DELAY: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ticket {
    pub context: i32,
    pub process: i32,
    pub document: u64,
    pub fps: u32,
    pub attempt: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Applied,
    NoListener,
    /// The page's function was called with the value and threw: the page has it, and
    /// the same value again would only throw again.
    Threw,
    /// The value could not be given to the page: a fault of the engine.
    Failed,
}
impl Outcome {
    /// The page has got the value.
    pub fn delivered(self) -> bool {
        matches!(self, Self::Applied | Self::Threw)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Acknowledgement {
    Applied,
    FirstNoListener,
    NoListener,
    RetryDelayCapped,
}

#[derive(Debug)]
pub(crate) struct ListenerRetry {
    pub at: Duration,
    delay: Duration,
}
impl ListenerRetry {
    pub fn schedule(previous: Option<&Self>, now: Duration) -> (Self, Acknowledgement) {
        let delay = previous.map_or(INITIAL_RETRY_DELAY, |retry| {
            retry.delay.saturating_mul(2).min(MAX_RETRY_DELAY)
        });
        let acknowledgement = match previous {
            None => Acknowledgement::FirstNoListener,
            Some(retry) if retry.delay < MAX_RETRY_DELAY && delay == MAX_RETRY_DELAY => {
                Acknowledgement::RetryDelayCapped
            }
            Some(_) => Acknowledgement::NoListener,
        };
        let retry = Self {
            at: now.saturating_add(delay),
            delay,
        };
        (retry, acknowledgement)
    }
}

#[derive(Debug)]
pub(crate) struct General {
    fps: u32,
    context: Option<(i32, i32, u64)>,
    inflight: Option<(Ticket, Duration)>,
    next_attempt: u64,
    applied: bool,
    retry: Option<ListenerRetry>,
    stopped: bool,
}
impl General {
    pub fn quiescent(&self) -> bool {
        self.inflight.is_none()
    }
    pub fn new(fps: u32) -> Result<Self, WebError> {
        crate::cef_session::validate_frame_rate(fps)?;
        Ok(Self {
            fps,
            context: None,
            inflight: None,
            next_attempt: 0,
            applied: false,
            retry: None,
            stopped: false,
        })
    }
    pub fn context(&mut self, context: Option<(i32, i32, u64)>) {
        if !self.stopped && self.context != context {
            self.context = context;
            self.inflight = None;
            self.applied = false;
            self.retry = None;
        }
    }
    pub fn released(&mut self, context: i32, process: i32) {
        if self
            .context
            .is_some_and(|(ctx, pid, _)| (ctx, pid) == (context, process))
        {
            self.context(None);
        }
    }
    pub fn request(
        &mut self,
        now: Duration,
        document_ready: bool,
    ) -> Result<Option<Ticket>, WebError> {
        if self.stopped
            || !document_ready
            || self.applied
            || self.inflight.is_some()
            || self.retry.as_ref().is_some_and(|retry| now < retry.at)
        {
            return Ok(None);
        }
        let Some((context, process, document)) = self.context else {
            return Ok(None);
        };
        self.next_attempt = self
            .next_attempt
            .checked_add(1)
            .ok_or(WebError::Limit("general property ticket exhausted"))?;
        let ticket = Ticket {
            context,
            process,
            document,
            fps: self.fps,
            attempt: self.next_attempt,
        };
        self.inflight = Some((ticket, now));
        Ok(Some(ticket))
    }
    /// Report discovery milestones only when the corresponding ACK is accepted.
    pub fn acknowledge_with_discovery(
        &mut self,
        ticket: Ticket,
        outcome: Outcome,
        now: Duration,
    ) -> Result<Option<Acknowledgement>, WebError> {
        if self.stopped || self.inflight.is_none_or(|(sent, _)| sent != ticket) {
            return Ok(None);
        }
        self.inflight = None;
        let acknowledgement = match outcome {
            Outcome::Applied | Outcome::Threw => {
                self.applied = true;
                self.retry = None;
                Acknowledgement::Applied
            }
            Outcome::NoListener => {
                let (retry, acknowledgement) = ListenerRetry::schedule(self.retry.as_ref(), now);
                self.retry = Some(retry);
                acknowledgement
            }
            Outcome::Failed => {
                self.stopped = true;
                return Err(WebError::Browser("general properties not delivered".into()));
            }
        };
        Ok(Some(acknowledgement))
    }
    #[cfg(test)]
    pub fn acknowledge(
        &mut self,
        ticket: Ticket,
        outcome: Outcome,
        now: Duration,
    ) -> Result<bool, WebError> {
        Ok(self
            .acknowledge_with_discovery(ticket, outcome, now)?
            .is_some())
    }
    /// The page has owed an answer for longer than any page gets.
    pub fn ack_expired(&self, now: Duration) -> bool {
        self.inflight
            .is_some_and(|(_, sent)| now.saturating_sub(sent) > crate::cef_activity::PAGE_BUDGET)
    }
    pub fn stop(&mut self) {
        self.stopped = true;
        self.context = None;
        self.inflight = None;
        self.retry = None;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    const PAGE: (i32, i32, u64) = (7, 23, 1);
    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }
    #[test]
    fn configured_bounds_ready_only_exact_ack_and_no_resize_replay() {
        assert!(General::new(0).is_err());
        assert!(General::new(241).is_err());
        for fps in [1, 15, 60, 180, 240] {
            let mut state = General::new(fps).unwrap();
            state.context(Some(PAGE));
            assert!(state.request(ms(0), false).unwrap().is_none());
            let ticket = state.request(ms(0), true).unwrap().unwrap();
            assert_eq!(ticket.fps, fps);
            assert!(state.request(ms(1), true).unwrap().is_none());
            let mut wrong = ticket;
            wrong.process += 1;
            assert!(!state.acknowledge(wrong, Outcome::Applied, ms(1)).unwrap());
            assert!(state.acknowledge(ticket, Outcome::Applied, ms(1)).unwrap());
            // Resize/user-property capture changes readiness, not context/config.
            assert!(state.request(ms(2), false).unwrap().is_none());
            state.context(Some(PAGE));
            assert!(state.request(ms(3), true).unwrap().is_none());
        }
    }
    #[test]
    fn late_listener_attempts_back_off_and_old_ack_cannot_settle_retry() {
        let mut state = General::new(30).unwrap();
        state.context(Some(PAGE));
        let first = state.request(ms(0), true).unwrap().unwrap();
        state
            .acknowledge(first, Outcome::NoListener, ms(0))
            .unwrap();
        assert!(state.request(ms(249), true).unwrap().is_none());
        let retry = state.request(ms(250), true).unwrap().unwrap();
        assert_ne!(retry.attempt, first.attempt);
        assert!(!state.acknowledge(first, Outcome::Applied, ms(250)).unwrap());
        state
            .acknowledge(retry, Outcome::NoListener, ms(250))
            .unwrap();
        assert!(state.request(ms(749), true).unwrap().is_none());
        let late = state.request(ms(750), true).unwrap().unwrap();
        state.acknowledge(late, Outcome::Applied, ms(751)).unwrap();
        assert!(state.request(ms(100_000), true).unwrap().is_none());
    }
    #[test]
    fn a_listener_that_threw_has_its_value_and_is_not_called_again() {
        let mut state = General::new(60).unwrap();
        state.context(Some(PAGE));
        let ticket = state.request(ms(0), true).unwrap().unwrap();
        assert!(state.acknowledge(ticket, Outcome::Threw, ms(1)).unwrap());
        assert!(state.request(ms(100_000), true).unwrap().is_none());
    }
    #[test]
    fn context_replacement_release_stop_and_failure_are_exact() {
        let mut state = General::new(60).unwrap();
        state.context(Some(PAGE));
        let old = state.request(ms(0), true).unwrap().unwrap();
        state.context(Some((8, 23, 2)));
        state.released(7, 23); // late old release cannot clear the new context.
        let new = state.request(ms(1), true).unwrap().unwrap();
        assert!(!state.acknowledge(old, Outcome::Applied, ms(1)).unwrap());
        assert!(state.acknowledge(new, Outcome::Failed, ms(1)).is_err());
        state.context(Some(PAGE));
        assert!(state.request(ms(2), true).unwrap().is_none());
        let mut state = General::new(1).unwrap();
        state.context(Some(PAGE));
        let ticket = state.request(ms(0), true).unwrap().unwrap();
        state.released(PAGE.0, PAGE.1);
        assert!(!state.acknowledge(ticket, Outcome::Applied, ms(1)).unwrap());
        assert!(state.request(ms(1), true).unwrap().is_none());
        state.stop();
        state.context(Some(PAGE));
        assert!(state.request(ms(2), true).unwrap().is_none());
    }
    #[test]
    fn inflight_deadline_checks_closed_readiness_and_late_reply_not_discovery_age() {
        let mut state = General::new(30).unwrap();
        state.context(Some(PAGE));
        let ticket = state.request(ms(100_000), true).unwrap().unwrap();
        // A page busy for a few seconds answers late, and the answer counts.
        assert!(state.request(ms(104_000), false).unwrap().is_none());
        assert!(!state.ack_expired(ms(104_000)));
        assert!(!state.ack_expired(ms(100_000) + crate::cef_activity::PAGE_BUDGET));
        let late = ms(100_001) + crate::cef_activity::PAGE_BUDGET;
        assert!(state.ack_expired(late));
        assert!(state.acknowledge(ticket, Outcome::Applied, late).unwrap());
        assert!(!state.ack_expired(late));
        state.stop();
        assert!(state.request(ms(200_000), true).unwrap().is_none());
    }
    #[test]
    fn discovery_backoff_caps_at_eight_seconds_and_ticket_counter_never_wraps() {
        let mut state = General::new(30).unwrap();
        state.context(Some(PAGE));
        let mut now = Duration::ZERO;
        for delay in [250, 500, 1000, 2000, 4000, 8000, 8000] {
            let ticket = state.request(now, true).unwrap().unwrap();
            state.acknowledge(ticket, Outcome::NoListener, now).unwrap();
            now += ms(delay);
            assert!(state.request(now - ms(1), true).unwrap().is_none());
        }
        state.next_attempt = u64::MAX;
        assert!(state.request(now, true).is_err());
        assert!(state.inflight.is_none());
        assert_eq!(state.next_attempt, u64::MAX);
    }
    #[test]
    fn discovery_reports_the_retry_cap_once_per_context() {
        let mut state = General::new(30).unwrap();
        let milestones = [
            (250, Acknowledgement::FirstNoListener),
            (500, Acknowledgement::NoListener),
            (1_000, Acknowledgement::NoListener),
            (2_000, Acknowledgement::NoListener),
            (4_000, Acknowledgement::NoListener),
            (8_000, Acknowledgement::RetryDelayCapped),
            (8_000, Acknowledgement::NoListener),
        ];
        let mut now = Duration::ZERO;
        for page in [PAGE, (PAGE.0, PAGE.1, PAGE.2 + 1)] {
            let mut due = now;
            for (delay, expected) in milestones {
                state.context(Some(page));
                let ticket = state.request(due, true).unwrap().unwrap();
                assert_eq!(ticket.document, page.2);
                assert_eq!(
                    state
                        .acknowledge_with_discovery(ticket, Outcome::NoListener, due)
                        .unwrap(),
                    Some(expected)
                );
                assert!(
                    state
                        .acknowledge_with_discovery(ticket, Outcome::NoListener, due)
                        .unwrap()
                        .is_none()
                );
                due += ms(delay);
                now = due - ms(1);
                assert!(state.request(now, true).unwrap().is_none());
            }
        }
    }

    #[test]
    fn listener_installed_after_a_minute_or_an_hour_still_receives_fps() {
        for (listener_at, apply_at) in [(60_000, 63_750), (3_600_000, 3_607_750)] {
            let mut state = General::new(30).unwrap();
            state.context(Some(PAGE));
            let mut now = Duration::ZERO;
            for delay in [250, 500, 1_000, 2_000, 4_000]
                .into_iter()
                .chain(std::iter::repeat(8_000))
            {
                if now >= ms(listener_at) {
                    break;
                }
                let ticket = state.request(now, true).unwrap().unwrap();
                assert!(state.acknowledge(ticket, Outcome::NoListener, now).unwrap());
                now += ms(delay);
                assert!(state.request(now - ms(1), true).unwrap().is_none());
            }
            assert_eq!(now, ms(apply_at));
            let ticket = state.request(now, true).unwrap().unwrap();
            assert_eq!(ticket.fps, 30);
            assert!(state.acknowledge(ticket, Outcome::Applied, now).unwrap());
            assert!(
                state
                    .request(now + Duration::from_secs(3_600), true)
                    .unwrap()
                    .is_none()
            );
        }
    }
}
