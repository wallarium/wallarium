//! Surface-local input identities, bounded delivery and cancellation.

use crate::SurfaceSize;

/// Host-selected hit-testing policy; wallpapers cannot enable it themselves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PointerPolicy {
    /// Empty native input region; no seat or pointer objects are bound.
    #[default]
    Passthrough,
    /// Pointer input only over this client's exposed native surface.
    SurfaceLocal,
}

/// Stable native target generation and its current geometry revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceInputIdentity {
    /// Nonzero process-unique target generation, never reused across runs.
    pub generation: u64,
    /// Nonzero checked revision, changed for every actual SurfaceSize change.
    pub geometry_revision: u64,
}

/// Geometry captured at native receipt, before any consumer attaches its identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceInputGeometry {
    /// Native identity associated with these dimensions.
    pub identity: SurfaceInputIdentity,
    /// Logical bounds and their physical rendering dimensions.
    pub size: SurfaceSize,
}

/// Concrete input delivered on the existing platform event-loop thread.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SurfaceInputEvent {
    /// Initial geometry or a real dimension/scale change, before pointer delivery.
    Geometry(SurfaceInputGeometry),
    /// One selected seat's pointer event.
    Pointer(SurfacePointerEvent),
}

/// One event with immutable receipt geometry and a physical left-button snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SurfacePointerEvent {
    /// Identity and logical bounds captured at native receipt.
    pub geometry: SurfaceInputGeometry,
    /// Nonzero checked monotonic ordinal; skipped values may have been coalesced.
    pub ordinal: u64,
    /// Observed native left-button state, independent of consumer cancellation.
    pub left_pressed: bool,
    /// Native transition or explicit invalidation.
    pub kind: SurfacePointerKind,
}

/// Fractional top-left/Y-down logical coordinates; no DPR or output transform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SurfacePointerKind {
    /// Pointer focus or valid hover restored. This never arms a cancelled click.
    Enter { position: [f64; 2] },
    /// In-bounds motion; only adjacent matching Moves may be coalesced.
    Move { position: [f64; 2] },
    /// Fresh native left press at the last native position.
    LeftDown { position: [f64; 2] },
    /// Release for an interaction whose Down was actually admitted.
    LeftUp { position: [f64; 2] },
    /// Native focus left; consumers clear sample validity and pressed state.
    Leave,
    /// Invalidation; consumers clear sample validity and pressed state.
    Cancel { reason: PointerCancelReason },
}

/// Explicit cause of interaction invalidation; no synthetic successful click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerCancelReason {
    OutOfBounds,
    GeometryChanged,
    SurfaceLost,
    SeatLost,
    QueueOverflow,
    InvalidPosition,
}

use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU64, Ordering},
};

const QUEUE_LIMIT: usize = 32;
static LAST_GENERATION: AtomicU64 = AtomicU64::new(0);

// The counter identifies actual native targets across all runs in this process.
// Relaxed ordering suffices: uniqueness, not publication of memory, is required.
fn allocate_generation(counter: &AtomicU64) -> Result<u64, &'static str> {
    counter
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
            last.checked_add(1)
        })
        .map(|last| last + 1)
        .map_err(|_| "surface input generation exhausted")
}

/// SCTK batches raw events until wl_pointer.frame on pointer version >=5.
/// This receipt fence rejects any batch spanning a target/geometry change.
#[derive(Default)]
pub(crate) struct PointerReceiptFence {
    first: Option<Option<SurfaceInputGeometry>>,
    mixed: bool,
    physical_left: bool,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PointerBatch {
    #[default]
    Empty,
    Consistent(SurfaceInputGeometry),
    Rejected,
}
impl PointerReceiptFence {
    pub(crate) fn record(&mut self, geometry: Option<SurfaceInputGeometry>, button: Option<bool>) {
        if let Some(pressed) = button {
            self.physical_left = pressed;
        }
        match self.first {
            None => self.first = Some(geometry),
            Some(first) if first != geometry => self.mixed = true,
            _ => {}
        }
    }
    pub(crate) fn physical_left(&self) -> bool {
        self.physical_left
    }
    pub(crate) fn finish(&mut self, current: Option<SurfaceInputGeometry>) -> PointerBatch {
        let first = self.first.take();
        let mixed = std::mem::take(&mut self.mixed);
        match first {
            None => PointerBatch::Empty,
            Some(Some(geometry)) if !mixed && Some(geometry) == current => {
                PointerBatch::Consistent(geometry)
            }
            _ => PointerBatch::Rejected,
        }
    }
}

/// One selected native stream and one bounded queue, owned by the event loop.
pub(crate) struct SurfaceInputState {
    policy: PointerPolicy,
    generation: Option<u64>,
    geometry: Option<SurfaceInputGeometry>,
    delivered_geometry: Option<SurfaceInputGeometry>,
    selected_seat: Option<u32>,
    ordinal: u64,
    queue: VecDeque<SurfaceInputEvent>,
    native_focus: bool,
    position: Option<[f64; 2]>,
    physical_left: bool,
    inside: bool,
    armed: bool,
    blocked: bool,
    cancellation: Option<PointerCancelReason>,
    failure: Option<&'static str>,
}

impl SurfaceInputState {
    pub(crate) fn new(policy: PointerPolicy) -> Self {
        Self {
            policy,
            generation: None,
            geometry: None,
            delivered_geometry: None,
            selected_seat: None,
            ordinal: 0,
            queue: VecDeque::with_capacity(QUEUE_LIMIT),
            native_focus: false,
            position: None,
            physical_left: false,
            inside: false,
            armed: false,
            blocked: false,
            cancellation: None,
            failure: None,
        }
    }
    pub(crate) fn new_target(&mut self) -> Result<(), &'static str> {
        self.withdraw();
        let generation = allocate_generation(&LAST_GENERATION)?;
        self.generation = Some(generation);
        Ok(())
    }
    pub(crate) fn receipt_geometry(&self) -> Option<SurfaceInputGeometry> {
        self.geometry
    }
    pub(crate) fn failure(&self) -> Option<&'static str> {
        self.failure
    }
    pub(crate) fn select_seat(&mut self, seat: u32) -> bool {
        if self.policy != PointerPolicy::SurfaceLocal || self.failure.is_some() {
            return false;
        }
        match self.selected_seat {
            Some(selected) => selected == seat,
            None => {
                self.selected_seat = Some(seat);
                true
            }
        }
    }
    pub(crate) fn seat_lost(&mut self, seat: u32) {
        if self.selected_seat != Some(seat) {
            return;
        }
        self.cancel(PointerCancelReason::SeatLost);
        self.selected_seat = None;
        self.physical_left = false;
        self.blocked = false;
        self.native_focus = false;
        self.position = None;
    }
    pub(crate) fn set_geometry(&mut self, size: SurfaceSize) -> Result<(), &'static str> {
        if self.policy == PointerPolicy::Passthrough || self.failure.is_some() {
            return Ok(());
        }
        let Some(generation) = self.generation else {
            return Err("geometry without native surface");
        };
        if size.css_size.contains(&0)
            || size.physical.width == 0
            || size.physical.height == 0
            || size.scale120 == 0
        {
            self.withdraw();
            return Err("invalid surface input geometry");
        }
        if self.geometry.is_some_and(|current| current.size == size) {
            return Ok(());
        }
        let revision = if let Some(old) = self.geometry {
            let Some(revision) = old.identity.geometry_revision.checked_add(1) else {
                self.cancel(PointerCancelReason::GeometryChanged);
                self.failure = Some("surface input geometry revision exhausted");
                return Err("surface input geometry revision exhausted");
            };
            self.cancel(PointerCancelReason::GeometryChanged);
            revision
        } else {
            1
        };
        if self.failure.is_some() {
            return Err("surface pointer ordinal exhausted");
        }
        let geometry = SurfaceInputGeometry {
            identity: SurfaceInputIdentity {
                generation,
                geometry_revision: revision,
            },
            size,
        };
        // Intermediate geometry that no presenter received cannot own consumer
        // state. Keep only invalidation of the actual delivered identity.
        let delivered = self.delivered_geometry;
        self.queue.retain(|event| matches!(event, SurfaceInputEvent::Pointer(pointer)
            if Some(pointer.geometry) == delivered && matches!(pointer.kind, SurfacePointerKind::Cancel { .. })));
        self.geometry = Some(geometry);
        self.position = None;
        self.inside = false;
        self.armed = false;
        self.blocked = self.physical_left;
        self.cancellation = None;
        self.enqueue(SurfaceInputEvent::Geometry(geometry));
        Ok(())
    }
    pub(crate) fn withdraw(&mut self) {
        if self.geometry.is_some() {
            self.cancel(PointerCancelReason::SurfaceLost);
        }
        self.geometry = None;
        self.generation = None;
        self.native_focus = false;
        self.position = None;
        self.inside = false;
        self.armed = false;
        self.blocked = self.physical_left;
    }
    // A presenter has retired. No event from it may be delivered to its successor.
    pub(crate) fn forget_delivery(&mut self) {
        self.queue.clear();
        self.delivered_geometry = None;
    }
    // Resize cancels the previously delivered identity before the consumer changes
    // its viewport. New Geometry is delivered only after resize completes.
    pub(crate) fn pop_invalidation(&mut self) -> Option<SurfaceInputEvent> {
        if self.queue.front().is_some_and(|event| matches!(event,
            SurfaceInputEvent::Pointer(pointer) if matches!(pointer.kind, SurfacePointerKind::Cancel { .. })
                && Some(pointer.geometry) != self.geometry)) {
            self.pop()
        } else { None }
    }
    pub(crate) fn pop(&mut self) -> Option<SurfaceInputEvent> {
        let event = self.queue.pop_front()?;
        if let SurfaceInputEvent::Geometry(geometry) = event {
            self.delivered_geometry = Some(geometry);
        }
        Some(event)
    }
    pub(crate) fn admit_batch(
        &mut self,
        seat: u32,
        batch: PointerBatch,
        physical_left: bool,
        focused_on_current_surface: bool,
    ) -> bool {
        if self.selected_seat != Some(seat) {
            return false;
        }
        match batch {
            PointerBatch::Empty => false,
            PointerBatch::Consistent(geometry)
                if Some(geometry) == self.geometry && self.admitted(seat) =>
            {
                true
            }
            _ => {
                self.observe_button(seat, physical_left);
                // A discarded first Enter/Leave still changes native focus. Restore
                // only the current raw surface identity, never buffered coordinates
                // or button edges; the next fresh Motion can establish valid hover.
                self.native_focus = focused_on_current_surface;
                self.position = None;
                // Receipt ambiguity invalidates this interaction, not the current
                // geometry. Consumers retain its independent Geometry admission.
                self.cancel(PointerCancelReason::InvalidPosition);
                false
            }
        }
    }
    fn admitted(&self, seat: u32) -> bool {
        self.policy == PointerPolicy::SurfaceLocal
            && self.selected_seat == Some(seat)
            && self.geometry.is_some()
            && self.failure.is_none()
    }
    pub(crate) fn enter(&mut self, seat: u32, position: [f64; 2]) {
        if !self.admitted(seat) {
            return;
        }
        self.native_focus = true;
        self.motion_position(position, true);
    }
    pub(crate) fn motion(&mut self, seat: u32, position: [f64; 2]) {
        if !self.admitted(seat) || !self.native_focus {
            return;
        }
        self.motion_position(position, false);
    }
    fn position_error(&self, position: [f64; 2]) -> Option<PointerCancelReason> {
        if !position.iter().all(|v| v.is_finite()) {
            return Some(PointerCancelReason::InvalidPosition);
        }
        let geometry = self.geometry?;
        if position[0] < 0.0
            || position[1] < 0.0
            || position[0] >= f64::from(geometry.size.css_size[0])
            || position[1] >= f64::from(geometry.size.css_size[1])
        {
            Some(PointerCancelReason::OutOfBounds)
        } else {
            None
        }
    }
    fn motion_position(&mut self, position: [f64; 2], entered: bool) {
        self.position = Some(position);
        if let Some(reason) = self.position_error(position) {
            if self.inside || self.armed || self.cancellation != Some(reason) {
                self.cancel(reason);
            }
            return;
        }
        if self.physical_left && self.blocked {
            return;
        }
        let kind = if entered || !self.inside {
            SurfacePointerKind::Enter { position }
        } else {
            SurfacePointerKind::Move { position }
        };
        self.inside = true;
        self.cancellation = None;
        self.emit(kind);
    }
    pub(crate) fn leave(&mut self, seat: u32) {
        if !self.admitted(seat) {
            return;
        }
        self.native_focus = false;
        self.position = None;
        self.inside = false;
        self.armed = false;
        self.blocked = self.physical_left;
        self.emit(SurfacePointerKind::Leave);
    }
    // Stale-surface button transitions can update physical state, but acquire no
    // current identity and emit no event. In particular an old Up cannot click a new view.
    pub(crate) fn observe_button(&mut self, seat: u32, pressed: bool) {
        if self.selected_seat != Some(seat) {
            return;
        }
        self.physical_left = pressed;
        self.blocked = pressed;
        self.armed = false;
    }
    pub(crate) fn button(&mut self, seat: u32, pressed: bool) {
        if !self.admitted(seat) || self.physical_left == pressed {
            return;
        }
        self.physical_left = pressed;
        if !pressed && self.blocked {
            self.blocked = false;
            self.armed = false;
            return;
        }
        if !self.native_focus || !self.inside || self.blocked {
            self.armed = false;
            self.blocked = pressed;
            return;
        }
        let Some(position) = self.position else {
            self.cancel(PointerCancelReason::InvalidPosition);
            return;
        };
        if let Some(reason) = self.position_error(position) {
            self.cancel(reason);
            return;
        }
        if pressed {
            self.armed = true;
            self.emit(SurfacePointerKind::LeftDown { position });
        } else if std::mem::take(&mut self.armed) {
            self.emit(SurfacePointerKind::LeftUp { position });
        }
    }
    pub(crate) fn cancel(&mut self, reason: PointerCancelReason) {
        self.inside = false;
        self.armed = false;
        self.blocked = self.physical_left;
        self.cancellation = Some(reason);
        // Unsent records for this cancelled identity must never revive it.
        if let Some(geometry) = self.geometry {
            self.queue.retain(|event| !matches!(event,SurfaceInputEvent::Pointer(pointer) if pointer.geometry.identity == geometry.identity));
            self.emit(SurfacePointerKind::Cancel { reason });
        }
    }
    fn emit(&mut self, kind: SurfacePointerKind) {
        if self.failure.is_some() {
            return;
        }
        let Some(geometry) = self.geometry else {
            return;
        };
        // Reserve the final ordinal for fail-closed invalidation, never wrap to zero.
        if self.ordinal >= u64::MAX - 1 {
            self.queue.clear();
            let geometry = self.delivered_geometry.unwrap_or(geometry);
            if self.delivered_geometry != Some(geometry) {
                self.queue.push_back(SurfaceInputEvent::Geometry(geometry));
            }
            if let Some(ordinal) = self.ordinal.checked_add(1) {
                self.ordinal = ordinal;
                self.queue
                    .push_back(SurfaceInputEvent::Pointer(SurfacePointerEvent {
                        geometry,
                        ordinal,
                        left_pressed: self.physical_left,
                        kind: SurfacePointerKind::Cancel {
                            reason: PointerCancelReason::InvalidPosition,
                        },
                    }));
            }
            self.inside = false;
            self.armed = false;
            self.blocked = true;
            self.failure = Some("surface pointer ordinal exhausted");
            return;
        }
        self.ordinal += 1;
        self.enqueue(SurfaceInputEvent::Pointer(SurfacePointerEvent {
            geometry,
            ordinal: self.ordinal,
            left_pressed: self.physical_left,
            kind,
        }));
    }
    fn enqueue(&mut self, event: SurfaceInputEvent) {
        if let (Some(SurfaceInputEvent::Pointer(previous)), SurfaceInputEvent::Pointer(next)) =
            (self.queue.back_mut(), event)
            && matches!(previous.kind, SurfacePointerKind::Move { .. })
            && matches!(next.kind, SurfacePointerKind::Move { .. })
            && previous.geometry == next.geometry
            && previous.left_pressed == next.left_pressed
        {
            *previous = next;
            return;
        }
        if self.queue.len() < QUEUE_LIMIT {
            self.queue.push_back(event);
            return;
        }
        // Overflow discards all unsent records. Cancel the last delivered view
        // before publishing/cancelling a different current view (at most 3 records).
        self.queue.clear();
        self.inside = false;
        self.armed = false;
        self.blocked = self.physical_left;
        self.cancellation = Some(PointerCancelReason::QueueOverflow);
        let current = self.geometry;
        if let Some(delivered) = self.delivered_geometry
            && Some(delivered) != current
        {
            self.geometry = Some(delivered);
            self.emit(SurfacePointerKind::Cancel {
                reason: PointerCancelReason::QueueOverflow,
            });
            self.geometry = current;
        }
        if let Some(geometry) = current {
            if self.delivered_geometry != Some(geometry) {
                self.queue.push_back(SurfaceInputEvent::Geometry(geometry));
            }
            self.emit(SurfacePointerKind::Cancel {
                reason: PointerCancelReason::QueueOverflow,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PhysicalSize;
    fn size() -> SurfaceSize {
        SurfaceSize {
            physical: PhysicalSize {
                width: 876,
                height: 629,
            },
            css_size: [701, 503],
            scale120: 150,
        }
    }
    fn ready() -> SurfaceInputState {
        let mut state = SurfaceInputState::new(PointerPolicy::SurfaceLocal);
        state.new_target().unwrap();
        state.set_geometry(size()).unwrap();
        assert!(state.select_seat(7));
        state
    }
    fn drain(state: &mut SurfaceInputState) -> Vec<SurfaceInputEvent> {
        std::iter::from_fn(|| state.pop()).collect()
    }
    fn pointer(event: SurfaceInputEvent) -> SurfacePointerEvent {
        match event {
            SurfaceInputEvent::Pointer(event) => event,
            _ => panic!("expected pointer"),
        }
    }
    #[test]
    fn raw_motion_down_configure_and_mixed_frame_never_retag_old_down() {
        for released in [false, true] {
            let mut state = ready();
            drain(&mut state);
            state.enter(7, [1.0, 2.0]);
            drain(&mut state);
            let old = state.receipt_geometry();
            let mut fence = PointerReceiptFence::default();
            // These are raw receipts, still buffered inside SCTK, not delivered yet.
            fence.record(old, None); // raw Motion
            fence.record(old, Some(true)); // raw Down
            // Production refresh_input_geometry synchronizes the physical snapshot.
            state.observe_button(7, fence.physical_left());
            let mut changed = size();
            changed.css_size[0] += 1;
            state.set_geometry(changed).unwrap();
            let new = state.receipt_geometry();
            fence.record(new, None); // raw Move after configure, before Frame
            if released {
                fence.record(new, Some(false));
            } // raw Up in rejected batch
            let batch = fence.finish(new);
            assert_eq!(batch, PointerBatch::Rejected);
            assert!(!state.admit_batch(7, batch, fence.physical_left(), true));
            let events = drain(&mut state);
            assert_eq!(events.len(), 3);
            assert_eq!(Some(pointer(events[0]).geometry), old);
            assert!(
                pointer(events[0]).left_pressed,
                "Cancel captures raw Down before configure"
            );
            assert_eq!(events[1], SurfaceInputEvent::Geometry(new.unwrap()));
            assert_eq!(Some(pointer(events[2]).geometry), new);
            assert_eq!(
                pointer(events[2]).kind,
                SurfacePointerKind::Cancel {
                    reason: PointerCancelReason::InvalidPosition
                }
            );
            assert_eq!(
                state.receipt_geometry(),
                new,
                "mixed batch cancels interaction without withdrawing new geometry"
            );
            assert!(events.iter().all(|event| !matches!(event,SurfaceInputEvent::Pointer(pointer) if matches!(pointer.kind,SurfacePointerKind::LeftDown{..}|SurfacePointerKind::LeftUp{..}))));
            state.motion(7, [3.0, 4.0]);
            if released {
                let hover = pointer(state.pop().unwrap());
                assert!(!hover.left_pressed);
            } else {
                assert!(state.pop().is_none(), "held mixed-batch Down cannot rearm");
                state.button(7, false);
                assert!(state.pop().is_none(), "later Up is not a click");
                state.motion(7, [3.0, 4.0]);
                state.pop().unwrap();
            }
            state.button(7, true);
            state.button(7, false);
            assert_eq!(
                drain(&mut state).len(),
                2,
                "fresh Down required after cancellation"
            );
        }
    }
    #[test]
    fn rejected_first_enter_restores_only_current_focus_and_rejected_leave_clears_it() {
        let mut state = ready();
        drain(&mut state);
        assert!(!state.native_focus);
        let mut fence = PointerReceiptFence::default();
        fence.record(state.receipt_geometry(), None); // first raw Enter, still buffered
        let mut resized = size();
        resized.css_size[0] += 1;
        state.observe_button(7, fence.physical_left());
        state.set_geometry(resized).unwrap();
        let geometry = state.receipt_geometry().unwrap();
        let batch = fence.finish(Some(geometry));
        assert_eq!(batch, PointerBatch::Rejected);
        assert!(!state.admit_batch(7, batch, fence.physical_left(), true));
        assert!(
            state.native_focus,
            "raw surface is still this target after resize"
        );
        assert!(state.position.is_none() && !state.inside && !state.armed);
        let invalidations = drain(&mut state);
        assert!(invalidations.iter().all(|event|!matches!(event,SurfaceInputEvent::Pointer(pointer) if matches!(pointer.kind,SurfacePointerKind::Enter{..}|SurfacePointerKind::LeftDown{..}|SurfacePointerKind::LeftUp{..}))));
        // No second native Enter arrives: fresh Motion alone must restore hover.
        state.motion(7, [17.25, 23.5]);
        state.button(7, true);
        state.button(7, false);
        let fresh = drain(&mut state);
        assert_eq!(fresh.len(), 3);
        assert_eq!(
            pointer(fresh[0]).kind,
            SurfacePointerKind::Enter {
                position: [17.25, 23.5]
            }
        );
        assert!(matches!(
            pointer(fresh[1]).kind,
            SurfacePointerKind::LeftDown { .. }
        ));
        assert!(matches!(
            pointer(fresh[2]).kind,
            SurfacePointerKind::LeftUp { .. }
        ));
        assert!(
            fresh
                .into_iter()
                .all(|event| pointer(event).geometry == geometry)
        );

        fence.record(Some(geometry), None); // raw Leave before another configure
        resized.css_size[1] += 1;
        state.set_geometry(resized).unwrap();
        let batch = fence.finish(state.receipt_geometry());
        assert_eq!(batch, PointerBatch::Rejected);
        assert!(!state.admit_batch(7, batch, fence.physical_left(), false));
        drain(&mut state);
        assert!(!state.native_focus && state.position.is_none());
        state.motion(7, [18.0, 24.0]);
        state.button(7, true);
        state.button(7, false);
        assert!(
            state.pop().is_none(),
            "discarded Leave must not permit unfocused motion/click"
        );
        state.enter(7, [18.0, 24.0]);
        assert!(matches!(
            pointer(state.pop().unwrap()).kind,
            SurfacePointerKind::Enter { .. }
        ));
    }
    #[test]
    fn immediate_v4_receipt_and_flush_preserve_order_without_frame_event() {
        let mut state = ready();
        drain(&mut state);
        let mut fence = PointerReceiptFence::default();
        // The raw Dispatch wrapper finishes before each synchronous SCTK callback.
        fence.record(state.receipt_geometry(), None);
        let batch = fence.finish(state.receipt_geometry());
        assert!(state.admit_batch(7, batch, fence.physical_left(), true));
        state.enter(7, [0.25, 0.75]);
        fence.record(state.receipt_geometry(), Some(true));
        let batch = fence.finish(state.receipt_geometry());
        assert!(state.admit_batch(7, batch, fence.physical_left(), true));
        state.button(7, true);
        fence.record(state.receipt_geometry(), Some(false));
        let batch = fence.finish(state.receipt_geometry());
        assert!(state.admit_batch(7, batch, fence.physical_left(), true));
        state.button(7, false);
        let events = drain(&mut state);
        assert_eq!(events.len(), 3);
        assert!(matches!(
            pointer(events[0]).kind,
            SurfacePointerKind::Enter { .. }
        ));
        assert!(matches!(
            pointer(events[1]).kind,
            SurfacePointerKind::LeftDown { .. }
        ));
        assert!(matches!(
            pointer(events[2]).kind,
            SurfacePointerKind::LeftUp { .. }
        ));
        assert_eq!(fence.finish(state.receipt_geometry()), PointerBatch::Empty);
    }
    #[test]
    fn passthrough_emits_nothing_and_selects_no_seat() {
        assert_eq!(PointerPolicy::default(), PointerPolicy::Passthrough);
        let mut state = SurfaceInputState::new(PointerPolicy::default());
        state.new_target().unwrap();
        state.set_geometry(size()).unwrap();
        assert!(!state.select_seat(7));
        state.enter(7, [0.25, 0.75]);
        state.button(7, true);
        state.motion(7, [1.0, 2.0]);
        state.button(7, false);
        state.withdraw();
        assert!(drain(&mut state).is_empty());
    }
    #[test]
    fn fractional_logical_coordinates_and_selected_seat_are_preserved() {
        let mut state = ready();
        let geometry = state.geometry.unwrap();
        assert_eq!(state.pop(), Some(SurfaceInputEvent::Geometry(geometry)));
        assert!(!state.select_seat(8));
        state.enter(8, [1.0, 1.0]);
        assert!(state.pop().is_none());
        state.enter(7, [700.75, 502.5]);
        let entered = pointer(state.pop().unwrap());
        assert_eq!(
            entered.kind,
            SurfacePointerKind::Enter {
                position: [700.75, 502.5]
            }
        );
        assert!(!entered.left_pressed);
        state.button(7, true);
        let down = pointer(state.pop().unwrap());
        assert_eq!(down.geometry, geometry);
        assert_eq!(
            down.kind,
            SurfacePointerKind::LeftDown {
                position: [700.75, 502.5]
            }
        );
        assert!(down.left_pressed);
        assert!(down.ordinal > entered.ordinal && entered.ordinal > 0);
        state.seat_lost(8);
        assert!(state.pop().is_none());
        state.seat_lost(7);
        let cancelled = pointer(state.pop().unwrap());
        assert_eq!(
            cancelled.kind,
            SurfacePointerKind::Cancel {
                reason: PointerCancelReason::SeatLost
            }
        );
        assert!(
            cancelled.left_pressed,
            "physical snapshot precedes capability loss reset"
        );
        assert!(state.select_seat(8));
        state.enter(7, [1.0, 1.0]);
        assert!(state.pop().is_none());
        state.enter(8, [0.125, 0.375]);
        assert!(
            !pointer(state.pop().unwrap()).left_pressed,
            "no button state merged from another seat"
        );
    }
    #[test]
    fn pressed_geometric_exit_cancels_without_rearming_trailing_up() {
        let mut state = ready();
        drain(&mut state);
        state.enter(7, [1.5, 2.25]);
        state.button(7, true);
        drain(&mut state);
        state.motion(7, [701.0, 2.25]);
        let cancel = pointer(state.pop().unwrap());
        assert_eq!(
            cancel.kind,
            SurfacePointerKind::Cancel {
                reason: PointerCancelReason::OutOfBounds
            }
        );
        assert!(cancel.left_pressed);
        state.motion(7, [3.0, 4.0]);
        state.button(7, true);
        assert!(
            state.pop().is_none(),
            "held motion/duplicate Down cannot revive cancelled click"
        );
        state.button(7, false);
        assert!(state.pop().is_none(), "trailing Up is not a click");
        state.motion(7, [3.0, 4.0]);
        let hover = pointer(state.pop().unwrap());
        assert!(matches!(hover.kind, SurfacePointerKind::Enter { .. }));
        assert!(!hover.left_pressed);
        state.button(7, false);
        assert!(state.pop().is_none());
        state.button(7, true);
        state.button(7, false);
        let events = drain(&mut state);
        assert!(matches!(
            pointer(events[0]).kind,
            SurfacePointerKind::LeftDown { .. }
        ));
        assert!(matches!(
            pointer(events[1]).kind,
            SurfacePointerKind::LeftUp { .. }
        ));
        state.leave(7);
        assert!(matches!(
            pointer(state.pop().unwrap()).kind,
            SurfacePointerKind::Leave
        ));
    }
    #[test]
    fn geometry_invalidation_precedes_new_geometry_and_old_events_never_retokenize() {
        let mut state = ready();
        drain(&mut state);
        state.enter(7, [1.25, 2.5]);
        state.button(7, true);
        drain(&mut state);
        let old = state.geometry.unwrap();
        let mut changed = size();
        changed.scale120 = 180;
        changed.physical = PhysicalSize {
            width: 1052,
            height: 755,
        };
        state.set_geometry(changed).unwrap();
        let cancelled = pointer(state.pop_invalidation().unwrap());
        assert_eq!(cancelled.geometry, old);
        assert_eq!(
            cancelled.kind,
            SurfacePointerKind::Cancel {
                reason: PointerCancelReason::GeometryChanged
            }
        );
        assert!(
            state.pop_invalidation().is_none(),
            "new geometry remains after resize barrier"
        );
        let new = state.geometry.unwrap();
        assert_eq!(new.identity.generation, old.identity.generation);
        assert_eq!(
            new.identity.geometry_revision,
            old.identity.geometry_revision + 1
        );
        assert_eq!(state.pop(), Some(SurfaceInputEvent::Geometry(new)));
        state.motion(7, [4.0, 5.0]);
        assert!(state.pop().is_none(), "held motion cannot arm new geometry");
        state.observe_button(7, false); // Release from the withdrawn native geometry emits nothing.
        assert!(state.pop().is_none());
        state.motion(7, [4.0, 5.0]);
        assert_eq!(pointer(state.pop().unwrap()).geometry, new);
        state.set_geometry(changed).unwrap();
        assert!(
            state.pop().is_none(),
            "identical geometry has no revision/event"
        );
        state.withdraw();
        assert_eq!(pointer(state.pop().unwrap()).geometry, new);
        state.new_target().unwrap();
        state.set_geometry(changed).unwrap();
        let recreated = state.geometry.unwrap();
        assert!(recreated.identity.generation > new.identity.generation);
        assert_eq!(recreated.identity.geometry_revision, 1);
    }
    #[test]
    fn only_adjacent_moves_coalesce_and_edges_remain_barriers() {
        let mut state = ready();
        drain(&mut state);
        state.enter(7, [1.0, 1.0]);
        state.motion(7, [2.0, 2.0]);
        state.motion(7, [3.25, 3.75]);
        state.button(7, true);
        state.motion(7, [4.0, 4.0]);
        state.motion(7, [5.0, 5.0]);
        state.button(7, false);
        let events = drain(&mut state);
        assert_eq!(events.len(), 5);
        assert!(matches!(
            pointer(events[0]).kind,
            SurfacePointerKind::Enter { .. }
        ));
        assert_eq!(
            pointer(events[1]).kind,
            SurfacePointerKind::Move {
                position: [3.25, 3.75]
            }
        );
        assert!(matches!(
            pointer(events[2]).kind,
            SurfacePointerKind::LeftDown { .. }
        ));
        assert_eq!(
            pointer(events[3]).kind,
            SurfacePointerKind::Move {
                position: [5.0, 5.0]
            }
        );
        assert!(pointer(events[3]).left_pressed);
        assert!(matches!(
            pointer(events[4]).kind,
            SurfacePointerKind::LeftUp { .. }
        ));
        assert!(
            events
                .windows(2)
                .all(|w| pointer(w[0]).ordinal < pointer(w[1]).ordinal)
        );
    }
    #[test]
    fn full_queue_cancels_delivered_press_and_discards_all_unsent_edges() {
        let mut state = ready();
        drain(&mut state);
        state.enter(7, [2.0, 2.0]);
        state.button(7, true);
        drain(&mut state);
        state.button(7, false);
        for index in 0..QUEUE_LIMIT {
            state.button(7, index % 2 == 0);
            assert!(state.queue.len() <= QUEUE_LIMIT);
        }
        let events = drain(&mut state);
        assert_eq!(
            events.len(),
            1,
            "older unsent edges cannot restore pressed state"
        );
        assert_eq!(
            pointer(events[0]).kind,
            SurfacePointerKind::Cancel {
                reason: PointerCancelReason::QueueOverflow
            }
        );
        assert!(!state.armed && !state.inside);
    }
    #[test]
    fn overflow_with_pending_geometry_cancels_old_delivered_view_before_new_view() {
        let mut state = ready();
        drain(&mut state);
        state.enter(7, [1.0, 2.0]);
        drain(&mut state);
        let old = state.geometry.unwrap();
        let mut changed = size();
        changed.css_size[0] += 1;
        state.set_geometry(changed).unwrap();
        let new = state.geometry.unwrap();
        state.motion(7, [3.0, 4.0]);
        for index in 0..30 {
            state.button(7, index % 2 == 0);
            assert!(state.queue.len() <= QUEUE_LIMIT);
        }
        let events = drain(&mut state);
        assert_eq!(events.len(), 3);
        let old_cancel = pointer(events[0]);
        assert_eq!(old_cancel.geometry, old);
        assert_eq!(
            old_cancel.kind,
            SurfacePointerKind::Cancel {
                reason: PointerCancelReason::QueueOverflow
            }
        );
        assert_eq!(events[1], SurfaceInputEvent::Geometry(new));
        let new_cancel = pointer(events[2]);
        assert_eq!(new_cancel.geometry, new);
        assert_eq!(
            new_cancel.kind,
            SurfacePointerKind::Cancel {
                reason: PointerCancelReason::QueueOverflow
            }
        );
        assert!(old_cancel.ordinal < new_cancel.ordinal);
        assert!(!state.armed && !state.inside);
    }
    #[test]
    fn stale_surface_release_never_becomes_an_up_for_recreated_surface() {
        let mut state = ready();
        drain(&mut state);
        state.enter(7, [1.0, 2.0]);
        state.button(7, true);
        drain(&mut state);
        let old = state.geometry.unwrap();
        state.withdraw();
        drain(&mut state);
        state.new_target().unwrap();
        state.set_geometry(size()).unwrap();
        let new = state.geometry.unwrap();
        assert!(new.identity.generation > old.identity.generation);
        assert_eq!(state.pop(), Some(SurfaceInputEvent::Geometry(new)));
        state.enter(7, [3.0, 4.0]);
        assert!(
            state.pop().is_none(),
            "held old press cannot enter new consumer"
        );
        state.observe_button(7, false);
        assert!(
            state.pop().is_none(),
            "native old Up has no current identity"
        );
        state.motion(7, [3.0, 4.0]);
        let hover = pointer(state.pop().unwrap());
        assert_eq!(hover.geometry, new);
        assert!(!hover.left_pressed);
        state.button(7, false);
        assert!(state.pop().is_none());
        state.button(7, true);
        state.button(7, false);
        let fresh = drain(&mut state);
        assert_eq!(fresh.len(), 2);
        assert!(matches!(
            pointer(fresh[0]).kind,
            SurfacePointerKind::LeftDown { .. }
        ));
        assert!(matches!(
            pointer(fresh[1]).kind,
            SurfacePointerKind::LeftUp { .. }
        ));
        assert!(
            fresh
                .into_iter()
                .all(|event| pointer(event).geometry == new)
        );
    }
    #[test]
    fn resize_storm_is_bounded_and_invalidates_the_delivered_identity() {
        let mut state = ready();
        drain(&mut state);
        let old = state.geometry.unwrap();
        for width in 702..900 {
            let mut changed = size();
            changed.css_size[0] = width;
            state.set_geometry(changed).unwrap();
            assert!(state.queue.len() <= QUEUE_LIMIT);
        }
        assert_eq!(pointer(state.pop_invalidation().unwrap()).geometry, old);
        let latest = state.geometry.unwrap();
        assert_eq!(state.pop(), Some(SurfaceInputEvent::Geometry(latest)));
        assert!(state.pop().is_none());
    }
    #[test]
    fn nonfinite_and_counter_exhaustion_fail_closed_without_wrapping() {
        for invalid in [
            [f64::NAN, 1.0],
            [1.0, f64::INFINITY],
            [-0.1, 2.0],
            [1.0, 503.0],
        ] {
            let mut state = ready();
            drain(&mut state);
            state.enter(7, [1.0, 2.0]);
            drain(&mut state);
            state.motion(7, invalid);
            assert!(matches!(
                pointer(state.pop().unwrap()).kind,
                SurfacePointerKind::Cancel { .. }
            ));
            assert!(!state.inside && !state.armed);
        }
        let mut state = ready();
        drain(&mut state);
        state.enter(7, [1.0, 1.0]);
        drain(&mut state);
        state.ordinal = u64::MAX - 1;
        state.motion(7, [2.0, 2.0]);
        let terminal = pointer(state.pop().unwrap());
        assert_eq!(terminal.ordinal, u64::MAX);
        assert!(matches!(terminal.kind, SurfacePointerKind::Cancel { .. }));
        assert!(state.failure().is_some());
        state.button(7, true);
        state.motion(7, [3.0, 3.0]);
        assert!(state.pop().is_none());
        let counter = AtomicU64::new(u64::MAX);
        assert!(allocate_generation(&counter).is_err());
        assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
        let mut state = ready();
        drain(&mut state);
        state.geometry.as_mut().unwrap().identity.geometry_revision = u64::MAX;
        let mut changed = size();
        changed.css_size[0] += 1;
        assert!(state.set_geometry(changed).is_err());
        assert!(state.failure().is_some());
    }
}
