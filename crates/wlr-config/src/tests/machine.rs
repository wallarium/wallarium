//! Settings on a machine: what they ask for, and changes on request.

use std::path::Path;

use serde_json::{Value, json};
use wlr_control::protocol::{
    Assignment, DesktopMode, Fit, FpsMode, MonitorsChange, PowerMode, ProjectKind, PropertyValue,
    RejectionCode, SettingsChange, WallpaperChange,
};

use super::{Dice, LARGE, SMALL, Shelf, accepted, monitor, wallpaper};
use crate::{
    Absent, Choice, Expected, Machine, Monitor, Planned, ProblemKind, Refusal, RefusalKind,
    RemarkKind, Resolved, SectionKind, Wanted, edit, monitor_keys, property_key, read_change,
    resolve, service_keys, sound_keys, wallpaper_keys,
};

const DELL: &str = "DELL U2720Q";

fn shelf() -> Shelf {
    Shelf::default()
        .with("3412342109", ProjectKind::Scene)
        .with("2282120494", ProjectKind::Scene)
        .with("aurora", ProjectKind::Video)
        .with("page", ProjectKind::Web)
        .with_preset("3301122334", "2282120494", ProjectKind::Scene)
        .with_name("~/Wallpapers/aurora", "aurora")
}

/// A desk with three monitors; `connected` of them are plugged in.
struct Desk {
    monitors: Vec<Monitor>,
    connected: Vec<Monitor>,
    shelf: Shelf,
}

impl Desk {
    fn new() -> Self {
        let monitors = vec![
            monitor("DP-1", DELL),
            monitor("DP-2", "LG"),
            monitor("eDP-1", "ATNA40HQ05-0"),
        ];
        Self {
            connected: monitors.clone(),
            monitors,
            shelf: shelf(),
        }
    }

    fn machine(&self) -> Machine<'_> {
        Machine {
            connected: &self.connected,
            known: &self.monitors,
            library: &self.shelf,
        }
    }

    fn resolve(&self, text: &str) -> Resolved {
        resolve(&accepted(text), &self.machine())
    }

    fn change(&self, text: &str, request: Value) -> Result<Wanted, Vec<Refusal>> {
        let request: SettingsChange = serde_json::from_value(request).expect("the shape fits");
        read_change(&request, &accepted(text), &self.machine())
    }

    /// The text after `wanted` is written.
    fn written(&self, text: &str, wanted: &Wanted) -> String {
        let mut text = edit(text, &wanted.changes).expect("a valid text");
        for choice in &wanted.choices {
            let changes = choice.placed(&accepted(&text), &self.machine());
            text = edit(&text, &changes).expect("a valid text");
        }
        text
    }

    fn after(&self, text: &str, request: Value) -> String {
        let wanted = self.change(text, request).expect("accepted");
        self.written(text, &wanted)
    }

    fn refused(&self, text: &str, request: Value) -> Vec<(String, RefusalKind)> {
        let refusals = self.change(text, request).expect_err("refused");
        refusals
            .into_iter()
            .map(|one| (one.key, one.kind))
            .collect()
    }
}

fn shown<'a>(resolved: &'a Resolved, output: &str) -> &'a Assignment {
    match &resolved.monitors[output] {
        Planned::Show { assignment, .. } => assignment,
        other => panic!("{output}: {other:?}"),
    }
}

fn remarks(resolved: &Resolved) -> Vec<(&str, &RemarkKind)> {
    let remarks = resolved.remarks.iter();
    remarks.map(|one| (one.key.as_str(), &one.kind)).collect()
}

#[test]
fn the_short_example_shows_one_wallpaper_everywhere() {
    let resolved = Desk::new().resolve(SMALL);
    for output in ["DP-1", "DP-2", "eDP-1"] {
        let assignment = shown(&resolved, output);
        assert_eq!(assignment.project, Path::new("/shelf/3412342109"));
        assert_eq!(
            (assignment.output.as_str(), assignment.fps),
            (output, Some(180))
        );
        let power = assignment.power.as_ref().expect("a rule");
        assert_eq!(
            power.occluded.as_ref().map(|p| &p.mode),
            Some(&PowerMode::Off)
        );
        assert_eq!(power.fullscreen, None, "the default is left out");
    }
    assert_eq!(resolved.automatic, DesktopMode::Auto);
    assert_eq!(remarks(&resolved), []);
}

#[test]
fn the_long_example_gives_each_monitor_its_own() {
    let resolved = Desk::new().resolve(LARGE);

    let dell = shown(&resolved, "DP-1");
    assert_eq!(dell.project, Path::new("/shelf/aurora"));
    assert_eq!(
        (dell.fps, &dell.fps_mode, dell.divisor),
        (None, &FpsMode::RefreshDivisor, Some(2))
    );
    assert_eq!(dell.fit, Fit::Contain);

    let lg = shown(&resolved, "DP-2");
    assert_eq!(lg.project, Path::new("/shelf/2282120494"));
    assert_eq!(lg.playback_rate.map(|rate| rate.hundredths()), Some(125));
    let text = |text: &str| PropertyValue::Text(text.to_owned());
    assert_eq!(
        lg.properties["schemecolor"],
        text("#cc3366"),
        "its own difference"
    );
    assert_eq!(lg.properties["city"], text("Казань"));

    let laptop = shown(&resolved, "eDP-1");
    let preset = laptop.preset.as_deref();
    assert_eq!(preset, Some(Path::new("/shelf/3301122334")));
    assert_eq!(laptop.project, Path::new("/shelf/2282120494"));
    assert_eq!(laptop.dependencies.len(), 1);
    assert_eq!(
        laptop.playback_rate, None,
        "the speed is of another section"
    );
    assert_eq!(laptop.properties.len(), 1);

    // The preset sounds as its base.
    let volume = |name: &str| resolved.sound[&Path::new("/shelf").join(name)].audio.volume;
    assert_eq!((volume("2282120494"), volume("aurora")), (Some(30), None));
    assert_eq!(resolved.sound.len(), 2);

    let power = resolved.manager.power.as_ref().expect("rules");
    assert_eq!(power.idle_or_default().after_s, Some(900));
    assert_eq!(power.battery_or_default().reduce_fps(), Some(20));
    assert!(!resolved.manager.automute_or_default());
    assert_eq!(remarks(&resolved), []);
}

#[test]
fn an_empty_file_asks_for_nothing() {
    let resolved = Desk::new().resolve("");
    assert!(
        resolved
            .monitors
            .values()
            .all(|plan| *plan == Planned::Nothing)
    );
    assert_eq!(resolved.monitors.len(), 3);
    assert_eq!(resolved.manager, Default::default());
}

#[test]
fn a_wallpaper_that_is_not_here_holds_up_nobody_else() {
    let mut desk = Desk::new();
    let gone = Absent::BaseNotFound(wallpaper("8"));
    desk.shelf = shelf().put("7", Err(gone.clone()));
    let resolved = desk.resolve(
        "[monitor.any]\nwallpaper = 5\n[monitor.DP-1]\nwallpaper = \"aurora\"\n[monitor.DP-2]\nwallpaper = 7\n",
    );
    shown(&resolved, "DP-1");
    let absent = |name: &str, why| Planned::Absent {
        wallpaper: wallpaper(name),
        why,
    };
    assert_eq!(resolved.monitors["eDP-1"], absent("5", Absent::NotFound));
    assert_eq!(resolved.monitors["DP-2"], absent("7", gone));
}

#[test]
fn what_has_no_effect_is_said_and_left_out() {
    let resolved = Desk::new().resolve(
        "[monitor.any]\nwallpaper = \"page\"\nfit = \"contain\"\n\
         [monitor.DP-1]\nwallpaper = \"aurora\"\nfit = \"stretch\"\nposition = [0, 0]\n\
         [monitor.eDP-1]\nwallpaper = 3301122334\n\
         [monitor.\"Dell Inc. DELL U2720Q 1\"]\nfps = 5\n\
         [wallpaper.page]\nspeed = 2\ntimezone = \"UTC\"\n\
         [wallpaper.aurora]\nspeed = 3\nrenderer = \"software\"\nvideo_color = \"cpu\"\n\
         [wallpaper.3301122334]\nvolume = 5\n\
         [wallpaper.3301122334.properties]\nshowclock = \"личное\"\nnope = 1\n",
    );
    let page = shown(&resolved, "DP-2");
    assert_eq!((&page.fit, page.playback_rate), (&Fit::Cover, None));
    let zone = page.web.as_ref().expect("a page").timezone.as_deref();
    assert_eq!(zone, Some("UTC"));
    let video = shown(&resolved, "DP-1");
    assert_eq!((&video.web, video.playback_rate), (&None, None));
    assert!(
        video.position.is_center(),
        "only a cut picture has a position"
    );
    assert!(shown(&resolved, "eDP-1").properties.is_empty());

    let video = RemarkKind::NoEffect(ProjectKind::Video);
    let base = RemarkKind::SoundOfBase {
        section: "wallpaper.2282120494".to_owned(),
    };
    let model = RemarkKind::MonitorName {
        model: DELL.to_owned(),
    };
    assert_eq!(
        remarks(&resolved),
        [
            ("wallpaper.aurora.speed", &video),
            ("wallpaper.aurora.renderer", &video),
            (
                "wallpaper.page.speed",
                &RemarkKind::NoEffect(ProjectKind::Web)
            ),
            ("wallpaper.3301122334.volume", &base),
            (
                "wallpaper.3301122334.properties.nope",
                &RemarkKind::Property(RejectionCode::UnknownProperty)
            ),
            (
                "wallpaper.3301122334.properties.showclock",
                &RemarkKind::Property(RejectionCode::TypeMismatch)
            ),
            ("monitor.\"Dell Inc. DELL U2720Q 1\"", &model),
        ]
    );
}

#[test]
fn a_section_is_found_by_any_name_of_the_wallpaper() {
    let desk = Desk::new();
    let by_path =
        "[monitor.any]\nwallpaper = \"aurora\"\n[wallpaper.\"~/Wallpapers/aurora\"]\nvolume = 7\n";
    let resolved = desk.resolve(by_path);
    assert_eq!(
        resolved.sound[Path::new("/shelf/aurora")].audio.volume,
        Some(7)
    );
    // A change goes into the section that is there.
    let request = json!({"wallpapers": [{"wallpaper": "aurora", "set": {"volume": 9}}]});
    assert_eq!(desk.after(by_path, request), by_path.replace('7', "9"));

    // Of two sections the same one acts, whatever a monitor or a request calls
    // the wallpaper.
    let both = format!("{by_path}[wallpaper.aurora]\nvolume = 8\n");
    let renamed = both.replacen("\"aurora\"", "\"~/Wallpapers/aurora\"", 1);
    assert_ne!(both, renamed);
    for text in [&both, &renamed] {
        let resolved = desk.resolve(text);
        assert_eq!(
            resolved.sound[Path::new("/shelf/aurora")].audio.volume,
            Some(8)
        );
        for name in ["aurora", "~/Wallpapers/aurora"] {
            let request = json!({"wallpapers": [
                {"wallpaper": name, "outputs": ["DP-2"], "properties": {"city": "C"}},
            ]});
            let after = desk.resolve(&desk.after(text, request));
            let city = PropertyValue::Text("C".to_owned());
            assert_eq!(shown(&after, "DP-2").properties.get("city"), Some(&city));
        }
    }
    let resolved = desk.resolve(&both);
    let acting = RemarkKind::SameWallpaper {
        section: "wallpaper.aurora".to_owned(),
    };
    assert_eq!(
        remarks(&resolved),
        [("wallpaper.\"~/Wallpapers/aurora\"", &acting)]
    );
}

#[test]
fn only_a_time_keeps_the_usual_idle_rule() {
    let resolved = Desk::new().resolve("[power]\nautomatic = false\nidle_after = \"2 h\"\n");
    let idle = resolved.manager.power.expect("a rule").idle.expect("idle");
    assert_eq!((idle.mode, idle.after_s), (PowerMode::Pause, Some(7200)));
    assert_eq!(resolved.automatic, DesktopMode::Off);
}

#[test]
fn a_request_is_written_where_it_belongs() {
    let desk = Desk::new();
    let request = json!({
        "monitors": [
            {"outputs": ["DP-1", "DP-2", "eDP-1"], "set": {"wallpaper": 2282120494_u64}},
            {"outputs": ["DP-1"], "set": {"fps": "refresh/2", "position": [0.25, 1]}},
        ],
        "wallpapers": [
            {"wallpaper": 2282120494_u64, "set": {"volume": 30}, "properties": {"city": "Казань"}},
            {"wallpaper": "2282120494", "outputs": ["DP-2"], "properties": {"schemecolor": "#fff"}},
        ],
        "power": {"idle_after": "15 min"},
    });
    let wanted = desk.change("", request).expect("accepted");
    let chosen: Vec<_> = wanted.wallpaper_chosen_for().collect();
    assert_eq!(chosen, ["DP-1", "DP-2", "eDP-1"]);
    let text = desk.written("", &wanted);
    let settings = accepted(&text);
    let expected = accepted(
        "[monitor.any]\nwallpaper = 2282120494\n\
         [monitor.\"DELL U2720Q\"]\nfps = \"refresh/2\"\nposition = [0.25, 1]\n\
         [wallpaper.2282120494]\nvolume = 30\nproperties.city = \"Казань\"\n\
         on.LG.properties.schemecolor = \"#fff\"\n\
         [power]\nidle_after = \"15 min\"\n",
    );
    assert_eq!(settings, expected, "{text}");
}

#[test]
fn a_property_for_all_monitors_that_show_it_is_common_again() {
    let desk = Desk::new();
    let text = "[monitor.any]\nwallpaper = 2282120494\n[monitor.eDP-1]\nwallpaper = \"aurora\"\n\
                [wallpaper.2282120494.properties]\ncity = \"A\"\n\
                [wallpaper.2282120494.on.DP-2.properties]\ncity = \"B\"\n";
    let change = |outputs: Value| {
        let mut one = json!({"wallpaper": 2282120494_u64, "properties": {"city": "C"}});
        if !outputs.is_null() {
            one["outputs"] = outputs;
        }
        let text = desk.after(text, json!({"wallpapers": [one]}));
        let section = accepted(&text).wallpapers[&wallpaper("2282120494")].clone();
        (section.properties.len(), section.on.len(), text)
    };
    // The laptop shows another wallpaper.
    for outputs in [json!(["DP-1", "DP-2"]), Value::Null] {
        let (common, on, text) = change(outputs);
        assert_eq!((common, on), (1, 0), "{text}");
        assert!(text.contains("city = \"C\""), "{text}");
    }
    let (_, on, text) = change(json!(["DP-2"]));
    assert_eq!(on, 1);
    assert_eq!(text.matches("\"A\"").count(), 1, "{text}");
}

#[test]
fn the_sound_of_a_preset_is_written_to_its_base() {
    let desk = Desk::new();
    let request = json!({"wallpapers": [
        {"wallpaper": 3301122334_u64, "set": {"volume": 40, "speed": 1.5}},
    ]});
    assert_eq!(
        accepted(&desk.after("", request)),
        accepted("[wallpaper.2282120494]\nvolume = 40\n[wallpaper.3301122334]\nspeed = 1.5\n")
    );
}

#[test]
fn a_key_without_effect_is_accepted_and_told() {
    let request =
        json!({"wallpapers": [{"wallpaper": "page", "set": {"speed": 2, "mouse": false}}]});
    let wanted = Desk::new().change("", request).expect("accepted");
    let line = ("wallpaper.page.speed".to_owned(), ProjectKind::Web);
    assert_eq!(wanted.without_effect, [line]);
    assert_eq!(wanted.changes.len(), 2);
}

#[test]
fn a_wallpaper_that_is_not_here_is_taken_at_its_word() {
    let request = json!({"wallpapers": [
        {"wallpaper": 5, "set": {"volume": 1}, "properties": {"anything": 1}},
    ]});
    let text = Desk::new().after("", request);
    assert_eq!(
        accepted(&text),
        accepted("[wallpaper.5]\nvolume = 1\nproperties.anything = 1\n")
    );
}

#[test]
fn every_key_that_does_not_fit_is_named_at_once() {
    let wrong = |expected| RefusalKind::Key(ProblemKind::WrongValue { expected });
    let unknown = RefusalKind::Key(ProblemKind::UnknownKey {
        section: Some(SectionKind::Monitor),
        similar: Some("fps"),
    });
    let refused = Desk::new().refused(
        "",
        json!({
            "monitors": [
                {"outputs": ["DP-1", "DP-2"], "set": {"fps": 1000, "fsp": 3}},
                {"outputs": ["HDMI-A-9"], "set": {"fit": null}},
                {"outputs": [], "set": {}},
                {"outputs": ["DP-2"], "set": {"fps": 30}},
            ],
            "wallpapers": [
                {"wallpaper": "none", "set": {}},
                {"wallpaper": "aurora", "outputs": ["DP-1"], "set": {"volume": 3}},
                {"wallpaper": "aurora", "properties": {"city": 5, "x": [1], "nope": true}},
                {"wallpaper": 5, "set": {"properties": {"a": 1}}},
            ],
            "sound": {"mute_when_other_apps_play": {}},
            "performance": {"keep_recent": 1.5},
        }),
    );
    let same = RefusalKind::SameOnEveryMonitor;
    let expected = [
        ("monitor.DP-1.fps", wrong(Expected::Fps)),
        ("monitor.DP-1.fsp", unknown),
        ("monitor.HDMI-A-9", RefusalKind::UnknownMonitor),
        ("monitor", RefusalKind::NoMonitors),
        ("monitor.DP-2.fps", RefusalKind::Twice),
        (
            "wallpaper",
            RefusalKind::Key(ProblemKind::WrongName {
                expected: Expected::WallpaperName,
            }),
        ),
        ("wallpaper.aurora.volume", same),
        (
            "wallpaper.aurora.properties.city",
            RefusalKind::Property(RejectionCode::TypeMismatch),
        ),
        (
            "wallpaper.aurora.properties.nope",
            RefusalKind::Property(RejectionCode::UnknownProperty),
        ),
        ("wallpaper.aurora.properties.x", wrong(Expected::Property)),
        (
            "wallpaper.5.properties",
            RefusalKind::Key(ProblemKind::UnknownKey {
                section: Some(SectionKind::Wallpaper),
                similar: None,
            }),
        ),
        ("sound.mute_when_other_apps_play", wrong(Expected::Switch)),
        (
            "performance.keep_recent",
            wrong(Expected::Whole { min: 0, max: 32 }),
        ),
    ];
    assert_eq!(refused, expected.map(|(key, kind)| (key.to_owned(), kind)));
}

#[test]
fn the_window_and_the_library_are_not_the_services() {
    for section in ["window", "library", "monitor"] {
        let request = json!({ section: {} });
        assert!(serde_json::from_value::<SettingsChange>(request).is_err());
    }
}

/// Every key of the table goes from JSON through the text into the settings,
/// and `null` takes it out again.
#[test]
fn every_key_of_the_file_can_be_requested() {
    let desk = Desk::new();
    let values = |kind| match kind {
        SectionKind::Monitor => json!({"wallpaper": "none", "fps": 5, "when_covered": "play",
            "when_fullscreen": "7 fps", "fit": "contain", "position": [0, 0.125]}),
        SectionKind::Wallpaper => {
            json!({"volume": 3, "muted": true, "speaker": "a", "react_to_sound": false,
            "listen_to": "b", "speed": 0.5, "mouse": false, "timezone": "UTC", "renderer": "software",
            "video_color": "cpu", "frame_pacing": "fixed"})
        }
        SectionKind::Power => json!({"automatic": false, "when_idle": "play", "idle_after": "90 s",
            "when_locked": "9 fps", "on_battery": "pause"}),
        SectionKind::Sound => json!({"mute_when_other_apps_play": false}),
        SectionKind::Input => json!({"mouse": false}),
        SectionKind::Performance => {
            json!({"share_identical": false, "keep_recent": 3, "keep_recent_for": "5 min"})
        }
        _ => unreachable!(),
    };
    for (name, kind) in [
        ("monitor", SectionKind::Monitor),
        ("wallpaper", SectionKind::Wallpaper),
        ("power", SectionKind::Power),
        ("sound", SectionKind::Sound),
        ("input", SectionKind::Input),
        ("performance", SectionKind::Performance),
    ] {
        let request = |keys: &Value| match kind {
            SectionKind::Monitor => json!({"monitors": [{"outputs": ["DP-2"], "set": keys}]}),
            SectionKind::Wallpaper => json!({"wallpapers": [{"wallpaper": 5, "set": keys}]}),
            _ => json!({ name: keys }),
        };
        let mut keys = values(kind);
        let given = keys.as_object().expect("keys").len();
        let subsections = if kind == SectionKind::Wallpaper { 2 } else { 0 };
        assert_eq!(
            given + subsections,
            kind.keys().len(),
            "a key of {name} is missing here"
        );
        let text = desk.after("", request(&keys));
        assert_eq!(text.matches(" = ").count(), given, "{text}");
        accepted(&text);
        for value in keys.as_object_mut().expect("keys").values_mut() {
            *value = Value::Null;
        }
        assert_eq!(desk.after(&text, request(&keys)), "", "{text}");
    }
}

/// A choice for all monitors whose pictures come one after another. Written in
/// parts it would stay on this machine: what moves to the next one is `any`.
#[test]
fn a_choice_shown_piece_by_piece_ends_as_one() {
    let desk = Desk::new();
    let old = "[monitor.any]\nwallpaper = \"aurora\"\n";
    let outputs = ["DP-1", "DP-2", "eDP-1"];
    let request = json!({"monitors": [
        {"outputs": outputs, "set": {"wallpaper": 3412342109_u64}},
    ]});
    let wanted = desk.change(old, request).expect("accepted");
    let whole = &wanted.choices[0];
    let write = |text: &str, choice: &Choice| {
        let changes = choice.placed(&accepted(text), &desk.machine());
        edit(text, &changes).expect("a valid text")
    };
    let mut text = old.to_owned();
    for shown in outputs {
        text = write(&text, &whole.only(|one| one == shown).expect("a monitor"));
    }
    assert!(text.contains("aurora"), "in parts, any stays old:\n{text}");
    text = write(&text, whole);
    let once = write(old, whole);
    assert_eq!(accepted(&text), accepted(&once), "{text}");

    let mut laptop = Desk::new();
    laptop.monitors = vec![monitor("eDP-2", "another")];
    laptop.connected = laptop.monitors.clone();
    let there = laptop.resolve(&text);
    assert_eq!(
        shown(&there, "eDP-2").project,
        Path::new("/shelf/3412342109")
    );
}

/// Shown over the file and written into it are one thing; the parts of a
/// choice add up to the whole; nobody else is touched.
#[test]
fn a_choice_acts_on_its_monitors_only_in_any_file() {
    let mut dice = Dice(7);
    let names = ["any", "DP-1", "DP-2", "eDP-1", "\"DELL U2720Q\"", "LG"];
    for round in 0..2_000 {
        let mut desk = Desk::new();
        if dice.below(3) == 0 {
            desk.monitors[1] = monitor("DP-2", DELL);
        }
        desk.connected = desk.monitors.clone();
        desk.connected.truncate(1 + dice.below(3));
        let mut sections = Vec::new();
        for name in names {
            if dice.below(2) == 0 {
                let shown = dice.pick(&["2282120494", "\"aurora\"", "\"none\""]);
                sections.push(format!("[monitor.{name}]\nwallpaper = {shown}\n"));
            }
            if name != "any" && dice.below(3) == 0 {
                sections.push(
                    format!("[wallpaper.2282120494.on.{name}.properties]\ncity = \"{name}\"\n")
                        .replace("\"\"", "\""),
                );
            }
        }
        let text = sections.concat();
        sections.reverse();
        let before = desk.resolve(&text);
        assert_eq!(
            before,
            desk.resolve(&sections.concat()),
            "the order of sections"
        );

        let mut outputs: Vec<&str> = desk.monitors.iter().map(Monitor::connector).collect();
        outputs.retain(|_| dice.below(2) == 0);
        if outputs.is_empty() {
            continue;
        }
        let property = dice.below(2) == 0;
        let request = if property {
            json!({"wallpapers": [{"wallpaper": 2282120494_u64, "outputs": outputs, "properties": {"city": "new"}}]})
        } else {
            json!({"monitors": [{"outputs": outputs, "set": {"wallpaper": 3412342109_u64}}]})
        };
        let wanted = desk.change(&text, request).expect("accepted");
        let after = desk.written(&text, &wanted);
        let whole = desk.resolve(&after);
        for monitor in &desk.connected {
            let name = monitor.connector();
            let context = format!("round {round} {name} of {outputs:?}\n{text}---\n{after}");
            let (old, new) = (&before.monitors[name], &whole.monitors[name]);
            if !outputs.contains(&name) {
                assert_eq!(old, new, "{context}");
            } else if !property {
                assert_eq!(
                    shown(&whole, name).project,
                    Path::new("/shelf/3412342109"),
                    "{context}"
                );
            } else if let Planned::Show {
                assignment: new, ..
            } = new
                && new.project == Path::new("/shelf/2282120494")
            {
                let city = PropertyValue::Text("new".to_owned());
                assert_eq!(new.properties.get("city"), Some(&city), "{context}");
            }
        }

        // First one monitor, then the rest.
        let choice = &wanted.choices[0];
        let mut parts = text.clone();
        for first in [true, false] {
            if let Some(part) = choice.only(|one| (one == outputs[0]) == first) {
                let changes = part.placed(&accepted(&parts), &desk.machine());
                parts = edit(&parts, &changes).expect("a valid text");
            }
        }
        let parts_resolved = desk.resolve(&parts);
        for monitor in &desk.connected {
            let name = monitor.connector();
            assert_eq!(
                parts_resolved.monitors[name], whole.monitors[name],
                "round {round} {name} of {outputs:?}\n{text}---\n{after}---\n{parts}"
            );
        }
    }
}

/// What a program holds, asked for key by key in an empty file, comes back.
#[test]
fn keys_of_an_assignment_ask_for_that_assignment() {
    let desk = Desk::new();
    let text = format!(
        "{LARGE}\n[monitor.\"LG\"]\nposition = [0.25, 1]\nwallpaper = \"page\"\n\
         [wallpaper.page]\nmouse = false\ntimezone = \"UTC\"\nrenderer = \"software\"\n\
         frame_pacing = \"fixed\"\n[wallpaper.aurora]\nvideo_color = \"cpu\"\nspeed = 1.5\n\
         [input]\nmouse = false\n"
    );
    let text = text.replace(
        "[power]\n",
        "[power]\nautomatic = false\nwhen_locked = \"play\"\n",
    );
    let before = desk.resolve(&text);
    let mut change = service_keys(&before.manager, before.automatic);
    for (output, name) in [
        ("DP-1", "aurora"),
        ("DP-2", "page"),
        ("eDP-1", "3301122334"),
    ] {
        let assignment = shown(&before, output);
        let mut set = monitor_keys(assignment);
        set.insert("wallpaper".to_owned(), name.into());
        change.monitors.push(MonitorsChange {
            outputs: vec![output.to_owned()],
            set,
        });
        let properties = assignment.properties.iter();
        change.wallpapers.push(WallpaperChange {
            wallpaper: name.into(),
            set: wallpaper_keys(assignment),
            properties: properties
                .filter_map(|(name, value)| Some((name.clone(), property_key(value)?)))
                .collect(),
            outputs: None,
        });
    }
    let sound = &before.sound[Path::new("/shelf/2282120494")].audio;
    change.wallpapers.push(WallpaperChange {
        wallpaper: "2282120494".into(),
        set: sound_keys(sound),
        properties: Default::default(),
        outputs: None,
    });
    let after = desk.after("", serde_json::to_value(&change).expect("JSON"));
    let after = desk.resolve(&after);
    assert_eq!(after.monitors, before.monitors);
    assert_eq!(after.manager, before.manager);
    assert_eq!(after.automatic, before.automatic);
    assert_eq!(after.sound, before.sound);
}

#[test]
fn a_colour_is_spelled_as_people_do() {
    let spelled = |color| property_key(&PropertyValue::Color(color)).expect("a colour");
    assert_eq!(spelled([0.2, 0.4, 0.8]), "#3366cc");
    assert_eq!(spelled([0.1234, 0.0, 1.0]), "0.1234 0 1");
}

/// The changes `tools/` asks of a real service (`fixtures/manager/README.md`).
#[test]
fn the_probes_ask_for_what_the_file_takes() {
    let monitors: Vec<_> = ["Virtual-0", "Virtual-1", "Virtual-2"]
        .iter()
        .map(|name| monitor(name, "Virtual"))
        .collect();
    let desk = Desk {
        connected: monitors[..2].to_vec(),
        monitors,
        shelf: Shelf::default()
            .with("clock", ProjectKind::Scene)
            .with_name("/wallpapers/clock", "clock"),
    };
    let changes: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../fixtures/manager/probe-changes.json"
    ))
    .expect("JSON");
    assert!(!changes.is_empty());
    for change in changes {
        let resolved = desk.resolve(&desk.after("", change.clone()));
        for asked in change["monitors"].as_array().expect("monitors") {
            for output in asked["outputs"].as_array().expect("outputs") {
                let assignment = shown(&resolved, output.as_str().expect("a name"));
                assert_eq!(assignment.project, Path::new("/shelf/clock"), "{change}");
                assert_eq!(
                    Value::from(assignment.fps.unwrap_or(30)),
                    asked["set"]["fps"],
                    "{change}"
                );
            }
        }
        let share = resolved.manager.shared_processes_or_default();
        let asked = change["performance"]["share_identical"].as_bool();
        assert_eq!(share, asked.unwrap_or(true), "{change}");
    }
}
