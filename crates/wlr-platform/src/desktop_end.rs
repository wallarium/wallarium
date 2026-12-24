//! How a desktop ended, told by its display server (decision
//! `manager/desktop-guard`). The end of the service says nothing: it leaves
//! with status 0 after a logout and after a crash of the compositor alike.

use std::process::ExitStatus;

use rustix::process::Signal;

/// What became of the desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopEnd {
    /// It lives, or ended because it was asked to.
    Whole,
    /// Its display server crashed.
    Crashed,
    /// Nothing says which of the two.
    Unknown,
}

impl DesktopEnd {
    /// The answer of a display server that has ended with `status`.
    #[must_use]
    pub fn of(status: ExitStatus) -> Self {
        use std::os::unix::process::ExitStatusExt;
        match (status.code(), status.signal()) {
            (Some(0), _) => Self::Whole,
            // A panic of a program in Rust, such as niri.
            (Some(101), _) => Self::Crashed,
            // KWin ends with the number of the signal that asked it to.
            (Some(code), _) if code == Signal::TERM.as_raw() => Self::Whole,
            // A shell reports a program that a signal has ended so.
            (Some(code), _) => code.checked_sub(128).map_or(Self::Unknown, by_signal),
            (None, Some(signal)) => by_signal(signal),
            (None, None) => Self::Unknown,
        }
    }
}

fn by_signal(signal: i32) -> DesktopEnd {
    match Signal::from_named_raw(signal) {
        Some(Signal::TERM | Signal::INT | Signal::HUP) => DesktopEnd::Whole,
        Some(
            Signal::SEGV | Signal::ABORT | Signal::BUS | Signal::ILL | Signal::FPE | Signal::TRAP,
        ) => DesktopEnd::Crashed,
        // SIGKILL: the kernel out of memory, or a login manager out of patience.
        _ => DesktopEnd::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    fn exited(code: i32) -> DesktopEnd {
        DesktopEnd::of(ExitStatus::from_raw(code << 8))
    }

    fn killed(signal: Signal) -> DesktopEnd {
        DesktopEnd::of(ExitStatus::from_raw(signal.as_raw()))
    }

    #[test]
    fn a_server_that_was_asked_to_end_left_the_desktop_whole() {
        for end in [
            exited(0),
            exited(Signal::TERM.as_raw()),
            exited(128 + Signal::TERM.as_raw()),
            exited(128 + Signal::HUP.as_raw()),
            killed(Signal::TERM),
            killed(Signal::INT),
            killed(Signal::HUP),
        ] {
            assert_eq!(end, DesktopEnd::Whole);
        }
    }

    #[test]
    fn a_crash_is_told_by_its_signal_with_or_without_a_core() {
        for signal in [
            Signal::SEGV,
            Signal::ABORT,
            Signal::BUS,
            Signal::ILL,
            Signal::FPE,
            Signal::TRAP,
        ] {
            assert_eq!(killed(signal), DesktopEnd::Crashed);
            let core = ExitStatus::from_raw(signal.as_raw() | 0x80);
            assert_eq!(DesktopEnd::of(core), DesktopEnd::Crashed, "with a core");
            assert_eq!(
                exited(128 + signal.as_raw()),
                DesktopEnd::Crashed,
                "through a shell"
            );
        }
        assert_eq!(exited(101), DesktopEnd::Crashed, "a panic");
    }

    #[test]
    fn other_ends_say_nothing() {
        for end in [
            killed(Signal::KILL),
            exited(128 + Signal::KILL.as_raw()),
            exited(1),
            exited(2),
            exited(128),
            exited(255),
        ] {
            assert_eq!(end, DesktopEnd::Unknown);
        }
    }
}
