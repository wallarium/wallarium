use std::fs;

use serde_json::{Value, json};
use wlr_config::{
    Finite, Machine, Monitor, OneMonitor, Planned, RemarkKind, Resolved, Settings, read, resolve,
};
use wlr_host_env::steam;

use super::*;

/// A home directory with a Steam library and a folder of own wallpapers.
struct Home {
    root: tempfile::TempDir,
    steam: SteamLibraries,
}

impl Home {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("a directory");
        let steam = root.path().join("steam");
        fs::create_dir_all(steam.join("steamapps/workshop/content/431960")).expect("mkdir");
        fs::create_dir_all(steam.join("steamapps/common/wallpaper_engine/assets/materials"))
            .expect("mkdir");
        let libraries = steam::discover(&[steam]);
        Self {
            root,
            steam: libraries,
        }
    }

    fn put(&self, directory: &str, project: &Value) -> PathBuf {
        let directory = self.root.path().join(directory);
        fs::create_dir_all(&directory).expect("mkdir");
        fs::write(directory.join("project.json"), project.to_string()).expect("write");
        directory.canonicalize().expect("a directory")
    }

    fn workshop(&self, number: u64, project: &Value) -> PathBuf {
        let content = "steam/steamapps/workshop/content/431960";
        self.put(&format!("{content}/{number}"), project)
    }

    fn library<'a>(&'a self, settings: &Settings) -> SettingsLibrary<'a> {
        SettingsLibrary::new(&settings.library, &self.steam, Some(self.root.path()))
    }

    fn resolve(&self, text: &str) -> Resolved {
        let settings = read(text.as_bytes()).settings.expect("TOML");
        let monitors = [Monitor::new(
            OneMonitor::parse("DP-1").expect("a name"),
            None,
        )];
        let machine = Machine {
            connected: &monitors,
            known: &monitors,
            library: &self.library(&settings),
        };
        resolve(&settings, &machine)
    }
}

fn scene() -> Value {
    json!({"type": "scene", "file": "scene.json", "general": {"properties": {
        "on": {"type": "bool", "value": false},
        "size": {"type": "slider", "min": 1, "max": 5, "value": 2},
        "schemecolor": {"type": "color", "value": "0 0 0"},
        "city": {"type": "textinput", "value": ""},
        "mode": {"type": "combo", "value": "1", "options": [
            {"label": "a", "value": "1"}, {"label": "b", "value": 2}]},
        "picture": {"type": "file", "value": ""},
    }}})
}

fn name(name: &str) -> WallpaperName {
    WallpaperName::parse(name).expect("a name")
}

#[test]
fn a_preset_is_shown_over_its_base_with_the_sound_of_the_base() {
    let home = Home::new();
    let base = home.workshop(10, &scene());
    let preset = home.workshop(11, &json!({"preset": {"size": 4}, "dependency": "10"}));
    let resolved = home.resolve(
        "[monitor.any]\nwallpaper = 11\n[wallpaper.10]\nvolume = 7\n\
         [wallpaper.11.properties]\ncity = \"Казань\"\nsize = 9\n",
    );
    let Planned::Show {
        assignment: shown, ..
    } = &resolved.monitors["DP-1"]
    else {
        panic!("{resolved:?}");
    };
    assert_eq!(shown.preset.as_ref(), Some(&preset));
    assert_eq!(shown.project, base);
    assert_eq!(shown.dependencies[0].root, base);
    assert!(
        shown
            .assets
            .as_ref()
            .is_some_and(|assets| assets.ends_with("assets"))
    );
    assert_eq!(resolved.sound[&base].audio.volume, Some(7));
    assert_eq!(shown.properties.len(), 1);
    let [remark] = &resolved.remarks[..] else {
        panic!("{:?}", resolved.remarks);
    };
    assert_eq!(remark.key, "wallpaper.11.properties.size");
    assert_eq!(remark.kind, RemarkKind::Property(RejectionCode::OutOfRange));
    // The service takes what comes out.
    let taken = crate::config::Assignment::from_wire(shown).expect("a valid assignment");
    let resolved = crate::project_selection::resolve_assignment(&taken).expect("it resolves");
    assert_eq!(resolved.base_root(), base);
}

/// A preset of a preset is shown over the wallpaper at the end of the chain, up to
/// the start of the process.
#[test]
fn a_preset_of_a_preset_reaches_the_wallpaper_below_both() {
    let home = Home::new();
    let base = home.workshop(10, &scene());
    home.workshop(11, &json!({"preset": {"size": 4}, "dependency": "10"}));
    let preset = home.workshop(12, &json!({"preset": {"size": 5}, "dependency": "11"}));
    let resolved = home.resolve("[monitor.any]\nwallpaper = 12\n");
    let Planned::Show { assignment, .. } = &resolved.monitors["DP-1"] else {
        panic!("{resolved:?}");
    };
    assert_eq!(assignment.preset.as_ref(), Some(&preset));
    assert_eq!(assignment.project, base);
    let taken = crate::config::Assignment::from_wire(assignment).expect("a valid assignment");
    let resolved = crate::project_selection::resolve_assignment(&taken).expect("it resolves");
    assert_eq!(resolved.base_root(), base);
}

#[test]
fn own_folders_are_found_by_name_and_by_path() {
    let home = Home::new();
    let aurora = home.put("own/aurora", &json!({"type": "video", "file": "a.mp4"}));
    let settings = read(b"[library]\nfolders = [\"~/own\"]\n")
        .settings
        .expect("TOML");
    let library = home.library(&settings);
    for known in ["aurora", "~/own/aurora", aurora.to_str().expect("UTF-8")] {
        assert_eq!(
            library.find(&name(known)).as_ref(),
            Some(&aurora),
            "{known}"
        );
    }
    assert_eq!(library.find(&name("other")), None);
    let project = library.project(&aurora).expect("a video");
    assert_eq!((project.kind, project.base), (ProjectKind::Video, None));
    assert!(
        project
            .speeds
            .is_some_and(|speeds| speeds.end().hundredths() == 200)
    );
}

#[test]
fn what_cannot_be_shown_is_told_apart() {
    let home = Home::new();
    let orphan = home.workshop(1, &json!({"preset": {}, "dependency": "99"}));
    let circle = home.workshop(2, &json!({"preset": {}, "dependency": "3"}));
    home.workshop(3, &json!({"preset": {}, "dependency": "2"}));
    let program = home.workshop(4, &json!({"type": "application", "file": "a.exe"}));
    // Its directory exists, and still nobody looks there.
    let outside = home.put("outside", &json!({"type": "video", "file": "a.mp4"}));
    let path = home.workshop(5, &json!({"preset": {}, "dependency": outside}));
    let torn = home.workshop(6, &json!({}));
    fs::write(torn.join("project.json"), "{").expect("write");
    let settings = Settings::default();
    let library = home.library(&settings);
    let absent = |directory: &Path| library.project(directory).expect_err("not shown");
    assert_eq!(absent(&orphan), Absent::BaseNotFound(name("99")));
    let broken = |directory: &Path, reason: &str| match absent(directory) {
        Absent::Broken(why) => assert!(why.contains(reason), "{why}"),
        other => panic!("{other:?}"),
    };
    broken(&circle, "cycle");
    broken(&path, "unsafe preset dependency");
    broken(&torn, "JSON");
    let Absent::Unsupported(why) = absent(&program) else {
        panic!("a program is not supported");
    };
    assert!(why.contains("external programs"), "{why}");
}

#[test]
fn a_property_takes_the_type_the_wallpaper_gives_it() {
    let home = Home::new();
    let directory = home.workshop(10, &scene());
    let settings = Settings::default();
    let library = home.library(&settings);
    let ask = |property: &str, value: Property| library.property(&directory, property, &value);
    let text = |text: &str| Property::Text(text.to_owned());
    let number = |number| Property::Number(Finite::new(number).expect("finite"));

    assert_eq!(
        ask("on", Property::Switch(true)),
        Ok(wire::PropertyValue::Bool(true))
    );
    assert_eq!(
        ask("size", number(3.0)),
        Ok(wire::PropertyValue::Number(3.0))
    );
    assert_eq!(
        ask("schemecolor", text("#ff0000")),
        Ok(wire::PropertyValue::Color([1.0, 0.0, 0.0]))
    );
    let option = |value| Ok(wire::PropertyValue::Combo(value));
    assert_eq!(
        ask("mode", text("1")),
        option(wire::ComboValue::Text("1".into()))
    );
    assert_eq!(
        ask("mode", number(2.0)),
        option(wire::ComboValue::Number(2.0))
    );

    for (property, value, refused) in [
        ("mode", number(1.0), RejectionCode::NoSuchOption),
        ("size", text("3"), RejectionCode::TypeMismatch),
        ("size", number(9.0), RejectionCode::OutOfRange),
        ("schemecolor", text("banana"), RejectionCode::TypeMismatch),
        ("city", number(1.0), RejectionCode::TypeMismatch),
        ("picture", text("/etc/passwd"), RejectionCode::NotSupported),
        ("nope", number(1.0), RejectionCode::UnknownProperty),
    ] {
        assert_eq!(ask(property, value), Err(refused), "{property}");
    }
}

/// The window calls a wallpaper by the folders of the file, and the service looks
/// for that name in the folders of the same file. The window reads this text in
/// `prefs::tests::folders_come_from_the_settings_file`.
#[test]
fn a_name_from_the_folders_of_the_file_leads_back_to_the_wallpaper() {
    let home = Home::new();
    let scene = json!({"type": "scene", "file": "scene.json"});
    let mine = home.put("Wallpapers/aurora", &scene);
    let steam = home.workshop(123, &scene);
    let outside = home.put("Downloads/лес", &scene);
    let settings = read(b"[library]\nfolders = [\"~/Wallpapers\"]\n");
    let settings = settings.settings.expect("TOML");
    let library = home.library(&settings);
    for (directory, name) in [
        (&mine, "aurora"),
        (&steam, "123"),
        (&outside, "~/Downloads/лес"),
    ] {
        let called = library.places().name_of(directory);
        assert_eq!(called.as_deref(), Some(name));
        let name = WallpaperName::parse(name).expect("a name for the file");
        assert_eq!(library.find(&name).as_ref(), Some(directory));
    }
}
