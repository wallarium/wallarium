//! A person's settings (`config.toml`): reading, problems with their place,
//! edits, the file they are in, and what they ask for on each monitor.
//!
//! The crate looks for no wallpapers, does not decide when something is shown
//! and builds no sentences: a [`Problem`] carries a code and parameters, and the
//! program that shows it chooses the words (decision `architecture/one-settings-file`).
//!
//! - [`read`] returns the valid settings and every problem of the text.
//! - [`edit`] changes single keys and leaves every other byte as it was.
//! - `SettingsFile` reads the file and edits it without losing what the person
//!   saves at the same time (Unix).
//! - [`Monitor`] answers which values act on a monitor and what its section is
//!   called.
//! - [`resolve`] turns settings into assignments for a [`Machine`].
//! - [`monitor_keys`] and its like spell what a program holds as keys of the file.
//! - [`read_change`] reads a request; [`Choice`] knows where a value for certain
//!   monitors is written.

mod choice;
mod edit;
#[cfg(unix)]
mod file;
#[cfg(not(unix))]
#[path = "file_unsupported.rs"]
mod file;
mod file_error;
mod keys;
mod later;
mod machine;
mod monitor;
mod names;
mod problem;
mod read;
mod request;
mod resolve;
mod settings;
mod syntax;
mod value;

pub use choice::{Choice, Chosen};
pub use edit::{Change, edit};
pub use file::SettingsFile;
pub use file_error::{Busy, ReadError, UpdateError};
pub use keys::{monitor_keys, property_key, service_keys, sound_keys, wallpaper_keys};
pub use later::overrides;
pub use machine::{Absent, Base, Library, Machine, Project};
pub use monitor::{Effective, EffectiveMonitor, Monitor, Source, unmatched_hint};
pub use names::{FolderName, MonitorName, OneMonitor, Shown, UserPath, WallpaperName};
pub use problem::{Expected, Place, Problem, ProblemKind, Severity};
pub use read::{MAX_BYTES, Reading, read};
pub use request::{Refusal, RefusalKind, Wanted, read_change};
pub use resolve::{Planned, Remark, RemarkKind, Resolved, Sound, resolve};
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
