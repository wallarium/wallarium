//! What the window may offer, decided from what the manager reports.
//!
//! The window reads pointer support for each wallpaper from `inspect`.

use wlr_control::protocol::{InspectV1, Support};

/// Whether the manager confirmed that the wallpaper takes pointer input.
pub fn pointer_available(inspect: Option<&InspectV1>) -> bool {
    inspect.is_some_and(|inspect| matches!(inspect.capabilities.pointer, Support::Supported {}))
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{
        PlaybackRateSupport, ProjectKind, SharedSupport, Verdict, WallpaperCapabilities,
    };

    use super::*;

    fn inspect(kind: ProjectKind, pointer: Support) -> InspectV1 {
        InspectV1 {
            kind,
            title: None,
            verdict: Verdict::Supported {},
            properties: Vec::new(),
            preset: None,
            capabilities: WallpaperCapabilities {
                playback_rate: PlaybackRateSupport::Unsupported {
                    code: String::new(),
                    reason: String::new(),
                },
                audio: Support::Supported {},
                audio_reactive: Support::Supported {},
                pointer,
                shared: SharedSupport::Supported {},
                fit: wlr_control::protocol::FitSupport::Supported {
                    modes: wlr_control::protocol::Fit::ALL.to_vec(),
                },
            },
        }
    }

    #[test]
    fn pointer_follows_inspect() {
        let video = inspect(
            ProjectKind::Video,
            Support::Unsupported {
                reason: "Video takes no pointer input".into(),
            },
        );
        assert!(!pointer_available(Some(&video)));
        let scene = inspect(ProjectKind::Scene, Support::Supported {});
        assert!(pointer_available(Some(&scene)));
        assert!(!pointer_available(None));
    }
}
