//! `wallarium config`: the settings file from the command line.
//!
//! `check` reads the text only: no socket, no GPU, no search for wallpapers. A
//! wallpaper or a monitor this machine does not have is no problem of the file.
//! The sentences are those of [`wlr_config::words`].

use std::{io::Write as _, path::Path};

use anyhow::{Result, bail};
use wlr_config::{
    ReadError, SettingsFile, Severity,
    words::{Say, sentence, unreadable},
};
use wlr_control::path_watch::Waker;
use wlr_host_env::{
    locale::{Language, system_language},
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
        None => match user_dirs::settings_file(&|name| std::env::var_os(name)) {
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
    let bytes = match SettingsFile::new(&path).read(&Waker::new()?) {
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
                unreadable(&error, say)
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
