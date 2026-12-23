//! Parking of an independent display process (decision
//! `manager/output-change-parked-processes`, wire contract there): on `park`
//! the process holds its surface withdrawn, which pauses its content as any
//! source without a surface pauses, and lets its hosted sound go; `parked`
//! answers only after the platform confirmed the withdrawal. On `show` it
//! takes the new request's transaction, its desktop and sound, and brings
//! the surface back through the ordinary path: configuring, prepared, the
//! first present of the new request.
use super::{DescriptorFrame, DesktopPolicy, Ticket, Transaction, WorkerControl, audio_endpoint};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    os::fd::OwnedFd,
    sync::{Arc, Mutex, atomic::Ordering},
};

/// Where the process stands between requests; guarded by the worker's
/// `transition` lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessPhase {
    /// Serving its current transaction.
    Showing,
    /// `park` accepted: the surface is being withdrawn.
    Parking { nonce: u64 },
    /// Surface withdrawn, content paused, hosted sound released; only `show`
    /// or a stop moves it.
    Parked,
}

/// What kind of display the process runs: one of the three facts parking
/// is decided from (kind, who plays the sound, hardware decoding).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParkProfile {
    Scene,
    Video {
        output: wlr_video::VideoOutput,
        /// The process plays the Video's sound itself.
        own_sound: bool,
    },
    Web,
}

impl ParkProfile {
    /// Why this display cannot park now; `None` when it can.
    fn refusal(self) -> Option<&'static str> {
        match self {
            Self::Scene => None,
            Self::Video {
                own_sound: true, ..
            } => Some("video sound plays in the display process"),
            Self::Video { output, .. } if crate::video::may_decode_in_hardware(output) => {
                Some("a hardware video decoder stays awake while paused")
            }
            Self::Video { .. } => None,
            Self::Web => Some("a web page keeps working while paused"),
        }
    }
}

/// Bound once the independent display starts: its kind and its GPU budget,
/// whose scene share the parked report names.
pub(crate) struct ParkTerms {
    profile: ParkProfile,
    budget: Arc<Mutex<crate::shared_host::Budget>>,
}

/// What a show must agree with, fixed by the bootstrap: the launch nonce
/// (the hosted clock's identity), the pointer setting and the sound analysis
/// source the display was started with.
pub(crate) struct ShowTerms {
    token: String,
    pointer: bool,
    analysis: Option<String>,
}

impl ShowTerms {
    pub(crate) fn new(token: &str, pointer: bool, sound: &crate::config::WallpaperAudio) -> Self {
        Self {
            token: token.to_owned(),
            pointer,
            analysis: sound.analysis_source().map(str::to_owned),
        }
    }
}

impl WorkerControl {
    /// The request this process shows now: a show replaces it.
    pub(crate) fn request(&self) -> u64 {
        self.0.transaction().ticket.request
    }

    /// The hold the independent surface's platform loop obeys.
    pub(crate) fn surface_hold(&self) -> wlr_platform::SurfaceHold {
        self.0.hold.clone()
    }

    /// Binds the independent display's parking terms, once.
    pub(crate) fn set_park_terms(
        &self,
        profile: ParkProfile,
        budget: Arc<Mutex<crate::shared_host::Budget>>,
    ) -> Result<()> {
        self.0
            .park_terms
            .set(ParkTerms { profile, budget })
            .map_err(|_| anyhow::anyhow!("park terms already bound"))
    }

    /// Fixes what a later show must agree with, once, at the bootstrap.
    pub(crate) fn set_show_terms(&self, terms: ShowTerms) -> Result<()> {
        self.0
            .show_terms
            .set(terms)
            .map_err(|_| anyhow::anyhow!("show terms already set"))
    }

    /// Why the process cannot park; `None` when it can.
    fn park_refusal(&self) -> Option<&'static str> {
        if self
            .0
            .group
            .lock()
            .expect("group registration poisoned")
            .is_some()
        {
            return Some("a shared group root does not park");
        }
        match self.0.park_terms.get() {
            Some(terms) => terms.profile.refusal(),
            None => Some("the process shows no independent display yet"),
        }
    }

    /// `park` of the current request: answered at once when the process
    /// cannot park, else once the platform answers the hold
    /// ([`Self::poll_park`]).
    pub(super) fn park(&self, phase: &mut ProcessPhase, command: &Value) -> Result<()> {
        ensure!(
            command.as_object().is_some_and(|fields| fields.len() == 3),
            "invalid park command"
        );
        let request = command["request"]
            .as_u64()
            .context("park request missing")?;
        let nonce = command["nonce"].as_u64().context("park nonce missing")?;
        ensure!(
            *phase == ProcessPhase::Showing,
            "park of a process that is not showing"
        );
        ensure!(
            request == self.0.transaction().ticket.request,
            "park of another request"
        );
        if let Some(reason) = self.park_refusal() {
            return self.emit(json!({"event":"park-refused","nonce":nonce,"reason":reason}));
        }
        *phase = ProcessPhase::Parking { nonce };
        // Nobody waits for a picture of a wallpaper that leaves the screen.
        self.stills().abandon();
        // The receipt wakes the wire thread, which answers in `poll_park`.
        self.0.hold.hold(self.0.events.waker.task());
        Ok(())
    }

    /// Answers a pending `park` once the platform answered its hold:
    /// `parked` after the withdrawal and the release of the hosted sound,
    /// `park-refused` when the surface cannot be withdrawn (it stays shown).
    pub(super) fn poll_park(&self) -> Result<()> {
        let nonce = {
            let mut phase = self
                .0
                .transition
                .lock()
                .expect("worker transition lock poisoned");
            let ProcessPhase::Parking { nonce } = *phase else {
                return Ok(());
            };
            match self.0.hold.receipt() {
                None => return Ok(()),
                Some(wlr_platform::HoldReceipt::Unsupported) => {
                    self.0.hold.release();
                    *phase = ProcessPhase::Showing;
                    drop(phase);
                    return self.emit(json!({"event":"park-refused","nonce":nonce,
                        "reason":"the display cannot withdraw its surface"}));
                }
                Some(wlr_platform::HoldReceipt::Withdrawn) => {}
            }
            *phase = ProcessPhase::Parked;
            // The clock reader applies nothing more; it ends below.
            self.set_controller_audio(false);
            nonce
        };
        // Outside `transition`: the clock reader takes it while it ends.
        let sound = match self.release_hosted_sound() {
            Ok(true) => "released",
            Ok(false) => "none",
            Err(error) => {
                // A sound failure never stops the process (decision
                // `groups/sound-failure-keeps-picture`); the endpoint is closed either way.
                eprintln!("hosted sound clock failed while parking: {error:#}");
                "released"
            }
        };
        if self.0.stop.is_stopped() {
            // A stopping process retires instead; its receipt follows.
            return Ok(());
        }
        let gpu_bytes = self.0.park_terms.get().map_or(0, |terms| {
            terms
                .budget
                .lock()
                .expect("GPU reservation poisoned")
                .scene_bytes()
        });
        self.emit(json!({"event":"parked","nonce":nonce,
            "report":{"gpu_bytes":gpu_bytes,"sound":sound,
                "position_ns":u64::try_from(self.picture_time().as_nanos())?}}))
    }

    /// `show` of a parked process: the new request's transaction, desktop
    /// and sound (its clock endpoint came with the frame's first byte), then
    /// the surface comes back.
    pub(super) fn show(&self, command: &Value, descriptors: Vec<OwnedFd>) -> Result<()> {
        let mut phase = self
            .0
            .transition
            .lock()
            .expect("worker transition lock poisoned");
        ensure!(
            *phase == ProcessPhase::Parked,
            "show of a process that is not parked"
        );
        ensure!(
            command.as_object().is_some_and(|fields| fields.len() == 6),
            "invalid show frame"
        );
        let ticket = Ticket {
            request: command["request"]
                .as_u64()
                .context("show request missing")?,
            connection: command["connection"]
                .as_u64()
                .context("show connection missing")?,
        };
        ensure!(
            ticket.request != self.0.transaction().ticket.request,
            "show with the parked request"
        );
        let terms = self
            .0
            .show_terms
            .get()
            .context("show before the bootstrap")?;
        let desktop = &command["desktop"];
        ensure!(
            desktop.as_object().is_some_and(|fields| fields.len() == 1),
            "invalid show desktop"
        );
        let muted = desktop["muted"]
            .as_bool()
            .context("show desktop mute missing")?;
        ensure!(
            command["pointer"].as_bool() == Some(terms.pointer),
            "show with another pointer setting"
        );
        let sound = &command["sound"];
        ensure!(
            sound.as_object().is_some_and(|fields| fields.len() == 3),
            "invalid show sound"
        );
        let audio = crate::config::WallpaperAudio::parse(&sound["audio"])
            .context("show wallpaper sound")?;
        ensure!(
            audio.analysis_source() == terms.analysis.as_deref(),
            "show with another sound analysis"
        );
        let endpoint = audio_endpoint(DescriptorFrame::Show, sound, &terms.token, descriptors)?;

        // Nothing of the parked request carries over: its transaction, its
        // desktop policy, its visual state and its sound permission. The clock
        // goes before the request: a source that sees the new request never
        // reads the previous sound's position.
        *self
            .0
            .audio_clock
            .lock()
            .expect("hosted media clock poisoned") =
            crate::managed_audio::clock::MediaClock::default();
        *self
            .0
            .transaction
            .lock()
            .expect("worker transaction poisoned") = Arc::new(Transaction::new(ticket));
        self.0.allow_audio.store(false, Ordering::Release);
        *self.0.visual.lock().expect("visual control poisoned") =
            crate::manager_visual::State::default();
        *self
            .0
            .desktop_policy
            .lock()
            .expect("desktop policy poisoned") = DesktopPolicy::default();
        self.0.commit_policy.update(|state| {
            state.paused = false;
            state.cap = None;
            state.allowed = false;
            state.withdrawing = false;
        });
        self.0.desktop_mute.store(muted, Ordering::Release);
        self.init_wallpaper_sound(audio.volume, audio.mute);
        self.0.audio_detached.store(false, Ordering::Release);
        self.set_controller_audio(endpoint.is_some());
        if let Some(socket) = endpoint {
            let identity = crate::managed_audio::ipc::Identity::new(ticket.request, &terms.token)?;
            self.attach_hosted_sound(socket, identity)?;
        }
        *phase = ProcessPhase::Showing;
        // As a started process: it waits until the platform has the output.
        // Said before the surface can come back and report its geometry.
        self.report_waiting("retained assignment; native source retired")?;
        drop(phase);
        // The platform makes a new surface; its configure starts the new
        // request's first sequence.
        self.0.hold.release();
        Ok(())
    }
}

/// For the sim tests of the real presenter path (`shared_host`), which run
/// without the wire.
#[cfg(all(test, feature = "bench"))]
impl WorkerControl {
    /// Answers a pending `park` as the woken wire thread does.
    pub(crate) fn poll_park_for_test(&self) -> Result<()> {
        self.poll_park()
    }
    /// Runs a `show` frame as the wire thread would.
    pub(crate) fn show_for_test(&self, command: &Value, descriptors: Vec<OwnedFd>) -> Result<()> {
        self.show(command, descriptors)
    }
}

#[cfg(test)]
#[path = "../tests/manager/parking.rs"]
mod tests;
