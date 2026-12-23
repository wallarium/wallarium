//! A recovery that relaunched its browser, for callers' recovery tests: the
//! relaunched instance is served by a stand-in helper instead of CEF.

use std::os::unix::net::UnixStream;

use super::*;
use crate::cef_ipc::{InstanceControl, Route};

/// The helper's end of a relaunched fixture instance. The stand-in helper
/// (`cat`) relays every control the host writes to it here; the status and
/// frame channels stay open, so the instance sees a live helper. Stopping the
/// instance closes its control channel, and the stand-in exits cleanly.
#[derive(Debug)]
pub struct CefHelperFixture {
    controls: UnixStream,
    received: Vec<u8>,
    _status: UnixStream,
    _frames: File,
    _scope: ScopeDirectory,
}

/// The plain directory standing in for the relaunched instance's contained
/// browser scope, removed with the helper's end.
#[derive(Debug)]
struct ScopeDirectory(PathBuf);

impl ScopeDirectory {
    /// A directory holding the group `GROUP` with the interface files of a
    /// scope of one view, nothing in use and no resource events.
    fn create(epoch: u64) -> Result<Self, WebError> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let directory = Self(std::env::temp_dir().join(format!(
            "wlr-web-relaunched-scope-{}-{epoch}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )));
        let group = directory.0.join(Self::GROUP);
        std::fs::create_dir_all(&group)?;
        let one = sandbox::ScopeProfile::SoftwareComposited.limits(ViewCount::ONE);
        for (name, value) in [
            ("memory.max", format!("{}\n", one.memory_max)),
            ("pids.max", format!("{}\n", one.pids_max)),
            ("memory.current", "0\n".to_owned()),
            ("pids.current", "0\n".to_owned()),
            ("memory.events", "oom 0\noom_kill 0\n".to_owned()),
            ("pids.events", "max 0\n".to_owned()),
        ] {
            std::fs::write(group.join(name), value)?;
        }
        Ok(directory)
    }

    const GROUP: &str = "g";

    /// The contained scope over this directory, as an instance owns it.
    fn scope(&self) -> Result<sandbox::OwnedScope, WebError> {
        let group = self.0.join(Self::GROUP);
        Ok(sandbox::OwnedScope::Contained(
            crate::cef_contained::Scope::fixture(
                File::open(&self.0)?,
                Self::GROUP,
                (
                    File::open(group.join("memory.events"))?,
                    File::open(group.join("pids.events"))?,
                ),
            ),
        ))
    }
}

impl Drop for ScopeDirectory {
    fn drop(&mut self) {
        // A test directory; a leftover is harmless and has nobody to report to.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl CefHelperFixture {
    /// Ends the stand-in helper of `instance` the way a crashed browser
    /// ends: killed, with its channels closed. The instance then fails with a
    /// recovery cause once it notices.
    ///
    /// # Errors
    /// An instance without a running helper, or a failed kill.
    pub fn crash(self, instance: &mut CefInstance) -> Result<(), WebError> {
        instance
            .instance
            .child
            .as_mut()
            .ok_or(WebError::Stopped)?
            .kill()?;
        drop(self);
        Ok(())
    }

    /// The next viewport the host requested, `(view, viewport, generation)`,
    /// read by the helper's own decoder; earlier controls are skipped whole.
    ///
    /// # Errors
    /// A malformed control, or none requested within `timeout`.
    pub fn next_viewport(
        &mut self,
        timeout: Duration,
    ) -> Result<(crate::CefViewId, CefViewport, u64), WebError> {
        self.next(timeout, |route, control| {
            let Route::View(view, cef_ipc::ViewControl::Viewport) = route else {
                return Ok(None);
            };
            let (viewport, generation) = cef_ipc::viewport_request(control)?
                .ok_or(WebError::Limit("partial fixture viewport control"))?;
            Ok(Some((view, viewport, generation)))
        })
    }

    /// The next paint rate the host requested, as [`Self::next_viewport`].
    ///
    /// # Errors
    /// A malformed control, or none requested within `timeout`.
    pub fn next_paint_rate(&mut self, timeout: Duration) -> Result<u32, WebError> {
        self.next(timeout, |route, control| match route {
            Route::Instance(InstanceControl::FrameRate) => cef_ipc::requested_frame_rate(control),
            _ => Ok(None),
        })
    }

    /// What `pick` reads from the first control it wants; the others are
    /// skipped whole.
    fn next<T>(
        &mut self,
        timeout: Duration,
        pick: impl Fn(Route, &[u8]) -> Result<Option<T>, WebError>,
    ) -> Result<T, WebError> {
        let deadline = Instant::now() + timeout;
        loop {
            while let Some((route, bytes)) = next_control(&self.received)? {
                let picked = pick(route, &self.received)?;
                self.received.drain(..bytes);
                if let Some(picked) = picked {
                    return Ok(picked);
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(WebError::Limit(
                    "fixture helper did not receive the awaited control",
                ));
            }
            self.controls.set_read_timeout(Some(remaining))?;
            let mut chunk = [0; 4096];
            match self.controls.read(&mut chunk) {
                Ok(0) => return Err(WebError::Stopped),
                Ok(read) => self.received.extend_from_slice(&chunk[..read]),
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// The addressee and length of the whole control at the head of `control`;
/// `None` until all of it has arrived.
fn next_control(control: &[u8]) -> Result<Option<(Route, usize)>, WebError> {
    let Some(route) = cef_ipc::route(control)? else {
        return Ok(None);
    };
    let bytes = match route {
        Route::Instance(
            InstanceControl::Heartbeat | InstanceControl::Stop | InstanceControl::RestartGpu,
        ) => Some(cef_ipc::INSTANCE_CONTROL_BYTES),
        Route::Instance(InstanceControl::Spectrum) => Some(crate::audio::SPECTRUM_CONTROL_BYTES),
        Route::Instance(InstanceControl::CreateView) => Some(cef_ipc::CREATE_VIEW_BYTES),
        Route::Instance(InstanceControl::CloseView) => Some(cef_ipc::CLOSE_VIEW_BYTES),
        Route::Instance(InstanceControl::SoundView) => Some(cef_ipc::SOUND_VIEW_BYTES),
        Route::Instance(InstanceControl::FrameRate) => Some(cef_ipc::FRAME_RATE_BYTES),
        Route::View(_, kind) => cef_ipc::view_message_bytes(control, kind)?,
    };
    Ok(bytes
        .filter(|bytes| control.len() >= *bytes)
        .map(|bytes| (route, bytes)))
}

impl CefInstance {
    /// An instance relaunched at `epoch` with its first view at `viewport`,
    /// already past its first paint and heartbeat, served by a stand-in helper
    /// in a contained scope over a plain directory, so views can be created.
    fn relaunched_fixture(
        id: crate::CefInstanceId,
        epoch: u64,
        viewport: CefViewport,
    ) -> Result<(Self, CefHelperFixture), WebError> {
        let mut owner = Self::inert();
        owner.views = Views::launched(View::opened(
            crate::CefViewId::FIRST,
            (id, epoch),
            viewport,
            None,
            None,
            &crate::CefMediaSnapshot::default(),
        )?);
        let instance = &mut owner.instance;
        instance.id = id;
        instance.epoch = epoch;
        instance.pcm_generation = epoch << 32;
        instance.terminal = None;
        instance.cleanup_failure = None;
        let scope = ScopeDirectory::create(epoch)?;
        // `inert` budgets a software-composited scope of one view, as written.
        instance.owned_scope = Some(scope.scope()?);

        let (input, helper_input) = UnixStream::pair()?;
        input.set_nonblocking(true)?;
        let (status, output) = UnixStream::pair()?;
        output.set_nonblocking(true)?;
        let (relay, controls) = UnixStream::pair()?;
        let (frames, helper_frames) = crate::cef_frames::pair()?;
        let child = Command::new("/usr/bin/cat")
            .env_clear()
            .stdin(Stdio::from(OwnedFd::from(helper_input)))
            .stdout(Stdio::from(OwnedFd::from(relay)))
            .stderr(Stdio::null())
            .spawn()?;
        instance.supervisor.bind(child.id());
        instance.child = Some(child);
        instance.input = Some(File::from(OwnedFd::from(input)));
        instance.output = File::from(OwnedFd::from(output));
        instance.frames = Some(crate::cef_frames::FrameChannel::new(frames));
        let now = Instant::now();
        instance.started = now;
        instance.heartbeat = Some(now);
        instance.heartbeat_sent = now;
        Ok((
            owner,
            CefHelperFixture {
                controls,
                received: Vec::new(),
                _status: status,
                _frames: helper_frames,
                _scope: scope,
            },
        ))
    }
}

impl CefRecovery {
    /// A recovery of `owner` whose relaunch succeeded, in the form the
    /// [`CefRecovery::recreate`] worker leaves it: `owner` is retired by the
    /// worker's own retirement, and `poll` returns `Ready` with the instance of
    /// the next epoch, its first view at `owner`'s first viewport. Its helper's
    /// end is returned.
    ///
    /// # Errors
    /// An owner without a recovery cause, an exhausted epoch, a failed
    /// retirement (the owner is left in place) or a failed stand-in launch.
    pub fn relaunched_fixture(
        owner: &mut Option<CefInstance>,
    ) -> Result<(Self, CefHelperFixture), WebError> {
        let session = owner.as_ref().ok_or(WebError::Stopped)?;
        if session.recovery_reason().is_none() {
            return Err(WebError::Limit(
                "fixture relaunches only a recoverable owner",
            ));
        }
        let id = session.instance.id;
        let epoch = next_epoch(session.instance.epoch, true)?;
        let viewport = session.views.first().viewport;
        let mut work = RecoveryWork {
            retired: RetirementDiagnostics::default(),
            owner: owner.take(),
            recipe: None,
            viewport,
            epoch,
            recreate: false,
        };
        let (status, _) = work.run(&std::sync::atomic::AtomicBool::new(false));
        if !matches!(status, RecoveryStatus::Stopped) {
            *owner = work.owner.take();
            return Err(WebError::Limit("fixture owner retirement failed"));
        }
        let (relaunched, helper) = CefInstance::relaunched_fixture(id, epoch, viewport)?;
        work.owner = Some(relaunched);
        work.recreate = true;
        let mut retired = RetirementDiagnostics::default();
        work.retired.transfer_to(&mut retired);
        Ok((
            Self {
                retired,
                worker: None,
                result: Some(RecoveryResult {
                    work,
                    status: RecoveryStatus::Ready,
                    failure: None,
                }),
                cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                failure: None,
            },
            helper,
        ))
    }
}
