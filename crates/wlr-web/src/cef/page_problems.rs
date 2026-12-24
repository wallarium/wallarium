//! The problems of the pages of one browser on their way to the host: which are told,
//! which only counted. A broken page may fail in every frame, or load itself for ever.
use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::assets::{ProjectFiles, known_extension};
use crate::cef_page_problem::{
    CefPagePlace, CefPageProblem, CefPageProblemKind as Kind, MAX_TEXT, one_line,
};
use crate::cef_rate::FixedWindow;

const MAX_MESSAGE: usize = 300;
/// Different problems of one document; the first of each kind is told beyond them.
const PER_DOCUMENT: usize = 8;
/// A page that loads itself again and again has a new document each time.
const PER_MINUTE: u64 = 8;
const MAX_REFUSED: usize = 64;
/// Problems remembered as told, so that no document tells them again.
const MAX_TOLD: usize = 256;
/// What may stand right after an address and is no part of it.
const CLOSING: [char; 9] = ['\'', '"', '`', ')', '>', ']', ',', '.', ';'];

/// Said once, before the first problem without its words.
const WHY_NO_WORDS: &str = "it was given a text entered in its settings or the track being played, \
     and could repeat it; WLR_WEB_TRACE=1 keeps the words, private ones too";

/// A problem as its source saw it.
pub(super) struct Seen<'a> {
    pub kind: Kind,
    pub message: &'a str,
    /// The address of the script or file, empty when unknown.
    pub url: &'a str,
    /// The line in it, 0 when unknown.
    pub line: i32,
}

#[derive(Debug)]
pub(super) struct PageProblems {
    /// `http://127.0.0.1:<port>` of the project.
    origin: String,
    files: ProjectFiles,
    words: Words,
    /// The last problems told, of all documents.
    told: VecDeque<(Kind, String)>,
    document: Document,
    minutes: [FixedWindow; Kind::ALL.len()],
    waiting: VecDeque<CefPageProblem>,
}

/// Whether the words of the pages are told. Once a page was given something of the person,
/// they are not until the browser is replaced: the page may remember what it got, and hand
/// it to another view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Words {
    Told,
    /// A trace tells them whatever the page was given.
    Traced,
    Stopped {
        /// The reader knows why there are none.
        explained: bool,
    },
}

/// Where a problem is.
#[derive(Debug, PartialEq, Eq)]
enum Place {
    /// The path the page gives for a file of its own origin. A page may name its scripts
    /// as it likes, so only the server knows whether there is such a file.
    Own(String),
    /// An address outside the project, cut to its origin.
    Foreign(String),
    /// `blob:`, `data:`, a word of the policy or nothing at all.
    Nowhere(String),
}

impl Place {
    fn text(&self) -> &str {
        let (Self::Own(text) | Self::Foreign(text) | Self::Nowhere(text)) = self;
        text
    }
}

/// What is known of the document shown now.
#[derive(Debug, Default)]
struct Document {
    /// The kinds of its problems told.
    told: Vec<Kind>,
    omitted: u64,
    /// Paths of the files the server did not give to it.
    refused: HashSet<String>,
    /// It has called on the network, which is closed.
    called_network: bool,
}

impl PageProblems {
    /// `page` is the address of the project's entry.
    pub(super) fn new(page: &str, files: ProjectFiles, trace: bool) -> Self {
        let path = page
            .match_indices('/')
            .nth(2)
            .map_or(page.len(), |(at, _)| at);
        Self {
            origin: page[..path].to_owned(),
            files,
            words: if trace { Words::Traced } else { Words::Told },
            told: VecDeque::new(),
            document: Document::default(),
            minutes: std::array::from_fn(|_| FixedWindow::new(PER_MINUTE, Duration::from_secs(60))),
            waiting: VecDeque::new(),
        }
    }

    /// From now on nothing a page says is told: it is about to get a personal value.
    pub(super) fn stop_words(&mut self) {
        if self.words == Words::Told {
            self.words = Words::Stopped { explained: false };
        }
    }

    /// Whether a page may get a personal value.
    pub(super) fn words_stopped(&self) -> bool {
        self.words != Words::Told
    }

    fn without_words(&self) -> bool {
        matches!(self.words, Words::Stopped { .. })
    }

    /// Another document took the place of the last one.
    pub(super) fn new_document(&mut self, now: Instant) {
        let omitted = std::mem::take(&mut self.document).omitted;
        if omitted > 0 {
            self.tell(
                Kind::Omitted,
                omitted.to_string(),
                Place::Nowhere(String::new()),
                now,
            );
        }
    }

    /// The server did not give the file at `path`, for the reason in `kind`.
    pub(super) fn file(&mut self, kind: Kind, path: &str, now: Instant) {
        // The browser asks for this one by itself.
        if path == "/favicon.ico" {
            return;
        }
        if self.document.refused.len() < MAX_REFUSED {
            self.document.refused.insert(path.to_owned());
        }
        let known = if !self.without_words() || self.files.name(path).is_some() {
            path.to_owned()
        } else {
            // The page has made the name, but the extension is one of ours.
            known_extension(path).map_or_else(String::new, |extension| format!(".{extension}"))
        };
        self.tell(
            kind,
            one_line(&known, MAX_MESSAGE),
            Place::Own(path.to_owned()),
            now,
        );
    }

    pub(super) fn seen(&mut self, seen: &Seen<'_>, now: Instant) {
        let place = self.place(seen.url);
        // For the browser an unknown codec, a missing file and a refused address are one
        // error; the server has told of the second and the policy of the third.
        if seen.kind == Kind::Media
            && match &place {
                Place::Own(path) => self.document.refused.contains(path),
                Place::Foreign(_) => true,
                Place::Nowhere(_) => false,
            }
        {
            return;
        }
        let (message, named): (Cow<'_, str>, _) = if self.without_words() {
            let message = match seen.kind {
                Kind::Console => "an error, its words are left out",
                // The directive of the policy.
                Kind::Network | Kind::Policy => seen.message,
                _ => "",
            };
            let named = match &place {
                Place::Own(path) if self.files.name(path).is_some() => path,
                _ => "",
            };
            (message.into(), named)
        } else {
            (self.cut_addresses(seen.message).into(), place.text())
        };
        let mut text = one_line(&message, MAX_MESSAGE);
        if !named.is_empty() {
            let place = one_line(named, MAX_TEXT - MAX_MESSAGE - 16);
            text = match (text.is_empty(), seen.line) {
                (true, _) => place,
                (false, 1..) => format!("{text} ({place}:{})", seen.line),
                (false, _) => format!("{text} ({place})"),
            };
        }
        self.tell(seen.kind, text, place, now);
    }

    /// The page left a rejected `TypeError` uncaught. A refused request ends in one, and
    /// nothing in it tells so for certain; it is no exception once the page has called on
    /// the network. The console has its words in any case.
    pub(super) fn rejected_type_error(&mut self, message: &str, now: Instant) {
        if !self.document.called_network {
            let seen = Seen {
                kind: Kind::Exception,
                message,
                url: "",
                line: 0,
            };
            self.seen(&seen, now);
        }
    }

    /// The page's policy refused `address` by `directive`.
    pub(super) fn blocked(&mut self, directive: &str, address: &str, now: Instant) {
        let network = ["http://", "https://", "ws://", "wss://"]
            .iter()
            .any(|scheme| address.starts_with(scheme))
            && !self.is_own(address);
        self.document.called_network |= network;
        let seen = Seen {
            kind: if network { Kind::Network } else { Kind::Policy },
            message: directive,
            url: address,
            line: 0,
        };
        self.seen(&seen, now);
    }

    fn is_own(&self, url: &str) -> bool {
        url.strip_prefix(self.origin.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    fn place(&self, url: &str) -> Place {
        if self.is_own(url) {
            let path = &url[self.origin.len()..];
            let path = path.split(['?', '#']).next().unwrap_or(path);
            return Place::Own(path.to_owned());
        }
        match url.split_once("://") {
            Some((scheme, rest)) if !scheme.contains(':') => Place::Foreign(origin(scheme, rest)),
            _ => Place::Nowhere(url.split(':').next().unwrap_or(url).to_owned()),
        }
    }

    /// `text` with every address in it cut: one of the project at its `?`, any other to
    /// its origin, and data to its scheme. A key, a password or a city may be anywhere in
    /// the rest.
    fn cut_addresses(&self, text: &str) -> String {
        let text = cut_data(text);
        let mut result = String::new();
        let mut rest = text.as_ref();
        while let Some(at) = rest.find("://") {
            let start = rest[..at]
                .rfind(|character: char| {
                    !character.is_ascii_alphanumeric() && !"+-".contains(character)
                })
                .map_or(0, |before| {
                    before + rest[before..].chars().next().map_or(1, char::len_utf8)
                });
            // A quote may stand in an address as well as after it.
            let end = rest[at..]
                .find(char::is_whitespace)
                .map_or(rest.len(), |length| at + length);
            let address = rest[start..end].trim_end_matches(CLOSING);
            result.push_str(&rest[..start]);
            if self.is_own(address) {
                result.push_str(address.split(['?', '#']).next().unwrap_or_default());
            } else {
                result.push_str(&origin(
                    &rest[start..at],
                    address.get(at + 3 - start..).unwrap_or_default(),
                ));
            }
            result.push_str(&rest[start + address.len()..end]);
            rest = &rest[end..];
        }
        result + rest
    }

    fn tell(&mut self, kind: Kind, text: String, place: Place, now: Instant) {
        let said = (kind, text);
        if self.told.contains(&said) {
            return;
        }
        // The number of problems left out holds no words.
        let without_words = self.without_words() && kind != Kind::Omitted;
        let document = &mut self.document;
        let first = !document.told.contains(&kind);
        // What the console says too does not take the lines of the journal.
        let same = |told: &&Kind| told.is_in_console() == kind.is_in_console();
        let room = document.told.iter().filter(same).count() < PER_DOCUMENT;
        if !(first || room)
            || self.minutes[kind.code() as usize - 1]
                .charge(now, 1)
                .is_err()
        {
            document.omitted += u64::from(without_words || !kind.is_in_console());
            return;
        }
        document.told.push(kind);
        if self.told.len() == MAX_TOLD {
            self.told.pop_front();
        }
        let place = match &place {
            Place::Own(path) => (self.files.name(path)).and_then(|name| CefPagePlace::file(&name)),
            // A page may have made the host of what it was given.
            Place::Foreign(_) if without_words => None,
            Place::Foreign(origin) => CefPagePlace::origin(origin),
            Place::Nowhere(_) => None,
        };
        let mut problem = CefPageProblem::new(kind, &said.1, place);
        if without_words {
            problem = problem.without_words();
            if let Words::Stopped { explained } = &mut self.words
                && !std::mem::replace(explained, true)
            {
                let why = CefPageProblem::new(Kind::WordsStopped, WHY_NO_WORDS, None);
                self.waiting.push_back(why);
            }
        }
        self.waiting.push_back(problem);
        self.told.push_back(said);
    }

    /// The next problem for the host.
    pub(super) fn next(&self) -> Option<&CefPageProblem> {
        self.waiting.front()
    }
    pub(super) fn sent(&mut self) {
        self.waiting.pop_front();
    }
}

/// `text` with only the scheme left of every `data:` address: the rest is the data itself.
fn cut_data(text: &str) -> Cow<'_, str> {
    const SCHEME: &str = "data:";
    let mut result = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(SCHEME) {
        let start = at + SCHEME.len();
        let end = rest[start..]
            .find(char::is_whitespace)
            .map_or(rest.len(), |length| start + length);
        let data = rest[start..end].trim_end_matches(CLOSING);
        // Its type and a comma stand before the data; anything else is a word.
        let is_address = !rest[..at].ends_with(char::is_alphanumeric)
            && data.split_once(',').is_some_and(|(kind, _)| {
                kind.is_empty() || kind.starts_with(';') || kind.contains('/')
            });
        result.push_str(&rest[..start]);
        rest = &rest[if is_address {
            start + data.len()
        } else {
            start
        }..];
    }
    if result.is_empty() {
        text.into()
    } else {
        (result + rest).into()
    }
}

/// The scheme, host and port of an address, without a name and a password. Of an address
/// that has no such host only the scheme is left.
fn origin(scheme: &str, rest: &str) -> String {
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or(rest);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) if !port.ends_with(']') => (name, port),
        _ => (host, ""),
    };
    let known = !name.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && (name.starts_with('[') || !name.contains([':', '%', '\'', '"']));
    if known {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}:")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "http://127.0.0.1:4000/index.html";

    /// Of a project whose files are those of this crate.
    fn traced(trace: bool) -> PageProblems {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        PageProblems::new(PAGE, ProjectFiles::open(root).unwrap(), trace)
    }
    fn problems() -> PageProblems {
        traced(false)
    }

    fn told(problems: &mut PageProblems) -> Vec<(Kind, String)> {
        let mut told = Vec::new();
        while let Some(problem) = problems.next() {
            told.push((problem.kind(), problem.text().to_owned()));
            problems.sent();
        }
        told
    }
    fn places(problems: &mut PageProblems) -> Vec<(Kind, Option<CefPagePlace>)> {
        let mut told = Vec::new();
        while let Some(problem) = problems.next() {
            told.push((problem.kind(), problem.place().cloned()));
            problems.sent();
        }
        told
    }
    fn console(problems: &mut PageProblems, message: &str, now: Instant) {
        problems.seen(
            &Seen {
                kind: Kind::Console,
                message,
                url: "http://127.0.0.1:4000/main.js?v=2",
                line: 7,
            },
            now,
        );
    }

    #[test]
    fn a_page_that_fails_in_every_frame_is_told_eight_times_and_counted() {
        let mut problems = problems();
        let now = Instant::now();
        for frame in 0..600 {
            console(&mut problems, &format!("frame {frame}"), now);
        }
        for _ in 0..600 {
            console(&mut problems, "frame 1", now);
        }
        let lines = told(&mut problems);
        assert_eq!(lines.len(), 8);
        assert_eq!(lines[0], (Kind::Console, "frame 0 (/main.js:7)".into()));
        // Another kind is told although the document has used its lines.
        problems.file(Kind::MissingFile, "/a.png", now);
        assert_eq!(told(&mut problems).len(), 1);
        problems.new_document(now);
        assert_eq!(told(&mut problems), [(Kind::Omitted, 592.to_string())]);
        problems.new_document(now);
        assert!(told(&mut problems).is_empty(), "nothing was left out");
    }

    #[test]
    fn every_place_a_page_calls_on_the_network_is_told_once() {
        let mut problems = problems();
        let now = Instant::now();
        for host in ["a", "b", "a", "b"] {
            problems.blocked("connect-src", &format!("https://{host}.example/x"), now);
        }
        for frame in 0..8 {
            console(&mut problems, &format!("frame {frame}"), now);
        }
        let told = told(&mut problems);
        let count = |kind| told.iter().filter(|problem| problem.0 == kind).count();
        assert_eq!((count(Kind::Network), count(Kind::Console)), (2, 8));
    }

    #[test]
    fn a_page_that_loads_itself_again_is_told_once() {
        let mut problems = problems();
        let start = Instant::now();
        let mut lines = Vec::new();
        for second in 0..600 {
            let now = start + Duration::from_secs(second);
            problems.new_document(now);
            console(&mut problems, "broken", now);
            problems.file(Kind::MissingFile, "/a.png", now);
            lines.append(&mut told(&mut problems));
        }
        assert_eq!(lines.len(), 2, "{lines:?}");
        problems.new_document(start + Duration::from_secs(601));
        console(&mut problems, "later", start + Duration::from_secs(601));
        assert_eq!(told(&mut problems).len(), 1);
    }

    #[test]
    fn a_page_with_other_words_in_every_document_is_told_eight_times_a_minute() {
        let mut problems = problems();
        let start = Instant::now();
        let mut lines = Vec::new();
        for second in 0..60 {
            let now = start + Duration::from_secs(second);
            problems.new_document(now);
            console(&mut problems, &format!("broken at {second}"), now);
            lines.append(&mut told(&mut problems));
        }
        let count = |kind| lines.iter().filter(|line| line.0 == kind).count();
        assert_eq!((count(Kind::Console), count(Kind::Omitted)), (8, 1));
        for number in 0..2 * MAX_TOLD as u64 {
            console(
                &mut problems,
                &format!("new {number}"),
                start + Duration::from_secs(60 * number + 61),
            );
            problems.new_document(start + Duration::from_secs(60 * number + 61));
        }
        assert_eq!(problems.told.len(), MAX_TOLD);
    }

    #[test]
    fn a_rejected_type_error_is_an_exception_until_the_page_calls_on_the_network() {
        let mut problems = problems();
        let now = Instant::now();
        let thrown = Seen {
            kind: Kind::Exception,
            message: "thrown",
            url: "",
            line: 0,
        };
        problems.blocked("worker-src", "blob", now);
        problems.rejected_type_error("x is undefined", now);
        problems.blocked("connect-src", "https://a.example/x", now);
        told(&mut problems);
        problems.rejected_type_error("Failed to fetch", now);
        assert!(told(&mut problems).is_empty());
        problems.seen(&thrown, now);
        assert_eq!(told(&mut problems), [(Kind::Exception, "thrown".into())]);
        problems.new_document(now);
        problems.rejected_type_error("y is undefined", now);
        problems.rejected_type_error("", now);
        assert_eq!(
            told(&mut problems),
            [
                (Kind::Exception, "y is undefined".into()),
                (Kind::Exception, "uncaught exception".into())
            ]
        );
    }

    #[test]
    fn an_address_outside_the_project_loses_its_path_and_parameters() {
        let mut problems = problems();
        let now = Instant::now();
        for address in [
            "https://api.example.org/weather?key=SECRET&city=X",
            "wss://live.example.org/feed",
            "wss://bob:PASSW@live.example.org:8443/feed",
        ] {
            problems.blocked("connect-src", address, now);
            problems.new_document(now);
        }
        for address in ["http://127.0.0.1:4000/w.js", "data", "blob:http://a/b"] {
            problems.blocked("worker-src", address, now);
            problems.new_document(now);
        }
        assert_eq!(
            told(&mut problems),
            [
                (
                    Kind::Network,
                    "connect-src (https://api.example.org)".into()
                ),
                (Kind::Network, "connect-src (wss://live.example.org)".into()),
                (
                    Kind::Network,
                    "connect-src (wss://live.example.org:8443)".into()
                ),
                (Kind::Policy, "worker-src (/w.js)".into()),
                (Kind::Policy, "worker-src (data)".into()),
                (Kind::Policy, "worker-src (blob)".into()),
            ]
        );
        problems.blocked("img-src", "http://127.0.0.1:40001/x", now);
        assert_eq!(told(&mut problems)[0].0, Kind::Network, "another port");
    }

    #[test]
    fn the_words_of_the_console_keep_only_the_origin_of_an_address() {
        let problems = problems();
        for (text, expected) in [
            (
                "Connecting to 'https://a.example/v1/forecast/KEY/37.8,-122.4?city=2' violates",
                "Connecting to 'https://a.example' violates",
            ),
            (
                "ws://b.example/x?1 and https://c.example:81/?2, [http://[::1]:5/KEY]",
                "ws://b.example and https://c.example:81, [http://[::1]:5]",
            ),
            (
                "to 'wss://bob:PASSW@d.example/live'",
                "to 'wss://d.example'",
            ),
            ("wss://bob:PA/SSW@d.example", "wss:"),
            ("wss://bob:PA'SSW@d.example/it's/KEY.", "wss://d.example."),
            (
                "no host https:///KEY or https://?KEY",
                "no host https: or https:",
            ),
            (
                "at f (http://127.0.0.1:4000/a.js:3:4) http://127.0.0.1:4000/b?KEY",
                "at f (http://127.0.0.1:4000/a.js:3:4) http://127.0.0.1:4000/b",
            ),
            ("http://127.0.0.1:40001/KEY", "http://127.0.0.1:40001"),
            ("blob:https://e.example/KEY", "blob:https://e.example"),
            ("адрес—https://e.example/KEY", "адрес—https://e.example"),
            (
                "font 'data:font/woff;base64,AAAA...ZZ=' violates",
                "font 'data:' violates",
            ),
            ("data:,x and data:;base64,eA==", "data: and data:"),
            (
                "{data:5} data: a,b metadata:a/b,c",
                "{data:5} data: a,b metadata:a/b,c",
            ),
            ("what? no address ://", "what? no address :"),
            ("", ""),
        ] {
            assert_eq!(problems.cut_addresses(text), expected);
        }
    }

    #[test]
    fn a_missing_video_is_a_missing_file_and_not_an_unknown_format() {
        let mut problems = problems();
        let now = Instant::now();
        let media = |url| Seen {
            kind: Kind::Media,
            message: "",
            url,
            line: 0,
        };
        problems.file(Kind::MissingFile, "/lost.webm", now);
        problems.seen(&media("http://127.0.0.1:4000/lost.webm?1"), now);
        problems.seen(&media("http://127.0.0.1:4000/film.mp4"), now);
        problems.file(Kind::MissingFile, "/favicon.ico", now);
        assert_eq!(
            told(&mut problems),
            [
                (Kind::MissingFile, "/lost.webm".into()),
                (Kind::Media, "/film.mp4".into())
            ]
        );
    }

    #[test]
    fn a_place_is_a_file_of_the_project_or_a_foreign_origin() {
        let mut problems = problems();
        let now = Instant::now();
        let file = |name: &str| Some(CefPagePlace::File(name.into()));
        for (kind, url, place) in [
            (
                Kind::Exception,
                "http://127.0.0.1:4000/src/lib.rs?KEY",
                file("src/lib.rs"),
            ),
            // A page may call its script anything by a `sourceURL`.
            (Kind::Exception, "http://127.0.0.1:4000/KEY", None),
            (Kind::Exception, "KEY", None),
            (Kind::Exception, "webpack-internal:///./KEY.js", None),
            (
                Kind::Media,
                "http://127.0.0.1:4000/Cargo.toml",
                file("Cargo.toml"),
            ),
            (Kind::Media, "blob:http://127.0.0.1:4000/KEY", None),
        ] {
            let seen = Seen {
                kind,
                message: url,
                url,
                line: 0,
            };
            problems.seen(&seen, now);
            assert_eq!(places(&mut problems), [(kind, place)], "{url}");
        }
        problems.blocked("img-src", "https://bob:KEY@a.example:81/KEY?KEY", now);
        problems.blocked("img-src", "https:///KEY", now);
        assert_eq!(
            places(&mut problems),
            [
                (
                    Kind::Network,
                    Some(CefPagePlace::Origin("https://a.example:81".into()))
                ),
                (Kind::Network, None)
            ]
        );
    }

    #[test]
    fn a_video_at_a_refused_address_is_the_closed_network_and_no_unknown_format() {
        let mut problems = problems();
        let now = Instant::now();
        problems.blocked("media-src", "https://a.example/film.mp4", now);
        let film = Seen {
            kind: Kind::Media,
            message: "",
            url: "https://a.example/film.mp4",
            line: 0,
        };
        problems.seen(&film, now);
        assert_eq!(
            told(&mut problems),
            [(Kind::Network, "media-src (https://a.example)".into())]
        );
    }

    #[test]
    fn every_problem_fits_its_record_in_one_line() {
        let mut problems = problems();
        let long = "ю\n\u{1b}".repeat(500);
        let url = format!("http://127.0.0.1:4000/{long}");
        let seen = Seen {
            kind: Kind::Console,
            message: &long,
            url: &url,
            line: i32::MAX,
        };
        problems.seen(&seen, Instant::now());
        problems.file(Kind::MissingFile, &long, Instant::now());
        for (_, text) in told(&mut problems) {
            assert!(!text.is_empty() && text.len() <= MAX_TEXT, "{}", text.len());
            assert!(!text.contains(char::is_control));
        }
    }

    #[test]
    fn a_page_that_was_given_something_personal_is_told_of_without_its_words() {
        let mut problems = problems();
        let now = Instant::now();
        console(&mut problems, "before", now);
        assert!(!problems.words_stopped());
        problems.stop_words();
        assert!(problems.words_stopped());
        assert_eq!(
            told(&mut problems),
            [(Kind::Console, "before (/main.js:7)".into())]
        );
        let at = |kind, url, line| Seen {
            kind,
            message: "PROPKEY",
            url,
            line,
        };
        for url in [
            "http://127.0.0.1:4000/src/lib.rs?PROPKEY",
            "http://127.0.0.1:4000/PROPKEY.js",
            "http://127.0.0.1:4000/../PROPKEY",
            "PROPKEY",
            "https://PROPKEY.example/",
        ] {
            problems.seen(&at(Kind::Console, url, 7), now);
        }
        problems.seen(
            &at(Kind::Exception, "http://127.0.0.1:4000/src/assets.rs", 0),
            now,
        );
        problems.rejected_type_error("PROPKEY", now);
        problems.seen(
            &at(Kind::Media, "http://127.0.0.1:4000/PROPKEY.mp4", 0),
            now,
        );
        problems.file(Kind::MissingFile, "/home/user/My%20PROPKEY.PNG", now);
        problems.file(Kind::MissingFile, "/my.PROPKEY", now);
        problems.file(Kind::UnknownFile, "/Cargo.toml", now);
        problems.blocked("connect-src", "https://PROPKEY.example/PROPKEY", now);
        problems.blocked("worker-src", "http://127.0.0.1:4000/src/lib.rs", now);
        let mut lines = Vec::new();
        let mut places = Vec::new();
        while let Some(problem) = problems.next() {
            lines.push(problem.journal().unwrap().to_string());
            places.extend(problem.place().cloned());
            problems.sent();
        }
        let file = |name: &str| CefPagePlace::File(name.into());
        let named = ["src/lib.rs", "src/assets.rs", "Cargo.toml", "src/lib.rs"];
        assert_eq!(
            places,
            named.map(file),
            "no name the page has made, no host"
        );
        assert!(lines[0].contains("WLR_WEB_TRACE=1"), "{lines:?}");
        assert_eq!(
            lines[1..],
            [
                "page: an error, its words are left out (/src/lib.rs:7)",
                "page: an error, its words are left out",
                "uncaught exception: /src/assets.rs",
                "uncaught exception",
                "the browser cannot play",
                "the page asks for a file that is not there or cannot be read: .png",
                "the page asks for a file that is not there or cannot be read",
                "the page asks for a file of an unknown type: /Cargo.toml",
                "call on the network: connect-src",
                "refused by the policy of the page: worker-src (/src/lib.rs)",
            ]
        );
        // The page remembers what it got, so another document changes nothing.
        problems.new_document(now);
        console(&mut problems, "PROPKEY", now + Duration::from_secs(61));
        assert!(told(&mut problems).is_empty(), "known already");
    }

    #[test]
    fn a_trace_keeps_the_words_of_a_page_that_was_given_something_personal() {
        let mut problems = traced(true);
        assert!(problems.words_stopped(), "the page need not wait");
        problems.stop_words();
        console(&mut problems, "PROPKEY", Instant::now());
        assert_eq!(
            told(&mut problems),
            [(Kind::Console, "PROPKEY (/main.js:7)".into())]
        );
    }
}
