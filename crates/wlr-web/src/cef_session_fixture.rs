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
}

impl CefHelperFixture {
    /// The next viewport the host requested, `(view, viewport, generation)`,
    /// read by the helper's own decoder; earlier controls are skipped whole.
    ///
    /// # Errors
    /// A malformed control, or none requested within `timeout`.
    pub fn next_viewport(
        &mut self,
        timeout: Duration,
    ) -> Result<(crate::CefViewId, CefViewport, u64), WebError> {
        let deadline = Instant::now() + timeout;
        loop {
            while let Some((route, bytes)) = next_control(&self.received)? {
                if let Route::View(view, cef_ipc::ViewControl::Viewport) = route {
                    let (viewport, generation) = cef_ipc::viewport_request(&self.received)?
                        .ok_or(WebError::Limit("partial fixture viewport control"))?;
                    self.received.drain(..bytes);
                    return Ok((view, viewport, generation));
                }
                self.received.drain(..bytes);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(WebError::Limit("fixture helper received no viewport"));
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
        Route::Instance(InstanceControl::Heartbeat | InstanceControl::Stop) => {
            Some(cef_ipc::INSTANCE_CONTROL_BYTES)
        }
        Route::Instance(InstanceControl::Spectrum) => Some(crate::audio::SPECTRUM_CONTROL_BYTES),
        Route::Instance(InstanceControl::CreateView) => Some(cef_ipc::CREATE_VIEW_BYTES),
        Route::Instance(InstanceControl::CloseView) => Some(cef_ipc::CLOSE_VIEW_BYTES),
        Route::Instance(InstanceControl::SoundView) => Some(cef_ipc::SOUND_VIEW_BYTES),
        Route::View(_, kind) => cef_ipc::view_message_bytes(control, kind)?,
    };
    Ok(bytes
        .filter(|bytes| control.len() >= *bytes)
        .map(|bytes| (route, bytes)))
}

impl CefInstance {
    /// An instance relaunched at `epoch` with its first view at `viewport`,
    /// already past its first paint and heartbeat, served by a stand-in helper.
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
