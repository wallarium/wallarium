//! The `Range` header of a browser request for a media file.
use std::ops::Range;

/// What one request asks for. Several ranges, another unit, a condition and bad syntax
/// are [`Self::Ignored`], as HTTP allows: the answer is the whole file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ByteRange {
    Absent,
    Ignored,
    From { first: u64, last: Option<u64> },
    Suffix(u64),
}

/// A [`ByteRange`] in a file of known length.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Selection {
    Whole,
    Unsatisfiable,
    Part(Range<u64>),
}

impl ByteRange {
    /// Reads the header lines after the request line.
    pub(crate) fn parse(headers: &str) -> Self {
        let mut value = None;
        for line in headers.split("\r\n").skip(1) {
            if line.starts_with([' ', '\t']) {
                return Self::Ignored;
            }
            let Some((name, field)) = line.split_once(':') else {
                continue;
            };
            if name.eq_ignore_ascii_case("If-Range") {
                return Self::Ignored;
            }
            if name.eq_ignore_ascii_case("Range") && value.replace(field.trim()).is_some() {
                return Self::Ignored;
            }
        }
        value.map_or(Self::Absent, |value| {
            Self::single(value).unwrap_or(Self::Ignored)
        })
    }

    fn single(value: &str) -> Option<Self> {
        let number = |text: &str| {
            text.bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| text.parse::<u64>().ok())
                .flatten()
        };
        let (first, last) = value.strip_prefix("bytes=")?.split_once('-')?;
        if first.is_empty() {
            return number(last).map(Self::Suffix);
        }
        let first = number(first)?;
        let last = match last {
            "" => None,
            last => Some(number(last).filter(|last| *last >= first)?),
        };
        Some(Self::From { first, last })
    }

    pub(crate) fn select(self, length: u64) -> Selection {
        match self {
            Self::Absent | Self::Ignored => Selection::Whole,
            Self::Suffix(count) if count > 0 && length > 0 => {
                Selection::Part(length.saturating_sub(count)..length)
            }
            Self::From { first, last } if first < length => Selection::Part(
                first..last.map_or(length, |last| last.saturating_add(1).min(length)),
            ),
            Self::Suffix(_) | Self::From { .. } => Selection::Unsatisfiable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_is_cut_to_the_file_and_anything_unusual_asks_for_the_whole_file() {
        let select = |field: &str, length| {
            ByteRange::parse(&format!("GET / HTTP/1.1\r\nHost: a\r\n{field}")).select(length)
        };
        for (field, length, expected) in [
            ("", 10, Selection::Whole),
            ("Range: bytes=0-", 10, Selection::Part(0..10)),
            ("rAnGe: bytes=2-4", 10, Selection::Part(2..5)),
            ("Range: bytes=8-999", 10, Selection::Part(8..10)),
            ("Range: bytes=-3", 10, Selection::Part(7..10)),
            ("Range: bytes=-999", 10, Selection::Part(0..10)),
            (
                "Range: bytes=0-18446744073709551615",
                10,
                Selection::Part(0..10),
            ),
            (
                "Range: bytes=5000000000-",
                6_000_000_000,
                Selection::Part(5_000_000_000..6_000_000_000),
            ),
            ("Range: bytes=10-", 10, Selection::Unsatisfiable),
            ("Range: bytes=-0", 10, Selection::Unsatisfiable),
            ("Range: bytes=0-0", 0, Selection::Unsatisfiable),
            ("Range: bytes=-1", 0, Selection::Unsatisfiable),
            ("Range: bytes=4-2", 10, Selection::Whole),
            ("Range: bytes=0-1,3-4", 10, Selection::Whole),
            ("Range: items=0-1", 10, Selection::Whole),
            ("Range: bytes=18446744073709551616-", 10, Selection::Whole),
            ("Range: bytes=+1-2", 10, Selection::Whole),
            ("Range: bytes=-", 10, Selection::Whole),
            ("Range: bytes=0-1\r\nrAnGe: bytes=3-4", 10, Selection::Whole),
            ("Range: bytes=0-\r\n folded", 10, Selection::Whole),
            ("Range: bytes=0-1\r\nIf-Range: \"a\"", 10, Selection::Whole),
        ] {
            assert_eq!(select(field, length), expected, "{field} of {length}");
        }
    }
}
