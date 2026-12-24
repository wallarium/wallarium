//! `change` of the stand-in: the settings are a text in memory, and `wlr-config`
//! reads, edits and applies it as the service does. Only the library is simple.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use serde_json::Value;
use wlr_config::{
    Absent, Base, Library, Machine, Monitor, OneMonitor, Project, Property, Refusal, Resolved,
    WallpaperName, Wanted, edit, monitor_keys, property_key, read, read_change, resolve,
    service_keys, sound_keys, wallpaper_keys,
};
use wlr_control::protocol::{
    Assignment, ComboValue, Dependency, DesktopMode, ErrorBody, ErrorCode, ManagerSettings,
    MonitorsChange, OutputInfo, PlaybackRate, PlaybackRateSupport, PropertyKind, PropertyValue,
    RejectionCode, SettingsChange, Verdict, WallpaperAudio, WallpaperChange, WithoutEffect,
};
use wlr_gui::{catalog::project::read_project, wallpaper_audio::key_of};
use wlr_host_env::{
    steam::SteamLibraries,
    wallpapers::{Name, Places},
};

/// Where the stand-in looks for wallpapers.
#[derive(Default)]
pub(crate) struct Folders {
    pub(crate) steam: SteamLibraries,
    pub(crate) own: Vec<PathBuf>,
    pub(crate) home: Option<PathBuf>,
}

impl Folders {
    fn places(&self) -> Places<'_> {
        Places {
            steam: &self.steam,
            folders: &self.own,
            home: self.home.as_deref(),
        }
    }

    /// What the settings call the wallpaper of `assignment`.
    pub(crate) fn name_of(&self, assignment: &Assignment) -> Option<String> {
        let directory = assignment.preset.as_ref().unwrap_or(&assignment.project);
        self.places().name_of(directory)
    }
}

impl Library for Folders {
    fn find(&self, name: &WallpaperName) -> Option<PathBuf> {
        let asked = match name {
            WallpaperName::Workshop(number) => Name::Workshop(number.get()),
            WallpaperName::Folder(folder) => Name::Folder(folder.as_str()),
            WallpaperName::Path(path) => Name::Path(path.as_str()),
        };
        self.places().find(asked).ok()?.canonicalize().ok()
    }

    fn project(&self, directory: &Path) -> Result<Project, Absent> {
        let broken = |error: &dyn std::fmt::Display| Absent::Broken(error.to_string());
        let meta = read_project(directory).map_err(|error| broken(&error))?;
        let base = match &meta.dependency {
            None => None,
            Some(id) => {
                let name = WallpaperName::parse(id)
                    .ok_or_else(|| broken(&"the preset names no wallpaper"))?;
                match self.places().base(id) {
                    Some(directory) => Some(Base { name, directory }),
                    None => return Err(Absent::BaseNotFound(name)),
                }
            }
        };
        let shown = base.as_ref().map_or(directory, |base| &base.directory);
        let inspect = super::inspect(shown).map_err(|error| broken(&error))?;
        if let Verdict::Unsupported { reason, .. } = inspect.verdict {
            return Err(Absent::Unsupported(reason));
        }
        let speed = |speed: f64| PlaybackRate::from_f64(speed).ok();
        Ok(Project {
            kind: inspect.kind,
            speeds: match inspect.capabilities.playback_rate {
                PlaybackRateSupport::Supported { min, max, .. } => {
                    speed(min).zip(speed(max)).map(|(min, max)| min..=max)
                }
                PlaybackRateSupport::Unsupported { .. } => None,
            },
            dependencies: base
                .iter()
                .map(|base| Dependency {
                    id: base.name.to_string(),
                    root: base.directory.clone(),
                })
                .collect(),
            base,
            assets: None,
        })
    }

    fn property(
        &self,
        directory: &Path,
        name: &str,
        value: &Property,
    ) -> Result<PropertyValue, RejectionCode> {
        let project = self
            .project(directory)
            .map_err(|_| RejectionCode::NotSupported)?;
        let shown = project.base.map_or(directory.to_owned(), |b| b.directory);
        let inspect = super::inspect(&shown).map_err(|_| RejectionCode::NotSupported)?;
        let mut schemas = inspect.properties.into_iter();
        let schema = schemas
            .find(|schema| schema.name == name)
            .ok_or(RejectionCode::UnknownProperty)?;
        match (schema.kind, value) {
            (PropertyKind::Bool, Property::Switch(on)) => Ok(PropertyValue::Bool(*on)),
            (PropertyKind::Slider, Property::Number(number)) => {
                let number = number.get();
                let fits = schema.min.is_none_or(|min| min <= number)
                    && schema.max.is_none_or(|max| number <= max);
                fits.then_some(PropertyValue::Number(number))
                    .ok_or(RejectionCode::OutOfRange)
            }
            (PropertyKind::Combo, Property::Number(number)) => {
                Ok(PropertyValue::Combo(ComboValue::Number(number.get())))
            }
            (PropertyKind::Combo, Property::Text(text)) => {
                Ok(PropertyValue::Combo(ComboValue::Text(text.clone())))
            }
            (PropertyKind::TextInput, Property::Text(text)) => {
                Ok(PropertyValue::Text(text.clone()))
            }
            (PropertyKind::Color, Property::Text(text)) => color(text)
                .map(PropertyValue::Color)
                .ok_or(RejectionCode::TypeMismatch),
            _ => Err(RejectionCode::TypeMismatch),
        }
    }
}

/// `#3366cc`, or three parts from 0 to 1.
fn color(text: &str) -> Option<[f32; 3]> {
    if let Some(hex) = text.strip_prefix('#') {
        let whole = u32::from_str_radix(hex, 16).ok();
        let [_, red, green, blue] = whole.filter(|_| hex.len() == 6)?.to_be_bytes();
        return Some([red, green, blue].map(|part| f32::from(part) / 255.0));
    }
    let parts: Result<Vec<f32>, _> = text.split_whitespace().map(str::parse).collect();
    let color: [f32; 3] = parts.ok()?.try_into().ok()?;
    let fits = color.iter().all(|part| (0.0..=1.0).contains(part));
    fits.then_some(color)
}

/// What the settings decide, as the stand-in holds it.
#[derive(Clone, PartialEq)]
pub(crate) struct Held {
    /// Wanted on each monitor.
    pub(crate) assignments: BTreeMap<String, Assignment>,
    /// Sound by wallpaper, without defaults.
    pub(crate) sound: BTreeMap<PathBuf, WallpaperAudio>,
    pub(crate) manager: ManagerSettings,
    pub(crate) desktop: DesktopMode,
}

/// The settings text and what the stand-in held when it was written.
#[derive(Default)]
pub(crate) struct Saved {
    text: String,
    held: Option<Held>,
}

impl Saved {
    pub(crate) fn new(text: String, held: Held) -> Self {
        Self {
            text,
            held: Some(held),
        }
    }
}

/// A change made in a copy of the settings.
pub(crate) struct Plan {
    pub(crate) text: String,
    pub(crate) resolved: Resolved,
    pub(crate) without_effect: Vec<WithoutEffect>,
}

/// `change` made in the settings of a machine that knows the monitors `seen`,
/// of which `connected` are plugged in.
pub(crate) fn plan(
    change: &SettingsChange,
    saved: &Saved,
    held: &Held,
    folders: &Folders,
    seen: &[OutputInfo],
    connected: &[OutputInfo],
) -> Result<Plan, ErrorBody> {
    let monitors = |outputs: &[OutputInfo]| -> Vec<Monitor> {
        let monitors = outputs.iter().filter_map(|output| {
            let connector = OneMonitor::parse(&output.name)?;
            Some(Monitor::new(connector, output.model.as_deref()))
        });
        monitors.collect()
    };
    let (known, connected) = (monitors(seen), monitors(connected));
    let machine = Machine {
        connected: &connected,
        known: &known,
        library: folders,
    };
    // The options of the command line, `forget-output` and a wallpaper taken back
    // do not go through the text. After one of them it starts anew from what is held.
    let text = if saved.held.as_ref() == Some(held) {
        saved.text.clone()
    } else {
        let described = describe(held, folders);
        let (text, _) = write(String::new(), &described, &machine).map_err(refused)?;
        text
    };
    let (text, wanted) = write(text, change, &machine).map_err(refused)?;
    let settings = read(text.as_bytes()).settings.expect("edited text is TOML");
    let kinds = wanted.without_effect.into_iter();
    Ok(Plan {
        resolved: resolve(&settings, &machine),
        without_effect: kinds
            .map(|(key, kind)| WithoutEffect { key, kind })
            .collect(),
        text,
    })
}

fn write(
    mut text: String,
    change: &SettingsChange,
    machine: &Machine<'_>,
) -> Result<(String, Wanted), Vec<Refusal>> {
    let settings = |text: &str| read(text.as_bytes()).settings.expect("our text is TOML");
    let wanted = read_change(change, &settings(&text), machine)?;
    text = edit(&text, &wanted.changes).expect("our text is valid");
    for choice in &wanted.choices {
        let placed = choice.placed(&settings(&text), machine);
        text = edit(&text, &placed).expect("our text is valid");
    }
    Ok((text, wanted))
}

fn refused(refusals: Vec<Refusal>) -> ErrorBody {
    let mut body = ErrorBody::new(
        ErrorCode::ChangeRefused,
        "the change has keys that do not fit",
    );
    body.refused = refusals.iter().map(Refusal::wire).collect();
    body
}

/// The change that makes empty settings say `held`. Settings of a wallpaper
/// are one for all monitors, so the first monitor that shows it decides.
fn describe(held: &Held, folders: &Folders) -> SettingsChange {
    let mut change = service_keys(&held.manager, held.desktop);
    let mut described = BTreeSet::new();
    for (output, assignment) in &held.assignments {
        let Some(name) = folders.name_of(assignment) else {
            continue;
        };
        let mut set = monitor_keys(assignment);
        set.insert("wallpaper".into(), name.clone().into());
        change.monitors.push(MonitorsChange {
            outputs: vec![output.clone()],
            set,
        });
        let entry = |name: &str| WallpaperChange {
            wallpaper: Value::from(name),
            set: BTreeMap::new(),
            properties: BTreeMap::new(),
            outputs: None,
        };
        if described.insert(name.clone()) {
            change.wallpapers.push(WallpaperChange {
                set: wallpaper_keys(assignment),
                ..entry(&name)
            });
        }
        // Sound is that of the base.
        let key = key_of(&assignment.project);
        if let Some(audio) = held.sound.get(&key)
            && let Some(base) = folders.places().name_of(&assignment.project)
            && described.insert(format!("sound of {base}"))
        {
            change.wallpapers.push(WallpaperChange {
                set: sound_keys(audio),
                ..entry(&base)
            });
        }
        let properties = assignment.properties.iter();
        let properties: BTreeMap<_, _> = properties
            .filter_map(|(property, value)| Some((property.clone(), property_key(value)?)))
            .collect();
        if !properties.is_empty() {
            change.wallpapers.push(WallpaperChange {
                properties,
                outputs: Some(vec![output.clone()]),
                ..entry(&name)
            });
        }
    }
    change
}
