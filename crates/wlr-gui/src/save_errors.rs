//! Failed writes of the picker's own files (decision `gui/write-errors-reported`).
//!
//! The user's data — the settings (`gui.json`) and the support verdicts — is
//! saved after user actions and inspect replies. A failed write is logged every
//! time and shown once as a quiet notice; the notice comes again only after a
//! write of that file has succeeded and then failed anew, so a read-only
//! config directory does not flood the window. Caches (catalog index,
//! thumbnails) are only logged, by their writers.

use std::{fmt, io, path::Path};

/// A user file of the picker whose failed write the user is told about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserFile {
    /// `gui.json`.
    Prefs,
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
    prefs_failing: bool,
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
            UserFile::Prefs => &mut self.prefs_failing,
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
    use crate::{prefs::Prefs, test_support::TempDir};

    #[test]
    fn a_failed_prefs_write_is_reported_once_per_streak() {
        let dir = TempDir::new();
        // A file where the parent directory should be: every write fails.
        let blocker = dir.path().join("config");
        std::fs::write(&blocker, b"").expect("write");
        let bad = blocker.join("gui.json");
        let good = dir.path().join("gui.json");
        let prefs = Prefs::default();
        let mut errors = SaveErrors::default();

        let first = errors
            .record(UserFile::Prefs, &bad, prefs.save(&bad))
            .expect("the write error is not lost");
        assert!(first.notify);
        assert!(first.log.contains("gui.json"), "{}", first.log);
        assert!(!first.reason.is_empty());

        let again = errors
            .record(UserFile::Prefs, &bad, prefs.save(&bad))
            .expect("logged again");
        assert!(!again.notify, "one notice per streak");

        assert_eq!(
            errors.record(UserFile::Prefs, &good, prefs.save(&good)),
            None
        );
        let after = errors
            .record(UserFile::Prefs, &bad, prefs.save(&bad))
            .expect("failure");
        assert!(after.notify, "a new streak after a success");
    }

    #[test]
    fn files_are_tracked_separately() {
        let mut errors = SaveErrors::default();
        let path = Path::new("/nowhere");
        let fail = || Err(io::Error::other("disk full"));
        assert!(
            errors
                .record(UserFile::Prefs, path, fail())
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
