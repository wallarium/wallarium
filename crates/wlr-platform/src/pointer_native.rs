//! SCTK adapter for the single explicitly enabled surface-local seat stream.

use super::{PlatformError, State, wayland};
use crate::{
    PointerCancelReason, PointerPolicy,
    surface_input::{PointerBatch, PointerReceiptFence},
};
use smithay_client_toolkit::{
    delegate_pointer, delegate_seat, delegate_shm,
    seat::{
        Capability, SeatHandler, SeatState,
        pointer::{
            BTN_LEFT, CursorIcon, PointerData, PointerEvent, PointerEventKind, PointerHandler,
            ThemeSpec, ThemedPointer,
        },
    },
    shm::{Shm, ShmHandler},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    globals::GlobalList,
    protocol::{wl_pointer, wl_seat, wl_surface},
};

pub(super) struct NativePointer {
    pub(super) seats: Option<SeatState>,
    shm: Option<Shm>,
    themed: Option<(wl_seat::WlSeat, ThemedPointer)>,
    fence: PointerReceiptFence,
    frame: PointerBatch,
    raw_surface: Option<wl_surface::WlSurface>,
}
impl NativePointer {
    pub(super) fn new(
        globals: &GlobalList,
        qh: &QueueHandle<State>,
        policy: PointerPolicy,
    ) -> Result<Self, PlatformError> {
        if policy == PointerPolicy::Passthrough {
            return Ok(Self {
                seats: None,
                shm: None,
                themed: None,
                fence: PointerReceiptFence::default(),
                frame: PointerBatch::Empty,
                raw_surface: None,
            });
        }
        let shm = Shm::bind(globals, qh).map_err(|error| wayland("pointer wl_shm", error))?;
        Ok(Self {
            seats: Some(SeatState::new(globals, qh)),
            shm: Some(shm),
            themed: None,
            fence: PointerReceiptFence::default(),
            frame: PointerBatch::Empty,
            raw_surface: None,
        })
    }

    pub(super) fn shm(&self) -> &Shm {
        self.shm
            .as_ref()
            .expect("the input layer requires surface-local input, which binds wl_shm")
    }
}
impl SeatHandler for State {
    fn seat_state(&mut self) -> &mut SeatState {
        self.native_pointer
            .seats
            .as_mut()
            .expect("only the opted-in run binds seats")
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability != Capability::Pointer
            || self.native_pointer.themed.is_some()
            || self.input_error.is_some()
        {
            return;
        }
        if !self.input.select_seat(seat.id().protocol_id()) {
            return;
        }
        let cursor = self.compositor.create_surface(qh);
        // The API takes a proxy by value; this handle retains error-path destruction.
        let pointer = self
            .native_pointer
            .seats
            .as_mut()
            .expect("seat capability requires bound seats")
            .get_pointer_with_theme(
                qh,
                &seat,
                self.native_pointer
                    .shm
                    .as_ref()
                    .expect("interactive cursor requires bound shm")
                    .wl_shm(),
                cursor.clone(),
                ThemeSpec::default(),
            );
        match pointer {
            Ok(pointer) => {
                self.native_pointer.fence = PointerReceiptFence::default();
                self.native_pointer.frame = PointerBatch::Empty;
                self.native_pointer.raw_surface = None;
                self.native_pointer.themed = Some((seat, pointer));
            }
            Err(error) => {
                cursor.destroy();
                self.input.seat_lost(seat.id().protocol_id());
                self.input_error = Some(wayland("themed pointer", error));
            }
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer {
            self.lose_pointer(&seat);
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.lose_pointer(&seat);
    }
}
impl State {
    pub(super) fn synchronize_input_buttons(&mut self) {
        if let Some((seat, _)) = &self.native_pointer.themed {
            self.input.observe_button(
                seat.id().protocol_id(),
                self.native_pointer.fence.physical_left(),
            );
        }
    }
    fn lose_pointer(&mut self, seat: &wl_seat::WlSeat) {
        if self
            .native_pointer
            .themed
            .as_ref()
            .is_some_and(|(selected, _)| selected == seat)
        {
            self.input.observe_button(
                seat.id().protocol_id(),
                self.native_pointer.fence.physical_left(),
            );
            self.input.seat_lost(seat.id().protocol_id());
            self.native_pointer.fence = PointerReceiptFence::default();
            self.native_pointer.frame = PointerBatch::Empty;
            self.native_pointer.raw_surface = None;
            // ThemedPointer releases the pointer and destroys its cursor surface exactly once.
            self.native_pointer.themed = None;
        }
    }
}
impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        self.native_pointer
            .shm
            .as_mut()
            .expect("only the opted-in run binds wl_shm")
    }
}
impl PointerHandler for State {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let Some((seat, themed)) = &self.native_pointer.themed else {
            return;
        };
        if themed.pointer() != pointer || self.input_error.is_some() {
            return;
        }
        let seat = seat.id().protocol_id();
        let batch = std::mem::take(&mut self.native_pointer.frame);
        let focused_on_pointer_surface = !self.closed
            && !self.output_removed
            && self
                .native_pointer
                .raw_surface
                .as_ref()
                .is_some_and(|surface| self.is_pointer_surface(surface));
        if !self.input.admit_batch(
            seat,
            batch,
            self.native_pointer.fence.physical_left(),
            focused_on_pointer_surface,
        ) {
            return;
        }
        for event in events {
            if !self.is_pointer_surface(&event.surface) || self.closed || self.output_removed {
                match event.kind {
                    PointerEventKind::Press {
                        button: BTN_LEFT, ..
                    } => self.input.observe_button(seat, true),
                    PointerEventKind::Release {
                        button: BTN_LEFT, ..
                    } => self.input.observe_button(seat, false),
                    _ => {}
                }
                continue;
            }
            match event.kind {
                PointerEventKind::Enter { .. } => {
                    self.input.enter(seat, [event.position.0, event.position.1])
                }
                PointerEventKind::Motion { .. } => self
                    .input
                    .motion(seat, [event.position.0, event.position.1]),
                PointerEventKind::Press {
                    button: BTN_LEFT, ..
                } => self.input.button(seat, true),
                PointerEventKind::Release {
                    button: BTN_LEFT, ..
                } => self.input.button(seat, false),
                PointerEventKind::Leave { .. } => self.input.leave(seat),
                _ => {} // Other buttons, axes, touch and keyboard are outside this capability.
            }
        }
    }
}

delegate_seat!(State);
// Shape delegates stay with SCTK. Only the raw pointer receipt boundary is wrapped.
delegate_pointer!(State, pointer: []);
delegate_shm!(State);

impl Dispatch<wl_pointer::WlPointer, PointerData> for State {
    fn event(
        state: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        data: &PointerData,
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let selected = state
            .native_pointer
            .themed
            .as_ref()
            .is_some_and(|(_, themed)| themed.pointer() == pointer);
        let mut cursor_enter = false;
        if selected {
            let relevant = matches!(
                &event,
                wl_pointer::Event::Enter { .. }
                    | wl_pointer::Event::Leave { .. }
                    | wl_pointer::Event::Motion { .. }
                    | wl_pointer::Event::Button {
                        button: BTN_LEFT,
                        ..
                    }
            );
            let on_target = match &event {
                wl_pointer::Event::Enter { surface, .. } => {
                    // Retain this immutable protocol identity after the raw event is consumed.
                    state.native_pointer.raw_surface = Some(surface.clone());
                    cursor_enter =
                        state.is_pointer_surface(surface) && !state.closed && !state.output_removed;
                    cursor_enter
                }
                wl_pointer::Event::Leave { surface, .. } => {
                    let current = state.is_pointer_surface(surface);
                    if state.native_pointer.raw_surface.as_ref() == Some(surface) {
                        state.native_pointer.raw_surface = None;
                    }
                    current
                }
                _ => state
                    .native_pointer
                    .raw_surface
                    .as_ref()
                    .is_some_and(|surface| state.is_pointer_surface(surface)),
            };
            if relevant {
                let button = match &event {
                    wl_pointer::Event::Button {
                        button: BTN_LEFT,
                        state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                        ..
                    } => Some(true),
                    wl_pointer::Event::Button {
                        button: BTN_LEFT,
                        state: WEnum::Value(wl_pointer::ButtonState::Released),
                        ..
                    } => Some(false),
                    _ => None,
                };
                let geometry = if on_target && !state.closed && !state.output_removed {
                    state.input.receipt_geometry()
                } else {
                    None
                };
                state.native_pointer.fence.record(geometry, button);
            }
            // For v<5 SCTK calls pointer_frame synchronously for each raw event.
            if pointer.version() < 5 || matches!(&event, wl_pointer::Event::Frame) {
                state.native_pointer.frame = state
                    .native_pointer
                    .fence
                    .finish(state.input.receipt_geometry());
            }
        }
        // Keep SCTK's position, serial, theme and buffering internals unchanged.
        <SeatState as Dispatch<wl_pointer::WlPointer, PointerData, State>>::event(
            state, pointer, event, data, conn, qh,
        );
        if selected && cursor_enter && state.input_error.is_none() {
            let cursor = state
                .native_pointer
                .themed
                .as_ref()
                .expect("raw selected Enter retains its pointer")
                .1
                .set_cursor(conn, CursorIcon::Default);
            if let Err(error) = cursor {
                state.synchronize_input_buttons();
                state.input.cancel(PointerCancelReason::SurfaceLost);
                state.input_error = Some(wayland("default cursor", error));
            }
        }
    }
}
