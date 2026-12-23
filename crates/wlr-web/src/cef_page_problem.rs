//! What went wrong inside a page while the browser itself is well. It is told and never
//! ends the wallpaper.
use std::fmt;

/// What kind of trouble a page has. A kind comes from an event, never from the words of
/// the browser.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CefPageProblemKind {
    /// The page left an exception or a rejected error of the language uncaught, be it in
    /// a function it gave to the engine.
    Exception,
    /// The page asked for something from the network, which is closed.
    Network,
    /// The page asked for something else its policy refuses, as a worker.
    Policy,
    /// The browser cannot play a sound or a video of the page.
    Media,
    /// A file the page asked for is not in the project or cannot be read.
    MissingFile,
    /// The sending of a file stopped before its end.
    CutFile,
    /// An error line of the page's console.
    Console,
    /// How many more problems of the last document were not told one by one.
    Omitted,
}

impl CefPageProblemKind {
    pub(crate) const ALL: [Self; 8] = [
        Self::Exception,
        Self::Network,
        Self::Policy,
        Self::Media,
        Self::MissingFile,
        Self::CutFile,
        Self::Console,
        Self::Omitted,
    ];
    pub(crate) fn code(self) -> u64 {
        self as u64 + 1
    }
    pub(crate) fn from_code(code: u64) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.code() == code)
    }
    /// The browser writes these to the console of the page by itself, with more words.
    pub(crate) fn is_in_console(self) -> bool {
        matches!(self, Self::Exception | Self::Network | Self::Policy)
    }
}

/// One problem of a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CefPageProblem {
    /// What it is.
    pub kind: CefPageProblemKind,
    /// Where and what, in one line without control characters. An address outside the
    /// project is cut to its origin, and in the words of the console it loses what
    /// follows a `?`.
    pub text: String,
}

impl CefPageProblem {
    /// The line for the journal; `None` when a [`CefPageProblemKind::Console`] problem
    /// says the same.
    pub fn journal(&self) -> Option<impl fmt::Display + '_> {
        use CefPageProblemKind as Kind;
        let what = match self.kind {
            kind if kind.is_in_console() => return None,
            Kind::Media => "the browser cannot play",
            Kind::MissingFile => "the page asks for a file that is not there",
            Kind::CutFile => "a file did not reach the page",
            Kind::Omitted => "problems of the page not told",
            _ => "page",
        };
        Some(fmt::from_fn(move |f| write!(f, "{what}: {}", self.text)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_keep_their_numbers_and_the_console_is_not_repeated() {
        for (index, kind) in CefPageProblemKind::ALL.into_iter().enumerate() {
            assert_eq!(kind.code(), index as u64 + 1);
            assert_eq!(CefPageProblemKind::from_code(kind.code()), Some(kind));
            let text = "a.js".to_owned();
            let journal = CefPageProblem { kind, text }
                .journal()
                .map(|line| line.to_string());
            assert_eq!(journal.is_none(), kind.is_in_console());
            assert!(journal.is_none_or(|line| line.ends_with(": a.js")));
        }
        assert_eq!(CefPageProblemKind::from_code(0), None);
        assert_eq!(CefPageProblemKind::from_code(9), None);
    }
}
