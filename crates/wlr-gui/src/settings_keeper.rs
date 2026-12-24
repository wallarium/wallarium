//! Keeps the application and the person's `config.toml` in step, in a thread of
//! its own: the window never waits for a disk or for an editor.
//!
//! The file is the truth. What the application changes goes into it, and what
//! the person saves comes back at once.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::Duration,
};

use wlr_config::{Change, ReadError, Settings, SettingsFile, UpdateError};
use wlr_control::socket_watch::Waker;

use crate::{prefs::Prefs, tr};

/// `config.toml` in the configuration directory ([`crate::paths::config_dir`]).
pub fn file() -> Option<PathBuf> {
    crate::paths::config_dir().map(|dir| dir.join("config.toml"))
}

/// Why the application cannot change its settings now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trouble {
    /// The person has closed the file for writing, or it is not theirs.
    ReadOnly,
    /// The first mistake is in this line.
    Mistake(usize),
    /// It cannot be read, for this reason.
    Unreadable(String),
}

/// One look at the file.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    /// What it says; `None`: nothing to go by, what was known still holds. Of a
    /// file with mistakes, the keys without one.
    pub settings: Option<Settings>,
    /// Whether there is a file.
    pub exists: bool,
    /// Why it cannot be changed.
    pub trouble: Option<Trouble>,
}

impl Seen {
    fn of(file: &SettingsFile, text: Result<Vec<u8>, ReadError>) -> Self {
        let text = match text {
            Ok(text) => text,
            Err(ReadError::Missing) => {
                return Self {
                    settings: Some(Settings::default()),
                    exists: false,
                    trouble: None,
                };
            }
            Err(error) => {
                return Self {
                    settings: None,
                    exists: true,
                    trouble: Some(Trouble::Unreadable(error.to_string())),
                };
            }
        };
        let reading = wlr_config::read(&text);
        let mistake = reading
            .problems
            .iter()
            .find(|problem| problem.severity() == wlr_config::Severity::Error);
        Self {
            trouble: match mistake {
                Some(problem) => Some(Trouble::Mistake(problem.place.line)),
                None => file.is_read_only().then_some(Trouble::ReadOnly),
            },
            settings: reading.settings,
            exists: true,
        }
    }

    /// The file as it is now, for a program that starts. An editor that keeps it
    /// open for writing is not waited for longer than a blink.
    pub fn now(path: &Path) -> Self {
        const BLINK: Duration = Duration::from_millis(100);
        let file = SettingsFile::new(path);
        let text = Waker::new()
            .and_then(|waker| Ok((waker, Waker::new()?)))
            .map_err(ReadError::Io)
            .and_then(|(late, done)| {
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        if !done.wait(BLINK) {
                            late.wake();
                        }
                    });
                    let text = file.read(&late);
                    done.wake();
                    text
                })
            });
        Self::of(&file, text)
    }
}

/// The settings for a program that only reads them: the tray, the commands
/// without a window. What cannot be read is the default.
pub fn read_prefs() -> Prefs {
    let Some(path) = file() else {
        return Prefs::default();
    };
    let seen = Seen::now(&path);
    if let Some(Trouble::Unreadable(reason)) = &seen.trouble {
        eprintln!("{}: {reason}; using defaults", path.display());
    }
    let home = crate::paths::home();
    seen.settings
        .map(|settings| Prefs::of(&settings, home.as_deref()))
        .unwrap_or_default()
}

/// What the keeper tells the application.
#[derive(Debug)]
pub enum News {
    /// The file was looked at after the first `changes` calls of
    /// [`Keeper::change`]. Before the latest of them, it is out of date.
    Seen {
        /// The file.
        seen: Box<Seen>,
        /// Calls it includes.
        changes: u64,
    },
    /// The changes up to this call are written, or refused.
    Saved(Result<(), UpdateError>),
}

/// The reason of a refused write in the interface language.
pub fn refusal(error: &UpdateError) -> String {
    match error {
        UpdateError::ReadOnly => tr!("The settings file is read-only.").to_owned(),
        UpdateError::Invalid(problems) => tr!(
            "There is a mistake in line {} of the settings file.",
            problems.first().map_or(1, |problem| problem.place.line)
        ),
        UpdateError::Read(_) | UpdateError::Io(_) => error.to_string(),
    }
}

/// The thread that reads, watches and writes the file.
#[derive(Debug)]
pub struct Keeper {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct Shared {
    inbox: Mutex<Inbox>,
    waker: Waker,
}

#[derive(Debug, Default)]
struct Inbox {
    changes: Vec<Change>,
    /// Calls of [`Keeper::change`] so far.
    calls: u64,
    ended: bool,
}

impl Keeper {
    /// Watches the file at `path` and tells `news` about it from the thread.
    ///
    /// # Errors
    ///
    /// No descriptors or threads are left.
    pub fn start(path: &Path, news: impl Fn(News) + Send + 'static) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            inbox: Mutex::default(),
            waker: Waker::new()?,
        });
        let file = SettingsFile::new(path);
        let thread = std::thread::Builder::new()
            .name("wlr-gui-settings".into())
            .spawn({
                let shared = Arc::clone(&shared);
                move || keep(&file, &shared, &news)
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Writes `changes` soon. Returns the number of this call, for [`News::Seen`].
    pub fn change(&self, changes: Vec<Change>) -> u64 {
        let calls = {
            let mut inbox = self.inbox();
            inbox.changes.extend(changes);
            inbox.calls += 1;
            inbox.calls
        };
        self.shared.waker.wake();
        calls
    }

    fn inbox(&self) -> std::sync::MutexGuard<'_, Inbox> {
        self.shared
            .inbox
            .lock()
            .expect("nobody panics with the lock")
    }
}

impl Drop for Keeper {
    /// Writes what is still to be written. An editor that keeps the file open
    /// is not waited for: the change is lost then, and the log says so.
    fn drop(&mut self) {
        self.inbox().ended = true;
        self.shared.waker.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn keep(file: &SettingsFile, shared: &Shared, news: &dyn Fn(News)) {
    let mut watch = Watch::new(file.path());
    let mut last_good = String::new();
    let mut pending = Vec::new();
    let mut calls = 0;
    let mut look = true;
    loop {
        if look {
            let text = file.read(&shared.waker);
            // Somebody is writing, and there is something to do meanwhile.
            look = matches!(text, Err(ReadError::Interrupted));
            if !look {
                if let Ok(text) = &text
                    && wlr_config::read(text).is_valid()
                {
                    last_good = String::from_utf8_lossy(text).into_owned();
                }
                let seen = Box::new(Seen::of(file, text));
                news(News::Seen {
                    seen,
                    changes: calls,
                });
            }
        }
        let ended = {
            let mut inbox = shared.inbox.lock().expect("nobody panics with the lock");
            pending.append(&mut inbox.changes);
            // Every call gets its news, also one that changes nothing.
            look |= calls != inbox.calls;
            calls = inbox.calls;
            inbox.ended
        };
        if !pending.is_empty() {
            if ended {
                // The window is gone: write now or not at all.
                shared.waker.wake();
            }
            match file.update(&last_good, &pending, &shared.waker) {
                // More changes have come while an editor was waited for.
                Err(UpdateError::Read(ReadError::Interrupted)) if !ended => {}
                result => {
                    pending.clear();
                    if let (true, Err(error)) = (ended, &result) {
                        eprintln!("wallarium-picker: the last change is lost: {error}");
                    }
                    news(News::Saved(result.map(drop)));
                    // Also after a refusal: the application learns why.
                    look = true;
                }
            }
            if !ended {
                continue;
            }
        }
        if ended {
            return;
        }
        if !look {
            look = watch.wait(&shared.waker);
        }
    }
}

/// Waits for a change of the file.
#[cfg(unix)]
struct Watch(wlr_control::path_watch::PathWatch);

#[cfg(unix)]
impl Watch {
    fn new(path: &Path) -> Self {
        Self(wlr_control::path_watch::PathWatch::of_contents(path))
    }

    /// `false`: the waker ended the wait.
    fn wait(&mut self, waker: &Waker) -> bool {
        self.0.wait(None, waker) == wlr_control::path_watch::Waited::Changed
    }
}

/// The file is not read here either ([`SettingsFile`]): only the waker counts.
#[cfg(not(unix))]
struct Watch;

#[cfg(not(unix))]
impl Watch {
    fn new(_: &Path) -> Self {
        Self
    }

    fn wait(&mut self, waker: &Waker) -> bool {
        while !waker.wait(Duration::from_secs(3600)) {}
        false
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        sync::mpsc::{Receiver, channel},
    };

    use wlr_config::{Theme, WindowSetting};

    use super::*;
    use crate::test_support::TempDir;

    const LONG: Duration = Duration::from_secs(20);

    fn theme(theme: Theme) -> Vec<Change> {
        vec![Change::Window(WindowSetting::Theme(Some(theme)))]
    }

    fn start(path: &Path) -> (Keeper, Receiver<News>) {
        let (sender, news) = channel();
        let keeper = Keeper::start(path, move |one| drop(sender.send(one))).unwrap();
        (keeper, news)
    }

    /// Waits until the file is seen to be `fits`.
    fn seen(news: &Receiver<News>, fits: impl Fn(&Seen, u64) -> bool) {
        loop {
            if let News::Seen { seen, changes } = news.recv_timeout(LONG).expect("news")
                && fits(&seen, changes)
            {
                return;
            }
        }
    }

    fn shows(seen: &Seen, theme: Theme) -> bool {
        seen.settings
            .as_ref()
            .is_some_and(|settings| settings.window.theme == Some(theme))
    }

    #[test]
    fn both_write_and_both_are_seen() {
        let dir = TempDir::new();
        let path = dir.path().join("wallarium/config.toml");
        assert!(!Seen::now(&path).exists);
        let (keeper, news) = start(&path);
        seen(&news, |seen, _| !seen.exists && seen.trouble.is_none());

        let call = keeper.change(theme(Theme::Dark));
        seen(&news, |seen, changes| {
            shows(seen, Theme::Dark) && changes == call
        });
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("# mine\n{}", text.replace("dark", "light"))).unwrap();
        seen(&news, |seen, _| shows(seen, Theme::Light));

        // The last change is written before the window is gone.
        keeper.change(theme(Theme::System));
        drop(keeper);
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, "# mine\n[window]\ntheme = \"system\"\n");
    }

    #[test]
    fn a_file_with_a_mistake_is_left_alone_and_said() {
        let dir = TempDir::new();
        let path = dir.path().join("config.toml");
        let text = "[window]\ntheme = \"dark\"\ntext_size = 500\n";
        fs::write(&path, text).unwrap();
        let (keeper, news) = start(&path);
        seen(&news, |seen, _| {
            seen.trouble == Some(Trouble::Mistake(3)) && shows(seen, Theme::Dark)
        });
        keeper.change(theme(Theme::Light));
        let refused = news.iter().find_map(|one| match one {
            News::Saved(result) => Some(result.expect_err("refused")),
            News::Seen { .. } => None,
        });
        assert!(refusal(&refused.expect("an answer")).contains('3'));
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        fs::write(&path, text.replace("500", "120")).unwrap();
        seen(&news, |seen, _| seen.trouble.is_none());
    }

    #[test]
    fn a_read_only_file_is_known_before_anybody_tries() {
        let dir = TempDir::new();
        let path = dir.path().join("config.toml");
        fs::write(&path, "").unwrap();
        let (_keeper, news) = start(&path);
        seen(&news, |seen, _| seen.trouble.is_none());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        seen(&news, |seen, _| seen.trouble == Some(Trouble::ReadOnly));
    }

    #[test]
    fn an_editor_that_keeps_the_file_open_holds_up_nobody() {
        let dir = TempDir::new();
        let path = dir.path().join("config.toml");
        fs::write(&path, "# mine\n").unwrap();
        let editor = fs::OpenOptions::new().append(true).open(&path).unwrap();
        let now = Seen::now(&path);
        assert!(matches!(now.trouble, Some(Trouble::Unreadable(_))));

        let (keeper, news) = start(&path);
        keeper.change(theme(Theme::Dark));
        let call = keeper.change(theme(Theme::Light));
        assert!(news.recv_timeout(Duration::from_millis(100)).is_err());
        drop(editor);
        seen(&news, |seen, changes| {
            shows(seen, Theme::Light) && changes == call
        });

        let _editor = fs::OpenOptions::new().append(true).open(&path).unwrap();
        keeper.change(theme(Theme::Dark));
        drop(keeper);
    }
}
