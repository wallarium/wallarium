//! Helpers for unit tests.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A private temporary directory removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-gui-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A status without outputs, to fill with `..empty_status()`.
pub fn empty_status() -> wlr_control::protocol::Status {
    wlr_control::protocol::Status {
        wallpapers: Vec::new(),
        revision: 1,
        durability_unknown: false,
        previous_owner_unconfirmed: false,
        last_error: None,
        desktop_policy: wlr_control::protocol::DesktopPolicyStatus {
            mode: wlr_control::protocol::DesktopMode::Off,
        },
        outputs: Vec::new(),
        settings: wlr_control::protocol::ManagerSettings::default(),
        config: None,
        installation: Default::default(),
        diagnostics: None,
    }
}

/// A shared display process whose automatic restart is in `state`.
pub fn restarting(
    state: wlr_control::protocol::RestartState,
) -> wlr_control::protocol::ProcessStatus {
    use wlr_control::protocol::{ProcessId, ProcessKind, ProcessRestart, ProcessStatus};
    ProcessStatus {
        kind: ProcessKind::Shared,
        id: ProcessId("p1".into()),
        peers: Vec::new(),
        reason: None,
        restart: Some(ProcessRestart {
            state,
            project: "/w".into(),
            failures: 1,
            limit: 5,
            window_failures: 1,
            window_limit: 10,
            retry_delay_ms: None,
            reason: None,
        }),
    }
}

/// The only assignment of a `set-assignment` (or `apply`) the window built;
/// panics on anything else.
pub fn single<E: std::fmt::Debug>(
    request: Result<wlr_control::protocol::Request, E>,
) -> Box<wlr_control::protocol::Assignment> {
    let request = request.expect("a request");
    match crate::assign::assignments_of(&request).as_slice() {
        [only] => Box::new((*only).clone()),
        other => panic!("one assignment expected, got {other:?} in {request:?}"),
    }
}

/// The assignment of `output` in a `set-assignment` the window built.
pub fn of(
    request: &wlr_control::protocol::Request,
    output: &str,
) -> wlr_control::protocol::Assignment {
    crate::assign::assignments_of(request)
        .into_iter()
        .find(|a| a.output == output)
        .cloned()
        .unwrap_or_else(|| panic!("no assignment of {output} in {request:?}"))
}
