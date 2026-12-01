//! Chooses how to raise the picker window after a forwarded launch.
//!
//! The panel supplies an xdg-activation token over SNI, the tray puts it in the
//! child picker's environment, and the child forwards it in
//! [`crate::instance::Launch`]. Raising always starts with native focus. On
//! Wayland, the picker sends a supplied token and also tries the compositor's
//! direct focus path when available. Sending a token does not guarantee the
//! compositor will honor it. If both paths are unavailable or fail, the picker
//! requests attention, which uses an activation token without an input serial.

use std::{ffi::OsString, process::Command};

/// Environment variable used to pass an xdg-activation token to a child process.
pub const TOKEN_ENV: &str = "XDG_ACTIVATION_TOKEN";

/// Maximum activation token size in bytes. Typical tokens are tens of bytes, so
/// 512 leaves room for compositor formats within the launch message limit.
pub const MAX_ACTIVATION_TOKEN_BYTES: usize = 512;

/// Reads a nonempty UTF-8 activation token from an environment value.
///
/// # Errors
///
/// Returns the token's byte length if it exceeds [`MAX_ACTIVATION_TOKEN_BYTES`].
pub fn token_from_env(value: Option<OsString>) -> Result<Option<String>, usize> {
    let token = value
        .and_then(|value| value.into_string().ok())
        .filter(|token| !token.is_empty());
    match token {
        Some(token) if token.len() > MAX_ACTIVATION_TOKEN_BYTES => Err(token.len()),
        token => Ok(token),
    }
}

/// Sets a fresh token for the child or removes any inherited token from its environment.
pub fn pass_token(command: &mut Command, token: Option<&str>) {
    match token {
        Some(token) => command.env(TOKEN_ENV, token),
        None => command.env_remove(TOKEN_ENV),
    };
}

/// A window that can be raised with native focus or compositor activation.
pub trait Raise {
    /// Restores the window from minimization and requests native focus.
    fn focus(&self);
    /// Returns whether the window needs Wayland activation.
    fn is_wayland(&self) -> bool;
    /// Sends a Wayland activation request using the invoker's token.
    ///
    /// # Errors
    /// Returns a diagnostic if the request could not be sent.
    fn activate(&self, token: &str) -> Result<(), String>;
    /// Requests direct focus from the compositor and returns the window ID or
    /// a diagnostic. Returns `None` when the compositor path is unavailable.
    fn focus_by_compositor(&self) -> Option<Result<u64, String>>;
    /// Requests attention using a token obtained from the compositor.
    fn activate_with_own_token(&self);
}

/// Restores and focuses the window, reporting each activation path to `log`.
pub fn raise(target: &impl Raise, token: Option<&str>, mut log: impl FnMut(&str)) {
    target.focus();
    if !target.is_wayland() {
        log("path=native");
        return;
    }

    let token_sent = match token.map(|token| target.activate(token)) {
        Some(Ok(())) => {
            log("path=token sent");
            true
        }
        Some(Err(error)) => {
            log_failure(&mut log, "token", error, token);
            false
        }
        None => {
            log("path=token absent");
            false
        }
    };
    // Sending the activation request does not tell us whether niri used it.
    match target.focus_by_compositor() {
        Some(Ok(id)) => {
            log(&format!("path=niri-ipc focused window {id}"));
            return;
        }
        Some(Err(error)) => log_failure(&mut log, "niri-ipc", error, token),
        None => log("path=niri-ipc unavailable"),
    }
    if !token_sent {
        target.activate_with_own_token();
        log("path=attention (no token sent, no compositor focus)");
    }
}

fn log_failure(log: &mut impl FnMut(&str), path: &str, error: String, token: Option<&str>) {
    let error = match token {
        Some(token) if !token.is_empty() => error.replace(token, "[redacted]"),
        _ => error,
    };
    let error = error.replace(['\r', '\n'], " ");
    log(&format!("path={path} failed: {error}"));
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, ffi::OsStr};

    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Focus,
        Activate(String),
        FocusByCompositor,
        ActivateWithOwnToken,
    }

    #[derive(Default)]
    struct Window {
        wayland: bool,
        token_error: Option<&'static str>,
        compositor: Option<Result<u64, &'static str>>,
        calls: RefCell<Vec<Call>>,
    }

    impl Window {
        fn wayland(compositor: Option<Result<u64, &'static str>>) -> Self {
            Self {
                wayland: true,
                compositor,
                ..Self::default()
            }
        }
    }

    impl Raise for Window {
        fn focus(&self) {
            self.calls.borrow_mut().push(Call::Focus);
        }

        fn is_wayland(&self) -> bool {
            self.wayland
        }

        fn activate(&self, token: &str) -> Result<(), String> {
            self.calls.borrow_mut().push(Call::Activate(token.into()));
            self.token_error.map_or(Ok(()), |error| Err(error.into()))
        }

        fn focus_by_compositor(&self) -> Option<Result<u64, String>> {
            self.calls.borrow_mut().push(Call::FocusByCompositor);
            self.compositor.map(|result| result.map_err(str::to_owned))
        }

        fn activate_with_own_token(&self) {
            self.calls.borrow_mut().push(Call::ActivateWithOwnToken);
        }
    }

    fn check_raise(window: Window, token: Option<&str>, calls: &[Call], logs: &[&str]) {
        let mut recorded = Vec::new();
        raise(&window, token, |line| recorded.push(line.to_owned()));
        assert_eq!(window.calls.into_inner().as_slice(), calls);
        assert_eq!(recorded.as_slice(), logs);
    }

    #[test]
    fn wayland_tries_niri_after_sending_the_token() {
        check_raise(
            Window::wayland(Some(Ok(24))),
            Some("panel-token"),
            &[
                Call::Focus,
                Call::Activate("panel-token".into()),
                Call::FocusByCompositor,
            ],
            &["path=token sent", "path=niri-ipc focused window 24"],
        );
    }

    #[test]
    fn wayland_skips_attention_after_sending_the_token_without_niri() {
        check_raise(
            Window::wayland(None),
            Some("panel-token"),
            &[
                Call::Focus,
                Call::Activate("panel-token".into()),
                Call::FocusByCompositor,
            ],
            &["path=token sent", "path=niri-ipc unavailable"],
        );
    }

    #[test]
    fn wayland_uses_niri_when_sending_the_token_fails() {
        let window = Window {
            token_error: Some("send failed\nfor panel-token"),
            ..Window::wayland(Some(Ok(24)))
        };
        check_raise(
            window,
            Some("panel-token"),
            &[
                Call::Focus,
                Call::Activate("panel-token".into()),
                Call::FocusByCompositor,
            ],
            &[
                "path=token failed: send failed for [redacted]",
                "path=niri-ipc focused window 24",
            ],
        );
    }

    #[test]
    fn wayland_uses_niri_without_a_token() {
        check_raise(
            Window::wayland(Some(Ok(24))),
            None,
            &[Call::Focus, Call::FocusByCompositor],
            &["path=token absent", "path=niri-ipc focused window 24"],
        );
    }

    #[test]
    fn wayland_requests_attention_when_no_token_and_niri_fails() {
        check_raise(
            Window::wayland(Some(Err("socket error"))),
            None,
            &[
                Call::Focus,
                Call::FocusByCompositor,
                Call::ActivateWithOwnToken,
            ],
            &[
                "path=token absent",
                "path=niri-ipc failed: socket error",
                "path=attention (no token sent, no compositor focus)",
            ],
        );
    }

    #[test]
    fn wayland_requests_attention_when_no_token_and_niri_is_unavailable() {
        check_raise(
            Window::wayland(None),
            None,
            &[
                Call::Focus,
                Call::FocusByCompositor,
                Call::ActivateWithOwnToken,
            ],
            &[
                "path=token absent",
                "path=niri-ipc unavailable",
                "path=attention (no token sent, no compositor focus)",
            ],
        );
    }

    #[test]
    fn native_focus_outside_wayland_ignores_the_token() {
        check_raise(
            Window::default(),
            Some("panel-token"),
            &[Call::Focus],
            &["path=native"],
        );
    }

    #[test]
    fn environment_token_must_be_present_and_nonempty() {
        assert_eq!(token_from_env(None), Ok(None));
        assert_eq!(token_from_env(Some("".into())), Ok(None));
        assert_eq!(token_from_env(Some("abc".into())), Ok(Some("abc".into())));
    }

    #[test]
    fn environment_token_length_is_limited_in_bytes() {
        let token = "é".repeat(MAX_ACTIVATION_TOKEN_BYTES / "é".len());
        assert_eq!(token.len(), MAX_ACTIVATION_TOKEN_BYTES);
        assert_eq!(
            token_from_env(Some(format!("{token}x").into())),
            Err(MAX_ACTIVATION_TOKEN_BYTES + 1)
        );
        assert_eq!(token_from_env(Some(token.as_str().into())), Ok(Some(token)));
    }

    #[cfg(unix)]
    #[test]
    fn environment_token_must_be_utf8() {
        use std::os::unix::ffi::OsStringExt;

        assert_eq!(
            token_from_env(Some(OsString::from_vec(vec![0xff]))),
            Ok(None)
        );
    }

    #[test]
    fn child_gets_a_fresh_token_or_an_explicit_removal() {
        let mut command = Command::new("wallarium-picker");
        let key = OsStr::new(TOKEN_ENV);
        let token = "panel-token";
        pass_token(&mut command, Some(token));
        assert_eq!(
            command.get_envs().find(|(name, _)| *name == key),
            Some((key, Some(OsStr::new(token))))
        );
        pass_token(&mut command, None);
        assert_eq!(
            command.get_envs().find(|(name, _)| *name == key),
            Some((key, None))
        );
    }
}
