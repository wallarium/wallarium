//! The problems of the pages of one browser on their way to the host: which are told,
//! which only counted. A broken page may fail in every frame, or load itself for ever.
use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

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
    /// The last problems told, of all documents.
    told: VecDeque<(Kind, String)>,
    document: Document,
    minutes: [FixedWindow; Kind::ALL.len()],
    waiting: VecDeque<Told>,
}

/// A problem on its way to the host.
#[derive(Debug)]
struct Told {
    kind: Kind,
    text: String,
    place: Place,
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
    pub(super) fn new(page: &str) -> Self {
        let path = page
            .match_indices('/')
            .nth(2)
            .map_or(page.len(), |(at, _)| at);
        Self {
            origin: page[..path].to_owned(),
            told: VecDeque::new(),
            document: Document::default(),
            minutes: std::array::from_fn(|_| FixedWindow::new(PER_MINUTE, Duration::from_secs(60))),
            waiting: VecDeque::new(),
        }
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
        self.tell(
            kind,
            one_line(path, MAX_MESSAGE),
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
        let mut text = one_line(&self.cut_addresses(seen.message), MAX_MESSAGE);
        if !place.text().is_empty() {
            let place = one_line(place.text(), MAX_TEXT - MAX_MESSAGE - 16);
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
    /// its origin. A key, a password or a city may be anywhere in the rest.
    fn cut_addresses(&self, text: &str) -> String {
        const CLOSING: [char; 9] = ['\'', '"', '`', ')', '>', ']', ',', '.', ';'];
        let mut result = String::new();
        let mut rest = text;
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
            document.omitted += u64::from(!kind.is_in_console());
            return;
        }
        document.told.push(kind);
        if self.told.len() == MAX_TOLD {
            self.told.pop_front();
        }
        self.waiting.push_back(Told {
            kind,
            text: said.1.clone(),
            place,
        });
        self.told.push_back(said);
    }

    /// The next problem for the host. `file` gives the name of the project's file at a
    /// path, if there is one.
    pub(super) fn next(&self, file: impl Fn(&str) -> Option<String>) -> Option<CefPageProblem> {
        let Told { kind, text, place } = self.waiting.front()?;
        let place = match place {
            Place::Own(path) => file(path).and_then(|name| CefPagePlace::file(&name)),
            Place::Foreign(origin) => CefPagePlace::origin(origin),
            Place::Nowhere(_) => None,
        };
        Some(CefPageProblem::new(*kind, text, place))
    }
    pub(super) fn sent(&mut self) {
        self.waiting.pop_front();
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

    fn told(problems: &mut PageProblems) -> Vec<(Kind, String)> {
        let mut told = Vec::new();
        while let Some(problem) = problems.next(|_| None) {
            told.push((problem.kind(), problem.text().to_owned()));
            problems.sent();
        }
        told
    }
    /// The places told when `film.mp4` and `main.js` are the files of the project.
    fn places(problems: &mut PageProblems) -> Vec<(Kind, Option<CefPagePlace>)> {
        let file = |path: &str| {
            let name = path.trim_start_matches('/');
            ["film.mp4", "main.js"]
                .contains(&name)
                .then(|| name.to_owned())
        };
        let mut told = Vec::new();
        while let Some(problem) = problems.next(file) {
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
        let mut problems = PageProblems::new(PAGE);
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
        let mut problems = PageProblems::new(PAGE);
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
        let mut problems = PageProblems::new(PAGE);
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
        let mut problems = PageProblems::new(PAGE);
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
        let mut problems = PageProblems::new(PAGE);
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
        let mut problems = PageProblems::new(PAGE);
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
        let problems = PageProblems::new(PAGE);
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
            ("what? no address ://", "what? no address :"),
            ("", ""),
        ] {
            assert_eq!(problems.cut_addresses(text), expected);
        }
    }

    #[test]
    fn a_missing_video_is_a_missing_file_and_not_an_unknown_format() {
        let mut problems = PageProblems::new(PAGE);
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
        let mut problems = PageProblems::new(PAGE);
        let now = Instant::now();
        let file = |name: &str| Some(CefPagePlace::File(name.into()));
        for (kind, url, place) in [
            (
                Kind::Exception,
                "http://127.0.0.1:4000/main.js?KEY",
                file("main.js"),
            ),
            // A page may call its script anything by a `sourceURL`.
            (Kind::Exception, "http://127.0.0.1:4000/KEY", None),
            (Kind::Exception, "KEY", None),
            (Kind::Exception, "webpack-internal:///./KEY.js", None),
            (
                Kind::Media,
                "http://127.0.0.1:4000/film.mp4",
                file("film.mp4"),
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
        let mut problems = PageProblems::new(PAGE);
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
        let mut problems = PageProblems::new(PAGE);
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
}
