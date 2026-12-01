//! Non-fatal content diagnostics.
//!
//! The loader reports a warning when it substitutes upstream-compatible
//! behaviour for a recoverable authoring defect (a missing sound file or an
//! undefined user property). Warnings never relax size, depth or path limits.
//!
//! A host collects warnings of one load with [`collect_warnings`] on the
//! loading thread. Outside a collector they are written to stderr, with a
//! process-wide line cap so untrusted content cannot flood the journal.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Warnings retained by one collector; later ones are counted only by the cap.
const MAX_COLLECTED: usize = 64;
/// Stderr lines per process before further warnings are suppressed.
const MAX_STDERR: usize = 256;
/// Bytes of an untrusted string kept in one warning.
const MAX_FIELD_BYTES: usize = 256;

/// A recoverable content defect that the loader replaced with a fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentWarning {
    /// Relative asset name responsible for the warning.
    pub asset: String,
    /// What was skipped or substituted.
    pub message: String,
}

impl fmt::Display for ContentWarning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Asset names and property keys are untrusted: never print control characters.
        write!(
            formatter,
            "{}: {}",
            self.asset.escape_debug(),
            self.message.escape_debug()
        )
    }
}

thread_local! {
    static SINK: RefCell<WarningSink> = const { RefCell::new(WarningSink::Stderr) };
    static PUBLISHED: RefCell<Option<Vec<ContentWarning>>> = const { RefCell::new(None) };
    static SPECULATIVE: Cell<bool> = const { Cell::new(false) };
}

static STDERR_LINES: AtomicUsize = AtomicUsize::new(0);

struct PendingWarning {
    warning: ContentWarning,
    claim: Option<Box<dyn FnOnce() -> bool>>,
}

enum WarningSink {
    Stderr,
    Collector(Vec<ContentWarning>),
    Deferred(DeferredWarnings),
}

impl WarningSink {
    fn scoped<T>(self, load: impl FnOnce() -> T) -> (T, Self) {
        struct Restore(WarningSink);
        impl Drop for Restore {
            fn drop(&mut self) {
                SINK.with(|sink| {
                    *sink.borrow_mut() = std::mem::replace(&mut self.0, WarningSink::Stderr);
                });
            }
        }
        let _restore = Restore(SINK.with(|sink| sink.replace(self)));
        let value = load();
        let sink = SINK.with(|sink| sink.replace(Self::Stderr));
        (value, sink)
    }
}

fn with_published<T>(published: Option<Vec<ContentWarning>>, load: impl FnOnce() -> T) -> T {
    struct Restore(Option<Vec<ContentWarning>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PUBLISHED.with(|published| *published.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(PUBLISHED.with(|warnings| warnings.replace(published)));
    load()
}

/// Remembers diagnostics already emitted during this scene load.
pub(crate) fn track_scene_warnings<T>(load: impl FnOnce() -> T) -> T {
    with_published(Some(Vec::new()), load)
}

/// Warnings owned by one optional preparation. Dropping them releases any
/// pending process-wide claims along with the diagnostics.
#[derive(Default)]
pub(crate) struct DeferredWarnings(Vec<PendingWarning>);

impl DeferredWarnings {
    pub(crate) fn collect<T>(load: impl FnOnce() -> T) -> (T, Self) {
        let (value, sink) = WarningSink::Deferred(Self::default()).scoped(load);
        let WarningSink::Deferred(warnings) = sink else {
            unreachable!("the deferred warning sink stays installed until the load returns");
        };
        (value, warnings)
    }

    pub(crate) fn publish(self) {
        for warning in self.0 {
            report(warning, true);
        }
    }
}

pub(crate) fn with_speculative<T>(plan: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            SPECULATIVE.set(self.0);
        }
    }
    let _restore = Restore(SPECULATIVE.replace(true));
    plan()
}

pub(crate) fn is_speculative() -> bool {
    SPECULATIVE.get()
}

/// Runs `load` and returns the warnings it reported on this thread.
///
/// At most 64 warnings are retained. Nested collectors are independent; the
/// outer collector does not receive the inner warnings.
pub fn collect_warnings<T>(load: impl FnOnce() -> T) -> (T, Vec<ContentWarning>) {
    let (value, sink) = with_published(None, || WarningSink::Collector(Vec::new()).scoped(load));
    let WarningSink::Collector(warnings) = sink else {
        unreachable!("the collector stays installed until the load returns");
    };
    (value, warnings)
}

/// Reports a recoverable defect to the active collector or to stderr.
pub fn warn(asset: &str, message: impl Into<String>) {
    emit(asset, message, None);
}

/// Checks a process-wide deduplication claim when the warning is published.
pub(crate) fn warn_once(asset: &str, message: String, claim: impl FnOnce() -> bool + 'static) {
    emit(asset, message, Some(Box::new(claim)));
}

fn emit(asset: &str, message: impl Into<String>, claim: Option<Box<dyn FnOnce() -> bool>>) {
    if !is_speculative() {
        report(
            PendingWarning {
                warning: ContentWarning {
                    asset: bounded(asset),
                    message: bounded(&message.into()),
                },
                claim,
            },
            false,
        );
    }
}

fn report(pending: PendingWarning, deduplicate: bool) {
    let unclaimed = SINK.with(|sink| {
        let mut sink = sink.borrow_mut();
        if let WarningSink::Deferred(warnings) = &mut *sink {
            if warnings.0.len() < MAX_COLLECTED
                && !warnings
                    .0
                    .iter()
                    .any(|item| item.warning == pending.warning)
            {
                warnings.0.push(pending);
            }
            return None;
        }
        let PendingWarning { warning, claim } = pending;
        if claim.is_some_and(|claim| !claim()) {
            return None;
        }
        let repeated = PUBLISHED.with(|published| {
            let mut published = published.borrow_mut();
            let Some(warnings) = published.as_mut() else {
                return false;
            };
            let repeated = warnings.contains(&warning);
            if !repeated && warnings.len() < MAX_STDERR {
                warnings.push(warning.clone());
            }
            repeated
        });
        if deduplicate && repeated {
            return None;
        }
        if let WarningSink::Collector(warnings) = &mut *sink {
            if warnings.len() < MAX_COLLECTED {
                warnings.push(warning);
            }
            None
        } else {
            Some(warning)
        }
    });
    if let Some(warning) = unclaimed {
        let line = STDERR_LINES.fetch_add(1, Ordering::Relaxed);
        if line < MAX_STDERR {
            eprintln!("content warning: {warning}");
        } else if line == MAX_STDERR {
            eprintln!("content warning: further warnings suppressed");
        }
    }
}

fn bounded(text: &str) -> String {
    if text.len() <= MAX_FIELD_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_FIELD_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speculative_marker_restores_the_loader_after_unwind() {
        let ((), warnings) = collect_warnings(|| {
            let result = std::panic::catch_unwind(|| {
                with_speculative(|| {
                    assert!(is_speculative());
                    warn("scene.json", "speculative warning");
                    panic!("planner failed");
                });
            });
            assert!(result.is_err());
            assert!(!is_speculative());
            warn("scene.json", "loader warning");
        });
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].message, "loader warning");
    }

    #[test]
    fn collector_receives_bounded_warnings_and_restores_outer_scope() {
        let ((), outer) = collect_warnings(|| {
            warn("outer.json", "first");
            let ((), inner) = collect_warnings(|| {
                for index in 0..100 {
                    warn("inner.json", format!("warning {index}"));
                }
            });
            assert_eq!(inner.len(), MAX_COLLECTED);
            warn("outer.json", "x".repeat(1000));
        });
        assert_eq!(outer.len(), 2);
        assert_eq!(outer[0].message, "first");
        assert!(outer[1].message.len() <= MAX_FIELD_BYTES + '…'.len_utf8());
    }

    #[test]
    fn display_escapes_control_characters() {
        let warning = ContentWarning {
            asset: "a\u{1b}[2J".into(),
            message: "line\nbreak".into(),
        };
        assert_eq!(warning.to_string(), "a\\u{1b}[2J: line\\nbreak");
    }
}
