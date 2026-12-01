//! niri adapter: per-output wallpaper visibility estimated from niri IPC
//! layout state.
//!
//! Pure logic: the caller feeds parsed EventStream events and the logical size
//! of each watched output, and reads the unfiltered classification. The enter
//! delay for hidden states belongs to the consumer (`desktop_policy`), so it is
//! applied once. niri does not report the scrolling
//! view offset (`tile_pos_in_workspace_view` is null for tiles), so coverage is a
//! conservative estimate: when in doubt the result leans towards `Open`.
use std::collections::BTreeMap;

use serde_json::Value;

use super::super::coverage::{OCCLUDED_COVERAGE, RectUnion};
use super::super::{DesktopError, Size, Visibility};

const MAX_WINDOWS: usize = 4096;
const MAX_WORKSPACES: usize = 256;
const MAX_OUTPUTS: usize = 32;
/// Logical-pixel slack for fractional tile sizes when matching the output edge.
const EDGE_SLACK: f64 = 1.0;

#[derive(Debug, Clone, Copy)]
enum Placement {
    Tiled { column: u64, tile: Size },
    Floating { tile: Size, pos: Option<(f64, f64)> },
}
#[derive(Debug)]
struct Window {
    workspace: Option<u64>,
    floating: Option<bool>,
    /// `None` when niri omitted or changed the layout shape: the workspace is `Unknown`.
    placement: Option<Placement>,
}
#[derive(Debug)]
struct Workspace {
    output: Option<String>,
    active: bool,
    active_window: Option<u64>,
}
/// niri layout mirror and the watched outputs with their logical sizes.
#[derive(Debug, Default)]
pub struct Detector {
    windows: Option<BTreeMap<u64, Window>>,
    workspaces: Option<BTreeMap<u64, Workspace>>,
    overview: bool,
    /// Watched output -> logical size; `None` keeps it `Unknown`.
    outputs: BTreeMap<String, Option<Size>>,
    fault: Option<&'static str>,
}

impl Detector {
    /// Watches `output` (or updates its size). `None` size keeps it `Unknown`.
    ///
    /// # Errors
    /// Invalid output name or more than 32 watched outputs.
    pub fn set_output(&mut self, output: &str, size: Option<Size>) -> Result<(), DesktopError> {
        if output.is_empty() || output.len() > 255 || output.chars().any(char::is_control) {
            return Err(DesktopError::Message("invalid desktop output".into()));
        }
        if !self.outputs.contains_key(output) && self.outputs.len() >= MAX_OUTPUTS {
            return Err(DesktopError::Message("too many desktop outputs".into()));
        }
        self.outputs
            .insert(output.to_owned(), size.filter(|size| size.valid()));
        Ok(())
    }

    pub(crate) fn remove_output(&mut self, output: &str) {
        self.outputs.remove(output);
    }

    /// Watched outputs and their sizes.
    pub(crate) fn outputs(&self) -> &BTreeMap<String, Option<Size>> {
        &self.outputs
    }

    /// Applies one EventStream event (the `{"Kind":{...}}` object, without the
    /// initial `{"Ok":"Handled"}` reply). A malformed or over-bound event sets
    /// [`Self::fault`] and drops the mirror, so every output is `Unknown` until
    /// [`Self::disconnect`] and a new stream.
    pub fn on_event(&mut self, event: &Value) {
        if self.fault.is_none()
            && let Err(fault) = self.apply(event)
        {
            self.fault = Some(fault);
            self.windows = None;
            self.workspaces = None;
        }
    }

    /// The stream ended: forget the mirror; every output is `Unknown`.
    pub fn disconnect(&mut self) {
        self.windows = None;
        self.workspaces = None;
        self.overview = false;
        self.fault = None;
    }

    /// Why the mirror was dropped, if a malformed event was seen.
    pub fn fault(&self) -> Option<&'static str> {
        self.fault
    }

    /// Visibility of `output` from the current mirror; unwatched is `Unknown`.
    pub(crate) fn classify(&self, output: &str) -> Visibility {
        let size = self.outputs.get(output).copied().flatten();
        classify(self, output, size)
    }

    /// Visibility of every watched output (the monitor keeps its own
    /// reused buffer instead).
    #[cfg(any(test, feature = "test-support"))]
    pub fn raw_visibility(&self) -> BTreeMap<String, Visibility> {
        self.outputs
            .iter()
            .map(|(name, size)| (name.clone(), classify(self, name, *size)))
            .collect()
    }

    fn apply(&mut self, event: &Value) -> Result<(), &'static str> {
        let object = event.as_object().ok_or("niri event is not an object")?;
        let mut entries = object.iter();
        let (Some((kind, value)), None) = (entries.next(), entries.next()) else {
            return Err("ambiguous niri event");
        };
        match kind.as_str() {
            "WindowsChanged" => {
                let list = bounded(&value["windows"], MAX_WINDOWS)?;
                let mut windows = BTreeMap::new();
                for window in list {
                    let (id, window) = parse_window(window)?;
                    if windows.insert(id, window).is_some() {
                        return Err("duplicate niri window id");
                    }
                }
                self.windows = Some(windows);
            }
            "WindowOpenedOrChanged" => {
                if let Some(windows) = &mut self.windows {
                    let (id, window) = parse_window(&value["window"])?;
                    windows.insert(id, window);
                    if windows.len() > MAX_WINDOWS {
                        return Err("niri window bound exceeded");
                    }
                }
            }
            "WindowClosed" => {
                let id = value["id"].as_u64().ok_or("niri closed id missing")?;
                if let Some(windows) = &mut self.windows {
                    windows.remove(&id);
                }
            }
            "WindowLayoutsChanged" => {
                for change in bounded(&value["changes"], MAX_WINDOWS)? {
                    let id = change[0].as_u64().ok_or("niri layout id missing")?;
                    if let Some(window) = self.windows.as_mut().and_then(|w| w.get_mut(&id)) {
                        window.placement = placement(window.floating, &change[1]);
                    }
                }
            }
            "WorkspacesChanged" => {
                let list = bounded(&value["workspaces"], MAX_WORKSPACES)?;
                let mut workspaces = BTreeMap::new();
                for workspace in list {
                    let id = workspace["id"]
                        .as_u64()
                        .ok_or("niri workspace id missing")?;
                    let parsed = Workspace {
                        output: workspace["output"].as_str().map(str::to_owned),
                        active: workspace["is_active"]
                            .as_bool()
                            .ok_or("niri workspace is_active missing")?,
                        active_window: workspace["active_window_id"].as_u64(),
                    };
                    if workspaces.insert(id, parsed).is_some() {
                        return Err("duplicate niri workspace id");
                    }
                }
                self.workspaces = Some(workspaces);
            }
            "WorkspaceActivated" => {
                let id = value["id"].as_u64().ok_or("niri activated id missing")?;
                if let Some(workspaces) = &mut self.workspaces
                    && let Some(output) = workspaces.get(&id).map(|w| w.output.clone())
                {
                    for (other, workspace) in workspaces.iter_mut() {
                        if workspace.output == output {
                            workspace.active = *other == id;
                        }
                    }
                }
            }
            "WorkspaceActiveWindowChanged" => {
                let id = value["workspace_id"]
                    .as_u64()
                    .ok_or("niri workspace_id missing")?;
                if let Some(workspace) = self.workspaces.as_mut().and_then(|w| w.get_mut(&id)) {
                    workspace.active_window = value["active_window_id"].as_u64();
                }
            }
            "OverviewOpenedOrClosed" => {
                self.overview = value["is_open"]
                    .as_bool()
                    .ok_or("niri overview is_open missing")?;
            }
            _ => {} // Focus, urgency, config, casts and future events do not move tiles.
        }
        Ok(())
    }
}

fn bounded(value: &Value, limit: usize) -> Result<&Vec<Value>, &'static str> {
    let list = value.as_array().ok_or("niri list missing")?;
    if list.len() > limit {
        return Err("niri list exceeds bound");
    }
    Ok(list)
}

fn parse_window(value: &Value) -> Result<(u64, Window), &'static str> {
    let id = value["id"].as_u64().ok_or("niri window id missing")?;
    let floating = value["is_floating"].as_bool();
    Ok((
        id,
        Window {
            workspace: value["workspace_id"].as_u64(),
            floating,
            placement: placement(floating, &value["layout"]),
        },
    ))
}

fn pair(value: &Value) -> Option<(f64, f64)> {
    let x = value.get(0)?.as_f64()?;
    let y = value.get(1)?.as_f64()?;
    (x.is_finite() && y.is_finite() && value.as_array()?.len() == 2).then_some((x, y))
}

fn placement(floating: Option<bool>, layout: &Value) -> Option<Placement> {
    let (width, height) = pair(&layout["tile_size"])?;
    if width < 0. || height < 0. {
        return None;
    }
    let tile = Size { width, height };
    match floating? {
        false => Some(Placement::Tiled {
            column: layout["pos_in_scrolling_layout"].get(0)?.as_u64()?,
            tile,
        }),
        true => Some(Placement::Floating {
            tile,
            pos: pair(&layout["tile_pos_in_workspace_view"]),
        }),
    }
}

fn classify(detector: &Detector, output: &str, size: Option<Size>) -> Visibility {
    let (Some(windows), Some(workspaces), Some(size)) =
        (&detector.windows, &detector.workspaces, size)
    else {
        return Visibility::Unknown;
    };
    if detector.overview {
        return Visibility::Open;
    }
    let mut active = workspaces
        .iter()
        .filter(|(_, w)| w.active && w.output.as_deref() == Some(output));
    let (Some((&workspace_id, workspace)), None) = (active.next(), active.next()) else {
        return Visibility::Unknown;
    };
    let members = || {
        windows
            .iter()
            .filter(|(_, window)| window.workspace == Some(workspace_id))
    };
    if members().any(|(_, window)| window.placement.is_none()) {
        return Visibility::Unknown;
    }
    let mut columns: BTreeMap<u64, Size> = BTreeMap::new();
    let mut floating = Vec::new();
    for (id, window) in members() {
        match window.placement {
            None => {} // Rejected above.
            Some(Placement::Tiled { column, tile }) => {
                let full = tile.width >= size.width - EDGE_SLACK
                    && tile.height >= size.height - EDGE_SLACK;
                if full && workspace.active_window == Some(*id) {
                    return Visibility::Fullscreen;
                }
                let entry = columns.entry(column).or_insert(Size {
                    width: 0.,
                    height: 0.,
                });
                entry.width = entry.width.max(tile.width);
                entry.height += tile.height;
            }
            Some(Placement::Floating {
                tile,
                pos: Some(pos),
            }) => {
                let rect = clip(pos, tile, size);
                if rect.0 <= EDGE_SLACK
                    && rect.1 <= EDGE_SLACK
                    && rect.2 >= size.width - EDGE_SLACK
                    && rect.3 >= size.height - EDGE_SLACK
                {
                    return Visibility::Fullscreen;
                }
                floating.push(rect);
            }
            // Position unknown: cannot place it, so it adds no coverage.
            Some(Placement::Floating { pos: None, .. }) => {}
        }
    }
    if columns.is_empty() && floating.is_empty() {
        return Visibility::Open;
    }
    let anchor = workspace
        .active_window
        .and_then(|id| windows.get(&id))
        .filter(|window| window.workspace == Some(workspace_id))
        .and_then(|window| match window.placement {
            Some(Placement::Tiled { column, .. }) => Some(column),
            _ => None,
        });
    // Floating windows sit above the tiles: their union counts on its own, and
    // their part outside the visible columns adds to the tiled coverage.
    let floating = RectUnion::new(floating);
    let covered = tiled_area(&columns, anchor, size, &floating).max(floating.area());
    if covered >= OCCLUDED_COVERAGE * size.width * size.height {
        Visibility::Occluded
    } else {
        Visibility::Open
    }
}

/// `(x0, y0, x1, y1)` clipped to the output.
fn clip(pos: (f64, f64), tile: Size, size: Size) -> (f64, f64, f64, f64) {
    (
        pos.0.clamp(0., size.width),
        pos.1.clamp(0., size.height),
        (pos.0 + tile.width).clamp(0., size.width),
        (pos.1 + tile.height).clamp(0., size.height),
    )
}

/// Smallest area covered in any view that niri could plausibly show.
///
/// Columns are laid out without gaps (unknown, so ignoring them under-counts).
/// The view of width `size.width` must contain the anchor (active) column and,
/// as niri's default `center-focused-column "never"` keeps it, stay inside the
/// strip. Without an anchor every column is tried. The minimum over those views
/// is taken, since the actual scroll offset is not reported.
///
/// A view covers its visible column areas plus the floating area outside the
/// visible column strips. The vertical tile position is not reported either, so
/// floating area inside a strip is assumed to lie on the tiles (a lower bound).
fn tiled_area(
    columns: &BTreeMap<u64, Size>,
    anchor: Option<u64>,
    size: Size,
    floating: &RectUnion,
) -> f64 {
    if columns.is_empty() {
        return 0.;
    }
    let mut spans = Vec::with_capacity(columns.len());
    let mut x = 0.;
    for (column, tile) in columns {
        spans.push((*column, x, x + tile.width, tile.height.min(size.height)));
        x += tile.width;
    }
    let total = x;
    let area = |view: f64| -> f64 {
        spans
            .iter()
            .map(|&(_, x0, x1, height)| {
                let (left, right) = ((x0 - view).max(0.), (x1 - view).min(size.width));
                if right <= left {
                    return 0.;
                }
                (right - left) * height - floating.area_in(left, right)
            })
            .sum::<f64>()
            + floating.area()
    };
    let last_view = (total - size.width).max(0.);
    // Admissible view offsets: one interval per anchor candidate.
    let intervals: Vec<(f64, f64)> = spans
        .iter()
        .filter(|span| anchor.is_none_or(|anchor| span.0 == anchor))
        .map(|&(_, x0, x1, _)| {
            let low = (x1 - size.width).max(0.);
            let high = x0.min(last_view);
            (low.min(high), low.max(high))
        })
        .collect();
    // Area is piecewise linear in the view offset: check the interval ends and
    // every offset where a column edge meets a view edge or a floating
    // rectangle edge. Each offset is evaluated once, whatever the anchor.
    let mut views: Vec<f64> = spans
        .iter()
        .flat_map(|&(_, a, b, _)| {
            [0., size.width]
                .into_iter()
                .chain(floating.xs.iter().copied())
                .flat_map(move |edge| [a - edge, b - edge])
        })
        .filter(|view| {
            intervals
                .iter()
                .any(|(low, high)| (low..=high).contains(&view))
        })
        .chain(intervals.iter().flat_map(|&(low, high)| [low, high]))
        .collect();
    views.sort_by(f64::total_cmp);
    views.dedup();
    views.into_iter().map(area).fold(f64::INFINITY, f64::min)
}

#[cfg(any(test, feature = "test-support"))]
#[path = "niri_layout_fixtures.rs"]
pub(crate) mod fixtures;

#[cfg(test)]
#[path = "niri_layout_tests.rs"]
mod tests;
