//! The sections of the file and their keys. One table per section: the reader,
//! the hints of the errors and the edits all follow it.

use std::collections::BTreeMap;

use toml_edit::{Item, Value};
use wlr_control::protocol::{
    Fit, IdlePolicy, PlaybackRate, Position, PresentationMode, RecentWallpapers, VideoColor,
    WebRendererPolicy,
};

use crate::{
    names::{MonitorName, OneMonitor, Shown, UserPath, WallpaperName},
    problem::Expected,
    value::{Fps, Language, Name, Property, Rule, Seconds, Setting, Theme, UserPaths, Whole},
};

/// Time without input before the idle rule acts, within the service's limits.
pub type IdleAfter =
    Seconds<{ *IdlePolicy::AFTER_S_RANGE.start() }, { *IdlePolicy::AFTER_S_RANGE.end() }>;
/// Number of recent wallpapers kept ready, within the service's limits.
pub type KeepRecent =
    Whole<{ *RecentWallpapers::KEEP_RANGE.start() }, { *RecentWallpapers::KEEP_RANGE.end() }>;
/// How long they are kept, within the service's limits.
pub type KeepRecentFor =
    Seconds<{ *RecentWallpapers::FOR_S_RANGE.start() }, { *RecentWallpapers::FOR_S_RANGE.end() }>;

macro_rules! section {
    ($(#[$meta:meta])* $section:ident, $setting:ident {
        $($(#[$key_meta:meta])* $key:ident $variant:ident: $ty:ty,)*
    }) => {
        $(#[$meta])*
        ///
        /// An absent key means the default.
        #[derive(Debug, Clone, Default, PartialEq)]
        pub struct $section {
            $($(#[$key_meta])* pub $key: Option<$ty>,)*
        }

        /// One key of the section with its new value; `None` removes the key.
        #[derive(Debug, Clone, PartialEq)]
        pub enum $setting {
            $($(#[$key_meta])* $variant(Option<$ty>),)*
        }

        impl $section {
            pub(crate) const KEYS: &'static [&'static str] = &[$(stringify!($key)),*];

            /// Takes the value of a key of [`Self::KEYS`].
            pub(crate) fn take(&mut self, key: &str, item: &Item) -> Result<(), Expected> {
                match $setting::of(key, Some(item))? {
                    $($setting::$variant(value) => self.$key = value,)*
                }
                Ok(())
            }

            /// The keys that have a value here.
            pub fn given(&self) -> impl Iterator<Item = $setting> + '_ {
                [$(self.$key.as_ref().map(|value| $setting::$variant(Some(value.clone()))),)*]
                    .into_iter()
                    .flatten()
            }

            /// Whether the key of `setting` has a value here.
            pub fn has(&self, setting: &$setting) -> bool {
                match setting {
                    $($setting::$variant(_) => self.$key.is_some(),)*
                }
            }
        }

        impl $setting {
            /// The key of the section called `key`, one of its `KEYS`, with
            /// the value `item` means; without an item the key is cleared.
            pub(crate) fn of(key: &str, item: Option<&Item>) -> Result<Self, Expected> {
                match key {
                    $(stringify!($key) => {
                        Ok(Self::$variant(item.map(read_item).transpose()?))
                    })*
                    _ => unreachable!("the caller checks the key against KEYS"),
                }
            }

            /// The same key without a value.
            pub fn cleared(&self) -> Self {
                match self {
                    $(Self::$variant(_) => Self::$variant(None),)*
                }
            }

            /// The key.
            pub fn key(&self) -> &'static str {
                match self {
                    $(Self::$variant(_) => stringify!($key),)*
                }
            }

            pub(crate) fn value(&self) -> Option<Value> {
                match self {
                    $(Self::$variant(value) => value.as_ref().map(Setting::write),)*
                }
            }

            /// Whether `item` already means this value.
            pub(crate) fn is(&self, item: &Item) -> bool {
                match self {
                    $(Self::$variant(value) => read_item(item).ok() == *value,)*
                }
            }
        }
    };
}

pub(crate) fn read_item<T: Setting>(item: &Item) -> Result<T, Expected> {
    item.as_value().and_then(T::read).ok_or(T::EXPECTED)
}

section! {
    /// `[monitor.…]`.
    MonitorSection, MonitorSetting {
        /// What to show.
        wallpaper Wallpaper: Shown,
        /// Frame rate.
        fps Fps: Fps,
        /// While windows cover the wallpaper.
        when_covered WhenCovered: Rule,
        /// While a fullscreen window covers it.
        when_fullscreen WhenFullscreen: Rule,
        /// How the picture fills the screen.
        fit Fit: Fit,
        /// Which part of a cropped picture stays visible.
        position Position: Position,
    }
}

section! {
    /// Keys of `[wallpaper.…]` that are the same on every monitor.
    WallpaperSection, WallpaperSetting {
        /// Volume in percent.
        volume Volume: Whole<0, 100>,
        /// No sound.
        muted Muted: bool,
        /// Sound device that plays it.
        speaker Speaker: Name,
        /// Whether the picture follows sound.
        react_to_sound ReactToSound: bool,
        /// Sound device the picture follows.
        listen_to ListenTo: Name,
        /// Playback speed.
        speed Speed: PlaybackRate,
        /// Whether it sees the mouse.
        mouse Mouse: bool,
        /// Time zone of a web wallpaper.
        timezone Timezone: Name,
        /// Browser drawing of a web wallpaper.
        renderer Renderer: WebRendererPolicy,
        /// Where video colours are converted.
        video_color VideoColor: VideoColor,
        /// Frame pacing.
        frame_pacing FramePacing: PresentationMode,
    }
}

section! {
    /// `[power]`.
    PowerSection, PowerSetting {
        /// Whether the rules act at all.
        automatic Automatic: bool,
        /// While nobody uses the computer.
        when_idle WhenIdle: Rule,
        /// How long until that.
        idle_after IdleAfter: IdleAfter,
        /// While the session is locked.
        when_locked WhenLocked: Rule,
        /// On battery.
        on_battery OnBattery: Rule,
    }
}

section! {
    /// `[sound]`.
    SoundSection, SoundSetting {
        /// Silence while another application plays.
        mute_when_other_apps_play MuteWhenOtherAppsPlay: bool,
    }
}

section! {
    /// `[input]`.
    InputSection, InputSetting {
        /// Whether wallpapers may see the mouse.
        mouse Mouse: bool,
    }
}

section! {
    /// `[performance]`.
    PerformanceSection, PerformanceSetting {
        /// One process for identical wallpapers.
        share_identical ShareIdentical: bool,
        /// Recent wallpapers kept ready.
        keep_recent KeepRecent: KeepRecent,
        /// How long they are kept.
        keep_recent_for KeepRecentFor: KeepRecentFor,
    }
}

section! {
    /// `[library]`.
    LibrarySection, LibrarySetting {
        /// Folders with wallpapers.
        folders Folders: UserPaths,
        /// Folders left out of the catalogue.
        skip_folders SkipFolders: UserPaths,
        /// Wallpaper Engine assets.
        engine_assets EngineAssets: UserPath,
    }
}

section! {
    /// `[window]`.
    WindowSection, WindowSetting {
        /// Colour theme.
        theme Theme: Theme,
        /// Language.
        language Language: Language,
        /// Text size in percent.
        text_size TextSize: Whole<90, 130>,
        /// Check in the background which wallpapers are supported.
        check_in_background CheckInBackground: bool,
    }
}

/// `[wallpaper.…]` as a whole.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Wallpaper {
    /// The same on every monitor.
    pub common: WallpaperSection,
    /// `[wallpaper.….properties]`.
    pub properties: BTreeMap<String, Property>,
    /// `[wallpaper.….on.….properties]`: differences on one monitor.
    pub on: BTreeMap<OneMonitor, BTreeMap<String, Property>>,
}

/// Everything the file says. Values that did not fit are absent.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    /// `[monitor.…]`.
    pub monitors: BTreeMap<MonitorName, MonitorSection>,
    /// `[wallpaper.…]`.
    pub wallpapers: BTreeMap<WallpaperName, Wallpaper>,
    /// `[power]`.
    pub power: PowerSection,
    /// `[sound]`.
    pub sound: SoundSection,
    /// `[input]`.
    pub input: InputSection,
    /// `[performance]`.
    pub performance: PerformanceSection,
    /// `[library]`.
    pub library: LibrarySection,
    /// `[window]`.
    pub window: WindowSection,
}

/// A kind of section: which keys it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionKind {
    /// `[monitor.…]`.
    Monitor,
    /// `[wallpaper.…]`.
    Wallpaper,
    /// `[wallpaper.….on.…]`.
    WallpaperOn,
    /// `[power]`.
    Power,
    /// `[sound]`.
    Sound,
    /// `[input]`.
    Input,
    /// `[performance]`.
    Performance,
    /// `[library]`.
    Library,
    /// `[window]`.
    Window,
}

impl SectionKind {
    /// Kinds found at the top of the file.
    pub(crate) const TOP: [Self; 8] = [
        Self::Monitor,
        Self::Wallpaper,
        Self::Power,
        Self::Sound,
        Self::Input,
        Self::Performance,
        Self::Library,
        Self::Window,
    ];

    /// Names of the kinds found at the top of the file, in the same order.
    pub const TOP_NAMES: [&'static str; 8] = [
        "monitor",
        "wallpaper",
        "power",
        "sound",
        "input",
        "performance",
        "library",
        "window",
    ];

    /// The kind called `name` at the top of the file.
    pub(crate) fn of_name(name: &str) -> Option<Self> {
        let index = Self::TOP_NAMES.iter().position(|known| *known == name)?;
        Some(Self::TOP[index])
    }

    /// Every key and subsection it takes.
    pub fn keys(self) -> &'static [&'static str] {
        match self {
            Self::Monitor => MonitorSection::KEYS,
            Self::Wallpaper => WALLPAPER_KEYS,
            Self::WallpaperOn => &[PROPERTIES],
            Self::Power => PowerSection::KEYS,
            Self::Sound => SoundSection::KEYS,
            Self::Input => InputSection::KEYS,
            Self::Performance => PerformanceSection::KEYS,
            Self::Library => LibrarySection::KEYS,
            Self::Window => WindowSection::KEYS,
        }
    }
}

/// Subsection with the wallpaper's own properties.
pub(crate) const PROPERTIES: &str = "properties";
/// Subsection with differences per monitor.
pub(crate) const ON: &str = "on";

/// [`WallpaperSection::KEYS`] and the two subsections.
const WALLPAPER_KEYS: &[&str] = &{
    let keys = WallpaperSection::KEYS;
    let mut all = [PROPERTIES; WallpaperSection::KEYS.len() + 2];
    let mut index = 0;
    while index < keys.len() {
        all[index] = keys[index];
        index += 1;
    }
    all[keys.len()] = ON;
    all
};
