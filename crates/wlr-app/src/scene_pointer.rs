//! Surface-local pointer position and left button for one scene output.
//!
//! Each native surface reports logical top-left/Y-down coordinates of its own
//! output, so mapping is local: `position / logical size`. There is no global
//! cursor: the compositor delivers motion only while the pointer is over the
//! visible wallpaper surface (see docs/behavior/session.md#ввод).
//!
//! Leave and recoverable cancellations hold the last position, as upstream
//! does on leave. Losing the surface or seat clears the sample and lets
//! parallax ease back to center through the renderer's smoothing.

use std::{collections::VecDeque, sync::Arc};

use wlr_content::CameraZoom;
use wlr_platform::{PointerCancelReason, SurfaceInputEvent, SurfacePointerKind};
use wlr_render::{Placement, shared_scene::Publication};

use crate::{pointer_input::SurfaceAdmission, scene_script_live::CursorGeometry};

const MAX_POINTER_EDGES: usize = 16;

/// An admitted button transition and its point in the current coordinate space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PointerEdge {
    Down { point: Option<[f64; 2]> },
    Up { point: Option<[f64; 2]> },
    Cancel { point: Option<[f64; 2]> },
}

impl PointerEdge {
    /// Transforms any edge point while preserving the edge kind.
    pub(crate) fn map_point(self, map: impl FnOnce([f64; 2]) -> Option<[f64; 2]>) -> Self {
        match self {
            Self::Down { point } => Self::Down {
                point: point.and_then(map),
            },
            Self::Up { point } => Self::Up {
                point: point.and_then(map),
            },
            Self::Cancel { point } => Self::Cancel {
                point: point.and_then(map),
            },
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PointerPlacement {
    pub(crate) placement: Placement,
    pub(crate) scene_size: [u32; 2],
    pub(crate) output_size: [u32; 2],
    pub(crate) zoom: CameraZoom,
}

impl PointerPlacement {
    fn map(self, uv: [f64; 2]) -> Option<[f64; 2]> {
        self.placement
            .surface_to_content_uv(uv, self.scene_size, self.output_size, self.zoom)
    }
}

/// The placement and hit geometry of one scene publication.
pub(crate) struct PointerFrame {
    pub(crate) publication: Publication,
    pub(crate) placement: PointerPlacement,
    pub(crate) geometry: Option<Arc<CursorGeometry>>,
}

/// Pending button transition in scene UV with the frame used for hit testing.
pub(crate) struct SceneEdge {
    pub(crate) edge: PointerEdge,
    pub(crate) geometry: Option<Arc<CursorGeometry>>,
    #[cfg(test)]
    native: PointerEdge,
}

/// The last normalized position, held button state and pending native edges.
#[derive(Default)]
pub(crate) struct ScenePointer {
    admission: SurfaceAdmission,
    sample: Option<[f64; 2]>,
    sample_in_scene: Option<[f64; 2]>,
    presented: Option<PointerFrame>,
    inside: bool,
    left_down: bool,
    edges: VecDeque<SceneEdge>,
}

impl ScenePointer {
    /// Current sample in logical surface UV, top-left origin.
    pub(crate) fn sample(&self) -> Option<[f64; 2]> {
        self.sample
    }

    /// The scene sample used by scripts. An invalidated sample holds its last scene point.
    pub(crate) fn script_sample(&self) -> Option<[f64; 2]> {
        if self.inside {
            self.sample
                .and_then(|uv| self.presented.as_ref()?.placement.map(uv))
        } else {
            self.sample_in_scene
        }
    }

    pub(crate) fn present(&mut self, frame: PointerFrame) -> Option<Arc<CursorGeometry>> {
        if self.inside
            && let Some(uv) = self.sample
        {
            // A sample taken before this frame was shown used the previous
            // placement. Queued edges keep their points; a later Cancel must not.
            self.sample_in_scene = frame.placement.map(uv);
        }
        self.presented
            .replace(frame)
            .and_then(|frame| frame.geometry)
    }

    pub(crate) fn presented_frame(&self) -> Option<&PointerFrame> {
        self.presented.as_ref()
    }

    pub(crate) fn presented_geometry(&self) -> Option<&Arc<CursorGeometry>> {
        self.presented.as_ref()?.geometry.as_ref()
    }

    /// Whether the last position still represents a hover over this surface.
    pub(crate) fn is_inside(&self) -> bool {
        self.inside
    }

    /// Whether an admitted left press is still held.
    pub(crate) fn left_down(&self) -> bool {
        self.left_down
    }

    /// Pending transitions in order, with points in logical surface UV.
    #[cfg(test)]
    pub(crate) fn edges(&self) -> impl Iterator<Item = PointerEdge> + '_ {
        self.edges.iter().map(|edge| edge.native)
    }

    /// Pending transitions in order, with their original scene point and hit geometry.
    pub(crate) fn scene_edges(&self) -> &VecDeque<SceneEdge> {
        &self.edges
    }

    /// Removes the prefix acknowledged by a queued script tick.
    pub(crate) fn consume_edges(&mut self, count: usize) {
        drop(self.edges.drain(..count));
    }

    fn push_edge(&mut self, edge: PointerEdge) {
        if self.edges.len() == MAX_POINTER_EDGES {
            // Reserve a slot to end any capture left by the discarded prefix.
            drop(self.edges.drain(..2));
            self.edges.push_front(SceneEdge {
                edge: PointerEdge::Cancel { point: None },
                geometry: None,
                #[cfg(test)]
                native: PointerEdge::Cancel { point: None },
            });
        }
        let point = |uv| match edge {
            PointerEdge::Cancel { .. } => self.sample_in_scene,
            _ => self.presented.as_ref()?.placement.map(uv),
        };
        self.edges.push_back(SceneEdge {
            edge: edge.map_point(point),
            geometry: self.presented_geometry().map(Arc::clone),
            #[cfg(test)]
            native: edge,
        });
    }

    fn cancel_press(&mut self) {
        if std::mem::take(&mut self.left_down) {
            self.push_edge(PointerEdge::Cancel { point: self.sample });
        }
    }

    /// Clears the held position, button and admitted identity on input stop.
    pub(crate) fn clear(&mut self) {
        self.cancel_press();
        self.admission.withdraw();
        self.sample = None;
        self.sample_in_scene = None;
        self.inside = false;
    }

    /// Applies one native event. Stale identities and ordinals are ignored.
    pub(crate) fn receive(&mut self, event: SurfaceInputEvent) {
        let event = match event {
            SurfaceInputEvent::Geometry(geometry) => {
                // A new geometry ends the press, but the normalized position
                // stays meaningful across a resize or scale change.
                if self.admission.geometry(geometry) {
                    self.inside = false;
                    self.cancel_press();
                }
                return;
            }
            SurfaceInputEvent::Pointer(event) => event,
        };
        if !self.admission.accept(&event) {
            return;
        }
        let to_uv = |position| surface_uv(position, event.geometry.size.css_size);
        // Only an admitted LeftDown arms the button. The physical snapshot
        // can still report a held button after the platform cancels the press.
        let uv = match event.kind {
            SurfacePointerKind::Enter { position } | SurfacePointerKind::Move { position } => {
                to_uv(position)
            }
            SurfacePointerKind::LeftDown { position } => {
                let point = to_uv(position);
                self.left_down = true;
                self.push_edge(PointerEdge::Down { point });
                point
            }
            SurfacePointerKind::LeftUp { position } => {
                let point = to_uv(position);
                self.left_down = false;
                self.push_edge(PointerEdge::Up { point });
                point
            }
            SurfacePointerKind::Leave => {
                // Leave disarms the platform interaction, so a native release
                // delivered under Wayland's implicit grab may produce no LeftUp.
                self.cancel_press();
                self.inside = false;
                return;
            }
            SurfacePointerKind::Cancel { reason } => {
                self.cancel_press();
                self.inside = false;
                match reason {
                    PointerCancelReason::SurfaceLost => self.clear(),
                    // The next seat uses the same geometry and ordinal stream.
                    PointerCancelReason::SeatLost => {
                        self.sample = None;
                        self.sample_in_scene = None;
                    }
                    PointerCancelReason::GeometryChanged => self.admission.withdraw(),
                    PointerCancelReason::OutOfBounds
                    | PointerCancelReason::QueueOverflow
                    | PointerCancelReason::InvalidPosition => {}
                }
                return;
            }
        };
        if let Some(uv) = uv {
            self.sample = Some(uv);
            self.sample_in_scene = self
                .presented
                .as_ref()
                .and_then(|frame| frame.placement.map(uv));
            self.inside = true;
        }
    }
}

/// Maps a logical surface position to normalized UV of that same surface.
///
/// Positions on the far edge (`== size`) are admitted; slightly outside finite
/// positions clamp like upstream `CScene::updateMouse`. Nonfinite input, an
/// empty surface or a position far outside it is rejected.
pub(crate) fn surface_uv(position: [f64; 2], logical: [u32; 2]) -> Option<[f64; 2]> {
    let mut uv = [0.0; 2];
    for axis in 0..2 {
        let size = f64::from(logical[axis]);
        let point = position[axis];
        if size < 1.0 || !point.is_finite() || point < -size || point > 2.0 * size {
            return None;
        }
        uv[axis] = (point / size).clamp(0.0, 1.0);
    }
    Some(uv)
}

#[cfg(test)]
#[path = "../tests/scene_pointer/mapping.rs"]
mod tests;
