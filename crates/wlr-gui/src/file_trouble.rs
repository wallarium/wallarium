//! What is wrong with the settings file, said once for the strip of the window,
//! its settings page, the setup wizard and the tray.
//!
//! Whether an earlier text acts is known to the service alone: it holds that
//! text. What is wrong with a line is explained from the window's own reading of
//! the same file, because the service names only the place and a code.

use std::path::{Path, PathBuf};

use wlr_config::{Problem, words};
use wlr_control::protocol::{ConfigStatus, EarlierTextCause};

use crate::{i18n::language, settings_keeper::Trouble, tr};

/// What is wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fault {
    /// The window cannot write the file; everything in it acts.
    ReadOnly,
    /// The first mistake.
    Mistake {
        line: usize,
        /// What is wrong in the line and what to write.
        why: Option<String>,
    },
    Empty,
    Missing,
    Unreadable(String),
}

/// What acts while the file does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Acting {
    /// Its earlier text.
    Earlier,
    /// No earlier text was found; the wallpapers of before the restart stay.
    BeforeRestart,
    /// The service has said nothing: only the settings of the window are known to
    /// be as before.
    Window,
}

/// The trouble to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTrouble {
    fault: Fault,
    acting: Acting,
    path: PathBuf,
}

impl FileTrouble {
    /// What the service says of its file, or else what the window has found in
    /// `own_path`.
    pub fn of(
        service: Option<&ConfigStatus>,
        own: Option<&Trouble>,
        own_path: &Path,
    ) -> Option<Self> {
        if let Some(mut trouble) = Self::of_service(service) {
            if trouble.path == own_path {
                trouble.explain(service, own);
            }
            return Some(trouble);
        }
        let fault = match own? {
            Trouble::ReadOnly => Fault::ReadOnly,
            Trouble::Mistake(problem) => Fault::Mistake {
                line: problem.place.line,
                why: Some(sentence(problem)),
            },
            Trouble::Unreadable(reason) => Fault::Unreadable(reason.clone()),
        };
        Some(Self {
            fault,
            acting: Acting::Window,
            path: own_path.to_owned(),
        })
    }

    /// What the service alone says: without the reason of a mistake.
    pub fn of_service(service: Option<&ConfigStatus>) -> Option<Self> {
        let config = service?;
        let earlier = config.earlier_text.as_ref()?;
        Some(Self {
            fault: match earlier.because {
                EarlierTextCause::Mistakes => Fault::Mistake {
                    line: config.problems.first().map_or(1, |problem| problem.line),
                    why: None,
                },
                EarlierTextCause::Empty => Fault::Empty,
                EarlierTextCause::Missing => Fault::Missing,
                EarlierTextCause::Unreadable => {
                    Fault::Unreadable(earlier.reason.clone().unwrap_or_default())
                }
            },
            acting: match earlier.saved_at {
                Some(_) => Acting::Earlier,
                None => Acting::BeforeRestart,
            },
            path: config.path.clone(),
        })
    }

    /// Adds the words for what the service names by a code, if the window has read
    /// the same.
    fn explain(&mut self, service: Option<&ConfigStatus>, own: Option<&Trouble>) {
        let named = service.and_then(|config| config.problems.first());
        match (&mut self.fault, own) {
            (Fault::Mistake { line, why }, Some(Trouble::Mistake(own)))
                if *line == own.place.line
                    && named.is_some_and(|named| named.code == own.kind.code()) =>
            {
                *why = Some(sentence(own));
            }
            (Fault::Unreadable(reason), Some(Trouble::Unreadable(own))) => reason.clone_from(own),
            _ => {}
        }
    }

    /// Whether what the person wrote does not act: that is said on every page. A
    /// read-only file acts, and matters only where the window would write it.
    pub fn file_does_not_act(&self) -> bool {
        self.fault != Fault::ReadOnly
    }

    /// The file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// One line: what is wrong.
    pub fn title(&self) -> String {
        match &self.fault {
            Fault::ReadOnly => tr!("The settings file is read-only").to_owned(),
            Fault::Mistake { line, .. } => {
                tr!("There is a mistake in the settings file: line {}", line)
            }
            Fault::Empty => tr!("The settings file is empty").to_owned(),
            Fault::Missing => tr!("The settings file is gone").to_owned(),
            Fault::Unreadable(_) => tr!("The settings file cannot be read").to_owned(),
        }
    }

    /// The reason if there is one, what acts now, and where the file is.
    pub fn text(&self, home: Option<&Path>) -> String {
        let path = crate::paths::shown(&self.path, home);
        let why = match &self.fault {
            Fault::ReadOnly => {
                return tr!(
                    "Language, appearance and library are changed in the file itself: {}",
                    path
                );
            }
            Fault::Mistake { why, .. } => why.as_deref(),
            Fault::Unreadable(reason) => Some(reason.as_str()).filter(|reason| !reason.is_empty()),
            Fault::Empty | Fault::Missing => None,
        };
        let acting = match self.acting {
            Acting::Earlier => tr!("The earlier settings stay in force."),
            Acting::BeforeRestart => {
                tr!("The wallpapers from before the service restarted stay.")
            }
            Acting::Window => {
                tr!(
                    "Until it is corrected, language, appearance and library cannot be changed here."
                )
            }
        };
        let place = tr!("File: {}", path);
        let lines = why.into_iter().chain([acting, place.as_str()]);
        lines.collect::<Vec<_>>().join("\n")
    }
}

/// The words of `wallarium config check` as a sentence of their own.
fn sentence(problem: &Problem) -> String {
    words::sentence(problem, words::Say(language()))
}

#[cfg(test)]
pub(crate) mod tests {
    use wlr_control::protocol::{ConfigProblem, ConfigState, EarlierText};

    use super::*;

    const PATH: &str = "/home/u/.config/wallarium/config.toml";
    /// The second line has a mistake.
    const TEXT: &[u8] = b"[monitor.any]\nfsp = 30\n";

    pub(crate) fn earlier(because: EarlierTextCause) -> EarlierText {
        EarlierText {
            because,
            saved_at: Some(1_700_000_000),
            reason: None,
        }
    }

    /// What a service says that has read [`TEXT`], or no text at all.
    pub(crate) fn config(earlier: EarlierText) -> ConfigStatus {
        let mistakes = earlier.because == EarlierTextCause::Mistakes;
        ConfigStatus {
            path: PATH.into(),
            state: ConfigState::Saved {},
            problems: mistakes
                .then(|| ConfigProblem {
                    line: 2,
                    column: 1,
                    key: Some("monitor.any.fsp".into()),
                    code: "unknown-key".into(),
                })
                .into_iter()
                .collect(),
            earlier_text: Some(earlier),
        }
    }

    fn own_mistake(text: &[u8]) -> Trouble {
        let problems = wlr_config::read(text).problems;
        Trouble::Mistake(problems.into_iter().next().expect("a mistake"))
    }

    fn said(service: Option<&ConfigStatus>, own: Option<&Trouble>) -> Option<(String, String)> {
        let trouble = FileTrouble::of(service, own, Path::new(PATH))?;
        assert!(trouble.file_does_not_act());
        Some((trouble.title(), trouble.text(Some(Path::new("/home/u")))))
    }

    fn lines(title: &str, text: &[&str]) -> Option<(String, String)> {
        Some((title.into(), text.join("\n")))
    }

    const FILE: &str = "File: ~/.config/wallarium/config.toml";
    const STAYS: &str = "The earlier settings stay in force.";

    #[test]
    fn a_mistake_is_said_with_its_line_and_the_words_of_config_check() {
        let service = config(earlier(EarlierTextCause::Mistakes));
        let title = "There is a mistake in the settings file: line 2";
        let own = own_mistake(TEXT);
        let Trouble::Mistake(problem) = &own else {
            unreachable!()
        };
        let why = words::sentence(problem, words::Say(language()));
        assert!(why.contains("fps"), "{why}");
        assert_eq!(
            said(Some(&service), Some(&own)),
            lines(title, &[&why, STAYS, FILE])
        );
        // The window has not read this text yet, or has read another one.
        assert_eq!(said(Some(&service), None), lines(title, &[STAYS, FILE]));
        let other = own_mistake(b"[monitor.any]\nfps = 0\n");
        assert_eq!(
            said(Some(&service), Some(&other)),
            lines(title, &[STAYS, FILE])
        );
    }

    #[test]
    fn an_empty_a_missing_and_an_unreadable_file_have_words_of_their_own() {
        let of = |because| said(Some(&config(earlier(because))), None);
        assert_eq!(
            of(EarlierTextCause::Empty),
            lines("The settings file is empty", &[STAYS, FILE])
        );
        assert_eq!(
            of(EarlierTextCause::Missing),
            lines("The settings file is gone", &[STAYS, FILE])
        );
        let mut closed = config(earlier(EarlierTextCause::Unreadable));
        closed.earlier_text.as_mut().expect("it").reason = Some("permission denied".into());
        let title = "The settings file cannot be read";
        assert_eq!(
            said(Some(&closed), None),
            lines(title, &["permission denied", STAYS, FILE])
        );
        let own = Trouble::Unreadable("in the language of the window".into());
        assert_eq!(
            said(Some(&closed), Some(&own)),
            lines(title, &["in the language of the window", STAYS, FILE])
        );
    }

    #[test]
    fn no_earlier_text_is_promised_when_there_is_none() {
        let mut service = config(earlier(EarlierTextCause::Empty));
        service.earlier_text.as_mut().expect("it").saved_at = None;
        assert_eq!(
            said(Some(&service), None),
            lines(
                "The settings file is empty",
                &[
                    "The wallpapers from before the service restarted stay.",
                    FILE
                ]
            )
        );
    }

    #[test]
    fn without_the_service_the_window_says_what_it_has_read() {
        let (title, text) = said(None, Some(&own_mistake(TEXT))).expect("a trouble");
        assert_eq!(title, "There is a mistake in the settings file: line 2");
        assert!(text.contains("cannot be changed here"), "{text}");
        assert!(!text.contains(STAYS), "{text}");
    }

    #[test]
    fn a_valid_file_and_a_read_only_one_are_no_matter_for_every_page() {
        let mut fine = config(earlier(EarlierTextCause::Empty));
        fine.earlier_text = None;
        assert_eq!(FileTrouble::of(Some(&fine), None, Path::new(PATH)), None);
        let closed = FileTrouble::of(Some(&fine), Some(&Trouble::ReadOnly), Path::new(PATH));
        assert!(!closed.expect("a trouble").file_does_not_act());
    }
}
