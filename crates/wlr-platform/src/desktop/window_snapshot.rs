//! The window snapshot a script inside the compositor hands over: facts about
//! outputs and windows as JSON, version 1, produced by the KWin script
//! (`kwin_layout.js`) and by the GNOME Shell extension
//! (`dist/gnome/wallarium@wallarium.github.io/layoutFeed.js`).
//!
//! The classification keeps the snapshot's facts and decides here: a window
//! covers an output when it is a normal window, dialog or utility window,
//! not in the compositor's desktop layer (where this engine's own background
//! and the desktop's icons live), not minimized, hidden or hidden by
//! show-desktop, on the current virtual desktop of its output and on the
//! current activity.
use std::collections::BTreeMap;

use serde_json::Value;

use super::coverage::{OutputView, rect};
use super::snapshot::{Desktop, MAX_OUTPUTS, MAX_WINDOWS, valid_output};

/// Virtual desktops or activities one window may name.
pub(crate) const MAX_IDS: usize = 64;
/// The desktop layer, 0 in both compositors: `KWin::Layer::DesktopLayer`
/// (layer-shell background surfaces, Plasma's desktop) and
/// `Meta.StackLayer.DESKTOP` (windows of type `DESKTOP`).
const DESKTOP_LAYER: i64 = 0;

fn number(value: &Value, key: &str) -> Option<f64> {
    value[key].as_f64()
}

fn flag(value: &Value, key: &str) -> Result<bool, &'static str> {
    value[key].as_bool().ok_or("layout window flag malformed")
}

fn ids(value: &Value) -> Result<Vec<&str>, &'static str> {
    let list = value.as_array().ok_or("layout id list malformed")?;
    if list.len() > MAX_IDS {
        return Err("layout id list exceeds bound");
    }
    list.iter()
        .map(|id| id.as_str().ok_or("layout id malformed"))
        .collect()
}

/// The per-output view of one snapshot.
///
/// # Errors
/// An unknown version, a malformed snapshot or one over the output or
/// window bounds.
pub(crate) fn parse_snapshot(root: &Value) -> Result<Desktop, &'static str> {
    if root["version"].as_u64() != Some(1) {
        return Err("unsupported layout snapshot version");
    }
    let activity = root["activity"].as_str().ok_or("layout activity missing")?;
    let outputs = root["outputs"].as_array().ok_or("layout outputs missing")?;
    if outputs.len() > MAX_OUTPUTS {
        return Err("layout snapshot exceeds output bound");
    }
    let mut desktop = Desktop::new();
    // Current virtual desktop per output (KWin may switch them per output).
    let mut current = BTreeMap::new();
    for output in outputs {
        let name = output["name"]
            .as_str()
            .ok_or("layout output name missing")?;
        let area = rect(
            number(output, "x").ok_or("layout output rect malformed")?,
            number(output, "y").ok_or("layout output rect malformed")?,
            number(output, "width").ok_or("layout output rect malformed")?,
            number(output, "height").ok_or("layout output rect malformed")?,
        )
        .ok_or("layout output rect malformed")?;
        let virtual_desktop = output["desktop"]
            .as_str()
            .ok_or("layout output desktop missing")?;
        if current.insert(name, virtual_desktop).is_some() {
            return Err("duplicate layout output");
        }
        // An output whose name the policy would refuse is never watched.
        if valid_output(name) {
            desktop.insert(name.to_owned(), OutputView::new(area));
        }
    }
    let windows = root["windows"].as_array().ok_or("layout windows missing")?;
    if windows.len() > MAX_WINDOWS {
        return Err("layout snapshot exceeds window bound");
    }
    for window in windows {
        let kind = window["kind"]
            .as_str()
            .ok_or("layout window kind missing")?;
        let layer = window["layer"]
            .as_i64()
            .ok_or("layout window layer missing")?;
        let output = window["output"]
            .as_str()
            .ok_or("layout window output missing")?;
        let shown = !(flag(window, "minimized")?
            || flag(window, "hidden")?
            || flag(window, "showDesktop")?);
        let fullscreen = flag(window, "fullscreen")?;
        let desktops = ids(&window["desktops"])?;
        let activities = ids(&window["activities"])?;
        let area = rect(
            number(window, "x").ok_or("layout window rect malformed")?,
            number(window, "y").ok_or("layout window rect malformed")?,
            number(window, "width").ok_or("layout window rect malformed")?,
            number(window, "height").ok_or("layout window rect malformed")?,
        )
        .ok_or("layout window rect malformed")?;
        if !matches!(kind, "normal" | "dialog" | "utility") || layer == DESKTOP_LAYER || !shown {
            continue;
        }
        // Desktop membership goes by the window's own output (KWin:
        // `Window::isOnCurrentDesktop`); an empty list is every desktop, as is
        // an empty activity list or no activity service.
        let Some(&virtual_desktop) = current.get(output) else {
            continue;
        };
        if !desktops.is_empty() && !desktops.contains(&virtual_desktop) {
            continue;
        }
        if !activities.is_empty() && !activity.is_empty() && !activities.contains(&activity) {
            continue;
        }
        for (name, view) in &mut desktop {
            let (x0, y0, x1, y1) = view.area;
            if area.0 < x1 && x0 < area.2 && area.1 < y1 && y0 < area.3 {
                view.windows.push(area);
            }
            if fullscreen && name == output {
                view.fullscreen = true;
            }
        }
    }
    Ok(desktop)
}
