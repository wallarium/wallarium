//! `wallarium config`: the settings file from the command line.
//!
//! `check` reads the text only: no socket, no GPU, no search for wallpapers. A
//! wallpaper or a monitor this machine does not have is no problem of the file.
//! The sentences are here; `wlr-config` gives codes and parameters.

use std::{
    borrow::Cow,
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
};

use anyhow::{Result, bail};
use wlr_config::{Expected, MAX_BYTES, Problem, ProblemKind, SectionKind, Severity, duration_text};
use wlr_control::{fps::RefreshDivisor, protocol::FPS_RANGE};
use wlr_host_env::{
    locale::{Language, system_language},
    untrusted_file::open_regular,
    user_dirs,
};

const USAGE: &str = "Usage: wallarium config check [FILE]

Reads a settings file and prints FILE:LINE:COLUMN of every problem with what to
write instead. Without FILE it is config.toml in the settings directory of the user.
Exits 1 when the file has errors; notes and a valid file exit 0.";

/// Runs `wallarium config` with the arguments after `config`.
pub(crate) fn cli(args: impl Iterator<Item = String>) -> Result<()> {
    let args: Vec<String> = args.collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["-h" | "--help"] | ["check", "-h" | "--help"] => {
            println!("{USAGE}");
            Ok(())
        }
        ["check"] => check(None, system_language()),
        ["check", file] => check(Some(Path::new(file)), system_language()),
        _ => bail!("{USAGE}"),
    }
}

fn check(file: Option<&Path>, language: Language) -> Result<()> {
    let say = Say(language);
    let path = match file {
        Some(file) => file.to_owned(),
        None => match default_file() {
            Some(file) => file,
            None => {
                eprintln!(
                    "{}",
                    say.pick(
                        "error: the settings directory is unknown: HOME is not set",
                        "ошибка: каталог настроек неизвестен: не задана переменная HOME",
                    )
                );
                std::process::exit(1);
            }
        },
    };
    let bytes = match read_file(&path) {
        Ok(bytes) => bytes,
        // Before the first choice there is no file, and that is fine.
        Err(ReadError::Missing) if file.is_none() => {
            println!(
                "{}: {}",
                path.display(),
                say.pick(
                    "there is no settings file yet; everything is at its default",
                    "файла настроек пока нет; всё по умолчанию"
                )
            );
            return Ok(());
        }
        Err(error) => {
            // Said in the language of the problems, not by `main` in English.
            eprintln!(
                "{}: {}: {}",
                path.display(),
                say.pick("error", "ошибка"),
                error.sentence(say)
            );
            std::process::exit(1);
        }
    };

    let reading = wlr_config::read(&bytes);
    let mut out = std::io::stdout().lock();
    for problem in &reading.problems {
        let level = match problem.severity() {
            Severity::Error => say.pick("error", "ошибка"),
            Severity::Note => say.pick("note", "замечание"),
        };
        writeln!(
            out,
            "{}:{}:{}: {level}: {}",
            path.display(),
            problem.place.line,
            problem.place.column,
            sentence(problem, say)
        )?;
    }
    if reading.is_valid() {
        writeln!(
            out,
            "{}: {}",
            path.display(),
            say.pick("no errors", "ошибок нет")
        )?;
        return Ok(());
    }
    if reading.settings.is_none() {
        writeln!(
            out,
            "{}: {}",
            path.display(),
            say.pick(
                "the rest is checked once these lines are corrected",
                "остальное проверится, когда эти строки будут исправлены"
            )
        )?;
    }
    // Every problem is printed; `main` would add an error line of its own.
    out.flush()?;
    std::process::exit(1);
}

/// `config.toml` in the settings directory of the user.
fn default_file() -> Option<PathBuf> {
    user_dirs::app_dir(user_dirs::Kind::Config, &|name| std::env::var_os(name))
        .map(|dir| dir.join("config.toml"))
}

enum ReadError {
    Missing,
    /// A link on the way leads nowhere: the file was there, or is to be.
    BrokenLink,
    NotAFile,
    TooLarge,
    Io(std::io::Error),
}

impl ReadError {
    fn sentence(&self, say: Say) -> Cow<'static, str> {
        match self {
            Self::Missing => say.pick("there is no such file", "такого файла нет").into(),
            Self::BrokenLink => say
                .pick(
                    "the link leads nowhere: the file or the disk it is on is not there",
                    "ссылка ведёт в никуда: нет файла или диска, на котором он лежит",
                )
                .into(),
            Self::NotAFile => say
                .pick("this is not a regular file", "это не обычный файл")
                .into(),
            Self::TooLarge => say
                .pick(
                    "the file is larger than 1 MiB; this is not a settings file",
                    "файл больше 1 МиБ — это не файл настроек",
                )
                .into(),
            Self::Io(error) => match say.0 {
                Language::English => format!("cannot be read: {error}"),
                Language::Russian => format!("не читается: {error}"),
            }
            .into(),
        }
    }
}

/// The file without waiting on a FIFO, and no more of it than [`MAX_BYTES`].
fn read_file(path: &Path) -> Result<Vec<u8>, ReadError> {
    let file = open_regular(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound if path.ancestors().any(is_broken_link) => {
            ReadError::BrokenLink
        }
        std::io::ErrorKind::NotFound => ReadError::Missing,
        std::io::ErrorKind::InvalidInput => ReadError::NotAFile,
        _ => ReadError::Io(error),
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(ReadError::Io)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(ReadError::TooLarge);
    }
    Ok(bytes)
}

/// Whether `path` itself is a link to something that is not there.
fn is_broken_link(path: &Path) -> bool {
    path.is_symlink() && !path.exists()
}

/// Chooses between the two languages of the product.
#[derive(Clone, Copy)]
struct Say(Language);

impl Say {
    fn pick(self, english: &'static str, russian: &'static str) -> &'static str {
        match self.0 {
            Language::English => english,
            Language::Russian => russian,
        }
    }
}

/// What is wrong and what to write instead.
fn sentence(problem: &Problem, say: Say) -> String {
    let text = match &problem.kind {
        ProblemKind::WrongValue { expected } | ProblemKind::WrongName { expected } => {
            accepts(*expected, say)
        }
        ProblemKind::UnknownKey { section, similar } => unknown(*section, *similar, say),
        ProblemKind::UnknownSection { similar } => match similar {
            Some(similar) => match say.0 {
                Language::English => format!("no such section; did you mean [{similar}]?"),
                Language::Russian => {
                    format!("такого раздела нет; возможно, нужен [{similar}]")
                }
            },
            None => {
                let known = SectionKind::TOP_NAMES.join(", ");
                match say.0 {
                    Language::English => format!("no such section; there are: {known}"),
                    Language::Russian => format!("такого раздела нет; есть: {known}"),
                }
            }
        },
        ProblemKind::BelongsTo { sections } => {
            let sections: Vec<_> = sections.iter().map(|kind| header(*kind, say)).collect();
            let sections = sections.join(say.pick(" or ", " или "));
            match say.0 {
                Language::English => format!("this key belongs in the section {sections}"),
                Language::Russian => format!("этот ключ пишется в разделе {sections}"),
            }
        }
        ProblemKind::UnknownWallpaperKey {
            properties,
            similar,
        } => {
            let unknown = unknown(Some(SectionKind::Wallpaper), *similar, say);
            match say.0 {
                Language::English => format!(
                    "{unknown}; if it is a property of the wallpaper itself, it belongs in [{properties}]"
                ),
                Language::Russian => {
                    format!("{unknown}; если это свойство самих обоев, его место в [{properties}]")
                }
            }
        }
        ProblemKind::DuplicateSection { section } => match say.0 {
            Language::English => format!(
                "the section [{section}] is already above; move the lines there and delete this header"
            ),
            Language::Russian => format!(
                "раздел [{section}] уже есть выше; перенесите строки туда, а этот заголовок удалите"
            ),
        },
        ProblemKind::DoubleBrackets { section } => {
            return match say.0 {
                Language::English => format!("the brackets are single: [{section}]"),
                Language::Russian => format!("скобки одинарные: [{section}]"),
            };
        }
        ProblemKind::Retired { replacement } => match (replacement, say.0) {
            (Some(new), Language::English) => {
                format!("this key is now called {new}; it still works")
            }
            (Some(new), Language::Russian) => {
                format!("этот ключ теперь называется {new}; пока действует и старое имя")
            }
            (None, Language::English) => "this key is no longer needed; delete the line".into(),
            (None, Language::Russian) => "этот ключ больше не нужен; строку можно удалить".into(),
        },
        fixed => line_mistake(fixed, say).to_owned(),
    };
    match &problem.key {
        Some(key) => format!("{key}: {text}"),
        None => text,
    }
}

/// Problems of a line that could not be read.
fn line_mistake(kind: &ProblemKind, say: Say) -> &'static str {
    match kind {
        ProblemKind::NotUtf8 => say.pick(
            "this is not UTF-8 text; save the file in the UTF-8 encoding",
            "текст не в кодировке UTF-8; сохраните файл в UTF-8",
        ),
        ProblemKind::BrokenHeader => say.pick(
            "the section name is broken; it is written in square brackets, and a name with spaces or dots in quotes: [monitor.\"DELL U2720Q\"]",
            "имя раздела написано неверно; оно пишется в квадратных скобках, а имя с пробелами или точками — ещё и в кавычках: [monitor.\"DELL U2720Q\"]",
        ),
        ProblemKind::NameNeedsQuotes => say.pick(
            "a name with spaces or letters other than a–z is written in quotes: \"my colour\" = \"#3366cc\"",
            "имя с пробелами или русскими буквами пишется в кавычках: \"мой цвет\" = \"#3366cc\"",
        ),
        ProblemKind::MissingEquals => say.pick(
            "there is no = between the key and its value: fps = 60",
            "между ключом и значением нет знака =: fps = 60",
        ),
        ProblemKind::MissingValue => say.pick(
            "there is no value after =; write one or delete the line",
            "после = нет значения; напишите его или удалите строку",
        ),
        ProblemKind::ValueIsComment => say.pick(
            "# starts a comment here, so there is no value; a colour is written in quotes: \"#3366cc\"",
            "# здесь начинает комментарий, и значения нет; цвет пишется в кавычках: \"#3366cc\"",
        ),
        ProblemKind::Capitals => say.pick(
            "it is written in small letters: true, false",
            "пишется маленькими буквами: true, false",
        ),
        ProblemKind::LeadingZero => say.pick(
            "a number is written without a zero in front: 60",
            "число пишется без нуля впереди: 60",
        ),
        ProblemKind::TwoKeys => say.pick(
            "one line holds one key; put the second one on the next line",
            "на одной строке один ключ; перенесите второй на следующую",
        ),
        ProblemKind::NeedsBrackets => say.pick(
            "two numbers are written in brackets: [0.5, 0.5]",
            "два числа пишутся в скобках: [0.5, 0.5]",
        ),
        ProblemKind::WallpaperWithoutMonitor => say.pick(
            "a wallpaper is set for a monitor; put [monitor.any] on the line above",
            "обои задаются монитору; поставьте строкой выше [monitor.any]",
        ),
        ProblemKind::WorkshopAddress => say.pick(
            "write only the number from the address, the one after id=",
            "напишите только номер из адреса, после id=",
        ),
        ProblemKind::NeedsQuotes => say.pick(
            "text and values with a unit are written in straight quotes: \"dark\", \"15 fps\"; without quotes only numbers and true or false",
            "текст и значения с единицей пишутся в прямых кавычках: \"dark\", \"15 fps\"; без кавычек — только числа и true или false",
        ),
        ProblemKind::QuoteNotClosed => say.pick(
            "the closing quote is missing; it is the same as the opening one",
            "нет закрывающей кавычки; она такая же, как открывающая",
        ),
        ProblemKind::Backslash => say.pick(
            "text with \\ is written in single quotes: 'a\\b'",
            "текст с \\ пишется в одинарных кавычках: 'a\\b'",
        ),
        ProblemKind::DecimalComma => say.pick(
            "a fraction is written with a point: 1.5",
            "дробное число пишется с точкой: 1.5",
        ),
        ProblemKind::BrokenList => say.pick(
            "the list that starts here is broken; check the commas between values and the closing bracket: [\"~/A\", \"~/B\"]",
            "список, который начинается здесь, написан неверно; проверьте запятые между значениями и закрывающую скобку: [\"~/A\", \"~/B\"]",
        ),
        ProblemKind::Duplicate => say.pick(
            "this name is already in the file above; keep one of the two",
            "такое имя уже есть в файле выше; оставьте одно из двух",
        ),
        ProblemKind::Unreadable
        | ProblemKind::UnknownKey { .. }
        | ProblemKind::UnknownWallpaperKey { .. }
        | ProblemKind::UnknownSection { .. }
        | ProblemKind::DuplicateSection { .. }
        | ProblemKind::DoubleBrackets { .. }
        | ProblemKind::BelongsTo { .. }
        | ProblemKind::WrongValue { .. }
        | ProblemKind::WrongName { .. }
        | ProblemKind::Retired { .. } => say.pick(
            "the line cannot be read; a line looks like this: key = value",
            "строка не читается; она должна выглядеть так: ключ = значение",
        ),
    }
}

fn unknown(section: Option<SectionKind>, similar: Option<&str>, say: Say) -> String {
    let hint = match (similar, section, say.0) {
        (Some(similar), _, Language::English) => format!("did you mean {similar}?"),
        (Some(similar), _, Language::Russian) => format!("возможно, нужен {similar}"),
        (None, Some(section), language) => {
            let keys = section.keys().join(", ");
            match language {
                Language::English => format!("there are: {keys}"),
                Language::Russian => format!("есть: {keys}"),
            }
        }
        (None, None, Language::English) => "keys are written in sections such as [power]".into(),
        (None, None, Language::Russian) => "ключи пишутся в разделах, например [power]".into(),
    };
    match say.0 {
        Language::English => {
            format!("no such key, or it is from a newer version; {hint}")
        }
        Language::Russian => {
            format!("такого ключа нет, или он из более новой версии; {hint}")
        }
    }
}

/// The section header to look for.
fn header(section: SectionKind, say: Say) -> &'static str {
    match section {
        SectionKind::Monitor => "[monitor.any]",
        SectionKind::Wallpaper => say.pick("[wallpaper.NUMBER]", "[wallpaper.НОМЕР]"),
        SectionKind::WallpaperOn => say.pick(
            "[wallpaper.NUMBER.on.MONITOR.properties]",
            "[wallpaper.НОМЕР.on.МОНИТОР.properties]",
        ),
        SectionKind::Power => "[power]",
        SectionKind::Sound => "[sound]",
        SectionKind::Input => "[input]",
        SectionKind::Performance => "[performance]",
        SectionKind::Library => "[library]",
        SectionKind::Window => "[window]",
    }
}

/// What a key or a name accepts.
fn accepts(expected: Expected, say: Say) -> String {
    match expected {
        Expected::Section => say.pick(
            "this is a section, not a value; write its keys under a header in brackets, such as [power] or [monitor.any]",
            "это раздел, а не значение; его ключи пишутся под заголовком в скобках, например [power] или [monitor.any]",
        ),
        Expected::Switch => say.pick(
            "write true or false, without quotes",
            "напишите true или false, без кавычек",
        ),
        Expected::Whole { min, max } => {
            return match say.0 {
                Language::English => {
                    format!("write a whole number from {min} to {max}, without quotes")
                }
                Language::Russian => {
                    format!("напишите целое число от {min} до {max}, без кавычек")
                }
            };
        }
        Expected::Speed => say.pick(
            "write a number from 0.25 to 4 with at most two decimals, without quotes: 1.25",
            "напишите число от 0.25 до 4, не больше двух знаков после точки, без кавычек: 1.25",
        ),
        Expected::OneOf(words) => {
            let words = words
                .iter()
                .map(|word| format!("\"{word}\""))
                .collect::<Vec<_>>()
                .join(", ");
            return match say.0 {
                Language::English => format!("write one of these, with quotes: {words}"),
                Language::Russian => format!("напишите одно из этих значений, в кавычках: {words}"),
            };
        }
        Expected::Fps => {
            let (min, max) = (FPS_RANGE.start(), FPS_RANGE.end());
            let divisor = RefreshDivisor::MAX;
            return match say.0 {
                Language::English => format!(
                    "write a whole number from {min} to {max} without quotes, or \"refresh\" for the refresh rate of the screen, or a part of it from \"refresh/2\" to \"refresh/{divisor}\""
                ),
                Language::Russian => format!(
                    "напишите целое число от {min} до {max} без кавычек, или \"refresh\" — частота экрана, или её часть от \"refresh/2\" до \"refresh/{divisor}\""
                ),
            };
        }
        Expected::Rule => {
            let (min, max) = (FPS_RANGE.start(), FPS_RANGE.end());
            return match say.0 {
                Language::English => format!(
                    "write \"play\", \"pause\" or a frame rate from \"{min} fps\" to \"{max} fps\", with quotes"
                ),
                Language::Russian => format!(
                    "напишите \"play\", \"pause\" или частоту от \"{min} fps\" до \"{max} fps\", в кавычках"
                ),
            };
        }
        Expected::Duration { min_s, max_s } => {
            let (min, max) = (duration_text(min_s), duration_text(max_s));
            return match say.0 {
                Language::English => format!(
                    "write a time from \"{min}\" to \"{max}\" with its unit (s, min or h), with quotes: \"15 min\""
                ),
                Language::Russian => format!(
                    "напишите срок от \"{min}\" до \"{max}\" с единицей (s, min или h), в кавычках: \"15 min\""
                ),
            };
        }
        Expected::Position => say.pick(
            "write two numbers from 0 to 1, across and down: [0.5, 0.5] is the centre",
            "напишите два числа от 0 до 1, по ширине и по высоте: [0.5, 0.5] — середина",
        ),
        Expected::Wallpaper => say.pick(
            "write a Workshop number, or in quotes the name of a wallpaper folder, a path from ~/ or /, or \"none\"",
            "напишите номер из Мастерской, либо в кавычках имя папки с обоями, путь от ~/ или / или \"none\"",
        ),
        Expected::Path => say.pick(
            "write a path from ~/ or /, with quotes: \"~/Wallpapers\"",
            "напишите путь от ~/ или /, в кавычках: \"~/Wallpapers\"",
        ),
        Expected::Paths => say.pick(
            "write a list of at most 64 paths from ~/ or /, in brackets: [\"~/Wallpapers\", \"/mnt/media\"]",
            "напишите список, не больше 64 путей от ~/ или /, в скобках: [\"~/Wallpapers\", \"/mnt/media\"]",
        ),
        Expected::Text => say.pick(
            "write text on one line, up to 255 bytes, with quotes",
            "напишите текст в одну строку, до 255 байт, в кавычках",
        ),
        Expected::Property => say.pick(
            "write a number, true or false, or text in quotes; a colour looks like this: \"#3366cc\"",
            "напишите число, true или false, либо текст в кавычках; цвет выглядит так: \"#3366cc\"",
        ),
        Expected::MonitorName => say.pick(
            "write any, a connector such as DP-1, or a model in quotes: [monitor.\"DELL U2720Q\"]",
            "напишите any, разъём, например DP-1, или модель в кавычках: [monitor.\"DELL U2720Q\"]",
        ),
        Expected::OneMonitor => say.pick(
            "write the connector or the model of one monitor; values for every monitor go into [wallpaper.NUMBER.properties]",
            "напишите разъём или модель одного монитора; значения для всех мониторов пишутся в [wallpaper.НОМЕР.properties]",
        ),
        Expected::WallpaperName => say.pick(
            "write a Workshop number, or in quotes the name of a wallpaper folder or a path from ~/ or /: [wallpaper.2282120494]",
            "напишите номер из Мастерской, либо в кавычках имя папки с обоями или путь от ~/ или /: [wallpaper.2282120494]",
        ),
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_problem_has_a_sentence_in_both_languages() {
        // Each line gives one kind of problem, on its own in a section.
        let texts = [
            "[monitor.any]\nfps = 0",
            "[monitor.any]\nwallpaper = true",
            "[monitor.any]\nposition = 1",
            "[monitor.any]\nfit = \"x\"",
            "[monitor.any]\nwhen_covered = 1",
            "[monitor.any]\nwalpaper = 1",
            "[monitor.any]\nzzzzzz = 1",
            "[monitor.any]\nvolume = 1",
            "[monitor.\"\"]",
            "[wallpaper.none]",
            "[wallpaper.1.on.any]",
            "[wallpaper.1]\nspeed = 9",
            "[wallpaper.1]\nspeaker = 1",
            "[wallpaper.1.properties]\na = []",
            "[power]\nidle_after = 1",
            "[power]\nautomatic = 1",
            "[library]\nfolders = 1",
            "[library]\nassets = 1",
            "[window]\ntext_size = 1",
            "power = 1",
            "powr = 1",
            "zzzzzz = 1",
            "[powr]",
            "[zzzzzz]",
            "[power",
            "a b = 1",
            "a",
            "a =",
            "a = b",
            "a = \"b",
            "a = \"\\w\"",
            "a = 1,5",
            "a = [1",
            "a = True",
            "a = 060",
            "a = 1 b = 2",
            "a = 1, 2",
            "a = #fff",
            "wallpaper = 1",
            "[monitor.any]\nwallpaper = \"https://steamcommunity.com/?id=1\"",
            "[monitor.any]\nmouse = true",
            "[wallpaper.1]\nschemecolor = 1",
            "[[power]]",
            "[power]\n[power]",
        ];
        let mut seen = std::collections::BTreeSet::new();
        for text in texts {
            let problems = wlr_config::read(text.as_bytes()).problems;
            assert!(!problems.is_empty(), "{text}");
            for problem in problems {
                let english = sentence(&problem, Say(Language::English));
                let russian = sentence(&problem, Say(Language::Russian));
                let cyrillic = |text: &str| text.chars().any(|c| matches!(c, 'а'..='я'));
                assert!(
                    !cyrillic(&english) && cyrillic(&russian),
                    "{english} / {russian}"
                );
                seen.insert(problem.kind.code());
            }
        }
        for code in [
            "unknown-key",
            "unknown-section",
            "belongs-to",
            "wrong-value",
            "wrong-name",
        ] {
            assert!(seen.contains(code), "{code}: {seen:?}");
        }
        assert!(seen.len() >= 24, "{seen:?}");
    }
}
