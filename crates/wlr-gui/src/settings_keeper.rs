//! Keeps the application and the person's `config.toml` in step, in a thread of
//! its own: the window never waits for a disk or for an editor.
//!
//! The file is the truth. What the application changes goes into it, and what
//! the person saves comes back at once.

use std::{
    io,
    path::Path,
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::Duration,
};

use wlr_config::{
    Change, Problem, ProblemKind, ReadError, SectionKind, Settings, SettingsFile, UpdateError,
    words,
};
use wlr_control::socket_watch::Waker;

use crate::{file_trouble::FileTrouble, prefs::Prefs, tr};

/// Why the application cannot change its settings now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trouble {
    /// The person has closed the file for writing, or it is not theirs.
    ReadOnly,
    /// The text has mistakes.
    Mistake {
        /// The first one.
        first: Problem,
        /// How many follow it.
        more: usize,
        /// The first one that hides what the library is made of.
        library: Option<Box<Problem>>,
    },
    /// It cannot be read, for this reason.
    Unreadable(String),
}

/// One look at the file.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    /// What it says; `None`: nothing to go by (no file, an empty one, a
    /// mistake), and what was known still holds.
    pub settings: Option<Settings>,
    /// Whether there is a file.
    pub exists: bool,
    /// Why it cannot be changed.
    pub trouble: Option<Trouble>,
}

impl Seen {
    fn of(file: &SettingsFile, text: Result<Vec<u8>, ReadError>) -> Self {
        let nothing = Self {
            settings: None,
            exists: true,
            trouble: None,
        };
        let text = match text {
            Ok(text) => text,
            // An editor may have moved it aside for a moment.
            Err(ReadError::Missing) => {
                return Self {
                    exists: false,
                    ..nothing
                };
            }
            Err(error) => {
                return Self {
                    trouble: Some(Trouble::Unreadable(unreadable(&error))),
                    ..nothing
                };
            }
        };
        let read_only = file.is_read_only().then_some(Trouble::ReadOnly);
        // A cut save, or a full disk: no text at all.
        if text.is_empty() {
            return Self {
                trouble: read_only,
                ..nothing
            };
        }
        let reading = wlr_config::read(&text);
        let mut mistakes = reading
            .problems
            .iter()
            .filter(|problem| problem.severity() == wlr_config::Severity::Error);
        let library = mistakes.clone().find(|problem| hides_library(problem));
        match mistakes.next() {
            Some(problem) => Self {
                trouble: Some(Trouble::Mistake {
                    first: problem.clone(),
                    more: mistakes.count(),
                    library: library.cloned().map(Box::new),
                }),
                ..nothing
            },
            None => Self {
                settings: reading.settings,
                trouble: read_only,
                ..nothing
            },
        }
    }

    /// The file as it is now, for a program that starts and knows nothing yet: of
    /// a file with mistakes it gets the keys without one. An editor that keeps
    /// the file open for writing is not waited for longer than a blink.
    pub fn now(path: &Path) -> Self {
        const BLINK: Duration = Duration::from_millis(100);
        let file = SettingsFile::new(path).within(BLINK);
        let text = Waker::new()
            .map_err(ReadError::Io)
            .and_then(|waker| file.read(&waker));
        let valid = text
            .as_ref()
            .ok()
            .filter(|text| !text.is_empty())
            .and_then(|text| wlr_config::read(text).settings);
        let seen = Self::of(&file, text);
        Self {
            settings: seen.settings.or(valid),
            ..seen
        }
    }
}

/// Why the file cannot be read, in the interface language.
fn unreadable(error: &ReadError) -> String {
    match error {
        // The title above it says already that the file cannot be read.
        ReadError::Io(error) => error.to_string(),
        error => words::unreadable(error, words::Say(crate::i18n::language())).into_owned(),
    }
}

/// The settings for a program that only reads them and does without: the tray.
/// What cannot be read is the default.
pub fn read_prefs() -> Prefs {
    let Some(path) = crate::paths::settings_file() else {
        return Prefs::default();
    };
    let seen = Seen::now(&path);
    if let Some(Trouble::Unreadable(reason)) = &seen.trouble {
        eprintln!("{}: {reason}; using defaults", path.display());
    }
    prefs_of(&seen)
}

/// The settings for a command that answers what is in the library. A file that
/// does not say which folders those are is an error: with the default ones the
/// answer would be a wrong one.
pub fn read_library_prefs() -> anyhow::Result<Prefs> {
    let Some(path) = crate::paths::settings_file() else {
        return Ok(Prefs::default());
    };
    let seen = Seen::now(&path);
    let trouble = match seen.trouble.clone() {
        // A cut save, or a full disk: the folders were in the text that is lost.
        None | Some(Trouble::ReadOnly) if seen.exists && seen.settings.is_none() => {
            Some(FileTrouble::empty(&path))
        }
        None | Some(Trouble::ReadOnly) => None,
        Some(Trouble::Mistake { first, library, .. }) => {
            // Nothing is known of a text that is no TOML.
            let hidden = seen.settings.is_none().then_some(first);
            library
                .map(|problem| *problem)
                .or(hidden)
                .map(|first| Trouble::Mistake {
                    first,
                    more: 0,
                    library: None,
                })
                .and_then(|trouble| FileTrouble::of(None, Some(&trouble), &path))
        }
        unreadable => FileTrouble::of(None, unreadable.as_ref(), &path),
    };
    if let Some(trouble) = trouble {
        anyhow::bail!("{}: {}", path.display(), trouble.reason());
    }
    Ok(prefs_of(&seen))
}

fn prefs_of(seen: &Seen) -> Prefs {
    let home = crate::paths::home();
    let settings = seen.settings.as_ref();
    settings
        .map(|settings| Prefs::of(settings, home.as_deref()))
        .unwrap_or_default()
}

/// Whether the mistake may hide the folders: it is in their section, a key of that
/// section stands elsewhere, or a section is called what nobody knows.
fn hides_library(problem: &Problem) -> bool {
    const LIBRARY: &str = "library";
    let inside = |key: &str| key.split('.').next() == Some(LIBRARY);
    problem.key.as_deref().is_some_and(inside)
        || match &problem.kind {
            ProblemKind::BelongsTo { sections } => sections.contains(&SectionKind::Library),
            ProblemKind::UnknownSection { similar } => similar.is_none_or(|name| name == LIBRARY),
            _ => false,
        }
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
    /// They are not written yet, for this reason, in the interface language. The
    /// keeper goes on trying.
    Waiting(String),
}

/// The reason of a refused write in the interface language.
pub fn refusal(error: &UpdateError) -> String {
    match error {
        UpdateError::ReadOnly => tr!("The settings file is read-only.").to_owned(),
        UpdateError::Invalid(problems) => tr!(
            "There is a mistake in line {} of the settings file.",
            problems.first().map_or(1, |problem| problem.place.line)
        ),
        UpdateError::Read(error) => tr!("The settings file cannot be read: {}", unreadable(error)),
        UpdateError::Io(error) => tr!("The settings file cannot be written: {}", error),
    }
}

/// The thread that reads, watches and writes the file.
#[derive(Debug)]
pub struct Keeper {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<Result<(), UpdateError>>>,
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

impl Keeper {
    /// Ends the thread after the last change. A busy file is waited for only
    /// for a moment: the window is closing.
    ///
    /// # Errors
    ///
    /// The last changes are not in the file.
    pub fn close(mut self) -> Result<(), UpdateError> {
        self.end()
    }

    fn end(&mut self) -> Result<(), UpdateError> {
        self.inbox().ended = true;
        self.shared.waker.wake();
        let thread = self.thread.take();
        thread.map_or(Ok(()), |thread| {
            thread.join().expect("the keeper does not panic")
        })
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        if self.thread.is_some()
            && let Err(error) = self.end()
        {
            eprintln!("wallarium-picker: the last change is lost: {error}");
        }
    }
}

/// How long a closing window waits for a busy file.
const FAREWELL: Duration = Duration::from_millis(500);

fn keep(file: &SettingsFile, shared: &Shared, news: &dyn Fn(News)) -> Result<(), UpdateError> {
    let mut watch = Watch::new(file.path());
    let mut last_good = String::new();
    let mut pending = Vec::new();
    let mut calls = 0;
    let mut look = true;
    let mut told = false;
    loop {
        if look && pending.is_empty() {
            let text = file.read(&shared.waker);
            // Somebody else is at the file: what is known holds, and there may
            // be something to do meanwhile.
            look = matches!(text, Err(ReadError::Interrupted | ReadError::Busy(_)));
            if !matches!(text, Err(ReadError::Interrupted)) {
                if let Ok(text) = &text
                    && !text.is_empty()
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
        if ended {
            return if pending.is_empty() {
                Ok(())
            } else {
                // The wake-up that says goodbye may still be on its way: it must
                // not end this last wait.
                let quiet = Waker::new().map_err(UpdateError::Io)?;
                let file = file.within(FAREWELL);
                file.update(&last_good, &pending, &quiet).map(drop)
            };
        }
        if !pending.is_empty() {
            match file.update(&last_good, &pending, &shared.waker) {
                // More changes have come, or the window closes.
                Err(UpdateError::Read(ReadError::Interrupted)) => {}
                Err(UpdateError::Read(error @ ReadError::Busy(_))) => {
                    if !std::mem::replace(&mut told, true) {
                        news(News::Waiting(unreadable(&error)));
                    }
                }
                result => {
                    pending.clear();
                    told = false;
                    news(News::Saved(result.map(drop)));
                    // Also after a refusal: the application learns why.
                    look = true;
                }
            }
        } else if !look {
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
            matches!(&seen.trouble, Some(Trouble::Mistake { first, .. }) if first.place.line == 3)
                && seen.settings.is_none()
        });
        assert!(
            shows(&Seen::now(&path), Theme::Dark),
            "a start has nothing better"
        );
        keeper.change(theme(Theme::Light));
        let refused = news.iter().find_map(|one| match one {
            News::Saved(result) => Some(result.expect_err("refused")),
            News::Seen { .. } | News::Waiting(_) => None,
        });
        assert!(refusal(&refused.expect("an answer")).contains('3'));
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        fs::write(&path, text.replace("500", "120")).unwrap();
        seen(&news, |seen, _| seen.trouble.is_none());
    }

    /// The service is at the file for a moment while the window closes.
    #[test]
    fn a_change_right_before_the_close_is_written() {
        let dir = TempDir::new();
        let path = dir.path().join("config.toml");
        fs::write(&path, "# mine\n").unwrap();
        for round in 0..40 {
            let wanted = if round % 2 == 0 {
                Theme::Dark
            } else {
                Theme::Light
            };
            let (keeper, news) = start(&path);
            seen(&news, |_, _| true);
            let turn = fs::File::open(dir.path()).unwrap();
            rustix::fs::flock(&turn, rustix::fs::FlockOperation::LockExclusive).unwrap();
            let service = std::thread::spawn(move || {
                Waker::new().unwrap().wait(Duration::from_millis(30));
                drop(turn);
            });
            keeper.change(theme(wanted));
            keeper.close().expect("there was time enough");
            service.join().unwrap();
            assert!(shows(&Seen::now(&path), wanted), "round {round}");
        }
    }

    /// The service is stopped in the middle of its turn at the file.
    #[test]
    fn the_window_closes_whoever_holds_the_file() {
        let dir = TempDir::new();
        let path = dir.path().join("config.toml");
        fs::write(&path, "# mine\n").unwrap();
        let turn = fs::File::open(dir.path()).unwrap();
        rustix::fs::flock(&turn, rustix::fs::FlockOperation::LockExclusive).unwrap();
        let (keeper, _news) = start(&path);
        keeper.change(theme(Theme::Dark));
        let (closed, is_closed) = channel();
        std::thread::spawn(move || closed.send(keeper.close()).unwrap());
        let lost = is_closed.recv_timeout(LONG).expect("the window is gone");
        let lost = lost.expect_err("the change is not in the file");
        assert!(matches!(
            lost,
            UpdateError::Read(ReadError::Busy(wlr_config::Busy::Turn))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "# mine\n");
    }

    /// vim moves the old file aside before it writes the new one, and a full disk
    /// leaves an empty one: neither means that the person wants the defaults.
    #[test]
    fn a_missing_or_empty_file_takes_nothing_away() {
        let dir = TempDir::new();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[window]\ntheme = \"dark\"\n").unwrap();
        let (keeper, news) = start(&path);
        seen(&news, |seen, _| shows(seen, Theme::Dark));
        fs::rename(&path, dir.path().join("config.toml~")).unwrap();
        seen(&news, |seen, _| !seen.exists && seen.settings.is_none());
        fs::write(&path, "").unwrap();
        seen(&news, |seen, _| seen.exists && seen.settings.is_none());
        // A change starts from the last text there was.
        let text_size = WindowSetting::TextSize(wlr_config::Whole::new(120));
        keeper.change(vec![Change::Window(text_size)]);
        seen(&news, |seen, _| shows(seen, Theme::Dark));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("dark") && text.contains("120"), "{text}");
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

        // One that keeps it for long: the person is told, and nothing is lost.
        let editor = fs::OpenOptions::new().append(true).open(&path).unwrap();
        let call = keeper.change(theme(Theme::Dark));
        let waits = |one: News| matches!(one, News::Waiting(_));
        while !waits(news.recv_timeout(LONG).expect("news")) {}
        drop(editor);
        seen(&news, |seen, changes| {
            shows(seen, Theme::Dark) && changes == call
        });
        assert!(keeper.close().is_ok());
    }
}
