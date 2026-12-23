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
    initial: bool,
    phase: Phase,
    fault: Option<&'static str>,
    /// Pictures of a document and size shown so far, and late answers to captures
    /// that a newer document or size had cancelled: a slow page is no silent one.
    drawn: u64,
    cancelled: Option<i32>,
    resize_retry: Option<ResizeRetry>,
}
impl Readiness {
    pub fn new(generation: u64) -> Self {
        Self {
            revision: 0,
            generation,
            next_id: 1,
            main_loaded: false,
            loading: true,
            initial: true,
            phase: Phase::Loading,
            fault: None,
            drawn: 0,
            cancelled: None,
            resize_retry: None,
        }
    }
    /// Asks for a capture when the page may be captured now.
    pub(super) fn tick(&mut self, tick: Tick) -> Option<Request> {
        if tick.settings_delivered && !tick.activity_engaged {
            self.request(tick.now, tick.paint_floor)
        } else {
            None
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
    /// Why the page can never be shown.
    pub fn fault(&self) -> Option<&'static str> {
        self.fault
    }
    /// A page was shown: a later failure must not take the picture away.
    pub fn shown(&self) -> bool {
        !self.initial
    }
    /// The answers so far while the page owes the picture of its document and size.
    pub fn owes(&self) -> Option<u64> {
        (!matches!(self.phase, Phase::Ready | Phase::Stopped)).then_some(self.drawn)
    }
    pub fn drawn(&self) -> u64 {
        self.drawn
    }
    pub fn fail(&mut self, reason: &'static str) {
        self.fault.get_or_insert(reason);
        self.phase = Phase::Stopped;
    }
    pub fn stop(&mut self) {
        self.phase = Phase::Stopped;
    }
    pub fn navigate(&mut self) {
        if self.phase == Phase::Stopped {
            return;
        }
        self.main_loaded = false;
        self.loading = true;
        self.reset();
    }
    pub fn context_replaced(&mut self) {
        if self.phase == Phase::Stopped {
            return;
        }
        self.reset();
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
        self.reset();
        self.maybe_loaded();
    }
    fn reset(&mut self) {
        let Some(revision) = self.revision.checked_add(1) else {
            self.fail("CEF readiness revision exhausted");
            return;
        };
        self.revision = revision;
        if let Phase::Waiting(request) = self.phase {
            self.cancelled = Some(request.id);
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
        if self.expected(id).is_none() {
            return;
        }
        let at = now + RESIZE_RETRY_DELAY;
        match &mut self.resize_retry {
            Some(retry) if retry.remaining > 0 && at <= retry.until => {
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
    /// A successful answer to a capture nobody waits for any more.
    pub fn captured_too_late(&mut self, id: i32) {
        if self.cancelled == Some(id) {
            self.cancelled = None;
            self.drawn += 1;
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
            self.drawn += 1;
            self.phase = Phase::Ready;
            self.resize_retry = None;
            return true;
        }
        false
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

    fn loaded() -> Readiness {
        let mut state = Readiness::new(1);
        state.navigate();
        state.main_loaded();
        state.loading(false);
        state
    }

    fn tick(now: Duration) -> Tick {
        Tick {
            activity_engaged: false,
            settings_delivered: true,
            now,
            paint_floor: 0,
        }
    }

    #[test]
    fn a_page_is_ready_with_the_first_draw_after_its_one_capture() {
        {
            let mut state = Readiness::new(1);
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
        let mut state = loaded();
        let waiting = Tick {
            settings_delivered: false,
            ..tick(Duration::ZERO)
        };
        assert!(state.tick(waiting).is_none());
        assert!(state.tick(tick(Duration::ZERO)).is_some());
    }

    #[test]
    fn a_picture_is_owed_until_it_is_published_and_a_late_capture_is_an_answer() {
        let mut state = loaded();
        assert_eq!(state.owes(), Some(0));
        let first = state.request(Duration::ZERO, 0).unwrap();
        state.captured_too_late(first.id);
        assert_eq!(state.owes(), Some(0), "it is still waited for");
        state.resize(2, Duration::ZERO, false);
        let second = state.request(Duration::ZERO, 0).unwrap();
        state.captured_too_late(first.id);
        state.captured_too_late(first.id);
        assert_eq!(state.owes(), Some(1));
        state.captured(second.id);
        assert!(state.draw_queued(second.revision, 1));
        assert_eq!(state.owes(), Some(1), "queued is not shown");
        assert!(state.published(1));
        assert_eq!((state.owes(), state.drawn()), (None, 2));
        state.context_replaced();
        assert_eq!(state.owes(), Some(2));
        state.fail("load failed");
        assert_eq!(state.owes(), None);
    }

    #[test]
    fn a_new_document_or_size_cancels_every_phase_and_stop_is_final() {
        for phase in 0..4 {
            let mut state = loaded();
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
            state.navigate();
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
        let mut failed = loaded();
        failed.fail("load failed");
        failed.navigate();
        failed.main_loaded();
        failed.loading(false);
        assert!(failed.request(Duration::ZERO, 0).is_none());
        failed.fail("another reason");
        assert_eq!(failed.fault(), Some("load failed"));
    }

    #[test]
    fn a_capture_of_the_old_size_is_repeated_only_after_an_output_change_in_time() {
        let mut state = loaded();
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
        assert!(state.fault().is_some());

        let mut unchanged = loaded();
        let capture = unchanged.request(Duration::ZERO, 0).unwrap();
        unchanged.captured_other_size(capture.id + 1, Duration::ZERO);
        assert!(unchanged.fault().is_none(), "a late result");
        unchanged.captured_other_size(capture.id, Duration::ZERO);
        assert!(unchanged.fault().is_some());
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
