//! Which Draw shows the page after it got its general settings: the first one after a
//! capture asked for once their result is known (see `readiness`), never a commit
//! certificate.
use crate::cef_general::{Outcome, Ticket as GeneralTicket};
use std::time::Duration;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct View {
    pub generation: u64,
    pub document: u64,
    pub properties: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Request {
    pub id: i32,
    pub view: View,
    pub kind: u8,
    pub floor: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Dormant,
    Need,
    Waiting(Request),
    WaitingDraw(Request),
    Queued(Request, u64),
    Settled,
    Stopped,
}
#[derive(Debug)]
pub(super) struct ActivationCapture {
    context: Option<(i32, i32, u64)>,
    outcome: Option<Outcome>,
    phase: Phase,
    since: Duration,
}
impl ActivationCapture {
    pub fn new() -> Self {
        Self {
            context: None,
            outcome: None,
            phase: Phase::Dormant,
            since: Duration::ZERO,
        }
    }
    pub fn quiescent(&self) -> bool {
        matches!(self.phase, Phase::Dormant | Phase::Need | Phase::Settled)
    }
    pub fn defer_for_activity(&mut self, now: Duration) {
        if self.phase == Phase::Need {
            self.since = now;
        }
    }
    /// The page is not shown yet: its readiness deadline covers this capture too, and
    /// the own one starts only after it.
    pub fn covered_by_readiness(&mut self, now: Duration) {
        self.since = now;
    }
    pub fn context(&mut self, context: Option<(i32, i32, u64)>) {
        if self.phase != Phase::Stopped && self.context != context {
            self.context = context;
            self.outcome = None;
            self.phase = Phase::Dormant;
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
    pub fn outcome(&mut self, ticket: GeneralTicket, outcome: Outcome, now: Duration) {
        if self.phase == Phase::Stopped
            || self.context != Some((ticket.context, ticket.process, ticket.document))
            || outcome == Outcome::Failed
            || self.outcome == Some(outcome)
        {
            return;
        }
        self.outcome = Some(outcome);
        self.phase = Phase::Need;
        self.since = now;
    }
    pub fn cancel_view(&mut self, now: Duration) {
        if !matches!(self.phase, Phase::Stopped | Phase::Dormant) {
            self.phase = Phase::Need;
            self.since = now;
        }
    }
    /// The page has owed this Draw for longer than any page gets.
    pub fn expired(&self, now: Duration) -> bool {
        matches!(
            self.phase,
            Phase::Need | Phase::Waiting(_) | Phase::WaitingDraw(_) | Phase::Queued(..)
        ) && now.saturating_sub(self.since) > crate::cef_activity::PAGE_BUDGET
    }
    /// The page's answer to its settings is known, or no script context waits for them.
    pub fn settings_delivered(&self) -> bool {
        self.context.is_none() || matches!(self.phase, Phase::Need | Phase::Settled)
    }
    pub fn needs_capture(&self, view: View) -> bool {
        self.phase == Phase::Need && self.context.is_some_and(|(_, _, doc)| doc == view.document)
    }
    pub fn begin(&mut self, id: i32, view: View, floor: u64) -> Option<Request> {
        if self.phase != Phase::Need
            || id <= 0
            || self.context.is_none_or(|(_, _, doc)| doc != view.document)
        {
            return None;
        }
        let kind = match self.outcome? {
            Outcome::Applied | Outcome::Threw => 1,
            Outcome::NoListener => 2,
            Outcome::Failed => return None,
        };
        let request = Request {
            id,
            view,
            kind,
            floor,
        };
        self.phase = Phase::Waiting(request);
        Some(request)
    }
    pub fn expected(&self, id: i32) -> Option<Request> {
        match self.phase {
            Phase::Waiting(r) if r.id == id => Some(r),
            _ => None,
        }
    }
    /// Draws arriving now wait behind the qualifying one.
    pub fn holding(&self) -> bool {
        matches!(
            self.phase,
            Phase::Waiting(_) | Phase::WaitingDraw(_) | Phase::Queued(..)
        )
    }
    /// The capture `id` finished; the next Draw qualifies.
    pub fn captured(&mut self, id: i32) {
        if let Some(request) = self.expected(id) {
            self.phase = Phase::WaitingDraw(request);
        }
    }
    /// The request whose qualifying Draw is the next one of `view`.
    pub fn waiting_for_draw(&self, view: View) -> Option<Request> {
        match self.phase {
            Phase::WaitingDraw(request) if request.view == view => Some(request),
            _ => None,
        }
    }
    /// A property probe may fence paints only after the named capture publishes.
    pub fn property_dispatch_allowed(&self) -> bool {
        !self.holding()
    }
    pub fn queued(&mut self, request: Request, sequence: u64) -> bool {
        if self.waiting_for_draw(request.view) != Some(request) || sequence <= request.floor {
            return false;
        }
        self.phase = Phase::Queued(request, sequence);
        true
    }
    pub fn published(&mut self, sequence: u64) -> bool {
        if matches!(self.phase,Phase::Queued(_,seq) if seq==sequence) {
            self.phase = Phase::Settled;
            true
        } else {
            false
        }
    }
    pub fn stop(&mut self) {
        self.phase = Phase::Stopped;
        self.context = None;
        self.outcome = None;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn view() -> View {
        View {
            generation: 1,
            document: 1,
            properties: 0,
        }
    }
    fn ticket() -> GeneralTicket {
        GeneralTicket {
            context: 1,
            process: 2,
            document: 1,
            fps: 60,
            attempt: 1,
        }
    }
    #[test]
    fn exact_named_capture_static_publication_and_no_listener_retries_are_stable() {
        let mut c = ActivationCapture::new();
        c.context(Some((1, 2, 1)));
        c.outcome(ticket(), Outcome::NoListener, Duration::ZERO);
        assert!(c.needs_capture(view()));
        let r = c.begin(10, view(), 4).unwrap();
        assert!(c.holding());
        assert!(c.expected(9).is_none());
        assert!(!c.queued(r, 5), "a Draw before the capture finished");
        c.captured(9);
        assert!(c.waiting_for_draw(view()).is_none());
        c.captured(r.id);
        assert!(!c.queued(r, 4));
        assert!(c.queued(r, 5));
        assert!(!c.published(6));
        assert!(c.published(5));
        assert!(!c.holding());
        c.outcome(ticket(), Outcome::NoListener, Duration::from_secs(99));
        assert!(!c.needs_capture(view()));
        assert!(!c.expired(Duration::from_secs(99)));
        c.outcome(ticket(), Outcome::Applied, Duration::from_secs(100));
        assert_eq!(c.begin(11, view(), 6).unwrap().kind, 1);
    }
    #[test]
    fn cancellation_context_stop_timeout_and_old_results_never_qualify() {
        let mut c = ActivationCapture::new();
        c.context(Some((1, 2, 1)));
        c.outcome(ticket(), Outcome::Applied, Duration::ZERO);
        let old = c.begin(1, view(), 0).unwrap();
        c.cancel_view(Duration::ZERO);
        assert!(c.expected(old.id).is_none());
        c.captured(old.id);
        assert!(!c.queued(old, 1));
        let r = c.begin(2, view(), 1).unwrap();
        c.captured(r.id);
        assert!(c.queued(r, 2));
        let budget = crate::cef_activity::PAGE_BUDGET;
        assert!(!c.expired(budget));
        assert!(c.expired(budget + Duration::from_millis(1)));
        c.covered_by_readiness(Duration::from_secs(20));
        assert!(
            !c.expired(Duration::from_secs(20) + budget),
            "a page not shown yet has its readiness deadline"
        );
        assert!(c.expired(Duration::from_secs(21) + budget));
        c.context(Some((3, 2, 2)));
        c.released(1, 2);
        assert!(!c.published(2));
        c.outcome(ticket(), Outcome::Applied, Duration::ZERO);
        assert!(c.begin(3, view(), 3).is_none());
        c.stop();
        c.context(Some((1, 2, 1)));
        c.outcome(ticket(), Outcome::Applied, Duration::ZERO);
        assert!(c.begin(4, view(), 3).is_none());
    }
    #[test]
    fn due_property_no_listener_retry_waits_for_exact_capture_publication() {
        use crate::cef_property_state::{Outcome as PropertyOutcome, Properties};
        let mut properties = Properties::new(1);
        properties.context(Some((1, 2, 1)));
        properties.accept(1, br#"{"x":{"value":1}}"#).unwrap();
        let initial = properties
            .request(Duration::ZERO, true, true)
            .unwrap()
            .unwrap();
        assert!(
            properties
                .acknowledge(initial.ticket, PropertyOutcome::NoListener, Duration::ZERO)
                .unwrap()
        );
        let mut capture = ActivationCapture::new();
        capture.context(Some((1, 2, 1)));
        capture.outcome(ticket(), Outcome::NoListener, Duration::ZERO);
        let request = capture.begin(10, view(), 4).unwrap();
        let due = Duration::from_millis(250);
        // This is the production dispatch gate: the due retry must not create a
        // property fence that would discard the qualifying Draw.
        assert!(
            properties
                .request(due, capture.property_dispatch_allowed(), true)
                .unwrap()
                .is_none()
        );
        assert!(properties.capture_ready());
        assert_eq!(capture.expected(request.id), Some(request));
        capture.captured(request.id);
        assert!(capture.queued(request, 5));
        assert!(
            properties
                .request(due, capture.property_dispatch_allowed(), true)
                .unwrap()
                .is_none()
        );
        assert!(!capture.published(6));
        assert!(!capture.property_dispatch_allowed());
        assert!(capture.published(5));
        let retry = properties
            .request(due, capture.property_dispatch_allowed(), true)
            .unwrap()
            .unwrap();
        assert_eq!(retry.ticket, initial.ticket);
        assert!(
            properties
                .acknowledge(retry.ticket, PropertyOutcome::NoListener, due)
                .unwrap()
        );
        capture.outcome(ticket(), Outcome::NoListener, due);
        assert!(!capture.needs_capture(view()));
        assert!(!capture.expired(Duration::from_secs(1) + crate::cef_activity::PAGE_BUDGET));
    }
}
