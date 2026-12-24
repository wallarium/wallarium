//! A person's settings (`config.toml`): reading, problems with their place,
//! edits, and the file they are in.
//!
//! The crate looks for no wallpapers, decides nothing about what is shown and
//! builds no sentences: a [`Problem`] carries a code and parameters, and the
//! program that shows it chooses the words (decision `architecture/one-settings-file`).
//!
//! - [`read`] returns the valid settings and every problem of the text.
//! - [`edit`] changes single keys and leaves every other byte as it was.
//! - `SettingsFile` reads the file and edits it without losing what the person
//!   saves at the same time (Unix).
//! - [`Monitor`] answers which values act on a monitor, where a choice for it
//!   is written, and what its section is called.

mod edit;
#[cfg(unix)]
mod file;
mod monitor;
mod names;
mod problem;
mod read;
mod settings;
mod syntax;
mod value;

pub use edit::{Change, edit};
#[cfg(unix)]
pub use file::{ReadError, SettingsFile, UpdateError};
pub use monitor::{Effective, EffectiveMonitor, Monitor, Source, place_choice, unmatched_hint};
pub use names::{FolderName, MonitorName, OneMonitor, Shown, UserPath, WallpaperName};
pub use problem::{Expected, Place, Problem, ProblemKind, Severity};
pub use read::{MAX_BYTES, Reading, read};
pub use settings::{
    IdleAfter, InputSection, InputSetting, KeepRecent, KeepRecentFor, LibrarySection,
    LibrarySetting, MonitorSection, MonitorSetting, PerformanceSection, PerformanceSetting,
    PowerSection, PowerSetting, SectionKind, Settings, SoundSection, SoundSetting, Wallpaper,
    WallpaperSection, WallpaperSetting, WindowSection, WindowSetting,
};
pub use value::{
    Finite, Fps, Language, Name, Property, Rule, Seconds, Theme, UserPaths, Whole, duration_text,
};

#[cfg(test)]
mod tests;
