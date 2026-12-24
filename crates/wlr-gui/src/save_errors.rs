//! Failed writes of the picker's own files (decision `gui/write-errors-reported`).
//!
//! The user's data — the settings (`config.toml`) and the support verdicts — is
//! saved after user actions and inspect replies. A failed write is logged every
//! time and shown once as a quiet notice; the notice comes again only after a
//! write of that file has succeeded and then failed anew, so a read-only
//! config directory does not flood the window. Caches (catalog index,
//! thumbnails) and `window.json` are only logged, by their writers.

use std::{fmt, io, path::Path};

/// A user file of the picker whose failed write the user is told about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserFile {
    /// `config.toml`.
    Settings,
    /// The support verdict cache.
    Verdicts,
}

/// One failed write.
#[derive(Debug, PartialEq, Eq)]
pub struct SaveFailure {
    /// The line for the log.
    pub log: String,
    /// The reason for the notice detail.
    pub reason: String,
    /// Whether to show a notice (the first failure since the last success).
    pub notify: bool,
}

impl fmt::Display for SaveFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.log)
    }
}

/// Which user files are failing to save.
#[derive(Debug, Default)]
pub struct SaveErrors {
    settings_failing: bool,
    verdicts_failing: bool,
}

impl SaveErrors {
    /// Records the result of writing `file` at `path`; `Some` on a failure.
    pub fn record(
        &mut self,
        file: UserFile,
        path: &Path,
        result: io::Result<()>,
    ) -> Option<SaveFailure> {
        let failing = match file {
            UserFile::Settings => &mut self.settings_failing,
            UserFile::Verdicts => &mut self.verdicts_failing,
        };
        match result {
            Ok(()) => {
                *failing = false;
                None
            }
            Err(error) => Some(SaveFailure {
                log: format!("could not save {}: {error}", path.display()),
                reason: error.to_string(),
                notify: !std::mem::replace(failing, true),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_write_is_reported_once_per_streak() {
        let path = Path::new("/x/config.toml");
        let mut errors = SaveErrors::default();
        let mut record = |result| errors.record(UserFile::Settings, path, result);
        let fail = || Err(io::Error::other("read-only"));

        let first = record(fail()).expect("the write error is not lost");
        assert!(first.notify);
        assert!(first.log.contains("config.toml"), "{}", first.log);
        assert_eq!(first.reason, "read-only");
        assert!(!record(fail()).expect("logged again").notify, "one notice");
        assert_eq!(record(Ok(())), None);
        assert!(record(fail()).expect("failure").notify, "a new streak");
    }

    #[test]
    fn files_are_tracked_separately() {
        let mut errors = SaveErrors::default();
        let path = Path::new("/nowhere");
        let fail = || Err(io::Error::other("disk full"));
        assert!(
            errors
                .record(UserFile::Settings, path, fail())
                .expect("err")
                .notify
        );
        assert!(
            errors
                .record(UserFile::Verdicts, path, fail())
                .expect("err")
                .notify
        );
        assert!(
            !errors
                .record(UserFile::Verdicts, path, fail())
                .expect("err")
                .notify
        );
    }
}
