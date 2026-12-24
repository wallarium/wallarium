mod edits;
mod generated;
mod machine;
mod monitors;
mod reading;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use wlr_control::protocol::{Dependency, PlaybackRate, ProjectKind, PropertyValue, RejectionCode};

use crate::{
    Absent, Base, Finite, Library, Monitor, MonitorName, OneMonitor, Project, Property, Reading,
    Settings, WallpaperName, read,
};

/// The short example of the documentation.
const SMALL: &str = r#"# Настройки Wallarium. Сохраните файл — обои изменятся сразу.

[monitor.any]
wallpaper = 3412342109
fps = 180
when_covered = "play"      # не замедлять, когда обои закрыты окнами
"#;

/// The long example of the documentation.
const LARGE: &str = r##"[monitor.any]                          # любой монитор, если ниже не сказано иначе
wallpaper = 2282120494
fps = 60

[monitor."DELL U2720Q"]                # по модели: на любом разъёме и любой машине
wallpaper = "aurora"                   # своя папка обоев из [library]
fps = "refresh/2"                      # ровно на каждом втором обновлении экрана
fit = "contain"

[monitor.eDP-1]                        # по разъёму: встроенный экран ноутбука
wallpaper = 3301122334                 # пресет — тоже номер, основу служба найдёт сама
when_covered = "pause"
when_fullscreen = "5 fps"

[wallpaper.2282120494]                 # настройки самих обоев, где бы они ни шли
volume = 30
speed = 1.25

[wallpaper.2282120494.properties]
schemecolor = "#3366cc"
city = "Казань"

[wallpaper.2282120494.on.DP-2.properties]   # отличие на одном мониторе
schemecolor = "#cc3366"

[wallpaper.3301122334.properties]      # свойства у пресета свои, звук — у его основы
showclock = true

[power]
when_idle = "pause"
idle_after = "15 min"
on_battery = "20 fps"

[sound]
mute_when_other_apps_play = false

[performance]
keep_recent = 16

[library]
folders = ["~/Wallpapers", "/mnt/media/wallpapers"]

[window]
theme = "dark"
language = "ru"
text_size = 125
"##;

fn accepted(text: &str) -> Settings {
    let Reading { settings, problems } = read(text.as_bytes());
    assert_eq!(problems, [], "{text}");
    settings.expect("the text is TOML")
}

fn named(name: &str) -> MonitorName {
    MonitorName::parse(name).expect("a valid name")
}

fn one(name: &str) -> OneMonitor {
    OneMonitor::parse(name).expect("a valid name")
}

fn monitor(connector: &str, model: &str) -> Monitor {
    Monitor::new(one(connector), Some(model))
}

fn wallpaper(name: &str) -> WallpaperName {
    WallpaperName::parse(name).expect("a valid name")
}

fn number(value: f64) -> Property {
    Property::Number(Finite::new(value).expect("finite"))
}

/// Deterministic pseudo-random numbers (xorshift).
pub(crate) struct Dice(pub(crate) u64);

impl Dice {
    pub(crate) fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(limit).expect("small")).expect("small")
    }

    pub(crate) fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// Wallpapers of an imaginary machine: directories by name, projects by directory.
#[derive(Default)]
struct Shelf {
    names: BTreeMap<String, PathBuf>,
    projects: BTreeMap<PathBuf, Result<Project, Absent>>,
}

impl Shelf {
    fn put(mut self, name: &str, project: Result<Project, Absent>) -> Self {
        let directory = Path::new("/shelf").join(name);
        self.names.insert(name.to_owned(), directory.clone());
        self.projects.insert(directory, project);
        self
    }

    fn with(self, name: &str, kind: ProjectKind) -> Self {
        self.put(name, Ok(project(kind)))
    }

    fn with_preset(self, name: &str, base: &str, kind: ProjectKind) -> Self {
        let directory = Path::new("/shelf").join(base);
        let preset = Project {
            base: Some(Base {
                name: wallpaper(base),
                directory: directory.clone(),
            }),
            dependencies: vec![Dependency {
                id: base.to_owned(),
                root: directory,
            }],
            ..project(kind)
        };
        self.put(name, Ok(preset))
    }

    /// A second name of the wallpaper `of`.
    fn with_name(mut self, name: &str, of: &str) -> Self {
        let directory = self.names[of].clone();
        self.names.insert(name.to_owned(), directory);
        self
    }
}

fn project(kind: ProjectKind) -> Project {
    let speeds = |highest| {
        let rate = |hundredths| PlaybackRate::from_hundredths(hundredths).expect("a rate");
        Some(rate(25)..=rate(highest))
    };
    Project {
        kind,
        base: None,
        speeds: match kind {
            ProjectKind::Scene => speeds(400),
            ProjectKind::Video => speeds(200),
            _ => None,
        },
        dependencies: Vec::new(),
        assets: None,
    }
}

impl Library for Shelf {
    fn find(&self, name: &WallpaperName) -> Option<PathBuf> {
        self.names.get(&name.to_string()).cloned()
    }

    fn project(&self, directory: &Path) -> Result<Project, Absent> {
        self.projects[directory].clone()
    }

    /// Every wallpaper has the properties of the examples.
    fn property(
        &self,
        _: &Path,
        name: &str,
        value: &Property,
    ) -> Result<PropertyValue, RejectionCode> {
        match (name, value) {
            ("schemecolor" | "city", Property::Text(text)) => Ok(PropertyValue::Text(text.clone())),
            ("showclock", Property::Switch(on)) => Ok(PropertyValue::Bool(*on)),
            ("schemecolor" | "city" | "showclock", _) => Err(RejectionCode::TypeMismatch),
            _ => Err(RejectionCode::UnknownProperty),
        }
    }
}
