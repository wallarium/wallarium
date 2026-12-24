//! Search, filters and sorting of the catalog grid.

use std::cmp::Ordering;

use super::{
    compat::Compat,
    project::{ContentRating, ProjectType},
    scan::CatalogEntry,
    search,
};

/// Type filter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KindFilter {
    /// Every type.
    #[default]
    All,
    /// Scenes only.
    Scene,
    /// Videos only.
    Video,
    /// Web pages only.
    Web,
    /// Presets, applications and unknown types.
    Other,
}

impl KindFilter {
    fn matches(self, kind: ProjectType) -> bool {
        match self {
            Self::All => true,
            Self::Scene => kind == ProjectType::Scene,
            Self::Video => kind == ProjectType::Video,
            Self::Web => kind == ProjectType::Web,
            Self::Other => matches!(
                kind,
                ProjectType::Preset | ProjectType::Application | ProjectType::Unknown
            ),
        }
    }
}

/// Content rating filter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RatingFilter {
    /// Show everything.
    #[default]
    All,
    /// Hide `Mature`.
    HideMature,
    /// Only `Everyone` and unrated.
    EveryoneOnly,
}

impl RatingFilter {
    fn matches(self, rating: ContentRating) -> bool {
        match self {
            Self::All => true,
            Self::HideMature => rating != ContentRating::Mature,
            Self::EveryoneOnly => {
                matches!(rating, ContentRating::Everyone | ContentRating::Unrated)
            }
        }
    }
}

/// Support filter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SupportFilter {
    /// Show everything.
    #[default]
    All,
    /// Hide projects known to be unsupported.
    HideUnsupported,
}

/// Sort order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Sort {
    /// By title, case-insensitive.
    #[default]
    Title,
    /// Newest first.
    Recent,
    /// By type, then title.
    Kind,
}

/// The user's current search and filters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query {
    /// Free text: every word must occur in the title, a tag or the Workshop id
    /// (folded by [`search::normalize`]).
    pub text: String,
    /// Type filter.
    pub kind: KindFilter,
    /// Required tag (exact, case-insensitive), if any.
    pub tag: Option<String>,
    /// Rating filter.
    pub rating: RatingFilter,
    /// Support filter.
    pub support: SupportFilter,
    /// Sort order.
    pub sort: Sort,
}

/// Indices into `entries` that match `query`, in display order.
///
/// `compat(i)` gives the current verdict of entry `i`.
pub fn select(
    entries: &[CatalogEntry],
    compat: impl Fn(usize) -> Compat,
    query: &Query,
) -> Vec<usize> {
    let words = search::words(&query.text);
    let tag = query.tag.as_deref().map(str::to_lowercase);
    let mut keys: Vec<(usize, String)> = entries
        .iter()
        .enumerate()
        .filter(|(index, entry)| {
            query.kind.matches(entry.meta.kind)
                && query.rating.matches(entry.meta.rating)
                && tag
                    .as_ref()
                    .is_none_or(|tag| entry.meta.tags.iter().any(|t| t.to_lowercase() == *tag))
                && (query.support == SupportFilter::All || compat(*index).is_usable())
                && matches_words(entry, &words)
        })
        .map(|(index, entry)| (index, entry.meta.title.to_lowercase()))
        .collect();
    keys.sort_by(|(a, title_a), (b, title_b)| {
        let (ea, eb) = (&entries[*a], &entries[*b]);
        let by_title = || title_a.cmp(title_b).then_with(|| ea.dir.cmp(&eb.dir));
        match query.sort {
            Sort::Title => by_title(),
            Sort::Recent => eb.added.cmp(&ea.added).then_with(by_title),
            Sort::Kind => kind_rank(ea.meta.kind)
                .cmp(&kind_rank(eb.meta.kind))
                .then_with(by_title),
        }
    });
    keys.into_iter().map(|(index, _)| index).collect()
}

fn kind_rank(kind: ProjectType) -> u8 {
    match kind {
        ProjectType::Scene => 0,
        ProjectType::Video => 1,
        ProjectType::Web => 2,
        ProjectType::Preset => 3,
        ProjectType::Application => 4,
        ProjectType::Unknown => 5,
    }
}

fn matches_words(entry: &CatalogEntry, words: &[String]) -> bool {
    search::matches(search_fields(entry), words)
}

/// The fields of `entry` the search looks at.
pub fn search_fields(entry: &CatalogEntry) -> search::Fields<'_> {
    search::Fields {
        title: &entry.meta.title,
        tags: &entry.meta.tags,
        id: entry.workshop_id(),
    }
}

/// All tags in `entries` with their counts, most used first.
pub fn tag_counts(entries: &[CatalogEntry]) -> Vec<(String, usize)> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for tag in entries.iter().flat_map(|entry| entry.meta.tags.iter()) {
        match counts
            .iter_mut()
            .find(|(known, _)| known.eq_ignore_ascii_case(tag))
        {
            Some((_, count)) => *count += 1,
            None => counts.push((tag.clone(), 1)),
        }
    }
    counts.sort_by(|(a, ca), (b, cb)| match cb.cmp(ca) {
        Ordering::Equal => a.to_lowercase().cmp(&b.to_lowercase()),
        other => other,
    });
    counts
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::catalog::{
        compat::UnsupportedReason,
        project::parse_project,
        scan::{EntrySource, Stamp},
    };

    fn entry(id: &str, json: &str, added: u64) -> CatalogEntry {
        let dir = PathBuf::from("/nonexistent").join(id);
        CatalogEntry {
            meta: parse_project(&dir, json.as_bytes()).expect("meta"),
            dir,
            source: EntrySource::Workshop,
            added,
            stamp: Stamp {
                mtime_ns: 0,
                size: 0,
            },
            base: None,
            missing: None,
            name: None,
        }
    }

    fn library() -> Vec<CatalogEntry> {
        vec![
            entry(
                "1",
                r#"{"title":"Rainy City","type":"video","tags":["Cyberpunk"],"contentrating":"Everyone"}"#,
                30,
            ),
            entry(
                "2",
                r#"{"title":"aurora","type":"scene","tags":["Nature"],"contentrating":"Mature"}"#,
                10,
            ),
            entry(
                "3",
                r#"{"title":"Clock","type":"web","tags":["nature"],"contentrating":"Questionable"}"#,
                20,
            ),
            entry("4", r#"{"title":"Tool","type":"application"}"#, 40),
        ]
    }

    fn titles(entries: &[CatalogEntry], indices: &[usize]) -> Vec<String> {
        indices
            .iter()
            .map(|&i| entries[i].meta.title.clone())
            .collect()
    }

    fn unsupported_app(entries: &[CatalogEntry]) -> impl Fn(usize) -> Compat + '_ {
        |i| {
            if entries[i].meta.kind == ProjectType::Application {
                Compat::Unsupported {
                    reason: UnsupportedReason::Application,
                }
            } else {
                Compat::Unknown
            }
        }
    }

    #[test]
    fn sorts() {
        let lib = library();
        let mut q = Query::default();
        let all = select(&lib, unsupported_app(&lib), &q);
        assert_eq!(
            titles(&lib, &all),
            ["aurora", "Clock", "Rainy City", "Tool"]
        );
        q.sort = Sort::Recent;
        let recent = select(&lib, unsupported_app(&lib), &q);
        assert_eq!(
            titles(&lib, &recent),
            ["Tool", "Rainy City", "Clock", "aurora"]
        );
        q.sort = Sort::Kind;
        let kind = select(&lib, unsupported_app(&lib), &q);
        assert_eq!(
            titles(&lib, &kind),
            ["aurora", "Rainy City", "Clock", "Tool"]
        );
    }

    #[test]
    fn filters_combine() {
        let lib = library();
        let q = Query {
            text: "  NAT ".into(),
            ..Query::default()
        };
        assert_eq!(
            titles(&lib, &select(&lib, unsupported_app(&lib), &q)),
            ["aurora", "Clock"],
            "matches tags case-insensitively"
        );
        let q = Query {
            tag: Some("NATURE".into()),
            rating: RatingFilter::HideMature,
            ..Query::default()
        };
        assert_eq!(
            titles(&lib, &select(&lib, unsupported_app(&lib), &q)),
            ["Clock"]
        );
        let q = Query {
            rating: RatingFilter::EveryoneOnly,
            support: SupportFilter::HideUnsupported,
            ..Query::default()
        };
        assert_eq!(
            titles(&lib, &select(&lib, unsupported_app(&lib), &q)),
            ["Rainy City"]
        );
        let q = Query {
            kind: KindFilter::Other,
            ..Query::default()
        };
        assert_eq!(
            titles(&lib, &select(&lib, unsupported_app(&lib), &q)),
            ["Tool"]
        );
        let q = Query {
            text: "3".into(),
            ..Query::default()
        };
        assert_eq!(
            titles(&lib, &select(&lib, unsupported_app(&lib), &q)),
            ["Clock"],
            "Workshop id"
        );
        let q = Query {
            text: "R\u{0430}INY".into(),
            ..Query::default()
        };
        assert_eq!(
            titles(&lib, &select(&lib, unsupported_app(&lib), &q)),
            ["Rainy City"],
            "a Cyrillic look-alike letter in the query"
        );
        let q = Query {
            text: "rainy town".into(),
            ..Query::default()
        };
        assert!(select(&lib, unsupported_app(&lib), &q).is_empty());
    }

    #[test]
    fn tags_are_counted_case_insensitively() {
        let lib = library();
        let counts = tag_counts(&lib);
        assert_eq!(counts[0], ("Nature".to_owned(), 2));
        assert_eq!(counts[1], ("Cyberpunk".to_owned(), 1));
    }
}
