use serde_json::{Value, json};

use crate::desktop::Size;

/// Name of the fixture's output.
pub const OUT: &str = "eDP-1";
/// The development laptop: 2880x1800 at scale 1.25.
pub const SIZE: Size = Size {
    width: 2304.,
    height: 1440.,
};
/// niri tile of a half-width column with 12 px gaps and a top panel.
pub const HALF: (f64, f64) = (1134.4, 1368.);

/// Builds a tiled window record for an EventStream event.
pub fn tiled(id: u64, workspace: u64, column: u64, (w, h): (f64, f64)) -> Value {
    json!({"id":id,"app_id":"kitty","workspace_id":workspace,"is_focused":false,"is_floating":false,
        "layout":{"pos_in_scrolling_layout":[column,1],"tile_size":[w,h],"window_size":[w,h],
        "tile_pos_in_workspace_view":null,"window_offset_in_tile":[0.0,0.0]}})
}
/// Builds a floating window record for an EventStream event.
pub fn floating(id: u64, workspace: u64, (w, h): (f64, f64), pos: Option<(f64, f64)>) -> Value {
    json!({"id":id,"workspace_id":workspace,"is_floating":true,
        "layout":{"pos_in_scrolling_layout":null,"tile_size":[w,h],"window_size":[w,h],
        "tile_pos_in_workspace_view":pos.map(|(x,y)| json!([x,y])),"window_offset_in_tile":[0.0,0.0]}})
}
/// Builds a workspace record for an EventStream event.
pub fn workspace(id: u64, output: &str, active: bool, window: Option<u64>) -> Value {
    json!({"id":id,"idx":id,"name":null,"output":output,"is_urgent":false,"is_active":active,
        "is_focused":active,"active_window_id":window})
}
