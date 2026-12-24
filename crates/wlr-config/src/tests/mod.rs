mod edits;
mod generated;
mod monitors;
mod reading;

use crate::{
    Finite, Monitor, MonitorName, OneMonitor, Property, Reading, Settings, WallpaperName, read,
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
