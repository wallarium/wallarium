//! Fullscreen per output from `wlr-foreign-toplevel-management-unstable-v1`,
//! for wlroots compositors without a layout IPC of their own (decision
//! `platform/wlr-foreign-toplevel-layout`).
//!
//! The protocol lists toplevels with their states (maximized, minimized,
//! activated, fullscreen) and the outputs they are on, but no geometry and no
//! workspace: whether windows cover an output cannot be judged, only that a
//! fullscreen window covers it. A fullscreen toplevel counts only while it is
//! also activated (focused) and not minimized: a fullscreen window on a
//! hidden workspace may still be listed on its output by some compositors,
//! and calling a visible wallpaper covered is the wrong direction. A
//! fullscreen window on an output that does not have the focus is therefore
//! missed (the output stays unknown, which runs at the full rate).
//!
//! [`watch_toplevels`] is one connection lifetime on its own Wayland
//! connection; the caller owns the reconnect loop.

use std::collections::BTreeSet;

/// Toplevels one connection tracks; later ones are ignored (never counted
/// as fullscreen, so the bound leans to "unknown").
pub const MAX_TOPLEVELS: usize = 4096;

/// What one toplevel reported in its latest `done`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Toplevel {
    /// `fullscreen` state (protocol version 2 and later).
    pub fullscreen: bool,
    /// `activated` state: the toplevel has the focus.
    pub activated: bool,
    /// `minimized` state.
    pub minimized: bool,
    /// Names of the outputs the toplevel is on.
    pub outputs: BTreeSet<String>,
}

impl Toplevel {
    /// Whether this toplevel covers its outputs: fullscreen, focused, shown.
    pub fn covers(&self) -> bool {
        self.fullscreen && self.activated && !self.minimized
    }
}

/// One published picture of the toplevels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToplevelLayout {
    /// Toplevels the compositor listed (at most [`MAX_TOPLEVELS`]).
    pub toplevels: usize,
    /// Outputs a covering toplevel ([`Toplevel::covers`]) is on.
    pub fullscreen: BTreeSet<String>,
}

impl ToplevelLayout {
    /// The picture of `toplevels`.
    pub fn of<'a>(toplevels: impl IntoIterator<Item = &'a Toplevel>) -> Self {
        let mut layout = Self::default();
        for toplevel in toplevels {
            layout.toplevels += 1;
            if toplevel.covers() {
                layout.fullscreen.extend(toplevel.outputs.iter().cloned());
            }
        }
        layout
    }
}

/// Why [`watch_toplevels`] ended without being stopped.
#[derive(Debug, thiserror::Error)]
pub enum ToplevelError {
    /// No Wayland display is reachable.
    #[error("no Wayland display")]
    NoDisplay,
    /// The compositor does not offer `zwlr_foreign_toplevel_manager_v1`
    /// version 2 (the first with the fullscreen state).
    #[error("the compositor has no wlr-foreign-toplevel-management version 2")]
    Unavailable,
    /// The compositor ended the toplevel list (`finished`).
    #[error("the compositor finished the toplevel list")]
    Finished,
    /// The connection or the local event loop failed.
    #[error("Wayland connection lost")]
    Io(#[source] std::io::Error),
    /// No Wayland on this OS (decision `platform/cfg-module-boundary`).
    #[error("no Wayland on this OS")]
    Unsupported,
}

#[cfg(target_os = "linux")]
mod wayland {
    use super::{MAX_TOPLEVELS, Toplevel, ToplevelError, ToplevelLayout};
    use smithay_client_toolkit::reexports::{
        calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
        calloop_wayland_source::WaylandSource,
        protocols_wlr::foreign_toplevel::v1::client::{
            zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
            zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
        },
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::os::unix::net::UnixStream;
    use wayland_client::{
        Connection, Dispatch, Proxy, QueueHandle, event_created_child,
        globals::{GlobalListContents, registry_queue_init},
        protocol::{wl_output, wl_registry},
    };

    /// Toplevel state while its next `done` is pending, by output global.
    #[derive(Clone, Default)]
    struct Pending {
        fullscreen: bool,
        activated: bool,
        minimized: bool,
        outputs: BTreeSet<u32>,
    }

    /// The state of one connection, apart from the protocol objects.
    #[derive(Default)]
    struct Mirror {
        /// Output global name → connector name (`wl_output.name`, version 4).
        outputs: BTreeMap<u32, Option<String>>,
        /// Toplevel → (applied, pending) state.
        toplevels: BTreeMap<u32, (Pending, Pending)>,
        changed: bool,
    }

    impl Mirror {
        fn layout(&self) -> ToplevelLayout {
            let named = |state: &Pending| Toplevel {
                fullscreen: state.fullscreen,
                activated: state.activated,
                minimized: state.minimized,
                outputs: state
                    .outputs
                    .iter()
                    .filter_map(|global| self.outputs.get(global).cloned().flatten())
                    .collect(),
            };
            let toplevels: Vec<Toplevel> = self
                .toplevels
                .values()
                .map(|(applied, _)| named(applied))
                .collect();
            ToplevelLayout::of(&toplevels)
        }
    }

    struct State {
        mirror: Mirror,
        stopped: bool,
        finished: bool,
    }

    /// Watches the toplevels of the compositor in `WAYLAND_DISPLAY` until
    /// `stop` becomes readable (`Ok`). `publish` sees the picture once after
    /// the initial list and then after every change of it.
    ///
    /// # Errors
    /// [`ToplevelError`] when the display is unreachable, the global is
    /// missing or the connection ends.
    pub fn watch_toplevels(
        stop: &UnixStream,
        mut publish: impl FnMut(&ToplevelLayout),
    ) -> Result<(), ToplevelError> {
        let connection = Connection::connect_to_env().map_err(|_| ToplevelError::NoDisplay)?;
        let (globals, queue) = registry_queue_init::<State>(&connection)
            .map_err(|error| ToplevelError::Io(std::io::Error::other(error)))?;
        let qh = queue.handle();
        // Outputs first: their names arrive before any toplevel mentions them.
        for global in globals.contents().clone_list() {
            if global.interface == wl_output::WlOutput::interface().name && global.version >= 4 {
                globals.registry().bind::<wl_output::WlOutput, _, _>(
                    global.name,
                    4,
                    &qh,
                    global.name,
                );
            }
        }
        let manager: ZwlrForeignToplevelManagerV1 = globals
            .bind(&qh, 2..=3, ())
            .map_err(|_| ToplevelError::Unavailable)?;
        let mut state = State {
            mirror: Mirror {
                outputs: globals
                    .contents()
                    .clone_list()
                    .into_iter()
                    .filter(|global| {
                        global.interface == wl_output::WlOutput::interface().name
                            && global.version >= 4
                    })
                    .map(|global| (global.name, None))
                    .collect(),
                ..Mirror::default()
            },
            stopped: false,
            finished: false,
        };
        let mut events = EventLoop::<State>::try_new().map_err(io)?;
        WaylandSource::new(connection.clone(), queue)
            .insert(events.handle())
            .map_err(|error| io(error.error))?;
        let stop = stop.try_clone().map_err(io)?;
        events
            .handle()
            .insert_source(
                Generic::new(stop, Interest::READ, Mode::Level),
                |_, _, state: &mut State| {
                    state.stopped = true;
                    Ok(PostAction::Remove)
                },
            )
            .map_err(|error| io(error.error))?;
        // Connected: nothing is fullscreen until the list says so (an
        // output without a covering toplevel is unknown either way, so this
        // early picture claims nothing). Never a blocking roundtrip: only
        // the event loop below, which `stop` interrupts, waits.
        let mut published = state.mirror.layout();
        publish(&published);
        loop {
            events.dispatch(None, &mut state).map_err(io)?;
            if state.stopped {
                manager.stop();
                let _ = connection.flush();
                return Ok(());
            }
            if state.finished {
                return Err(ToplevelError::Finished);
            }
            if std::mem::take(&mut state.mirror.changed) {
                let layout = state.mirror.layout();
                if layout != published {
                    publish(&layout);
                    published = layout;
                }
            }
        }
    }

    fn io(error: impl Into<std::io::Error>) -> ToplevelError {
        ToplevelError::Io(error.into())
    }

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            match event {
                wl_registry::Event::Global {
                    name,
                    interface,
                    version,
                } if interface == wl_output::WlOutput::interface().name && version >= 4 => {
                    registry.bind::<wl_output::WlOutput, _, _>(name, 4, qh, name);
                    state.mirror.outputs.insert(name, None);
                }
                wl_registry::Event::GlobalRemove { name }
                    if state.mirror.outputs.remove(&name).is_some() =>
                {
                    state.mirror.changed = true;
                }
                _ => {}
            }
        }
    }

    impl Dispatch<wl_output::WlOutput, u32> for State {
        fn event(
            state: &mut Self,
            _: &wl_output::WlOutput,
            event: wl_output::Event,
            global: &u32,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_output::Event::Name { name } = event
                && let Some(slot) = state.mirror.outputs.get_mut(global)
            {
                *slot = Some(name).filter(|name| !name.is_empty());
                state.mirror.changed = true;
            }
        }
    }

    impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for State {
        fn event(
            state: &mut Self,
            _: &ZwlrForeignToplevelManagerV1,
            event: zwlr_foreign_toplevel_manager_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => {
                    if state.mirror.toplevels.len() < MAX_TOPLEVELS {
                        state
                            .mirror
                            .toplevels
                            .insert(toplevel.id().protocol_id(), Default::default());
                        state.mirror.changed = true;
                    } else {
                        toplevel.destroy();
                    }
                }
                zwlr_foreign_toplevel_manager_v1::Event::Finished => state.finished = true,
                _ => {}
            }
        }

        event_created_child!(State, ZwlrForeignToplevelManagerV1, [
            zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
        ]);
    }

    impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for State {
        fn event(
            state: &mut Self,
            handle: &ZwlrForeignToplevelHandleV1,
            event: zwlr_foreign_toplevel_handle_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use zwlr_foreign_toplevel_handle_v1::Event;
            let id = handle.id().protocol_id();
            if let Event::Closed = event {
                if state.mirror.toplevels.remove(&id).is_some() {
                    state.mirror.changed = true;
                }
                handle.destroy();
                return;
            }
            // An ignored toplevel (beyond the bound) has no entry.
            let Some((applied, pending)) = state.mirror.toplevels.get_mut(&id) else {
                return;
            };
            match event {
                Event::State { state: values } => {
                    // Decode complete native-endian u32 values and ignore
                    // states from later protocol versions.
                    let (values, _) = values.as_chunks::<4>();
                    let has = |wanted: zwlr_foreign_toplevel_handle_v1::State| {
                        values
                            .iter()
                            .map(|&bytes| u32::from_ne_bytes(bytes))
                            .filter_map(|value| {
                                zwlr_foreign_toplevel_handle_v1::State::try_from(value).ok()
                            })
                            .any(|value| value == wanted)
                    };
                    pending.fullscreen = has(zwlr_foreign_toplevel_handle_v1::State::Fullscreen);
                    pending.activated = has(zwlr_foreign_toplevel_handle_v1::State::Activated);
                    pending.minimized = has(zwlr_foreign_toplevel_handle_v1::State::Minimized);
                }
                Event::OutputEnter { output } => {
                    if let Some(global) = output.data::<u32>() {
                        pending.outputs.insert(*global);
                    }
                }
                Event::OutputLeave { output } => {
                    if let Some(global) = output.data::<u32>() {
                        pending.outputs.remove(global);
                    }
                }
                Event::Done => {
                    let next = pending.clone();
                    let differs = applied.fullscreen != next.fullscreen
                        || applied.activated != next.activated
                        || applied.minimized != next.minimized
                        || applied.outputs != next.outputs;
                    *applied = next;
                    state.mirror.changed |= differs;
                }
                _ => {}
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use wayland::watch_toplevels;

/// No Wayland on this OS.
///
/// # Errors
/// Always [`ToplevelError::Unsupported`].
#[cfg(all(unix, not(target_os = "linux")))]
pub fn watch_toplevels(
    stop: &std::os::unix::net::UnixStream,
    publish: impl FnMut(&ToplevelLayout),
) -> Result<(), ToplevelError> {
    let _ = (stop, publish);
    Err(ToplevelError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::{Toplevel, ToplevelLayout};

    fn toplevel(fullscreen: bool, activated: bool, minimized: bool, outputs: &[&str]) -> Toplevel {
        Toplevel {
            fullscreen,
            activated,
            minimized,
            outputs: outputs.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    #[test]
    fn foreign_toplevel_only_a_focused_shown_fullscreen_window_covers_its_outputs() {
        let toplevels = [
            // The focused fullscreen video on DP-1.
            toplevel(true, true, false, &["DP-1"]),
            // Fullscreen but not focused (another workspace or output): may
            // be hidden, never counts.
            toplevel(true, false, false, &["HDMI-A-1"]),
            // Fullscreen, focused, but minimized.
            toplevel(true, true, true, &["eDP-1"]),
            // A focused ordinary window says nothing about coverage.
            toplevel(false, true, false, &["eDP-1"]),
        ];
        let layout = ToplevelLayout::of(&toplevels);
        assert_eq!(layout.toplevels, 4);
        assert_eq!(layout.fullscreen.into_iter().collect::<Vec<_>>(), ["DP-1"]);
        // A fullscreen window spanning two outputs covers both.
        let layout = ToplevelLayout::of(&[toplevel(true, true, false, &["DP-1", "DP-2"])]);
        assert_eq!(layout.fullscreen.len(), 2);
        assert_eq!(ToplevelLayout::of(&[]), ToplevelLayout::default());
    }
}
