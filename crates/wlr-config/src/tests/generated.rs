//! Edits of generated files: every form of keys, sections, braces, quotes,
//! comments and line ends, with every other byte compared.

use std::collections::{BTreeMap, BTreeSet};

use toml_edit::{Document, TableLike};
use wlr_control::protocol::{Fit, PlaybackRate, Position};

use super::{Dice, number, one, wallpaper};
use crate::{
    Change, Fps, LibrarySetting, MonitorName, MonitorSetting, Name, PowerSetting, Property, Shown,
    UserPath, UserPaths, WallpaperSetting, Whole, edit, read,
};

/// Values by their full names, as spelled.
type Flat = BTreeMap<Vec<String>, String>;

fn flat(text: &str) -> Flat {
    fn collect(text: &str, table: &dyn TableLike, path: &mut Vec<String>, flat: &mut Flat) {
        for (name, item) in table.iter() {
            path.push(name.to_owned());
            match item.as_table_like() {
                Some(table) => collect(text, table, path, flat),
                None => {
                    let span = item.span().expect("a place");
                    flat.insert(path.clone(), text[span].to_owned());
                }
            }
            path.pop();
        }
    }
    let document = Document::parse(text).expect("TOML");
    let mut flat = Flat::new();
    collect(text, document.as_table(), &mut Vec::new(), &mut flat);
    flat
}

const MONITORS: [&str; 6] = [
    "any",
    "DP-1",
    "eDP-1",
    "DELL U2720Q",
    "Монитор.\"x\" 🖥",
    "LG [4K] #1",
];
const WALLPAPERS: [&str; 6] = [
    "1",
    "2282120494",
    "aurora",
    "мои обои.v2",
    "~/Обои/a b",
    "it's \"q\" #1",
];
const PROPERTIES: [&str; 6] = [
    "a",
    "schemecolor",
    "имя с пробелом",
    "x.y",
    "on",
    "properties",
];

fn owned(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn pick(dice: &mut Dice, items: &[&'static str]) -> &'static str {
    items[dice.below(items.len())]
}

fn one_in(dice: &mut Dice, count: usize) -> bool {
    dice.below(count) == 0
}

/// `name` bare or in either quotes, now and then with escapes.
fn quoted(dice: &mut Dice, name: &str) -> String {
    let bare = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
    if bare && !one_in(dice, 5) {
        return name.to_owned();
    }
    if !name.contains('\'') && one_in(dice, 2) {
        return format!("'{name}'");
    }
    let mut text = String::from("\"");
    for c in name.chars() {
        match c {
            '"' | '\\' => text.extend(['\\', c]),
            c if one_in(dice, 12) => text += &format!("\\U{:08X}", u32::from(c)),
            c => text.push(c),
        }
    }
    text + "\""
}

fn joined(dice: &mut Dice, names: &[String], separator: &str) -> String {
    let names: Vec<_> = names.iter().map(|name| quoted(dice, name)).collect();
    names.join(separator)
}

/// A key with a valid value; `long`: values over several lines, too.
fn entry(dice: &mut Dice, long: bool) -> (Vec<String>, &'static str) {
    match dice.below(9) {
        0..=2 => {
            let (key, values): (_, &[_]) = *dice.pick(&[
                (
                    "fps",
                    &["60", "+30", "0x10", "\"refresh/2\"", "'refresh'"][..],
                ),
                (
                    "wallpaper",
                    &["5", "\"5\"", "\"none\"", "'~/a # b'", "\"имя\""],
                ),
                ("when_covered", &["\"play\"", "'15fps'", "\"15 fps\""]),
                ("fit", &["\"cover\"", "'contain'"]),
                ("position", &["[0, 1]", "[ 0.5 , 0.5, ]"]),
            ]);
            (
                owned(&["monitor", pick(dice, &MONITORS), key]),
                pick(dice, values),
            )
        }
        3..=4 => {
            let (key, values): (_, &[_]) = *dice.pick(&[
                ("volume", &["0", "30"][..]),
                ("muted", &["true"]),
                ("speaker", &["\"# not a comment\"", "'[power]'"]),
                ("speed", &["1.25", "2"]),
            ]);
            (
                owned(&["wallpaper", pick(dice, &WALLPAPERS), key]),
                pick(dice, values),
            )
        }
        5..=6 => {
            let mut path = owned(&["wallpaper", pick(dice, &WALLPAPERS)]);
            if one_in(dice, 2) {
                path.extend(owned(&["on", pick(dice, &MONITORS[1..])]));
            }
            path.extend(owned(&["properties", pick(dice, &PROPERTIES)]));
            let value = if long && one_in(dice, 3) {
                pick(
                    dice,
                    &[
                        "\"\"\"\n[monitor.any]\n# not a comment\nfps = 7\n\"\"\"",
                        "'''a\n\n[power]'''",
                    ],
                )
            } else {
                pick(
                    dice,
                    &[
                        "1",
                        "true",
                        "\"#3366cc\"",
                        "'# = [x]'",
                        "\"Казань, 🌧\"",
                        "1_000",
                    ],
                )
            };
            (path, value)
        }
        7 => {
            let (section, key, value) = *dice.pick(&[
                ("power", "automatic", "true"),
                ("power", "idle_after", "\"15 min\""),
                ("window", "theme", "'dark'"),
                ("performance", "keep_recent", "8"),
            ]);
            (owned(&[section, key]), value)
        }
        _ => {
            let value = if long {
                "[\n  \"~/A\", # inA\n  # inB\n  '/b',\n]"
            } else {
                "[\"~/A\", '/b,c']"
            };
            (
                owned(&["library", pick(dice, &["folders", "skip_folders"])]),
                value,
            )
        }
    }
}

type Entries = Vec<(Vec<String>, &'static str)>;

/// Entries below the first name of `entries[0]`, and the others.
fn split_first(entries: Entries) -> (Entries, Entries) {
    let name = entries[0].0[0].clone();
    let (below, others): (Entries, Entries) = entries
        .into_iter()
        .partition(|(path, _)| path.len() > 1 && path[0] == name);
    let below = below
        .into_iter()
        .map(|(path, value)| (path[1..].to_vec(), value))
        .collect();
    (below, others)
}

struct Writer<'a> {
    dice: &'a mut Dice,
    comments: usize,
}

impl Writer<'_> {
    /// A comment with a number of its own, which looks like TOML.
    fn comment(&mut self) -> String {
        self.comments += 1;
        format!("# c{}; [x] = \"", self.comments)
    }

    fn noise(&mut self, text: &mut String) {
        while one_in(self.dice, 3) {
            if one_in(self.dice, 2) {
                *text += pick(self.dice, &["\n", "  \n", "\t\n"]);
            } else {
                *text += pick(self.dice, &["", "  "]);
                *text += &(self.comment() + "\n");
            }
        }
    }

    /// `{ … }` with nested braces and dotted keys, on one line or on several.
    fn braces(&mut self, mut entries: Entries, long: bool) -> String {
        let mut items = Vec::new();
        while !entries.is_empty() {
            if entries[0].0.len() == 1 {
                let (path, value) = entries.remove(0);
                items.push(format!("{} = {value}", quoted(self.dice, &path[0])));
                continue;
            }
            let name = entries[0].0[0].clone();
            let (below, others) = split_first(entries);
            entries = others;
            if one_in(self.dice, 3) {
                for (path, value) in below {
                    let first = quoted(self.dice, &name);
                    items.push(format!(
                        "{first}.{} = {value}",
                        joined(self.dice, &path, ".")
                    ));
                }
            } else {
                let first = quoted(self.dice, &name);
                items.push(format!("{first} = {}", self.braces(below, long)));
            }
        }
        if !(long && one_in(self.dice, 2)) {
            let space = pick(self.dice, &["", " "]);
            let comma = pick(self.dice, &[", ", ","]);
            return format!("{{{space}{}{space}}}", items.join(comma));
        }
        let mut text = String::from("{\n");
        let count = items.len();
        for (index, item) in items.into_iter().enumerate() {
            if one_in(self.dice, 4) {
                text += &format!("  {}\n", self.comment());
            }
            text += &format!("  {item}");
            if index + 1 < count || one_in(self.dice, 2) {
                text += ",";
            }
            if one_in(self.dice, 3) {
                text += &format!(" {}", self.comment());
            }
            text += "\n";
        }
        text + "}"
    }

    fn file(&mut self) -> String {
        let long = one_in(self.dice, 2);
        let mut entries = BTreeMap::new();
        for _ in 0..self.dice.below(9) {
            let (path, value) = entry(self.dice, long);
            entries.insert(path, value);
        }
        let mut sections: BTreeMap<Vec<String>, Entries> = BTreeMap::new();
        for (path, value) in entries {
            let header = if one_in(self.dice, 3) {
                self.dice.below(path.len())
            } else {
                path.len() - 1
            };
            sections
                .entry(path[..header].to_vec())
                .or_default()
                .push((path[header..].to_vec(), value));
        }
        for empty in [
            &["power"][..],
            &["monitor", "DP-1"],
            &["wallpaper", "1", "on"],
        ] {
            if one_in(self.dice, 8) {
                sections.entry(owned(empty)).or_default();
            }
        }
        let mut sections: Vec<_> = sections.into_iter().collect();
        for index in (1..sections.len()).rev() {
            let other = self.dice.below(index + 1);
            sections.swap(index, other);
        }
        sections.sort_by_key(|(header, _)| !header.is_empty());

        let mut text = String::new();
        for (header, mut entries) in sections {
            self.noise(&mut text);
            if !header.is_empty() {
                let space = pick(self.dice, &["", "", " "]);
                let dot = pick(self.dice, &[".", ".", " . "]);
                let name = joined(self.dice, &header, dot);
                text += pick(self.dice, &["", "", "  "]);
                text += &format!("[{space}{name}{space}]");
                if one_in(self.dice, 4) {
                    text += &format!(" {}", self.comment());
                }
                text += "\n";
            }
            let indent = pick(self.dice, &["", "", "  ", "\t"]);
            while !entries.is_empty() {
                self.noise(&mut text);
                let equals = pick(self.dice, &[" = ", "=", "   =  "]);
                text += indent;
                if entries[0].0.len() > 1 && one_in(self.dice, 2) {
                    text += &quoted(self.dice, &entries[0].0[0].clone());
                    let (below, others) = split_first(entries);
                    entries = others;
                    text += &format!("{equals}{}", self.braces(below, long));
                } else {
                    let (path, value) = entries.remove(0);
                    let dot = pick(self.dice, &[".", " . "]);
                    text += &format!("{}{equals}{value}", joined(self.dice, &path, dot));
                }
                if one_in(self.dice, 4) {
                    text += &format!("  {}", self.comment());
                }
                text += "\n";
            }
        }
        self.noise(&mut text);
        if one_in(self.dice, 3) {
            text.truncate(text.trim_end_matches('\n').len());
        }
        if one_in(self.dice, 4) {
            text = text.replace('\n', "\r\n");
        }
        if one_in(self.dice, 5) {
            text.insert(0, '\u{feff}');
        }
        text
    }
}

/// A change and the full name of its key.
fn change(dice: &mut Dice) -> (Change, Vec<String>) {
    let remove = one_in(dice, 3);
    let whole = u32::try_from(dice.below(100) + 1).expect("small");
    match dice.below(8) {
        0..=2 => {
            let shown = Shown::Wallpaper(wallpaper(pick(dice, &WALLPAPERS)));
            let setting = match dice.below(4) {
                0 => MonitorSetting::Fps(Fps::cap(whole)),
                1 => MonitorSetting::Wallpaper(Some(shown)),
                2 => MonitorSetting::Fit(Some(Fit::Stretch)),
                _ => MonitorSetting::Position(Position::new(0.25, 1.0).ok()),
            };
            let setting = if remove { setting.cleared() } else { setting };
            let monitor = pick(dice, &MONITORS);
            let path = owned(&["monitor", monitor, setting.key()]);
            let name = MonitorName::parse(monitor).expect("a valid name");
            (Change::Monitor(name, setting), path)
        }
        3..=4 => {
            let setting = match dice.below(3) {
                0 => WallpaperSetting::Volume(Whole::new(whole)),
                1 => WallpaperSetting::Speed(PlaybackRate::from_hundredths(150)),
                _ => WallpaperSetting::Speaker(Name::new("# \"x\" [y]\\")),
            };
            let setting = if remove { setting.cleared() } else { setting };
            let name = pick(dice, &WALLPAPERS);
            let path = owned(&["wallpaper", name, setting.key()]);
            (Change::Wallpaper(wallpaper(name), setting), path)
        }
        5..=6 => {
            let on = one_in(dice, 2).then(|| pick(dice, &MONITORS[1..]));
            let (of, name) = (pick(dice, &WALLPAPERS), pick(dice, &PROPERTIES));
            let mut path = owned(&["wallpaper", of]);
            path.extend(on.iter().flat_map(|monitor| owned(&["on", monitor])));
            path.extend(owned(&["properties", name]));
            let value = match dice.below(3) {
                0 => number(f64::from(whole) / 4.0),
                1 => Property::Switch(false),
                _ => Property::Text("#cc3366".into()),
            };
            let change = Change::Property {
                wallpaper: wallpaper(of),
                on: on.map(one),
                name: name.into(),
                value: (!remove).then_some(value),
            };
            (change, path)
        }
        _ if one_in(dice, 2) => {
            let folders = ["~/Z", "/y,\""].map(|path| UserPath::new(path).expect("a path"));
            let folders = UserPaths::new(folders.to_vec()).filter(|_| !remove);
            (
                Change::Library(LibrarySetting::Folders(folders)),
                owned(&["library", "folders"]),
            )
        }
        _ => (
            Change::Power(PowerSetting::Automatic((!remove).then_some(false))),
            owned(&["power", "automatic"]),
        ),
    }
}

fn comments(text: &str) -> BTreeSet<&str> {
    text.match_indices("# c")
        .filter_map(|(start, _)| Some(&text[start..start + text[start..].find(';')?]))
        .collect()
}

/// Whether `after` is `before` with one piece cut in or replaced.
fn differs_in_one_piece(before: &str, after: &str, old: &str, new: &str) -> bool {
    before
        .match_indices(old)
        .any(|(at, _)| [&before[..at], new, &before[at + old.len()..]].concat() == after)
}

#[test]
fn an_edit_of_any_file_touches_only_its_key() {
    let mut dice = Dice(0x9e37_79b9);
    let mut files = 0;
    while files < 6_000 {
        let mut text = Writer {
            dice: &mut dice,
            comments: 0,
        }
        .file();
        if !read(text.as_bytes()).is_valid() {
            // Sections and dotted keys may meet in a way TOML does not allow.
            continue;
        }
        files += 1;
        assert_eq!(edit(&text, &[]).as_ref(), Ok(&text));
        for _ in 0..3 {
            let (change, path) = change(&mut dice);
            let changes = std::slice::from_ref(&change);
            let after = edit(&text, changes).expect("a valid text");
            let context = format!("{change:?}\n--- before\n{text}\n--- after\n{after}");
            assert_eq!(read(after.as_bytes()).problems, [], "{context}");

            let (mut old, mut new) = (flat(&text), flat(&after));
            let (before, now) = (old.remove(&path), new.remove(&path));
            assert_eq!(old, new, "another key changed: {context}");
            // What stands inside a replaced list goes with it.
            if !before.as_ref().is_some_and(|value| value.contains('#')) {
                assert!(comments(&text).is_subset(&comments(&after)), "{context}");
            }
            match (before, now) {
                (None, None) => assert_eq!(after, text, "{context}"),
                (Some(_), None) => {
                    let mut left = text.chars();
                    let cut_out = after.chars().all(|c| left.any(|other| other == c));
                    assert!(cut_out, "{context}");
                }
                (Some(old), Some(new)) => {
                    assert!(differs_in_one_piece(&text, &after, &old, &new), "{context}");
                }
                (None, Some(_)) => {
                    let same = |(a, b): &(char, char)| a == b;
                    let start = text.chars().zip(after.chars()).take_while(same).count();
                    let ends = text.chars().rev().zip(after.chars().rev());
                    let end = ends.take_while(same).count();
                    assert!(start + end >= text.chars().count(), "{context}");
                }
            }
            assert_eq!(
                text.starts_with('\u{feff}'),
                after.starts_with('\u{feff}'),
                "{context}"
            );
            assert_eq!(
                edit(&after, changes).as_ref(),
                Ok(&after),
                "again: {context}"
            );
            text = after;
        }
    }
}
