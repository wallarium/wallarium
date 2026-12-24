//! The person saves at every moment of an update, in every way editors do.

use std::{
    fs,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use super::*;
use crate::{Fps, MonitorName, MonitorSetting, Theme, WindowSetting, tests::Dice};

const TEXT: &str =
    "# мои настройки\n[monitor.any]\nfps = 60 # часто\n\n[window]\ntheme = \"dark\"\n";

/// How an editor saves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// A new file over the old one: `sed -i`, kate, most desktop editors.
    Rename,
    /// Into the same file: `echo >`, nano, vim through a link.
    InPlace,
    /// The old file aside, a new one under its name: vim.
    Aside,
}

const WAYS: [Way; 3] = [Way::Rename, Way::InPlace, Way::Aside];
const STEPS: [Step; 4] = [Step::Read, Step::Prepared, Step::Swap, Step::Check];

fn save(path: &Path, way: Way, text: &str) {
    let middle = text.floor_char_boundary(text.len() / 2);
    let half = text.split_at(middle);
    let write = |path: &Path| {
        let mut file = File::create(path).unwrap();
        file.write_all(half.0.as_bytes()).unwrap();
        thread::yield_now();
        file.write_all(half.1.as_bytes()).unwrap();
    };
    let beside = |suffix: &str| {
        let mut name = path
            .canonicalize()
            .unwrap_or(path.to_owned())
            .into_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    match way {
        Way::Rename => {
            let fresh = beside(".new");
            write(&fresh);
            let real = path.canonicalize().unwrap_or(path.to_owned());
            fs::rename(fresh, real).unwrap();
        }
        Way::InPlace => write(path),
        Way::Aside => {
            let real = path.canonicalize().unwrap_or(path.to_owned());
            // It may be away for a moment, as after our own swap it never is.
            let _ = fs::rename(&real, beside("~"));
            write(&real);
        }
    }
}

struct Home {
    dir: tempfile::TempDir,
    file: SettingsFile,
    waker: Waker,
}

impl Home {
    fn with(text: &str) -> Self {
        let home = Self::empty();
        fs::write(home.path(), text).unwrap();
        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o600)).unwrap();
        home
    }

    fn empty() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = SettingsFile::new(dir.path().join("config.toml"));
        Self {
            dir,
            file,
            waker: Waker::new().unwrap(),
        }
    }

    fn path(&self) -> &Path {
        self.file.path()
    }

    fn text(&self) -> String {
        fs::read_to_string(self.path()).unwrap()
    }

    fn update(&self, value: u32) -> Result<String, UpdateError> {
        self.file.update("", &[fps(value)], &self.waker)
    }

    fn update_with(&self, value: u32, at: &mut dyn FnMut(Step)) -> Result<String, UpdateError> {
        self.file
            .update_in_steps("", &[fps(value)], &self.waker, at)
    }

    /// Our temporary files that are still there.
    fn left_over(&self) -> Vec<OsString> {
        fs::read_dir(self.path().canonicalize().unwrap().parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.as_bytes().ends_with(FRESH_SUFFIX.as_bytes()))
            .collect()
    }
}

fn fps(value: u32) -> Change {
    Change::Monitor(MonitorName::Any, MonitorSetting::Fps(Fps::cap(value)))
}

#[test]
fn an_edit_is_written_and_only_the_edit() {
    let home = Home::with(TEXT);
    let text = home.update(99).unwrap();
    assert_eq!(text, TEXT.replace("60", "99"));
    assert_eq!(home.text(), text);
    assert_eq!(home.left_over(), [""; 0]);

    // What is already so is not written again.
    let before = fs::metadata(home.path()).unwrap();
    home.update(99).unwrap();
    let after = fs::metadata(home.path()).unwrap();
    assert_eq!(
        (before.ino(), before.ctime_nsec()),
        (after.ino(), after.ctime_nsec())
    );
}

#[test]
fn a_save_at_any_moment_in_any_way_keeps_both() {
    for step in STEPS {
        for way in WAYS {
            let home = Home::with(TEXT);
            let mut saved = false;
            let text = home.update_with(99, &mut |at| {
                if at == step && !std::mem::replace(&mut saved, true) {
                    let mine = home.text().replace("dark", "light") + "# человек\n";
                    save(home.path(), way, &mine);
                }
            });
            text.unwrap();
            let text = home.text();
            for part in ["# человек", "\"light\"", "fps = 99 # часто"] {
                assert!(text.contains(part), "{step:?} {way:?}: no {part}\n{text}");
            }
            assert_eq!(home.left_over(), [""; 0], "{step:?} {way:?}");
        }
    }
}

/// The person's editor holds its own text: the second save has what the first
/// had. The second one comes at the worst moments: over our text, and while the
/// first is on its way back.
#[test]
fn two_saves_during_one_update_leave_the_second() {
    for moment in [Step::Check, Step::PutBack] {
        for first in WAYS {
            for second in WAYS {
                let home = Home::with(TEXT);
                let buffer = format!("{TEXT}# раз\n");
                let mut saves = 0;
                home.update_with(99, &mut |at| {
                    if saves == 0 && at == Step::Swap {
                        save(home.path(), first, &buffer);
                        saves = 1;
                    } else if saves == 1 && at == moment {
                        save(home.path(), second, &format!("{buffer}# два\n"));
                        saves = 2;
                    }
                })
                .unwrap();
                let text = home.text();
                let context = format!("{moment:?} {first:?} {second:?}\n{text}");
                assert_eq!(saves, 2, "{context}");
                assert!(text.contains("# раз\n# два"), "{context}");
                assert_eq!(home.left_over(), [""; 0], "{context}");
            }
        }
    }
}

/// Nobody who reads the file at any moment finds it without the last save, but
/// for the two calls between which it goes back.
#[test]
fn our_text_without_the_last_save_does_not_stay() {
    let home = Home::with(TEXT);
    let mut saved = false;
    home.update_with(99, &mut |at| {
        if at == Step::Swap && !std::mem::replace(&mut saved, true) {
            save(home.path(), Way::Rename, &format!("{TEXT}# человек\n"));
        } else if saved && !matches!(at, Step::Check | Step::PutBack) {
            assert!(home.text().contains("# человек"), "{at:?}");
        }
    })
    .unwrap();
}

/// `echo > file` that has begun before the swap ends after it.
#[test]
fn a_file_still_being_written_is_waited_for() {
    let home = Home::with(TEXT);
    let mut writer = None;
    let text = home.update_with(99, &mut |at| {
        if at == Step::Swap && writer.is_none() {
            let mut file = File::create(home.path()).unwrap();
            writer = Some(thread::spawn(move || {
                file.write_all(b"[monitor.any]\nfps = 6").unwrap();
                thread::sleep(Duration::from_millis(150));
                file.write_all(b"0\n# later\n").unwrap();
            }));
        }
    });
    assert_eq!(text.unwrap(), "[monitor.any]\nfps = 99\n# later\n");
    writer.unwrap().join().unwrap();

    // Reading waits as well, and never gives a half.
    let path = home.path().to_owned();
    let mut file = File::create(&path).unwrap();
    file.write_all(b"[power]\n").unwrap();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        file.write_all(b"automatic = true\n").unwrap();
    });
    assert_eq!(
        home.file.read(&home.waker).unwrap(),
        b"[power]\nautomatic = true\n"
    );
    writer.join().unwrap();
}

#[test]
fn a_wait_for_an_editor_can_be_ended_and_loses_nothing() {
    let home = Home::with(TEXT);
    let mut held = None;
    let ended = home.update_with(99, &mut |at| {
        if at == Step::Swap && held.is_none() {
            held = Some(File::create(home.path()).unwrap());
            home.waker.wake();
        }
    });
    assert!(matches!(
        ended,
        Err(UpdateError::Read(ReadError::Interrupted))
    ));
    let mut held = held.unwrap();
    assert_eq!(home.left_over(), [""; 0], "nothing is left beside");
    held.write_all(b"[monitor.any]\nfps = 7\n# late\n").unwrap();
    drop(held);
    assert_eq!(
        home.update(50).unwrap(),
        "[monitor.any]\nfps = 50\n# late\n"
    );
    assert_eq!(home.left_over(), [""; 0]);
}

/// The service has to stop even while the window waits for an editor.
#[test]
fn a_program_that_waits_for_an_editor_does_not_hold_the_other() {
    let home = Home::with(TEXT);
    let held = fs::OpenOptions::new()
        .append(true)
        .open(home.path())
        .unwrap();
    let interrupted = |result: Result<_, ReadError>| matches!(result, Err(ReadError::Interrupted));
    thread::scope(|scope| {
        let (begun, has_begun) = std::sync::mpsc::channel();
        let window = scope.spawn(|| {
            let begun = begun;
            home.update_with(99, &mut |_| begun.send(()).unwrap())
        });
        has_begun.recv().unwrap();
        for _ in 0..20 {
            let service = SettingsFile::new(home.path());
            let waker = Waker::new().unwrap();
            waker.wake();
            assert!(interrupted(service.read(&waker)));
            waker.wake();
            let ended = service.update("", &[fps(5)], &waker);
            assert!(matches!(
                ended,
                Err(UpdateError::Read(ReadError::Interrupted))
            ));
        }
        assert!(!window.is_finished());
        drop(held);
        assert!(window.join().unwrap().unwrap().contains("fps = 99"));
    });
}

/// The program dies at each moment, also right after the person has saved.
#[test]
fn a_program_that_dies_leaves_the_persons_text() {
    for step in STEPS {
        for way in [
            None,
            Some(Way::Rename),
            Some(Way::InPlace),
            Some(Way::Aside),
        ] {
            // The save comes just before the swap, the hardest moment.
            let home = Home::with(TEXT);
            let died = catch_unwind(AssertUnwindSafe(|| {
                home.update_with(99, &mut |at| {
                    if let (Some(way), Step::Swap) = (way, at) {
                        save(home.path(), way, &format!("{TEXT}# человек\n"));
                    }
                    assert_ne!(at, step, "the program dies here");
                })
            }));
            assert!(died.is_err());
            let text = home.update(50).unwrap();
            let saved = way.is_some() && step >= Step::Swap;
            assert_eq!(
                text.contains("# человек"),
                saved,
                "{step:?} {way:?}\n{text}"
            );
            assert!(text.contains("fps = 50 # часто"), "{text}");
            assert_eq!(home.left_over(), [""; 0], "{step:?} {way:?}");
        }
    }
}

#[test]
fn a_text_with_errors_is_never_changed() {
    let broken = "[monitor.any\nfps = 60\n";
    let home = Home::with(broken);
    assert!(matches!(home.update(99), Err(UpdateError::Invalid(_))));
    assert_eq!(home.text(), broken);

    // Saved during the update: it goes back as it is.
    let home = Home::with(TEXT);
    let mut saved = false;
    let ended = home.update_with(99, &mut |at| {
        if at == Step::Swap && !std::mem::replace(&mut saved, true) {
            save(home.path(), Way::Rename, broken);
        }
    });
    assert!(matches!(ended, Err(UpdateError::Invalid(problems)) if problems.len() == 1));
    assert_eq!(home.text(), broken);
    assert_eq!(home.left_over(), [""; 0]);
}

#[test]
fn a_file_too_large_to_read_goes_back() {
    let home = Home::with(TEXT);
    let large = "#".repeat(usize::try_from(MAX_BYTES).unwrap() + 1);
    let mut saved = false;
    let ended = home.update_with(99, &mut |at| {
        if at == Step::Swap && !std::mem::replace(&mut saved, true) {
            save(home.path(), Way::Rename, &large);
        }
    });
    assert!(matches!(ended, Err(UpdateError::Read(ReadError::TooLarge))));
    assert_eq!(home.text().len(), large.len());
    assert_eq!(home.left_over(), [""; 0]);
}

#[test]
fn links_stay_and_the_edit_goes_where_they_lead() {
    let home = Home::empty();
    let dotfiles = home.dir.path().join("dotfiles");
    fs::create_dir(&dotfiles).unwrap();
    let (first, second) = (dotfiles.join("first.toml"), dotfiles.join("second.toml"));
    fs::write(&first, TEXT).unwrap();
    fs::write(&second, format!("{TEXT}# второй\n")).unwrap();
    symlink("dotfiles/first.toml", home.path()).unwrap();
    home.update(99).unwrap();
    assert!(home.path().is_symlink());
    assert!(fs::read_to_string(&first).unwrap().contains("fps = 99"));

    // The link is put elsewhere during the update.
    let mut moved = false;
    let text = home.update_with(42, &mut |at| {
        if at == Step::Swap && !std::mem::replace(&mut moved, true) {
            fs::remove_file(home.path()).unwrap();
            symlink("dotfiles/second.toml", home.path()).unwrap();
        }
    });
    assert!(text.unwrap().contains("# второй"));
    assert!(fs::read_to_string(&second).unwrap().contains("fps = 42"));

    // A file becomes a link during the update: `stow --adopt`.
    let home = Home::with(TEXT);
    let real = home.dir.path().join("real.toml");
    let mut moved = false;
    home.update_with(42, &mut |at| {
        if at == Step::Swap && !std::mem::replace(&mut moved, true) {
            fs::rename(home.path(), &real).unwrap();
            symlink("real.toml", home.path()).unwrap();
        }
    })
    .unwrap();
    assert!(home.path().is_symlink());
    assert!(fs::read_to_string(&real).unwrap().contains("fps = 42"));
    assert_eq!(home.left_over(), [""; 0]);
}

#[test]
fn a_link_to_nowhere_is_no_first_run() {
    let home = Home::empty();
    symlink("absent/config.toml", home.path()).unwrap();
    assert!(matches!(
        home.file.read(&home.waker),
        Err(ReadError::BrokenLink)
    ));
    assert!(matches!(
        home.update(5),
        Err(UpdateError::Read(ReadError::BrokenLink))
    ));
    assert!(home.path().is_symlink() && !home.path().exists());
}

#[test]
fn mode_and_access_list_stay_and_a_new_file_is_private() {
    let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o7777;
    let home = Home::with(TEXT);
    fs::set_permissions(home.path(), fs::Permissions::from_mode(0o640)).unwrap();
    home.update(99).unwrap();
    assert_eq!(mode(home.path()), 0o640);

    #[cfg(target_os = "linux")]
    {
        // user::rw-, user:0:r--, group::r--, mask::r--, other::---
        let entries: [(u16, u16, u32); 5] = [
            (1, 6, u32::MAX),
            (2, 4, 0),
            (4, 4, u32::MAX),
            (16, 4, u32::MAX),
            (32, 0, u32::MAX),
        ];
        let mut list = 2_u32.to_le_bytes().to_vec();
        for (tag, access, id) in entries {
            list.extend(tag.to_le_bytes());
            list.extend(access.to_le_bytes());
            list.extend(id.to_le_bytes());
        }
        let name = "system.posix_acl_access";
        let flags = rustix::fs::XattrFlags::empty();
        rustix::fs::setxattr(home.path(), name, &list, flags).expect("access lists");
        home.update(98).unwrap();
        let mut kept = [0_u8; 256];
        let length = rustix::fs::getxattr(home.path(), name, &mut kept).unwrap();
        assert_eq!(&kept[..length], list);
    }

    let home = Home::empty();
    let file = SettingsFile::new(home.dir.path().join("new/wallarium/config.toml"));
    let text = file.update("# прежний\n", &[fps(5)], &home.waker).unwrap();
    assert_eq!(text, "# прежний\n\n[monitor.any]\nfps = 5\n");
    assert_eq!(mode(file.path()), 0o600);
    assert_eq!(mode(file.path().parent().unwrap()), 0o700);
}

#[test]
fn no_text_means_the_last_good_one() {
    let last = "[power]\nautomatic = false\n";
    let home = Home::with("");
    let text = home.file.update(last, &[fps(5)], &home.waker).unwrap();
    assert_eq!(
        text,
        "[power]\nautomatic = false\n\n[monitor.any]\nfps = 5\n"
    );
    assert_eq!(home.text(), text);

    let home = Home::empty();
    assert!(matches!(
        home.file.read(&home.waker),
        Err(ReadError::Missing)
    ));
    assert_eq!(home.file.update("", &[], &home.waker).unwrap(), "");
    assert!(!home.path().exists(), "nothing to write");
}

#[test]
fn what_is_not_ours_to_change_is_read_only() {
    let home = Home::with(TEXT);
    let set = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    set(home.path(), 0o444);
    assert!(matches!(home.update(5), Err(UpdateError::ReadOnly)));
    set(home.path(), 0o600);
    set(home.dir.path(), 0o500);
    let refused = home.update(5);
    set(home.dir.path(), 0o700);
    // Root may write everywhere.
    if !rustix::process::geteuid().is_root() {
        assert!(matches!(refused, Err(UpdateError::ReadOnly)));
        assert_eq!(home.text(), TEXT);
    }
    set(home.path(), 0o666);
    assert!(matches!(
        home.file.read(&home.waker),
        Err(ReadError::WritableByAll)
    ));
    let directory = SettingsFile::new(home.dir.path());
    assert!(matches!(
        directory.read(&home.waker),
        Err(ReadError::NotAFile)
    ));
}

/// Two programs and a person who never rests. Whatever the order, her last text
/// is there in the end, and nobody ever sees a part of a text.
#[test]
fn nothing_of_the_person_is_lost_in_a_race() {
    for seed in 1..=8 {
        let first = format!("{TEXT}# человек 0\n# конец\n");
        let home = Arc::new(Home::with(&first));
        let stop = Arc::new(AtomicBool::new(false));
        let program = |change: fn(u32) -> Change| {
            let (home, stop) = (Arc::clone(&home), Arc::clone(&stop));
            let mut last = first.clone();
            thread::spawn(move || {
                let waker = Waker::new().unwrap();
                let mut round = 0;
                while !stop.load(Ordering::Relaxed) {
                    round = round % 200 + 1;
                    last = home.file.update(&last, &[change(round)], &waker).unwrap();
                    assert!(last.ends_with("# конец\n"), "{last}");
                }
                round
            })
        };
        let service = program(fps);
        let window = program(|round| {
            let theme = if round % 2 == 0 {
                Theme::Dark
            } else {
                Theme::Light
            };
            Change::Window(WindowSetting::Theme(Some(theme)))
        });
        let reader = {
            let (home, stop) = (Arc::clone(&home), Arc::clone(&stop));
            thread::spawn(move || {
                let waker = Waker::new().unwrap();
                while !stop.load(Ordering::Relaxed) {
                    match home.file.read(&waker) {
                        // Moved aside by the editor at this moment.
                        Err(ReadError::Missing) => {}
                        read => {
                            let text = String::from_utf8(read.unwrap()).unwrap();
                            assert!(text.ends_with("# конец\n"), "a part: {text}");
                        }
                    }
                }
            })
        };
        let mut dice = Dice(seed * 0x9e37_79b9);
        let mut buffer = first.clone();
        for round in 1..=150 {
            // An editor works on its own copy or loads the file anew.
            if dice.below(2) == 0
                && let Ok(text) = home.file.read(&home.waker)
            {
                buffer = String::from_utf8(text).unwrap();
            }
            let start = buffer.find("# человек").unwrap();
            buffer.truncate(start);
            buffer += &format!("# человек {round}\n# конец\n");
            let way = *dice.pick(&WAYS);
            save(home.path(), way, &buffer);
            // Nobody else saves, so each save is there from now on.
            let text = home.file.read(&home.waker).unwrap();
            let text = String::from_utf8(text).unwrap();
            assert!(
                text.contains(&format!("# человек {round}\n")),
                "seed {seed} round {round} {way:?}\n{text}"
            );
            if dice.below(3) == 0 {
                thread::sleep(Duration::from_micros(300));
            }
        }
        // The programs go on for a while over her last text.
        thread::sleep(Duration::from_millis(20));
        stop.store(true, Ordering::Relaxed);
        service.join().unwrap();
        window.join().unwrap();
        reader.join().unwrap();
        let text = home.update(240).unwrap();
        assert!(text.contains("# человек 150\n"), "seed {seed}\n{text}");
        assert!(text.contains("fps = 240"), "seed {seed}\n{text}");
        assert_eq!(home.left_over(), [""; 0], "seed {seed}");
    }
}

/// A close is reported a moment before the file is free for a lease. A reader
/// that falls between the two must not wait for a second close.
#[test]
fn a_reader_does_not_miss_the_moment_of_the_close() {
    let home = Home::with(TEXT);
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                drop(
                    fs::OpenOptions::new()
                        .append(true)
                        .open(home.path())
                        .unwrap(),
                );
                thread::yield_now();
            }
        });
        for _ in 0..1_000 {
            assert_eq!(home.file.read(&home.waker).unwrap(), TEXT.as_bytes());
        }
        stop.store(true, Ordering::Relaxed);
    });
}

/// `O_NONBLOCK` in an editor that would meet our lease is refused, not waited.
#[test]
fn a_lease_is_over_when_the_reading_is() {
    let home = Home::with(TEXT);
    home.file.read(&home.waker).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed())
        .open(home.path())
        .expect("no lease is left");
}
