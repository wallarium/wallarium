//! niri adapter: per-output wallpaper visibility estimated from niri IPC
//! layout state.
//!
//! Pure logic: the caller feeds parsed EventStream events and the logical size
//! of each watched output, and reads the unfiltered classification. The enter
//! delay for hidden states belongs to the consumer (`desktop_policy`), so it is
//! applied once. Since 26.12 niri reports where the tiles in view stand
//! (`tile_pos_in_workspace_view`), so what they cover is measured. An older
//! niri leaves the position of every tile null, and coverage is an estimate
//! that assumes the strip never stands away from the screen edge. Where it
//! does, the estimate may take an open wallpaper for a covered one.
use std::collections::BTreeMap;

use serde_json::Value;

use super::super::coverage::{OCCLUDED_COVERAGE, OutputView, Rect, RectUnion, clip, rect};
use super::super::{DesktopError, Size, Visibility};

const MAX_WINDOWS: usize = 4096;
const MAX_WORKSPACES: usize = 256;
const MAX_OUTPUTS: usize = 32;
/// Logical-pixel slack for fractional tile sizes when matching the output edge.
const EDGE_SLACK: f64 = 1.0;

#[derive(Debug, Clone, Copy)]
struct Placement {
    /// Column of the scrolling strip; `None` for a floating window.
    column: Option<u64>,
    size: Size,
    /// Tile position on the output. `None` for a tile out of view, and for
    /// every tile of a niri older than 26.12.
    pos: Option<(f64, f64)>,
}
impl Placement {
    /// The tile in output coordinates, not clipped.
    fn rect(&self) -> Option<Rect> {
        let (x, y) = self.pos?;
        rect(x, y, self.size.width, self.size.height)
    }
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
    /// Whether this niri reports tile positions. A property of the running
    /// niri, not of a layout: learnt from the first tile with a position and
    /// kept until the stream ends, so that a tile without one is out of view.
    tile_positions: bool,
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
        self.tile_positions = false;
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
        if !self.tile_positions {
            self.tile_positions = self
                .windows
                .iter()
                .flat_map(BTreeMap::values)
                .any(|window| {
                    window
                        .placement
                        .is_some_and(|placed| placed.column.is_some() && placed.pos.is_some())
                });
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
    let column = match floating? {
        false => Some(layout["pos_in_scrolling_layout"].get(0)?.as_u64()?),
        true => None,
    };
    Some(Placement {
        column,
        size: Size { width, height },
        pos: pair(&layout["tile_pos_in_workspace_view"]),
    })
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
    let mut floating = Vec::new();
    let mut columns: BTreeMap<u64, Vec<(u64, Placement)>> = BTreeMap::new();
    for (&id, window) in windows
        .iter()
        .filter(|(_, window)| window.workspace == Some(workspace_id))
    {
        let Some(placement) = window.placement else {
            return Visibility::Unknown;
        };
        match placement.column {
            Some(column) => columns.entry(column).or_default().push((id, placement)),
            // Without a position it cannot be placed, so it covers nothing.
            None => floating.extend(placement.rect()),
        }
    }
    if detector.tile_positions {
        placed(&columns, workspace.active_window, floating, size)
    } else {
        estimated(&columns, workspace.active_window, floating, size)
    }
}

/// The output in its own coordinates, in which niri places the windows.
fn output_area(size: Size) -> Rect {
    (0., 0., size.width, size.height)
}

/// Whether `rect` reaches all four edges of the output.
fn fills(rect: &Rect, size: Size) -> bool {
    rect.0 <= EDGE_SLACK
        && rect.1 <= EDGE_SLACK
        && rect.2 >= size.width - EDGE_SLACK
        && rect.3 >= size.height - EDGE_SLACK
}

/// Visibility when niri reports where the tiles stand.
fn placed(
    columns: &BTreeMap<u64, Vec<(u64, Placement)>>,
    active: Option<u64>,
    floating: Vec<Rect>,
    size: Size,
) -> Visibility {
    let mut windows = floating;
    for tiles in columns.values() {
        windows.extend(shown(tiles, active));
    }
    OutputView {
        area: output_area(size),
        fullscreen: windows.iter().any(|window| fills(window, size)),
        windows,
    }
    .classify()
}

/// The rectangles that the tiles of one column are sure to cover.
///
/// Stacked tiles stand one below another and are all shown. Tabs share their
/// top edge, only one of them is shown, and niri does not say which: it is the
/// active window if that is one of them, otherwise only the area common to all
/// the tabs is sure. With fewer than two positions the tops cannot tell a
/// stack from tabs, and the column is taken for tabs.
fn shown(tiles: &[(u64, Placement)], active: Option<u64>) -> Vec<Rect> {
    let mut tops: Vec<f64> = tiles
        .iter()
        .filter_map(|(_, tile)| tile.pos.map(|pos| pos.1))
        .collect();
    tops.sort_by(f64::total_cmp);
    if tops.len() > 1 && tops.windows(2).all(|pair| pair[0] < pair[1]) {
        return tiles.iter().filter_map(|(_, tile)| tile.rect()).collect();
    }
    if let Some((_, tile)) = tiles.iter().find(|(id, _)| Some(*id) == active) {
        return tile.rect().into_iter().collect();
    }
    tiles
        .iter()
        .map(|(_, tile)| tile.rect())
        .reduce(|common, tab| Some(clip(common?, tab?)))
        .flatten()
        .into_iter()
        .collect()
}

/// Visibility when niri reports only the sizes of the tiles (before 26.12).
fn estimated(
    columns: &BTreeMap<u64, Vec<(u64, Placement)>>,
    active: Option<u64>,
    floating: Vec<Rect>,
    size: Size,
) -> Visibility {
    // The place of a tile is unknown: only the active one is sure to be in view.
    let active_fills = columns.values().flatten().any(|(id, tile)| {
        Some(*id) == active
            && tile.size.width >= size.width - EDGE_SLACK
            && tile.size.height >= size.height - EDGE_SLACK
    });
    if active_fills || floating.iter().any(|window| fills(window, size)) {
        return Visibility::Fullscreen;
    }
    let anchor = columns
        .iter()
        .find(|(_, tiles)| tiles.iter().any(|(id, _)| Some(*id) == active))
        .map(|(column, _)| *column);
    let columns = columns
        .iter()
        .map(|(column, tiles)| {
            let sum = |sum: Size, (_, tile): &(u64, Placement)| Size {
                width: sum.width.max(tile.size.width),
                height: sum.height + tile.size.height,
            };
            let empty = Size {
                width: 0.,
                height: 0.,
            };
            (*column, tiles.iter().fold(empty, sum))
        })
        .collect();
    // Floating windows sit above the tiles: their union counts on its own, and
    // their part outside the visible columns adds to the tiled coverage.
    let floating = RectUnion::new(
        floating
            .into_iter()
            .map(|window| clip(window, output_area(size)))
            .collect(),
    );
    let covered = tiled_area(&columns, anchor, size, &floating).max(floating.area());
    if covered >= OCCLUDED_COVERAGE * size.width * size.height {
        Visibility::Occluded
    } else {
        Visibility::Open
    }
}

/// Smallest area covered in any view with the strip kept to the screen edges.
///
/// Columns are laid out without gaps (unknown, so ignoring them under-counts).
/// The view of width `size.width` must contain the anchor (active) column and is
/// assumed to stay inside the strip. Without an anchor every column is tried.
/// The minimum over those views is taken, since the actual scroll offset is not
/// reported.
///
/// niri does move the view past the end of the strip: after `center-column`, or
/// when the last column is narrow again after a maximize. It reports nothing
/// that tells such a view apart, and the area is then overestimated: a wallpaper
/// in plain sight may count as covered.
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
