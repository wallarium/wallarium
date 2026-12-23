//! When a page may be shown: after a Draw that certainly holds the loaded document.
//!
//! A CEF frame names neither its document nor its commit, and frames drawn earlier may
//! still be on their way. A DevTools capture is the barrier: Chromium commits what the
//! document has, draws it and copies the result before it answers. The image is thrown
//! away; the next Draw, asked for with `Invalidate` if the page stands still, is the
//! first frame of the page (decision `web/one-barrier-confirms-a-page`).
//!
//! Chromium discards the presentation feedback of that redraw, so a failed present
//! cannot be told from a successful one here.
use std::io::Cursor;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::{CEF_FIRST_PAINT_BUDGET, WebError};

// Wayland output changes and CEF resize notifications reach Chromium asynchronously.
const RESIZE_RETRY_DELAY: Duration = Duration::from_millis(100);
const MAX_RESIZE_RETRIES: u8 = 2;
/// More than any capture of the lowest quality needs.
pub(super) const MAX_RESULT_BYTES: usize = 16 * 1024 * 1024;

pub(super) fn now() -> Duration {
    Duration::from_nanos(crate::audio::monotonic_nanos())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Request {
    pub id: i32,
    pub revision: u64,
    pub generation: u64,
    pub paint_floor: u64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Tick {
    pub paused: bool,
    pub activity_engaged: bool,
    /// The page got its properties and general settings: the Draw after the capture
    /// shows their effect.
    pub settings_delivered: bool,
    pub now: Duration,
    pub paint_floor: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Loading,
    Need,
    Waiting(Request),
    /// The capture showed another size: the browser has not followed a resize yet.
    Retry(Duration),
    WaitingDraw(Request),
    Queued(Request, u64),
    Ready,
    Stopped,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Fault {
    Timeout,
    Failed(&'static str),
}
impl Fault {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Timeout => "CEF startup capture deadline exceeded",
            Self::Failed(reason) => reason,
        }
    }
}

#[derive(Debug)]
struct ResizeRetry {
    until: Duration,
    remaining: u8,
}

#[derive(Debug)]
pub(super) struct Readiness {
    revision: u64,
    generation: u64,
    next_id: i32,
    main_loaded: bool,
    loading: bool,
    deadline: Duration,
    paused_since: Option<Duration>,
    initial: bool,
    accelerated: bool,
    phase: Phase,
    fault: Option<Fault>,
    resize_retry: Option<ResizeRetry>,
}
impl Readiness {
    pub fn new(generation: u64, startup_deadline: Duration, accelerated: bool) -> Self {
        Self {
            revision: 0,
            generation,
            next_id: 1,
            main_loaded: false,
            loading: true,
            deadline: startup_deadline,
            paused_since: None,
            initial: true,
            accelerated,
            phase: Phase::Loading,
            fault: None,
            resize_retry: None,
        }
    }
    /// Applies the confirmed pause before checking the budget or requesting a capture.
    pub(super) fn tick(&mut self, tick: Tick) -> Option<Request> {
        self.observe_pause(tick.paused, tick.now);
        if tick.activity_engaged {
            self.defer_for_activity(tick.now);
        }
        self.check_deadline(tick.now);
        if tick.settings_delivered && !tick.activity_engaged {
            self.request(tick.now, tick.paint_floor)
        } else {
            None
        }
    }
    /// Preserves the remaining startup budget across a confirmed browser pause.
    pub fn observe_pause(&mut self, paused: bool, now: Duration) {
        if self.initial && paused {
            self.paused_since.get_or_insert(now);
        } else if self.paused_since.is_some() {
            self.deadline = self.effective_deadline(now);
            self.paused_since = None;
        }
    }
    fn effective_deadline(&self, now: Duration) -> Duration {
        self.paused_since.map_or(self.deadline, |since| {
            self.deadline.saturating_add(now.saturating_sub(since))
        })
    }
    pub fn defer_for_activity(&mut self, now: Duration) {
        if !self.initial && matches!(self.phase, Phase::Loading | Phase::Need) {
            self.deadline = now + CEF_FIRST_PAINT_BUDGET;
        }
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn loaded(&self) -> bool {
        self.main_loaded && !self.loading && self.phase != Phase::Stopped
    }
    pub fn ready(&self) -> bool {
        self.phase == Phase::Ready
    }
    #[cfg(test)]
    pub fn fault(&self) -> Option<Fault> {
        self.fault
    }
    /// A page was shown: a later failure must not take the picture away.
    pub fn shown(&self) -> bool {
        !self.initial
    }
    pub fn terminal_fault(&self) -> Option<Fault> {
        // The host owns the initial GPU first-paint timeout and knows whether
        // a frame was delivered.
        self.fault
            .filter(|fault| !(self.initial && self.accelerated && matches!(fault, Fault::Timeout)))
    }
    pub fn fail(&mut self, reason: &'static str) {
        self.stop_with_fault(Fault::Failed(reason));
    }
    fn stop_with_fault(&mut self, fault: Fault) {
        self.fault.get_or_insert(fault);
        self.phase = Phase::Stopped;
    }
    pub fn stop(&mut self) {
        self.phase = Phase::Stopped;
    }
    pub fn navigate(&mut self, now: Duration) {
        if self.phase == Phase::Stopped {
            return;
        }
        self.main_loaded = false;
        self.loading = true;
        self.reset(now);
    }
    pub fn context_replaced(&mut self, now: Duration) {
        if self.phase == Phase::Stopped {
            return;
        }
        self.reset(now);
        self.maybe_loaded();
    }
    pub fn resize(&mut self, generation: u64, now: Duration, output_changed: bool) {
        if self.phase == Phase::Stopped {
            return;
        }
        self.generation = generation;
        if output_changed {
            self.resize_retry = Some(ResizeRetry {
                until: now + CEF_FIRST_PAINT_BUDGET,
                remaining: MAX_RESIZE_RETRIES,
            });
        }
        self.reset(now);
        self.maybe_loaded();
    }
    fn reset(&mut self, now: Duration) {
        let Some(revision) = self.revision.checked_add(1) else {
            self.fail("CEF readiness revision exhausted");
            return;
        };
        self.revision = revision;
        if !self.initial {
            self.deadline = now + CEF_FIRST_PAINT_BUDGET;
        }
        self.phase = Phase::Loading;
    }
    pub fn main_loaded(&mut self) {
        self.main_loaded = true;
        self.maybe_loaded();
    }
    pub fn loading(&mut self, loading: bool) {
        self.loading = loading;
        self.maybe_loaded();
    }
    fn maybe_loaded(&mut self) {
        if self.phase == Phase::Loading && self.main_loaded && !self.loading {
            self.phase = Phase::Need;
        }
    }
    pub fn request(&mut self, now: Duration, paint_floor: u64) -> Option<Request> {
        self.check_deadline(now);
        match self.phase {
            Phase::Need => {}
            Phase::Retry(at) if now >= at => {}
            _ => return None,
        }
        let request = Request {
            id: self.reserve_id()?,
            revision: self.revision,
            generation: self.generation,
            paint_floor,
        };
        self.phase = Phase::Waiting(request);
        Some(request)
    }
    /// The capture `id` showed another size than the view has: schedules another one
    /// after a recent change of the output, else the page fails.
    pub fn captured_other_size(&mut self, id: i32, now: Duration) {
        self.check_deadline(now);
        if self.expected(id).is_none() {
            return;
        }
        let at = now + RESIZE_RETRY_DELAY;
        let deadline = self.effective_deadline(now);
        match &mut self.resize_retry {
            Some(retry) if retry.remaining > 0 && at <= retry.until && at < deadline => {
                retry.remaining -= 1;
                self.phase = Phase::Retry(at);
            }
            _ => self.fail("CEF capture extent mismatch"),
        }
    }
    /// One allocator for document and activation requests; late IDs cannot alias.
    pub fn reserve_id(&mut self) -> Option<i32> {
        let id = self.next_id;
        let Some(next) = id.checked_add(1) else {
            self.fail("CEF capture request ID exhausted");
            return None;
        };
        self.next_id = next;
        Some(id)
    }
    pub fn expected(&self, id: i32) -> Option<Request> {
        match self.phase {
            Phase::Waiting(request) if request.id == id => Some(request),
            _ => None,
        }
    }
    pub fn waiting_for_draw(&self) -> bool {
        matches!(self.phase, Phase::WaitingDraw(_))
    }
    /// The capture `id` finished; the next Draw shows the document.
    pub fn captured(&mut self, id: i32) {
        if let Some(request) = self.expected(id) {
            self.phase = Phase::WaitingDraw(request);
        }
    }
    /// The Draw `sequence` is prepared for publication as the first of the document.
    pub fn draw_queued(&mut self, revision: u64, sequence: u64) -> bool {
        if let Phase::WaitingDraw(request) = self.phase
            && request.revision == revision
            && sequence > request.paint_floor
        {
            self.phase = Phase::Queued(request, sequence);
            true
        } else {
            false
        }
    }
    pub fn published(&mut self, sequence: u64) -> bool {
        if matches!(self.phase, Phase::Queued(_, queued) if sequence == queued) {
            self.initial = false;
            self.paused_since = None;
            self.phase = Phase::Ready;
            self.resize_retry = None;
            return true;
        }
        false
    }
    pub fn check_deadline(&mut self, now: Duration) {
        if self.paused_since.is_none()
            && !matches!(self.phase, Phase::Ready | Phase::Stopped)
            && now >= self.deadline
        {
            self.stop_with_fault(Fault::Timeout);
        }
    }
}

/// The DevTools request of capture `id`. Only the size of its image is read, so it is the
/// cheapest one to encode. A `clip` would be cheaper still, but it puts the page under
/// device emulation, which the frames around it would show.
pub(super) fn capture_message(id: i32) -> String {
    serde_json::json!({
        "id": id,
        "method": "Page.captureScreenshot",
        "params": {"format": "jpeg", "quality": 1, "fromSurface": true, "optimizeForSpeed": true},
    })
    .to_string()
}

/// The size of a finished capture.
///
/// # Errors
/// [`WebError::Limit`] for a result that holds no image.
pub(super) fn captured_extent(json: &[u8]) -> Result<[u32; 2], WebError> {
    let image = serde_json::from_slice::<serde_json::Value>(json)
        .ok()
        .and_then(|value| STANDARD.decode(value.get("data")?.as_str()?).ok())
        .ok_or(WebError::Limit("CEF capture result holds no image"))?;
    image::ImageReader::with_format(Cursor::new(image), image::ImageFormat::Jpeg)
        .into_dimensions()
        .map(|(width, height)| [width, height])
        .map_err(|_| WebError::Limit("invalid CEF capture image"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded(accelerated: bool) -> Readiness {
        let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, accelerated);
        state.navigate(Duration::ZERO);
        state.main_loaded();
        state.loading(false);
        state
    }

    fn tick(now: Duration) -> Tick {
        Tick {
            paused: false,
            activity_engaged: false,
            settings_delivered: true,
            now,
            paint_floor: 0,
        }
    }

    fn paused_tick(now: Duration) -> Tick {
        Tick {
            paused: true,
            activity_engaged: true,
            ..tick(now)
        }
    }

    #[test]
    fn a_page_is_ready_with_the_first_draw_after_its_one_capture() {
        for accelerated in [false, true] {
            let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, accelerated);
            state.main_loaded();
            assert!(state.request(Duration::ZERO, 4).is_none(), "still loading");
            state.loading(false);
            let capture = state.request(Duration::ZERO, 4).expect("capture");
            // A Draw delivered during the capture may still show the previous document.
            assert!(!state.draw_queued(capture.revision, 5));
            state.captured(capture.id);
            assert!(state.waiting_for_draw());
            assert!(!state.draw_queued(capture.revision, 4), "an old paint");
            assert!(state.draw_queued(capture.revision, 5));
            assert!(!state.ready(), "queued, not published");
            assert!(!state.published(4), "another publication");
            assert!(state.published(5));
            assert!(state.ready());
            assert!(
                state.request(Duration::ZERO, 5).is_none(),
                "no capture loop"
            );
        }
    }

    #[test]
    fn a_page_without_its_settings_is_not_captured() {
        let mut state = loaded(true);
        let waiting = Tick {
            settings_delivered: false,
            ..tick(Duration::ZERO)
        };
        assert!(state.tick(waiting).is_none());
        assert!(state.tick(tick(Duration::ZERO)).is_some());
    }

    #[test]
    fn the_first_page_expires_once_at_thirty_seconds_even_after_view_changes() {
        for accelerated in [false, true] {
            let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, accelerated);
            for seconds in 10..30 {
                state.check_deadline(Duration::from_secs(seconds));
                assert!(state.fault().is_none(), "{seconds}s, {accelerated}");
            }
            let before_deadline = Duration::from_secs(29);
            state.navigate(before_deadline);
            state.resize(2, before_deadline, true);
            state.defer_for_activity(before_deadline);
            state.check_deadline(Duration::from_secs(30));
            assert!(matches!(state.fault(), Some(Fault::Timeout)));
            assert_eq!(state.terminal_fault().is_none(), accelerated);
        }
    }

    #[test]
    fn a_confirmed_pause_shifts_the_startup_deadline() {
        for (accelerated, captured) in [(false, false), (false, true), (true, false), (true, true)]
        {
            let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, accelerated);
            state.main_loaded();
            state.loading(false);
            let paused_at = Duration::from_secs(1);
            let resumed_at = Duration::from_secs(40);
            assert!(state.tick(paused_tick(paused_at)).is_none());
            assert!(state.tick(paused_tick(resumed_at)).is_none());
            assert!(state.fault().is_none());
            let resumed = Tick {
                settings_delivered: captured,
                ..tick(resumed_at)
            };
            let request = state.tick(resumed);
            assert_eq!(request.is_some(), captured);
            if let Some(request) = request {
                state.captured(request.id);
            }
            let deadline = CEF_FIRST_PAINT_BUDGET + (resumed_at - paused_at);
            state.check_deadline(deadline - Duration::from_nanos(1));
            assert!(state.fault().is_none());
            state.check_deadline(deadline);
            assert!(matches!(state.fault(), Some(Fault::Timeout)));
            // The host owns this timeout on the DMA-BUF path.
            assert_eq!(state.terminal_fault().is_none(), accelerated);
        }
    }

    #[test]
    fn a_new_document_or_size_cancels_every_phase_and_stop_is_final() {
        for phase in 0..4 {
            let mut state = loaded(false);
            let old = state.request(Duration::ZERO, 0).unwrap();
            if phase >= 1 {
                state.captured(old.id);
            }
            if phase >= 2 {
                assert!(state.draw_queued(old.revision, 1));
            }
            if phase >= 3 {
                assert!(state.published(1));
            }
            let revision = state.revision();
            state.navigate(Duration::from_secs(1));
            assert!(state.revision() > revision);
            assert!(state.expected(old.id).is_none());
            state.captured(old.id);
            assert!(!state.waiting_for_draw(), "a late capture result");
            assert!(!state.draw_queued(old.revision, 2));
            assert!(!state.published(1));
            assert!(!state.ready());
            assert!(state.request(Duration::from_secs(1), 2).is_none());
            state.main_loaded();
            state.loading(false);
            let next = state.request(Duration::from_secs(1), 2).unwrap();
            state.resize(2, Duration::from_secs(2), false);
            assert!(state.expected(next.id).is_none());
            let resized = state.request(Duration::from_secs(2), 2).unwrap();
            assert_eq!(resized.generation, 2);
            assert_ne!(resized.id, next.id);
            state.stop();
            state.main_loaded();
            state.loading(false);
            state.resize(3, Duration::from_secs(3), false);
            assert!(state.request(Duration::from_secs(3), 2).is_none());
        }
    }

    #[test]
    fn a_fault_never_becomes_ready() {
        let mut late = loaded(false);
        let capture = late.request(Duration::ZERO, 0).unwrap();
        late.check_deadline(Duration::from_secs(31));
        late.captured(capture.id);
        assert!(!late.draw_queued(capture.revision, 1));
        assert!(matches!(late.fault(), Some(Fault::Timeout)));
        late.navigate(Duration::from_secs(32));
        late.main_loaded();
        late.loading(false);
        assert!(late.request(Duration::from_secs(32), 1).is_none());

        let mut failed = loaded(false);
        failed.fail("load failed");
        failed.navigate(Duration::ZERO);
        failed.main_loaded();
        failed.loading(false);
        assert!(failed.request(Duration::ZERO, 0).is_none());
        failed.check_deadline(Duration::from_secs(31));
        assert!(matches!(failed.fault(), Some(Fault::Failed("load failed"))));
    }

    #[test]
    fn a_capture_of_the_old_size_is_repeated_only_after_an_output_change_in_time() {
        let mut state = loaded(true);
        state.resize(2, Duration::ZERO, true);
        let mut at = Duration::ZERO;
        let mut old = state.request(at, 0).unwrap();
        for _ in 0..MAX_RESIZE_RETRIES {
            state.captured_other_size(old.id, at);
            assert!(state.request(at, 0).is_none(), "the browser needs a moment");
            at += RESIZE_RETRY_DELAY;
            let next = state.request(at, 0).unwrap();
            assert_ne!(next.id, old.id);
            old = next;
        }
        state.captured_other_size(old.id, at);
        assert!(matches!(state.fault(), Some(Fault::Failed(_))));

        let mut unchanged = loaded(true);
        let capture = unchanged.request(Duration::ZERO, 0).unwrap();
        unchanged.captured_other_size(capture.id + 1, Duration::ZERO);
        assert!(unchanged.fault().is_none(), "a late result");
        unchanged.captured_other_size(capture.id, Duration::ZERO);
        assert!(matches!(unchanged.fault(), Some(Fault::Failed(_))));
    }

    #[test]
    fn the_size_of_a_capture_comes_from_its_image() {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 1)
            .encode_image(&image::RgbImage::new(37, 21))
            .unwrap();
        let result = |data: &str| serde_json::json!({ "data": data }).to_string();
        let encoded = STANDARD.encode(&jpeg);
        assert_eq!(
            captured_extent(result(&encoded).as_bytes()).unwrap(),
            [37, 21]
        );
        for broken in [result("AAAA"), result("%"), "{}".into(), "no json".into()] {
            assert!(captured_extent(broken.as_bytes()).is_err(), "{broken}");
        }
    }
}
