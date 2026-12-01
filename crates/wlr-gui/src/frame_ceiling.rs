//! Effective frame-rate limits and the text shown when applying a wallpaper.

use wlr_control::protocol::WEB_MAX_FPS;

use crate::{
    catalog::project::ProjectType,
    i18n::{self, Language},
};

// Use the active language in the picker and allow explicit translation in
// tests so they can share these msgids without changing the process language.
macro_rules! tr {
    ($msgid:literal, $language:expr, $($arg:expr),+ $(,)?) => {
        match $language {
            Some(language) => i18n::format(i18n::translate_in(language, $msgid), &[$(&$arg),+]),
            None => crate::tr!($msgid, $($arg),+),
        }
    };
}

/// The display-rate ceiling specific to this wallpaper type, if any.
pub fn max_fps(kind: ProjectType) -> Option<u32> {
    (kind == ProjectType::Web).then_some(WEB_MAX_FPS)
}

/// A short label for the wallpaper's frame-rate ceiling, or an empty string.
pub fn note(kind: ProjectType) -> String {
    note_in(kind, None)
}

fn note_in(kind: ProjectType, language: Option<Language>) -> String {
    max_fps(kind).map_or_else(String::new, |fps| {
        tr!("Web wallpapers: up to {} fps", language, fps)
    })
}

/// Explains the frame-rate ceiling where one applies, in the current language.
pub fn details(kind: ProjectType) -> String {
    details_in(kind, None)
}

fn details_in(kind: ProjectType, language: Option<Language>) -> String {
    max_fps(kind).map_or_else(String::new, |fps| {
        tr!(
            "Web wallpapers are drawn by a built-in browser that shows at most {} frames per second. At higher rates it keeps using more and more memory. If you set a higher frame rate for the monitor, Web wallpapers still run at up to {} fps. Scene and video wallpapers can run faster.",
            language,
            fps,
            fps,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OTHER_KINDS: [ProjectType; 5] = [
        ProjectType::Scene,
        ProjectType::Video,
        ProjectType::Preset,
        ProjectType::Application,
        ProjectType::Unknown,
    ];

    #[test]
    fn only_web_has_a_frame_rate_ceiling() {
        assert_eq!(max_fps(ProjectType::Web), Some(60));
        assert_eq!(max_fps(ProjectType::Web), Some(WEB_MAX_FPS));
        for kind in OTHER_KINDS {
            assert_eq!(max_fps(kind), None, "{kind:?}");
        }
    }

    #[test]
    fn web_labels_use_the_ceiling_in_each_language() {
        let language = Some(i18n::language());
        assert_eq!(note(ProjectType::Web), note_in(ProjectType::Web, language));
        assert_eq!(
            details(ProjectType::Web),
            details_in(ProjectType::Web, language)
        );

        for language in Language::ALL {
            let note = note_in(ProjectType::Web, Some(language));
            let details = details_in(ProjectType::Web, Some(language));
            let expected_note = match language {
                Language::English => "Web wallpapers: up to 60 fps",
                Language::Russian => "Web-обои: не больше 60 к/с",
            };
            assert_eq!(note, expected_note);
            for text in [&note, &details] {
                assert!(!text.trim().is_empty(), "{language:?}");
                let numbers = text
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|part| !part.is_empty())
                    .map(|part| part.parse::<u32>().expect("frame rate fits in u32"));
                let mut has_ceiling = false;
                for number in numbers {
                    assert!(number <= WEB_MAX_FPS, "{language:?}: {text}");
                    has_ceiling |= number == 60;
                }
                assert!(has_ceiling, "{language:?}: {text}");
            }
        }
    }

    #[test]
    fn labels_are_empty_for_other_kinds() {
        for kind in OTHER_KINDS {
            assert!(note(kind).is_empty(), "{kind:?}");
            assert!(details(kind).is_empty(), "{kind:?}");
        }
    }
}
