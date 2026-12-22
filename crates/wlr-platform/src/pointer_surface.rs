//! Selection and identity checks for the Wayland pointer surface.

use super::OutputMode;
use crate::{CompositorProfile, PointerPolicy};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PointerTarget {
    None,
    Visible,
    Separate,
}

impl PointerTarget {
    pub(super) fn select(
        policy: PointerPolicy,
        mode: &OutputMode,
        profile: CompositorProfile,
        has_viewporter: bool,
    ) -> Self {
        match (policy, mode, profile, has_viewporter) {
            (PointerPolicy::Passthrough, ..) | (_, _, CompositorProfile::X11, _) => Self::None,
            (
                PointerPolicy::SurfaceLocal,
                OutputMode::Background { .. },
                CompositorProfile::Generic,
                true,
            ) => Self::Separate,
            (
                PointerPolicy::SurfaceLocal,
                _,
                CompositorProfile::KWin | CompositorProfile::Generic | CompositorProfile::Mutter,
                _,
            ) => Self::Visible,
        }
    }

    pub(super) fn visible_accepts_input(self) -> bool {
        self == Self::Visible
    }
}

/// Whether `surface` is the one the selected target takes pointer input from.
/// With a separate input surface the visible one never matches, even after the
/// input surface is retired, so its events cannot leak through a fallback.
pub(super) fn matches_pointer_surface<T: PartialEq>(
    target: PointerTarget,
    surface: &T,
    visible: Option<&T>,
    separate: Option<&T>,
) -> bool {
    match target {
        PointerTarget::None => false,
        PointerTarget::Visible => visible == Some(surface),
        PointerTarget::Separate => separate == Some(surface),
    }
}

#[cfg(test)]
mod tests {
    use super::{OutputMode, PointerTarget, matches_pointer_surface};
    use crate::{
        CompositorProfile::{Generic, KWin, Mutter, X11},
        PointerPolicy::{Passthrough, SurfaceLocal},
    };

    #[test]
    fn selects_pointer_target_for_every_policy_mode_profile_and_viewporter() {
        use PointerTarget::{None, Separate, Visible};

        let preview = OutputMode::Preview {
            width: 800,
            height: 600,
        };
        let background = OutputMode::Background {
            output: "eDP-1".into(),
        };
        let modes = [
            (&preview, false),
            (&preview, true),
            (&background, false),
            (&background, true),
        ];
        for (policy, profile, expected_targets) in [
            (Passthrough, Generic, [None; 4]),
            (Passthrough, KWin, [None; 4]),
            (Passthrough, X11, [None; 4]),
            (SurfaceLocal, Generic, [Visible, Visible, Visible, Separate]),
            (SurfaceLocal, KWin, [Visible; 4]),
            (Passthrough, Mutter, [None; 4]),
            (SurfaceLocal, Mutter, [Visible; 4]),
            (SurfaceLocal, X11, [None; 4]),
        ] {
            for ((mode, has_viewporter), expected) in modes.into_iter().zip(expected_targets) {
                assert_eq!(
                    PointerTarget::select(policy, mode, profile, has_viewporter),
                    expected,
                    "{policy:?} {mode:?} {profile:?} viewporter={has_viewporter}"
                );
            }
        }
    }

    #[test]
    fn visible_region_accepts_input_only_when_the_visible_surface_is_selected() {
        assert!(PointerTarget::Visible.visible_accepts_input());
        assert!(!PointerTarget::Separate.visible_accepts_input());
        assert!(!PointerTarget::None.visible_accepts_input());
    }

    #[test]
    fn matches_only_the_active_pointer_surface() {
        use PointerTarget::{None, Separate, Visible};

        let visible = 1;
        let separate = 2;
        let retired = 3;
        assert!(matches_pointer_surface(
            Visible,
            &visible,
            Some(&visible),
            Option::None
        ));
        assert!(!matches_pointer_surface(
            Visible,
            &visible,
            Option::None,
            Option::None
        ));
        assert!(!matches_pointer_surface(
            None,
            &visible,
            Some(&visible),
            Option::None
        ));
        assert!(matches_pointer_surface(
            Separate,
            &separate,
            Some(&visible),
            Some(&separate)
        ));
        assert!(!matches_pointer_surface(
            Separate,
            &visible,
            Some(&visible),
            Some(&separate)
        ));
        assert!(!matches_pointer_surface(
            Separate,
            &retired,
            Some(&visible),
            Some(&separate)
        ));
        // A retired input surface does not hand the pointer back to the visible one.
        assert!(!matches_pointer_surface(
            Separate,
            &visible,
            Some(&visible),
            Option::None
        ));
        assert!(!matches_pointer_surface(
            Separate,
            &separate,
            Some(&visible),
            Option::None
        ));
    }
}
