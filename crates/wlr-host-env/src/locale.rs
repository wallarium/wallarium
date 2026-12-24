//! The language of the system's messages.

/// A language the product speaks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Language {
    /// English, the default.
    #[default]
    English,
    /// Russian.
    Russian,
}

impl Language {
    /// Every language, the default first.
    pub const ALL: [Self; 2] = [Self::English, Self::Russian];

    /// Two-letter code: `en`, `ru`.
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

#[cfg(test)]
mod tests {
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
}
