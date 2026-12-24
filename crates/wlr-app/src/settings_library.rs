//! The wallpapers of this machine, as the settings ask for them
//! ([`wlr_config::Library`]): where one is, what it is, and which values its
//! properties take.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    path::{Path, PathBuf},
    rc::Rc,
};

use wlr_config::{Absent, Base, Library, Project, Property, UserPath, UserPaths, WallpaperName};
use wlr_content::{PropertyKind, PropertySchema, PropertyValue, ResolvedProject};
use wlr_control::protocol::{self as wire, Dependency, ProjectKind, RejectionCode};
use wlr_host_env::{
    steam::SteamLibraries,
    wallpapers::{Name, Places},
};

/// Presets of presets followed before the wallpaper is given up, as
/// [`wlr_content::resolve_project`] does.
const MAX_PRESETS: usize = 8;

/// The library of one reading of the settings. Each wallpaper is looked at
/// once, so every question about it gets one answer.
pub(crate) struct SettingsLibrary<'a> {
    steam: &'a SteamLibraries,
    folders: Vec<PathBuf>,
    home: Option<&'a Path>,
    assets: Option<PathBuf>,
    found: RefCell<BTreeMap<WallpaperName, Option<PathBuf>>>,
    read: RefCell<BTreeMap<PathBuf, Read>>,
}

type Read = Result<Rc<Wallpaper>, Absent>;

struct Wallpaper {
    project: Project,
    resolved: ResolvedProject,
}

impl<'a> SettingsLibrary<'a> {
    /// The library `settings` describe, with the Steam libraries found.
    pub(crate) fn new(
        settings: &wlr_config::LibrarySection,
        steam: &'a SteamLibraries,
        home: Option<&'a Path>,
    ) -> Self {
        let folders = settings.folders.iter().flat_map(UserPaths::as_slice);
        let assets = settings.engine_assets.as_ref();
        Self {
            steam,
            folders: folders.filter_map(|path| expanded(path, home)).collect(),
            home,
            assets: assets
                .and_then(|path| expanded(path, home))
                .filter(|directory| directory.is_dir())
                .or_else(|| steam.assets.clone()),
            found: RefCell::default(),
            read: RefCell::default(),
        }
    }

    fn wallpaper(&self, directory: &Path) -> Read {
        if let Some(known) = self.read.borrow().get(directory) {
            return known.clone();
        }
        let read = self.look_at(directory);
        self.read
            .borrow_mut()
            .insert(directory.to_owned(), read.clone());
        read
    }

    fn look_at(&self, directory: &Path) -> Read {
        let mut dependencies = BTreeMap::new();
        let mut base = None;
        let mut next = directory.to_owned();
        while let Some(id) =
            wlr_content::preset_dependency(&next).map_err(|_| Absent::Unreadable)?
        {
            if dependencies.len() == MAX_PRESETS {
                return Err(Absent::Unreadable);
            }
            let name = WallpaperName::parse(&id).ok_or(Absent::Unreadable)?;
            let root = self
                .find(&name)
                .ok_or_else(|| Absent::BaseNotFound(name.clone()))?;
            if dependencies.insert(id, root.clone()).is_some() {
                return Err(Absent::Unreadable);
            }
            base = Some(Base {
                name,
                directory: root.clone(),
            });
            next = root;
        }
        let resolved = wlr_content::resolve_project(directory, &dependencies)
            .map_err(|_| Absent::Unreadable)?;
        let kind = resolved.project().kind();
        let speeds = crate::playback_rate::range(kind).ok();
        let project = Project {
            kind: match kind {
                wlr_content::ProjectKind::Scene => ProjectKind::Scene,
                wlr_content::ProjectKind::Video => ProjectKind::Video,
                wlr_content::ProjectKind::Web => ProjectKind::Web,
                _ => ProjectKind::Unsupported,
            },
            base,
            speeds: speeds.map(|(lowest, highest)| lowest..=highest),
            dependencies: dependencies
                .into_iter()
                .map(|(id, root)| Dependency { id, root })
                .collect(),
            assets: self.assets.clone(),
        };
        Ok(Rc::new(Wallpaper { project, resolved }))
    }
}

impl Library for SettingsLibrary<'_> {
    fn find(&self, name: &WallpaperName) -> Option<PathBuf> {
        if let Some(known) = self.found.borrow().get(name) {
            return known.clone();
        }
        let places = Places {
            steam: self.steam,
            folders: &self.folders,
            home: self.home,
        };
        let asked = match name {
            WallpaperName::Workshop(number) => Name::Workshop(number.get()),
            WallpaperName::Folder(folder) => Name::Folder(folder.as_str()),
            WallpaperName::Path(path) => Name::Path(path.as_str()),
        };
        let found = places.find(asked).ok();
        let found = found.and_then(|directory| directory.canonicalize().ok());
        self.found.borrow_mut().insert(name.clone(), found.clone());
        found
    }

    fn project(&self, directory: &Path) -> Result<Project, Absent> {
        Ok(self.wallpaper(directory)?.project.clone())
    }

    fn property(
        &self,
        directory: &Path,
        name: &str,
        value: &Property,
    ) -> Result<wire::PropertyValue, RejectionCode> {
        let wallpaper = self
            .wallpaper(directory)
            .map_err(|_| RejectionCode::NotSupported)?;
        let schema = wallpaper.resolved.properties().schema(name);
        let schema = schema.ok_or(RejectionCode::UnknownProperty)?;
        let value = typed(&schema, value)?;
        schema.validate(&value).map_err(|error| code(error.code))?;
        Ok(crate::config::property_to_wire(&value))
    }
}

/// `written` as the kind of value the wallpaper takes. The option `1` is not
/// the option `"1"`, and a number in quotes is not a number.
fn typed(schema: &PropertySchema, written: &Property) -> Result<PropertyValue, RejectionCode> {
    use wlr_content::ComboValue;
    Ok(match (&schema.kind, written) {
        (PropertyKind::Bool, Property::Switch(on)) => PropertyValue::Bool(*on),
        (PropertyKind::Slider, Property::Number(number)) => PropertyValue::Number(number.get()),
        (PropertyKind::Combo, Property::Number(number)) => {
            PropertyValue::Combo(ComboValue::Number(number.get()))
        }
        (PropertyKind::Combo, Property::Text(text)) => {
            PropertyValue::Combo(ComboValue::Text(text.clone()))
        }
        (PropertyKind::Color | PropertyKind::TextInput, Property::Text(text)) => {
            schema.parse_text(text).map_err(|error| code(error.code))?
        }
        (
            PropertyKind::Bool
            | PropertyKind::Slider
            | PropertyKind::Combo
            | PropertyKind::Color
            | PropertyKind::TextInput,
            _,
        ) => return Err(RejectionCode::TypeMismatch),
        _ => return Err(RejectionCode::NotSupported),
    })
}

fn code(code: wlr_content::RejectionCode) -> RejectionCode {
    match code {
        wlr_content::RejectionCode::UnknownProperty => RejectionCode::UnknownProperty,
        wlr_content::RejectionCode::TypeMismatch => RejectionCode::TypeMismatch,
        wlr_content::RejectionCode::OutOfRange => RejectionCode::OutOfRange,
        wlr_content::RejectionCode::NoSuchOption => RejectionCode::NoSuchOption,
        wlr_content::RejectionCode::UnknownPreset => RejectionCode::UnknownPreset,
        wlr_content::RejectionCode::NotSupported => RejectionCode::NotSupported,
    }
}

fn expanded(path: &UserPath, home: Option<&Path>) -> Option<PathBuf> {
    match path.as_str().strip_prefix("~/") {
        Some(rest) => Some(home?.join(rest)),
        None => Some(PathBuf::from(path.as_str())),
    }
}

#[cfg(test)]
#[path = "settings_library_tests.rs"]
mod tests;
