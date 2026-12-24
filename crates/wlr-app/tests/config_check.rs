//! `wallarium config check` as a process: exit codes, places, languages.

use std::{
    path::Path,
    process::{Command, Output},
};

fn check(arguments: &[&Path], locale: &str, home: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wallarium"))
        .args(["config", "check"])
        .args(arguments)
        .env_clear()
        .env("LC_ALL", locale)
        .env("HOME", home)
        .output()
        .expect("the binary runs")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("UTF-8 output")
}

/// Checks a file with `content` in English: exit code and standard output.
fn check_text(content: &str) -> (Option<i32>, String) {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("config.toml");
    std::fs::write(&path, content).expect("write");
    let output = check(&[&path], "C", dir.path());
    assert_eq!(text(&output.stderr), "", "everything is on standard output");
    let shown = text(&output.stdout).replace(path.to_str().expect("UTF-8"), "config.toml");
    (output.status.code(), shown)
}

#[test]
fn a_valid_an_empty_and_a_commented_file_pass() {
    for content in ["[monitor.any]\nwallpaper = 1\n", "", "# all default\n"] {
        assert_eq!(
            check_text(content),
            (Some(0), "config.toml: no errors\n".into())
        );
    }
}

#[test]
fn every_error_has_its_place_and_the_exit_code_is_one() {
    let (code, shown) = check_text("[monitor.any]\nwalpaper = 1\nfps = \"60\"\n");
    assert_eq!(code, Some(1));
    let lines: Vec<_> = shown.lines().collect();
    assert_eq!(lines.len(), 2, "{shown}");
    assert!(
        lines[0].starts_with("config.toml:2:1: error: monitor.any.walpaper: "),
        "{shown}"
    );
    assert!(lines[0].contains("did you mean wallpaper?"), "{shown}");
    assert!(
        lines[1].starts_with("config.toml:3:7: error: monitor.any.fps: "),
        "{shown}"
    );
}

#[test]
fn the_language_follows_the_locale() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[monitor.any]\nfit = cover\n").expect("write");
    let russian = text(&check(&[&path], "ru_RU.UTF-8", dir.path()).stdout);
    assert!(
        russian.contains(":2:7: ошибка: текст и значения"),
        "{russian}"
    );
    let english = text(&check(&[&path], "en_US.UTF-8", dir.path()).stdout);
    assert!(
        english.contains(":2:7: error: text and values"),
        "{english}"
    );
}

#[test]
fn without_a_name_it_is_the_file_of_the_user() {
    let home = tempfile::tempdir().expect("temp dir");
    let output = check(&[], "C", home.path());
    assert_eq!(output.status.code(), Some(0), "no file yet is fine");
    assert!(text(&output.stdout).contains("no settings file yet"));

    let base = if cfg!(target_os = "macos") {
        "Library/Application Support"
    } else {
        ".config"
    };
    let dir = home.path().join(base).join("wallarium");
    std::fs::create_dir_all(dir.parent().expect("a parent")).expect("create");
    // A link from dotfiles that are not there is no first run.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(home.path().join("dotfiles"), &dir).expect("link");
        let output = check(&[], "C", home.path());
        assert_eq!(output.status.code(), Some(1));
        assert!(text(&output.stderr).contains("the link leads nowhere"));
        std::fs::remove_file(&dir).expect("unlink");
    }
    std::fs::create_dir_all(&dir).expect("create");
    std::fs::write(dir.join("config.toml"), "fps = 60\n").expect("write");
    let output = check(&[], "C", home.path());
    assert_eq!(output.status.code(), Some(1));
    let shown = text(&output.stdout);
    assert!(
        shown.contains("config.toml:1:1: error: fps: this key belongs in"),
        "{shown}"
    );
}

#[test]
fn what_is_not_a_settings_file_is_refused_at_once() {
    let dir = tempfile::tempdir().expect("temp dir");
    let refused = |path: &Path, reason: &str| {
        let output = check(&[path], "C", dir.path());
        assert_eq!(output.status.code(), Some(1), "{reason}");
        let shown = text(&output.stderr);
        assert!(
            shown.contains(reason) && shown.contains(path.to_str().expect("UTF-8")),
            "{shown}"
        );
    };
    refused(dir.path(), "not a regular file");
    refused(&dir.path().join("absent.toml"), "no such file");
    let large = dir.path().join("large.toml");
    std::fs::write(&large, vec![b'#'; (1 << 20) + 1]).expect("write");
    refused(&large, "larger than 1 MiB");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let open = dir.path().join("open.toml");
        std::fs::write(&open, "").expect("write");
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o666)).expect("chmod");
        refused(&open, "every user of this computer may change the file");
    }
    #[cfg(target_os = "linux")]
    {
        let fifo = dir.path().join("fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .expect("mkfifo");
        refused(&fifo, "not a regular file");
    }
}
