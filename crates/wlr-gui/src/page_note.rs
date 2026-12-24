//! The page of a web wallpaper on a monitor (`outputs[].page`) turned into what the
//! picker shows: one line about its trouble and, under "Details", what is known of it.
//! The texts live in `ui/page_note.slint`; here only the codes are chosen, so the choice
//! is tested without a display.

use wlr_control::protocol::{OutputStatus, PageProblemCode, PageStatus};

use crate::model::presents;

/// What the picker shows of a monitor's web page. `Default` shows nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageNote {
    /// The browser is being started again.
    pub restarting: bool,
    /// What broke in the page.
    pub problem: Option<PageProblemCode>,
    /// The project's file the problem is about, empty when unknown.
    pub file: String,
    /// The page called on the closed network, for "Details" only.
    pub network: bool,
    /// Addresses it called on, empty when they are not named.
    pub origins: String,
}

impl PageNote {
    /// The note of an output; nothing while no display process presents on it.
    pub fn of_output(status: Option<&OutputStatus>) -> Self {
        status
            .filter(|status| presents(status.stage))
            .and_then(|status| status.page.as_ref())
            .map_or_else(Self::default, Self::of)
    }

    fn of(page: &PageStatus) -> Self {
        let problem = page.problem.as_ref();
        Self {
            restarting: page.restarting,
            problem: problem.map(|problem| problem.code),
            file: problem
                .and_then(|problem| problem.file.clone())
                .unwrap_or_default(),
            network: page.network_blocked.is_some(),
            origins: page
                .network_blocked
                .as_deref()
                .unwrap_or_default()
                .join(", "),
        }
    }

    /// Slint code of the problem (`PageInfo.problem` in `ui/page_note.slint`).
    pub fn problem_code(&self) -> i32 {
        match self.problem {
            None => 0,
            Some(PageProblemCode::ScriptError) => 1,
            Some(PageProblemCode::MediaUnsupported) => 2,
        }
    }
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{PageProblem, Stage};

    use super::*;
    use crate::model::{OutputView, Tone};

    fn output(page: PageStatus) -> OutputStatus {
        OutputStatus {
            connected: true,
            stage: Stage::Active,
            page: Some(page),
            ..OutputStatus::default()
        }
    }
    fn broken(code: PageProblemCode, file: Option<&str>) -> PageStatus {
        PageStatus {
            problem: Some(PageProblem {
                code,
                file: file.map(Into::into),
            }),
            ..PageStatus::default()
        }
    }

    #[test]
    fn every_problem_has_a_code_and_names_its_file() {
        for (code, file, slint) in [
            (PageProblemCode::ScriptError, Some("js/main.js"), 1),
            (PageProblemCode::MediaUnsupported, None, 2),
        ] {
            let note = PageNote::of_output(Some(&output(broken(code, file))));
            assert_eq!(note.problem_code(), slint);
            assert_eq!(note.file, file.unwrap_or_default());
            assert!(!note.restarting && !note.network);
        }
    }

    #[test]
    fn a_broken_page_may_lose_its_browser_too() {
        let note = PageNote::of_output(Some(&output(PageStatus {
            restarting: true,
            ..broken(PageProblemCode::ScriptError, None)
        })));
        assert!(note.restarting);
        assert_eq!(note.problem_code(), 1);
    }

    #[test]
    fn the_closed_network_is_no_problem() {
        let note = PageNote::of_output(Some(&output(PageStatus {
            network_blocked: Some(vec![
                "https://a.example".into(),
                "wss://b.example:81".into(),
            ]),
            ..PageStatus::default()
        })));
        assert_eq!((note.restarting, note.problem_code()), (false, 0));
        assert!(note.network);
        assert_eq!(note.origins, "https://a.example, wss://b.example:81");
        let unnamed = PageNote::of_output(Some(&output(PageStatus {
            network_blocked: Some(Vec::new()),
            ..PageStatus::default()
        })));
        assert!(unnamed.network && unnamed.origins.is_empty());
    }

    #[test]
    fn nothing_is_shown_without_a_page_or_a_presenting_process() {
        assert_eq!(PageNote::of_output(None), PageNote::default());
        let mut status = output(broken(PageProblemCode::ScriptError, None));
        for stage in [Stage::Stopped, Stage::Failed, Stage::RecoveryRequired] {
            status.stage = stage;
            assert_eq!(PageNote::of_output(Some(&status)), PageNote::default());
        }
        status.stage = Stage::Active;
        status.page = None;
        assert_eq!(PageNote::of_output(Some(&status)), PageNote::default());
    }

    #[test]
    fn a_broken_page_leaves_the_tone_and_the_problem_of_its_monitor() {
        let view = OutputView {
            name: "DP-1".into(),
            info: None,
            status: Some(output(PageStatus {
                restarting: true,
                ..broken(PageProblemCode::MediaUnsupported, None)
            })),
        };
        assert_eq!(view.tone(), Tone::Active);
        assert_eq!(view.problem(), None);
    }

    /// Every text of the note is translated.
    #[test]
    fn the_texts_are_translated() {
        let ui = include_str!("../ui/page_note.slint");
        let texts: Vec<&str> = ui
            .split("@tr(\"")
            .skip(1)
            .map(|rest| rest.split('"').next().expect("a closed string"))
            .collect();
        assert_eq!(texts.len(), 10);
        for text in texts {
            let russian = crate::i18n::translate_in(crate::i18n::Language::Russian, text);
            assert_ne!(russian, text);
        }
    }
}
