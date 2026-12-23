//! What a failed step left behind: the result of a failed work together with
//! the result of cleaning up after it.
use anyhow::Result;
use wlr_render::RenderError;
use wlr_video::{SceneSoundError, VideoAudioError, VideoError};

/// Work and the cleanup after it both failed.
#[derive(Debug)]
struct CleanupFailure {
    primary: anyhow::Error,
    cleanup: anyhow::Error,
}
impl std::fmt::Display for CleanupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:#}; additionally, cleanup: {:#}",
            self.primary, self.cleanup
        )
    }
}
impl std::error::Error for CleanupFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.primary.as_ref())
    }
}

/// The result of work and of the cleanup after it; the first failure stays
/// the primary one.
pub fn finish<T>(result: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(cleanup)) => Err(cleanup),
        (Err(primary), cleanup) => Err(failed(primary, cleanup)),
    }
}

/// [`finish`] of work that failed with `primary`.
pub(crate) fn failed(primary: anyhow::Error, cleanup: Result<()>) -> anyhow::Error {
    match cleanup {
        Ok(()) => primary,
        Err(cleanup) => CleanupFailure { primary, cleanup }.into(),
    }
}

/// The media failure `cause` carries, whichever step wrapped it.
fn media_error<'error>(
    cause: &'error (dyn std::error::Error + 'static),
) -> Option<&'error VideoError> {
    cause.downcast_ref::<VideoError>().or_else(|| {
        if let Some(VideoAudioError::Decode(error)) = cause.downcast_ref::<VideoAudioError>() {
            return Some(error);
        }
        match cause.downcast_ref::<SceneSoundError>()? {
            SceneSoundError::Source { error, .. } => Some(error),
            _ => None,
        }
    })
}

/// Whether `error` says that something the failed work owned may still run:
/// a cleanup recorded by [`finish`], or a decoder that did not retire.
pub(crate) fn left_running(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<CleanupFailure>()
            || matches!(media_error(cause), Some(VideoError::Cleanup(_)))
            || matches!(
                cause.downcast_ref::<VideoAudioError>(),
                Some(VideoAudioError::Cleanup(_))
            )
            || matches!(
                cause.downcast_ref::<SceneSoundError>(),
                Some(SceneSoundError::Cleanup(_))
            )
    })
}

/// Whether `error` is no verdict about the wallpaper: its preparation was
/// cancelled, or ran out of the time it had.
pub(crate) fn interrupted(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            media_error(cause),
            Some(VideoError::Cancelled | VideoError::Timeout(_))
        ) || matches!(
            cause.downcast_ref::<wlr_content::ContentError>(),
            Some(wlr_content::ContentError::Cancelled { .. })
        )
    })
}

/// A source that failed to prepare or to shut down. `confirmed` says whether
/// the work it owned is gone all the same: a preparation that failed before
/// it started any, or stopped what it had started, leaves nothing behind.
#[derive(Debug)]
pub(crate) struct Cleanup {
    pub(crate) error: RenderError,
    pub(crate) confirmed: bool,
    /// [`interrupted`], kept because `error` is only a text by now.
    pub(crate) interrupted: bool,
}

impl Cleanup {
    pub(crate) fn confirmed(error: RenderError) -> Self {
        Self {
            error,
            confirmed: true,
            interrupted: false,
        }
    }

    pub(crate) fn unconfirmed(error: RenderError) -> Self {
        Self {
            error,
            confirmed: false,
            interrupted: false,
        }
    }

    /// A preparation that failed with `error` and has already stopped what it
    /// had started; `error` carries a stop that failed.
    pub(crate) fn of_preparation(error: &anyhow::Error) -> Self {
        Self {
            error: RenderError::Source(format!("{error:#}")),
            confirmed: !left_running(error),
            interrupted: interrupted(error),
        }
    }

    /// Whether a shutdown, successful or not, retired the source's owned work.
    pub(crate) fn retired(cleanup: &Result<(), Self>) -> bool {
        cleanup
            .as_ref()
            .map_or_else(|cleanup| cleanup.confirmed, |()| true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    /// A refusal is told from a doubt by what its error owns, not by its text.
    #[test]
    fn only_a_failed_cleanup_leaves_work_running() {
        let unreadable = || VideoError::Unreadable("moov atom not found".into());
        let stuck = || VideoError::Cleanup("joining video decoder deadline".into());
        for (error, running) in [
            (anyhow::Error::new(unreadable()), false),
            (VideoAudioError::Decode(unreadable()).into(), false),
            (
                SceneSoundError::Source {
                    index: 0,
                    error: unreadable(),
                }
                .into(),
                false,
            ),
            (stuck().into(), true),
            (VideoAudioError::Decode(stuck()).into(), true),
            (
                SceneSoundError::Source {
                    index: 0,
                    error: stuck(),
                }
                .into(),
                true,
            ),
            (
                failed(unreadable().into(), Err(anyhow::anyhow!("kept running"))),
                true,
            ),
            (failed(unreadable().into(), Ok(())), false),
        ] {
            let text = format!("{error:#}");
            assert_eq!(left_running(&error), running, "{text}");
            let outer = Err::<(), _>(error).context("scene video").unwrap_err();
            assert_eq!(left_running(&outer), running, "in context: {text}");
            let refusal = Cleanup::of_preparation(&outer);
            assert_eq!(refusal.confirmed, !running);
            assert_eq!(refusal.error.to_string(), format!("scene video: {text}"));
        }
    }

    /// Only a preparation that was cut short is no verdict.
    #[test]
    fn an_interrupted_preparation_is_told_from_a_refusal() {
        for (error, expected) in [
            (anyhow::Error::new(VideoError::Cancelled), true),
            (VideoError::Timeout("preparing audio").into(), true),
            (VideoAudioError::Decode(VideoError::Cancelled).into(), true),
            (
                SceneSoundError::Source {
                    index: 0,
                    error: VideoError::Cancelled,
                }
                .into(),
                true,
            ),
            (
                wlr_content::ContentError::Cancelled {
                    asset: "scene.json".into(),
                }
                .into(),
                true,
            ),
            (
                VideoError::Unreadable("moov atom not found".into()).into(),
                false,
            ),
            (VideoError::Unsupported("codec").into(), false),
        ] {
            let outer = Err::<(), _>(error).context("scene video").unwrap_err();
            assert_eq!(interrupted(&outer), expected, "{outer:#}");
            assert_eq!(Cleanup::of_preparation(&outer).interrupted, expected);
        }
    }
}
