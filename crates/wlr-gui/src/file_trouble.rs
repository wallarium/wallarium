//! What is wrong with the settings file, said once for the strip of the window,
//! its settings page, the setup wizard and the tray.
//!
//! Whether an earlier text acts is known to the service alone: it holds that
//! text. What is wrong with a line is explained from the window's own reading of
//! the same file, because the service names only the place and a code.

use std::path::{Path, PathBuf};

use wlr_config::{Problem, ProblemKind, words};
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
        /// Mistakes after it.
        more: usize,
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
}

/// The trouble to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTrouble {
    fault: Fault,
    /// `None`: the service has said nothing.
    acting: Option<Acting>,
    /// The window cannot change its own settings until the file is corrected.
    window_waits: bool,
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
        let window_waits = matches!(own, Some(Trouble::Mistake { .. } | Trouble::Unreadable(_)));
        if let Some(mut trouble) = Self::of_service(service) {
            trouble.window_waits = window_waits;
            if trouble.path == own_path {
                trouble.explain(service, own);
            }
            return Some(trouble);
        }
        let fault = match own? {
            Trouble::ReadOnly => Fault::ReadOnly,
            Trouble::Mistake { first, more, .. } => Fault::Mistake {
                line: first.place.line,
                why: Some(sentence(first)),
                more: *more,
            },
            Trouble::Unreadable(reason) => Fault::Unreadable(reason.clone()),
        };
        Some(Self {
            fault,
            acting: None,
            window_waits,
            path: own_path.to_owned(),
        })
    }

    /// An empty file, for a program that needs what was in it.
    pub fn empty(path: &Path) -> Self {
        Self {
            fault: Fault::Empty,
            acting: None,
            window_waits: false,
            path: path.to_owned(),
        }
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
                    more: config.problems.len().saturating_sub(1),
                },
                EarlierTextCause::Empty => Fault::Empty,
                EarlierTextCause::Missing => Fault::Missing,
                EarlierTextCause::Unreadable => {
                    Fault::Unreadable(earlier.reason.clone().unwrap_or_default())
                }
            },
            acting: Some(match earlier.saved_at {
                Some(_) => Acting::Earlier,
                None => Acting::BeforeRestart,
            }),
            window_waits: false,
            path: config.path.clone(),
        })
    }

    /// Adds the words for what the service names by a code, if the window has read
    /// the same.
    fn explain(&mut self, service: Option<&ConfigStatus>, own: Option<&Trouble>) {
        let named = service.and_then(|config| config.problems.first());
        match (&mut self.fault, own) {
            (Fault::Mistake { line, why, .. }, Some(Trouble::Mistake { first: own, .. }))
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

    /// Whether the settings of before are in force, and not only the wallpapers.
    pub fn earlier_text_acts(&self) -> bool {
        self.acting == Some(Acting::Earlier)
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

    /// More about it, if there is more.
    fn why(&self) -> Option<&str> {
        match &self.fault {
            Fault::Mistake { why, .. } => why.as_deref(),
            Fault::Unreadable(reason) => Some(reason.as_str()).filter(|reason| !reason.is_empty()),
            Fault::ReadOnly | Fault::Empty | Fault::Missing => None,
        }
    }

    /// What is wrong and why, for a command that cannot go on.
    pub fn reason(&self) -> String {
        let title = self.title();
        match self.why() {
            Some(why) => format!("{title}: {why}"),
            None => title,
        }
    }

    /// The reason if there is one, what acts now, what waits, and where the file is.
    pub fn text(&self, home: Option<&Path>) -> String {
        let path = crate::paths::shown(&self.path, home);
        if self.fault == Fault::ReadOnly {
            return tr!(
                "Language, appearance and library are changed in the file itself: {}",
                path
            );
        }
        let more = match self.fault {
            Fault::Mistake { more, .. } if more > 0 => Some(tr!(
                "More mistakes: {}. “wallarium config check” shows them all.",
                more
            )),
            _ => None,
        };
        let acting = self.acting.map(|acting| match acting {
            Acting::Earlier => tr!("The earlier settings stay in force."),
            Acting::BeforeRestart => {
                tr!("The wallpapers from before the service restarted stay.")
            }
        });
        let waits = self.window_waits.then(|| {
            tr!("Until it is corrected, language, appearance and library cannot be changed in the window.")
        });
        let place = tr!("File: {}", path);
        [self.why(), more.as_deref(), acting, waits, Some(&place)]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The words of `wallarium config check`. Names come from the file and may be of
/// any length, a pasted line for one; the strip stays above the page, so they are
/// shortened.
fn sentence(problem: &Problem) -> String {
    let mut problem = problem.clone();
    if let Some(key) = &mut problem.key {
        *key = short(key);
    }
    match &mut problem.kind {
        ProblemKind::DuplicateSection { section: name }
        | ProblemKind::DoubleBrackets { section: name }
        | ProblemKind::UnknownWallpaperKey {
            properties: name, ..
        } => *name = short(name),
        _ => {}
    }
    words::sentence(&problem, words::Say(language()))
}

/// The beginning and the end of a long name.
fn short(name: &str) -> String {
    const LONGEST: usize = 80;
    let count = name.chars().count();
    if count <= LONGEST {
        return name.to_owned();
    }
    let half = LONGEST / 2;
    let start: String = name.chars().take(half).collect();
    let end: String = name.chars().skip(count - half + 1).collect();
    format!("{start}…{end}")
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
        Trouble::Mistake {
            more: problems.len() - 1,
            library: None,
            first: problems.into_iter().next().expect("a mistake"),
        }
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
    const WAITS: &str =
        "Until it is corrected, language, appearance and library cannot be changed in the window.";
    const STAYS: &str = "The earlier settings stay in force.";

    #[test]
    fn a_mistake_is_said_with_its_line_and_the_words_of_config_check() {
        let service = config(earlier(EarlierTextCause::Mistakes));
        let title = "There is a mistake in the settings file: line 2";
        let own = own_mistake(TEXT);
        let Trouble::Mistake { first: problem, .. } = &own else {
            unreachable!()
        };
        let why = words::sentence(problem, words::Say(language()));
        assert!(why.contains("fps"), "{why}");
        assert_eq!(
            said(Some(&service), Some(&own)),
            lines(title, &[&why, STAYS, WAITS, FILE])
        );
        // The window has not read this text yet, or has read another one.
        assert_eq!(said(Some(&service), None), lines(title, &[STAYS, FILE]));
        let other = own_mistake(b"[monitor.any]\nfps = 0\n");
        assert_eq!(
            said(Some(&service), Some(&other)),
            lines(title, &[STAYS, WAITS, FILE])
        );
        // The others are counted.
        let mut several = service.clone();
        several.problems.extend(service.problems.clone());
        several.problems.extend(service.problems.clone());
        let more = "More mistakes: 2. “wallarium config check” shows them all.";
        assert_eq!(
            said(Some(&several), None),
            lines(title, &[more, STAYS, FILE])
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
            lines(
                title,
                &["in the language of the window", STAYS, WAITS, FILE]
            )
        );
    }

    #[test]
    fn a_name_of_any_length_leaves_room_for_the_page() {
        let long = "я".repeat(1500);
        for text in [
            format!("[monitor.any]\n\"{long}\" = 1\n"),
            format!("[wallpaper.\"{long}\"]\nzzzzzz = 1\n"),
            format!("[wallpaper.\"{long}\"]\n[wallpaper.\"{long}\"]\n"),
            format!("[[wallpaper.\"{long}\"]]\n"),
        ] {
            let (_, said) = said(None, Some(&own_mistake(text.as_bytes()))).expect("a trouble");
            assert!(said.chars().count() < 900, "{said}");
        }
        assert_eq!(short("monitor.any.fsp"), "monitor.any.fsp");
        let cut = short(&format!("start{long}end"));
        assert_eq!(cut.chars().count(), 80);
        assert!(cut.starts_with("start") && cut.ends_with("end"));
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
        let two = own_mistake(b"[monitor.any]\nfsp = 30\nfsq = 30\n");
        let (_, text) = said(None, Some(&two)).expect("a trouble");
        assert!(text.contains("More mistakes: 1."), "{text}");
        let (title, text) = said(None, Some(&own_mistake(TEXT))).expect("a trouble");
        assert_eq!(title, "There is a mistake in the settings file: line 2");
        assert!(text.contains(WAITS), "{text}");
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
