//! What is wrong with the text, where, and what would be right.

use crate::settings::SectionKind;

/// A place in the text, counted from 1 in lines and characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    /// Line.
    pub line: usize,
    /// Character of the line.
    pub column: usize,
}

impl Place {
    /// The place of the byte `offset` of `text`.
    pub(crate) fn of(text: &str, offset: usize) -> Self {
        let before = text.get(..offset).unwrap_or(text);
        let line_text = before.rsplit('\n').next().unwrap_or(before);
        Self {
            line: before.matches('\n').count() + 1,
            column: line_text.trim_start_matches('\u{feff}').chars().count() + 1,
        }
    }
}

/// Whether the file can be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// The file is not accepted.
    Error,
    /// The file is accepted; the line is worth a look.
    Note,
}

/// One problem. The rejected value itself is never a part of it: it may be private.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// Where.
    pub place: Place,
    /// Full name of the key or section (`monitor.any.fps`); `None` when the
    /// line could not be read.
    pub key: Option<String>,
    /// What is wrong.
    pub kind: ProblemKind,
}

impl Problem {
    /// Whether the file is still accepted.
    pub fn severity(&self) -> Severity {
        match self.kind {
            ProblemKind::Retired { .. } => Severity::Note,
            _ => Severity::Error,
        }
    }
}

/// What is wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProblemKind {
    /// The bytes are not UTF-8 text.
    NotUtf8,
    /// The line is not TOML for a reason without a name of its own.
    Unreadable,
    /// A section header is broken: no closing bracket, or a name that needs quotes.
    BrokenHeader,
    /// The name before `=` has a space or a letter that needs quotes.
    NameNeedsQuotes,
    /// No `=` after the name.
    MissingEquals,
    /// Nothing after `=`.
    MissingValue,
    /// `#` right after `=`: a colour without quotes is a comment.
    ValueIsComment,
    /// Text, or a value with a unit, without straight quotes.
    NeedsQuotes,
    /// The closing quote is missing.
    QuoteNotClosed,
    /// `True` instead of `true`.
    Capitals,
    /// A number with a zero in front.
    LeadingZero,
    /// Several numbers without the brackets of a list.
    NeedsBrackets,
    /// Two keys on one line.
    TwoKeys,
    /// A backslash inside double quotes.
    Backslash,
    /// A decimal comma instead of a point.
    DecimalComma,
    /// Values of a list are not separated by commas, or its bracket is not closed.
    BrokenList,
    /// The key is already in the file above.
    Duplicate,
    /// The section is already in the file above.
    DuplicateSection {
        /// Its name as written in the header.
        section: String,
    },
    /// The header has double brackets.
    DoubleBrackets {
        /// Its name as written in the header.
        section: String,
    },
    /// `wallpaper = …` outside a monitor section.
    WallpaperWithoutMonitor,
    /// The address of a Workshop page instead of the number in it.
    WorkshopAddress,
    /// No such key here.
    UnknownKey {
        /// The section it is in; `None` at the top of the file.
        section: Option<SectionKind>,
        /// The known key it resembles.
        similar: Option<&'static str>,
    },
    /// No such key of a wallpaper; it may be a property the wallpaper has.
    UnknownWallpaperKey {
        /// The section of such properties (`wallpaper.1.properties`).
        properties: String,
        /// The known key it resembles.
        similar: Option<&'static str>,
    },
    /// No such section.
    UnknownSection {
        /// The known section it resembles.
        similar: Option<&'static str>,
    },
    /// The key exists, but in other sections.
    BelongsTo {
        /// Those sections; at least one.
        sections: Vec<SectionKind>,
    },
    /// The value does not fit the key.
    WrongValue {
        /// What fits.
        expected: Expected,
    },
    /// The name in the section header does not fit.
    WrongName {
        /// What fits.
        expected: Expected,
    },
    /// The key is of an earlier release.
    Retired {
        /// The key that replaced it; `None` when it is no longer needed.
        replacement: Option<&'static str>,
    },
}

impl ProblemKind {
    /// Stable name of the kind for machines.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotUtf8 => "not-utf8",
            Self::Unreadable => "unreadable",
            Self::BrokenHeader => "broken-header",
            Self::NameNeedsQuotes => "name-needs-quotes",
            Self::MissingEquals => "missing-equals",
            Self::MissingValue => "missing-value",
            Self::NeedsQuotes => "needs-quotes",
            Self::QuoteNotClosed => "quote-not-closed",
            Self::ValueIsComment => "value-is-comment",
            Self::Capitals => "capitals",
            Self::LeadingZero => "leading-zero",
            Self::NeedsBrackets => "needs-brackets",
            Self::TwoKeys => "two-keys",
            Self::Backslash => "backslash",
            Self::DecimalComma => "decimal-comma",
            Self::BrokenList => "broken-list",
            Self::Duplicate => "duplicate",
            Self::DuplicateSection { .. } => "duplicate-section",
            Self::DoubleBrackets { .. } => "double-brackets",
            Self::WallpaperWithoutMonitor => "wallpaper-without-monitor",
            Self::WorkshopAddress => "workshop-address",
            Self::UnknownWallpaperKey { .. } => "unknown-wallpaper-key",
            Self::UnknownKey { .. } => "unknown-key",
            Self::UnknownSection { .. } => "unknown-section",
            Self::BelongsTo { .. } => "belongs-to",
            Self::WrongValue { .. } => "wrong-value",
            Self::WrongName { .. } => "wrong-name",
            Self::Retired { .. } => "retired",
        }
    }
}

/// What a key or a name accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expected {
    /// A section, not a value.
    Section,
    /// `true` or `false`.
    Switch,
    /// A whole number.
    Whole {
        /// Smallest.
        min: u32,
        /// Largest.
        max: u32,
    },
    /// Playback speed, 0.25 to 4 with at most two decimals.
    Speed,
    /// One of these words.
    OneOf(&'static [&'static str]),
    /// A frame rate: a number or a share of the refresh rate.
    Fps,
    /// `"play"`, `"pause"` or `"15 fps"`.
    Rule,
    /// A time with a unit, within these seconds.
    Duration {
        /// Shortest.
        min_s: u32,
        /// Longest.
        max_s: u32,
    },
    /// Two numbers from 0 to 1.
    Position,
    /// A Workshop number, a folder name, a path or `"none"`.
    Wallpaper,
    /// A path from `~/` or `/`.
    Path,
    /// A list of such paths.
    Paths,
    /// Short text.
    Text,
    /// A property value: text, a number or a switch.
    Property,
    /// Name of a monitor section.
    MonitorName,
    /// Name of one monitor: `any` does not fit.
    OneMonitor,
    /// Name of a wallpaper section.
    WallpaperName,
}

/// The known name closest to a mistyped one, if any is close enough: at most
/// one wrong, missing, extra or swapped letter in three.
pub(crate) fn similar(name: &str, known: &[&'static str]) -> Option<&'static str> {
    let name: Vec<char> = name.to_lowercase().replace('-', "_").chars().collect();
    if name.len() > 40 {
        return None;
    }
    known
        .iter()
        .map(|known| (distance(&name, &known.chars().collect::<Vec<_>>()), *known))
        .filter(|(distance, known)| *distance <= (known.len().max(name.len()) / 3).max(1))
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, known)| known)
}

/// Edits between `a` and `b`, a swap of neighbours counting as one.
fn distance(a: &[char], b: &[char]) -> usize {
    let mut rows = vec![vec![0; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let replaced = rows[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]);
            let mut best = replaced.min(rows[i - 1][j] + 1).min(rows[i][j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()]
}
