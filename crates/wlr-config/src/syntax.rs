//! Lines that are not TOML: every one of them, named by the mistake.

use std::borrow::Cow;

use toml_edit::Document;

use crate::problem::{Place, Problem, ProblemKind};

/// Most broken lines reported at once.
const MAX_PROBLEMS: usize = 100;
/// The text is read again after every broken line, but not more than this
/// many bytes in all: a large file with many mistakes names the first of them.
const MAX_READ_AGAIN: usize = 4 << 20;

/// Every line of `text` that keeps it from being TOML, with its mistake.
///
/// The parser stops at the first one. So each broken line is put out and the
/// text is read again: a mistake is reported once, and what it would have
/// caused further down is not reported at all.
pub(crate) fn problems(text: &str) -> Vec<Problem> {
    let mut lines: Vec<Cow<'_, str>> = text.split_inclusive('\n').map(Cow::Borrowed).collect();
    let mut problems: Vec<Problem> = Vec::new();
    let mut read_again = 0;
    while problems.len() < MAX_PROBLEMS && (problems.is_empty() || read_again <= MAX_READ_AGAIN) {
        let current = lines.concat();
        read_again += current.len();
        let Err(error) = Document::parse(current.as_str()) else {
            break;
        };
        let noticed = error.span().map_or(current.len(), |span| span.start);
        let noticed = on_the_broken_line(&current, noticed.min(current.len()));
        let mistake = classify(&current, noticed, error.message());
        let place = Place::of(&current, mistake.offset);
        let Some(line) = lines.get_mut(place.line - 1) else {
            break;
        };
        if problems.iter().any(|known| known.place.line == place.line) {
            break;
        }
        let end = if line.ends_with('\n') { "\n" } else { "" };
        *line = if Line::at(line, 0).name.starts_with('[') {
            // The keys below must not fall into the section above.
            Cow::Owned(format!("[\"broken section {}\"]{end}", place.line))
        } else {
            Cow::Borrowed(end)
        };
        problems.push(Problem {
            place,
            key: None,
            kind: mistake.kind,
        });
        if mistake.swallows {
            break;
        }
    }
    problems.sort_by_key(|problem| problem.place);
    problems
}

/// What is wrong with a line.
struct Mistake {
    kind: ProblemKind,
    offset: usize,
    /// An unclosed list or text takes the lines below it for its own: they
    /// cannot be judged before it is closed.
    swallows: bool,
}

/// An error at a line break or at the end of the text belongs to the line
/// before it, where something is missing.
fn on_the_broken_line(text: &str, offset: usize) -> usize {
    let before = text.get(..offset).unwrap_or(text);
    if text[before.len()..]
        .trim_start_matches('\r')
        .starts_with('\n')
        || before.len() == text.len()
    {
        before.trim_end().len()
    } else {
        before.len()
    }
}

/// The mistake from the line it is on; the parser's own words only where the
/// line alone does not tell. Unknown words give [`ProblemKind::Unreadable`]
/// where the parser stopped.
fn classify(text: &str, noticed: usize, message: &str) -> Mistake {
    let line = Line::at(text, noticed);
    let of_line = |kind, offset| Mistake {
        kind,
        offset,
        swallows: false,
    };
    let line_end = text[noticed..]
        .find('\n')
        .map_or(text.len(), |end| noticed + end);
    if let Some((start, end)) = long_text(text, line.start).or_else(|| long_text(text, line_end)) {
        // An error inside a closed text is an escape it does not know. Past the
        // end, or without one, it is the quotes that are wrong.
        let inside = end.is_some_and(|end| noticed < end);
        return Mistake {
            kind: if inside {
                ProblemKind::Backslash
            } else {
                ProblemKind::QuoteNotClosed
            },
            offset: start,
            swallows: true,
        };
    }
    if message.starts_with("duplicate key") {
        return match line.name.strip_prefix('[') {
            Some(header) => {
                let section = header
                    .split(']')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                of_line(ProblemKind::DuplicateSection { section }, line.start)
            }
            None => of_line(ProblemKind::Duplicate, noticed),
        };
    }
    if message.contains("array") || message.contains("inline table") {
        let start = list_start(text, noticed);
        return Mistake {
            kind: ProblemKind::BrokenList,
            offset: start,
            swallows: start < noticed && text[start..noticed].contains('\n'),
        };
    }
    if line.name.starts_with('[') {
        return of_line(ProblemKind::BrokenHeader, line.start);
    }
    let Some((value_start, value)) = line.value else {
        return of_line(ProblemKind::MissingEquals, line.start);
    };
    if noticed < line.start + line.name.len() {
        return of_line(ProblemKind::NameNeedsQuotes, line.start);
    }
    let kind = match value.chars().next() {
        None => ProblemKind::MissingValue,
        Some('#') => ProblemKind::ValueIsComment,
        Some('"' | '[' | '{') if value.contains('"') && value.contains('\\') => {
            ProblemKind::Backslash
        }
        Some(quote @ ('"' | '\'')) if value.matches(quote).count() < 2 => {
            ProblemKind::QuoteNotClosed
        }
        Some('"' | '\'') => return of_line(ProblemKind::Unreadable, noticed),
        Some('[' | '{') => ProblemKind::BrokenList,
        Some(_) => bare_value(value.split('#').next().unwrap_or_default().trim()),
    };
    of_line(kind, value_start)
}

/// The mistake in a value without quotes and brackets.
fn bare_value(value: &str) -> ProblemKind {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let unsigned = value.trim_start_matches(['+', '-']);
    if matches!(value.to_ascii_lowercase().as_str(), "true" | "false") {
        ProblemKind::Capitals
    } else if unsigned.starts_with('0') && digits(unsigned) {
        ProblemKind::LeadingZero
    } else if unsigned
        .split_once(',')
        .is_some_and(|(whole, fraction)| digits(whole) && digits(fraction))
    {
        ProblemKind::DecimalComma
    } else if value.contains(',')
        && value
            .split(',')
            .all(|part| part.trim().parse::<f64>().is_ok())
    {
        ProblemKind::NeedsBrackets
    } else {
        ProblemKind::NeedsQuotes
    }
}

/// The text in triple quotes around the byte `at`: its start and, if it is
/// closed, its end.
fn long_text(text: &str, at: usize) -> Option<(usize, Option<usize>)> {
    let mut seen = 0;
    while seen < at {
        let start = seen + text[seen..at].find(['#', '"', '\''])?;
        let rest = &text[start..];
        let line = rest.split('\n').next().unwrap_or_default();
        let quote = &rest[..1];
        let long = quote.repeat(3);
        seen = if quote == "#" {
            start + line.len()
        } else if rest.starts_with(&long) {
            let end = closing(rest, &long).map(|end| start + end);
            match end {
                Some(end) if end <= at => end,
                _ => return Some((start, end)),
            }
        } else {
            start + closing(line, quote).unwrap_or(line.len())
        };
    }
    None
}

/// End of the text that begins with `quotes`.
fn closing(text: &str, quotes: &str) -> Option<usize> {
    let mut at = quotes.len();
    loop {
        let rest = &text[at..];
        if rest.starts_with(quotes) {
            // One or two quotes more belong to a text in triple quotes.
            let quote = &quotes[..1];
            let extra = if quotes.len() == 3 {
                rest[3..]
                    .bytes()
                    .take(2)
                    .take_while(|byte| [*byte] == *quote.as_bytes())
                    .count()
            } else {
                0
            };
            return Some(at + quotes.len() + extra);
        }
        let mut chars = rest.chars();
        let escape = chars.next()? == '\\' && quotes.starts_with('"');
        if escape {
            chars.next()?;
        }
        at = text.len() - chars.as_str().len();
    }
}

/// One line of the text, cut at the first `=`.
struct Line<'a> {
    /// First byte that is not blank.
    start: usize,
    name: &'a str,
    /// Its first byte (the `=` itself when nothing follows) and the rest of the line.
    value: Option<(usize, &'a str)>,
}

impl<'a> Line<'a> {
    fn at(text: &'a str, offset: usize) -> Self {
        let start = text[..offset].rfind('\n').map_or(0, |newline| newline + 1);
        let line = text[start..].lines().next().unwrap_or_default();
        let blank = |c: char| c.is_whitespace() || c == '\u{feff}';
        let content = line.trim_start_matches(blank);
        let start = start + line.len() - content.len();
        let content = content.trim_end();
        match content.split_once('=') {
            // A header may hold `=` only inside a quoted name.
            Some((name, value)) if !name.starts_with('[') => {
                let equals = start + name.len();
                let trimmed = value.trim_start();
                let place = if trimmed.is_empty() || trimmed.starts_with('#') {
                    equals
                } else {
                    equals + 1 + value.len() - trimmed.len()
                };
                Self {
                    start,
                    name: name.trim_end(),
                    value: Some((place, trimmed)),
                }
            }
            _ => Self {
                start,
                name: content,
                value: None,
            },
        }
    }
}

/// Where the list or braces around `offset` begin. An unclosed one is noticed
/// only lines below, and that is not where it has to be corrected.
fn list_start(text: &str, offset: usize) -> usize {
    let mut at = offset;
    loop {
        if let Some((start, value)) = Line::at(text, at).value
            && value.starts_with(['[', '{'])
        {
            return start;
        }
        match text[..at].rfind('\n') {
            Some(newline) => at = newline,
            None => return offset,
        }
    }
}
