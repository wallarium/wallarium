//! Interface language: English by default, Russian as the second language.
//!
//! One catalogue serves the whole crate: `translations/ru/LC_MESSAGES/wlr-gui.po`
//! with English msgids. The Slint compiler bundles it into the picker window
//! (`@tr`, switched with `slint::select_bundled_translation`), and `build.rs`
//! turns the same file into a table for the strings Rust builds itself
//! ([`tr!`](crate::tr)): toasts, service messages, the tray. Nothing is read at
//! run time, so an installation carries no translation files.
//!
//! The language is the user's choice saved in `gui.json` ([`LanguageChoice`]),
//! by default the system's ([`system_language`]). The current one is
//! process-wide ([`set_language`]); the picker changes it live, the tray reads
//! it at start.

use std::{
    fmt::{Display, Write as _},
    sync::atomic::{AtomicU8, Ordering},
};

use serde::{Deserialize, Serialize};

/// A language the interface is translated into.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Language {
    /// The msgids themselves.
    #[default]
    English,
    /// `translations/ru`.
    Russian,
}

impl Language {
    /// Every language, the default first.
    pub const ALL: [Self; 2] = [Self::English, Self::Russian];

    /// The catalogue directory name and the argument of
    /// `slint::select_bundled_translation` (`"en"` selects the msgids).
    pub fn code(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Russian => "ru",
        }
    }

    /// The language of a locale name (`ru_RU.UTF-8`, `ru-RU`, `en_US`, `C`):
    /// Russian for `ru`, English for anything else.
    pub fn of_locale(locale: &str) -> Self {
        let base = locale
            .split(['_', '-', '.', '@'])
            .next()
            .unwrap_or_default();
        if base.eq_ignore_ascii_case("ru") {
            Self::Russian
        } else {
            Self::English
        }
    }
}

/// What the user chose in the settings (`gui.json` key `language`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LanguageChoice {
    /// English regardless of the locale.
    #[serde(rename = "en")]
    English,
    /// Russian regardless of the locale.
    #[serde(rename = "ru")]
    Russian,
    /// Follow the system locale.
    #[default]
    #[serde(rename = "system")]
    System,
}

impl LanguageChoice {
    /// The language this choice means now.
    pub fn resolve(self) -> Language {
        match self {
            Self::System => system_language(),
            Self::English => Language::English,
            Self::Russian => Language::Russian,
        }
    }

    /// Position in the settings switch: 0 system, 1 English, 2 Russian.
    pub fn index(self) -> i32 {
        match self {
            Self::System => 0,
            Self::English => 1,
            Self::Russian => 2,
        }
    }

    /// The choice at a position of the settings switch; `None` out of range.
    pub fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::System),
            1 => Some(Self::English),
            2 => Some(Self::Russian),
            _ => None,
        }
    }
}

/// The language of the system locale.
///
/// Linux and other Unix: the first non-empty of `LC_ALL`, `LC_MESSAGES`, `LANG`
/// (the POSIX order for messages). Windows and macOS: the user's preferred
/// locale from the OS (`sys-locale`). English when nothing is known.
pub fn system_language() -> Language {
    #[cfg(any(windows, target_os = "macos"))]
    {
        sys_locale::get_locale().map_or(Language::English, |locale| Language::of_locale(&locale))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        language_from_env(&|name| std::env::var(name).ok())
    }
}

/// [`system_language`] on Unix, for an explicit environment.
#[cfg_attr(
    any(windows, target_os = "macos"),
    allow(dead_code, reason = "the OS reports the locale there")
)]
fn language_from_env(var: &dyn Fn(&str) -> Option<String>) -> Language {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|name| var(name).filter(|value| !value.is_empty()))
        .map_or(Language::English, |locale| Language::of_locale(&locale))
}

static CURRENT: AtomicU8 = AtomicU8::new(0);

/// Makes `language` the one [`translate`] and [`tr!`](crate::tr) use.
pub fn set_language(language: Language) {
    let index = Language::ALL
        .iter()
        .position(|candidate| *candidate == language)
        .expect("ALL lists every language");
    // Relaxed: the value is a whole language on its own, nothing else is published with it.
    CURRENT.store(index as u8, Ordering::Relaxed);
}

/// The current language (English until [`set_language`]).
pub fn language() -> Language {
    Language::ALL
        .get(usize::from(CURRENT.load(Ordering::Relaxed)))
        .copied()
        .unwrap_or_default()
}

/// «3 monitors» — the title of the monitor panel for several checked ones.
/// Russian has three plural forms, which the flat catalogue cannot hold, so
/// the words are here.
pub fn monitors(count: usize) -> String {
    monitors_in(language(), count)
}

/// [`monitors`] in `language`.
pub fn monitors_in(language: Language, count: usize) -> String {
    match language {
        Language::English if count == 1 => "1 monitor".to_owned(),
        Language::English => format!("{count} monitors"),
        Language::Russian => {
            let word = match (count % 10, count % 100) {
                (1, n) if n != 11 => "монитор",
                (2..=4, n) if !(12..=14).contains(&n) => "монитора",
                _ => "мониторов",
            };
            format!("{count} {word}")
        }
    }
}

/// The Russian catalogue: `(msgid, msgstr)` sorted by msgid (generated by `build.rs`).
static RUSSIAN: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/catalog_ru.rs"));

/// `msgid` in the current language. Prefer [`tr!`](crate::tr): the
/// completeness test finds its msgids in the source.
pub fn translate(msgid: &str) -> &str {
    translate_in(language(), msgid)
}

/// `msgid` in `language`; the msgid itself when the catalogue lacks it.
pub fn translate_in(language: Language, msgid: &str) -> &str {
    let catalogue = match language {
        Language::English => return msgid,
        Language::Russian => RUSSIAN,
    };
    catalogue
        .binary_search_by(|(id, _)| (*id).cmp(msgid))
        .map_or(msgid, |at| catalogue[at].1)
}

/// Fills the placeholders of a translated string the way Slint's `@tr` does:
/// `{}` takes the next argument, `{N}` the N-th, `{{` and `}}` are braces.
/// A placeholder without an argument stays as written.
pub fn format(template: &str, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut next = 0;
    let mut rest = template;
    while let Some(at) = rest.find(['{', '}']) {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        if let Some(after) = tail.strip_prefix("{{") {
            out.push('{');
            rest = after;
        } else if let Some(after) = tail.strip_prefix("}}") {
            out.push('}');
            rest = after;
        } else if let Some(close) = tail.strip_prefix('{').and_then(|t| t.find('}')) {
            let inside = &tail[1..=close];
            let index = if inside.is_empty() {
                next += 1;
                Some(next - 1)
            } else {
                inside.parse::<usize>().ok()
            };
            match index.and_then(|index| args.get(index)) {
                Some(arg) => {
                    let _ = write!(out, "{arg}");
                }
                None => out.push_str(&tail[..close + 2]),
            }
            rest = &tail[close + 2..];
        } else {
            out.push_str(&tail[..1]);
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Translates a literal English msgid into the current language and fills its
/// placeholders (`{}`, `{N}`) like `@tr` in Slint.
///
/// Without arguments it gives `&'static str`, with arguments a `String`. The
/// msgid must be a string literal: the catalogue test reads them from the source.
#[macro_export]
macro_rules! tr {
    ($msgid:literal $(,)?) => {
        $crate::i18n::translate($msgid)
    };
    ($msgid:literal, $($arg:expr),+ $(,)?) => {
        $crate::i18n::format(
            $crate::i18n::translate($msgid),
            &[$(&$arg as &dyn ::std::fmt::Display),+],
        )
    };
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_panel_title_counts_monitors_in_each_language() {
        use super::{Language, monitors_in};
        assert_eq!(monitors_in(Language::English, 2), "2 monitors");
        assert_eq!(monitors_in(Language::Russian, 2), "2 монитора");
        assert_eq!(monitors_in(Language::Russian, 5), "5 мониторов");
        assert_eq!(monitors_in(Language::Russian, 21), "21 монитор");
        assert_eq!(monitors_in(Language::Russian, 12), "12 мониторов");
    }

    use std::{
        collections::{BTreeMap, BTreeSet},
        path::{Path, PathBuf},
    };

    use super::*;

    #[test]
    fn locale_names_map_to_languages() {
        for russian in ["ru", "ru_RU.UTF-8", "ru-RU", "RU_ua", "ru@latin"] {
            assert_eq!(Language::of_locale(russian), Language::Russian, "{russian}");
        }
        for english in ["", "C", "POSIX", "C.UTF-8", "en_US.UTF-8", "de_DE", "rue"] {
            assert_eq!(Language::of_locale(english), Language::English, "{english}");
        }
    }

    #[test]
    fn the_environment_follows_the_posix_order() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert_eq!(language_from_env(&env(&[])), Language::English);
        assert_eq!(
            language_from_env(&env(&[("LANG", "ru_RU.UTF-8")])),
            Language::Russian
        );
        assert_eq!(
            language_from_env(&env(&[("LANG", "ru_RU.UTF-8"), ("LC_MESSAGES", "en_US")])),
            Language::English
        );
        assert_eq!(
            language_from_env(&env(&[("LC_MESSAGES", "en_US"), ("LC_ALL", "ru_RU")])),
            Language::Russian
        );
        assert_eq!(
            language_from_env(&env(&[("LC_ALL", ""), ("LANG", "ru_RU")])),
            Language::Russian,
            "an empty variable is skipped"
        );
    }

    #[test]
    fn language_choices_round_trip() {
        for (choice, json) in [
            (LanguageChoice::System, "\"system\""),
            (LanguageChoice::English, "\"en\""),
            (LanguageChoice::Russian, "\"ru\""),
        ] {
            assert_eq!(serde_json::to_string(&choice).expect("serialize"), json);
            assert_eq!(
                serde_json::from_str::<LanguageChoice>(json).expect("parse"),
                choice
            );
            assert_eq!(LanguageChoice::from_index(choice.index()), Some(choice));
        }
        assert_eq!(LanguageChoice::from_index(3), None);
        assert_eq!(LanguageChoice::English.resolve(), Language::English);
        assert_eq!(LanguageChoice::Russian.resolve(), Language::Russian);
    }

    #[test]
    fn placeholders_fill_like_slint() {
        assert_eq!(format("{} of {}", &[&1, &"two"]), "1 of two");
        assert_eq!(format("{1} before {0}", &[&"a", &"b"]), "b before a");
        assert_eq!(format("{{}} and {}", &[&7]), "{} and 7");
        assert_eq!(format("{} {}", &[&1]), "1 {}", "a missing argument stays");
        assert_eq!(format("{x} }", &[&1]), "{x} }");
        assert_eq!(format("«{}» — ок", &[&"ё"]), "«ё» — ок");
    }

    #[test]
    fn russian_comes_from_the_catalogue_and_english_is_the_msgid() {
        assert_eq!(translate_in(Language::English, "Pause"), "Pause");
        assert_eq!(translate_in(Language::Russian, "Pause"), "Пауза");
        assert_eq!(
            translate_in(Language::Russian, "not in the catalogue"),
            "not in the catalogue"
        );
        assert!(
            RUSSIAN.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "sorted, unique"
        );
    }

    fn manifest_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    fn files(dir: &Path, extension: &str, out: &mut Vec<PathBuf>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .expect("read source directory")
            .map(|entry| entry.expect("directory entry").path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                files(&path, extension, out);
            } else if path.extension().is_some_and(|ext| ext == extension) {
                out.push(path);
            }
        }
    }

    /// The string literal at the start of `text` (after a `"`), unescaped:
    /// `\n`, `\t`, `\"`, `\\` — the escapes the msgids use in Slint and Rust.
    fn literal(text: &str) -> String {
        let mut out = String::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return out,
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => out.push(other),
                    None => break,
                },
                other => out.push(other),
            }
        }
        panic!("unterminated literal: {text:.60}");
    }

    /// Msgids of `marker` calls (`@tr(` or `tr!(`) whose first argument is a
    /// literal, outside line comments, with the file each first appears in.
    fn msgids(paths: &[PathBuf], marker: &str, out: &mut BTreeMap<String, String>) {
        for path in paths {
            let source = std::fs::read_to_string(path).expect("read source");
            let shown = path
                .strip_prefix(manifest_dir())
                .unwrap_or(path)
                .display()
                .to_string();
            for (at, _) in source.match_indices(marker) {
                // `include_str!(` is not `tr!(`.
                let prefixed = source[..at]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_');
                if prefixed {
                    continue;
                }
                let line_start = source[..at].rfind('\n').map_or(0, |i| i + 1);
                if source[line_start..at].trim_start().starts_with("//") {
                    continue;
                }
                let rest = source[at + marker.len()..].trim_start();
                let Some(rest) = rest.strip_prefix('"') else {
                    continue;
                };
                out.entry(literal(rest)).or_insert_with(|| shown.clone());
            }
        }
    }

    /// Every msgid of the crate: `@tr` in `ui/*.slint` and `tr!` in `src/**/*.rs`.
    fn source_msgids() -> BTreeMap<String, String> {
        let mut slint = Vec::new();
        files(&manifest_dir().join("ui"), "slint", &mut slint);
        let mut rust = Vec::new();
        files(&manifest_dir().join("src"), "rs", &mut rust);
        rust.retain(|path| !path.ends_with("i18n.rs"));
        let mut out = BTreeMap::new();
        msgids(&slint, "@tr(", &mut out);
        msgids(&rust, "tr!(", &mut out);
        out
    }

    fn placeholders(text: &str) -> usize {
        text.replace("{{", "").matches('{').count()
    }

    #[test]
    fn every_msgid_has_a_russian_translation_and_the_catalogue_has_nothing_else() {
        let sources = source_msgids();
        assert!(sources.len() > 300, "the scan found the msgids");
        let catalogue: BTreeMap<&str, &str> = RUSSIAN.iter().copied().collect();
        let untranslated: Vec<String> = sources
            .iter()
            .filter(|(id, _)| {
                catalogue
                    .get(id.as_str())
                    .is_none_or(|s| s.trim().is_empty())
            })
            .map(|(id, file)| format!("  {file}: {id:?}"))
            .collect();
        let used: BTreeSet<&str> = sources.keys().map(String::as_str).collect();
        let unused: Vec<String> = catalogue
            .keys()
            .filter(|id| !used.contains(*id))
            .map(|id| format!("  {id:?}"))
            .collect();
        let mismatched: Vec<String> = catalogue
            .iter()
            .filter(|(id, text)| placeholders(id) != placeholders(text))
            .map(|(id, text)| format!("  {id:?} → {text:?}"))
            .collect();
        assert!(
            untranslated.is_empty() && unused.is_empty() && mismatched.is_empty(),
            "translations/ru/LC_MESSAGES/wlr-gui.po is out of date\n\
             untranslated ({}):\n{}\nnot in the source ({}):\n{}\nplaceholders differ ({}):\n{}",
            untranslated.len(),
            untranslated.join("\n"),
            unused.len(),
            unused.join("\n"),
            mismatched.len(),
            mismatched.join("\n"),
        );
    }
}
