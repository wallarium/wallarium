//! Compiles the Slint UI of the picker window with the translations bundled,
//! and turns the same catalogues into tables for the strings built in Rust
//! (`src/i18n.rs`).

use std::{fmt::Write as _, path::Path};

/// Root of the catalogues: `<lang>/LC_MESSAGES/wlr-gui.po` (the layout Slint expects).
const TRANSLATIONS: &str = "translations";

fn main() {
    let config = slint_build::CompilerConfiguration::new()
        // "fluent", not "fluent-dark": the window sets Palette.color-scheme from
        // the chosen theme (ui/app.slint), so the std widgets follow it.
        .with_style("fluent".into())
        .with_bundled_translations(TRANSLATIONS)
        // One flat catalogue for Slint and Rust: a msgid means the same everywhere.
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("compile ui/app.slint");

    let po = Path::new(TRANSLATIONS).join("ru/LC_MESSAGES/wlr-gui.po");
    println!("cargo:rerun-if-changed={}", po.display());
    let text = std::fs::read_to_string(&po).expect("read the Russian catalogue");
    let mut entries = parse_po(&text).unwrap_or_else(|error| panic!("{}: {error}", po.display()));
    entries.sort();
    if let Some(pair) = entries.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        panic!("{}: duplicate msgid {:?}", po.display(), pair[0].0);
    }
    let mut table = String::from("&[\n");
    for (id, text) in &entries {
        writeln!(table, "    ({id:?}, {text:?}),").expect("write to a String");
    }
    table.push(']');
    let out =
        Path::new(&std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR")).join("catalog_ru.rs");
    std::fs::write(out, table).expect("write the catalogue table");
}

/// `(msgid, msgstr)` of every entry except the header. Supports what the
/// catalogue uses: comments, `msgctxt`-free singular entries, strings continued
/// on the next lines, and the escapes `\n \t \" \\`.
fn parse_po(text: &str) -> Result<Vec<(String, String)>, String> {
    #[derive(PartialEq)]
    enum Field {
        None,
        Id,
        Str,
    }
    let mut entries = Vec::new();
    let (mut id, mut msgstr, mut field) = (String::new(), String::new(), Field::None);
    let mut flush = |id: &mut String, msgstr: &mut String, field: &mut Field| {
        if *field == Field::Str && !id.is_empty() {
            entries.push((std::mem::take(id), std::mem::take(msgstr)));
        }
        id.clear();
        msgstr.clear();
        *field = Field::None;
    };
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        let at = |what: &str| format!("line {}: {what}", number + 1);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("msgid ") {
            flush(&mut id, &mut msgstr, &mut field);
            id = unquote(rest).map_err(|e| at(&e))?;
            field = Field::Id;
        } else if let Some(rest) = line.strip_prefix("msgstr ") {
            if field != Field::Id {
                return Err(at("msgstr without msgid"));
            }
            msgstr = unquote(rest).map_err(|e| at(&e))?;
            field = Field::Str;
        } else if line.starts_with('"') {
            let more = unquote(line).map_err(|e| at(&e))?;
            match field {
                Field::Id => id.push_str(&more),
                Field::Str => msgstr.push_str(&more),
                Field::None => return Err(at("string outside an entry")),
            }
        } else {
            return Err(at(
                "unsupported line (plural forms and msgctxt are not used)",
            ));
        }
    }
    flush(&mut id, &mut msgstr, &mut field);
    Ok(entries)
}

fn unquote(quoted: &str) -> Result<String, String> {
    let inner = quoted
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| format!("expected a quoted string: {quoted}"))?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            other => return Err(format!("unsupported escape \\{}", other.unwrap_or(' '))),
        }
    }
    Ok(out)
}
