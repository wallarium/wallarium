//! Startup-only TWO-capture prototype, not a presentation-success certificate.
//!
//! Chromium135 ForceRedraw discards PresentationFeedback failure. Request identity
//! and held-Draw ordering below cannot repair that upstream information loss.
use std::io::Cursor;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::ImageDecoder;

use crate::cef_ipc::{MAX_FRAME_BYTES, frame_bytes};
use crate::{CEF_FIRST_PAINT_BUDGET, WebError};

// Wayland output changes and CEF resize notifications reach Chromium asynchronously.
const RESIZE_RETRY_DELAY: Duration = Duration::from_millis(100);
const MAX_RESIZE_RETRIES: u8 = 2;
const PNG_EXTENT_MISMATCH: &str = "CEF screenshot PNG extent mismatch";
// PNG filter bytes, DEFLATE block overhead and metadata fit within this bound for
// a screenshot encoded by our pinned runtime. This is separate from decoded RGBA.
const MAX_PNG_BYTES: usize = MAX_FRAME_BYTES + MAX_FRAME_BYTES / 64 + 65536;
pub(super) const MAX_RESULT_BYTES: usize = MAX_PNG_BYTES.div_ceil(3) * 4 + 65536;

pub(super) fn now() -> Duration {
    Duration::from_nanos(crate::audio::monotonic_nanos())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Capture {
    Seed,
    Drain,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Request {
    pub id: i32,
    pub revision: u64,
    pub generation: u64,
    pub paint_floor: u64,
    pub capture: Capture,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Tick {
    pub paused: bool,
    pub activity_engaged: bool,
    pub properties_ready: bool,
    pub now: Duration,
    pub paint_floor: u64,
    pub free_buffers: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Loading,
    NeedSeed,
    Waiting(Request),
    Retry { capture: Capture, at: Duration },
    SeedQueued(u64),
    WaitingDraw(Request),
    CatchupQueued(Request, u64),
    NeedDrain,
    Ready,
    Stopped,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Fault {
    Timeout,
    ReadySequenceTimeout,
    Failed(&'static str),
}
impl Fault {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Timeout => "CEF startup capture deadline exceeded",
            Self::ReadySequenceTimeout => "CEF startup Ready sequence deadline exceeded",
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
    awaiting_startup_ready: bool,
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
            awaiting_startup_ready: false,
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
        if tick.properties_ready && !tick.activity_engaged {
            self.request(tick.now, tick.paint_floor, tick.free_buffers)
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
        if !self.initial
            && matches!(
                self.phase,
                Phase::Loading | Phase::NeedSeed | Phase::NeedDrain
            )
        {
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
    pub fn terminal_fault(&self) -> Option<Fault> {
        // The host owns the initial GPU first-paint timeout and knows whether
        // a frame was delivered. The Ready sequence has its own timeout.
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
            self.phase = Phase::NeedSeed;
        }
    }
    pub fn request(
        &mut self,
        now: Duration,
        paint_floor: u64,
        free_buffers: usize,
    ) -> Option<Request> {
        self.check_deadline(now);
        if free_buffers < 2 {
            return None;
        }
        let capture = match self.phase {
            Phase::NeedSeed => Capture::Seed,
            Phase::NeedDrain => Capture::Drain,
            Phase::Retry { capture, at } if now >= at => capture,
            _ => return None,
        };
        let id = self.reserve_id()?;
        let request = Request {
            id,
            revision: self.revision,
            generation: self.generation,
            paint_floor,
            capture,
        };
        self.phase = Phase::Waiting(request);
        Some(request)
    }
    /// Reports whether a decode error scheduled another capture for the same view.
    pub fn capture_decode_failed(&mut self, id: i32, error: WebError, now: Duration) -> bool {
        self.check_deadline(now);
        let Some(request) = self.expected(id) else {
            return false;
        };
        let reason = match error {
            WebError::Limit(reason) => reason,
            _ => "CEF startup decode failed",
        };
        let at = now + RESIZE_RETRY_DELAY;
        let deadline = self.effective_deadline(now);
        if reason == PNG_EXTENT_MISMATCH
            && let Some(retry) = &mut self.resize_retry
            && retry.remaining > 0
            && at <= retry.until
            && at < deadline
        {
            retry.remaining -= 1;
            self.phase = Phase::Retry {
                capture: request.capture,
                at,
            };
            return true;
        }
        self.fail(reason);
        false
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
    pub fn held_draw(&self) -> Option<Request> {
        match self.phase {
            Phase::Waiting(request) if request.capture == Capture::Drain => Some(request),
            Phase::WaitingDraw(request) | Phase::CatchupQueued(request, _) => Some(request),
            _ => None,
        }
    }
    pub fn waiting_for_draw(&self) -> bool {
        matches!(self.phase, Phase::WaitingDraw(_))
    }
    pub fn seed_queued(&mut self, id: i32, sequence: u64) {
        if self
            .expected(id)
            .is_some_and(|r| r.capture == Capture::Seed)
        {
            self.phase = Phase::SeedQueued(sequence);
        }
    }
    pub fn published(&mut self, sequence: u64, now: Duration) -> bool {
        if matches!(self.phase, Phase::SeedQueued(seed) if sequence == seed) {
            if self.initial && self.accelerated && !self.awaiting_startup_ready {
                // Give the host its full first-paint budget to select CPU for
                // the next launch, then give Drain and Draw time to finish.
                // During a pause the deadline clock is frozen at paused_since.
                let published_at = self.paused_since.unwrap_or(now);
                self.deadline = self
                    .deadline
                    .max(published_at)
                    .saturating_add(CEF_FIRST_PAINT_BUDGET);
                self.awaiting_startup_ready = true;
            }
            self.phase = Phase::NeedDrain;
        }
        if matches!(self.phase, Phase::CatchupQueued(_, catchup) if sequence == catchup) {
            self.initial = false;
            self.paused_since = None;
            self.awaiting_startup_ready = false;
            self.phase = Phase::Ready;
            self.resize_retry = None;
            return true;
        }
        false
    }
    pub fn drain_completed(&mut self, id: i32) {
        if let Some(request) = self.expected(id).filter(|r| r.capture == Capture::Drain) {
            self.phase = Phase::WaitingDraw(request);
        }
    }
    pub fn catchup_queued(&mut self, revision: u64, sequence: u64) -> bool {
        if let Phase::WaitingDraw(request) = self.phase
            && request.revision == revision
            && sequence > request.paint_floor
        {
            self.phase = Phase::CatchupQueued(request, sequence);
            true
        } else {
            false
        }
    }
    pub fn check_deadline(&mut self, now: Duration) {
        if self.paused_since.is_none()
            && !matches!(self.phase, Phase::Ready | Phase::Stopped)
            && now >= self.deadline
        {
            // An in-flight seed can satisfy the host's first-paint watchdog.
            let queued_startup_seed =
                self.initial && self.accelerated && matches!(self.phase, Phase::SeedQueued(_));
            let fault = if self.awaiting_startup_ready || queued_startup_seed {
                Fault::ReadySequenceTimeout
            } else {
                Fault::Timeout
            };
            self.stop_with_fault(fault);
        }
    }
}

/// Decodes only a bounded, exact-extent opaque screenshot. No color is a readiness
/// heuristic: legitimate all-black pixels are accepted. Unexpected transparency
/// fails the existing opaque BGRA profile rather than changing alpha semantics.
pub(super) fn decode_result(
    json: &[u8],
    extent: [u32; 2],
    out: &mut Vec<u8>,
) -> Result<(), WebError> {
    let length = frame_bytes(extent[0], extent[1])?;
    if json.len() > MAX_RESULT_BYTES {
        return Err(WebError::Limit("CEF screenshot JSON budget"));
    }
    let value: serde_json::Value =
        serde_json::from_slice(json).map_err(|_| WebError::Limit("invalid CEF screenshot JSON"))?;
    let data = value
        .get("data")
        .and_then(serde_json::Value::as_str)
        .ok_or(WebError::Limit("CEF screenshot has no PNG data"))?;
    if data.len() > MAX_PNG_BYTES.div_ceil(3) * 4 {
        return Err(WebError::Limit("CEF screenshot base64 budget"));
    }
    let png = STANDARD
        .decode(data)
        .map_err(|_| WebError::Limit("invalid CEF screenshot base64"))?;
    if png.len() > MAX_PNG_BYTES
        || png.len() < 33
        || &png[..8] != b"\x89PNG\r\n\x1a\n"
        || png[8..12] != 13u32.to_be_bytes()
        || &png[12..16] != b"IHDR"
    {
        return Err(WebError::Limit("invalid or excessive CEF screenshot PNG"));
    }
    let actual = [16, 20].map(|i| u32::from_be_bytes([png[i], png[i + 1], png[i + 2], png[i + 3]]));
    if actual != extent {
        frame_bytes(actual[0], actual[1])?;
        return Err(WebError::Limit(PNG_EXTENT_MISMATCH));
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(extent[0]);
    limits.max_image_height = Some(extent[1]);
    limits.max_alloc = Some(MAX_FRAME_BYTES as u64);
    let decoder = image::codecs::png::PngDecoder::with_limits(Cursor::new(png), limits)
        .map_err(|_| WebError::Limit("invalid or excessive CEF screenshot PNG"))?;
    if decoder.dimensions() != (extent[0], extent[1]) {
        return Err(WebError::Limit("CEF screenshot decoded extent mismatch"));
    }
    let channels = match decoder.color_type() {
        image::ColorType::Rgba8 => 4,
        image::ColorType::Rgb8 => 3,
        _ => return Err(WebError::Limit("CEF screenshot unsupported PNG color type")),
    };
    let decoded = length / 4 * channels;
    if decoder.total_bytes() != decoded as u64 {
        return Err(WebError::Limit("CEF screenshot decoded byte mismatch"));
    }
    out.resize(length, 0);
    decoder
        .read_image(&mut out[..decoded])
        .map_err(|_| WebError::Limit("truncated CEF screenshot PNG"))?;
    if channels == 3 {
        for pixel in (0..length / 4).rev() {
            let rgb = [out[pixel * 3], out[pixel * 3 + 1], out[pixel * 3 + 2]];
            out[pixel * 4..pixel * 4 + 4].copy_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
        }
    } else {
        for pixel in out.as_chunks_mut::<4>().0 {
            if pixel[3] != 255 {
                return Err(WebError::Limit(
                    "CEF screenshot is unexpectedly transparent",
                ));
            }
            pixel.swap(0, 2);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn loaded() -> Readiness {
        let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, false);
        state.navigate(Duration::ZERO);
        state.main_loaded();
        state.loading(false);
        state
    }

    fn accelerated_startup_with_seed(published_at: Duration) -> Readiness {
        let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, true);
        state.main_loaded();
        state.loading(false);
        let seed = state.request(Duration::ZERO, 0, 3).expect("startup seed");
        state.seed_queued(seed.id, 1);
        assert!(!state.published(1, published_at));
        state
    }

    fn capture_tick(now: Duration) -> Tick {
        Tick {
            paused: false,
            activity_engaged: false,
            properties_ready: true,
            now,
            paint_floor: 0,
            free_buffers: 3,
        }
    }

    fn paused_tick(now: Duration) -> Tick {
        Tick {
            paused: true,
            activity_engaged: true,
            ..capture_tick(now)
        }
    }

    #[test]
    fn subframes_finish_before_capture_and_two_only_after_seed_sent() {
        let mut s = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, false);
        s.main_loaded();
        assert!(s.request(Duration::ZERO, 0, 3).is_none());
        s.loading(false);
        let p = s.request(Duration::ZERO, 0, 3).expect("seed request");
        s.seed_queued(p.id, 1);
        assert!(s.request(Duration::ZERO, 1, 3).is_none());
        s.published(2, Duration::ZERO);
        assert!(
            s.request(Duration::ZERO, 1, 3).is_none(),
            "unrelated publication is not P"
        );
        s.published(1, Duration::ZERO);
        assert!(
            s.request(Duration::ZERO, 1, 1).is_none(),
            "held Draw and PNG validation need two reusable buffers"
        );
        let q = s.request(Duration::ZERO, 1, 3).expect("drain request");
        assert!(!s.catchup_queued(q.revision, 2));
        s.drain_completed(q.id);
        assert!(
            !s.catchup_queued(q.revision, 1),
            "old paint is not progress"
        );
        assert!(s.catchup_queued(q.revision, 2));
        assert!(
            !s.ready(),
            "do not unlock cached Invalidate before catch-up is sent"
        );
        assert!(s.published(2, Duration::ZERO));
        assert!(s.ready());
        assert!(
            s.request(Duration::ZERO, 2, 3).is_none(),
            "no screenshot loop"
        );
    }
    #[test]
    fn initial_capture_expires_once_at_thirty_seconds_even_after_view_changes() {
        for accelerated in [false, true] {
            let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, accelerated);
            for seconds in 10..30 {
                state.check_deadline(Duration::from_secs(seconds));
                assert!(
                    state.fault().is_none(),
                    "{seconds}s, accelerated={accelerated}"
                );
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
    fn startup_seed_can_be_published_after_a_confirmed_pause() {
        for accelerated in [false, true] {
            let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, accelerated);
            state.observe_pause(true, Duration::from_secs(1));
            let resumed_at = Duration::from_secs(40);
            state.check_deadline(resumed_at);
            assert!(state.fault().is_none(), "accelerated={accelerated}");
            state.observe_pause(false, resumed_at);

            state.main_loaded();
            state.loading(false);
            let seed = state
                .request(resumed_at, 0, 3)
                .expect("startup seed after resume");
            assert_eq!(seed.capture, Capture::Seed);
            state.seed_queued(seed.id, 1);
            assert!(!state.published(1, resumed_at));
            let drain = state.request(resumed_at, 1, 3).expect("drain after seed");
            assert_eq!(drain.capture, Capture::Drain);
            state.drain_completed(drain.id);

            let deadline = Duration::from_secs(69);
            state.check_deadline(deadline - Duration::from_millis(1));
            assert!(state.fault().is_none(), "accelerated={accelerated}");
            state.check_deadline(deadline);
            if accelerated {
                assert!(state.fault().is_none());
                assert!(state.catchup_queued(drain.revision, 2));
                assert!(state.published(2, deadline));
            } else {
                assert!(matches!(state.fault(), Some(Fault::Timeout)));
            }
        }
    }

    #[test]
    fn resumed_startup_without_a_seed_expires_at_the_shifted_deadline() {
        for accelerated in [false, true] {
            let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, accelerated);
            state.observe_pause(true, Duration::from_secs(1));
            let resumed_at = Duration::from_secs(40);
            state.check_deadline(resumed_at);
            assert!(state.fault().is_none(), "accelerated={accelerated}");
            state.observe_pause(false, resumed_at);

            let deadline = Duration::from_secs(69);
            state.check_deadline(deadline - Duration::from_millis(1));
            assert!(state.fault().is_none(), "accelerated={accelerated}");
            state.check_deadline(deadline);
            assert!(matches!(state.fault(), Some(Fault::Timeout)));
            assert_eq!(state.terminal_fault().is_none(), accelerated);
        }
    }

    #[test]
    fn startup_tick_waits_through_a_confirmed_pause_and_reaches_ready_after_resume() {
        for accelerated in [false, true] {
            let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, accelerated);
            state.main_loaded();
            state.loading(false);
            let paused_at = Duration::from_secs(1);
            let resumed_at = paused_at + Duration::from_secs(39);
            assert!(state.tick(paused_tick(paused_at)).is_none());
            assert!(state.tick(paused_tick(resumed_at)).is_none());
            assert!(state.fault().is_none(), "accelerated={accelerated}");

            let mut resumed = capture_tick(resumed_at);
            let seed = state.tick(resumed).expect("seed request after resume");
            assert_eq!(seed.capture, Capture::Seed);
            state.seed_queued(seed.id, 1);
            assert!(!state.published(1, resumed_at));
            resumed.paint_floor = 1;
            let drain = state
                .tick(resumed)
                .expect("drain request after seed publication");
            assert_eq!(drain.capture, Capture::Drain);
            assert_eq!(drain.revision, seed.revision);
            assert_eq!(drain.generation, seed.generation);
            state.drain_completed(drain.id);
            assert!(state.catchup_queued(drain.revision, 2));
            assert!(state.published(2, resumed_at));
            assert!(state.ready());
        }
    }

    #[test]
    fn startup_tick_expires_without_a_seed_at_the_resumed_deadline() {
        for accelerated in [false, true] {
            let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, accelerated);
            state.main_loaded();
            state.loading(false);
            let paused_at = Duration::from_secs(1);
            let resumed_at = paused_at + Duration::from_secs(39);
            assert!(state.tick(paused_tick(paused_at)).is_none());
            assert!(state.tick(paused_tick(resumed_at)).is_none());
            assert!(state.fault().is_none(), "accelerated={accelerated}");

            let mut resumed = capture_tick(resumed_at);
            resumed.properties_ready = false;
            assert!(state.tick(resumed).is_none());
            let deadline = CEF_FIRST_PAINT_BUDGET + (resumed_at - paused_at);
            resumed.now = deadline - Duration::from_nanos(1);
            assert!(state.tick(resumed).is_none());
            assert!(state.fault().is_none(), "accelerated={accelerated}");
            resumed.now = deadline;
            assert!(state.tick(resumed).is_none());
            assert!(matches!(state.fault(), Some(Fault::Timeout)));
            assert_eq!(state.terminal_fault().is_none(), accelerated);
        }
    }

    #[test]
    fn startup_decode_retry_uses_the_effective_deadline_while_paused() {
        for accelerated in [false, true] {
            let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, accelerated);
            state.main_loaded();
            state.loading(false);
            let resized_at = Duration::from_secs(20);
            state.resize(2, resized_at, true);
            let seed = state.request(resized_at, 0, 3).expect("seed after resize");
            state.observe_pause(true, Duration::from_secs(21));

            let decoded_at = Duration::from_secs(40);
            assert!(state.capture_decode_failed(
                seed.id,
                WebError::Limit(PNG_EXTENT_MISMATCH),
                decoded_at
            ));
            assert!(state.fault().is_none(), "accelerated={accelerated}");
            state.observe_pause(false, decoded_at);
            let retry = state
                .request(decoded_at + RESIZE_RETRY_DELAY, 0, 3)
                .expect("seed retry after resume");
            assert_eq!(retry.capture, Capture::Seed);
            assert_ne!(retry.id, seed.id);
        }
    }

    #[test]
    fn accelerated_cpu_seed_can_be_followed_by_a_late_ready_frame() {
        let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, true);
        state.main_loaded();
        state.loading(false);
        let at = Duration::from_secs(29);
        let seed = state.request(at, 0, 3).unwrap();
        state.seed_queued(seed.id, 1);
        assert!(!state.published(1, at));
        let drain = state.request(at, 1, 3).unwrap();
        state.drain_completed(drain.id);

        let ready_at = Duration::from_secs(31);
        state.check_deadline(ready_at);
        assert!(state.fault().is_none());
        assert!(state.catchup_queued(drain.revision, 2));
        assert!(state.published(2, ready_at));
    }

    #[test]
    fn accelerated_startup_expires_with_a_terminal_fault_while_the_seed_is_queued() {
        let mut state = Readiness::new(1, CEF_FIRST_PAINT_BUDGET, true);
        state.main_loaded();
        state.loading(false);
        let seed = state.request(Duration::ZERO, 0, 3).expect("startup seed");
        state.seed_queued(seed.id, 1);

        state.check_deadline(CEF_FIRST_PAINT_BUDGET);
        assert!(!state.published(1, CEF_FIRST_PAINT_BUDGET + Duration::from_millis(1)));
        assert!(matches!(
            state.terminal_fault(),
            Some(Fault::ReadySequenceTimeout)
        ));
        assert!(!state.ready());
    }

    #[test]
    fn accelerated_startup_expires_while_waiting_for_the_drain_result() {
        let published_at = Duration::from_secs(2);
        let mut state = accelerated_startup_with_seed(published_at);
        let drain = state.request(published_at, 1, 3).expect("drain request");
        assert_eq!(drain.capture, Capture::Drain);

        let deadline = CEF_FIRST_PAINT_BUDGET * 2;
        state.check_deadline(deadline - Duration::from_nanos(1));
        assert!(state.fault().is_none());
        assert_eq!(state.expected(drain.id), Some(drain));
        state.check_deadline(deadline);
        assert_eq!(
            state.terminal_fault().map(Fault::reason),
            Some("CEF startup Ready sequence deadline exceeded")
        );
        assert!(state.expected(drain.id).is_none());
    }

    #[test]
    fn accelerated_startup_expires_while_waiting_for_the_draw() {
        // The frame sender can finish a queued seed after the tick's deadline check.
        let published_at = CEF_FIRST_PAINT_BUDGET + Duration::from_millis(1);
        let mut state = accelerated_startup_with_seed(published_at);
        let drain = state.request(published_at, 1, 3).expect("drain request");
        state.drain_completed(drain.id);

        let deadline = published_at + CEF_FIRST_PAINT_BUDGET;
        state.check_deadline(deadline - Duration::from_nanos(1));
        assert!(state.fault().is_none());
        assert!(state.waiting_for_draw());
        state.check_deadline(deadline);
        assert!(matches!(
            state.terminal_fault(),
            Some(Fault::ReadySequenceTimeout)
        ));
        assert!(!state.catchup_queued(drain.revision, 2));
    }

    #[test]
    fn accelerated_startup_tick_shifts_the_ready_deadline_after_seed_publication() {
        let mut state = accelerated_startup_with_seed(Duration::from_secs(2));
        let unpaused_deadline = CEF_FIRST_PAINT_BUDGET * 2;
        let paused_at = CEF_FIRST_PAINT_BUDGET + Duration::from_secs(1);
        let resumed_at = paused_at + Duration::from_secs(39);
        assert!(state.tick(paused_tick(paused_at)).is_none());
        assert!(state.tick(paused_tick(resumed_at)).is_none());
        assert!(state.fault().is_none());

        let mut resumed = capture_tick(resumed_at);
        resumed.paint_floor = 1;
        let drain = state.tick(resumed).expect("drain request after resume");
        assert_eq!(drain.capture, Capture::Drain);
        let deadline = unpaused_deadline + (resumed_at - paused_at);
        resumed.now = deadline - Duration::from_nanos(1);
        assert!(state.tick(resumed).is_none());
        assert!(state.fault().is_none());
        resumed.now = deadline;
        assert!(state.tick(resumed).is_none());
        assert!(matches!(
            state.terminal_fault(),
            Some(Fault::ReadySequenceTimeout)
        ));
    }

    #[test]
    fn completed_drain_without_a_draw_waits_within_the_original_budget() {
        for draw_arrives in [true, false] {
            let mut state = loaded();
            let seed = state.request(Duration::ZERO, 0, 3).unwrap();
            state.seed_queued(seed.id, 1);
            state.published(1, Duration::ZERO);
            let before_deadline = CEF_FIRST_PAINT_BUDGET - Duration::from_millis(1);
            let drain = state.request(before_deadline, 1, 3).unwrap();
            state.drain_completed(drain.id);
            assert!(state.waiting_for_draw());
            assert_eq!(state.held_draw(), Some(drain));
            assert!(!state.ready());
            assert!(state.request(before_deadline, 1, 3).is_none());
            assert!(state.fault().is_none());

            if draw_arrives {
                assert!(state.catchup_queued(drain.revision, 2));
                assert!(!state.ready());
                assert!(state.published(2, before_deadline));
                assert!(state.ready());
            } else {
                state.check_deadline(CEF_FIRST_PAINT_BUDGET + Duration::from_millis(1));
                assert!(matches!(state.fault(), Some(Fault::Timeout)));
                assert!(!state.catchup_queued(drain.revision, 2));
                assert!(!state.published(2, CEF_FIRST_PAINT_BUDGET + Duration::from_millis(1)));
            }
        }
    }
    #[test]
    fn navigation_same_extent_resize_cancel_late_ids() {
        let mut s = loaded();
        let old = s.request(Duration::ZERO, 0, 3).expect("old request");
        s.navigate(Duration::from_secs(1));
        assert!(s.expected(old.id).is_none());
        s.main_loaded();
        s.loading(false);
        let next = s
            .request(Duration::from_secs(1), 0, 3)
            .expect("new request");
        s.resize(2, Duration::from_secs(2), false);
        assert!(s.expected(next.id).is_none());
        let resized = s
            .request(Duration::from_secs(2), 0, 3)
            .expect("resize request");
        assert_eq!(resized.generation, 2);
        assert_ne!(resized.revision, next.revision);
        s.stop();
        assert!(s.expected(resized.id).is_none());
        assert!(!s.ready());
    }
    #[test]
    fn timeout_never_becomes_ready() {
        let mut s = loaded();
        let p = s.request(Duration::ZERO, 0, 3).expect("seed");
        s.check_deadline(Duration::from_secs(31));
        s.seed_queued(p.id, 1);
        assert!(!s.ready());
        assert!(matches!(s.fault(), Some(Fault::Timeout)));
        s.navigate(Duration::from_secs(32));
        s.resize(2, Duration::from_secs(32), false);
        s.main_loaded();
        s.loading(false);
        assert!(s.request(Duration::from_secs(32), 10, 3).is_none());
        let mut stopped = loaded();
        stopped.stop();
        stopped.resize(3, Duration::ZERO, false);
        stopped.navigate(Duration::ZERO);
        stopped.main_loaded();
        stopped.loading(false);
        assert!(stopped.request(Duration::ZERO, 0, 3).is_none());
        let mut failed = loaded();
        failed.fail("load failed");
        failed.navigate(Duration::ZERO);
        failed.resize(4, Duration::ZERO, false);
        failed.main_loaded();
        failed.loading(false);
        assert!(failed.request(Duration::ZERO, 0, 3).is_none());
        failed.check_deadline(Duration::from_secs(31));
        assert!(matches!(failed.fault(), Some(Fault::Failed("load failed"))));
        let mut late = loaded();
        let p = late.request(Duration::ZERO, 0, 3).expect("P");
        late.seed_queued(p.id, 1);
        late.published(1, Duration::ZERO);
        let q = late.request(Duration::ZERO, 1, 3).expect("Q");
        late.check_deadline(Duration::from_secs(31));
        late.drain_completed(q.id);
        assert!(!late.catchup_queued(q.revision, 2));
        assert!(!late.published(2, Duration::from_secs(31)));
    }
    #[test]
    fn every_capture_phase_cancels_pending_identity_and_stays_terminal_after_stop() {
        for phase in 0..7 {
            let mut state = loaded();
            let p = state.request(Duration::ZERO, 0, 3).unwrap();
            let mut last_id = p.id;
            if phase >= 1 {
                state.seed_queued(p.id, 1);
            }
            if phase >= 2 {
                state.published(1, Duration::ZERO);
            }
            if phase >= 3 {
                let q = state.request(Duration::ZERO, 1, 3).unwrap();
                last_id = q.id;
                if phase >= 4 {
                    state.drain_completed(q.id);
                }
                if phase >= 5 {
                    assert!(state.catchup_queued(q.revision, 2));
                }
                if phase >= 6 {
                    assert!(state.published(2, Duration::ZERO));
                }
            }
            let old_revision = state.revision();
            state.navigate(Duration::from_secs(1));
            assert!(state.revision() > old_revision);
            assert!(state.expected(last_id).is_none());
            assert!(!state.published(1, Duration::from_secs(1)));
            assert!(!state.ready());
            assert!(state.request(Duration::from_secs(1), 2, 3).is_none());
            state.main_loaded();
            state.loading(false);
            let replacement = state.request(Duration::from_secs(1), 2, 3).unwrap();
            state.resize(2, Duration::from_secs(2), false);
            assert!(state.expected(replacement.id).is_none());
            let resized = state.request(Duration::from_secs(2), 2, 3).unwrap();
            assert_eq!(resized.generation, 2);
            state.resize(3, Duration::from_secs(3), false);
            assert!(state.expected(resized.id).is_none());
            state.stop();
            state.main_loaded();
            state.loading(false);
            assert!(state.request(Duration::from_secs(3), 2, 3).is_none());
        }
    }
    fn png_result(rgba: &[u8], extent: [u32; 2]) -> Vec<u8> {
        use image::ImageEncoder;
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(rgba, extent[0], extent[1], image::ExtendedColorType::Rgba8)
            .expect("encode fixture");
        serde_json::to_vec(&serde_json::json!({"data":STANDARD.encode(png)})).expect("JSON")
    }
    #[test]
    fn resized_capture_retries_the_old_png_extent_with_fresh_ids() {
        let mut state = loaded();
        let resized_at = Duration::from_secs(1);
        state.resize(2, resized_at, true);
        let seed = state.request(resized_at, 0, 3).unwrap();
        let old_png = png_result(&[0, 0, 0, 255], [1, 1]);
        let new_png = png_result(&[0, 0, 0, 255, 1, 2, 3, 255], [2, 1]);
        let mut pixels = Vec::new();
        let extent = [2, 1];
        let wrong_extent = decode_result(&old_png, extent, &mut pixels).unwrap_err();
        assert!(state.capture_decode_failed(seed.id, wrong_extent, resized_at));
        assert!(state.expected(seed.id).is_none());
        assert!(state.request(resized_at, 0, 3).is_none());

        let retry_at = resized_at + RESIZE_RETRY_DELAY;
        let retry = state.request(retry_at, 0, 3).unwrap();
        assert_eq!(retry.capture, Capture::Seed);
        assert_eq!(retry.generation, 2);
        assert_eq!(retry.revision, seed.revision);
        assert_ne!(retry.id, seed.id);
        decode_result(&new_png, extent, &mut pixels).unwrap();
        assert_eq!(pixels, [0, 0, 0, 255, 3, 2, 1, 255]);
        state.seed_queued(retry.id, 1);
        state.published(1, retry_at);

        let drain = state.request(retry_at, 1, 3).unwrap();
        let wrong_extent = decode_result(&old_png, extent, &mut pixels).unwrap_err();
        assert!(state.capture_decode_failed(drain.id, wrong_extent, retry_at));
        let retry_at = retry_at + RESIZE_RETRY_DELAY;
        let retry = state.request(retry_at, 2, 3).unwrap();
        assert_eq!(retry.capture, Capture::Drain);
        assert_eq!(retry.generation, 2);
        assert_ne!(retry.id, drain.id);
        assert_eq!(retry.paint_floor, 2);
        let wrong_extent = decode_result(&old_png, extent, &mut pixels).unwrap_err();
        assert!(!state.capture_decode_failed(retry.id, wrong_extent, retry_at));
        assert!(matches!(
            state.fault(),
            Some(Fault::Failed(PNG_EXTENT_MISMATCH))
        ));
    }

    #[test]
    fn capture_retry_requires_a_recent_output_resize_and_time_left() {
        let resized_at = Duration::from_secs(1);
        for (output_changed, since_resize, error) in [
            (false, Duration::ZERO, PNG_EXTENT_MISMATCH),
            (
                true,
                CEF_FIRST_PAINT_BUDGET - resized_at - RESIZE_RETRY_DELAY / 2,
                PNG_EXTENT_MISMATCH,
            ),
            (true, Duration::ZERO, "invalid CEF screenshot JSON"),
        ] {
            let mut state = loaded();
            state.resize(2, resized_at, output_changed);
            let now = resized_at + since_resize;
            let request = state.request(now, 0, 3).unwrap();
            assert!(!state.capture_decode_failed(request.id, WebError::Limit(error), now));
            assert!(matches!(state.fault(), Some(Fault::Failed(reason)) if reason == error));
        }
    }

    #[test]
    fn exact_bgra_including_legitimate_black_and_transparency_rejection() {
        let json = png_result(&[17, 31, 71, 255, 0, 0, 0, 255], [2, 1]);
        let mut out = Vec::new();
        decode_result(&json, [2, 1], &mut out).expect("opaque screenshot");
        assert_eq!(out, [71, 31, 17, 255, 0, 0, 0, 255]);
        assert!(decode_result(&json, [1, 2], &mut out).is_err());
        assert!(decode_result(&png_result(&[17, 31, 71, 128], [1, 1]), [1, 1], &mut out).is_err());
    }
    #[test]
    fn malformed_missing_base64_and_truncated_png_fail() {
        let mut out = Vec::new();
        for json in [
            b"{".as_slice(),
            b"{}",
            b"{\"data\":\"!\"}",
            b"{\"data\":\"AAAA\"}",
        ] {
            assert!(decode_result(json, [1, 1], &mut out).is_err());
        }
        let json = png_result(&[0, 0, 0, 255], [1, 1]);
        let mut value: serde_json::Value = serde_json::from_slice(&json).expect("fixture");
        let mut bytes = STANDARD
            .decode(value["data"].as_str().expect("data"))
            .expect("base64");
        bytes.truncate(35);
        value["data"] = STANDARD.encode(bytes).into();
        assert!(
            decode_result(&serde_json::to_vec(&value).expect("JSON"), [1, 1], &mut out).is_err()
        );
    }
    #[test]
    fn compressed_ancillary_is_bounded_without_rejecting_legitimate_profiles() {
        let json = png_result(&[0, 0, 0, 255], [1, 1]);
        let value: serde_json::Value = serde_json::from_slice(&json).expect("fixture");
        let mut png = STANDARD
            .decode(value["data"].as_str().expect("data"))
            .expect("base64");
        // First-party generated zlib-compressed1024-byte profile payload: exact
        // chunk length/CRC, tiny encoded size. This checks PNG payload retention,
        // not semantic validity of an ICC color transform.
        let profile = [
            0, 0, 0, 34, 105, 67, 67, 80, 102, 105, 120, 116, 117, 114, 101, 45, 112, 114, 111,
            102, 105, 108, 101, 0, 0, 120, 156, 99, 96, 24, 5, 163, 96, 20, 140, 84, 0, 0, 4, 0, 0,
            1, 70, 173, 131, 45,
        ];
        png.splice(33..33, profile);
        let json =
            serde_json::to_vec(&serde_json::json!({"data": STANDARD.encode(&png)})).expect("JSON");
        let mut pixels = Vec::new();
        decode_result(&json, [1, 1], &mut pixels).expect("bounded ancillary profile payload");
        assert_eq!(pixels, [0, 0, 0, 255]);
        let mut generous = image::Limits::default();
        generous.max_alloc = Some(4096);
        let mut decoder = image::codecs::png::PngDecoder::with_limits(Cursor::new(&png), generous)
            .expect("generous bounded header parsing");
        assert_eq!(
            decoder.icc_profile().expect("profile payload"),
            Some(vec![0; 1024])
        );
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(64);
        let mut decoder = image::codecs::png::PngDecoder::with_limits(Cursor::new(png), limits)
            .expect("png0.18 deliberately discards over-budget optional ICC payload");
        assert_eq!(
            decoder.icc_profile().expect("bounded profile lookup"),
            None,
            "profile payload cannot be retained beyond the header parsing budget"
        );
        let mut decoded = [0; 4];
        decoder
            .read_image(&mut decoded)
            .expect("pixels still decode within budget");
        assert_eq!(decoded, [0, 0, 0, 255]);
        let oversized = vec![b' '; MAX_RESULT_BYTES + 1];
        assert!(matches!(
            decode_result(&oversized, [1, 1], &mut Vec::new()),
            Err(WebError::Limit("CEF screenshot JSON budget"))
        ));
    }
}
