//! What went wrong inside a page while the browser itself is well. It is told and never
//! ends the wallpaper.
use std::fmt;

/// Bytes of the text of one problem, so that its status record fits `PIPE_BUF`.
pub(crate) const MAX_TEXT: usize = 512;

/// What kind of trouble a page has. A kind comes from an event, never from the words of
/// the browser.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CefPageProblemKind {
    /// The page left an exception or a rejected error of the language uncaught, be it in
    /// a function it gave to the engine. Not a rejected `TypeError` once the page has
    /// called on the network: a refused `fetch()` or `import()` ends in one.
    Exception,
    /// The page asked for something from the network, which is closed.
    Network,
    /// The page asked for something else its policy refuses, as a worker.
    Policy,
    /// The browser cannot play a sound or a video of the page.
    Media,
    /// A file the page asked for is not in the project or cannot be read.
    MissingFile,
    /// The file is in the project, but the engine does not serve files of its type.
    UnknownFile,
    /// The sending of a file stopped before its end, or the request for it was too long.
    CutFile,
    /// An error line of the page's console.
    Console,
    /// How many problems of the last document were neither told nor known before.
    Omitted,
}

impl CefPageProblemKind {
    pub(crate) const ALL: [Self; 9] = [
        Self::Exception,
        Self::Network,
        Self::Policy,
        Self::Media,
        Self::MissingFile,
        Self::UnknownFile,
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
    /// What the kind says without any words of the page.
    fn name(self) -> &'static str {
        match self {
            Self::Exception => "uncaught exception",
            Self::Network => "call on the network",
            Self::Policy => "refused by the policy of the page",
            Self::Media => "the browser cannot play",
            Self::MissingFile => "the page asks for a file that is not there or cannot be read",
            Self::UnknownFile => "the page asks for a file of an unknown type",
            Self::CutFile => "a file did not reach the page",
            Self::Console => "page",
            Self::Omitted => "problems of the page not told",
        }
    }
}

/// One problem of a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CefPageProblem {
    kind: CefPageProblemKind,
    text: String,
}

impl CefPageProblem {
    /// A problem with its text in one line of a bounded length. A page may throw an error
    /// without a word: then the kind speaks for itself.
    pub(crate) fn new(kind: CefPageProblemKind, text: &str) -> Self {
        let text = match one_line(text, MAX_TEXT) {
            text if text.is_empty() => kind.name().to_owned(),
            text => text,
        };
        Self { kind, text }
    }
    /// What it is.
    #[must_use]
    pub const fn kind(&self) -> CefPageProblemKind {
        self.kind
    }
    /// Where and what, never empty, in one line without control characters. Any address
    /// outside the project is cut to its origin: the rest may hold a key or a city.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }
    /// The line for the journal; `None` when a [`CefPageProblemKind::Console`] problem
    /// says the same.
    pub fn journal(&self) -> Option<impl fmt::Display + '_> {
        (!self.kind.is_in_console())
            .then(|| fmt::from_fn(|f| write!(f, "{}: {}", self.kind.name(), self.text)))
    }
}

/// `text` in one line of at most `budget` bytes.
pub(crate) fn one_line(text: &str, budget: usize) -> String {
    let mut result = String::new();
    let blank = |character: char| character.is_control() || character.is_whitespace();
    for character in text.trim_matches(blank).chars() {
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        if result.len() + character.len_utf8() > budget {
            break;
        }
        result.push(character);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_keep_their_numbers_and_the_console_is_not_repeated() {
        for (index, kind) in CefPageProblemKind::ALL.into_iter().enumerate() {
            assert_eq!(kind.code(), index as u64 + 1);
            assert_eq!(CefPageProblemKind::from_code(kind.code()), Some(kind));
            let journal = CefPageProblem::new(kind, "a.js")
                .journal()
                .map(|line| line.to_string());
            assert_eq!(journal.is_none(), kind.is_in_console());
            assert!(journal.is_none_or(|line| line.ends_with(": a.js")));
        }
        assert_eq!(CefPageProblemKind::from_code(0), None);
        assert_eq!(CefPageProblemKind::from_code(10), None);
    }

    #[test]
    fn a_problem_without_words_is_named_by_its_kind() {
        for kind in CefPageProblemKind::ALL {
            for text in ["", " \n", "\u{1b}\u{0}"] {
                assert_eq!(CefPageProblem::new(kind, text).text(), kind.name());
            }
            assert!(!kind.name().is_empty() && kind.name().len() <= MAX_TEXT);
        }
        let long = CefPageProblem::new(CefPageProblemKind::Console, &"ю".repeat(MAX_TEXT));
        assert_eq!(long.text().len(), MAX_TEXT);
    }
}
