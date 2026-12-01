//! X11 adapter of the layout signal over EWMH (step X4), for X11 sessions
//! (Cinnamon, XFCE, MATE; decision `platform/x11-wayland-one-binary-runtime-choice` picks X11 when the environment names
//! no Wayland display).
//!
//! One `RustConnection` (no unsafe) to `DISPLAY`. The thread blocks in
//! `poll` on the connection and the monitor's stop pair; the server sends
//! only the events selected:
//!
//! - root: `PropertyNotify` (`_NET_CLIENT_LIST_STACKING`,
//!   `_NET_CURRENT_DESKTOP`, `_NET_SHOWING_DESKTOP`,
//!   `_NET_SUPPORTING_WM_CHECK`), `SubstructureNotify` (frames moving, maps
//!   and unmaps, override-redirect windows) and RandR output changes;
//! - each client of the stacking list: `PropertyNotify` of `_NET_WM_STATE`,
//!   `_NET_WM_DESKTOP`, `_NET_WM_WINDOW_TYPE`, `_NET_FRAME_EXTENTS` and
//!   `_GTK_FRAME_EXTENTS`. Every other property (`_NET_WM_USER_TIME` and
//!   `_NET_WM_NAME` change on every key press) is dropped by atom before any
//!   request, so it wakes this thread and nobody else.
//!
//! After the queued events are drained, one re-query (pipelined, one round
//! trip per kind of request) builds a [`Scene`]: client properties come from
//! a cache that only their `PropertyNotify` invalidates, geometry is read
//! again for the clients that can cover something. [`classify`] turns the
//! scene into the per-output view the snapshot monitor classifies; an
//! unchanged classification wakes nobody (decision `groups/source-dedup-revision-forwarding`).
//!
//! The output rectangles are the server's own (RandR CRTCs, decision `manager/snapshot-adapters-classify-by-rect`),
//! in root pixels like the window geometry. Untrusted properties are bounded
//! at the request (`long_length`), and the window counts are bounded
//! ([`MAX_WINDOWS`]) before anything is collected.
use std::{
    collections::HashMap,
    os::{fd::AsFd, unix::net::UnixStream},
};

use rustix::event::{PollFd, PollFlags};
use x11rb::{
    connection::Connection as _,
    errors::{ConnectionError, ReplyError},
    protocol::{
        Event,
        randr::{self, ConnectionExt as _},
        xproto::{self, ConnectionExt as _},
    },
    rust_connection::RustConnection,
};

use super::coverage::{OCCLUDED_COVERAGE, OutputView, Rect};
use super::snapshot::{Desktop, MAX_OUTPUTS, MAX_WINDOWS, Sink, valid_output};
use super::{DesktopError, valid_display};

/// `_NET_WM_DESKTOP` of a window on every desktop (EWMH 1.5 §5).
const ALL_DESKTOPS: u32 = 0xFFFF_FFFF;
/// RandR 1.3: `GetScreenResourcesCurrent`.
const RANDR_VERSION: (u32, u32) = (1, 3);
/// Atoms read from `_NET_WM_WINDOW_TYPE` and `_NET_WM_STATE`.
const MAX_TYPES: u32 = 16;
const MAX_STATES: u32 = 64;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_CLIENT_LIST_STACKING,
        _NET_CURRENT_DESKTOP,
        _NET_SHOWING_DESKTOP,
        _NET_SUPPORTING_WM_CHECK,
        _NET_WM_STATE,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_DESKTOP,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_WINDOW_TYPE_UTILITY,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_WINDOW_TYPE_TOOLBAR,
        _NET_WM_WINDOW_TYPE_MENU,
        _NET_WM_WINDOW_TYPE_SPLASH,
        _NET_WM_WINDOW_TYPE_NOTIFICATION,
        _NET_FRAME_EXTENTS,
        _GTK_FRAME_EXTENTS,
    }
}

/// `(x, y, width, height)` in root pixels.
pub(crate) type Area = (i32, i32, u32, u32);

fn rect_of(area: Area) -> Rect {
    let (x, y, width, height) = area;
    (
        f64::from(x),
        f64::from(y),
        f64::from(x) + f64::from(width),
        f64::from(y) + f64::from(height),
    )
}

/// What a client is for coverage, from its `_NET_WM_WINDOW_TYPE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// Normal, dialog or utility (also a window without the property, which
    /// EWMH reads as normal): covers the background.
    Window,
    /// The desktop (our background, a desktop manager) or a panel: never
    /// counts, as sway's bars do not.
    Desktop,
    /// Toolbars, menus, splash screens, notifications, unknown types: small
    /// or transient, never counted.
    Other,
}

/// Cached EWMH properties of one client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Props {
    pub(crate) role: Role,
    pub(crate) fullscreen: bool,
    pub(crate) hidden: bool,
    /// `_NET_WM_DESKTOP`; `None` without the property (shown everywhere).
    pub(crate) desktop: Option<u32>,
    /// `_NET_FRAME_EXTENTS`: left, right, top, bottom (the WM's frame).
    pub(crate) frame: [u32; 4],
    /// `_GTK_FRAME_EXTENTS`: the invisible shadow of client-side decorations.
    pub(crate) shadow: [u32; 4],
}

/// One shown client: its properties and the client window's own rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Client {
    pub(crate) props: Props,
    pub(crate) area: Area,
}

/// Everything the classification needs, read in one pass.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Scene {
    /// RandR outputs with a CRTC, by name.
    pub(crate) outputs: Vec<(String, Area)>,
    /// Mapped clients, stacking order (bottom to top).
    pub(crate) clients: Vec<Client>,
    pub(crate) current_desktop: Option<u32>,
    pub(crate) showing_desktop: bool,
    /// Mapped override-redirect `InputOutput` children of the root: lock
    /// screens, old fullscreen games, menus, tooltips.
    pub(crate) override_redirect: Vec<Area>,
}

/// The rectangle a client hides: its window grown by the WM frame (the
/// title bar hides the background too, as sway's `deco_rect`) and shrunk by
/// the transparent CSD shadow. `None` when nothing is left.
pub(crate) fn covered(client: &Client) -> Option<Rect> {
    let (x, y, width, height) = client.area;
    let [left, right, top, bottom] = client.props.frame.map(i64::from);
    let [shadow_left, shadow_right, shadow_top, shadow_bottom] = client.props.shadow.map(i64::from);
    let x0 = i64::from(x) - left + shadow_left;
    let y0 = i64::from(y) - top + shadow_top;
    let x1 = i64::from(x) + i64::from(width) + right - shadow_right;
    let y1 = i64::from(y) + i64::from(height) + bottom - shadow_bottom;
    // Coordinates stay far inside f64's exact integer range.
    (x1 > x0 && y1 > y0).then_some((x0 as f64, y0 as f64, x1 as f64, y1 as f64))
}

fn intersection(a: Rect, b: Rect) -> f64 {
    (a.2.min(b.2) - a.0.max(b.0)).max(0.) * (a.3.min(b.3) - a.1.max(b.1)).max(0.)
}

/// The per-output view of a scene.
///
/// A client counts when it is mapped, not `HIDDEN`, on the current desktop
/// (or all) and "show desktop" is off. A `FULLSCREEN` client makes the
/// output it overlaps most fullscreen; normal, dialog and utility windows
/// cover. An override-redirect window that covers at least
/// [`OCCLUDED_COVERAGE`] of an output makes it fullscreen too (a lock screen
/// or an old game that bypasses the window manager); menus and tooltips are
/// far below that.
///
/// # Errors
/// A scene over the output bound, or with a duplicate or invalid output name.
pub(crate) fn classify(scene: &Scene) -> Result<Desktop, &'static str> {
    if scene.outputs.len() > MAX_OUTPUTS {
        return Err("x11 outputs exceed bound");
    }
    let mut views: Vec<(&str, OutputView)> = Vec::with_capacity(scene.outputs.len());
    for (name, area) in &scene.outputs {
        if !valid_output(name) {
            return Err("x11 output name invalid");
        }
        views.push((name, OutputView::new(rect_of(*area))));
    }
    let current = |desktop: Option<u32>| {
        desktop.is_none_or(|desktop| {
            desktop == ALL_DESKTOPS
                || scene
                    .current_desktop
                    .is_none_or(|current| current == desktop)
        })
    };
    if !scene.showing_desktop {
        for client in &scene.clients {
            let props = &client.props;
            if props.hidden || !current(props.desktop) || props.role == Role::Desktop {
                continue;
            }
            let Some(rect) = covered(client) else {
                continue;
            };
            if props.fullscreen {
                let best = views
                    .iter_mut()
                    .map(|(_, view)| (intersection(rect, view.area), view))
                    .filter(|(shared, _)| *shared > 0.)
                    .max_by(|a, b| a.0.total_cmp(&b.0));
                if let Some((_, view)) = best {
                    view.fullscreen = true;
                }
            }
            if props.role == Role::Window {
                for (_, view) in &mut views {
                    if intersection(rect, view.area) > 0. {
                        view.windows.push(rect);
                    }
                }
            }
        }
    }
    for area in &scene.override_redirect {
        let rect = rect_of(*area);
        for (_, view) in &mut views {
            let (x0, y0, x1, y1) = view.area;
            let total = (x1 - x0) * (y1 - y0);
            if total > 0. && intersection(rect, view.area) >= OCCLUDED_COVERAGE * total {
                view.fullscreen = true;
            }
        }
    }
    let mut desktop = Desktop::new();
    for (name, view) in views {
        if desktop.insert(name.to_owned(), view).is_some() {
            return Err("duplicate x11 output");
        }
    }
    Ok(desktop)
}

/// The role of a `_NET_WM_TYPE` list: the first type this adapter knows
/// (EWMH lists them by preference); none at all reads as normal.
fn role(types: Option<&[u32]>, atoms: &Atoms) -> Role {
    let Some(types) = types.filter(|types| !types.is_empty()) else {
        return Role::Window;
    };
    types
        .iter()
        .find_map(|atom| match *atom {
            a if a == atoms._NET_WM_WINDOW_TYPE_NORMAL
                || a == atoms._NET_WM_WINDOW_TYPE_DIALOG
                || a == atoms._NET_WM_WINDOW_TYPE_UTILITY =>
            {
                Some(Role::Window)
            }
            a if a == atoms._NET_WM_WINDOW_TYPE_DESKTOP || a == atoms._NET_WM_WINDOW_TYPE_DOCK => {
                Some(Role::Desktop)
            }
            a if a == atoms._NET_WM_WINDOW_TYPE_TOOLBAR
                || a == atoms._NET_WM_WINDOW_TYPE_MENU
                || a == atoms._NET_WM_WINDOW_TYPE_SPLASH
                || a == atoms._NET_WM_WINDOW_TYPE_NOTIFICATION =>
            {
                Some(Role::Other)
            }
            _ => None,
        })
        .unwrap_or(Role::Other)
}

/// Four CARDINALs (frame extents), all zero when absent or malformed.
fn extents(values: Option<&[u32]>) -> [u32; 4] {
    // A frame wider than any screen is not a frame: ignore it.
    values
        .and_then(|values| <[u32; 4]>::try_from(values).ok())
        .filter(|values| values.iter().all(|value| *value <= 16384))
        .unwrap_or([0; 4])
}

/// The properties of a client from its raw 32-bit values (`None` = absent
/// or of the wrong type/format).
fn props(
    types: Option<&[u32]>,
    states: Option<&[u32]>,
    desktop: Option<&[u32]>,
    frame: Option<&[u32]>,
    shadow: Option<&[u32]>,
    atoms: &Atoms,
) -> Props {
    let states = states.unwrap_or_default();
    Props {
        role: role(types, atoms),
        fullscreen: states.contains(&atoms._NET_WM_STATE_FULLSCREEN),
        hidden: states.contains(&atoms._NET_WM_STATE_HIDDEN),
        desktop: desktop.and_then(|values| values.first().copied()),
        frame: extents(frame),
        shadow: extents(shadow),
    }
}

/// 32-bit values of a property reply of `kind` (any type for `None`);
/// `None` when absent, of another type or format.
fn card32s(reply: &xproto::GetPropertyReply, kind: Option<xproto::AtomEnum>) -> Option<Vec<u32>> {
    if kind.is_some_and(|kind| reply.type_ != u32::from(kind)) {
        return None;
    }
    reply.value32().map(Iterator::collect)
}

/// A reply, `None` for an X error (the window went away), or the broken
/// connection as an error.
fn reply<T>(result: Result<T, ReplyError>) -> Result<Option<T>, DesktopError> {
    match result {
        Ok(reply) => Ok(Some(reply)),
        Err(ReplyError::X11Error(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// An override-redirect child of the root.
#[derive(Clone, Copy, Debug)]
struct Unmanaged {
    area: Area,
    mapped: bool,
    /// `InputOutput` class; `None` until asked (an `InputOnly` window, such
    /// as muffin's guard window over the screen, shows nothing).
    visible_class: Option<bool>,
}

/// The adapter's knowledge of the display between events.
struct State {
    root: xproto::Window,
    atoms: Atoms,
    outputs: Vec<(String, Area)>,
    /// Stacking list (bottom to top) and the cached properties of each
    /// client (`None` = to be read).
    clients: Vec<xproto::Window>,
    props: HashMap<xproto::Window, Option<Props>>,
    unmanaged: HashMap<xproto::Window, Unmanaged>,
    current_desktop: Option<u32>,
    showing_desktop: bool,
    window_manager: bool,
    outputs_dirty: bool,
    list_dirty: bool,
    root_dirty: bool,
    geometry_dirty: bool,
    scan_unmanaged: bool,
}

impl State {
    fn new(root: xproto::Window, atoms: Atoms) -> Self {
        Self {
            root,
            atoms,
            outputs: Vec::new(),
            clients: Vec::new(),
            props: HashMap::new(),
            unmanaged: HashMap::new(),
            current_desktop: None,
            showing_desktop: false,
            window_manager: false,
            outputs_dirty: true,
            list_dirty: true,
            root_dirty: true,
            geometry_dirty: true,
            scan_unmanaged: true,
        }
    }

    /// Whether a client property can change what it covers.
    fn relevant(&self, atom: xproto::Atom) -> bool {
        let atoms = &self.atoms;
        [
            atoms._NET_WM_STATE,
            atoms._NET_WM_DESKTOP,
            atoms._NET_WM_WINDOW_TYPE,
            atoms._NET_FRAME_EXTENTS,
            atoms._GTK_FRAME_EXTENTS,
        ]
        .contains(&atom)
    }

    /// Whether a re-query is due. Without a window manager only the outputs
    /// and the root properties (a window manager starting) are followed.
    fn dirty(&self) -> bool {
        self.outputs_dirty
            || self.root_dirty
            || (self.window_manager
                && (self.list_dirty
                    || self.geometry_dirty
                    || self.scan_unmanaged
                    || self.props.values().any(Option::is_none)
                    || self
                        .unmanaged
                        .values()
                        .any(|window| window.mapped && window.visible_class.is_none())))
    }

    /// Notes what an event may have changed; requests nothing.
    fn handle(&mut self, event: &Event) {
        let root = self.root;
        match event {
            Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => self.outputs_dirty = true,
            Event::PropertyNotify(event) if event.window == root => {
                let atoms = &self.atoms;
                if event.atom == atoms._NET_CLIENT_LIST_STACKING {
                    self.list_dirty = true;
                } else if [
                    atoms._NET_CURRENT_DESKTOP,
                    atoms._NET_SHOWING_DESKTOP,
                    atoms._NET_SUPPORTING_WM_CHECK,
                ]
                .contains(&event.atom)
                {
                    self.root_dirty = true;
                }
            }
            Event::PropertyNotify(event) if self.relevant(event.atom) => {
                if let Some(props) = self.props.get_mut(&event.window) {
                    *props = None;
                }
            }
            Event::ConfigureNotify(event) if event.event == root => {
                if let Some(window) = self.unmanaged.get_mut(&event.window) {
                    window.area = (
                        i32::from(event.x),
                        i32::from(event.y),
                        u32::from(event.width),
                        u32::from(event.height),
                    );
                }
                self.geometry_dirty = true;
            }
            Event::CreateNotify(event) if event.parent == root && event.override_redirect => {
                if self.unmanaged.len() < MAX_WINDOWS {
                    self.unmanaged.insert(
                        event.window,
                        Unmanaged {
                            area: (
                                i32::from(event.x),
                                i32::from(event.y),
                                u32::from(event.width),
                                u32::from(event.height),
                            ),
                            mapped: false,
                            visible_class: None,
                        },
                    );
                }
            }
            Event::MapNotify(event) if event.event == root => {
                if let Some(window) = self.unmanaged.get_mut(&event.window) {
                    window.mapped = true;
                }
                self.geometry_dirty = true;
            }
            Event::UnmapNotify(event) if event.event == root => {
                if let Some(window) = self.unmanaged.get_mut(&event.window) {
                    window.mapped = false;
                }
                self.geometry_dirty = true;
            }
            Event::DestroyNotify(event) if event.event == root => {
                self.unmanaged.remove(&event.window);
                self.geometry_dirty = true;
            }
            Event::ReparentNotify(event) if event.event == root && event.parent != root => {
                self.unmanaged.remove(&event.window);
                self.geometry_dirty = true;
            }
            _ => {}
        }
    }

    /// Re-reads what the events invalidated and builds the scene. The outer
    /// error is a broken connection; the inner one a malformed display state
    /// (every output `Unknown` until the next good snapshot).
    fn refresh(
        &mut self,
        connection: &RustConnection,
    ) -> Result<Result<Scene, &'static str>, DesktopError> {
        if std::mem::take(&mut self.outputs_dirty) {
            self.outputs = outputs(connection, self.root)?;
        }
        if std::mem::take(&mut self.root_dirty) {
            self.read_root(connection)?;
        }
        if !self.window_manager {
            return Ok(Err("no EWMH window manager"));
        }
        if std::mem::take(&mut self.list_dirty)
            && let Err(fault) = self.read_list(connection)?
        {
            return Ok(Err(fault));
        }
        self.read_props(connection)?;
        if std::mem::take(&mut self.scan_unmanaged) {
            self.scan(connection)?;
        }
        self.read_classes(connection)?;
        self.geometry_dirty = false;
        let clients = self.read_geometry(connection)?;
        Ok(Ok(Scene {
            outputs: self.outputs.clone(),
            clients,
            current_desktop: self.current_desktop,
            showing_desktop: self.showing_desktop,
            override_redirect: self
                .unmanaged
                .values()
                .filter(|window| window.mapped && window.visible_class == Some(true))
                .map(|window| window.area)
                .collect(),
        }))
    }

    /// Current desktop, "show desktop" and whether an EWMH window manager
    /// runs (`_NET_SUPPORTING_WM_CHECK` names a window that names itself).
    fn read_root(&mut self, connection: &RustConnection) -> Result<(), DesktopError> {
        let atoms = &self.atoms;
        let cardinal = |window, atom| {
            connection.get_property(false, window, atom, xproto::AtomEnum::CARDINAL, 0, 1)
        };
        let check = |window| {
            connection.get_property(
                false,
                window,
                atoms._NET_SUPPORTING_WM_CHECK,
                xproto::AtomEnum::WINDOW,
                0,
                1,
            )
        };
        let current = cardinal(self.root, atoms._NET_CURRENT_DESKTOP)?;
        let showing = cardinal(self.root, atoms._NET_SHOWING_DESKTOP)?;
        let supporting = check(self.root)?;
        let first = |reply: Option<xproto::GetPropertyReply>| {
            reply.and_then(|reply| reply.value32().and_then(|mut values| values.next()))
        };
        self.current_desktop = first(reply(current.reply())?);
        self.showing_desktop = first(reply(showing.reply())?).is_some_and(|value| value != 0);
        let window_manager = match first(reply(supporting.reply())?) {
            Some(window) => first(reply(check(window)?.reply())?) == Some(window),
            None => false,
        };
        if window_manager && !self.window_manager {
            // A (new) window manager: its list is the one to read.
            self.list_dirty = true;
            self.geometry_dirty = true;
        }
        self.window_manager = window_manager;
        Ok(())
    }

    /// The stacking list; new clients are watched, gone ones forgotten.
    fn read_list(
        &mut self,
        connection: &RustConnection,
    ) -> Result<Result<(), &'static str>, DesktopError> {
        let longs = u32::try_from(MAX_WINDOWS).expect("window bound fits u32");
        let list = connection
            .get_property(
                false,
                self.root,
                self.atoms._NET_CLIENT_LIST_STACKING,
                xproto::AtomEnum::WINDOW,
                0,
                longs,
            )?
            .reply()?;
        if list.bytes_after > 0 {
            return Ok(Err("x11 client list exceeds window bound"));
        }
        let Some(clients) = card32s(&list, Some(xproto::AtomEnum::WINDOW)) else {
            // A window manager without a list yet: nothing covers anything.
            self.clients.clear();
            self.props.clear();
            return Ok(Ok(()));
        };
        self.props.retain(|window, _| clients.contains(window));
        for window in &clients {
            if !self.props.contains_key(window) {
                // A gone window answers with an error event, ignored.
                connection.change_window_attributes(
                    *window,
                    &xproto::ChangeWindowAttributesAux::new()
                        .event_mask(xproto::EventMask::PROPERTY_CHANGE),
                )?;
                self.props.insert(*window, None);
            }
        }
        self.clients = clients;
        Ok(Ok(()))
    }

    /// Reads the properties of every client whose cache entry is stale.
    fn read_props(&mut self, connection: &RustConnection) -> Result<(), DesktopError> {
        let stale: Vec<xproto::Window> = self
            .props
            .iter()
            .filter(|(_, props)| props.is_none())
            .map(|(window, _)| *window)
            .collect();
        if stale.is_empty() {
            return Ok(());
        }
        let atoms = &self.atoms;
        let property = |window, atom, kind: xproto::AtomEnum, longs| {
            connection.get_property(false, window, atom, kind, 0, longs)
        };
        let cookies = stale
            .iter()
            .map(|window| {
                Ok([
                    property(
                        *window,
                        atoms._NET_WM_WINDOW_TYPE,
                        xproto::AtomEnum::ATOM,
                        MAX_TYPES,
                    )?,
                    property(
                        *window,
                        atoms._NET_WM_STATE,
                        xproto::AtomEnum::ATOM,
                        MAX_STATES,
                    )?,
                    property(
                        *window,
                        atoms._NET_WM_DESKTOP,
                        xproto::AtomEnum::CARDINAL,
                        1,
                    )?,
                    property(
                        *window,
                        atoms._NET_FRAME_EXTENTS,
                        xproto::AtomEnum::CARDINAL,
                        4,
                    )?,
                    property(
                        *window,
                        atoms._GTK_FRAME_EXTENTS,
                        xproto::AtomEnum::CARDINAL,
                        4,
                    )?,
                ])
            })
            .collect::<Result<Vec<_>, ConnectionError>>()?;
        for (window, cookies) in stale.into_iter().zip(cookies) {
            let mut values: [Option<Vec<u32>>; 5] = Default::default();
            let mut gone = false;
            for (slot, cookie) in values.iter_mut().zip(cookies) {
                match reply(cookie.reply())? {
                    Some(reply) => *slot = card32s(&reply, None),
                    None => gone = true,
                }
            }
            if gone {
                // Gone meanwhile: the next stacking list drops it.
                self.props.remove(&window);
                continue;
            }
            let [types, states, desktop, frame, shadow] = values;
            let props = props(
                types.as_deref(),
                states.as_deref(),
                desktop.as_deref(),
                frame.as_deref(),
                shadow.as_deref(),
                atoms,
            );
            self.props.insert(window, Some(props));
        }
        Ok(())
    }

    /// The override-redirect children of the root, once per connection;
    /// later ones arrive as `CreateNotify`.
    fn scan(&mut self, connection: &RustConnection) -> Result<(), DesktopError> {
        let tree = connection.query_tree(self.root)?.reply()?;
        let children: Vec<_> = tree.children.into_iter().take(MAX_WINDOWS).collect();
        let cookies = children
            .iter()
            .map(|window| {
                Ok((
                    connection.get_window_attributes(*window)?,
                    connection.get_geometry(*window)?,
                ))
            })
            .collect::<Result<Vec<_>, ConnectionError>>()?;
        for (window, (attributes, geometry)) in children.into_iter().zip(cookies) {
            let (Some(attributes), Some(geometry)) =
                (reply(attributes.reply())?, reply(geometry.reply())?)
            else {
                continue;
            };
            if attributes.override_redirect && self.unmanaged.len() < MAX_WINDOWS {
                self.unmanaged.insert(
                    window,
                    Unmanaged {
                        area: (
                            i32::from(geometry.x),
                            i32::from(geometry.y),
                            u32::from(geometry.width),
                            u32::from(geometry.height),
                        ),
                        mapped: attributes.map_state == xproto::MapState::VIEWABLE,
                        visible_class: Some(attributes.class == xproto::WindowClass::INPUT_OUTPUT),
                    },
                );
            }
        }
        Ok(())
    }

    /// The window class of mapped override-redirect windows not asked yet.
    fn read_classes(&mut self, connection: &RustConnection) -> Result<(), DesktopError> {
        let unknown: Vec<_> = self
            .unmanaged
            .iter()
            .filter(|(_, window)| window.mapped && window.visible_class.is_none())
            .map(|(window, _)| *window)
            .collect();
        let cookies = unknown
            .iter()
            .map(|window| connection.get_window_attributes(*window))
            .collect::<Result<Vec<_>, ConnectionError>>()?;
        for (window, cookie) in unknown.into_iter().zip(cookies) {
            match reply(cookie.reply())? {
                Some(attributes) => {
                    if let Some(entry) = self.unmanaged.get_mut(&window) {
                        entry.visible_class =
                            Some(attributes.class == xproto::WindowClass::INPUT_OUTPUT);
                    }
                }
                None => {
                    self.unmanaged.remove(&window);
                }
            }
        }
        Ok(())
    }

    /// Map state and root rectangle of every client that could count, in
    /// stacking order.
    fn read_geometry(&self, connection: &RustConnection) -> Result<Vec<Client>, DesktopError> {
        let candidates: Vec<(xproto::Window, Props)> = self
            .clients
            .iter()
            .filter_map(|window| Some((*window, (*self.props.get(window)?)?)))
            .filter(|(_, props)| props.role != Role::Desktop && !props.hidden)
            .collect();
        let cookies = candidates
            .iter()
            .map(|(window, _)| {
                Ok((
                    connection.get_window_attributes(*window)?,
                    connection.get_geometry(*window)?,
                    connection.translate_coordinates(*window, self.root, 0, 0)?,
                ))
            })
            .collect::<Result<Vec<_>, ConnectionError>>()?;
        let mut clients = Vec::with_capacity(candidates.len());
        for ((_, props), (attributes, geometry, origin)) in candidates.into_iter().zip(cookies) {
            let attributes = reply(attributes.reply())?;
            let geometry = reply(geometry.reply())?;
            let origin = reply(origin.reply())?;
            let (Some(attributes), Some(geometry), Some(origin)) = (attributes, geometry, origin)
            else {
                continue;
            };
            if attributes.map_state != xproto::MapState::VIEWABLE {
                continue;
            }
            clients.push(Client {
                props,
                area: (
                    i32::from(origin.dst_x),
                    i32::from(origin.dst_y),
                    u32::from(geometry.width),
                    u32::from(geometry.height),
                ),
            });
        }
        Ok(clients)
    }
}

/// The connected RandR outputs with a CRTC (two pipelined round trips).
fn outputs(
    connection: &RustConnection,
    root: xproto::Window,
) -> Result<Vec<(String, Area)>, DesktopError> {
    let resources = connection
        .randr_get_screen_resources_current(root)?
        .reply()?;
    let timestamp = resources.config_timestamp;
    let infos = resources
        .outputs
        .iter()
        .take(MAX_OUTPUTS)
        .map(|output| connection.randr_get_output_info(*output, timestamp))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|cookie| cookie.reply())
        .collect::<Result<Vec<_>, _>>()?;
    let active: Vec<_> = infos
        .into_iter()
        .filter(|info| info.connection == randr::Connection::CONNECTED && info.crtc != 0)
        .collect();
    let crtcs = active
        .iter()
        .map(|info| connection.randr_get_crtc_info(info.crtc, timestamp))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|cookie| cookie.reply())
        .collect::<Result<Vec<_>, _>>()?;
    Ok(active
        .into_iter()
        .zip(crtcs)
        .filter(|(_, crtc)| crtc.mode != 0 && crtc.width > 0 && crtc.height > 0)
        .map(|(info, crtc)| {
            (
                String::from_utf8_lossy(&info.name).into_owned(),
                (
                    i32::from(crtc.x),
                    i32::from(crtc.y),
                    u32::from(crtc.width),
                    u32::from(crtc.height),
                ),
            )
        })
        .collect())
}

/// Waits until the connection is readable or `stop` is shut down; false
/// only when stopped.
pub(super) fn wait(stop: &UnixStream, connection: &impl AsFd) -> Result<bool, DesktopError> {
    let mut fds = [
        PollFd::new(stop, PollFlags::IN),
        PollFd::new(connection, PollFlags::IN),
    ];
    match rustix::event::poll(&mut fds, None) {
        Err(rustix::io::Errno::INTR) => return Ok(true),
        other => {
            other?;
        }
    }
    Ok(fds[0].revents().is_empty())
}

/// One connection lifetime on the X display `display`; `Ok(false)` once
/// `stop` is shut down.
pub(crate) fn session(
    display: &str,
    stop: &UnixStream,
    sink: &mut Sink<'_>,
) -> Result<bool, DesktopError> {
    if !valid_display(display) {
        return Err(DesktopError::Message("invalid DISPLAY".into()));
    }
    let (connection, screen) = RustConnection::connect(Some(display))?;
    let root = connection
        .setup()
        .roots
        .get(screen)
        .ok_or(DesktopError::Message("X screen missing".into()))?
        .root;
    let atoms = Atoms::new(&connection)?.reply()?;
    let version = connection
        .randr_query_version(RANDR_VERSION.0, RANDR_VERSION.1)?
        .reply()?;
    if (version.major_version, version.minor_version) < RANDR_VERSION {
        return Err(DesktopError::Message("RandR 1.3 required".into()));
    }
    connection
        .randr_select_input(
            root,
            randr::NotifyMask::SCREEN_CHANGE
                | randr::NotifyMask::CRTC_CHANGE
                | randr::NotifyMask::OUTPUT_CHANGE,
        )?
        .check()?;
    connection
        .change_window_attributes(
            root,
            &xproto::ChangeWindowAttributesAux::new().event_mask(
                xproto::EventMask::PROPERTY_CHANGE | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
            ),
        )?
        .check()?;
    let mut state = State::new(root, atoms);
    loop {
        let mut events = 0;
        while let Some(event) = connection.poll_for_event()? {
            events += 1;
            state.handle(&event);
        }
        sink.events(events);
        if state.dirty() {
            let scene = state.refresh(&connection)?;
            sink.snapshot(scene.and_then(|scene| classify(&scene)));
            // The round trips may have queued events: drain before waiting.
            continue;
        }
        connection.flush()?;
        if !wait(stop, connection.stream())? {
            return Ok(false);
        }
    }
}

#[cfg(test)]
#[path = "x11_tests.rs"]
pub(crate) mod tests;
