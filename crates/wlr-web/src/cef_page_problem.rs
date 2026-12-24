//! What went wrong inside a page while the browser itself is well. It is told and never
//! ends the wallpaper.
use std::fmt;

/// Bytes of the text of one problem, so that its status record fits `PIPE_BUF`.
pub(crate) const MAX_TEXT: usize = 512;
/// Bytes of the place of one problem: a longer name is not told, half of it is no name.
const MAX_PLACE: usize = 256;
/// Bytes of a problem in its status record: the place, a line feed and the text.
pub(crate) const MAX_RECORD: usize = MAX_PLACE + 1 + MAX_TEXT;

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
    /// From here on the words of the page are left out, and why.
    WordsStopped,
}

impl CefPageProblemKind {
    pub(crate) const ALL: [Self; 10] = [
        Self::Exception,
        Self::Network,
        Self::Policy,
        Self::Media,
        Self::MissingFile,
        Self::UnknownFile,
        Self::CutFile,
        Self::Console,
        Self::Omitted,
        Self::WordsStopped,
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
            Self::WordsStopped => "the words of the page are left out",
        }
    }
}

/// Where the trouble is. Unlike the text it holds no words of the page, so it may be
/// told outside the journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CefPagePlace {
    /// Name of a file that is in the project.
    File(String),
    /// Scheme, host and port outside the project.
    Origin(String),
}

impl CefPagePlace {
    /// The place written as `record`: a file after `/`, an origin with its scheme.
    fn parse(record: &str) -> Option<Self> {
        if record.len() > MAX_PLACE || record.contains(char::is_control) {
            return None;
        }
        match record.strip_prefix('/') {
            Some("") => None,
            Some(name) => Some(Self::File(name.to_owned())),
            None => {
                let (_, host) = record.split_once("://")?;
                (!host.is_empty()).then(|| Self::Origin(record.to_owned()))
            }
        }
    }
    /// The file `name` of the project.
    pub(crate) fn file(name: &str) -> Option<Self> {
        Self::parse(&format!("/{name}"))
    }
    /// The origin `address`, unless no host is left of it.
    pub(crate) fn origin(address: &str) -> Option<Self> {
        Self::parse(address).filter(|place| matches!(place, Self::Origin(_)))
    }
}

/// One problem of a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CefPageProblem {
    kind: CefPageProblemKind,
    text: String,
    place: Option<CefPagePlace>,
    without_words: bool,
}

impl CefPageProblem {
    /// A problem with its text in one line of a bounded length. A page may throw an error
    /// without a word: then the kind speaks for itself.
    pub(crate) fn new(kind: CefPageProblemKind, text: &str, place: Option<CefPagePlace>) -> Self {
        let text = match one_line(text, MAX_TEXT) {
            text if text.is_empty() => kind.name().to_owned(),
            text => text,
        };
        Self {
            kind,
            text,
            place,
            without_words: false,
        }
    }
    /// The same of a page that was given something of the person: `text` holds only the
    /// words of the engine and of the browser, and names of files of the project.
    pub(crate) fn without_words(self) -> Self {
        Self {
            without_words: true,
            ..self
        }
    }
    /// Whether the page's own words are left out of the text.
    pub(crate) const fn is_without_words(&self) -> bool {
        self.without_words
    }
    /// Whether the journal gets it. What the browser writes to the console with more words
    /// is told there, as long as there are words.
    pub(crate) fn is_in_journal(&self) -> bool {
        self.without_words || !self.kind.is_in_console()
    }
    /// What follows the header of its status record.
    pub(crate) fn record(&self) -> String {
        match &self.place {
            None => format!("\n{}", self.text),
            Some(CefPagePlace::File(name)) => format!("/{name}\n{}", self.text),
            Some(CefPagePlace::Origin(origin)) => format!("{origin}\n{}", self.text),
        }
    }
    /// The problem written as [`Self::record`].
    pub(crate) fn from_record(kind: CefPageProblemKind, record: &str) -> Self {
        let (place, text) = record.split_once('\n').unwrap_or(("", record));
        Self::new(kind, text, CefPagePlace::parse(place))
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
    /// The file of the project or the address it is about, when known.
    #[must_use]
    pub const fn place(&self) -> Option<&CefPagePlace> {
        self.place.as_ref()
    }
    /// The line for the journal; `None` when a [`CefPageProblemKind::Console`] problem
    /// says the same with more words.
    pub fn journal(&self) -> Option<impl fmt::Display + '_> {
        self.is_in_journal().then(|| {
            fmt::from_fn(|f| match self.kind.name() {
                name if name == self.text => f.write_str(name),
                name => write!(f, "{name}: {}", self.text),
            })
        })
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
            let journal = CefPageProblem::new(kind, "a.js", None)
                .journal()
                .map(|line| line.to_string());
            assert_eq!(journal.is_none(), kind.is_in_console());
            assert!(journal.is_none_or(|line| line.ends_with(": a.js")));
            let journal = |text| {
                let problem = CefPageProblem::new(kind, text, None).without_words();
                problem.journal().unwrap().to_string()
            };
            assert!(journal("a.js").ends_with(": a.js"));
            assert_eq!(journal(""), kind.name());
        }
        assert_eq!(CefPageProblemKind::from_code(0), None);
        assert_eq!(CefPageProblemKind::from_code(11), None);
    }

    #[test]
    fn a_problem_without_words_is_named_by_its_kind() {
        for kind in CefPageProblemKind::ALL {
            for text in ["", " \n", "\u{1b}\u{0}"] {
                assert_eq!(CefPageProblem::new(kind, text, None).text(), kind.name());
            }
            assert!(!kind.name().is_empty() && kind.name().len() <= MAX_TEXT);
        }
        let long = CefPageProblem::new(CefPageProblemKind::Console, &"ю".repeat(MAX_TEXT), None);
        assert_eq!(long.text().len(), MAX_TEXT);
    }

    #[test]
    fn a_place_is_a_whole_name_or_a_host_and_comes_back_from_its_record() {
        let name = "ю".repeat(MAX_PLACE / 2);
        for (place, expected) in [
            (
                CefPagePlace::file("js/a b.js"),
                Some(CefPagePlace::File("js/a b.js".into())),
            ),
            (
                CefPagePlace::origin("https://a.example:81"),
                Some(CefPagePlace::Origin("https://a.example:81".into())),
            ),
            (CefPagePlace::file(""), None),
            (CefPagePlace::file(&name), None),
            (CefPagePlace::file("a\nb"), None),
            (CefPagePlace::origin("https:"), None),
            (CefPagePlace::origin("https://"), None),
            (CefPagePlace::origin("eval"), None),
            (CefPagePlace::origin("/a.js"), None),
        ] {
            assert_eq!(place, expected);
            let problem = CefPageProblem::new(CefPageProblemKind::Media, "words", place);
            let record = problem.record();
            assert_eq!(
                CefPageProblem::from_record(CefPageProblemKind::Media, &record),
                problem
            );
        }
        let bare = CefPageProblem::from_record(CefPageProblemKind::Media, "https://a.example");
        assert_eq!(bare.place(), None, "a record without a place");
    }
}
