//! Desktop profile: which desktop manager draws the desktop window (icons)
//! and where the background window stands relative to it. The rules here are
//! those of an X11 session; under KWin `desktop::PlasmaDesktop` decides and on
//! other layer-shell compositors `layer_order`; they report the same profile.
//!
//! Cinnamon's `nemo-desktop` draws a transparent desktop window, so the
//! background goes right below it and the icons stay visible. `xfdesktop`
//! (XFCE) and `caja` (MATE) paint an opaque desktop window, so the background
//! goes above it and their icons are covered; an unknown `DESKTOP` client is
//! treated the same way. That is a visible degradation, reported to the host
//! as warnings ([`DesktopStacking::warnings`]).
//!
//! The decision is a pure function of the stacking order ([`decide`]); the
//! X11 loop only reads the order and sends the restack it asks for. Holding
//! the position is event driven: the loop re-decides after every change of
//! `_NET_CLIENT_LIST_STACKING` and restacks only when the rule is broken (a
//! restarted manager lowers its new window below ours), never on a timer.
//! [`Docking`] bounds the restacks, so a window manager or another program
//! that keeps undoing them cannot make a restack loop.

use std::time::{Duration, Instant};

/// A desktop manager known by its `WM_CLASS`.
///
/// The types here carry no status codes: the protocol
/// (`wlr_control::protocol::DesktopManager` and its siblings) is the one
/// source of codes, and the host maps these variants to it in one function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopManager {
    /// Cinnamon's `nemo-desktop`: transparent desktop window, icons on top.
    NemoDesktop,
    /// XFCE's `xfdesktop`: opaque desktop window.
    Xfdesktop,
    /// MATE's `caja`: opaque desktop window.
    Caja,
    /// Plasma's `plasmashell` under KWin (`desktop::PlasmaDesktop`): opaque
    /// unless the user chose this engine's wallpaper type in Plasma, and then
    /// the background goes below it.
    Plasma,
    /// Another `_NET_WM_WINDOW_TYPE_DESKTOP` client.
    Unknown,
}

impl DesktopManager {
    /// Whether its desktop window lets the background show through.
    fn transparent(self) -> bool {
        self == Self::NemoDesktop
    }
}

/// Where the background window stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackingRule {
    /// Right below the desktop manager's window (its icons stay visible).
    BelowManager,
    /// Above the desktop manager's window (its icons are covered).
    AboveManager,
    /// No desktop manager window on this output: the window manager keeps
    /// the `DESKTOP` window at the bottom by itself.
    Bottom,
    /// Above the backgrounds other programs draw in the same layer
    /// (layer-shell compositors, `layer_order`).
    AboveBackgrounds,
}

/// A visible consequence of the stacking the user should know about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackingWarning {
    /// The background covers the icons of an opaque desktop manager.
    DesktopIconsHidden,
    /// A desktop window of an unknown program is covered by the background.
    UnknownDesktopManager,
    /// The stacking breaks the rule and the restack budget is spent: the
    /// background stays where it is until the budget window slides. A broken
    /// rule a restack is still fixing is not a warning (only `held = false`).
    StackingNotHeld,
}

/// The desktop profile of one background window, reported to the presenter
/// (`Presenter::desktop_stacking_changed`) whenever it changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopStacking {
    /// The desktop manager the rule refers to; `None` without one on the output.
    pub manager: Option<DesktopManager>,
    /// The rule for this manager.
    pub rule: StackingRule,
    /// Whether the current stacking order satisfies the rule (a fact about
    /// the order, briefly `false` while a restack is on its way).
    pub held: bool,
    /// The rule is broken and is not corrected for now: no restack is left in
    /// the budget, or `layer_order` waits before the next raise
    /// ([`StackingWarning::StackingNotHeld`]); always `false` while held.
    pub budget_spent: bool,
}

impl DesktopStacking {
    /// The warnings of this profile, most important first.
    pub fn warnings(&self) -> Vec<StackingWarning> {
        let mut warnings = Vec::new();
        if self.rule == StackingRule::AboveManager {
            warnings.push(match self.manager {
                Some(DesktopManager::Unknown) | None => StackingWarning::UnknownDesktopManager,
                Some(_) => StackingWarning::DesktopIconsHidden,
            });
        }
        if !self.held && self.budget_spent {
            warnings.push(StackingWarning::StackingNotHeld);
        }
        warnings
    }
}

/// One window of the stacking order (bottom to top) as the rule sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// The background window being placed.
    Own,
    /// A desktop window of a desktop manager overlapping the background's output.
    Manager {
        window: u32,
        manager: DesktopManager,
    },
    /// Anything else: ordinary windows, panels, desktop windows on other
    /// outputs and the backgrounds of other outputs.
    Other,
}

/// Restack direction relative to a sibling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    Above,
    Below,
}

/// A restack of the background relative to `sibling`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Restack {
    pub(crate) sibling: u32,
    pub(crate) direction: Direction,
}

/// The profile for one stacking order and the restack that would satisfy it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Decision {
    pub(crate) stacking: DesktopStacking,
    /// `Some` exactly when the rule is not held.
    pub(crate) restack: Option<Restack>,
}

/// The rule for a stacking order (bottom to top); `None` while the
/// background is not in it (not managed yet).
///
/// The topmost opaque desktop window (xfdesktop, caja, unknown) must be
/// below the background, or nothing of the background shows. A transparent
/// nemo window above that one gets the background right below it: the
/// lowest such nemo window, so no other nemo window ends up under the
/// background. Without any desktop manager window the order is the window
/// manager's business.
pub(crate) fn decide(stack: &[Entry]) -> Option<Decision> {
    let own = stack.iter().position(|entry| *entry == Entry::Own)?;
    let managers = || {
        stack
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match *entry {
                Entry::Manager { window, manager } => Some((index, window, manager)),
                _ => None,
            })
    };
    let opaque = managers().rfind(|(_, _, manager)| !manager.transparent());
    let floor = opaque.map(|(index, ..)| index);
    let nemo = managers().find(|(index, _, manager)| {
        manager.transparent() && floor.is_none_or(|floor| *index > floor)
    });
    let (manager, rule, held, restack) = match (nemo, opaque) {
        (Some((index, window, manager)), _) => {
            let held = own < index && floor.is_none_or(|floor| own > floor);
            let restack = Restack {
                sibling: window,
                direction: Direction::Below,
            };
            (Some(manager), StackingRule::BelowManager, held, restack)
        }
        (None, Some((index, window, manager))) => {
            let restack = Restack {
                sibling: window,
                direction: Direction::Above,
            };
            (
                Some(manager),
                StackingRule::AboveManager,
                own > index,
                restack,
            )
        }
        (None, None) => {
            return Some(Decision {
                stacking: DesktopStacking {
                    manager: None,
                    rule: StackingRule::Bottom,
                    held: true,
                    budget_spent: false,
                },
                restack: None,
            });
        }
    };
    Some(Decision {
        stacking: DesktopStacking {
            manager,
            rule,
            held,
            budget_spent: false,
        },
        restack: (!held).then_some(restack),
    })
}

/// The desktop manager a `WM_CLASS` value (instance and class, each
/// NUL-terminated) names. nemo-desktop sets its program name (`nemo-desktop`
/// / `Nemo-desktop`), xfdesktop `xfdesktop` / `Xfdesktop`, caja's desktop
/// window `desktop_window` / `Caja`: matched case-insensitively on either
/// part. [not checked live: the exact `WM_CLASS` of nemo and caja.]
pub(crate) fn manager_from_class(wm_class: &[u8]) -> DesktopManager {
    wm_class
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .take(2)
        .find_map(|part| match part.to_ascii_lowercase().as_slice() {
            b"nemo-desktop" => Some(DesktopManager::NemoDesktop),
            b"xfdesktop" => Some(DesktopManager::Xfdesktop),
            b"caja" => Some(DesktopManager::Caja),
            _ => None,
        })
        .unwrap_or(DesktopManager::Unknown)
}

/// How a restack reaches the window manager.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestackMethod {
    /// `_NET_RESTACK_WINDOW` with source indication 2 ("pager"): muffin
    /// ignores a plain ConfigureRequest restack when the active window has a
    /// newer user time, marco handles the message too.
    NetRestackWindow,
    /// A ConfigureWindow with sibling and stack mode, which the window
    /// manager receives as a ConfigureRequest (xfwm4 has no
    /// `_NET_RESTACK_WINDOW` but honours the request).
    ConfigureRequest,
}

/// The method for a window manager by what its `_NET_SUPPORTED` lists.
pub(crate) fn restack_method(supports_net_restack: bool) -> RestackMethod {
    if supports_net_restack {
        RestackMethod::NetRestackWindow
    } else {
        RestackMethod::ConfigureRequest
    }
}

/// Restacks allowed within [`RESTACK_WINDOW`]. A manager restart costs one
/// or two; more means someone keeps undoing them.
const RESTACK_BURST: usize = 4;
const RESTACK_WINDOW: Duration = Duration::from_secs(30);

/// The background's docking over time: the latest profile and a bounded
/// restack budget.
#[derive(Debug, Default)]
pub(crate) struct Docking {
    /// The latest profile, `None` before the first decision.
    stacking: Option<DesktopStacking>,
    /// When the restacks within the budget window were sent.
    sent: Vec<Instant>,
}

impl Docking {
    /// Takes a fresh decision at `now`: returns the restack to send, if the
    /// rule is broken and the budget allows one. With the budget spent the
    /// profile says so (`budget_spent`, the `stacking-not-held` warning).
    pub(crate) fn observe(&mut self, decision: Decision, now: Instant) -> Option<Restack> {
        let mut stacking = decision.stacking;
        let restack = decision.restack.and_then(|restack| {
            self.sent
                .retain(|sent| now.saturating_duration_since(*sent) < RESTACK_WINDOW);
            if self.sent.len() >= RESTACK_BURST {
                stacking.budget_spent = true;
                return None;
            }
            self.sent.push(now);
            Some(restack)
        });
        self.stacking = Some(stacking);
        restack
    }

    /// The latest profile.
    pub(crate) fn stacking(&self) -> Option<DesktopStacking> {
        self.stacking
    }

    /// Forgets the profile (the background window is gone); the budget stays.
    pub(crate) fn forget(&mut self) {
        self.stacking = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DesktopManager::{Caja, NemoDesktop, Unknown, Xfdesktop};
    use Entry::{Other, Own};

    fn manager(window: u32, manager: DesktopManager) -> Entry {
        Entry::Manager { window, manager }
    }

    fn below(sibling: u32) -> Option<Restack> {
        Some(Restack {
            sibling,
            direction: Direction::Below,
        })
    }

    fn above(sibling: u32) -> Option<Restack> {
        Some(Restack {
            sibling,
            direction: Direction::Above,
        })
    }

    /// Stack bottom to top, manager, rule, held, restack.
    type Case<'a> = (
        &'a [Entry],
        Option<DesktopManager>,
        StackingRule,
        bool,
        Option<Restack>,
    );

    #[test]
    fn rule_by_manager_and_order() {
        use StackingRule::{AboveManager, BelowManager, Bottom};
        let cases: &[Case<'_>] = &[
            // No desktop manager: nothing to do.
            (&[Own, Other], None, Bottom, true, None),
            (&[Other, Own], None, Bottom, true, None),
            // nemo: right below it; held when below, restacked when above.
            (
                &[Own, manager(7, NemoDesktop), Other],
                Some(NemoDesktop),
                BelowManager,
                true,
                None,
            ),
            (
                &[manager(7, NemoDesktop), Own, Other],
                Some(NemoDesktop),
                BelowManager,
                false,
                below(7),
            ),
            // A restarted nemo lowered its new window below the background.
            (
                &[manager(9, NemoDesktop), Own],
                Some(NemoDesktop),
                BelowManager,
                false,
                below(9),
            ),
            // xfdesktop and caja: above them; icons covered.
            (
                &[manager(3, Xfdesktop), Own, Other],
                Some(Xfdesktop),
                AboveManager,
                true,
                None,
            ),
            (
                &[Own, manager(3, Xfdesktop)],
                Some(Xfdesktop),
                AboveManager,
                false,
                above(3),
            ),
            (
                &[Own, manager(4, Caja), Other],
                Some(Caja),
                AboveManager,
                false,
                above(4),
            ),
            // Unknown desktop client: conservative, above it.
            (
                &[Own, manager(5, Unknown)],
                Some(Unknown),
                AboveManager,
                false,
                above(5),
            ),
            (
                &[manager(5, Unknown), Own],
                Some(Unknown),
                AboveManager,
                true,
                None,
            ),
            // Several nemo windows: below the lowest one.
            (
                &[manager(1, NemoDesktop), Own, manager(2, NemoDesktop)],
                Some(NemoDesktop),
                BelowManager,
                false,
                below(1),
            ),
            (
                &[Own, manager(1, NemoDesktop), manager(2, NemoDesktop)],
                Some(NemoDesktop),
                BelowManager,
                true,
                None,
            ),
            // An opaque window under a transparent one: between the two.
            (
                &[manager(3, Xfdesktop), Own, manager(7, NemoDesktop)],
                Some(NemoDesktop),
                BelowManager,
                true,
                None,
            ),
            (
                &[Own, manager(3, Xfdesktop), manager(7, NemoDesktop)],
                Some(NemoDesktop),
                BelowManager,
                false,
                below(7),
            ),
            // A nemo window under an opaque one shows nothing: above the opaque.
            (
                &[manager(7, NemoDesktop), Own, manager(3, Xfdesktop)],
                Some(Xfdesktop),
                AboveManager,
                false,
                above(3),
            ),
            // Two opaque windows: above the topmost.
            (
                &[manager(3, Xfdesktop), Own, manager(4, Caja)],
                Some(Caja),
                AboveManager,
                false,
                above(4),
            ),
        ];
        for (stack, manager, rule, held, restack) in cases {
            let decision = decide(stack).expect("own window in the stack");
            assert_eq!(
                decision.stacking,
                DesktopStacking {
                    manager: *manager,
                    rule: *rule,
                    held: *held,
                    budget_spent: false,
                },
                "{stack:?}"
            );
            assert_eq!(decision.restack, *restack, "{stack:?}");
        }
    }

    #[test]
    fn no_decision_before_the_window_is_managed() {
        assert_eq!(decide(&[]), None);
        assert_eq!(decide(&[manager(7, NemoDesktop), Other]), None);
    }

    #[test]
    fn warnings_name_the_degradation() {
        let profile = |manager, rule, held| DesktopStacking {
            manager,
            rule,
            held,
            budget_spent: !held,
        };
        let codes = |stacking: DesktopStacking| stacking.warnings();
        assert!(codes(profile(Some(NemoDesktop), StackingRule::BelowManager, true)).is_empty());
        assert!(codes(profile(None, StackingRule::Bottom, true)).is_empty());
        assert_eq!(
            codes(profile(Some(Xfdesktop), StackingRule::AboveManager, true)),
            [StackingWarning::DesktopIconsHidden]
        );
        assert_eq!(
            codes(profile(Some(Caja), StackingRule::AboveManager, false)),
            [
                StackingWarning::DesktopIconsHidden,
                StackingWarning::StackingNotHeld
            ]
        );
        assert_eq!(
            codes(profile(Some(Unknown), StackingRule::AboveManager, true)),
            [StackingWarning::UnknownDesktopManager]
        );
        assert_eq!(
            codes(profile(
                Some(NemoDesktop),
                StackingRule::BelowManager,
                false
            )),
            [StackingWarning::StackingNotHeld]
        );
    }

    #[test]
    fn manager_is_named_by_wm_class() {
        for (class, expected) in [
            (&b"nemo-desktop\0Nemo-desktop\0"[..], NemoDesktop),
            (b"xfdesktop\0Xfdesktop\0", Xfdesktop),
            (b"desktop_window\0Caja\0", Caja),
            (b"caja\0Caja\0", Caja),
            // Missing terminator, odd case.
            (b"XFDESKTOP", Xfdesktop),
            // Neither part names a known manager.
            (b"nemo\0Nemo\0", Unknown),
            (b"pcmanfm\0Pcmanfm\0", Unknown),
            (b"", Unknown),
            (b"\0\0", Unknown),
            // Only the first two parts count.
            (b"a\0b\0xfdesktop\0", Unknown),
            (b"\xff\xfe\0Caja\0", Caja),
        ] {
            assert_eq!(manager_from_class(class), expected, "{class:?}");
        }
    }

    #[test]
    fn restack_method_follows_net_supported() {
        assert_eq!(restack_method(true), RestackMethod::NetRestackWindow);
        assert_eq!(restack_method(false), RestackMethod::ConfigureRequest);
    }

    #[test]
    fn docking_bounds_restacks() {
        let broken = decide(&[manager(7, NemoDesktop), Own]).expect("decision");
        let held = decide(&[Own, manager(7, NemoDesktop)]).expect("decision");
        let start = Instant::now();
        let mut docking = Docking::default();
        assert_eq!(docking.stacking(), None);
        // A held rule never restacks.
        assert_eq!(docking.observe(held, start), None);
        assert_eq!(docking.stacking(), Some(held.stacking));
        // Four restacks within the window, then none until it slides.
        for second in 0..4 {
            assert_eq!(
                docking.observe(broken, start + Duration::from_secs(second)),
                below(7)
            );
        }
        assert_eq!(
            docking.observe(broken, start + Duration::from_secs(5)),
            None
        );
        assert!(!docking.stacking().expect("profile").held);
        assert_eq!(
            docking.observe(broken, start + Duration::from_secs(31)),
            below(7)
        );
        docking.forget();
        assert_eq!(docking.stacking(), None);
    }

    /// `stacking-not-held` means "we gave up": a broken rule that a restack is
    /// still fixing is not reported, a broken rule with the budget spent is.
    #[test]
    fn stacking_not_held_only_after_the_budget_is_spent() {
        let broken = decide(&[Own, manager(3, Xfdesktop)]).expect("decision");
        let held = decide(&[manager(3, Xfdesktop), Own]).expect("decision");
        let start = Instant::now();
        let at = |second| start + Duration::from_secs(second);
        // (decision, second, restack expected, stacking-not-held expected)
        let cases = [
            (broken, 0, true, false), // violation, restack sent: no warning
            (held, 1, false, false),
            (broken, 2, true, false),
            (broken, 3, true, false),
            (broken, 4, true, false),  // fourth restack in 30 s
            (broken, 5, false, true),  // budget spent: warning
            (held, 6, false, false),   // held again: no warning
            (broken, 7, false, true),  // still no budget
            (broken, 31, true, false), // the window slid: restacking again
        ];
        let mut docking = Docking::default();
        for (decision, second, restack, warned) in cases {
            assert_eq!(
                docking.observe(decision, at(second)).is_some(),
                restack,
                "restack at {second} s"
            );
            let stacking = docking.stacking().expect("profile");
            assert_eq!(stacking.held, decision.stacking.held, "held at {second} s");
            assert_eq!(
                stacking
                    .warnings()
                    .contains(&StackingWarning::StackingNotHeld),
                warned,
                "warning at {second} s"
            );
        }
    }
}
