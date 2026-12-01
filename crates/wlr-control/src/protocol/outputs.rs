//! Desktop outputs reported by `list-outputs`.

use serde::{Deserialize, Serialize};

/// One desktop output. Fields the compositor did not report are `None` and omitted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputInfo {
    /// Compositor output name (`DP-1`), used in assignments.
    pub name: String,
    /// Human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Manufacturer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub make: Option<String>,
    /// Model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Position and size in logical units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical: Option<LogicalGeometry>,
    /// Current mode in pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical: Option<PhysicalSize>,
    /// Fractional scale (1.0, 1.25, 1.5, …).
    pub scale: f64,
    /// Refresh rate in millihertz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_mhz: Option<u32>,
    /// Output transform.
    pub transform: Transform,
}

/// Position and size in logical units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LogicalGeometry {
    /// Left edge.
    pub x: i32,
    /// Top edge.
    pub y: i32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

/// Size in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PhysicalSize {
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

/// Output transform (rotation counter-clockwise, then optional flip).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Transform {
    /// No transform.
    #[serde(rename = "normal")]
    Normal,
    /// Rotated 90°.
    #[serde(rename = "90")]
    Rotate90,
    /// Rotated 180°.
    #[serde(rename = "180")]
    Rotate180,
    /// Rotated 270°.
    #[serde(rename = "270")]
    Rotate270,
    /// Flipped.
    #[serde(rename = "flipped")]
    Flipped,
    /// Flipped and rotated 90°.
    #[serde(rename = "flipped-90")]
    Flipped90,
    /// Flipped and rotated 180°.
    #[serde(rename = "flipped-180")]
    Flipped180,
    /// Flipped and rotated 270°.
    #[serde(rename = "flipped-270")]
    Flipped270,
}
