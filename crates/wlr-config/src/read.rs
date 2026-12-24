//! From text to settings and every problem of the text.

use std::collections::BTreeMap;

use toml_edit::{Document, Item, Key, TableLike};

use crate::{
    names::{MonitorName, OneMonitor, WallpaperName},
    problem::{Expected, Place, Problem, ProblemKind, Severity, similar},
    settings::{ON, PROPERTIES, SectionKind, Settings, Wallpaper, read_item},
    syntax,
    value::Property,
};

/// Largest file that is read, in bytes.
pub const MAX_BYTES: u64 = 1 << 20;

/// What the text says.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    /// The keys that fit; `None` when the text is not TOML.
    pub settings: Option<Settings>,
    /// Every problem, in the order of the text.
    pub problems: Vec<Problem>,
}

impl Reading {
    /// Whether the file is accepted: there may be notes, but no errors.
    pub fn is_valid(&self) -> bool {
        self.problems
            .iter()
            .all(|problem| problem.severity() == Severity::Note)
    }
}

/// A key of an earlier release.
pub(crate) struct Retired {
    pub(crate) section: SectionKind,
    pub(crate) key: &'static str,
    /// The key of the same section that took its value; `None`: no longer needed.
    pub(crate) replacement: Option<&'static str>,
}

/// Keys of earlier releases. A line the program once wrote stays readable: it
/// gives a note, and the next edit corrects it.
pub(crate) const RETIRED: &[Retired] = &[];

/// Reads the bytes of a settings file.
pub fn read(bytes: &[u8]) -> Reading {
    match std::str::from_utf8(bytes) {
        Ok(text) => read_with(text, RETIRED).0,
        Err(error) => {
            let valid = &bytes[..error.valid_up_to()];
            let valid = std::str::from_utf8(valid).expect("valid up to here");
            Reading {
                settings: None,
                problems: vec![Problem {
                    place: Place::of(valid, valid.len()),
                    key: None,
                    kind: ProblemKind::NotUtf8,
                }],
            }
        }
    }
}

/// A retired key found in the text: its path and what replaces it.
pub(crate) struct RetiredLine {
    pub(crate) path: Vec<String>,
    pub(crate) replacement: Option<&'static str>,
}

/// [`read`] with a table of retired keys, and where those keys are.
pub(crate) fn read_with(text: &str, retired: &[Retired]) -> (Reading, Vec<RetiredLine>) {
    let Ok(document) = Document::parse(text) else {
        let reading = Reading {
            settings: None,
            problems: syntax::problems(text),
        };
        return (reading, Vec::new());
    };
    let mut reader = Reader {
        text,
        retired,
        path: Vec::new(),
        problems: Vec::new(),
        retired_lines: Vec::new(),
    };
    let settings = reader.settings(document.as_table());
    reader.problems.sort_by_key(|(offset, _)| *offset);
    let problems = reader
        .problems
        .into_iter()
        .map(|(_, found)| found)
        .collect();
    (
        Reading {
            settings: Some(settings),
            problems,
        },
        reader.retired_lines,
    )
}

struct Reader<'a> {
    text: &'a str,
    retired: &'a [Retired],
    /// Names from the top of the file to the current key.
    path: Vec<String>,
    /// Problems with their byte offsets.
    problems: Vec<(usize, Problem)>,
    retired_lines: Vec<RetiredLine>,
}

impl Reader<'_> {
    fn settings(&mut self, root: &dyn TableLike) -> Settings {
        let mut settings = Settings::default();
        self.each(root, |reader, key, item| {
            let Some(kind) = SectionKind::of_name(key.get()) else {
                return reader.unknown_at_top(key, item);
            };
            if kind == SectionKind::Wallpaper && item.is_value() && !item.is_table_like() {
                return reader.report(key.span(), ProblemKind::WallpaperWithoutMonitor);
            }
            let Some(table) = reader.table(key, item) else {
                return;
            };
            match kind {
                SectionKind::Monitor => reader.each(table, |reader, key, item| {
                    let Some(name) = MonitorName::parse(key.get()) else {
                        return reader.wrong_name(key, Expected::MonitorName);
                    };
                    let section = settings.monitors.entry(name).or_default();
                    reader.section(kind, key, item, &mut |key, item| section.take(key, item));
                }),
                SectionKind::Wallpaper => reader.each(table, |reader, key, item| {
                    let Some(name) = WallpaperName::parse(key.get()) else {
                        let kind = if is_address(key.get()) {
                            ProblemKind::WorkshopAddress
                        } else {
                            ProblemKind::WrongName {
                                expected: Expected::WallpaperName,
                            }
                        };
                        return reader.report(key.span(), kind);
                    };
                    let wallpaper = settings.wallpapers.entry(name).or_default();
                    reader.wallpaper(key, item, wallpaper);
                }),
                // Only a subsection of a wallpaper; never at the top.
                SectionKind::WallpaperOn => {}
                SectionKind::Power => {
                    reader.keys(kind, table, &mut |key, item| settings.power.take(key, item));
                }
                SectionKind::Sound => {
                    reader.keys(kind, table, &mut |key, item| settings.sound.take(key, item));
                }
                SectionKind::Input => {
                    reader.keys(kind, table, &mut |key, item| settings.input.take(key, item));
                }
                SectionKind::Performance => reader.keys(kind, table, &mut |key, item| {
                    settings.performance.take(key, item)
                }),
                SectionKind::Library => {
                    reader.keys(kind, table, &mut |key, item| {
                        settings.library.take(key, item)
                    });
                }
                SectionKind::Window => {
                    reader.keys(kind, table, &mut |key, item| {
                        settings.window.take(key, item)
                    });
                }
            }
        });
        settings
    }

    fn wallpaper(&mut self, key: &Key, item: &Item, wallpaper: &mut Wallpaper) {
        let Some(table) = self.table(key, item) else {
            return;
        };
        self.each(table, |reader, key, item| match key.get() {
            PROPERTIES => reader.properties(key, item, &mut wallpaper.properties),
            ON => {
                let Some(monitors) = reader.table(key, item) else {
                    return;
                };
                reader.each(monitors, |reader, key, item| {
                    let Some(name) = OneMonitor::parse(key.get()) else {
                        return reader.wrong_name(key, Expected::OneMonitor);
                    };
                    let Some(table) = reader.table(key, item) else {
                        return;
                    };
                    let own = wallpaper.on.entry(name).or_default();
                    reader.each(table, |reader, key, item| match key.get() {
                        PROPERTIES => reader.properties(key, item, own),
                        _ => reader.unfit_key(SectionKind::WallpaperOn, key),
                    });
                });
            }
            _ => reader.key(
                SectionKind::Wallpaper,
                table,
                key,
                item,
                &mut |key, item| wallpaper.common.take(key, item),
            ),
        });
    }

    fn properties(&mut self, key: &Key, item: &Item, into: &mut BTreeMap<String, Property>) {
        let Some(table) = self.table(key, item) else {
            return;
        };
        self.each(table, |reader, key, item| match read_item(item) {
            Ok(value) => {
                into.insert(key.get().to_owned(), value);
            }
            Err(expected) => reader.wrong_value(key, item, expected),
        });
    }

    fn section(&mut self, kind: SectionKind, key: &Key, item: &Item, take: &mut Take<'_>) {
        if let Some(table) = self.table(key, item) {
            self.keys(kind, table, take);
        }
    }

    fn keys(&mut self, kind: SectionKind, table: &dyn TableLike, take: &mut Take<'_>) {
        self.each(table, |reader, key, item| {
            reader.key(kind, table, key, item, take)
        });
    }

    fn key(
        &mut self,
        kind: SectionKind,
        table: &dyn TableLike,
        key: &Key,
        item: &Item,
        take: &mut Take<'_>,
    ) {
        if kind.keys().contains(&key.get()) {
            if let Err(expected) = take(key.get(), item) {
                self.wrong_value(key, item, expected);
            }
            return;
        }
        let retired = self.retired;
        let Some(line) = retired
            .iter()
            .find(|line| line.section == kind && line.key == key.get())
        else {
            return self.unfit_key(kind, key);
        };
        self.report(
            key.span(),
            ProblemKind::Retired {
                replacement: line.replacement,
            },
        );
        self.retired_lines.push(RetiredLine {
            path: self.path.clone(),
            replacement: line.replacement,
        });
        // The value acts under its new name, unless the new key is there too.
        if let Some(replacement) = line.replacement
            && !table.contains_key(replacement)
            && let Err(expected) = take(replacement, item)
        {
            self.wrong_value(key, item, expected);
        }
    }

    /// Calls `visit` for every entry with [`Self::path`] pointing at it.
    fn each(&mut self, table: &dyn TableLike, mut visit: impl FnMut(&mut Self, &Key, &Item)) {
        for (name, item) in table.iter() {
            let key = table.key(name).expect("the entry is in the table");
            self.path.push(name.to_owned());
            visit(self, key, item);
            self.path.pop();
        }
    }

    fn table<'t>(&mut self, key: &Key, item: &'t Item) -> Option<&'t dyn TableLike> {
        let table = item.as_table_like();
        if item.is_array_of_tables() {
            let section = dotted(&self.path);
            self.report(key.span(), ProblemKind::DoubleBrackets { section });
        } else if table.is_none() {
            self.wrong_value(key, item, Expected::Section);
        }
        table
    }

    fn unknown_at_top(&mut self, key: &Key, item: &Item) {
        let name = key.get();
        let sections = owners(name);
        let similar = similar(name, &SectionKind::TOP_NAMES);
        let kind = if !sections.is_empty() {
            ProblemKind::BelongsTo { sections }
        } else if item.is_table_like() || item.is_array_of_tables() {
            ProblemKind::UnknownSection { similar }
        } else {
            ProblemKind::UnknownKey {
                section: None,
                similar,
            }
        };
        self.report(key.span(), kind);
    }

    /// A key that `kind` does not take.
    fn unfit_key(&mut self, kind: SectionKind, key: &Key) {
        self.report(key.span(), unfit_key(kind, &self.path));
    }

    fn wrong_name(&mut self, key: &Key, expected: Expected) {
        self.report(key.span(), ProblemKind::WrongName { expected });
    }

    fn wrong_value(&mut self, key: &Key, item: &Item, expected: Expected) {
        self.report(
            item.span().or_else(|| key.span()),
            unfit_value(expected, item),
        );
    }

    fn report(&mut self, span: Option<std::ops::Range<usize>>, kind: ProblemKind) {
        let offset = span.map_or(0, |span| span.start);
        let problem = Problem {
            place: Place::of(self.text, offset),
            key: Some(dotted(&self.path)),
            kind,
        };
        self.problems.push((offset, problem));
    }
}

type Take<'a> = dyn FnMut(&str, &Item) -> Result<(), Expected> + 'a;

/// What is wrong with the key at the end of `path`, which `kind` does not take.
pub(crate) fn unfit_key(kind: SectionKind, path: &[String]) -> ProblemKind {
    let (key, section) = path.split_last().expect("a key has a path");
    let sections = owners(key);
    let similar = similar(key, kind.keys());
    if !sections.is_empty() {
        ProblemKind::BelongsTo { sections }
    } else if matches!(kind, SectionKind::Wallpaper | SectionKind::WallpaperOn) {
        ProblemKind::UnknownWallpaperKey {
            properties: format!("{}.{PROPERTIES}", dotted(section)),
            similar,
        }
    } else {
        ProblemKind::UnknownKey {
            section: Some(kind),
            similar,
        }
    }
}

/// What is wrong with a value that is not the `expected` one.
pub(crate) fn unfit_value(expected: Expected, item: &Item) -> ProblemKind {
    match (expected, item.as_str()) {
        (Expected::Wallpaper, Some(text)) if is_address(text) => ProblemKind::WorkshopAddress,
        _ => ProblemKind::WrongValue { expected },
    }
}

/// Where the key or section with this full name (as in a [`Problem`] or a
/// `Remark`) stands in `text`.
pub fn place_of(text: &str, full_name: &str) -> Option<Place> {
    let path = Key::parse(full_name).ok()?;
    let document = Document::parse(text).ok()?;
    let (last, sections) = path.split_last()?;
    let mut table: &dyn TableLike = document.as_table();
    for section in sections {
        table = table.get(section.get())?.as_table_like()?;
    }
    let header = table.get(last.get())?.as_table();
    // Of a section the header; one known only from others below has none.
    let span = header
        .filter(|table| !table.is_dotted())
        .and_then(toml_edit::Table::span)
        .or_else(|| table.key(last.get())?.span())?;
    Some(Place::of(text, span.start))
}

/// The sections that take `key`.
fn owners(key: &str) -> Vec<SectionKind> {
    SectionKind::TOP
        .into_iter()
        .filter(|kind| kind.keys().contains(&key))
        .collect()
}

/// Whether `text` is the address of a page rather than a name.
fn is_address(text: &str) -> bool {
    text.contains("://") || text.contains("steamcommunity.com/")
}

/// `monitor."DELL U2720Q".fps`.
pub(crate) fn dotted(path: &[impl AsRef<str>]) -> String {
    let names: Vec<String> = path
        .iter()
        .map(|name| Key::new(name.as_ref()).display_repr().into_owned())
        .collect();
    names.join(".")
}
