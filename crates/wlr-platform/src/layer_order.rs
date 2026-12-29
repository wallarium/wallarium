//! Keeps the wallpaper above the backgrounds other programs draw in the same
//! layer (decision `platform/layer-order-held-by-display-process`).
//!
//! A layer-shell compositor puts a new surface above the older ones of its
//! layer and tells the older ones nothing, so a desktop shell that starts or
//! restarts after the wallpaper hides it with its own background. [`LayerOrder`]
//! decides when the wallpaper has to be raised; the Wayland loop does it:
//!
//! - Hyprland and niri tell the order of the layer ([`LayerWatch`]). niri has
//!   no event for layers, so it is asked after changes of windows and
//!   workspaces and as the wallpaper is drawn, at most every
//!   [`CHECK_INTERVAL`].
//! - Other compositors tell nothing, but wlroots configures every surface of an
//!   output again whenever its layers change. Such a configure, equal to the
//!   last, does not say what changed, so the wallpaper is raised after each,
//!   which costs two commits without a new picture.
//!
//! A raise that is needed is never given up, only put off. While raises are
//! undone soon after they were made (a program that insists on being on top, or
//! a run of notifications), each waits twice as long as the one before
//! ([`PAUSE`]); one that lasted starts the series over. So the wallpaper comes
//! back in the end, and a quarrel is soon down to one exchange a minute. A long
//! wait under a background the compositor names is reported
//! ([`crate::StackingWarning::StackingNotHeld`]) and withdrawn once a raise
//! lasts.

use std::{
    task::Waker,
    time::{Duration, Instant},
};

use crate::desktop::{
    LayoutEndpoint,
    layers::{LayerEndpoint, LayerPlace, LayerWatch},
    reconnect::Backoff,
};
use crate::desktop_stacking::{DesktopStacking, StackingRule};

/// How often niri is asked while the wallpaper is drawn.
const CHECK_INTERVAL: Duration = Duration::from_secs(2);
/// A starting shell changes the layers many times in a row: without the order
/// they are answered with one raise this long after the first.
const SETTLE: Duration = Duration::from_millis(300);
/// The wait after a raise that was undone: from `first`, doubled every time in a
/// row up to `ceiling`. A raise that lasted `stable` was not undone: a shell that
/// restarts every few seconds is answered at once. `stable` is above
/// [`CHECK_INTERVAL`], within which niri shows a rival.
const PAUSE: Backoff = Backoff {
    first: Duration::from_millis(250),
    ceiling: Duration::from_secs(60),
    stable: Duration::from_secs(3),
};
/// A wait worth telling the user about.
const LONG_PAUSE: Duration = Duration::from_secs(8);

/// How the wallpaper gets above the other surfaces of its layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Raise {
    /// The surface leaves its layer and comes back: the compositor puts it on
    /// top. The picture stays.
    Relayer,
    /// A new surface: niri orders a layer by age, whatever a surface does later.
    Replace,
}

/// How the loop learns that the order changed.
#[derive(Debug)]
enum Evidence {
    /// The compositor tells the order.
    Told {
        endpoint: LayerEndpoint,
        /// Wakes the loop.
        wake: Waker,
        /// Runs only while the surface is shown: a process without one (parked,
        /// waiting for its output) has no thread and asks nothing.
        watch: Option<LayerWatch>,
        /// When to ask again a compositor without events.
        next_check: Instant,
    },
    /// Only repeated configures.
    Configures,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The surface has shown nothing yet.
    New,
    /// Raised or shown for the first time; the compositor has not processed it,
    /// so what it says is about the order before.
    Unconfirmed,
    /// The order is watched.
    Watching,
}

/// A raise the wallpaper needs.
#[derive(Debug)]
struct Need {
    raise_at: Instant,
    /// The background above the wallpaper, where the compositor tells it.
    cover: Option<String>,
}

/// The last time the wallpaper came on top and how the times before fared.
#[derive(Clone, Copy, Debug)]
struct Raised {
    at: Instant,
    /// Times in a row it was undone within [`PAUSE`]'s `stable` time.
    undone: u32,
    /// The next need has been judged: this raise is counted in `undone`, or it
    /// lasted and began the series over.
    judged: bool,
}

/// The place of one wallpaper surface among the backgrounds of its output.
#[derive(Debug)]
pub(crate) struct LayerOrder {
    output: String,
    evidence: Evidence,
    phase: Phase,
    need: Option<Need>,
    raised: Option<Raised>,
    /// Reported once another background stays above for long, and from then on
    /// whenever that changes.
    stacking: Option<DesktopStacking>,
    delivered: Option<DesktopStacking>,
}

impl LayerOrder {
    /// Watches `output` through the compositor's `ipc` where it tells about
    /// layers. `wake` ends the loop's sleep when there is news.
    pub(crate) fn new(output: &str, ipc: Option<&LayoutEndpoint>, wake: Waker) -> Self {
        let evidence = match ipc.and_then(LayerEndpoint::of) {
            Some(endpoint) => Evidence::Told {
                endpoint,
                wake,
                watch: None,
                next_check: Instant::now(),
            },
            None => Evidence::Configures,
        };
        Self {
            output: output.to_owned(),
            evidence,
            phase: Phase::New,
            need: None,
            raised: None,
            stacking: None,
            delivered: None,
        }
    }

    /// The surface is gone or withdrawn: nothing is to be raised. The next one
    /// starts anew, with the waits of this one.
    pub(crate) fn surface_gone(&mut self) {
        self.phase = Phase::New;
        self.need = None;
        self.delivered = None;
        if let Evidence::Told { watch, .. } = &mut self.evidence {
            *watch = None;
        }
    }

    /// The wallpaper is drawn into the new surface of a [`Raise::Replace`] now.
    pub(crate) fn surface_replaced(&mut self) {
        self.phase = Phase::New;
    }

    /// How this compositor lets the wallpaper rise.
    pub(crate) fn raise(&self) -> Raise {
        match self.evidence {
            Evidence::Told {
                endpoint: LayerEndpoint::Niri(_),
                ..
            } => Raise::Replace,
            Evidence::Told { .. } | Evidence::Configures => Raise::Relayer,
        }
    }

    /// A frame was committed. After the first one of a surface the loop asks the
    /// compositor for an answer ([`Self::confirmed`]), after a
    /// [`Raise::Relayer`] when nothing tells what came while the surface was
    /// being prepared.
    pub(crate) fn frame_shown(&mut self, now: Instant) -> Option<FirstFrame> {
        let first = self.phase == Phase::New;
        if first {
            self.phase = Phase::Unconfirmed;
        }
        match &mut self.evidence {
            Evidence::Told { .. } if first => Some(FirstFrame::Confirm),
            Evidence::Configures if first => Some(FirstFrame::RaiseAndConfirm),
            Evidence::Told {
                endpoint: LayerEndpoint::Niri(_),
                watch: Some(watch),
                next_check,
                ..
            } if now >= *next_check => {
                *next_check = now + CHECK_INTERVAL;
                watch.check();
                None
            }
            Evidence::Told { .. } | Evidence::Configures => None,
        }
    }

    /// The compositor processed everything up to the raise or the first frame.
    pub(crate) fn confirmed(&mut self) {
        self.phase = Phase::Watching;
        let Evidence::Told {
            endpoint,
            wake,
            watch,
            next_check,
        } = &mut self.evidence
        else {
            return;
        };
        *next_check = Instant::now() + CHECK_INTERVAL;
        if let Some(watch) = watch {
            watch.check();
            return;
        }
        // It asks by itself once it is connected.
        match LayerWatch::start(endpoint.clone(), self.output.clone(), wake.clone()) {
            Ok(started) => *watch = Some(started),
            Err(error) => eprintln!(
                "{}: other backgrounds are not watched: {error}",
                self.output
            ),
        }
    }

    /// The surface was configured again with the size it has.
    pub(crate) fn configured_again(&mut self, now: Instant) {
        if self.phase == Phase::Watching && matches!(self.evidence, Evidence::Configures) {
            self.want(now, now + SETTLE, None);
        }
    }

    /// The compositor told where the wallpaper stands.
    fn place(&mut self, now: Instant, place: LayerPlace) {
        match place {
            LayerPlace::Covered { by } => self.want(now, now, Some(by)),
            LayerPlace::OnTop => {
                // The other background went by itself: as good as a raise, and
                // it counts as one from now on.
                if self.need.take().is_some()
                    && let Some(raised) = &mut self.raised
                {
                    raised.at = now;
                    raised.judged = false;
                }
            }
            LayerPlace::Absent => {}
        }
    }

    /// The wallpaper has to rise, not before `earliest`.
    fn want(&mut self, now: Instant, earliest: Instant, cover: Option<String>) {
        if let Some(need) = &mut self.need {
            need.cover = cover;
            return;
        }
        let mut raise_at = earliest;
        if let Some(raised) = &mut self.raised {
            if !std::mem::replace(&mut raised.judged, true) {
                let lasted = now.saturating_duration_since(raised.at) >= PAUSE.stable;
                raised.undone = if lasted {
                    0
                } else {
                    raised.undone.saturating_add(1)
                };
            }
            if raised.undone > 0 {
                raise_at = raise_at.max(raised.at + PAUSE.delay(raised.undone));
            }
        }
        if let Some(cover) = &cover {
            eprintln!(
                "{}: the background \"{cover}\" is above the wallpaper, raising it in {} ms",
                self.output,
                raise_at.saturating_duration_since(now).as_millis()
            );
        }
        self.need = Some(Need { raise_at, cover });
    }

    /// When a reported cover counts as gone: the raise has lasted.
    fn clear_at(&self) -> Option<Instant> {
        let warned = self.stacking.is_some_and(|stacking| !stacking.held);
        (warned && self.need.is_none())
            .then_some(self.raised.map(|raised| raised.at + PAUSE.stable))
            .flatten()
    }

    /// When [`Self::due`] has to be asked without another event.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        if self.phase != Phase::Watching {
            return None;
        }
        self.need
            .as_ref()
            .map(|need| need.raise_at)
            .or_else(|| self.clear_at())
    }

    /// Takes the compositor's news; true when the wallpaper has to be raised
    /// now ([`Self::raise`]).
    pub(crate) fn due(&mut self, now: Instant) -> bool {
        if self.phase != Phase::Watching {
            return false;
        }
        if let Evidence::Told {
            watch: Some(watch), ..
        } = &self.evidence
            && let Some(place) = watch.take()
        {
            self.place(now, place);
        }
        if let Some(need) = &self.need {
            if now >= need.raise_at {
                self.need = None;
                self.phase = Phase::Unconfirmed;
                self.raised = Some(Raised {
                    at: now,
                    undone: self.raised.map_or(0, |raised| raised.undone),
                    judged: false,
                });
                return true;
            }
            if need.cover.is_some()
                && self
                    .raised
                    .is_some_and(|raised| need.raise_at.duration_since(raised.at) >= LONG_PAUSE)
            {
                self.report(false);
            }
        } else if self.clear_at().is_some_and(|at| now >= at) {
            self.report(true);
        }
        false
    }

    fn report(&mut self, held: bool) {
        self.stacking = Some(DesktopStacking {
            manager: None,
            rule: StackingRule::AboveBackgrounds,
            held,
            budget_spent: !held,
        });
    }

    /// The profile the presenter does not know yet.
    pub(crate) fn undelivered(&mut self) -> Option<DesktopStacking> {
        if self.delivered == self.stacking {
            return None;
        }
        self.delivered = self.stacking;
        self.stacking
    }
}

/// What the loop does after the first frame of a surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FirstFrame {
    /// Ask the compositor for an answer.
    Confirm,
    /// [`Raise::Relayer`] first.
    RaiseAndConfirm,
}

#[cfg(test)]
#[path = "layer_order_tests.rs"]
mod tests;
