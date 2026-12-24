//! UI-thread property tickets; no CEF/V8 object and no callback under a lock.
use crate::{
    WebError,
    cef_general::{Acknowledgement, ListenerRetry},
    cef_properties,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

type Event = BTreeMap<String, Value>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ticket {
    pub context: i32,
    pub process: i32,
    pub document: u64,
    pub revision: u64,
}
pub(crate) use crate::cef_general::Outcome;
#[derive(Debug)]
pub(crate) struct Delivery {
    pub ticket: Ticket,
    pub bytes: Vec<u8>,
}
#[derive(Debug)]
struct Inflight {
    ticket: Ticket,
    full: Arc<Event>,
    /// The page listens and has got nothing: the same values go once more, now that its
    /// words are stopped.
    again: bool,
}
#[derive(Debug)]
pub(crate) struct Properties {
    initial: u64,
    desired: Option<(u64, Arc<Event>)>,
    context: Option<(i32, i32, u64)>,
    acknowledged: Option<(u64, Arc<Event>)>,
    inflight: Option<Inflight>,
    /// Deliveries the page has answered.
    answers: u64,
    stopped: bool,
    settled: Option<u64>,
    applied: u64,
    retry: Option<ListenerRetry>,
    observed: Option<(Ticket, Outcome)>,
}
impl Properties {
    pub fn quiescent(&self) -> bool {
        self.inflight.is_none()
    }
    pub fn new(initial: u64) -> Self {
        Self {
            initial,
            desired: None,
            context: None,
            acknowledged: None,
            inflight: None,
            answers: 0,
            stopped: false,
            settled: None,
            applied: 0,
            retry: None,
            observed: None,
        }
    }
    pub fn enabled(&self) -> bool {
        self.initial != 0
    }
    pub fn accept(&mut self, revision: u64, bytes: &[u8]) -> Result<(), WebError> {
        if self.stopped
            || !self.enabled()
            || revision == 0
            || self
                .desired
                .as_ref()
                .map_or(revision != self.initial, |(old, _)| revision <= *old)
        {
            return Err(WebError::Limit("unexpected user property revision"));
        }
        let event = cef_properties::decode_event(bytes)?;
        if self
            .desired
            .as_ref()
            .is_some_and(|(_, old)| !old.keys().eq(event.keys()))
        {
            return Err(WebError::Limit(
                "user property wire definition keyset changed",
            ));
        }
        self.desired = Some((revision, Arc::new(event)));
        Ok(())
    }
    pub fn context(&mut self, context: Option<(i32, i32, u64)>) {
        if self.context != context {
            self.context = context;
            self.acknowledged = None;
            self.inflight = None;
            self.settled = None;
            self.applied = 0;
            self.observed = None;
            self.retry = None;
        }
    }
    pub fn ready(&self) -> bool {
        !self.stopped
            && (!self.enabled()
                || (self.context.is_some()
                    && self
                        .desired
                        .as_ref()
                        .is_some_and(|(rev, _)| self.settled == Some(*rev))))
    }
    /// Last synchronous Applied revision, never a NoListener acceptance claim.
    pub fn revision(&self) -> u64 {
        self.applied
    }
    pub fn capture_ready(&self) -> bool {
        !self.stopped
            && (!self.enabled()
                || (self.context.is_some() && self.settled.is_some() && self.inflight.is_none()))
    }
    pub fn request(
        &mut self,
        now: Duration,
        loaded: bool,
        capture_cycle_ready: bool,
    ) -> Result<Option<Delivery>, WebError> {
        if let Some(sent) = &mut self.inflight
            && std::mem::take(&mut sent.again)
        {
            let (ticket, event) = (sent.ticket, Arc::clone(&sent.full));
            let bytes = self.unknown(&event)?;
            return Ok(Some(Delivery { ticket, bytes }));
        }
        if self.stopped
            || !self.enabled()
            || !loaded
            || self.inflight.is_some()
            || (self.settled.is_some() && !capture_cycle_ready)
            || (self.ready() && self.retry.as_ref().is_none_or(|retry| now < retry.at))
        {
            return Ok(None);
        }
        let Some((context, process, document)) = self.context else {
            return Ok(None);
        };
        let Some((revision, event)) = &self.desired else {
            return Ok(None);
        };
        let bytes = self.unknown(event)?;
        let ticket = Ticket {
            context,
            process,
            document,
            revision: *revision,
        };
        self.inflight = Some(Inflight {
            ticket,
            full: Arc::clone(event),
            again: false,
        });
        Ok(Some(Delivery { ticket, bytes }))
    }
    /// What of `event` the page has not got yet.
    fn unknown(&self, event: &Event) -> Result<Vec<u8>, WebError> {
        cef_properties::encode_difference(
            event,
            self.acknowledged.as_ref().map(|(_, old)| old.as_ref()),
        )
    }
    /// The page listens, but waits for its personal values: the delivery is still owed.
    pub fn listens(&mut self, ticket: Ticket) {
        if let Some(sent) = self.inflight.as_mut().filter(|sent| sent.ticket == ticket) {
            sent.again = true;
        }
    }
    /// Reports discovery milestones for a matching ACK. One that comes late is as good.
    pub fn acknowledge_with_discovery(
        &mut self,
        ticket: Ticket,
        outcome: Outcome,
        now: Duration,
    ) -> Result<Option<Acknowledgement>, WebError> {
        if self.stopped
            || self
                .inflight
                .as_ref()
                .is_none_or(|pending| pending.ticket != ticket)
        {
            return Ok(None);
        }
        if outcome == Outcome::Failed {
            return Err(WebError::Browser("user properties not delivered".into()));
        }
        let sent = self.inflight.take().expect("matched ticket");
        self.answers += 1;
        // Backoff belongs to the settled revision. A newer desired revision
        // bypasses it in request(), and an older inflight ACK can still settle.
        if self.settled != Some(ticket.revision) {
            self.retry = None;
        }
        self.settled = Some(ticket.revision);
        self.observed = Some((ticket, outcome));
        if outcome.delivered() {
            self.applied = ticket.revision;
            self.acknowledged = Some((ticket.revision, sent.full));
            self.retry = None;
            return Ok(Some(Acknowledgement::Applied));
        }

        // NoListener settles readiness. Clearing the diff baseline lets a
        // listener installed during discovery receive the full desired values.
        self.acknowledged = None;
        let (retry, acknowledgement) = ListenerRetry::schedule(self.retry.as_ref(), now);
        self.retry = Some(retry);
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
    pub fn observed(&self) -> Option<(Ticket, Outcome)> {
        self.observed
    }
    /// The answers so far while the page owes one.
    pub fn owes(&self) -> Option<u64> {
        self.inflight.as_ref().map(|_| self.answers)
    }
    pub fn stop(&mut self) {
        self.stopped = true;
        self.observed = None;
        self.inflight = None;
        self.context = None;
        self.acknowledged = None;
        self.retry = None;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    const PAGE: (i32, i32, u64) = (1, 22, 1);
    fn request(state: &mut Properties, now: u64) -> Delivery {
        state
            .request(Duration::from_millis(now), true, true)
            .unwrap()
            .unwrap()
    }
    #[test]
    fn initial_expectation_load_context_and_exact_ack_gate_readiness() {
        let mut state = Properties::new(1);
        state.context(Some(PAGE));
        assert!(!state.ready());
        assert!(state.request(Duration::ZERO, true, true).unwrap().is_none());
        state.accept(1, br#"{"x":{"value":1}}"#).unwrap();
        assert!(
            state
                .request(Duration::ZERO, false, true)
                .unwrap()
                .is_none()
        );
        let a = request(&mut state, 0);
        let mut old = a.ticket;
        old.process += 1;
        assert!(
            !state
                .acknowledge(old, Outcome::Applied, Duration::ZERO)
                .unwrap()
        );
        assert!(!state.ready());
        assert!(state.request(Duration::ZERO, true, true).unwrap().is_none());
        assert!(
            state
                .acknowledge(a.ticket, Outcome::NoListener, Duration::ZERO)
                .unwrap()
        );
        assert!(state.ready());
        assert_eq!(state.revision(), 0, "NoListener is not Applied");
        assert!(
            state
                .request(Duration::from_millis(249), true, true)
                .unwrap()
                .is_none()
        );
        let retry = request(&mut state, 250);
        assert_eq!(retry.bytes, a.bytes, "late listener receives FULL");
        assert!(
            state
                .acknowledge(retry.ticket, Outcome::Applied, Duration::from_millis(250))
                .unwrap()
        );
        assert_eq!(state.revision(), 1);
        assert!(
            !state
                .acknowledge(a.ticket, Outcome::Applied, Duration::ZERO)
                .unwrap()
        );
        state.context(Some((2, 22, 2)));
        assert!(!state.ready());
        let replay = request(&mut state, 1);
        assert_eq!(replay.bytes, a.bytes);
        assert_eq!(replay.ticket.revision, 1);
        assert!(
            !state
                .acknowledge(a.ticket, Outcome::Applied, Duration::from_millis(1))
                .unwrap()
        );
    }
    #[test]
    fn coalesced_revert_diffs_against_actual_ack_not_intermediate_desired() {
        let mut state = Properties::new(1);
        state.context(Some(PAGE));
        state
            .accept(1, br#"{"x":{"value":1},"y":{"value":2}}"#)
            .unwrap();
        let a = request(&mut state, 0);
        state
            .accept(2, br#"{"x":{"value":9},"y":{"value":2}}"#)
            .unwrap();
        state
            .accept(3, br#"{"x":{"value":1},"y":{"value":4}}"#)
            .unwrap();
        state
            .acknowledge(a.ticket, Outcome::Applied, Duration::ZERO)
            .unwrap();
        assert!(!state.ready());
        let b = request(&mut state, 1);
        assert_eq!(b.ticket.revision, 3);
        assert_eq!(
            serde_json::from_slice::<Value>(&b.bytes).unwrap(),
            serde_json::json!({"y":{"value":4}})
        );
        state
            .acknowledge(b.ticket, Outcome::Applied, Duration::from_millis(1))
            .unwrap();
        assert!(state.ready());
        state.accept(4, br#"{"x":{"value":1},"y":{}}"#).unwrap();
        let c = request(&mut state, 2);
        assert_eq!(
            serde_json::from_slice::<Value>(&c.bytes).unwrap(),
            serde_json::json!({"y":{}})
        );
    }
    #[test]
    fn a_late_ack_counts_but_an_exception_or_a_stopped_context_does_not() {
        let mut state = Properties::new(1);
        state.context(Some(PAGE));
        state.accept(1, b"{}").unwrap();
        let a = request(&mut state, 0);
        assert_eq!(state.owes(), Some(0));
        let late = Duration::from_secs(29);
        assert!(state.acknowledge(a.ticket, Outcome::Applied, late).unwrap());
        assert!(state.ready());
        assert_eq!((state.owes(), state.answers), (None, 1));
        state.accept(2, b"{}").unwrap();
        let a = request(&mut state, 40_000);
        assert!(
            state
                .acknowledge(a.ticket, Outcome::Failed, Duration::ZERO)
                .is_err()
        );
        state.stop();
        state.context(Some(PAGE));
        assert!(!state.ready());
        assert!(state.accept(2, b"{}").is_err());
        assert!(state.request(Duration::ZERO, true, true).unwrap().is_none());
        assert!(
            !state
                .acknowledge(a.ticket, Outcome::Applied, Duration::ZERO)
                .unwrap()
        );
    }
    #[test]
    fn a_listener_that_threw_has_its_values_and_gets_the_next_ones() {
        let mut state = Properties::new(1);
        state.context(Some(PAGE));
        state.accept(1, br#"{"x":{"value":1}}"#).unwrap();
        let first = request(&mut state, 0);
        state
            .acknowledge(first.ticket, Outcome::Threw, Duration::ZERO)
            .unwrap();
        assert!(state.ready());
        assert_eq!(state.revision(), 1);
        let later = Duration::from_secs(100);
        assert!(state.request(later, true, true).unwrap().is_none());
        state.accept(2, br#"{"x":{"value":2}}"#).unwrap();
        assert_eq!(request(&mut state, 200_000).ticket.revision, 2);
    }
    #[test]
    fn newer_desired_does_not_deadlock_old_capture_and_invocation_is_fenced() {
        let mut state = Properties::new(1);
        state.context(Some(PAGE));
        state.accept(1, br#"{"x":{"value":1}}"#).unwrap();
        // Initial callback is a dependency before P; no old capture can finish it.
        let first = state.request(Duration::ZERO, true, false).unwrap().unwrap();
        assert!(!state.capture_ready());
        state
            .acknowledge(first.ticket, Outcome::Applied, Duration::ZERO)
            .unwrap();
        state.accept(2, br#"{"x":{"value":2}}"#).unwrap();
        assert!(!state.ready(), "latest desired is not settled");
        assert!(state.capture_ready(), "old settled capture must finish P/Q");
        assert!(
            state
                .request(Duration::ZERO, true, false)
                .unwrap()
                .is_none(),
            "do not interrupt old capture"
        );
        let update = request(&mut state, 1);
        assert!(!state.capture_ready(), "JS may mutate pixels before ACK");
        state
            .acknowledge(update.ticket, Outcome::NoListener, Duration::from_millis(1))
            .unwrap();
        assert!(state.capture_ready());
        assert_eq!(state.revision(), 1, "NoListener never fabricates Applied2");
        assert!(
            state
                .request(Duration::from_millis(251), true, false)
                .unwrap()
                .is_none(),
            "retry also waits capture completion"
        );
        let retry = request(&mut state, 251);
        assert!(!state.capture_ready());
        assert_eq!(retry.ticket.revision, 2);
    }

    #[test]
    fn discovery_reports_the_retry_cap_once_per_revision_and_context() {
        let mut state = Properties::new(1);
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
        for (document, revision) in [(PAGE.2, 1), (PAGE.2, 2), (PAGE.2 + 1, 2)] {
            if document == PAGE.2 {
                state.accept(revision, b"{}").unwrap();
            }
            let mut due = now;
            for (delay, expected) in milestones {
                state.context(Some((PAGE.0, PAGE.1, document)));
                let delivery = state.request(due, true, true).unwrap().unwrap();
                assert_eq!(delivery.ticket.document, document);
                assert_eq!(delivery.ticket.revision, revision);
                assert_eq!(
                    state
                        .acknowledge_with_discovery(delivery.ticket, Outcome::NoListener, due)
                        .unwrap(),
                    Some(expected)
                );
                assert!(
                    state
                        .acknowledge_with_discovery(delivery.ticket, Outcome::NoListener, due)
                        .unwrap()
                        .is_none()
                );
                assert!(state.ready());
                assert!(state.capture_ready());
                assert_eq!(state.revision(), 0);
                due += Duration::from_millis(delay);
                now = due - Duration::from_millis(1);
                assert!(state.request(now, true, true).unwrap().is_none());
            }
        }
    }

    #[test]
    fn listener_installed_after_a_minute_or_an_hour_receives_full_desired_values() {
        let full = br#"{"x":{"value":3},"y":{"value":2}}"#;
        for (listener_at, apply_at) in [(60_000, 63_750), (3_600_000, 3_607_750)] {
            let mut state = Properties::new(1);
            state.context(Some(PAGE));
            state
                .accept(1, br#"{"x":{"value":1},"y":{"value":2}}"#)
                .unwrap();
            let initial = request(&mut state, 0);
            assert!(
                state
                    .acknowledge(initial.ticket, Outcome::Applied, Duration::ZERO)
                    .unwrap()
            );
            state.accept(2, full).unwrap();

            let mut now = 0;
            for delay in [250, 500, 1_000, 2_000, 4_000]
                .into_iter()
                .chain(std::iter::repeat(8_000))
            {
                if now >= listener_at {
                    break;
                }
                let delivery = request(&mut state, now);
                let ack_at = Duration::from_millis(now);
                assert!(
                    state
                        .acknowledge(delivery.ticket, Outcome::NoListener, ack_at)
                        .unwrap()
                );
                assert_eq!(state.revision(), 1);
                now += delay;
                assert!(
                    state
                        .request(Duration::from_millis(now - 1), true, true)
                        .unwrap()
                        .is_none()
                );
            }

            assert_eq!(now, apply_at);
            let delivery = request(&mut state, now);
            assert_eq!(delivery.bytes.as_slice(), full);
            assert_eq!(delivery.ticket.revision, 2);
            let now = Duration::from_millis(now);
            assert!(
                state
                    .acknowledge(delivery.ticket, Outcome::Applied, now)
                    .unwrap()
            );
            assert_eq!(state.revision(), 2);
            assert!(state.ready());
            assert!(state.capture_ready());
            assert!(
                state
                    .request(now + Duration::from_secs(3_600), true, true)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn a_page_that_listens_for_a_personal_value_gets_the_same_delivery_again() {
        let mut state = Properties::new(1);
        state.context(Some(PAGE));
        state.accept(1, br#"{"x":{"value":1}}"#).unwrap();
        let first = request(&mut state, 0);
        state.accept(2, br#"{"x":{"value":2}}"#).unwrap();
        let mut other = first.ticket;
        other.context += 1;
        state.listens(other);
        assert!(state.request(Duration::ZERO, true, true).unwrap().is_none());
        state.listens(first.ticket);
        assert!(!state.quiescent() && state.owes().is_some());
        // The delivery has begun: no gate closed since then stops it.
        let again = state
            .request(Duration::ZERO, false, false)
            .unwrap()
            .unwrap();
        assert_eq!((again.ticket, &again.bytes), (first.ticket, &first.bytes));
        assert!(state.request(Duration::ZERO, true, true).unwrap().is_none());
        state
            .acknowledge(first.ticket, Outcome::Applied, Duration::ZERO)
            .unwrap();
        assert_eq!(request(&mut state, 1).ticket.revision, 2);
    }

    #[test]
    fn superseded_inflight_no_listener_ack_does_not_count_for_the_new_revision() {
        let mut state = Properties::new(1);
        state.context(Some(PAGE));
        state.accept(1, br#"{"x":{"value":1}}"#).unwrap();
        let first = request(&mut state, 0);
        state
            .acknowledge_with_discovery(first.ticket, Outcome::NoListener, Duration::ZERO)
            .unwrap();
        let retry = request(&mut state, 250);
        state.accept(2, br#"{"x":{"value":2}}"#).unwrap();

        let now = Duration::from_millis(250);
        assert_eq!(
            state
                .acknowledge_with_discovery(retry.ticket, Outcome::NoListener, now)
                .unwrap(),
            Some(Acknowledgement::NoListener)
        );
        let update = state.request(now, true, true).unwrap().unwrap();
        assert_eq!(update.ticket.revision, 2);
        assert_eq!(
            state
                .acknowledge_with_discovery(update.ticket, Outcome::NoListener, now)
                .unwrap(),
            Some(Acknowledgement::FirstNoListener)
        );
        assert!(
            state
                .request(now + Duration::from_millis(250), true, true)
                .unwrap()
                .is_some()
        );
    }
}
