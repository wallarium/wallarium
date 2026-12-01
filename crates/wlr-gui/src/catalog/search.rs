//! Search text matching: one normalization for the query and the catalog.
//!
//! Both sides are folded the same way, so the user does not have to type the
//! exact form: case is ignored, `ё` equals `е`, and Cyrillic letters that look
//! like Latin ones (`а с е о р х у`) equal them — Workshop titles mix the two
//! scripts ("Winter Сomfy" has a Cyrillic `С`). Folding is per character, so a
//! hit in the folded title maps back to a byte range of the original title
//! (for highlighting).

use std::ops::Range;

/// Folds one character into the characters it is compared as.
fn fold_char(c: char, out: &mut impl FnMut(char)) {
    for lower in c.to_lowercase() {
        out(match lower {
            'ё' | 'е' => 'e',
            'а' => 'a',
            'с' => 'c',
            'о' => 'o',
            'р' => 'p',
            'х' => 'x',
            'у' => 'y',
            other => other,
        });
    }
}

/// `text` folded for comparison (see the module docs).
pub fn normalize(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    for c in text.chars() {
        fold_char(c, &mut |f| folded.push(f));
    }
    folded
}

/// The search words of a query: whitespace-separated, folded, empty ones dropped.
pub fn words(query: &str) -> Vec<String> {
    query.split_whitespace().map(normalize).collect()
}

/// A title folded character by character, with the byte offset in the
/// original title each folded character came from.
struct Folded {
    chars: Vec<char>,
    origin: Vec<usize>,
}

impl Folded {
    fn new(text: &str) -> Self {
        let mut chars = Vec::with_capacity(text.len());
        let mut origin = Vec::with_capacity(text.len());
        for (offset, c) in text.char_indices() {
            fold_char(c, &mut |f| {
                chars.push(f);
                origin.push(offset);
            });
        }
        Self { chars, origin }
    }

    /// Folded-character position of the first occurrence of `needle`.
    fn find(&self, needle: &[char]) -> Option<usize> {
        if needle.is_empty() || needle.len() > self.chars.len() {
            return None;
        }
        self.chars
            .windows(needle.len())
            .position(|window| window == needle)
    }
}

/// Byte range in `title` of the first query word found in it (the earliest
/// hit; the longer word on a tie), for highlighting; `None` when no word
/// occurs in the title.
pub fn title_hit(title: &str, words: &[String]) -> Option<Range<usize>> {
    let folded = Folded::new(title);
    let (start, len) = words
        .iter()
        .filter_map(|word| {
            let needle: Vec<char> = word.chars().collect();
            folded.find(&needle).map(|at| (at, needle.len()))
        })
        .min_by(|(a, la), (b, lb)| a.cmp(b).then(lb.cmp(la)))?;
    let begin = folded.origin[start];
    // End: past the whole original character of the last folded one.
    let last = folded.origin[start + len - 1];
    let end = last + title[last..].chars().next().map_or(0, char::len_utf8);
    Some(begin..end)
}

/// Where a query word was found, when it was not in the title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hit {
    /// A tag (as written in the project) contains the word.
    Tag(String),
    /// The Workshop id equals the word or starts with it.
    Id,
}

/// Fields of one catalog entry, as searched.
#[derive(Debug, Clone, Copy)]
pub struct Fields<'a> {
    /// Title.
    pub title: &'a str,
    /// Tags, as written in the project.
    pub tags: &'a [String],
    /// Workshop id, if any.
    pub id: Option<&'a str>,
}

/// Shortest id prefix that matches: shorter words would hit many ids by chance.
const MIN_ID_PREFIX: usize = 4;

fn id_matches(id: Option<&str>, word: &str) -> bool {
    id.is_some_and(|id| id == word || (word.len() >= MIN_ID_PREFIX && id.starts_with(word)))
}

/// Whether every word occurs in the title, a tag, or the Workshop id
/// (equal, or a prefix of at least four digits).
pub fn matches(fields: Fields<'_>, words: &[String]) -> bool {
    if words.is_empty() {
        return true;
    }
    let title = normalize(fields.title);
    let tags: Vec<String> = fields.tags.iter().map(|tag| normalize(tag)).collect();
    words.iter().all(|word| {
        title.contains(word.as_str())
            || tags.iter().any(|tag| tag.contains(word.as_str()))
            || id_matches(fields.id, word)
    })
}

/// The first word not found in the title, and where it was found instead
/// (to tell the user why a card matched); `None` when every word is in the
/// title or the entry does not match.
pub fn other_hit(fields: Fields<'_>, words: &[String]) -> Option<Hit> {
    let title = normalize(fields.title);
    words
        .iter()
        .filter(|word| !title.contains(word.as_str()))
        .find_map(|word| {
            fields
                .tags
                .iter()
                .find(|tag| normalize(tag).contains(word.as_str()))
                .map(|tag| Hit::Tag(tag.clone()))
                .or_else(|| id_matches(fields.id, word).then_some(Hit::Id))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields<'a>(title: &'a str, tags: &'a [String], id: Option<&'a str>) -> Fields<'a> {
        Fields { title, tags, id }
    }

    #[test]
    fn folds_case_yo_and_look_alike_letters() {
        assert_eq!(normalize("Ёлка"), normalize("елка"));
        assert_eq!(normalize("ЁЛКА"), normalize("ёлка"));
        // Cyrillic С in a Latin word, as in the live library.
        assert_eq!(normalize("Winter Сomfy"), normalize("winter comfy"));
        assert_eq!(normalize("NATURE"), "nature");
        assert_eq!(words("  Rainy   CITY "), ["rainy", "city"]);
        assert!(words("   ").is_empty());
    }

    #[test]
    fn matches_title_tags_and_id() {
        let tags = vec!["Nature".to_owned(), "Аниме".to_owned()];
        let f = fields("Ёжик в тумане", &tags, Some("2282120494"));
        assert!(matches(f, &words("ежик")), "ё = е");
        assert!(matches(f, &words("ТУМАН")), "case");
        assert!(matches(f, &words("nat ежик")), "every word, any field");
        assert!(matches(f, &words("аниме")));
        assert!(matches(f, &words("2282120494")), "whole id");
        assert!(matches(f, &words("228212")), "id prefix");
        assert!(!matches(f, &words("228")), "short id prefix is not enough");
        assert!(!matches(f, &words("2120494")), "id is not searched inside");
        assert!(!matches(f, &words("ежик лес")));
        assert!(matches(f, &[]), "empty query matches everything");
    }

    #[test]
    fn reports_where_a_word_matched_outside_the_title() {
        let tags = vec!["Nature".to_owned()];
        let f = fields("Rainy City", &tags, Some("12345"));
        assert_eq!(other_hit(f, &words("rain")), None, "title only");
        assert_eq!(
            other_hit(f, &words("rain NAT")),
            Some(Hit::Tag("Nature".into()))
        );
        assert_eq!(other_hit(f, &words("12345")), Some(Hit::Id));
        assert_eq!(other_hit(f, &words("forest")), None);
    }

    #[test]
    fn title_hit_is_a_range_of_the_original_title() {
        let title = "Winter Сomfy";
        let hit = title_hit(title, &words("comfy")).expect("hit");
        assert_eq!(&title[hit], "Сomfy", "Cyrillic С is two bytes");
        let title = "Ёлка и ёж";
        let hit = title_hit(title, &words("еж")).expect("hit");
        assert_eq!(&title[hit], "ёж");
        // The earliest hit wins, the longer word on a tie.
        let title = "Rainy City";
        assert_eq!(title_hit(title, &words("city rain")), Some(0..4));
        assert_eq!(title_hit(title, &words("r rainy")), Some(0..5));
        assert_eq!(title_hit(title, &words("forest")), None);
        assert_eq!(title_hit(title, &[]), None);
        // A character that lowercases into two (İ → i̇) maps back whole.
        let title = "İstanbul";
        let hit = title_hit(title, &words("stan")).expect("hit");
        assert_eq!(&title[hit], "stan");
    }
}
