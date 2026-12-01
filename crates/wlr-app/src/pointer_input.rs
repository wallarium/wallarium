//! Surface identity admission and immediate Web pointer routing; no App queue.

use std::path::Path;

use anyhow::Result;
use wlr_platform::{PointerPolicy, SurfaceInputGeometry, SurfacePointerEvent, SurfacePointerKind};
use wlr_web::CefPointerEvent;

/// Both the manager and wallpaper must allow input.
pub(crate) fn pointer_enabled(global: bool, wallpaper: bool) -> bool {
    global && wallpaper
}

/// Reports whether a wallpaper uses pointer input, independently of settings.
///
/// # Errors
/// The Scene or its assets cannot be read for pointer analysis.
pub(crate) fn content_takes_pointer(
    resolved: &wlr_content::ResolvedProject,
    assets: Option<&Path>,
) -> Result<bool> {
    match resolved.project().kind() {
        wlr_content::ProjectKind::Web => Ok(true),
        wlr_content::ProjectKind::Scene => Ok(wlr_content::scene_reads_pointer(resolved, assets)?),
        _ => Ok(false),
    }
}

/// Treats unreadable content as a possible pointer consumer and reports the analysis error.
pub(crate) fn takes_pointer_or_assume(
    analysis: Result<bool>,
    report: impl FnOnce(anyhow::Error),
) -> bool {
    analysis.unwrap_or_else(|error| {
        report(error);
        true
    })
}

/// Applies pointer input only on live, independent surfaces whose wallpaper reads it.
pub(crate) fn worker_policy(
    enabled: bool,
    command: &str,
    takes_pointer: bool,
    grouped: bool,
) -> PointerPolicy {
    if enabled && takes_pointer && !grouped && matches!(command, "preview" | "background") {
        PointerPolicy::SurfaceLocal
    } else {
        PointerPolicy::Passthrough
    }
}

#[derive(Default)]
pub(crate) struct SurfaceAdmission {
    current: Option<SurfaceInputGeometry>,
    ordinal: u64,
}

impl SurfaceAdmission {
    /// Only an independent Geometry notification establishes current identity.
    pub(crate) fn geometry(&mut self, geometry: SurfaceInputGeometry) -> bool {
        if self.current == Some(geometry) {
            return false;
        }
        if let Some(current) = self.current
            && (geometry.identity.generation < current.identity.generation
                || (geometry.identity.generation == current.identity.generation
                    && geometry.identity.geometry_revision < current.identity.geometry_revision))
        {
            return false;
        }
        self.current = (geometry.identity.generation != 0
            && geometry.identity.geometry_revision != 0
            && geometry
                .size
                .css_size
                .into_iter()
                .all(|n| (1..=8192).contains(&n)))
        .then_some(geometry);
        self.ordinal = 0;
        true
    }

    pub(crate) fn withdraw(&mut self) {
        self.current = None;
        self.ordinal = 0;
    }

    /// Called before any consumer target lookup, including for cancellation.
    pub(crate) fn accept(&mut self, event: &SurfacePointerEvent) -> bool {
        if self.current != Some(event.geometry) || event.ordinal <= self.ordinal {
            return false;
        }
        self.ordinal = event.ordinal;
        true
    }
}

fn logical_dip(position: [f64; 2], bounds: [u32; 2]) -> Option<[i32; 2]> {
    if !bounds.into_iter().all(|n| (1..=8192).contains(&n))
        || position
            .into_iter()
            .zip(bounds)
            .any(|(point, bound)| !point.is_finite() || point < 0. || point >= f64::from(bound))
    {
        return None;
    }
    // The original finite fractional point was checked against requested CSS
    // bounds. These are already local logical coordinates, regardless of DPR.
    Some(position.map(|point| point.floor() as i32))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Intent {
    Ignore,
    Cancel,
    Event(CefPointerEvent),
}

#[derive(Default)]
pub(crate) struct Interaction {
    native_pressed: bool,
    pressed: bool,
    suppressed: bool,
    inside: bool,
}

impl Interaction {
    /// Lifecycle invalidation never invents a native button release.
    pub(crate) fn invalidate(&mut self) {
        self.pressed = false;
        self.suppressed = true;
        self.inside = false;
    }

    pub(crate) fn unavailable(&mut self, native_pressed: bool) {
        self.invalidate();
        self.native_pressed = native_pressed;
    }

    pub(crate) fn receive(
        &mut self,
        kind: SurfacePointerKind,
        left_pressed: bool,
        bounds: [u32; 2],
    ) -> Intent {
        let was_native_pressed = self.native_pressed;
        self.native_pressed = left_pressed;
        let position = match kind {
            SurfacePointerKind::Enter { position }
            | SurfacePointerKind::Move { position }
            | SurfacePointerKind::LeftDown { position }
            | SurfacePointerKind::LeftUp { position } => position,
            SurfacePointerKind::Leave | SurfacePointerKind::Cancel { .. } => {
                self.invalidate();
                return Intent::Cancel;
            }
        };
        let Some([x, y]) = logical_dip(position, bounds) else {
            let had_interaction = self.inside || self.pressed;
            self.invalidate();
            return if had_interaction {
                Intent::Cancel
            } else {
                Intent::Ignore
            };
        };
        match kind {
            SurfacePointerKind::Enter { .. } | SurfacePointerKind::Move { .. } => {
                if left_pressed && (self.suppressed || !self.pressed) {
                    return Intent::Ignore;
                }
                if !left_pressed && self.pressed {
                    self.invalidate();
                    return Intent::Cancel;
                }
                self.inside = true;
                Intent::Event(CefPointerEvent::Move { x, y })
            }
            SurfacePointerKind::LeftDown { .. } => {
                if was_native_pressed || !left_pressed {
                    return Intent::Ignore;
                }
                self.suppressed = false;
                self.pressed = true;
                self.inside = true;
                Intent::Event(CefPointerEvent::LeftDown { x, y })
            }
            SurfacePointerKind::LeftUp { .. } => {
                if left_pressed {
                    self.invalidate();
                    return Intent::Cancel;
                }
                if self.suppressed || !self.pressed {
                    return Intent::Ignore;
                }
                self.pressed = false;
                self.inside = true;
                Intent::Event(CefPointerEvent::LeftUp { x, y })
            }
            SurfacePointerKind::Leave | SurfacePointerKind::Cancel { .. } => unreachable!(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    Event(CefPointerEvent),
    Cancel,
}

/// Local dispatch outcome only; never a native/DOM/paint receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dispatch {
    Queued,
    Backpressured,
    Cancelled,
}

/// Executes at most Move+Down+Cancel, immediately on the existing event loop.
pub(crate) fn deliver<E>(
    state: &mut Interaction,
    intent: Intent,
    mut dispatch: impl FnMut(Command) -> std::result::Result<Dispatch, E>,
) -> std::result::Result<(), E> {
    let event = match intent {
        Intent::Ignore => return Ok(()),
        Intent::Cancel => {
            state.invalidate();
            dispatch(Command::Cancel)?;
            return Ok(());
        }
        Intent::Event(event) => event,
    };
    let events = match event {
        CefPointerEvent::LeftDown { x, y } => [Some(CefPointerEvent::Move { x, y }), Some(event)],
        _ => [Some(event), None],
    };
    for event in events.into_iter().flatten() {
        let outcome = match dispatch(Command::Event(event)) {
            Ok(outcome) => outcome,
            Err(error) => {
                state.invalidate();
                return Err(error);
            }
        };
        match outcome {
            Dispatch::Queued => {}
            Dispatch::Cancelled => {
                state.invalidate();
                break;
            }
            Dispatch::Backpressured => {
                state.invalidate();
                dispatch(Command::Cancel)?;
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/pointer_input/routing.rs"]
mod tests;
