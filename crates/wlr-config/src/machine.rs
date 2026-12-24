//! What the settings are applied to: the monitors and wallpapers of a machine.

use std::{
    ops::RangeInclusive,
    path::{Path, PathBuf},
};

use wlr_control::protocol::{Dependency, PlaybackRate, ProjectKind, PropertyValue, RejectionCode};

use crate::{
    monitor::Monitor,
    names::WallpaperName,
    settings::{Settings, Wallpaper, WallpaperSetting},
    value::Property,
};

/// A machine, as far as the settings are concerned.
#[derive(Clone, Copy)]
pub struct Machine<'a> {
    /// The monitors plugged in now.
    pub connected: &'a [Monitor],
    /// Every monitor the machine has seen, the connected ones included.
    pub known: &'a [Monitor],
    /// Its wallpapers. Built from `[library]` of the same settings.
    pub library: &'a dyn Library,
}

/// The wallpapers of a machine. The same question has the same answer for as
/// long as one [`Machine`] is used.
pub trait Library {
    /// The directory of the wallpaper called `name`, canonical: two names of
    /// one wallpaper lead to the same path.
    fn find(&self, name: &WallpaperName) -> Option<PathBuf>;

    /// The wallpaper in a directory from [`Self::find`].
    ///
    /// # Errors
    ///
    /// It is there and cannot be shown.
    fn project(&self, directory: &Path) -> Result<Project, Absent>;

    /// `value` as the type the wallpaper gives its property `name`.
    ///
    /// # Errors
    ///
    /// No such property, or the value does not fit it.
    fn property(
        &self,
        directory: &Path,
        name: &str,
        value: &Property,
    ) -> Result<PropertyValue, RejectionCode>;
}

/// What the settings need to know about a wallpaper.
#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    /// Its kind; that of the base for a preset.
    pub kind: ProjectKind,
    /// The wallpaper a preset changes.
    pub base: Option<Base>,
    /// Speeds it can play at; `None`: only its own.
    pub speeds: Option<RangeInclusive<PlaybackRate>>,
    /// The projects a preset is laid over: its own base first, the wallpaper
    /// last.
    pub dependencies: Vec<Dependency>,
    /// Wallpaper Engine assets, if it needs them.
    pub assets: Option<PathBuf>,
}

/// The wallpaper a preset changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    /// Its name.
    pub name: WallpaperName,
    /// Its directory, canonical.
    pub directory: PathBuf,
}

/// Why a wallpaper cannot be shown on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Absent {
    /// It is not here.
    NotFound,
    /// It is a preset, and the wallpaper it changes is not here.
    BaseNotFound(WallpaperName),
    /// The engine does not run such wallpapers; why not (English).
    Unsupported(String),
    /// It is damaged; how (English).
    Broken(String),
}

impl Project {
    /// Whether the key does anything for this wallpaper.
    pub(crate) fn heeds(&self, setting: &WallpaperSetting) -> bool {
        match setting {
            WallpaperSetting::Speed(Some(speed)) => {
                speed.is_normal()
                    || self
                        .speeds
                        .as_ref()
                        .is_some_and(|speeds| speeds.contains(speed))
            }
            WallpaperSetting::Timezone(Some(_)) | WallpaperSetting::Renderer(Some(_)) => {
                self.kind == ProjectKind::Web
            }
            WallpaperSetting::VideoColor(Some(_)) => self.kind == ProjectKind::Video,
            _ => true,
        }
    }
}

/// Whether the key is about sound, which a preset shares with its base
/// (decision `audio/sound-belongs-to-wallpaper`).
pub(crate) fn is_sound(setting: &WallpaperSetting) -> bool {
    match setting {
        WallpaperSetting::Volume(_)
        | WallpaperSetting::Muted(_)
        | WallpaperSetting::Speaker(_)
        | WallpaperSetting::ReactToSound(_)
        | WallpaperSetting::ListenTo(_) => true,
        WallpaperSetting::Speed(_)
        | WallpaperSetting::Mouse(_)
        | WallpaperSetting::Timezone(_)
        | WallpaperSetting::Renderer(_)
        | WallpaperSetting::VideoColor(_)
        | WallpaperSetting::FramePacing(_) => false,
    }
}

impl Machine<'_> {
    /// The known monitor on `connector`.
    pub(crate) fn monitor(&self, connector: &str) -> Option<&Monitor> {
        self.known
            .iter()
            .find(|monitor| monitor.connector() == connector)
    }

    /// Whether both names mean one wallpaper.
    pub(crate) fn same_wallpaper(&self, a: &WallpaperName, b: &WallpaperName) -> bool {
        a == b || {
            let found = self.library.find(a);
            found.is_some() && found == self.library.find(b)
        }
    }

    /// The sections about the wallpaper called `name`, in the order of their
    /// names. The first one acts, whatever a monitor or a request calls the
    /// wallpaper: otherwise its sound would depend on which monitor asks, and a
    /// change could go into a section that does not act.
    pub(crate) fn sections<'s>(
        &self,
        settings: &'s Settings,
        name: &WallpaperName,
    ) -> Vec<(&'s WallpaperName, &'s Wallpaper)> {
        settings
            .wallpapers
            .iter()
            .filter(|(section, _)| self.same_wallpaper(section, name))
            .collect()
    }

    /// The section a value for the wallpaper called `name` is written into.
    pub(crate) fn section_name(&self, settings: &Settings, name: &WallpaperName) -> WallpaperName {
        self.sections(settings, name)
            .first()
            .map_or(name, |(section, _)| section)
            .clone()
    }
}
