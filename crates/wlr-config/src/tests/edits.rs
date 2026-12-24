use wlr_control::fps::RefreshDivisor;

use super::{Dice, LARGE, SMALL, accepted, named, number as number_of, one, reading::RETIRED};
use crate::{
    Change, Fps, LibrarySetting, MonitorSetting, PowerSetting, Property, Reading, Settings, Shown,
    UserPath, UserPaths, WallpaperSetting, Whole, edit, edit::edit_with, read,
};

fn fps(monitor: &str, fps: impl Into<Option<u32>>) -> Change {
    let fps = fps.into().map(|fps| Fps::cap(fps).expect("in range"));
    Change::Monitor(named(monitor), MonitorSetting::Fps(fps))
}

fn property(wallpaper: u64, on: Option<&str>, name: &str, value: Option<Property>) -> Change {
    Change::Property {
        wallpaper: super::wallpaper(&wallpaper.to_string()),
        on: on.map(one),
        name: name.into(),
        value,
    }
}

#[track_caller]
fn edited(text: &str, changes: &[Change], expected: &str) {
    let after = edit(text, changes).expect("a valid text");
    assert_eq!(after, expected);
    accepted(&after);
}

#[test]
fn no_change_is_no_change_to_a_byte() {
    for text in [
        SMALL,
        LARGE,
        "",
        "a",
        "\u{feff}[power]\r\n\r\n# x",
        "[power]\nautomatic=true",
    ] {
        match edit(text, &[]) {
            Ok(after) => assert_eq!(after, text),
            Err(problems) => assert_eq!((text, problems.len()), ("a", 1)),
        }
    }
}

#[test]
fn a_value_is_replaced_in_place() {
    edited(
        "[monitor.any]\nfps   =  60   # часто\n",
        &[fps("any", 30)],
        "[monitor.any]\nfps   =  30   # часто\n",
    );
}

#[test]
fn a_value_that_means_the_same_keeps_its_spelling() {
    let text = "[monitor.any]\nwallpaper = \"5\"\nwhen_covered = '15fps'\n";
    let wallpaper = Shown::Wallpaper(super::wallpaper("5"));
    let same = Change::Monitor(named("any"), MonitorSetting::Wallpaper(Some(wallpaper)));
    edited(text, &[same], text);
}

#[test]
fn the_comment_of_a_removed_key_stays_in_its_place() {
    edited(
        "[monitor.any]\nwallpaper = 1\n  fps = 60  # тише на батарее\nfit = \"cover\"\n",
        &[fps("any", None)],
        "[monitor.any]\nwallpaper = 1\n  # тише на батарее\nfit = \"cover\"\n",
    );
    edited(
        "[monitor.any]\nwallpaper = 1\n# выше\nfps = 60\nfit = \"cover\"\n",
        &[fps("any", None)],
        "[monitor.any]\nwallpaper = 1\n# выше\nfit = \"cover\"\n",
    );
}

#[test]
fn an_emptied_section_goes_unless_a_comment_belongs_to_it() {
    edited(
        "[power]\nautomatic = true\n\n[monitor.DP-1]\nfps = 60\n\n# любой\n[monitor.any]\nfps = 1\n",
        &[fps("DP-1", None)],
        "[power]\nautomatic = true\n\n# любой\n[monitor.any]\nfps = 1\n",
    );
    edited(
        "[power]\nautomatic = true\n\n[monitor.DP-1]\nfps = 60\n",
        &[fps("DP-1", None)],
        "[power]\nautomatic = true\n",
    );
    edited("[monitor.DP-1]\nfps = 60\n", &[fps("DP-1", None)], "");
    for (before, after) in [
        (
            "[monitor.DP-1] # кухня\nfps = 60\n",
            "[monitor.DP-1] # кухня\n",
        ),
        (
            "# кухня\n[monitor.DP-1]\nfps = 60\n",
            "# кухня\n[monitor.DP-1]\n",
        ),
        (
            "[monitor.DP-1]\nfps = 60 # мало\n[power]\n",
            "[monitor.DP-1]\n# мало\n[power]\n",
        ),
        (
            "[monitor.DP-1]\n# fit = \"cover\"\nfps = 60\n",
            "[monitor.DP-1]\n# fit = \"cover\"\n",
        ),
    ] {
        edited(before, &[fps("DP-1", None)], after);
    }
}

#[test]
fn a_byte_order_mark_stays_first() {
    for (before, after) in [
        ("[monitor.DP-1]\nfps = 1\n", ""),
        ("\n[monitor.DP-1]\nfps = 1\n", "\n"),
        ("# a\n[monitor.DP-1]\nfps = 1\n", "# a\n[monitor.DP-1]\n"),
        ("monitor.DP-1.fps = 1\n", ""),
        (
            "[monitor.DP-1]\nfps = 1\n[power]\nautomatic = true\n",
            "[power]\nautomatic = true\n",
        ),
        (
            "[power]\nautomatic = true\n[monitor.DP-1]\nfps = 1\n",
            "[power]\nautomatic = true\n",
        ),
    ] {
        edited(
            &format!("\u{feff}{before}"),
            &[fps("DP-1", None)],
            &format!("\u{feff}{after}"),
        );
    }
}

#[test]
fn a_new_key_goes_after_the_last_one_of_its_section() {
    edited(
        "[monitor.any]\nwallpaper = 1 # обои\n\n# батарея\n[power]\nautomatic = true\n",
        &[fps("any", 30)],
        "[monitor.any]\nwallpaper = 1 # обои\nfps = 30\n\n# батарея\n[power]\nautomatic = true\n",
    );
    edited(
        "[monitor.any]",
        &[fps("any", 30)],
        "[monitor.any]\nfps = 30\n",
    );
    edited(
        "[monitor.any]\r\nwallpaper = 1\r\n",
        &[fps("any", 30)],
        "[monitor.any]\r\nwallpaper = 1\r\nfps = 30\r\n",
    );
}

#[test]
fn a_new_section_stands_with_its_kin() {
    edited("", &[fps("any", 30)], "[monitor.any]\nfps = 30\n");
    edited(
        "[monitor.any]\nfps = 1\n# fps = 2\n\n# питание\n\n# батарея\n[power]\nautomatic = true\n",
        &[fps("DELL U2720Q", 30)],
        "[monitor.any]\nfps = 1\n# fps = 2\n\n# питание\n\n[monitor.\"DELL U2720Q\"]\nfps = 30\n\n# батарея\n[power]\nautomatic = true\n",
    );
    edited(
        "[monitor.any]\nfps = 1\n",
        &[Change::Power(PowerSetting::Automatic(Some(false)))],
        "[monitor.any]\nfps = 1\n\n[power]\nautomatic = false\n",
    );
    // The section is known only from the ones below it.
    edited(
        "[wallpaper.1.properties]\na = 1\n\n[power]\n",
        &[Change::Wallpaper(
            super::wallpaper("1"),
            WallpaperSetting::Volume(Whole::new(30)),
        )],
        "[wallpaper.1.properties]\na = 1\n\n[wallpaper.1]\nvolume = 30\n\n[power]\n",
    );
    edited(
        "[wallpaper.1]\nvolume = 5\n",
        &[property(
            1,
            Some("DP-2"),
            "цвет",
            Some(Property::Text("#fff".into())),
        )],
        "[wallpaper.1]\nvolume = 5\n\n[wallpaper.1.on.DP-2.properties]\n\"цвет\" = \"#fff\"\n",
    );
}

#[test]
fn sections_of_dotted_keys_and_braces_keep_their_form() {
    edited(
        "monitor.any.wallpaper = 1\npower.automatic = true\n",
        &[fps("any", 30)],
        "monitor.any.wallpaper = 1\nmonitor.any.fps = 30\npower.automatic = true\n",
    );
    edited(
        "[monitor]\nany.wallpaper = 1\n",
        &[fps("any", 30)],
        "[monitor]\nany.wallpaper = 1\nany.fps = 30\n",
    );
    edited(
        "monitor.any.fps = 1\npower.automatic = true\n",
        &[fps("DP-1", 30)],
        "monitor.any.fps = 1\npower.automatic = true\n\n[monitor.DP-1]\nfps = 30\n",
    );
    edited(
        "monitor = { any = { fps = 1 } } # всё\n",
        &[fps("DP-1", 30), fps("any", 2)],
        "monitor = { any = { fps = 2 }, DP-1 = { fps = 30 } } # всё\n",
    );
    edited(
        "monitor.any = {}\n",
        &[fps("any", 30)],
        "monitor.any = { fps = 30 }\n",
    );
    edited(
        "monitor = { any.wallpaper = 1 }\n",
        &[fps("any", 30)],
        "monitor = { any.wallpaper = 1, any.fps = 30 }\n",
    );
}

#[test]
fn a_key_leaves_braces_with_its_comma() {
    for (before, after) in [
        ("{ fps = 1, wallpaper = 2 }", "{ wallpaper = 2 }"),
        ("{ wallpaper = 2, fps = 1 }", "{ wallpaper = 2 }"),
        (
            "{ wallpaper = 2, fps = 1, fit = \"cover\" }",
            "{ wallpaper = 2, fit = \"cover\" }",
        ),
        ("{ fps = 1 }", "{  }"),
        (
            "{\n  wallpaper = 2, # обои\n  fps = 1, # кадры\n}",
            "{\n  wallpaper = 2 # обои\n  , # кадры\n}",
        ),
    ] {
        edited(
            &format!("monitor.any = {before}\n"),
            &[fps("any", None)],
            &format!("monitor.any = {after}\n"),
        );
    }
    edited(
        "monitor = { any.fps = 1, any.wallpaper = 2 }\n",
        &[fps("any", None)],
        "monitor = { any.wallpaper = 2 }\n",
    );
}

#[test]
fn values_are_written_the_way_people_write_them() {
    let folders = ["~/Wallpapers", "/mnt/a"].map(|path| UserPath::new(path).expect("a path"));
    let changes = [
        Change::Monitor(
            named("any"),
            MonitorSetting::Fps(RefreshDivisor::new(2).map(Fps::refresh)),
        ),
        Change::Library(LibrarySetting::Folders(UserPaths::new(folders.to_vec()))),
        Change::Power(PowerSetting::IdleAfter(crate::Seconds::new(900))),
        property(1, None, "size", Some(number_of(2.0))),
        property(1, None, "city", Some(Property::Text("Нижний \"Н\"".into()))),
    ];
    edited(
        "",
        &changes,
        "[monitor.any]\nfps = \"refresh/2\"\n\n[library]\nfolders = [\"~/Wallpapers\", \"/mnt/a\"]\n\n\
         [power]\nidle_after = \"15 min\"\n\n[wallpaper.1.properties]\nsize = 2\ncity = 'Нижний \"Н\"'\n",
    );
}

#[test]
fn a_text_with_errors_is_not_edited() {
    for text in ["[monitor.any]\nfps = 0\n", "[monitor.any\n"] {
        assert_eq!(
            edit(text, &[fps("any", 5)]),
            Err(read(text.as_bytes()).problems)
        );
    }
}

#[test]
fn an_edit_corrects_retired_keys() {
    let correct = |text| edit_with(text, &[], RETIRED).expect("a valid text");
    assert_eq!(
        correct(
            "[monitor.any]\nrate = 75 # часто\n[window]\nanimations = true\ntheme = \"dark\"\n"
        ),
        "[monitor.any]\nfps = 75 # часто\n[window]\ntheme = \"dark\"\n"
    );
    assert_eq!(
        correct("[monitor.any]\nfps = 30\nrate = 75\n"),
        "[monitor.any]\nfps = 30\n"
    );
}

/// Applies a change to the settings the way the file should then read.
fn apply(settings: &mut Settings, change: &Change) {
    match change {
        Change::Monitor(name, MonitorSetting::Fps(value)) => {
            settings.monitors.entry(name.clone()).or_default().fps = *value;
        }
        Change::Wallpaper(name, WallpaperSetting::Volume(value)) => {
            settings
                .wallpapers
                .entry(name.clone())
                .or_default()
                .common
                .volume = *value;
        }
        Change::Property {
            wallpaper,
            on,
            name,
            value,
        } => {
            let wallpaper = settings.wallpapers.entry(wallpaper.clone()).or_default();
            let properties = match on {
                Some(monitor) => wallpaper.on.entry(monitor.clone()).or_default(),
                None => &mut wallpaper.properties,
            };
            match value {
                Some(value) => properties.insert(name.clone(), value.clone()),
                None => properties.remove(name),
            };
        }
        Change::Power(PowerSetting::Automatic(value)) => settings.power.automatic = *value,
        other => panic!("not generated: {other:?}"),
    }
}

/// Without sections that say nothing: an edit may leave or remove them.
fn trimmed(mut settings: Settings) -> Settings {
    settings
        .monitors
        .retain(|_, section| *section != Default::default());
    settings.wallpapers.retain(|_, wallpaper| {
        wallpaper.on.retain(|_, own| !own.is_empty());
        *wallpaper != Default::default()
    });
    settings
}

/// Random edits of texts written in every form: the result reads as the old
/// settings with the change, and the lines of other keys and all comments stay.
#[test]
fn an_edit_changes_its_key_and_nothing_else() {
    let texts = [
        SMALL,
        LARGE,
        "",
        "# только комментарий",
        "monitor.any.fps = 5 # a\npower.automatic = true # b\nmonitor.DP-1.fps = 6 # c\nwallpaper.1.volume = 7 # d",
        "monitor = { any = { fps = 1 }, DP-1.fps = 2 } # a\nwallpaper = { 1 = { properties = { a = 1, b = 2 } } } # b\n",
        "\u{feff}# a\r\n[monitor]\r\nany.fps = 5 # b\r\nDP-1 = { fps = 5 } # c\r\n\r\n# d\r\n[wallpaper.1.properties] # e\r\na = 1 # f\r\nb = 2 # g\r\n",
        "[wallpaper.1.on.DP-1.properties]\na = 1\n[monitor.DP-1]\n[power]\nautomatic = false\n[wallpaper.1]\nvolume = 1",
    ];
    let mut dice = Dice(0xed17);
    for round in 0..4_000 {
        let start = *dice.pick(&texts);
        let mut text = start.to_owned();
        for _ in 0..4 {
            let remove = dice.below(3) == 0;
            let number = u32::try_from(dice.below(100) + 1).expect("small");
            let change = match dice.below(4) {
                0 => fps(
                    dice.pick(&["any", "DP-1", "DELL U2720Q"]),
                    (!remove).then_some(number),
                ),
                1 => Change::Wallpaper(
                    super::wallpaper("1"),
                    WallpaperSetting::Volume(Whole::new(number).filter(|_| !remove)),
                ),
                2 => property(
                    1,
                    *dice.pick(&[None, Some("DP-1"), Some("DP-2")]),
                    dice.pick(&["a", "b", "имя с пробелом"]),
                    (!remove).then_some(number_of(f64::from(number))),
                ),
                _ => Change::Power(PowerSetting::Automatic((!remove).then_some(number > 50))),
            };
            let Reading { settings, .. } = read(text.as_bytes());
            let mut expected = settings.expect("TOML");
            apply(&mut expected, &change);
            let after = edit(&text, std::slice::from_ref(&change)).expect("a valid text");
            let context =
                format!("round {round}, {change:?}\n--- before\n{text}\n--- after\n{after}");
            let reading = read(after.as_bytes());
            assert_eq!(reading.problems, [], "{context}");
            assert_eq!(
                trimmed(reading.settings.expect("TOML")),
                trimmed(expected),
                "{context}"
            );
            for comment in text.lines().filter_map(|line| line.split_once("# ")) {
                assert!(after.contains(comment.1), "a comment is lost: {context}");
            }
            assert!(
                !(after.contains("\r\n") && after.replace("\r\n", "").contains('\n')),
                "mixed line ends: {context}"
            );
            // Every line but the touched one is still there, in its order.
            let mut rest = after.lines();
            let gone: Vec<_> = text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .filter(|line| {
                    !rest.clone().any(|other| other == *line) || {
                        rest.by_ref().find(|other| other == line);
                        false
                    }
                })
                .collect();
            assert!(
                gone.len() <= if remove { 2 } else { 1 },
                "lost {gone:?}: {context}"
            );
            text = after;
        }
    }
}

/// The comments a person writes beside their folders are theirs.
#[test]
fn a_list_keeps_the_comments_of_what_stays() {
    let folders = |paths: &[&str]| {
        let paths = paths.iter().map(|path| UserPath::new(*path).unwrap());
        let paths = UserPaths::new(paths.collect()).unwrap();
        Change::Library(LibrarySetting::Folders(Some(paths)))
    };
    let after = |text: &str, paths: &[&str]| edit(text, &[folders(paths)]).unwrap();

    let long = "[library]\nfolders = [\n  \"~/a\",   # мои\n  \"~/b\",\n  \"/c\",  # диск\n]\n";
    assert_eq!(
        after(long, &["~/a", "~/b", "/c", "/d"]),
        long.replace("\"/c\",", "\"/c\", \"/d\",")
    );
    assert_eq!(
        after(long, &["~/a", "/c"]),
        long.replace("  \"~/b\",\n", "")
    );
    let without_c = after(long, &["~/a", "~/b"]);
    assert!(
        without_c.contains("# мои") && without_c.contains("# диск"),
        "{without_c}"
    );

    let short = "[library]\nfolders = [\"~/a\", \"~/b\", \"/c\"]  # все\n";
    for (paths, list) in [
        (&["~/a", "/c"][..], "[\"~/a\", \"/c\"]"),
        (&["~/a"], "[\"~/a\"]"),
        (&["/c"], "[\"/c\"]"),
        (&["~/a", "/d"], "[\"~/a\", \"/d\"]"),
        (
            &["~/a", "~/b", "/c", "/d"],
            "[\"~/a\", \"~/b\", \"/c\", \"/d\"]",
        ),
        (&["/new"], "[\"/new\"]"),
        (&["/c", "~/a"], "[\"/c\", \"~/a\"]"),
    ] {
        let text = format!("[library]\nfolders = {list}  # все\n");
        assert_eq!(after(short, paths), text);
    }

    // Any list to any other, with commas and comments in awkward places.
    let mut dice = Dice(11);
    let names = ["~/a", "~/b", "/c", "/d # x, y"];
    for _ in 0..2_000 {
        let pick = |dice: &mut Dice| -> Vec<&str> {
            let mut names = names.to_vec();
            names.retain(|_| dice.below(2) == 0);
            names
        };
        let (old, new) = (pick(&mut dice), pick(&mut dice));
        let mut list = String::new();
        for (index, name) in old.iter().enumerate() {
            list += dice.pick(&["", " ", "\n  ", " # a, b\n "]);
            list += &format!("\"{name}\"");
            list += dice.pick(&["", " ", " # c, \"d\"\n"]);
            if index + 1 < old.len() || dice.below(2) == 0 {
                list.push(',');
            }
        }
        list += dice.pick(&["", "\n", " # e\n"]);
        let text = format!("[library]\nfolders = [{list}]\n");
        let now = after(&text, &new);
        let paths = super::accepted(&now).library.folders.unwrap();
        let paths: Vec<_> = paths.as_slice().iter().map(UserPath::as_str).collect();
        assert_eq!(paths, new, "{text}{now}");
        let kept: Vec<_> = old.iter().filter(|name| new.contains(name)).collect();
        if !kept.is_empty() && new.iter().zip(&kept).all(|(new, kept)| new == *kept) {
            assert_eq!(
                now.matches("# c").count(),
                text.matches("# c").count(),
                "{text}{now}"
            );
        }
    }
}
