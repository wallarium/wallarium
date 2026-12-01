//! X11 side of the desktop profile (step X2): reads the window manager's
//! stacking order, finds the desktop managers' windows and sends the restack
//! that `desktop_stacking::decide` asks for.
//!
//! The order is `_NET_CLIENT_LIST_STACKING` (EWMH: bottom to top) of a
//! window manager whose `_NET_SUPPORTING_WM_CHECK` is valid. Without such a
//! window manager there is no order to read and nothing to dock against:
//! the background stays where the server put it and no profile is reported.
//!
//! Every property is bounded at the request (`long_length`), so another
//! client's oversized property is never transferred; a window that vanished
//! between the list and its query only drops out of this decision.

use std::{collections::HashMap, time::Instant};

use x11rb::{
    errors::ReplyError,
    protocol::xproto::{self, ConnectionExt as _},
};

use crate::{
    desktop_stacking::{
        DesktopManager, DesktopStacking, Direction, Docking, Entry, Restack, RestackMethod, decide,
        manager_from_class, restack_method,
    },
    x11::{APPLICATION, CrtcGeometry, Display, X11Error, request_error},
};

/// Clients read from `_NET_CLIENT_LIST_STACKING`, as `snapshot::MAX_WINDOWS`
/// in wlr-app; a longer list is refused (no decision) rather than truncated.
const MAX_CLIENTS: u32 = 4096;
/// Atoms read from `_NET_SUPPORTED`.
const MAX_SUPPORTED: u32 = 1024;
/// Atoms read from a `_NET_WM_WINDOW_TYPE`.
const MAX_TYPES: u32 = 16;
/// `WM_CLASS` bytes read, in 4-byte units.
const WM_CLASS_LONGS: u32 = 64;
/// `_NET_RESTACK_WINDOW` source indication of a pager (EWMH 1.5 §4).
const SOURCE_PAGER: u32 = 2;

/// What a listed client is, once known (cached per XID: a type is set before
/// map and a client does not change it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// A desktop manager's `DESKTOP` window.
    Manager(DesktopManager),
    /// Anything else, including the backgrounds of other outputs.
    Other,
}

/// The docking of one background window against the desktop managers.
#[derive(Debug, Default)]
pub(crate) struct DesktopDock {
    docking: Docking,
    /// The window manager's restack method; `None` without an EWMH window
    /// manager. Read again after `_NET_SUPPORTING_WM_CHECK` changes.
    method: Option<Option<RestackMethod>>,
    kinds: HashMap<u32, Kind>,
    /// Why the last decision was skipped, logged once per cause.
    skipped: Option<&'static str>,
}

impl DesktopDock {
    /// The window manager may have changed: check it again next time.
    pub(crate) fn window_manager_changed(&mut self) {
        self.method = None;
    }

    /// The latest profile.
    pub(crate) fn stacking(&self) -> Option<DesktopStacking> {
        self.docking.stacking()
    }

    /// The background window is gone.
    pub(crate) fn forget(&mut self) {
        self.docking.forget();
    }

    /// Re-decides the stacking of `own` on `output` and sends the restack
    /// the rule asks for. Only a broken connection is an error; X errors of
    /// single windows (gone meanwhile) leave them out of the decision.
    pub(crate) fn refresh(
        &mut self,
        display: &Display,
        own: u32,
        output: CrtcGeometry,
        now: Instant,
    ) -> Result<(), X11Error> {
        let method = match self.method {
            Some(method) => method,
            None => {
                let method = window_manager(display)?;
                self.method = Some(method);
                method
            }
        };
        let Some(method) = method else {
            self.skip("no EWMH window manager: the background is not docked");
            self.docking.forget();
            return Ok(());
        };
        let Some(clients) = client_list(display)? else {
            self.skip("no readable _NET_CLIENT_LIST_STACKING: the background is not docked");
            self.docking.forget();
            return Ok(());
        };
        self.skipped = None;
        self.kinds.retain(|window, _| clients.contains(window));
        self.classify(display, &clients)?;
        let stack = self.entries(display, &clients, own, output)?;
        let Some(decision) = decide(&stack) else {
            // Not managed yet: the list will change once it is.
            return Ok(());
        };
        if let Some(restack) = self.docking.observe(decision, now) {
            send_restack(display, own, restack, method)?;
        }
        Ok(())
    }

    fn skip(&mut self, reason: &'static str) {
        if self.skipped != Some(reason) {
            eprintln!("X11 desktop: {reason}");
            self.skipped = Some(reason);
        }
    }

    /// Reads the type (and for `DESKTOP` windows the class) of every client
    /// not yet known: two pipelined round trips at most.
    fn classify(&mut self, display: &Display, clients: &[u32]) -> Result<(), X11Error> {
        let stage = "desktop windows";
        let connection = &display.connection;
        let atoms = &display.atoms;
        let unknown: Vec<u32> = clients
            .iter()
            .copied()
            .filter(|window| !self.kinds.contains_key(window))
            .collect();
        let cookies = unknown
            .iter()
            .map(|window| {
                connection.get_property(
                    false,
                    *window,
                    atoms._NET_WM_WINDOW_TYPE,
                    xproto::AtomEnum::ATOM,
                    0,
                    MAX_TYPES,
                )
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| request_error(stage, error))?;
        let mut desktops = Vec::new();
        for (window, cookie) in unknown.iter().zip(cookies) {
            let Some(reply) = reply(cookie.reply(), stage)? else {
                continue;
            };
            let desktop = reply.type_ == u32::from(xproto::AtomEnum::ATOM)
                && reply
                    .value32()
                    .is_some_and(|mut types| types.any(|t| t == atoms._NET_WM_WINDOW_TYPE_DESKTOP));
            if desktop {
                desktops.push(*window);
            } else {
                self.kinds.insert(*window, Kind::Other);
            }
        }
        let cookies = desktops
            .iter()
            .map(|window| {
                connection.get_property(
                    false,
                    *window,
                    xproto::AtomEnum::WM_CLASS,
                    xproto::AtomEnum::STRING,
                    0,
                    WM_CLASS_LONGS,
                )
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| request_error(stage, error))?;
        for (window, cookie) in desktops.iter().zip(cookies) {
            let Some(reply) = reply(cookie.reply(), stage)? else {
                continue;
            };
            self.kinds.insert(*window, kind_from_class(&reply.value));
        }
        Ok(())
    }

    /// The stacking order as the rule sees it: desktop manager windows that
    /// overlap the background's output, the background, everything else.
    fn entries(
        &self,
        display: &Display,
        clients: &[u32],
        own: u32,
        output: CrtcGeometry,
    ) -> Result<Vec<Entry>, X11Error> {
        let stage = "desktop windows";
        let connection = &display.connection;
        let managers: Vec<(u32, DesktopManager)> = clients
            .iter()
            .filter(|window| **window != own)
            .filter_map(|window| match self.kinds.get(window) {
                Some(Kind::Manager(manager)) => Some((*window, *manager)),
                _ => None,
            })
            .collect();
        let cookies = managers
            .iter()
            .map(|(window, _)| {
                Ok((
                    connection.get_geometry(*window)?,
                    connection.translate_coordinates(*window, display.root, 0, 0)?,
                ))
            })
            .collect::<Result<Vec<_>, x11rb::errors::ConnectionError>>()
            .map_err(|error| request_error(stage, error))?;
        let mut overlapping = Vec::new();
        for ((window, manager), (geometry, origin)) in managers.into_iter().zip(cookies) {
            let geometry = reply(geometry.reply(), stage)?;
            let origin = reply(origin.reply(), stage)?;
            if let (Some(geometry), Some(origin)) = (geometry, origin) {
                let area = (
                    i32::from(origin.dst_x),
                    i32::from(origin.dst_y),
                    u32::from(geometry.width),
                    u32::from(geometry.height),
                );
                if overlaps(area, output) {
                    overlapping.push((window, manager));
                }
            }
        }
        Ok(clients
            .iter()
            .map(|window| {
                if *window == own {
                    return Entry::Own;
                }
                overlapping
                    .iter()
                    .find(|(candidate, _)| candidate == window)
                    .map_or(Entry::Other, |(window, manager)| Entry::Manager {
                        window: *window,
                        manager: *manager,
                    })
            })
            .collect())
    }
}

/// The kind of a `DESKTOP` window by its `WM_CLASS`: the backgrounds of
/// other outputs (ours) are not desktop managers.
fn kind_from_class(wm_class: &[u8]) -> Kind {
    let ours = wm_class
        .split(|byte| *byte == 0)
        .next()
        .is_some_and(|instance| instance == APPLICATION.as_bytes());
    if ours {
        Kind::Other
    } else {
        Kind::Manager(manager_from_class(wm_class))
    }
}

/// Whether a window rectangle `(x, y, width, height)` shares area with the output.
fn overlaps(window: (i32, i32, u32, u32), output: CrtcGeometry) -> bool {
    let (x, y, width, height) = (
        i64::from(window.0),
        i64::from(window.1),
        i64::from(window.2),
        i64::from(window.3),
    );
    let (ox, oy, ow, oh) = (
        i64::from(output.x),
        i64::from(output.y),
        i64::from(output.width),
        i64::from(output.height),
    );
    width > 0 && height > 0 && x < ox + ow && ox < x + width && y < oy + oh && oy < y + height
}

/// A reply, `None` for an X error (the window went away), or the broken
/// connection as an error.
fn reply<T>(result: Result<T, ReplyError>, stage: &'static str) -> Result<Option<T>, X11Error> {
    match result {
        Ok(reply) => Ok(Some(reply)),
        Err(ReplyError::X11Error(_)) => Ok(None),
        Err(error) => Err(request_error(stage, error)),
    }
}

/// The restack method of the running EWMH window manager, `None` without
/// one: `_NET_SUPPORTING_WM_CHECK` on the root must name a window that names
/// itself (a stale property after a crash names a dead or foreign window).
fn window_manager(display: &Display) -> Result<Option<RestackMethod>, X11Error> {
    let stage = "window manager";
    let connection = &display.connection;
    let atoms = &display.atoms;
    let check = |window: u32| -> Result<Option<u32>, X11Error> {
        let cookie = connection
            .get_property(
                false,
                window,
                atoms._NET_SUPPORTING_WM_CHECK,
                xproto::AtomEnum::WINDOW,
                0,
                1,
            )
            .map_err(|error| request_error(stage, error))?;
        Ok(reply(cookie.reply(), stage)?
            .and_then(|reply| reply.value32().and_then(|mut values| values.next())))
    };
    let Some(supporting) = check(display.root)? else {
        return Ok(None);
    };
    if check(supporting)? != Some(supporting) {
        return Ok(None);
    }
    let cookie = connection
        .get_property(
            false,
            display.root,
            atoms._NET_SUPPORTED,
            xproto::AtomEnum::ATOM,
            0,
            MAX_SUPPORTED,
        )
        .map_err(|error| request_error(stage, error))?;
    let supported = reply(cookie.reply(), stage)?.is_some_and(|reply| {
        reply
            .value32()
            .is_some_and(|mut listed| listed.any(|atom| atom == atoms._NET_RESTACK_WINDOW))
    });
    Ok(Some(restack_method(supported)))
}

/// `_NET_CLIENT_LIST_STACKING`, bottom to top; `None` when absent, of the
/// wrong type or longer than [`MAX_CLIENTS`].
fn client_list(display: &Display) -> Result<Option<Vec<u32>>, X11Error> {
    let stage = "client list";
    let cookie = display
        .connection
        .get_property(
            false,
            display.root,
            display.atoms._NET_CLIENT_LIST_STACKING,
            xproto::AtomEnum::WINDOW,
            0,
            MAX_CLIENTS,
        )
        .map_err(|error| request_error(stage, error))?;
    Ok(reply(cookie.reply(), stage)?.and_then(|reply| {
        (reply.type_ == u32::from(xproto::AtomEnum::WINDOW) && reply.bytes_after == 0)
            .then(|| reply.value32().map(Iterator::collect))
            .flatten()
    }))
}

/// Sends one restack of `own` relative to the sibling.
fn send_restack(
    display: &Display,
    own: u32,
    restack: Restack,
    method: RestackMethod,
) -> Result<(), X11Error> {
    let stage = "restack";
    let connection = &display.connection;
    let mode = match restack.direction {
        Direction::Above => xproto::StackMode::ABOVE,
        Direction::Below => xproto::StackMode::BELOW,
    };
    match method {
        RestackMethod::NetRestackWindow => {
            let event = xproto::ClientMessageEvent::new(
                32,
                own,
                display.atoms._NET_RESTACK_WINDOW,
                [SOURCE_PAGER, restack.sibling, u32::from(mode), 0, 0],
            );
            connection
                .send_event(
                    false,
                    display.root,
                    xproto::EventMask::SUBSTRUCTURE_REDIRECT
                        | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                    event,
                )
                .map_err(|error| request_error(stage, error))?;
        }
        RestackMethod::ConfigureRequest => {
            connection
                .configure_window(
                    own,
                    &xproto::ConfigureWindowAux::new()
                        .sibling(restack.sibling)
                        .stack_mode(mode),
                )
                .map_err(|error| request_error(stage, error))?;
        }
    }
    Ok(())
}

/// One line for stderr about a new profile (variant names: the status codes
/// belong to the protocol, which the host maps to).
pub(crate) fn describe(stacking: &DesktopStacking) -> String {
    let mut line = match stacking.manager {
        Some(manager) => format!("X11 desktop manager {manager:?}"),
        None => "X11 desktop manager none".to_owned(),
    };
    line.push_str(&format!(": background {:?}", stacking.rule));
    for warning in stacking.warnings() {
        line.push_str(&format!("; {warning:?}"));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_stacking::StackingRule;

    #[test]
    fn our_own_backgrounds_are_not_desktop_managers() {
        assert_eq!(kind_from_class(b"wallarium\0wallarium\0"), Kind::Other);
        assert_eq!(
            kind_from_class(b"xfdesktop\0Xfdesktop\0"),
            Kind::Manager(DesktopManager::Xfdesktop)
        );
        // An unnamed DESKTOP client is an unknown manager, not ours.
        assert_eq!(kind_from_class(b""), Kind::Manager(DesktopManager::Unknown));
        assert_eq!(
            kind_from_class(b"wallarium-x\0W\0"),
            Kind::Manager(DesktopManager::Unknown)
        );
    }

    #[test]
    fn overlap_needs_shared_area() {
        let output = CrtcGeometry {
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        // One window per monitor (nemo) on the left monitor: touching edge only.
        assert!(!overlaps((0, 0, 1920, 1080), output));
        assert!(overlaps((1920, 0, 1920, 1080), output));
        // One window over the whole screen (caja).
        assert!(overlaps((0, 0, 3840, 1080), output));
        assert!(!overlaps((1920, 1080, 1920, 1080), output));
        assert!(!overlaps((2000, 10, 0, 0), output));
        assert!(overlaps((-100, -100, 2100, 200), output));
    }

    #[test]
    fn profile_line_names_manager_rule_and_warnings() {
        let line = describe(&DesktopStacking {
            manager: Some(DesktopManager::Caja),
            rule: StackingRule::AboveManager,
            held: true,
            budget_spent: false,
        });
        assert_eq!(
            line,
            "X11 desktop manager Caja: background AboveManager; DesktopIconsHidden"
        );
        let line = describe(&DesktopStacking {
            manager: None,
            rule: StackingRule::Bottom,
            held: true,
            budget_spent: false,
        });
        assert_eq!(line, "X11 desktop manager none: background Bottom");
    }

    /// Live check without a real desktop (rootful Xwayland, no window
    /// manager): this test plays a minimal EWMH window manager (a valid
    /// `_NET_SUPPORTING_WM_CHECK`, `_NET_CLIENT_LIST_STACKING` rewritten from
    /// the root's children after every change, no `_NET_RESTACK_WINDOW`, so
    /// restacks arrive as ConfigureWindow and the server carries them out)
    /// and a desktop manager: a `DESKTOP` window over the screen with
    /// `WM_CLASS` from `FAKE_DESKTOP_CLASS` (`instance,Class`, default
    /// `xfdesktop,Xfdesktop`), lowered to the bottom as nemo and caja do on
    /// map. With `FAKE_FULLSCREEN=1` it also maps a normal window with
    /// `_NET_WM_STATE_FULLSCREEN` over the screen. After `FAKE_RESTART_S`
    /// seconds the desktop window is destroyed and a new one is mapped and
    /// lowered (a restarted manager); the test ends after `FAKE_SECONDS`.
    /// It prints the stacking order (bottom to top) after each step.
    ///
    /// `DISPLAY=:N FAKE_SECONDS=20 cargo test -p wlr-platform live_fake_desktop -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a running X server without a window manager"]
    fn live_fake_desktop_session() {
        use std::time::Duration;
        use x11rb::{connection::Connection as _, protocol::Event, wrapper::ConnectionExt as _};
        let env =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
        let seconds: u64 = env("FAKE_SECONDS", "20").parse().expect("FAKE_SECONDS");
        let restart: u64 = env("FAKE_RESTART_S", "10").parse().expect("FAKE_RESTART_S");
        let class = env("FAKE_DESKTOP_CLASS", "xfdesktop,Xfdesktop").replace(',', "\0") + "\0";
        let fullscreen = env("FAKE_FULLSCREEN", "0") == "1";
        let display = Display::connect().expect("connect");
        let connection = &display.connection;
        let atoms = &display.atoms;
        let root = display.root;
        let intern = |name: &str| {
            connection
                .intern_atom(false, name.as_bytes())
                .expect("request")
                .reply()
                .expect("atom")
                .atom
        };
        let fullscreen_atom = intern("_NET_WM_STATE_FULLSCREEN");
        let current_desktop = intern("_NET_CURRENT_DESKTOP");
        let (width, height) = {
            let screen = &connection.setup().roots[display.screen];
            (screen.width_in_pixels, screen.height_in_pixels)
        };
        let window = |class: &[u8], window_type: u32, states: &[u32]| {
            let id = connection.generate_id().expect("id");
            connection
                .create_window(
                    display.root_depth,
                    id,
                    root,
                    0,
                    0,
                    width,
                    height,
                    0,
                    xproto::WindowClass::INPUT_OUTPUT,
                    display.root_visual,
                    &xproto::CreateWindowAux::new().background_pixel(0x0030_3030),
                )
                .expect("create");
            connection
                .change_property32(
                    xproto::PropMode::REPLACE,
                    id,
                    atoms._NET_WM_WINDOW_TYPE,
                    xproto::AtomEnum::ATOM,
                    &[window_type],
                )
                .expect("type");
            connection
                .change_property8(
                    xproto::PropMode::REPLACE,
                    id,
                    xproto::AtomEnum::WM_CLASS,
                    xproto::AtomEnum::STRING,
                    class,
                )
                .expect("class");
            connection
                .change_property32(
                    xproto::PropMode::REPLACE,
                    id,
                    atoms._NET_WM_STATE,
                    xproto::AtomEnum::ATOM,
                    states,
                )
                .expect("state");
            connection
                .change_property32(
                    xproto::PropMode::REPLACE,
                    id,
                    atoms._NET_WM_DESKTOP,
                    xproto::AtomEnum::CARDINAL,
                    &[0],
                )
                .expect("desktop");
            connection.map_window(id).expect("map");
            id
        };
        // The window manager: check window, supported list, current desktop.
        let check = connection.generate_id().expect("id");
        connection
            .create_window(
                0,
                check,
                root,
                -10,
                -10,
                1,
                1,
                0,
                xproto::WindowClass::INPUT_ONLY,
                0,
                &xproto::CreateWindowAux::new().override_redirect(1),
            )
            .expect("check window");
        for target in [root, check] {
            connection
                .change_property32(
                    xproto::PropMode::REPLACE,
                    target,
                    atoms._NET_SUPPORTING_WM_CHECK,
                    xproto::AtomEnum::WINDOW,
                    &[check],
                )
                .expect("check");
        }
        connection
            .change_property32(
                xproto::PropMode::REPLACE,
                root,
                atoms._NET_SUPPORTED,
                xproto::AtomEnum::ATOM,
                &[
                    atoms._NET_CLIENT_LIST_STACKING,
                    atoms._NET_WM_STATE,
                    fullscreen_atom,
                ],
            )
            .expect("supported");
        connection
            .change_property32(
                xproto::PropMode::REPLACE,
                root,
                current_desktop,
                xproto::AtomEnum::CARDINAL,
                &[0],
            )
            .expect("current desktop");
        connection
            .change_window_attributes(
                root,
                &xproto::ChangeWindowAttributesAux::new()
                    .event_mask(xproto::EventMask::SUBSTRUCTURE_NOTIFY),
            )
            .expect("root events");
        // Clients: mapped InputOutput children of the root that are not
        // override-redirect, bottom to top, as a real WM would list them.
        let clients = || -> Vec<u32> {
            let tree = connection
                .query_tree(root)
                .expect("request")
                .reply()
                .expect("tree");
            tree.children
                .into_iter()
                .filter(|child| {
                    connection
                        .get_window_attributes(*child)
                        .ok()
                        .and_then(|cookie| cookie.reply().ok())
                        .is_some_and(|attributes| {
                            attributes.map_state == xproto::MapState::VIEWABLE
                                && !attributes.override_redirect
                                && attributes.class == xproto::WindowClass::INPUT_OUTPUT
                        })
                })
                .collect()
        };
        let publish = || {
            connection
                .change_property32(
                    xproto::PropMode::REPLACE,
                    root,
                    atoms._NET_CLIENT_LIST_STACKING,
                    xproto::AtomEnum::WINDOW,
                    &clients(),
                )
                .expect("client list");
            connection.flush().expect("flush");
        };
        let print = |step: &str| {
            println!("== {step}: stacking bottom to top");
            for child in clients() {
                let class = connection
                    .get_property(
                        false,
                        child,
                        xproto::AtomEnum::WM_CLASS,
                        xproto::AtomEnum::STRING,
                        0,
                        64,
                    )
                    .expect("request")
                    .reply()
                    .map(|reply| String::from_utf8_lossy(&reply.value).replace('\0', " "))
                    .unwrap_or_default();
                println!("  0x{child:x} {class}");
            }
        };
        let desktop = |class: &str| {
            let id = window(class.as_bytes(), atoms._NET_WM_WINDOW_TYPE_DESKTOP, &[]);
            // nemo and caja lower themselves on map (gdk_window_lower).
            connection
                .configure_window(
                    id,
                    &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::BELOW),
                )
                .expect("lower");
            id
        };
        let mut manager = desktop(&class);
        println!("desktop manager window 0x{manager:x} ({class:?})");
        if fullscreen {
            let id = window(
                b"fake-fullscreen\0Fake\0",
                intern("_NET_WM_WINDOW_TYPE_NORMAL"),
                &[fullscreen_atom],
            );
            println!("fullscreen window 0x{id:x}");
        }
        publish();
        let started = Instant::now();
        let mut printed = [false; 2];
        let mut restarted = false;
        while started.elapsed() < Duration::from_secs(seconds) {
            let mut changed = false;
            while let Some(event) = connection.poll_for_event().expect("events") {
                changed |= matches!(
                    event,
                    Event::MapNotify(_)
                        | Event::UnmapNotify(_)
                        | Event::DestroyNotify(_)
                        | Event::ConfigureNotify(_)
                        | Event::CirculateNotify(_)
                );
            }
            if changed {
                publish();
            }
            let elapsed = started.elapsed();
            if !printed[0] && elapsed > Duration::from_secs(6) {
                print("start + 6 s");
                printed[0] = true;
            }
            if !restarted && elapsed > Duration::from_secs(restart) {
                print("before restart");
                connection.destroy_window(manager).expect("destroy");
                manager = desktop(&class);
                println!("restarted desktop manager window 0x{manager:x}");
                publish();
                restarted = true;
            }
            if restarted && !printed[1] && elapsed > Duration::from_secs(restart + 4) {
                print("restart + 4 s");
                printed[1] = true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        print("end");
        assert!(printed[0] && (!restarted || printed[1]), "{printed:?}");
    }
}
