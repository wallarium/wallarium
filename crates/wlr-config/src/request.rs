//! A request to change settings, read with the table of keys of the file.

use toml_edit::{Array, Item, Value};
use wlr_control::protocol::{
    Keys, ProjectKind, RefusedKey, RejectionCode, SettingsChange, WallpaperChange,
};

use crate::{
    choice::{Choice, Chosen},
    edit::Change,
    machine::{Machine, Project, is_sound},
    names::{OneMonitor, Shown, WallpaperName},
    problem::{Expected, ProblemKind},
    read::{dotted, unfit_key, unfit_value},
    settings::{
        InputSetting, MonitorSetting, PROPERTIES, PerformanceSetting, PowerSetting, SectionKind,
        Settings, SoundSetting, WallpaperSetting, read_item,
    },
    value::{Property, Setting},
};

/// What a request asks for.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Wanted {
    /// Values for certain monitors, in the order of the request.
    pub choices: Vec<Choice>,
    /// Edits whose place does not depend on the monitors.
    pub changes: Vec<Change>,
    /// Keys that are accepted but do nothing for wallpapers of this kind.
    pub without_effect: Vec<(String, ProjectKind)>,
}

impl Wanted {
    /// Connectors a wallpaper was chosen for. That is a command even if the
    /// text stays the same: a new attempt, or a start of a stopped monitor.
    pub fn wallpaper_chosen_for(&self) -> impl Iterator<Item = &str> {
        self.choices
            .iter()
            .filter(|choice| matches!(choice.value, Chosen::Monitor(MonitorSetting::Wallpaper(_))))
            .flat_map(|choice| choice.outputs().iter().map(OneMonitor::as_str))
    }
}

/// A key of a request that is not accepted. The value is never a part of it: it
/// may be private.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// Full name of the key.
    pub key: String,
    /// Why.
    pub kind: RefusalKind,
}

/// Why a key is not accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefusalKind {
    /// As in the file.
    Key(ProblemKind),
    /// The machine has never seen this monitor.
    UnknownMonitor,
    /// No monitors are named.
    NoMonitors,
    /// The request already has this key for this monitor or wallpaper.
    Twice,
    /// Only properties can differ between monitors.
    SameOnEveryMonitor,
    /// The wallpaper does not take this property.
    Property(RejectionCode),
}

impl Refusal {
    /// The refusal as the protocol tells it.
    pub fn wire(&self) -> RefusedKey {
        let similar = match &self.kind {
            RefusalKind::Key(
                ProblemKind::UnknownKey { similar, .. }
                | ProblemKind::UnknownWallpaperKey { similar, .. },
            ) => *similar,
            _ => None,
        };
        RefusedKey {
            key: self.key.clone(),
            code: match &self.kind {
                RefusalKind::Key(problem) => problem.code(),
                RefusalKind::UnknownMonitor => "unknown-monitor",
                RefusalKind::NoMonitors => "no-monitors",
                RefusalKind::Twice => "twice",
                RefusalKind::SameOnEveryMonitor => "same-on-every-monitor",
                RefusalKind::Property(RejectionCode::UnknownProperty) => "unknown-property",
                RefusalKind::Property(_) => "wrong-property-value",
            }
            .to_owned(),
            similar: similar.map(str::to_owned),
        }
    }
}

/// What `request` asks for, given the settings now and the machine.
///
/// # Errors
///
/// Every key that is not accepted. Then nothing of the request is to be done.
pub fn read_change(
    request: &SettingsChange,
    settings: &Settings,
    machine: &Machine<'_>,
) -> Result<Wanted, Vec<Refusal>> {
    let mut reader = Reader {
        settings,
        machine,
        wanted: Wanted::default(),
        refusals: Vec::new(),
        seen: Vec::new(),
    };
    for monitors in &request.monitors {
        let outputs = reader.outputs(&["monitor"], &monitors.outputs);
        for (key, value) in &monitors.set {
            let paths = outputs
                .iter()
                .map(|one| path(&["monitor", one.as_str(), key]));
            // One bad value is one refusal, whatever the number of monitors.
            let mut paths: Vec<_> = paths.collect();
            if paths.is_empty() {
                paths.push(path(&["monitor", "any", key]));
            }
            let setting = reader.key(SectionKind::Monitor, &paths[0], value, |item| {
                MonitorSetting::of(key, item)
            });
            for path in &paths {
                reader.once(path);
            }
            if let Some(setting) = setting {
                let choice = Choice::new(outputs.clone(), Chosen::Monitor(setting));
                reader.wanted.choices.extend(choice);
            }
        }
    }
    for wallpaper in &request.wallpapers {
        reader.wallpaper(wallpaper);
    }
    reader.section(SectionKind::Power, "power", &request.power, |key, item| {
        PowerSetting::of(key, item).map(Change::Power)
    });
    reader.section(SectionKind::Sound, "sound", &request.sound, |key, item| {
        SoundSetting::of(key, item).map(Change::Sound)
    });
    reader.section(SectionKind::Input, "input", &request.input, |key, item| {
        InputSetting::of(key, item).map(Change::Input)
    });
    reader.section(
        SectionKind::Performance,
        "performance",
        &request.performance,
        |key, item| PerformanceSetting::of(key, item).map(Change::Performance),
    );
    if reader.refusals.is_empty() {
        Ok(reader.wanted)
    } else {
        Err(reader.refusals)
    }
}

struct Reader<'a> {
    settings: &'a Settings,
    machine: &'a Machine<'a>,
    wanted: Wanted,
    refusals: Vec<Refusal>,
    /// Paths of the keys read so far.
    seen: Vec<Vec<String>>,
}

impl Reader<'_> {
    fn refuse(&mut self, path: &[String], kind: RefusalKind) {
        let key = dotted(path);
        self.refusals.push(Refusal { key, kind });
    }

    fn once(&mut self, path: &[String]) {
        if self.seen.iter().any(|seen| seen == path) {
            self.refuse(path, RefusalKind::Twice);
        } else {
            self.seen.push(path.to_vec());
        }
    }

    /// The monitors on `outputs`; a refusal names one below `at`.
    fn outputs(&mut self, at: &[&str], outputs: &[String]) -> Vec<OneMonitor> {
        if outputs.is_empty() {
            self.refuse(&path(at), RefusalKind::NoMonitors);
        }
        let mut found = Vec::new();
        for output in outputs {
            match OneMonitor::parse(output) {
                Some(name) if self.machine.monitor(output).is_some() => {
                    if !found.contains(&name) {
                        found.push(name);
                    }
                }
                _ => {
                    let mut path = path(at);
                    path.push(output.clone());
                    self.refuse(&path, RefusalKind::UnknownMonitor);
                }
            }
        }
        found
    }

    /// The setting `of` makes of the key at the end of `path`.
    fn key<T>(
        &mut self,
        kind: SectionKind,
        path: &[String],
        value: &serde_json::Value,
        of: impl FnOnce(Option<&Item>) -> Result<T, Expected>,
    ) -> Option<T> {
        let key = path.last().expect("a key has a path");
        let problem = if !kind.keys().contains(&key.as_str()) {
            Some(unfit_key(kind, path))
        } else if SUBSECTIONS.contains(&key.as_str()) {
            // In the file they stand among the keys of a wallpaper, but a
            // request has a place of its own for them.
            Some(ProblemKind::UnknownKey {
                section: Some(kind),
                similar: None,
            })
        } else {
            None
        };
        if let Some(problem) = problem {
            self.refuse(path, RefusalKind::Key(problem));
            return None;
        }
        let item = item(value);
        match of(item.as_ref()) {
            Ok(setting) => Some(setting),
            Err(expected) => {
                let kind = unfit_value(expected, &item.unwrap_or_default());
                self.refuse(path, RefusalKind::Key(kind));
                None
            }
        }
    }

    fn section(
        &mut self,
        kind: SectionKind,
        name: &str,
        keys: &Keys,
        of: impl Fn(&str, Option<&Item>) -> Result<Change, Expected>,
    ) {
        for (key, value) in keys {
            let change = self.key(kind, &path(&[name, key]), value, |item| of(key, item));
            self.wanted.changes.extend(change);
        }
    }

    fn wallpaper(&mut self, request: &WallpaperChange) {
        let shown = item(&request.wallpaper).as_ref().map(read_item);
        let Some(Ok(Shown::Wallpaper(name))) = shown else {
            let expected = Expected::WallpaperName;
            let kind = RefusalKind::Key(ProblemKind::WrongName { expected });
            return self.refuse(&path(&["wallpaper"]), kind);
        };
        let library = self.machine.library;
        let directory = library.find(&name);
        // A wallpaper that is not here is taken at its word, as in the file.
        let project = directory
            .as_ref()
            .and_then(|directory| library.project(directory).ok());
        let section = self.machine.section_name(self.settings, &name);
        let base = project.as_ref().and_then(|project| project.base.as_ref());
        let sound = base.map_or_else(
            || section.clone(),
            |base| self.machine.section_name(self.settings, &base.name),
        );
        for (key, value) in &request.set {
            let path = path(&["wallpaper", &section.to_string(), key]);
            if request.outputs.is_some() {
                self.refuse(&path, RefusalKind::SameOnEveryMonitor);
                continue;
            }
            let setting = self.key(SectionKind::Wallpaper, &path, value, |item| {
                WallpaperSetting::of(key, item)
            });
            if let Some(setting) = setting {
                self.setting(setting, &section, &sound, project.as_ref());
            }
        }

        let section_name = section.to_string();
        let at = ["wallpaper", &section_name, PROPERTIES];
        let outputs = request
            .outputs
            .as_ref()
            .map(|outputs| self.outputs(&["wallpaper", &section_name, "on"], outputs));
        for (key, value) in &request.properties {
            let mut path = path(&at);
            path.push(key.clone());
            let item = item(value);
            let property = match item.as_ref().map(read_item::<Property>).transpose() {
                Ok(property) => property,
                Err(expected) => {
                    let kind = ProblemKind::WrongValue { expected };
                    self.refuse(&path, RefusalKind::Key(kind));
                    continue;
                }
            };
            if let (Some(property), Some(directory), Some(_)) = (&property, &directory, &project)
                && let Err(code) = library.property(directory, key, property)
            {
                self.refuse(&path, RefusalKind::Property(code));
                continue;
            }
            self.property(&section, key, property, outputs.as_deref());
        }
    }

    fn setting(
        &mut self,
        setting: WallpaperSetting,
        section: &WallpaperName,
        sound: &WallpaperName,
        project: Option<&Project>,
    ) {
        let section = if is_sound(&setting) { sound } else { section };
        let path = path(&["wallpaper", &section.to_string(), setting.key()]);
        self.once(&path);
        if let Some(project) = project.filter(|project| !project.heeds(&setting)) {
            let line = (dotted(&path), project.kind);
            self.wanted.without_effect.push(line);
        }
        let change = Change::Wallpaper(section.clone(), setting);
        self.wanted.changes.push(change);
    }

    /// Without `outputs` the value is for every monitor, so the differences
    /// between them go.
    fn property(
        &mut self,
        section: &WallpaperName,
        name: &str,
        value: Option<Property>,
        outputs: Option<&[OneMonitor]>,
    ) {
        let wallpaper = section.to_string();
        let Some(outputs) = outputs else {
            self.once(&path(&["wallpaper", &wallpaper, PROPERTIES, name]));
            let differing = self.settings.wallpapers.get(section);
            let differing = differing
                .into_iter()
                .flat_map(|section| &section.on)
                .filter(|(_, properties)| properties.contains_key(name))
                .map(|(on, _)| (Some(on.clone()), None));
            let changes = differing.chain([(None, value)]);
            let changes = changes.map(|(on, value)| Change::Property {
                wallpaper: section.clone(),
                on,
                name: name.to_owned(),
                value,
            });
            return self.wanted.changes.extend(changes);
        };
        for output in outputs {
            let on = [
                "wallpaper",
                &wallpaper,
                "on",
                output.as_str(),
                PROPERTIES,
                name,
            ];
            self.once(&path(&on));
        }
        let chosen = Chosen::Property {
            wallpaper: section.clone(),
            name: name.to_owned(),
            value,
        };
        let choice = Choice::new(outputs.to_vec(), chosen);
        self.wanted.choices.extend(choice);
    }
}

const SUBSECTIONS: [&str; 2] = [PROPERTIES, crate::settings::ON];

fn path(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// `value` as the file would hold it; `None` for `null`. What TOML has no
/// value for becomes an item no key accepts.
fn item(value: &serde_json::Value) -> Option<Item> {
    (!value.is_null()).then(|| toml(value).map_or(Item::None, Item::Value))
}

fn toml(value: &serde_json::Value) -> Option<Value> {
    Some(match value {
        serde_json::Value::Null | serde_json::Value::Object(_) => return None,
        serde_json::Value::Bool(on) => on.write(),
        serde_json::Value::Number(number) => match number.as_i64() {
            Some(whole) => whole.into(),
            None => number.as_f64()?.into(),
        },
        serde_json::Value::String(text) => text.as_str().into(),
        serde_json::Value::Array(values) => {
            Value::Array(values.iter().map(toml).collect::<Option<Array>>()?)
        }
    })
}
