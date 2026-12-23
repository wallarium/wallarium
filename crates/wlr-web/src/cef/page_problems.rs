//! The problems of the pages of one browser on their way to the host: which are told,
//! which only counted. A broken page may fail in every frame.
use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::cef_page_problem::{CefPageProblem, CefPageProblemKind as Kind};
use crate::cef_rate::FixedWindow;

/// Bytes of one problem in its status record.
pub(super) const MAX_TEXT: usize = crate::cef_ipc::MAX_PROBLEM_BYTES;
const MAX_MESSAGE: usize = 300;
/// Different problems of one document; the first of each kind is told beyond them.
const PER_DOCUMENT: usize = 8;
/// A page that loads itself again and again has a new document each time.
const PER_MINUTE: u64 = 8;
const MAX_REFUSED: usize = 64;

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
    told: HashSet<(Kind, String)>,
    omitted: u64,
    minutes: [FixedWindow; Kind::ALL.len()],
    /// Paths of the files the server did not give to this document.
    refused: HashSet<String>,
    waiting: VecDeque<CefPageProblem>,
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
            told: HashSet::new(),
            omitted: 0,
            minutes: std::array::from_fn(|_| FixedWindow::new(PER_MINUTE, Duration::from_secs(60))),
            refused: HashSet::new(),
            waiting: VecDeque::new(),
        }
    }

    /// Another document took the place of the last one.
    pub(super) fn new_document(&mut self, now: Instant) {
        self.told.clear();
        self.refused.clear();
        let omitted = std::mem::take(&mut self.omitted);
        if omitted > 0 {
            self.tell(Kind::Omitted, omitted.to_string(), now);
        }
    }

    /// The server did not give the file at `path`, for the reason in `kind`.
    pub(super) fn file(&mut self, kind: Kind, path: &str, now: Instant) {
        // The browser asks for this one by itself.
        if path == "/favicon.ico" {
            return;
        }
        if self.refused.len() < MAX_REFUSED {
            self.refused.insert(path.to_owned());
        }
        self.tell(kind, bounded(path, MAX_MESSAGE), now);
    }

    pub(super) fn seen(&mut self, seen: &Seen<'_>, now: Instant) {
        let place = self.place(seen.url);
        // For the browser a missing file and an unknown codec are one error; the server
        // has told the first.
        if seen.kind == Kind::Media && self.refused.contains(place) {
            return;
        }
        let mut text = bounded(&without_parameters(seen.message), MAX_MESSAGE);
        if !place.is_empty() {
            let place = bounded(place, MAX_TEXT - MAX_MESSAGE - 16);
            text = match (text.is_empty(), seen.line) {
                (true, _) => place,
                (false, 1..) => format!("{text} ({place}:{})", seen.line),
                (false, _) => format!("{text} ({place})"),
            };
        }
        self.tell(seen.kind, text, now);
    }

    /// The page's policy refused `address` by `directive`.
    pub(super) fn blocked(&mut self, directive: &str, address: &str, now: Instant) {
        let network = ["http://", "https://", "ws://", "wss://"]
            .iter()
            .any(|scheme| address.starts_with(scheme))
            && !self.is_own(address);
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

    /// The path of a file of the project, or no more than the origin of anything else:
    /// the rest may hold a key or a city.
    fn place<'a>(&self, url: &'a str) -> &'a str {
        if self.is_own(url) {
            let path = &url[self.origin.len()..];
            return path.split(['?', '#']).next().unwrap_or(path);
        }
        let (scheme, rest) = url.split_once(':').unwrap_or((url, ""));
        match rest.strip_prefix("//") {
            Some(rest) => {
                let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
                &url[..scheme.len() + 3 + host.len()]
            }
            // blob:, data: and the words of the policy, as "eval".
            None => scheme,
        }
    }

    fn tell(&mut self, kind: Kind, text: String, now: Instant) {
        let first = !self.told.iter().any(|(told, _)| *told == kind);
        // What the console says too does not take the lines of the journal.
        let same = |(told, _): &&(Kind, String)| told.is_in_console() == kind.is_in_console();
        let room = self.told.iter().filter(same).count() < PER_DOCUMENT;
        if self.told.contains(&(kind, text.clone()))
            || !(first || room)
            || self.minutes[kind.code() as usize - 1]
                .charge(now, 1)
                .is_err()
        {
            self.omitted += u64::from(!kind.is_in_console());
            return;
        }
        self.told.insert((kind, text.clone()));
        self.waiting.push_back(CefPageProblem { kind, text });
    }

    pub(super) fn next(&self) -> Option<&CefPageProblem> {
        self.waiting.front()
    }
    pub(super) fn sent(&mut self) {
        self.waiting.pop_front();
    }
}

/// `text` with the addresses in it cut at their `?`: a key or a city may follow.
fn without_parameters(text: &str) -> String {
    let mut result = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, address) = rest.split_at(at + 3);
        let end = address
            .find(|character: char| character.is_whitespace() || "'\"`<>".contains(character))
            .unwrap_or(address.len());
        let shown = address[..end].split('?').next().unwrap_or_default();
        result.push_str(before);
        result.push_str(shown);
        rest = &address[end..];
    }
    result + rest
}

/// `text` in one line of at most `budget` bytes.
fn bounded(text: &str, budget: usize) -> String {
    let mut result = String::new();
    for character in text.trim().chars() {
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

    const PAGE: &str = "http://127.0.0.1:4000/index.html";

    fn told(problems: &mut PageProblems) -> Vec<(Kind, String)> {
        let mut told = Vec::new();
        while let Some(CefPageProblem { kind, text }) = problems.next().cloned() {
            told.push((kind, text));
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
        assert_eq!(
            told(&mut problems),
            [(Kind::Omitted, (592 + 600).to_string())]
        );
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
    fn a_page_that_loads_itself_again_is_told_eight_times_a_minute() {
        let mut problems = PageProblems::new(PAGE);
        let start = Instant::now();
        let mut lines = Vec::new();
        for second in 0..60 {
            let now = start + Duration::from_secs(second);
            problems.new_document(now);
            console(&mut problems, "broken", now);
            console(&mut problems, "broken", now);
            lines.append(&mut told(&mut problems));
        }
        let count = |kind| lines.iter().filter(|line| line.0 == kind).count();
        assert_eq!((count(Kind::Console), count(Kind::Omitted)), (8, 8));
        console(&mut problems, "later", start + Duration::from_secs(61));
        assert_eq!(told(&mut problems).len(), 1);
    }

    #[test]
    fn an_address_outside_the_project_loses_its_path_and_parameters() {
        let mut problems = PageProblems::new(PAGE);
        let now = Instant::now();
        for address in [
            "https://api.example.org/weather?key=SECRET&city=X",
            "wss://live.example.org/feed",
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
                (Kind::Policy, "worker-src (/w.js)".into()),
                (Kind::Policy, "worker-src (data)".into()),
                (Kind::Policy, "worker-src (blob)".into()),
            ]
        );
        problems.blocked("img-src", "http://127.0.0.1:40001/x", now);
        assert_eq!(told(&mut problems)[0].0, Kind::Network, "another port");
    }

    #[test]
    fn the_words_of_the_console_keep_no_parameters_of_an_address() {
        for (text, expected) in [
            (
                "Connecting to 'https://a.example/now?key=1&city=2' violates",
                "Connecting to 'https://a.example/now' violates",
            ),
            (
                "ws://b.example/x?1 and https://c.example/?2",
                "ws://b.example/x and https://c.example/",
            ),
            ("what? no address", "what? no address"),
            ("", ""),
        ] {
            assert_eq!(without_parameters(text), expected);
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
