use wlr_control::fps::RefreshDivisor;
use wlr_control::protocol::{Fit, PlaybackRate, Position, PowerPolicy};

use super::{Dice, LARGE, SMALL, accepted, named, number, one, wallpaper};
use crate::{
    Expected, Fps, Place, Problem, ProblemKind, Property, Rule, SectionKind, Severity, Shown,
    WallpaperName, read,
    read::{Retired, read_with},
};

/// Kinds of all problems with their lines and columns.
fn problems(text: &str) -> Vec<(usize, usize, ProblemKind)> {
    read(text.as_bytes())
        .problems
        .into_iter()
        .map(|Problem { place, kind, .. }| (place.line, place.column, kind))
        .collect()
}

fn only(text: &str) -> ProblemKind {
    let mut found = problems(text);
    assert_eq!(found.len(), 1, "{text}: {found:?}");
    found.remove(0).2
}

#[test]
fn the_small_example_reads_as_documented() {
    let settings = accepted(SMALL);
    let any = &settings.monitors[&named("any")];
    assert_eq!(
        any.wallpaper,
        Some(Shown::Wallpaper(wallpaper("3412342109")))
    );
    assert_eq!(any.fps, Fps::cap(180));
    assert_eq!(any.when_covered, Rule::new(PowerPolicy::OFF));
}

#[test]
fn the_large_example_reads_as_documented() {
    let settings = accepted(LARGE);
    let dell = &settings.monitors[&named("DELL U2720Q")];
    assert_eq!(dell.wallpaper, Some(Shown::Wallpaper(wallpaper("aurora"))));
    assert_eq!(dell.fps, RefreshDivisor::new(2).map(Fps::refresh));
    assert_eq!(dell.fit, Some(Fit::Contain));
    let laptop = &settings.monitors[&named("eDP-1")];
    assert_eq!(laptop.when_fullscreen, Rule::new(PowerPolicy::reduce(5)));
    let scene = &settings.wallpapers[&wallpaper("2282120494")];
    assert_eq!(scene.common.volume.map(|volume| volume.get()), Some(30));
    assert_eq!(scene.common.speed, PlaybackRate::from_hundredths(125));
    assert_eq!(scene.properties["city"], Property::Text("Казань".into()));
    assert_eq!(
        scene.on[&one("DP-2")]["schemecolor"],
        Property::Text("#cc3366".into())
    );
    assert_eq!(settings.power.idle_after.map(|time| time.get()), Some(900));
    assert_eq!(settings.sound.mute_when_other_apps_play, Some(false));
    assert_eq!(
        settings.performance.keep_recent.map(|keep| keep.get()),
        Some(16)
    );
    assert_eq!(
        settings.library.folders.expect("folders").as_slice().len(),
        2
    );
    assert_eq!(settings.window.text_size.map(|size| size.get()), Some(125));
}

/// Every key: values that fit, values that do not.
#[test]
fn every_key_takes_its_values_and_refuses_the_rest() {
    let cases: &[(&str, &str, &[&str], &[&str])] = &[
        (
            "monitor.any",
            "wallpaper",
            &[
                "1",
                "\"3412342109\"",
                "\"aurora\"",
                "\"~/w/a\"",
                "\"/w/a\"",
                "\"none\"",
            ],
            &[
                "0", "-1", "1.5", "true", "\"\"", "\"a/b\"", "\"..\"", "\"~\"", "[1]",
            ],
        ),
        (
            "monitor.any",
            "fps",
            &["1", "240", "\"refresh\"", "\"refresh/2\"", "\"refresh/8\""],
            &[
                "0",
                "241",
                "59.9",
                "\"60\"",
                "\"refresh/1\"",
                "\"refresh/9\"",
                "\"refresh/02\"",
                "true",
            ],
        ),
        (
            "monitor.any",
            "when_covered",
            &["\"play\"", "\"pause\"", "\"15 fps\"", "\"15fps\""],
            &[
                "15",
                "true",
                "\"0 fps\"",
                "\"241 fps\"",
                "\"stop\"",
                "\"15\"",
                "\"fps\"",
            ],
        ),
        (
            "monitor.any",
            "when_fullscreen",
            &["\"5 fps\""],
            &["\"off\""],
        ),
        (
            "monitor.any",
            "fit",
            &["\"cover\"", "\"contain\"", "\"stretch\""],
            &["\"fill\"", "1"],
        ),
        (
            "monitor.any",
            "position",
            &["[0, 1]", "[0.5, 0.25]"],
            &[
                "[0]",
                "[0, 0, 0]",
                "[2, 0]",
                "[nan, 0]",
                "\"center\"",
                "[\"0\", 0]",
            ],
        ),
        (
            "wallpaper.1",
            "volume",
            &["0", "100"],
            &["101", "-1", "\"30\"", "30.0"],
        ),
        (
            "wallpaper.1",
            "muted",
            &["true", "false"],
            &["1", "\"yes\""],
        ),
        (
            "wallpaper.1",
            "speaker",
            &["\"alsa_output.usb\""],
            &["\"\"", "1", "\"a\\nb\""],
        ),
        ("wallpaper.1", "react_to_sound", &["false"], &["0"]),
        (
            "wallpaper.1",
            "listen_to",
            &["\"default-monitor\""],
            &["true"],
        ),
        (
            "wallpaper.1",
            "speed",
            &["1", "0.25", "4", "1.25"],
            &["0.2", "4.01", "1.255", "inf", "\"1\""],
        ),
        ("wallpaper.1", "mouse", &["true"], &["\"on\""]),
        ("wallpaper.1", "timezone", &["\"Europe/Moscow\""], &["3"]),
        (
            "wallpaper.1",
            "renderer",
            &["\"hardware\"", "\"software\""],
            &["\"gpu\""],
        ),
        (
            "wallpaper.1",
            "video_color",
            &["\"gpu\"", "\"cpu\""],
            &["\"hardware\""],
        ),
        (
            "wallpaper.1",
            "frame_pacing",
            &["\"source\"", "\"fixed\""],
            &["\"vsync\""],
        ),
        (
            "wallpaper.1.properties",
            "anything",
            &["true", "1", "1.5", "\"#3366cc\""],
            &["[1]", "{ a = 1 }", "2026-12-24", "nan"],
        ),
        ("power", "automatic", &["false"], &["\"no\""]),
        ("power", "when_idle", &["\"pause\""], &["\"sleep\""]),
        (
            "power",
            "idle_after",
            &["\"30 s\"", "\"15 min\"", "\"24 h\"", "\"2h\""],
            &[
                "15",
                "\"29 s\"",
                "\"25 h\"",
                "\"15\"",
                "\"15 minutes\"",
                "\"99999999999 s\"",
                "\"9999999 h\"",
            ],
        ),
        ("power", "when_locked", &["\"play\""], &["false"]),
        ("power", "on_battery", &["\"20 fps\""], &["20"]),
        ("sound", "mute_when_other_apps_play", &["true"], &["1"]),
        ("input", "mouse", &["false"], &["\"false\""]),
        ("performance", "share_identical", &["true"], &["\"auto\""]),
        ("performance", "keep_recent", &["0", "32"], &["33"]),
        (
            "performance",
            "keep_recent_for",
            &["\"60 s\""],
            &["\"59 s\""],
        ),
        (
            "library",
            "folders",
            &["[]", "[\"~/a\", \"/b\"]"],
            &["\"~/a\"", "[\"a\"]", "[1]"],
        ),
        ("library", "skip_folders", &["[\"/b\"]"], &["[\"../b\"]"]),
        (
            "library",
            "engine_assets",
            &["\"~/assets\""],
            &["\"assets\"", "[\"/a\"]"],
        ),
        (
            "window",
            "theme",
            &["\"dark\"", "\"light\"", "\"system\""],
            &["\"black\""],
        ),
        (
            "window",
            "language",
            &["\"ru\"", "\"en\"", "\"system\""],
            &["\"de\""],
        ),
        ("window", "text_size", &["90", "130"], &["89", "131"]),
        ("window", "check_in_background", &["true"], &["\"always\""]),
    ];
    for kind in SectionKind::TOP_NAMES {
        let kind = SectionKind::of_name(kind).expect("a known name");
        for key in kind
            .keys()
            .iter()
            .filter(|key| !["properties", "on"].contains(key))
        {
            assert!(
                cases.iter().any(|(_, tested, ..)| tested == key),
                "{key} is not tested"
            );
        }
    }
    for (section, key, good, bad) in cases {
        for value in *good {
            accepted(&format!("[{section}]\n{key} = {value}\n"));
        }
        for value in *bad {
            let text = format!("[{section}]\n{key} = {value}\n");
            let found = problems(&text);
            assert!(
                matches!(found[..], [(2, _, ProblemKind::WrongValue { .. })]),
                "{text}: {found:?}"
            );
            assert_eq!(found[0].1, key.len() + 4, "the place is the value: {text}");
        }
    }
}

#[test]
fn a_wallpaper_number_may_be_text() {
    assert_eq!(
        accepted("[monitor.any]\nwallpaper = 3412342109"),
        accepted("[monitor.any]\nwallpaper = \"3412342109\"")
    );
    assert!(matches!(wallpaper("007"), WallpaperName::Folder(_)));
    assert_eq!(WallpaperName::parse("none"), None);
}

#[test]
fn one_pass_reports_every_problem_with_its_place() {
    let text = "\
[monitor.any]
walpaper = 1
fps = \"60\"
volume = 30

[powr]
x = 1

[window]
theme = \"тьма\"
";
    assert_eq!(
        problems(text),
        [
            (
                2,
                1,
                ProblemKind::UnknownKey {
                    section: Some(SectionKind::Monitor),
                    similar: Some("wallpaper")
                }
            ),
            (
                3,
                7,
                ProblemKind::WrongValue {
                    expected: Expected::Fps
                }
            ),
            (
                4,
                1,
                ProblemKind::BelongsTo {
                    sections: vec![SectionKind::Wallpaper]
                }
            ),
            (
                6,
                2,
                ProblemKind::UnknownSection {
                    similar: Some("power")
                }
            ),
            (
                10,
                9,
                ProblemKind::WrongValue {
                    expected: Expected::OneOf(&["system", "light", "dark"])
                }
            ),
        ]
    );
    let keys: Vec<_> = read(text.as_bytes())
        .problems
        .into_iter()
        .filter_map(|problem| problem.key)
        .collect();
    assert_eq!(
        keys,
        [
            "monitor.any.walpaper",
            "monitor.any.fps",
            "monitor.any.volume",
            "powr",
            "window.theme"
        ]
    );
}

#[test]
fn keys_that_fit_survive_the_ones_that_do_not() {
    let reading = read(b"[monitor.any]\nwallpaper = 5\nfps = 0\n");
    assert!(!reading.is_valid());
    let any = &reading.settings.expect("TOML").monitors[&named("any")];
    assert!(any.wallpaper.is_some() && any.fps.is_none());
}

#[test]
fn similar_names_are_offered_only_when_close() {
    let similar = |key: &str| match only(&format!("[monitor.any]\n{key} = 1")) {
        ProblemKind::UnknownKey { similar, .. } => similar,
        other => panic!("{key}: {other:?}"),
    };
    for (key, known) in [
        ("wallpapr", "wallpaper"),
        ("Wallpaper", "wallpaper"),
        ("wlalpaper", "wallpaper"),
        ("when-covered", "when_covered"),
        ("FPS", "fps"),
        ("fsp", "fps"),
    ] {
        assert_eq!(similar(key), Some(known), "{key}");
    }
    for key in ["brightness", "x", "\"обои\""] {
        assert_eq!(similar(key), None, "{key}");
    }
}

#[test]
fn a_key_in_the_wrong_section_names_the_right_one() {
    for (text, section) in [
        ("fps = 60", SectionKind::Monitor),
        ("[power]\ntheme = \"dark\"", SectionKind::Window),
        ("[monitor.any.properties]\na = 1", SectionKind::Wallpaper),
        // Sound is one for a wallpaper on every monitor.
        (
            "[wallpaper.1]\nvolume = 5\n[wallpaper.1.on.DP-2]\nvolume = 30",
            SectionKind::Wallpaper,
        ),
    ] {
        assert_eq!(
            only(text),
            ProblemKind::BelongsTo {
                sections: vec![section]
            },
            "{text}"
        );
    }
}

#[test]
fn volume_lives_beside_differences_of_one_monitor() {
    let settings = accepted("[wallpaper.1]\nvolume = 5\n[wallpaper.1.on.DP-2.properties]\na = 1\n");
    let wallpaper = &settings.wallpapers[&wallpaper("1")];
    assert_eq!(wallpaper.common.volume.map(|volume| volume.get()), Some(5));
    assert_eq!(wallpaper.on[&one("DP-2")]["a"], number(1.0));
}

#[test]
fn names_and_sections_of_the_wrong_kind_are_refused() {
    let expected = |expected| ProblemKind::WrongName { expected };
    assert_eq!(
        only("[monitor.\"\"]\nfps = 1"),
        expected(Expected::MonitorName)
    );
    assert_eq!(
        only("[wallpaper.none]\nmuted = true"),
        expected(Expected::WallpaperName)
    );
    assert_eq!(
        only("[wallpaper.\"a/b\"]\nmuted = true"),
        expected(Expected::WallpaperName)
    );
    assert_eq!(
        only("[wallpaper.1.on.any.properties]\na = 1"),
        expected(Expected::OneMonitor)
    );
    let section = ProblemKind::WrongValue {
        expected: Expected::Section,
    };
    assert_eq!(only("monitor = 5"), section);
    assert_eq!(only("[monitor]\nany = 5"), section);
    assert_eq!(
        only("[[power]]\nautomatic = true"),
        ProblemKind::DoubleBrackets {
            section: "power".into()
        }
    );
    assert_eq!(
        only("[power.when_idle]\nfps = 5"),
        ProblemKind::WrongValue {
            expected: Expected::Rule
        }
    );
}

#[test]
fn values_that_are_valid_apart_are_valid_together() {
    let settings = accepted("[monitor.any]\nposition = [0, 0]\nfit = \"contain\"");
    let any = &settings.monitors[&named("any")];
    assert_eq!(any.position, Position::new(0.0, 0.0).ok());
}

#[test]
fn every_way_to_write_a_section_reads_the_same() {
    let expected = accepted("[monitor.any]\nfps = 60\nwallpaper = 1\n");
    for text in [
        "monitor.any.fps = 60\nmonitor.any.wallpaper = 1",
        "monitor = { any = { fps = 60, wallpaper = 1 } }",
        "monitor.any = { fps = 60, wallpaper = 1 }",
        "[monitor]\nany.fps = 60\nany.wallpaper = 1",
        "\u{feff}[monitor.any]\r\nfps = 60\r\nwallpaper = 1\r\n",
    ] {
        assert_eq!(accepted(text), expected, "{text}");
    }
}

#[test]
fn an_empty_or_commented_text_is_all_defaults() {
    for text in ["", "\n", "# только комментарий\n", "[monitor.any]\n"] {
        let reading = read(text.as_bytes());
        assert!(reading.is_valid(), "{text}");
    }
    assert_eq!(accepted(""), accepted("# нет\n"));
}

#[test]
fn broken_lines_are_named_by_the_mistake() {
    for (line, column, kind) in [
        ("wallpaper = aurora", 13, ProblemKind::NeedsQuotes),
        ("wallpaper = “aurora”", 13, ProblemKind::NeedsQuotes),
        ("wallpaper = ~/Wallpapers/a", 13, ProblemKind::NeedsQuotes),
        ("when_covered = 15 fps", 16, ProblemKind::NeedsQuotes),
        ("fit = True", 7, ProblemKind::Capitals),
        ("fps = 060", 7, ProblemKind::LeadingZero),
        ("position = 0.5, 0.5", 12, ProblemKind::NeedsBrackets),
        ("folders = [\"C:\\Users\\me\"]", 11, ProblemKind::Backslash),
        ("fps = 60 fps = 30", 1, ProblemKind::TwoKeys),
        ("wallpaper = \"a # b\" fps = 30", 1, ProblemKind::TwoKeys),
        (
            "wallpaper = https://a.b/?id=5",
            13,
            ProblemKind::NeedsQuotes,
        ),
        ("wallpaper = \"aurora", 13, ProblemKind::QuoteNotClosed),
        ("wallpaper = \"C:\\Users\\me\"", 13, ProblemKind::Backslash),
        ("position = 0,5", 12, ProblemKind::DecimalComma),
        ("position = [0, 0", 12, ProblemKind::BrokenList),
        ("position = [0 0]", 12, ProblemKind::BrokenList),
        ("fps =", 5, ProblemKind::MissingValue),
        ("color = #3366cc", 7, ProblemKind::ValueIsComment),
        ("обои = 1", 1, ProblemKind::NameNeedsQuotes),
        ("fps 60", 1, ProblemKind::MissingEquals),
        ("fps", 1, ProblemKind::MissingEquals),
        ("[monitor.DELL U2720Q]", 1, ProblemKind::BrokenHeader),
        ("[monitor.DP-1", 1, ProblemKind::BrokenHeader),
    ] {
        let text = format!("[monitor.any]\n{line}\n\n[power]\nautomatic = true\n");
        let found = problems(&text);
        assert_eq!(found.len(), 1, "{line}: {found:?}");
        assert_eq!(found[0], (2, column, kind), "{line}: {found:?}");
        assert!(read(text.as_bytes()).settings.is_none());
    }
}

#[test]
fn every_broken_line_is_reported_once() {
    let text = "[monitor.any]\nwallpaper = aurora\nfps = 60\nfit = cover\nfps = 30\n";
    let found = problems(text);
    let lines: Vec<_> = found.iter().map(|(line, ..)| *line).collect();
    assert_eq!(lines, [2, 4, 5], "{found:?}");
    assert_eq!(found[2].2, ProblemKind::Duplicate);
}

#[test]
fn a_broken_header_does_not_hide_or_spoil_the_lines_below() {
    let text = "[power]\nautomatic = true\n[monitor.DELL U2720Q]\nautomatic = yes\nfps = 60 fps\n\
                [monitor.any]\nfps = 1,5\n";
    let found: Vec<_> = problems(text)
        .into_iter()
        .map(|(line, _, kind)| (line, kind))
        .collect();
    assert_eq!(
        found,
        [
            (3, ProblemKind::BrokenHeader),
            (4, ProblemKind::NeedsQuotes),
            (5, ProblemKind::NeedsQuotes),
            (7, ProblemKind::DecimalComma),
        ]
    );
}

#[test]
fn an_unclosed_list_is_reported_where_it_begins_and_alone() {
    let text = "[library]\nfolders = [\n  \"~/a\",\n\n[window]\ntheme = dark\n";
    assert_eq!(problems(text), [(2, 11, ProblemKind::BrokenList)]);
}

#[test]
fn a_repeated_section_is_a_duplicate() {
    assert_eq!(
        problems("[monitor.any]\nfps = 6\n[monitor.any] # ещё\nfit = \"cover\"\n"),
        [(
            3,
            1,
            ProblemKind::DuplicateSection {
                section: "monitor.any".into()
            }
        )]
    );
}

#[test]
fn quotes_that_are_not_closed_are_named_and_not_the_lines_below() {
    for text in [
        "[wallpaper.1.properties]\nt = \"\"\"abc\n[power]\nautomatic = true\n",
        "[wallpaper.1.properties]\nt = \"\"\"abc",
        "[wallpaper.1.properties]\nt = '''abc\n# it's\n[power]\n",
        // The next text closes this one, and its own words are left over.
        "[wallpaper.1.properties]\nt = \"\"\"abc\nu = \"\"\"def\"\"\"\n",
    ] {
        assert_eq!(
            problems(text),
            [(2, 5, ProblemKind::QuoteNotClosed)],
            "{text}"
        );
    }
    // Closed, but with an escape there is none of.
    let text = "[wallpaper.1.properties]\nt = \"\"\"a\nb\\w\n\"\"\"\n";
    assert_eq!(problems(text), [(2, 5, ProblemKind::Backslash)]);
    accepted("[wallpaper.1.properties]\nt = \"\"\"a # \"b\"\n[x] \"\"\"\"\"\nu = '\"\"\"'\n");
}

#[test]
fn a_large_broken_text_is_not_read_a_hundred_times() {
    let started = "a b\n".repeat(1 << 18);
    let found = problems(&started).len();
    assert!((1..10).contains(&found), "{found}");
    assert_eq!(problems(&"a b\n".repeat(200)).len(), 100);
}

#[test]
fn advice_leads_to_the_right_place() {
    assert_eq!(
        problems("wallpaper = 5\nfps = 60\n"),
        [
            (1, 1, ProblemKind::WallpaperWithoutMonitor),
            (
                2,
                1,
                ProblemKind::BelongsTo {
                    sections: vec![SectionKind::Monitor]
                }
            ),
        ]
    );
    assert_eq!(
        only("[monitor.any]\nmouse = true"),
        ProblemKind::BelongsTo {
            sections: vec![SectionKind::Wallpaper, SectionKind::Input]
        }
    );
    assert_eq!(
        only("[[monitor.DP-1]]\nfps = 60"),
        ProblemKind::DoubleBrackets {
            section: "monitor.DP-1".into()
        }
    );
    let own = |text: &str, expected: &str| match only(text) {
        ProblemKind::UnknownWallpaperKey { properties, .. } => assert_eq!(properties, expected),
        other => panic!("{other:?}"),
    };
    own(
        "[wallpaper.1]\nschemecolor = \"#fff\"",
        "wallpaper.1.properties",
    );
    own(
        "[wallpaper.\"a b\".on.DP-2]\nx = 1",
        "wallpaper.\"a b\".on.DP-2.properties",
    );
    let address = "https://steamcommunity.com/sharedfiles/filedetails/?id=3412342109";
    for text in [
        format!("[monitor.any]\nwallpaper = \"{address}\""),
        format!("[wallpaper.\"{address}\"]\nvolume = 1"),
    ] {
        assert_eq!(only(&text), ProblemKind::WorkshopAddress);
    }
}

#[test]
fn bytes_that_are_not_text_have_a_place() {
    let reading = read(b"# ok\nfps = \xff\n");
    assert_eq!(reading.settings, None);
    let [problem] = &reading.problems[..] else {
        panic!("{:?}", reading.problems);
    };
    assert_eq!(problem.kind, ProblemKind::NotUtf8);
    assert_eq!(problem.place, Place { line: 2, column: 7 });
}

#[test]
fn a_problem_never_repeats_the_value() {
    let text = "[wallpaper.1.properties]\ntoken = [\"s3cret\"]\n[monitor.any]\nfps = \"s3cret\"\n";
    let shown = format!("{:?}", read(text.as_bytes()).problems);
    assert!(!shown.contains("s3cret"), "{shown}");
    let shown = format!("{:?}", read(b"[monitor.any]\nfps = s3cret\n").problems);
    assert!(!shown.contains("s3cret"), "{shown}");
}

pub(super) const RETIRED: &[Retired] = &[
    Retired {
        section: SectionKind::Monitor,
        key: "rate",
        replacement: Some("fps"),
    },
    Retired {
        section: SectionKind::Window,
        key: "animations",
        replacement: None,
    },
];

#[test]
fn a_retired_key_is_a_note_and_still_acts() {
    let text = "[monitor.any]\nrate = 75\n[window]\nanimations = true\n";
    let (reading, _) = read_with(text, RETIRED);
    assert!(reading.is_valid());
    assert!(
        reading
            .problems
            .iter()
            .all(|problem| problem.severity() == Severity::Note)
    );
    assert_eq!(
        reading.problems[0].kind,
        ProblemKind::Retired {
            replacement: Some("fps")
        }
    );
    let settings = reading.settings.expect("TOML");
    assert_eq!(settings.monitors[&named("any")].fps, Fps::cap(75));

    for both in ["fps = 30\nrate = 75", "rate = 75\nfps = 30"] {
        let (reading, _) = read_with(&format!("[monitor.any]\n{both}\n"), RETIRED);
        let settings = reading.settings.expect("TOML");
        assert_eq!(settings.monitors[&named("any")].fps, Fps::cap(30), "{both}");
    }
}

#[test]
fn cut_and_random_text_never_panics() {
    for (end, _) in LARGE.char_indices() {
        read(&LARGE.as_bytes()[..end]);
    }
    for end in 0..LARGE.len() {
        read(&LARGE.as_bytes()[..end]);
    }
    let pieces = [
        "[",
        "]",
        "[[",
        "{",
        "}",
        "\"",
        "'",
        "\"\"\"",
        "=",
        ".",
        ",",
        "#",
        "\n",
        "\r\n",
        "\r",
        " ",
        "\\",
        "1",
        "-",
        "monitor",
        "any",
        "fps",
        "wallpaper",
        "\u{feff}",
        "ё",
        "\0",
        "1,5",
        "true",
    ];
    let mut dice = Dice(0x5eed);
    for _ in 0..20_000 {
        let text: String = (0..dice.below(16)).map(|_| *dice.pick(&pieces)).collect();
        let reading = read(text.as_bytes());
        assert!(
            reading.settings.is_some() || !reading.problems.is_empty(),
            "a refused text has a reason: {text:?}"
        );
        for problem in reading.problems {
            assert!(
                problem.place.line <= text.matches('\n').count() + 1,
                "{text:?}"
            );
        }
    }
    let deep = "[".repeat(100_000);
    read(format!("a = {deep}").as_bytes());
}

#[test]
fn a_repeated_section_has_its_whole_name() {
    let twice = |header: &str| {
        let text = format!("[monitor.\"LG [4K] #1\"]\nfps = 6\n{header} # ] ещё\n");
        let found = problems(&text);
        assert_eq!(found.len(), 1, "{found:?}");
        found[0].2.clone()
    };
    let section = "monitor.\"LG [4K] #1\"".to_owned();
    assert_eq!(
        twice("[monitor.\"LG [4K] #1\"]"),
        ProblemKind::DuplicateSection {
            section: section.clone()
        }
    );
    assert_eq!(
        twice("[[monitor.\"LG [4K] #1\"]]"),
        ProblemKind::DoubleBrackets { section }
    );
}

#[test]
fn braces_that_are_not_closed_are_named_and_not_the_lines_below() {
    for text in [
        "[monitor]\nany = { fps = 60\n[power]\nautomatic = true\nfoo = bar\n",
        "[monitor]\nany = {\n  fps = 60,\n\n[power]\nwhen_idle = \"play\"\n",
        "[monitor]\nany = { fps = 60",
    ] {
        assert_eq!(problems(text), [(2, 7, ProblemKind::BrokenList)], "{text}");
    }
    // Closed ones: the mistake is on its own line.
    let text = "[monitor]\nany = { # {\n  fit = cover,\n  fps = 60 }\n[power]\nautomatic = True\n";
    assert_eq!(
        problems(text),
        [
            (3, 9, ProblemKind::NeedsQuotes),
            (6, 13, ProblemKind::Capitals),
        ]
    );
}
