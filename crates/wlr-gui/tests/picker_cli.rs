//! Commands of the picker that need no window refuse options that contradict
//! each other instead of ignoring one of them.

use std::process::Command;

#[test]
fn contradicting_monitor_options_are_refused() {
    for (args, reason) in [
        (
            &["--list", "--output", "DP-1"][..],
            "--list takes no monitors",
        ),
        (&["--list", "--all-monitors"], "--list takes no monitors"),
        (
            &["--put", "/w", "--output", "DP-1", "--all-monitors"],
            "--put needs either",
        ),
        (&["--put", "/w"], "--put needs either"),
        (&["--output", "DP-1"], "only valid with --put"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_wallarium-picker"))
            .args(args)
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}");
        assert!(error.contains(reason), "{args:?}: {error}");
    }
}

/// The settings file of the user is where Unix has it.
#[cfg(unix)]
mod settings {
    use std::{
        path::{Path, PathBuf},
        process::{Command, Output},
    };

    /// An empty home directory.
    fn home(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("picker-cli-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Runs the picker for a user whose settings file is `text`.
    fn with_settings(dir: &Path, text: &str, args: &[&str]) -> Output {
        let config = dir.join("config/wallarium");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("config.toml"), text).unwrap();
        picker(dir, args)
    }

    /// Runs the picker for the user with this home directory.
    fn picker(dir: &Path, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wallarium-picker"));
        command.env_clear().args(args).env("HOME", dir);
        for (name, place) in [
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_RUNTIME_DIR", "run"),
        ] {
            command.env(name, dir.join(place));
        }
        command.output().unwrap()
    }

    /// A folder of the user with one wallpaper, and the section that names it.
    fn own_library(dir: &Path) -> (String, String) {
        let folder = dir.join("own");
        let wallpaper = folder.join("rain");
        std::fs::create_dir_all(&wallpaper).unwrap();
        std::fs::write(
            wallpaper.join("project.json"),
            r#"{"title": "Rain", "type": "web", "file": "index.html"}"#,
        )
        .unwrap();
        let section = format!("[library]\nfolders = [{:?}]\n", folder.to_str().unwrap());
        (wallpaper.to_str().unwrap().to_owned(), section)
    }

    /// Files that do not say which folders the library is in, with the line to correct.
    fn silent_about_folders(library: &str) -> [(String, &'static str); 8] {
        [
            (
                format!("{library}[monitor.any]\nwallpaper = = 5\n"),
                "line 4",
            ),
            ("[library]\nfolders = 5\n".into(), "line 2"),
            (library.replace("[library]", "[libary]"), "line 1"),
            (library.replace("[library]", "[biblioteka]"), "line 1"),
            (library.replace("[library]\n", ""), "line 1"),
            (library.replace("[library]", "[window]"), "line 2"),
            (String::new(), "empty"),
            (
                "[power]\nwhen_idle = \"abc\"\n[library]\nfolders = 5\n".into(),
                "line 4",
            ),
        ]
    }

    #[test]
    fn a_library_whose_folders_are_unknown_is_not_listed() {
        let dir = home("list");
        let (_, library) = own_library(&dir);
        for (text, line) in silent_about_folders(&library) {
            let output = with_settings(&dir, &text, &["--list"]);
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{text}");
            assert!(output.stdout.is_empty(), "{text}");
            assert!(
                error.contains("config.toml") && error.contains(line),
                "{error}"
            );
        }

        // No file at all: the first start.
        std::fs::remove_dir_all(dir.join("config")).unwrap();
        let output = picker(&dir, &["--list"]);
        assert!(output.status.success(), "{output:?}");

        // A mistake elsewhere hides no wallpaper.
        for text in [
            library.clone(),
            format!("[powr]\nwhen_idle = \"pause\"\n{library}"),
            format!("{library}[power]\nwhen_idle = \"abc\"\n"),
        ] {
            let output = with_settings(&dir, &text, &["--list"]);
            assert!(output.status.success(), "{text}");
            let list = String::from_utf8_lossy(&output.stdout);
            assert!(list.contains("Rain"), "{list}");
        }
    }

    #[test]
    fn a_wallpaper_is_not_called_unknown_when_the_folders_are() {
        let dir = home("put");
        let (wallpaper, library) = own_library(&dir);
        let args = [
            "--put",
            &wallpaper,
            "--all-monitors",
            "--socket",
            "/nonexistent",
        ];
        for (text, line) in silent_about_folders(&library) {
            let output = with_settings(&dir, &text, &args);
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{text}");
            assert!(
                error.contains("config.toml") && error.contains(line),
                "{error}"
            );
            assert!(!error.contains("no wallpaper in the library"), "{error}");
        }
    }

    /// Shells ask for the library all the time: after "Quit" that must not bring the
    /// service or the tray back.
    #[test]
    fn the_commands_without_a_window_start_nothing() {
        use std::os::unix::fs::PermissionsExt;

        let dir = home("quiet");
        let (wallpaper, library) = own_library(&dir);
        let launcher = dir.join("launcher");
        let started = dir.join("started");
        std::fs::write(
            &launcher,
            format!("#!/bin/sh\necho >> {:?}\n", started.to_str().unwrap()),
        )
        .unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700)).unwrap();
        let data = dir.join("data/wallarium");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            data.join("install.json"),
            format!(
                r#"{{"version":2,"service_unit":"wallarium-test-none.service","launcher":{:?}}}"#,
                launcher.to_str().unwrap()
            ),
        )
        .unwrap();
        // What "Quit" of the tray leaves for the next window.
        let run = dir.join("run/wallarium");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mark = run.join("tray.quit");
        std::fs::write(&mark, "").unwrap();

        let listed = with_settings(&dir, &library, &["--list"]);
        assert!(listed.status.success(), "{listed:?}");
        let put = with_settings(&dir, &library, &["--put", &wallpaper, "--all-monitors"]);
        assert!(!put.status.success(), "no service runs: {put:?}");
        assert!(!started.exists(), "the service was started");
        assert!(mark.exists(), "the tray was brought back");
    }
}
