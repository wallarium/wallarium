//! `fit` and `position` of an assignment: which wallpapers accept them, and
//! how the manager hands them to the display process.
//!
//! Scene and Video draw one picture of a known size, so it can cover,
//! be contained in or be stretched over the output. A Web page lays itself
//! out at the output size; there is no picture to place, so anything other
//! than the default is refused, never dropped. Inspect and the manager's
//! checks ask [`check`] and [`support`], so they agree.

use std::fmt;

use wlr_content::ProjectKind;
use wlr_control::protocol::{Fit, FitSupport, Position};

/// Why a kind of wallpaper accepts only the default placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unsupported {
    /// Stable kebab-case token, reported as `capabilities.fit.code`.
    pub(crate) code: &'static str,
    /// Human-readable reason.
    pub(crate) reason: &'static str,
}

/// `None` when `kind` accepts every `fit` and `position`.
fn unsupported(kind: ProjectKind) -> Option<Unsupported> {
    match kind {
        ProjectKind::Scene | ProjectKind::Video => None,
        ProjectKind::Web => Some(Unsupported {
            code: "web-unsupported",
            reason: "a Web page lays itself out at the output size; it has no picture to place",
        }),
        _ => Some(Unsupported {
            code: "kind-unsupported",
            reason: "only Scene and Video wallpapers are placed on the output",
        }),
    }
}

/// `capabilities.fit` of inspect for `kind`.
pub(crate) fn support(kind: ProjectKind) -> FitSupport {
    match unsupported(kind) {
        None => FitSupport::Supported {
            modes: Fit::ALL.to_vec(),
        },
        Some(refusal) => FitSupport::Unsupported {
            code: refusal.code.to_owned(),
            reason: refusal.reason.to_owned(),
        },
    }
}

/// A placement other than the default for a wallpaper that does not take one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rejected {
    fit: Fit,
    position: Position,
    why: Unsupported,
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "fit {} with position [{}, {}] is not accepted ({}): {}",
            self.fit,
            self.position.x(),
            self.position.y(),
            self.why.code,
            self.why.reason
        )
    }
}

impl std::error::Error for Rejected {}

/// Checks a placement for a project of `kind`; the default always passes.
/// The `position`-only-with-`cover` rule is the config validator's.
///
/// # Errors
///
/// `kind` accepts only `cover` at the centre (`web-unsupported`).
pub(crate) fn check(fit: &Fit, position: Position, kind: ProjectKind) -> Result<(), Rejected> {
    if fit.is_cover() && position.is_center() {
        return Ok(());
    }
    match unsupported(kind) {
        None => Ok(()),
        Some(why) => Err(Rejected {
            fit: fit.clone(),
            position,
            why,
        }),
    }
}

/// `--fit MODE` and `--position X,Y` of a display process (an independent
/// worker or the root of a Shared group), each only when it differs from
/// the default, so a default assignment starts with the same command line
/// as before.
pub(crate) fn worker_arguments(fit: &Fit, position: Position) -> Vec<String> {
    let mut args = Vec::new();
    if !fit.is_cover() {
        args.extend(["--fit".to_owned(), fit.name().to_owned()]);
    }
    if !position.is_center() {
        args.extend(["--position".to_owned(), position.to_string()]);
    }
    args
}

#[cfg(test)]
#[path = "../tests/placement/unit.rs"]
mod tests;
