//! Surface identity admission and immediate Web pointer routing; no App queue.

use std::path::Path;

use anyhow::Result;
use wlr_platform::{PointerPolicy, SurfaceInputGeometry, SurfacePointerEvent, SurfacePointerKind};
use wlr_web::CefPointerEvent;

/// Both the manager and wallpaper must allow input.
pub(crate) fn pointer_enabled(global: bool, wallpaper: bool) -> bool {
    global && wallpaper
}

/// How content uses pointer input, independently of settings (decision
/// `shared/web-groups`, "Pointer").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerUse {
    /// The content never reads the pointer.
    Ignores,
    /// Each output's events go to that output's own view (Web).
    PerOutput,
    /// One consumer reads the pointer for every output it shows (Scene: one
    /// camera and one script per group), so it needs an output of its own.
    Exclusive,
}

impl PointerUse {
    /// The content reads the pointer at all.
    pub(crate) fn takes(self) -> bool {
        self != Self::Ignores
    }

    /// The content keeps its output out of a Shared group while input is on.
    pub(crate) fn exclusive(self) -> bool {
        self == Self::Exclusive
    }

    /// The content reads the pointer in a process that is (or is not) grouped.
    pub(crate) fn taken_in(self, grouped: bool) -> bool {
        self.takes() && (!grouped || self == Self::PerOutput)
    }

    /// The use a project kind implies, or `None` when only the Scene itself tells.
    pub(crate) fn of_kind(kind: wlr_content::ProjectKind) -> Option<Self> {
        match kind {
            wlr_content::ProjectKind::Web => Some(Self::PerOutput),
            wlr_content::ProjectKind::Scene => None,
            _ => Some(Self::Ignores),
        }
    }
}

/// Reports how a wallpaper uses pointer input, independently of settings.
///
/// # Errors
/// The Scene or its assets cannot be read for pointer analysis.
pub(crate) fn content_pointer_use(
    resolved: &wlr_content::ResolvedProject,
    assets: Option<&Path>,
) -> Result<PointerUse> {
    match PointerUse::of_kind(resolved.project().kind()) {
        Some(pointer_use) => Ok(pointer_use),
        None if wlr_content::scene_reads_pointer(resolved, assets)? => Ok(PointerUse::Exclusive),
        None => Ok(PointerUse::Ignores),
    }
}

/// Treats unreadable content as an exclusive pointer consumer and reports the analysis error.
pub(crate) fn pointer_use_or_assume(
    analysis: Result<PointerUse>,
    report: impl FnOnce(anyhow::Error),
) -> PointerUse {
    analysis.unwrap_or_else(|error| {
        report(error);
        PointerUse::Exclusive
    })
}

/// Applies pointer input only on live surfaces whose wallpaper reads it in
/// that process: an independent consumer, or a grouped per-output one.
pub(crate) fn worker_policy(
    enabled: bool,
    command: &str,
    pointer_use: PointerUse,
    grouped: bool,
) -> PointerPolicy {
    if enabled && pointer_use.taken_in(grouped) && matches!(command, "preview" | "background") {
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
