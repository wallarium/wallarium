//! The application's settings in the person's file: `[window]` and `[library]`
//! of `config.toml` (decision `architecture/one-settings-file`). The rest of
//! the file is the service's; each key has one writer.

use std::path::{Path, PathBuf};

use wlr_config::{
    Change, Language, LibrarySetting, Settings, Theme, UserPath, UserPaths, Whole, WindowSetting,
};

use crate::{
    a11y::{FontScale, ThemeChoice},
    i18n::LanguageChoice,
};

/// Most folders of one list.
pub const MAX_FOLDERS: usize = UserPaths::MAX;

/// The settings the application uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prefs {
    /// Extra folders scanned for projects.
    pub library_folders: Vec<PathBuf>,
    /// Steam sources (Workshop, `myprojects`) the user switched off.
    pub disabled_sources: Vec<PathBuf>,
    /// Wallpaper Engine assets chosen by hand; `None` uses the ones found in Steam.
    pub assets_dir: Option<PathBuf>,
    /// Interface language of the picker and the tray.
    pub language: LanguageChoice,
    /// Colour theme of the picker.
    pub theme: ThemeChoice,
    /// Font scale of the picker, 90–130 %.
    pub font_scale: FontScale,
    /// Inspect the whole library in the background to show support badges.
    pub prefetch_verdicts: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            library_folders: Vec::new(),
            disabled_sources: Vec::new(),
            assets_dir: None,
            language: LanguageChoice::System,
            theme: ThemeChoice::System,
            font_scale: FontScale::NORMAL,
            prefetch_verdicts: true,
        }
    }
}

impl Prefs {
    /// What `settings` say; `~/` is `home`.
    pub fn of(settings: &Settings, home: Option<&Path>) -> Self {
        let paths = |paths: &Option<UserPaths>| {
            let paths = paths.iter().flat_map(UserPaths::as_slice);
            paths.filter_map(|path| from_file(path, home)).collect()
        };
        let (library, window) = (&settings.library, &settings.window);
        Self {
            library_folders: paths(&library.folders),
            disabled_sources: paths(&library.skip_folders),
            assets_dir: library
                .engine_assets
                .as_ref()
                .and_then(|path| from_file(path, home)),
            language: match window.language {
                None | Some(Language::System) => LanguageChoice::System,
                Some(Language::English) => LanguageChoice::English,
                Some(Language::Russian) => LanguageChoice::Russian,
            },
            theme: match window.theme {
                None | Some(Theme::System) => ThemeChoice::System,
                Some(Theme::Light) => ThemeChoice::Light,
                Some(Theme::Dark) => ThemeChoice::Dark,
            },
            font_scale: window.text_size.map_or(FontScale::NORMAL, |size| {
                FontScale::nearest(size.get().into())
            }),
            prefetch_verdicts: window.check_in_background.unwrap_or(true),
        }
    }

    /// The edits that turn `before` into these settings. A default is not
    /// written, and what did not change is not touched.
    pub fn changes_since(&self, before: &Self, home: Option<&Path>) -> Vec<Change> {
        let paths = |paths: &[PathBuf]| {
            let paths: Vec<_> = paths
                .iter()
                .filter_map(|path| to_file(path, home))
                .collect();
            (!paths.is_empty()).then(|| UserPaths::new(paths)).flatten()
        };
        let mut changes = Vec::new();
        if self.library_folders != before.library_folders {
            let folders = LibrarySetting::Folders(paths(&self.library_folders));
            changes.push(Change::Library(folders));
        }
        if self.disabled_sources != before.disabled_sources {
            let skipped = LibrarySetting::SkipFolders(paths(&self.disabled_sources));
            changes.push(Change::Library(skipped));
        }
        if self.assets_dir != before.assets_dir {
            let assets = self.assets_dir.as_deref();
            let assets = assets.and_then(|path| to_file(path, home));
            changes.push(Change::Library(LibrarySetting::EngineAssets(assets)));
        }
        if self.language != before.language {
            changes.push(Change::Window(WindowSetting::Language(
                match self.language {
                    LanguageChoice::System => None,
                    LanguageChoice::English => Some(Language::English),
                    LanguageChoice::Russian => Some(Language::Russian),
                },
            )));
        }
        if self.theme != before.theme {
            changes.push(Change::Window(WindowSetting::Theme(match self.theme {
                ThemeChoice::System => None,
                ThemeChoice::Light => Some(Theme::Light),
                ThemeChoice::Dark => Some(Theme::Dark),
            })));
        }
        if self.font_scale != before.font_scale {
            let size = Some(self.font_scale).filter(|scale| *scale != FontScale::NORMAL);
            let size = size.and_then(|scale| Whole::new(scale.percent().into()));
            changes.push(Change::Window(WindowSetting::TextSize(size)));
        }
        if self.prefetch_verdicts != before.prefetch_verdicts {
            let check = (!self.prefetch_verdicts).then_some(false);
            changes.push(Change::Window(WindowSetting::CheckInBackground(check)));
        }
        changes
    }

    /// Whether the Steam source at `path` is switched on.
    pub fn source_enabled(&self, path: &Path) -> bool {
        !self.disabled_sources.iter().any(|p| p == path)
    }

    /// Switches a Steam source on or off; `true` when this changed anything.
    pub fn set_source_enabled(&mut self, path: &Path, enabled: bool) -> bool {
        let listed = !self.source_enabled(path);
        match (enabled, listed) {
            (true, true) => {
                self.disabled_sources.retain(|p| p != path);
                true
            }
            (false, false) if fits_file(path) && self.disabled_sources.len() < MAX_FOLDERS => {
                self.disabled_sources.push(path.to_path_buf());
                true
            }
            _ => false,
        }
    }

    /// Adds an absolute folder; `false` if the file cannot name it, it is
    /// already listed or the list is full.
    pub fn add_folder(&mut self, folder: PathBuf) -> bool {
        if !fits_file(&folder)
            || self.library_folders.contains(&folder)
            || self.library_folders.len() >= MAX_FOLDERS
        {
            return false;
        }
        self.library_folders.push(folder);
        true
    }
}

/// What the settings file says, and what it will say once everything sent is
/// written. The next change is told apart from the latter: two quick clicks
/// come before the first one is in the file.
#[derive(Debug, Clone, Default)]
pub struct Ledger {
    seen: Prefs,
    sent: Prefs,
}

impl Ledger {
    /// The file says `prefs`, with everything sent in it.
    pub fn seen(&mut self, prefs: Prefs) {
        self.sent = prefs.clone();
        self.seen = prefs;
    }

    /// What to send for the file to say `now`.
    pub fn send(&mut self, now: &Prefs, home: Option<&Path>) -> Vec<Change> {
        let changes = now.changes_since(&self.sent, home);
        self.sent = now.clone();
        changes
    }

    /// Nothing of what was sent is in the file: the next change says it again.
    pub fn refused(&mut self) {
        self.sent = self.seen.clone();
    }
}

fn from_file(path: &UserPath, home: Option<&Path>) -> Option<PathBuf> {
    match path.as_str().strip_prefix("~/") {
        Some(rest) => Some(home?.join(rest)),
        None => Some(PathBuf::from(path.as_str())),
    }
}

/// Under the home directory a path starts with `~/`, so that the file means the
/// same on another machine.
fn to_file(path: &Path, home: Option<&Path>) -> Option<UserPath> {
    let below = home.and_then(|home| path.strip_prefix(home).ok());
    UserPath::new(match below {
        Some(rest) => format!("~/{}", rest.to_str()?),
        None => path.to_str()?.to_owned(),
    })
}

/// Whether the file can hold `path`: absolute, in Unicode, on one line.
pub fn fits_file(path: &Path) -> bool {
    path.is_absolute() && to_file(path, None).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/home/u";

    fn of(text: &str) -> Prefs {
        let settings = wlr_config::read(text.as_bytes()).settings.unwrap();
        Prefs::of(&settings, Some(Path::new(HOME)))
    }

    #[test]
    fn everything_goes_into_the_file_and_comes_back() {
        let mut prefs = Prefs::default();
        assert_eq!(of(""), prefs);
        assert!(prefs.add_folder("/home/u/Обои".into()));
        assert!(prefs.add_folder("/mnt/x".into()));
        assert!(!prefs.add_folder("/mnt/x".into()) && !prefs.add_folder("rel".into()));
        assert!(prefs.set_source_enabled(Path::new("/s/431960"), false));
        prefs.assets_dir = Some("/home/u/assets".into());
        prefs.language = LanguageChoice::Russian;
        prefs.theme = ThemeChoice::Light;
        prefs.font_scale = FontScale::nearest(120.0);
        prefs.prefetch_verdicts = false;

        let home = Some(Path::new(HOME));
        let changes = prefs.changes_since(&Prefs::default(), home);
        let mine = "[monitor.any]\nfps = 60 # часто\n";
        let text = wlr_config::edit(mine, &changes).unwrap();
        assert!(text.starts_with(mine), "{text}");
        assert!(text.contains("\"~/Обои\", \"/mnt/x\""), "{text}");
        assert_eq!(of(&text), prefs, "{text}");
        assert_eq!(prefs.changes_since(&prefs, home), []);

        // The defaults leave nothing behind.
        let back = Prefs::default().changes_since(&prefs, home);
        assert_eq!(
            wlr_config::edit(&text, &back).unwrap().trim_end(),
            mine.trim_end()
        );
    }

    #[test]
    fn the_last_of_two_quick_clicks_stays() {
        let mut ledger = Ledger::default();
        ledger.seen(of("[window]\ntheme = \"dark\"\n"));
        let click = |ledger: &mut Ledger, theme| {
            let now = Prefs {
                theme,
                ..Prefs::default()
            };
            ledger.send(&now, None)
        };
        let theme = |theme| vec![Change::Window(WindowSetting::Theme(theme))];
        assert_eq!(
            click(&mut ledger, ThemeChoice::Light),
            theme(Some(Theme::Light))
        );
        // Before the first is written.
        assert_eq!(
            click(&mut ledger, ThemeChoice::Dark),
            theme(Some(Theme::Dark))
        );
        assert_eq!(click(&mut ledger, ThemeChoice::Dark), []);
        ledger.refused();
        assert_eq!(click(&mut ledger, ThemeChoice::System), theme(None));
    }

    #[test]
    fn only_what_changed_is_written() {
        let before = of("[window]\ntheme = \"dark\"\ntext_size = 111\n");
        let mut after = before.clone();
        after.language = LanguageChoice::English;
        let changes = after.changes_since(&before, None);
        assert_eq!(
            changes.len(),
            1,
            "the odd size stays as the person wrote it"
        );
    }

    #[test]
    fn steam_sources_switch_off_and_on() {
        let mut prefs = Prefs::default();
        let source = Path::new("/s/431960");
        assert!(prefs.source_enabled(source));
        assert!(prefs.set_source_enabled(source, false) && !prefs.source_enabled(source));
        assert!(!prefs.set_source_enabled(source, false), "already off");
        assert!(prefs.set_source_enabled(source, true) && prefs.source_enabled(source));
        assert!(!prefs.set_source_enabled(Path::new("rel"), false));
    }

    /// The same text gives the service the same folders (`settings_library_tests`
    /// of the engine).
    #[test]
    fn folders_come_from_the_settings_file() {
        let read = wlr_config::read(b"[library]\nfolders = [\"~/Wallpapers\"]\n");
        let prefs = Prefs::of(&read.settings.expect("TOML"), Some(Path::new("/home/u")));
        assert_eq!(prefs.library_folders, [Path::new("/home/u/Wallpapers")]);
    }
}
