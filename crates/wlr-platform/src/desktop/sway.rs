//! sway adapter of the layout signal over i3-ipc (sway-ipc(7)).
//!
//! One connection to `SWAYSOCK`: `SUBSCRIBE` to `window`, `workspace` and
//! `output` events, then `GET_TREE` whenever an event can move windows. The
//! replies and the events share the socket (sway answers requests on a
//! subscribed connection; events carry the high bit in their type). At most
//! one `GET_TREE` is in flight; events that arrive meanwhile ask for one
//! more after it, so a storm costs one query per reply, never a timer.
//!
//! The tree gives everything the classification needs at once (one
//! consistent snapshot): each output node's logical `rect` and
//! `current_workspace`, each window's absolute `rect` (borders included),
//! `visible` (hidden tabs are not) and `fullscreen_mode` (1 on its
//! workspace, 2 global). `GET_OUTPUTS` would only repeat the output part
//! as a second, possibly inconsistent, reply.
use std::{
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
};

use serde_json::Value;

use super::DesktopError;
use super::coverage::{OutputView, rect};
use super::snapshot::{Desktop, MAX_OUTPUTS, MAX_WINDOWS, Sink, valid_output};

pub(crate) const MAGIC: &[u8; 6] = b"i3-ipc";
pub(crate) const HEADER: usize = 14;
pub(crate) const SUBSCRIBE: u32 = 2;
pub(crate) const GET_TREE: u32 = 4;
pub(crate) const EVENT: u32 = 0x8000_0000;
pub(crate) const EVENT_WORKSPACE: u32 = EVENT;
pub(crate) const EVENT_OUTPUT: u32 = EVENT | 1;
pub(crate) const EVENT_WINDOW: u32 = EVENT | 3;
pub(crate) const EVENT_BINDING: u32 = EVENT | 5;
/// Largest payload accepted, checked from the header before any buffer
/// grows: a tree of [`MAX_WINDOWS`] windows stays well below it.
pub(crate) const MAX_MESSAGE: usize = 8 << 20;
/// Tree nodes (any type) and nesting accepted in one `GET_TREE` reply.
const MAX_NODES: usize = 16384;
const MAX_DEPTH: usize = 64;

/// The events subscribed to; their payload decides whether to re-query.
/// sway 1.12 sends no event at all for `layout`, `resize` or `gaps`
/// commands (checked live), so `binding` (a key or mouse binding ran, the
/// usual way such a command is given) and `barconfig_update` (a bar
/// docked or hid, changing the usable area) re-query too. A command sent
/// over IPC by another program still shows only with the next event.
pub(crate) const EVENTS: &[u8] = br#"["window","workspace","output","barconfig_update","binding"]"#;

/// One framed i3-ipc message.
pub(crate) fn frame(kind: u32, payload: &[u8]) -> Vec<u8> {
    let length = u32::try_from(payload.len()).expect("i3-ipc request payloads are small");
    let mut bytes = Vec::with_capacity(HEADER + payload.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&length.to_ne_bytes());
    bytes.extend_from_slice(&kind.to_ne_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

/// Splits the byte stream into `(type, payload)` messages.
#[derive(Default)]
pub(crate) struct Decoder {
    bytes: Vec<u8>,
}
impl Decoder {
    /// Appends `bytes` and hands every complete message to `sink`. A wrong
    /// magic or a length above [`MAX_MESSAGE`] is refused from the header,
    /// before the payload is buffered.
    pub(crate) fn feed(
        &mut self,
        mut bytes: &[u8],
        mut sink: impl FnMut(u32, &[u8]) -> Result<(), DesktopError>,
    ) -> Result<(), DesktopError> {
        while !bytes.is_empty() {
            // Never buffer more than the current message needs.
            let need = match self.header()? {
                Some((length, _)) => HEADER + length,
                None => HEADER,
            };
            let take = need.saturating_sub(self.bytes.len()).min(bytes.len());
            self.bytes.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if let Some((length, kind)) = self.header()?
                && self.bytes.len() == HEADER + length
            {
                sink(kind, &self.bytes[HEADER..])?;
                self.bytes.clear();
            }
        }
        Ok(())
    }

    fn header(&self) -> Result<Option<(usize, u32)>, DesktopError> {
        let Some(header) = self.bytes.get(..HEADER) else {
            return Ok(None);
        };
        if &header[..6] != MAGIC {
            return Err(DesktopError::Message("i3-ipc magic mismatch".into()));
        }
        let length = u32::from_ne_bytes(header[6..10].try_into().expect("four bytes"));
        let kind = u32::from_ne_bytes(header[10..14].try_into().expect("four bytes"));
        let length = usize::try_from(length)?;
        if length > MAX_MESSAGE {
            return Err(DesktopError::Message(
                format!("i3-ipc message exceeds {MAX_MESSAGE} bytes").into(),
            ));
        }
        Ok(Some((length, kind)))
    }
}

/// Whether an event can change what covers an output. Title, mark and
/// urgency changes cannot; anything else (including changes this adapter
/// does not know) re-queries. `focus` is kept: sway sends no event for a
/// resize, and focus follows most interactive resizes and moves.
pub(crate) fn moves_windows(kind: u32, payload: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Change<'a> {
        #[serde(borrow)]
        change: Option<std::borrow::Cow<'a, str>>,
    }
    let change = serde_json::from_slice::<Change<'_>>(payload)
        .ok()
        .and_then(|event| event.change);
    match (kind, change.as_deref()) {
        (EVENT_WINDOW, Some("title" | "mark" | "urgent")) => false,
        (EVENT_WORKSPACE, Some("urgent" | "rename")) => false,
        (EVENT_WINDOW | EVENT_WORKSPACE | EVENT_OUTPUT | EVENT_BINDING, _) => true,
        _ => false,
    }
}

/// Per-workspace content found while walking the tree.
#[derive(Default)]
struct Workspace {
    windows: Vec<super::coverage::Rect>,
    fullscreen: bool,
}

struct Walk {
    nodes: usize,
    windows: usize,
    global_fullscreen: bool,
}

fn node_rect(node: &Value) -> Option<super::coverage::Rect> {
    let rect_value = &node["rect"];
    let number = |key: &str| rect_value[key].as_f64();
    rect(
        number("x")?,
        number("y")?,
        number("width")?,
        number("height")?,
    )
}

/// The absolute rectangle of `node`'s title bar, if it has one. sway 1.12
/// reports `rect` without the title (live tree: a `normal` border window at
/// `y` 43 below a 27 px `deco_rect` at the workspace top `y` 16), and
/// `deco_rect` relative to the parent's `rect` (`parent`).
fn decoration(
    node: &Value,
    parent: Option<super::coverage::Rect>,
) -> Result<Option<super::coverage::Rect>, &'static str> {
    let deco = &node["deco_rect"];
    if deco.is_null() {
        return Ok(None);
    }
    let number = |key: &str| deco[key].as_f64().ok_or("sway deco_rect malformed");
    let (x, y, width, height) = (
        number("x")?,
        number("y")?,
        number("width")?,
        number("height")?,
    );
    if width <= 0. || height <= 0. {
        return Ok(None);
    }
    let (px, py, ..) = parent.ok_or("sway parent rect malformed")?;
    rect(px + x, py + y, width, height)
        .map(Some)
        .ok_or("sway deco_rect malformed")
}

fn children(node: &Value) -> Result<impl Iterator<Item = &Value>, &'static str> {
    let list = |key: &str| match &node[key] {
        Value::Null => Ok(&[][..]),
        Value::Array(list) => Ok(list.as_slice()),
        _ => Err("sway node children are not an array"),
    };
    Ok(list("nodes")?.iter().chain(list("floating_nodes")?))
}

impl Walk {
    fn count(&mut self, depth: usize) -> Result<(), &'static str> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err("sway tree exceeds node bound");
        }
        if depth > MAX_DEPTH {
            return Err("sway tree exceeds depth bound");
        }
        Ok(())
    }

    /// Collects the windows below a workspace node.
    fn containers(
        &mut self,
        node: &Value,
        depth: usize,
        into: &mut Workspace,
    ) -> Result<(), &'static str> {
        let origin = node_rect(node);
        for child in children(node)? {
            self.count(depth)?;
            // The title bar is outside `rect` and positioned by `deco_rect`
            // relative to the parent (the workspace for a floating window).
            // A tabbed or stacked parent shows the titles of hidden children
            // too, so a decoration counts whether or not its window is shown.
            if let Some(title) = decoration(child, origin)? {
                into.windows.push(title);
            }
            match child["fullscreen_mode"].as_u64() {
                Some(1) => into.fullscreen = true,
                Some(2) => self.global_fullscreen = true,
                _ => {}
            }
            let mut grandchildren = children(child)?.peekable();
            if grandchildren.peek().is_some() {
                self.containers(child, depth + 1, into)?;
                continue;
            }
            // A leaf container is a window; hidden tabs report `visible: false`.
            if child["visible"].as_bool() == Some(false) {
                continue;
            }
            self.windows += 1;
            if self.windows > MAX_WINDOWS {
                return Err("sway tree exceeds window bound");
            }
            into.windows
                .push(node_rect(child).ok_or("sway window rect malformed")?);
        }
        Ok(())
    }
}

/// The per-output view of one `GET_TREE` reply.
///
/// # Errors
/// A malformed tree or one over the node, depth, window or output bounds.
pub(crate) fn parse_tree(root: &Value) -> Result<Desktop, &'static str> {
    if !root.is_object() {
        return Err("sway tree is not an object");
    }
    let mut walk = Walk {
        nodes: 1,
        windows: 0,
        global_fullscreen: false,
    };
    let mut views = Vec::new();
    for output in children(root)? {
        walk.count(1)?;
        let name = output["name"].as_str().ok_or("sway output name missing")?;
        let mut found = false;
        let mut visible = Workspace::default();
        for workspace in children(output)? {
            walk.count(2)?;
            let mut content = Workspace::default();
            walk.containers(workspace, 3, &mut content)?;
            // A workspace may share its name with no other on the output.
            if workspace["name"].as_str().is_some()
                && workspace["name"].as_str() == output["current_workspace"].as_str()
            {
                if found {
                    return Err("sway output shows two workspaces");
                }
                found = true;
                visible = content;
            }
        }
        // `__i3` holds the scratchpad, and an output without a current
        // workspace shows nothing this adapter can judge: both `Unknown`.
        if name.starts_with("__") || !found || !valid_output(name) {
            continue;
        }
        let area = node_rect(output).ok_or("sway output rect malformed")?;
        views.push((
            name.to_owned(),
            OutputView {
                area,
                fullscreen: visible.fullscreen,
                windows: visible.windows,
            },
        ));
        if views.len() > MAX_OUTPUTS {
            return Err("sway tree exceeds output bound");
        }
    }
    let mut desktop = Desktop::new();
    for (name, mut view) in views {
        // A global fullscreen window spans every output.
        view.fullscreen |= walk.global_fullscreen;
        if desktop.insert(name, view).is_some() {
            return Err("duplicate sway output");
        }
    }
    Ok(desktop)
}

/// One connection lifetime on the i3-ipc socket at `path`; `Ok(false)`
/// once `stop` is shut down.
pub(crate) fn session(
    path: &Path,
    stop: &UnixStream,
    sink: &mut Sink<'_>,
) -> Result<bool, DesktopError> {
    let mut stream = super::ipc::connect_owned(path, "SWAYSOCK")?;
    stream.write_all(&frame(SUBSCRIBE, EVENTS))?;
    stream.write_all(&frame(GET_TREE, b""))?;
    let mut decoder = Decoder::default();
    let mut subscribed = false;
    let mut in_flight = true;
    let mut pending = false;
    let mut chunk = vec![0u8; 65536];
    loop {
        if !super::ipc::wait(stop, Some(&stream), None)? {
            return Ok(false);
        }
        let count = match stream.read(&mut chunk) {
            Ok(0) => return Err(DesktopError::Message("sway IPC closed".into())),
            Ok(count) => count,
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let mut events = 0;
        decoder.feed(&chunk[..count], |kind, payload| {
            match kind {
                SUBSCRIBE => {
                    let reply: Value = serde_json::from_slice(payload)?;
                    if reply["success"].as_bool() != Some(true) {
                        return Err(DesktopError::Message(
                            "sway refused the subscription".into(),
                        ));
                    }
                    subscribed = true;
                }
                GET_TREE => {
                    if !in_flight {
                        return Err(DesktopError::Message("unrequested sway tree".into()));
                    }
                    in_flight = false;
                    let tree = serde_json::from_slice::<Value>(payload)
                        .map_err(|_| "sway tree is not JSON")
                        .and_then(|tree| parse_tree(&tree));
                    sink.snapshot(tree);
                }
                kind if kind & EVENT != 0 => {
                    events += 1;
                    pending |= moves_windows(kind, payload);
                }
                other => {
                    return Err(DesktopError::Message(
                        format!("unexpected sway reply type {other}").into(),
                    ));
                }
            }
            Ok(())
        })?;
        sink.events(events);
        if subscribed && pending && !in_flight {
            stream.write_all(&frame(GET_TREE, b""))?;
            in_flight = true;
            pending = false;
        }
    }
}

#[cfg(test)]
#[path = "sway_tests.rs"]
pub(crate) mod tests;
