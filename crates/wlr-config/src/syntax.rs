//! Lines that are not TOML: every one of them, named by the mistake.

use std::borrow::Cow;

use toml_edit::Document;

use crate::problem::{Place, Problem, ProblemKind};

/// Most broken lines reported at once.
const MAX_PROBLEMS: usize = 100;

/// Every line of `text` that keeps it from being TOML, with its mistake.
///
/// The parser stops at the first one. So each broken line is put out and the
/// text is read again: a mistake is reported once, and what it would have
/// caused further down is not reported at all.
pub(crate) fn problems(text: &str) -> Vec<Problem> {
    let mut lines: Vec<Cow<'_, str>> = text.split_inclusive('\n').map(Cow::Borrowed).collect();
    let mut problems: Vec<Problem> = Vec::new();
    while problems.len() < MAX_PROBLEMS {
        let current = lines.concat();
        let Err(error) = Document::parse(current.as_str()) else {
            break;
        };
        let noticed = error.span().map_or(current.len(), |span| span.start);
        let noticed = on_the_broken_line(&current, noticed.min(current.len()));
        let (kind, offset) = classify(&current, noticed, error.message());
        let place = Place::of(&current, offset);
        let Some(line) = lines.get_mut(place.line - 1) else {
            break;
        };
        if problems.iter().any(|known| known.place.line == place.line) {
            break;
        }
        // An unclosed list or a long text swallows the lines below it: they
        // cannot be judged before it is closed.
        let swallows = (kind == ProblemKind::BrokenList
            && current[offset..]
                .find('\n')
                .is_some_and(|end| offset + end < noticed))
            || line.contains("\"\"\"")
            || line.contains("'''");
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
            kind,
        });
        if swallows {
            break;
        }
    }
    problems.sort_by_key(|problem| problem.place);
    problems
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

/// The mistake and its place, from the line it is on; the parser's own words
/// only where the line alone does not tell. Unknown words give
/// [`ProblemKind::Unreadable`] where the parser stopped.
fn classify(text: &str, offset: usize, message: &str) -> (ProblemKind, usize) {
    if message.starts_with("duplicate key") {
        return (ProblemKind::Duplicate, offset);
    }
    if message.contains("array") || message.contains("inline table") {
        return (ProblemKind::BrokenList, list_start(text, offset));
    }
    let line = Line::at(text, offset);
    if line.name.starts_with('[') {
        return (ProblemKind::BrokenHeader, line.start);
    }
    let Some((value_start, value)) = line.value else {
        return (ProblemKind::MissingEquals, line.start);
    };
    if offset < line.start + line.name.len() {
        return (ProblemKind::NameNeedsQuotes, line.start);
    }
    let kind = match value.chars().next() {
        None | Some('#') => return (ProblemKind::MissingValue, value_start),
        Some('"') if value.contains('\\') => ProblemKind::Backslash,
        Some(quote @ ('"' | '\'')) if value.matches(quote).count() < 2 => {
            ProblemKind::QuoteNotClosed
        }
        Some('"' | '\'') => return (ProblemKind::Unreadable, offset),
        Some('[' | '{') => ProblemKind::BrokenList,
        Some(_) if has_decimal_comma(value) => ProblemKind::DecimalComma,
        Some(_) => ProblemKind::NeedsQuotes,
    };
    (kind, value_start)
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

/// `1,5`, alone or before a comment.
fn has_decimal_comma(value: &str) -> bool {
    let value = value.split('#').next().unwrap_or_default().trim();
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    value
        .trim_start_matches(['+', '-'])
        .split_once(',')
        .is_some_and(|(whole, fraction)| digits(whole) && digits(fraction))
}
