//! Edits of single keys.
//!
//! An edit is cut into the text at the positions the document parser reports;
//! nothing is rendered anew. So every other byte stays: comments, order,
//! alignment, line endings, a missing newline at the end (decision
//! `architecture/settings-edits-cut-into-text`).

use std::ops::Range;

use toml_edit::{Document, Item, Key, TableLike, Value};

use crate::{
    names::{MonitorName, OneMonitor, WallpaperName},
    problem::Problem,
    read::{RETIRED, Retired, dotted, read_with},
    settings::{
        InputSetting, LibrarySetting, MonitorSetting, ON, PROPERTIES, PerformanceSetting,
        PowerSetting, SoundSetting, WallpaperSetting, WindowSetting, read_item,
    },
    value::{Property, Setting},
};

/// One key with its new value. No value removes the key, which means the default.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// In `[monitor.…]`.
    Monitor(MonitorName, MonitorSetting),
    /// In `[wallpaper.…]`.
    Wallpaper(WallpaperName, WallpaperSetting),
    /// In `[wallpaper.….properties]`, or in `[wallpaper.….on.….properties]`
    /// for the difference on one monitor.
    Property {
        /// The wallpaper.
        wallpaper: WallpaperName,
        /// The one monitor it is for.
        on: Option<OneMonitor>,
        /// The property.
        name: String,
        /// Its value.
        value: Option<Property>,
    },
    /// In `[power]`.
    Power(PowerSetting),
    /// In `[sound]`.
    Sound(SoundSetting),
    /// In `[input]`.
    Input(InputSetting),
    /// In `[performance]`.
    Performance(PerformanceSetting),
    /// In `[library]`.
    Library(LibrarySetting),
    /// In `[window]`.
    Window(WindowSetting),
}

impl Change {
    /// Sections from the top of the file, and the key.
    pub(crate) fn path(&self) -> (Vec<String>, String) {
        let (sections, key) = match self {
            Self::Monitor(name, setting) => {
                (vec!["monitor".to_owned(), name.to_string()], setting.key())
            }
            Self::Wallpaper(name, setting) => (
                vec!["wallpaper".to_owned(), name.to_string()],
                setting.key(),
            ),
            Self::Property {
                wallpaper,
                on,
                name,
                ..
            } => {
                let mut sections = vec!["wallpaper".to_owned(), wallpaper.to_string()];
                if let Some(monitor) = on {
                    sections.extend([ON.to_owned(), monitor.as_str().to_owned()]);
                }
                sections.push(PROPERTIES.to_owned());
                (sections, name.as_str())
            }
            Self::Power(setting) => (vec!["power".to_owned()], setting.key()),
            Self::Sound(setting) => (vec!["sound".to_owned()], setting.key()),
            Self::Input(setting) => (vec!["input".to_owned()], setting.key()),
            Self::Performance(setting) => (vec!["performance".to_owned()], setting.key()),
            Self::Library(setting) => (vec!["library".to_owned()], setting.key()),
            Self::Window(setting) => (vec!["window".to_owned()], setting.key()),
        };
        (sections, key.to_owned())
    }

    fn value(&self) -> Option<Value> {
        match self {
            Self::Monitor(_, setting) => setting.value(),
            Self::Wallpaper(_, setting) => setting.value(),
            Self::Property { value, .. } => value.as_ref().map(Setting::write),
            Self::Power(setting) => setting.value(),
            Self::Sound(setting) => setting.value(),
            Self::Input(setting) => setting.value(),
            Self::Performance(setting) => setting.value(),
            Self::Library(setting) => setting.value(),
            Self::Window(setting) => setting.value(),
        }
    }

    /// Whether `item` already means the new value, however it is spelled.
    fn is(&self, item: &Item) -> bool {
        match self {
            Self::Monitor(_, setting) => setting.is(item),
            Self::Wallpaper(_, setting) => setting.is(item),
            Self::Property { value, .. } => read_item(item).ok() == *value,
            Self::Power(setting) => setting.is(item),
            Self::Sound(setting) => setting.is(item),
            Self::Input(setting) => setting.is(item),
            Self::Performance(setting) => setting.is(item),
            Self::Library(setting) => setting.is(item),
            Self::Window(setting) => setting.is(item),
        }
    }
}

/// `text` with the `changes` made, in their order. Keys of earlier releases
/// are corrected on the way.
///
/// The comment of a removed key stays where it was. A section that lost its
/// last key goes too, unless a comment belongs to it.
///
/// # Errors
///
/// The problems of a text that is not accepted: a program does not write into
/// a file it does not understand.
pub fn edit(text: &str, changes: &[Change]) -> Result<String, Vec<Problem>> {
    edit_with(text, changes, RETIRED)
}

/// [`edit`] with a table of retired keys.
pub(crate) fn edit_with(
    text: &str,
    changes: &[Change],
    retired: &[Retired],
) -> Result<String, Vec<Problem>> {
    let (reading, lines) = read_with(text, retired);
    if !reading.is_valid() {
        return Err(reading.problems);
    }
    let mut text = text.to_owned();
    for line in &lines {
        let (key, sections) = line.path.split_last().expect("a key has a name");
        let place = Slot::find(&text, sections, key);
        text = match line.replacement {
            Some(new) if place.item(new).is_none() => place.rename(new),
            _ => place.remove(),
        };
    }
    for change in changes {
        let (sections, key) = change.path();
        let place = Slot::find(&text, &sections, &key);
        text = match (place.item(&key), change.value()) {
            (Some(item), _) if change.is(item) => continue,
            (Some(_), Some(value)) => place.replace(&value),
            (Some(_), None) => place.remove(),
            (None, Some(value)) => place.insert(&value),
            (None, None) => continue,
        };
    }
    Ok(text)
}

/// Where a key is, or would be.
struct Slot<'a> {
    text: &'a str,
    document: Document<&'a str>,
    sections: &'a [String],
    key: &'a str,
}

impl<'a> Slot<'a> {
    fn find(text: &'a str, sections: &'a [String], key: &'a str) -> Self {
        Self {
            text,
            document: Document::parse(text).expect("only edits of a parsed text are made"),
            sections,
            key,
        }
    }

    /// The existing sections of the path, from the top of the file.
    fn chain(&self) -> Vec<&Item> {
        let mut chain = vec![self.document.as_item()];
        for name in self.sections {
            let next = entries(chain[chain.len() - 1]).get(name);
            let Some(next) = next.filter(|item| item.is_table_like()) else {
                break;
            };
            chain.push(next);
        }
        chain
    }

    /// The section of the key, if it exists.
    fn table(&self) -> Option<&dyn TableLike> {
        self.chain()
            .get(self.sections.len())
            .map(|section| entries(section))
    }

    /// `key` in that section.
    fn item(&self, key: &str) -> Option<&Item> {
        self.table()?.get(key)
    }

    /// Bytes of the key and of its value.
    fn spans(&self) -> (Range<usize>, Range<usize>) {
        let table = self.table().expect("the key exists");
        let key = table.key(self.key).and_then(Key::span);
        let item = table.get(self.key).and_then(Item::span);
        (
            key.expect("a parsed key has a place"),
            item.expect("a parsed value has a place"),
        )
    }

    fn cut(&self, range: Range<usize>, with: &str) -> String {
        let (before, after) = (&self.text[..range.start], &self.text[range.end..]);
        [before, with, after].concat()
    }

    fn rename(&self, new: &str) -> String {
        self.cut(self.spans().0, new)
    }

    fn replace(&self, value: &Value) -> String {
        self.replace_in_list(value)
            .unwrap_or_else(|| self.cut(self.spans().1, &value.to_string()))
    }

    /// The new list, if it is the old one without some values and with others
    /// after them: only those are cut out and put in, so that the comments of
    /// the rest stay. The comment of a value that goes stays too, as with a key.
    fn replace_in_list(&self, value: &Value) -> Option<String> {
        let old = self.item(self.key)?.as_array()?;
        let mut wanted = value.as_array()?.iter().peekable();
        let mut last_kept = None;
        let mut gone = Vec::new();
        for value in old {
            let same = |next: &&Value| next.as_str().is_some() && next.as_str() == value.as_str();
            if wanted.next_if(same).is_some() {
                last_kept = Some(value.span()?.end);
            } else {
                gone.push(value.span()?);
            }
        }
        // Without a kept value there is nothing to put another one after.
        let last_kept = last_kept?;
        let mut cuts = Vec::new();
        let last = old.iter().last()?.span()?;
        if last.end > last_kept && self.comma_after(last.end).is_none() {
            // The last kept value ends the list now, which had no comma there.
            cuts.extend(self.comma_after(last_kept));
        }
        for place in gone {
            let comma = self.comma_after(place.end);
            let end = comma.as_ref().map_or(place.end, |comma| comma.end);
            let (start, line_end) = (self.line_start(place.start), self.line_end(end));
            let alone = [&self.text[start..place.start], &self.text[end..line_end]]
                .iter()
                .all(|rest| rest.trim().is_empty())
                && self.text[place.end..end].trim_matches(' ').len() <= 1;
            if alone {
                cuts.push(start..self.next_line(end));
            } else {
                cuts.push(place);
                cuts.extend(comma);
            }
        }
        let added: String = wanted.map(|value| format!(", {value}")).collect();
        let mut text = self.text.to_owned();
        // From the end, so that the earlier places stay right.
        cuts.sort_unstable_by_key(|place| std::cmp::Reverse(place.start));
        for place in cuts.iter().filter(|place| place.start >= last_kept) {
            text.replace_range(place.clone(), "");
        }
        text.insert_str(last_kept, &added);
        for place in cuts.iter().filter(|place| place.start < last_kept) {
            text.replace_range(place.clone(), "");
        }
        Some(text)
    }

    /// The comma after the value that ends at `at`, with the blanks behind it.
    fn comma_after(&self, at: usize) -> Option<Range<usize>> {
        let comma = at + self.skip_blank(at);
        let rest = self.text[comma..].strip_prefix(',')?;
        let blank = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        // Blanks in front of a comment stay with it.
        let blank = if rest[blank..].starts_with('#') {
            0
        } else {
            blank
        };
        Some(comma..comma + 1 + blank)
    }

    fn remove(&self) -> String {
        let (key, value) = self.spans();
        if let Some(braces) = self.braces() {
            return self.remove_inline(braces, key, value);
        }
        let start = self.line_start(key.start);
        let tail = &self.text[value.end..self.line_end(value.end)];
        if let Some(comment) = tail.find('#') {
            // Indentation stays with the comment.
            let line = &self.text[start..];
            let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
            return self.cut(start + indent..value.end + comment, "");
        }
        let text = self.cut(start..self.next_line(value.end), "");
        Slot::find(&text, self.sections, self.key).without_empty_section()
    }

    /// The text without the header of the section, if nothing but the header
    /// is left of it.
    fn without_empty_section(self) -> String {
        let chain = self.chain();
        let header = chain
            .get(self.sections.len())
            .and_then(|section| section.as_table())
            .filter(|table| table.is_empty())
            .and_then(|table| table.span());
        let Some(header) = header else {
            return self.text.to_owned();
        };
        let start = self.line_start(header.start);
        let body = self.next_line(header.end);
        let (own_end, end) = self
            .headers()
            .into_iter()
            .find(|next| *next > header.start)
            .map_or((self.text.len(), self.text.len()), |next| {
                let gap = self.gap_above(next).max(body);
                let blank = self.text[gap..].len() - self.text[gap..].trim_start().len();
                (gap, self.line_start(gap + blank))
            });
        let commented_above = self.text[self.first_line_start()..start]
            .lines()
            .next_back()
            .is_some_and(|line| line.trim_start().starts_with('#'));
        if commented_above
            || self.text[header.end..own_end].contains('#')
            || self.text[body..]
                .trim_start_matches([' ', '\t'])
                .starts_with('#')
        {
            return self.text.to_owned();
        }
        // The section was the last one: the blank lines before it go as well.
        let start = if end == self.text.len() {
            self.next_line(self.text[..start].trim_end().len())
                .min(start)
        } else {
            start
        };
        self.cut(start..end, "")
    }

    fn insert(&self, value: &Value) -> String {
        let chain = self.chain();
        let depth = chain.len() - 1;
        let section = chain[depth];
        let missing = &self.sections[depth..];
        let entry = format!("{} = {value}", dotted(&[self.key]));

        if let Some(braces) = self.braces() {
            // Sections that do not exist yet become braces of their own.
            let entry = missing.iter().rev().fold(entry, |entry, name| {
                format!("{} = {{ {entry} }}", dotted(&[name]))
            });
            let entry = self.repeated_names(&chain) + &entry;
            return match last_value(section) {
                Some(end) => self.cut(end..end, &format!(", {entry}")),
                None => {
                    let open = braces.start + 1;
                    let closes = self.text[open..].starts_with('}');
                    self.cut(
                        open..open,
                        &format!(" {entry}{}", if closes { " " } else { "" }),
                    )
                }
            };
        }
        let table = section.as_table().expect("only braces hold other tables");
        if missing.is_empty() && table.is_dotted() {
            let end = last_value(section).expect("a dotted name leads to a value");
            return self.insert_line(end, &(self.repeated_names(&chain) + &entry));
        }
        // A section known only from headers below it (`[wallpaper.1.properties]`)
        // has no lines of its own and gets a header like a new one.
        if missing.is_empty() && !table.is_implicit() {
            let end = last_value(section)
                .or_else(|| table.span().map(|header| header.end))
                .expect("a section with a header has a place");
            return self.insert_line(end, &entry);
        }
        let at = if depth == 0 {
            self.text.len()
        } else {
            self.end_of_family(section)
        };
        self.insert_section(at, &entry)
    }

    /// Adds a section with one key, set apart by blank lines.
    fn insert_section(&self, at: usize, entry: &str) -> String {
        let newline = self.newline();
        let (before, after) = self.text.split_at(at);
        let mut section = String::new();
        if !before.is_empty() && !before.ends_with('\n') {
            section += newline;
        }
        let first = before.trim_start_matches('\u{feff}').trim().is_empty();
        if !first && !before.ends_with("\n\n") && !before.ends_with("\n\r\n") {
            section += newline;
        }
        section += &format!("[{}]{newline}{entry}{newline}", dotted(self.sections));
        if !after.is_empty() && !after.starts_with(['\n', '\r']) {
            section += newline;
        }
        self.cut(at..at, &section)
    }

    /// Adds a line after the one with the byte `end`, indented like it.
    fn insert_line(&self, end: usize, entry: &str) -> String {
        let newline = self.newline();
        let at = self.next_line(end);
        let line = &self.text[self.line_start(end)..end];
        let indent = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
        if self.text[..at].ends_with('\n') {
            self.cut(at..at, &format!("{indent}{entry}{newline}"))
        } else {
            self.cut(at..at, &format!("{newline}{indent}{entry}{newline}"))
        }
    }

    /// The braces the last existing section of the path is written in.
    fn braces(&self) -> Option<Range<usize>> {
        self.chain()
            .into_iter()
            .rev()
            .filter_map(Item::as_inline_table)
            .find(|table| !table.is_dotted())
            .and_then(|table| table.span())
    }

    /// `monitor.any.` for a section written by dotted keys: the names that
    /// each of its lines repeats. Empty for any other section.
    fn repeated_names(&self, chain: &[&Item]) -> String {
        let dotted_from = chain
            .iter()
            .rposition(|section| !entries(section).is_dotted())
            .expect("the top of the file is not dotted");
        self.sections[dotted_from..chain.len() - 1]
            .iter()
            .map(|name| dotted(&[name]) + ".")
            .collect()
    }

    /// Where a new section goes to stand after the sections of `family`.
    fn end_of_family(&self, family: &Item) -> usize {
        let last = last_place(family);
        self.headers()
            .into_iter()
            .find(|header| *header > last)
            .map_or(self.text.len(), |next| {
                self.gap_above(next).max(self.next_line(last))
            })
    }

    /// Start of the blank lines above a header and the comment lines attached
    /// to it.
    fn gap_above(&self, header: usize) -> usize {
        let first = self.first_line_start();
        let mut at = self.line_start(header);
        let mut line_above = |fits: &dyn Fn(&str) -> bool| {
            if at <= first {
                return None;
            }
            let start = self.line_start(at - 1);
            let line = self.text[start..at].trim();
            fits(line).then(|| at = start)
        };
        while line_above(&|line| line.starts_with('#')).is_some() {}
        while line_above(&str::is_empty).is_some() {}
        at
    }

    /// Places of all headers, in the order of the text.
    fn headers(&self) -> Vec<usize> {
        fn collect(section: &Item, headers: &mut Vec<usize>) {
            for (_, item) in entries(section).iter() {
                if let Some(table) = item.as_table() {
                    if !table.is_dotted() {
                        headers.extend(table.span().map(|header| header.start));
                    }
                    collect(item, headers);
                }
            }
        }
        let mut headers = Vec::new();
        collect(self.document.as_item(), &mut headers);
        headers.sort_unstable();
        headers
    }

    /// Removes an entry of `{ … }` with the comma that separated it.
    fn remove_inline(
        &self,
        braces: Range<usize>,
        key: Range<usize>,
        value: Range<usize>,
    ) -> String {
        // Values before this one end before it; what lies between is
        // the comma, blanks, comments and the leading names of a dotted key.
        let mut ends = Vec::new();
        value_ends(self.document.as_item(), &mut ends);
        let previous = ends
            .into_iter()
            .filter(|end| braces.contains(end) && *end <= key.start)
            .max();
        if let Some(previous) = previous {
            let comma = previous + self.skip_blank(previous);
            let start = comma + 1 + self.skip_blank(comma + 1);
            return if self.text[comma + 1..start].contains(['#', '\n']) {
                [
                    &self.text[..comma],
                    &self.text[comma + 1..start],
                    &self.text[value.end..],
                ]
                .concat()
            } else {
                self.cut(previous..value.end, "")
            };
        }
        let open = braces.start + 1;
        let start = open + self.skip_blank(open);
        let after = value.end + self.skip_blank(value.end);
        if self.text[after..].starts_with(',') {
            let gap = &self.text[value.end..after];
            let kept = if gap.contains('#') { gap } else { "" };
            let next = &self.text[after + 1..];
            [&self.text[..start], kept, next.trim_start_matches(' ')].concat()
        } else {
            self.cut(start..value.end, "")
        }
    }

    /// Bytes of blanks, line breaks and comments from `at`.
    fn skip_blank(&self, at: usize) -> usize {
        let mut rest = &self.text[at..];
        loop {
            rest = rest.trim_start_matches([' ', '\t', '\r', '\n']);
            if !rest.starts_with('#') {
                return self.text.len() - at - rest.len();
            }
            rest = rest.find('\n').map_or("", |newline| &rest[newline..]);
        }
    }

    fn line_start(&self, at: usize) -> usize {
        match self.text[..at].rfind('\n') {
            Some(newline) => newline + 1,
            None => self.first_line_start().min(at),
        }
    }

    /// Start of the first line: after the byte order mark, if there is one.
    fn first_line_start(&self) -> usize {
        self.text.len() - self.text.trim_start_matches('\u{feff}').len()
    }

    /// End of the line with the byte `at`, without its line break.
    fn line_end(&self, at: usize) -> usize {
        self.text[at..]
            .find('\n')
            .map_or(self.text.len(), |newline| at + newline)
    }

    fn next_line(&self, at: usize) -> usize {
        (self.line_end(at) + 1).min(self.text.len())
    }

    fn newline(&self) -> &'static str {
        if self.text.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        }
    }
}

/// The entries of a section.
fn entries(section: &Item) -> &dyn TableLike {
    section
        .as_table_like()
        .expect("only sections are put on the path")
}

/// End of the last value written in the section itself: under its header, by
/// its dotted keys or in its braces, but not under the headers below it.
fn last_value(section: &Item) -> Option<usize> {
    entries(section)
        .iter()
        .filter_map(|(_, item)| match item.as_table_like() {
            Some(table) if table.is_dotted() => last_value(item),
            _ => value_end(item),
        })
        .max()
}

/// End of every value of the section and of the sections below it.
fn value_ends(section: &Item, ends: &mut Vec<usize>) {
    for (_, item) in entries(section).iter() {
        ends.extend(value_end(item));
        if item.is_table_like() {
            value_ends(item, ends);
        }
    }
}

/// End of a value. A name inside braces that dotted keys lead through is no
/// value, although the parser gives it a place.
fn value_end(item: &Item) -> Option<usize> {
    item.as_value()
        .filter(|value| {
            !value
                .as_inline_table()
                .is_some_and(|table| table.is_dotted())
        })?
        .span()
        .map(|value| value.end)
}

/// End of everything the section and the sections below it hold.
fn last_place(section: &Item) -> usize {
    let header = section
        .as_table()
        .filter(|table| !table.is_dotted())
        .and_then(|table| table.span());
    let mut ends = Vec::from_iter(header.map(|header| header.end));
    value_ends(section, &mut ends);
    for (_, item) in entries(section).iter() {
        ends.extend(item.is_table().then(|| last_place(item)));
    }
    ends.into_iter().max().unwrap_or(0)
}
