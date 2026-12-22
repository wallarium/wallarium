use std::{
    collections::hash_map::DefaultHasher,
    fs::{File, TryLockError},
    hash::{Hash, Hasher},
    io::{Read, Seek, SeekFrom, Write},
    os::{
        fd::IntoRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use rustix::fs::{Mode, OFlags};

/// wlr-audio has a native backend (PulseAudio) only on Linux. Elsewhere a live
/// wallpaper runs silent and says so once at startup: playback degrades to
/// "backend unavailable", a requested capture fails (decision `platform/macos-scene-without-sound`).
pub(crate) fn report_backend(command: &str) {
    if !cfg!(target_os = "linux") && !matches!(command, "inspect" | "capture") {
        println!(
            "sound: no native audio backend on {}; the wallpaper runs without sound \
             playback or analysis",
            std::env::consts::OS
        );
    }
}

/// Whether native sound output exists on this OS. Without it the manager
/// hosts no controller audio: the worker renders on its own clock, and its
/// playback degrades as in a one-shot run (decision `platform/macos-manager`).
pub(crate) const fn native_output_available() -> bool {
    wlr_audio::AudioOutput::native_backend_available()
}

/// CLI policy only; devices, decoding and MONITOR verification belong to the backend.
#[derive(Debug, Default)]
pub struct AudioOptions {
    pub volume: u8,
    pub mute: bool,
    pub sink: Option<String>,
    pub source: Option<String>,
    pub group: Option<String>,
}
impl AudioOptions {
    pub fn set_volume(&mut self, value: &str) -> Result<()> {
        let volume = value
            .parse::<u8>()
            .context("audio volume must be an integer percent in 0..100")?;
        if volume > 100 {
            bail!("audio volume must be in 0..100 percent")
        }
        self.volume = volume;
        Ok(())
    }
    pub fn validate(&self) -> Result<()> {
        for (name, value) in [("sink", &self.sink), ("source", &self.source)] {
            if let Some(value) = value
                && (value.is_empty() || value.len() > 255 || value.chars().any(char::is_control))
            {
                bail!(
                    "audio {name} must be a nonempty name of at most 255 bytes without control characters"
                );
            }
        }
        if let Some(group) = &self.group
            && (group.is_empty()
                || group.len() > 64
                || !group
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
        {
            bail!(
                "audio group must contain 1..64 ASCII letters, digits, dots, underscores or hyphens"
            );
        }
        Ok(())
    }
    pub fn effective_volume(&self, command: &str) -> u8 {
        if command == "inspect" || command == "capture" || self.mute {
            0
        } else {
            self.volume
        }
    }
    pub fn analysis_source(&self, command: &str) -> Option<&str> {
        if command == "inspect" || command == "capture" {
            None
        } else {
            self.source.as_deref()
        }
    }
}

/// What a display process reports about sound analysis (decision `audio/analysis-enabled-by-default`).
/// `off` is not reported: the manager knows it from the assignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnalysisReport {
    /// The output monitor is captured and analysed.
    Active,
    /// A source was given, but nothing in the wallpaper reads the spectrum:
    /// no capture is opened.
    NotNeeded,
    /// The capture cannot read the monitor now; it keeps retrying and the
    /// picture runs on with silence.
    Unavailable {
        /// Stable cause for the status `code`.
        code: wlr_control::protocol::AnalysisUnavailableCode,
        /// English diagnostic.
        reason: String,
    },
}
impl AnalysisReport {
    /// The report of a capture failure: its step as the status code.
    pub fn unavailable(failure: &wlr_audio::MonitorFailure) -> Self {
        use wlr_audio::MonitorFailureKind as Kind;
        use wlr_control::protocol::AnalysisUnavailableCode as Code;
        Self::Unavailable {
            code: match failure.kind {
                Kind::NoDefaultSink => Code::NoDefaultSink,
                Kind::MonitorOpenFailed => Code::MonitorOpenFailed,
                Kind::BackendUnavailable => Code::BackendUnavailable,
            },
            reason: failure.reason.to_string(),
        }
    }
}

/// The analysis `source` that follows the default output's monitor.
pub const DEFAULT_MONITOR: &str = "default-monitor";

/// The capture target of an analysis `source`, the same for scenes and web
/// pages: [`DEFAULT_MONITOR`] follows the default output, any other name is a
/// monitor source.
pub fn monitor_target(source: &str) -> wlr_audio::MonitorTarget {
    if source == DEFAULT_MONITOR {
        wlr_audio::MonitorTarget::DefaultSinkMonitor
    } else {
        wlr_audio::MonitorTarget::MonitorSource(source.to_owned())
    }
}

/// The one failure policy of an analysis capture, scene and web alike: a
/// delivering capture (silence included) is active, an unavailable one
/// reports why, a connecting or paused one reports nothing; each new failure
/// is announced once, and the wallpaper runs on with a zero spectrum.
#[derive(Debug, Default)]
pub struct MonitorHealth {
    failure: Option<wlr_audio::MonitorFailure>,
}

/// What one look at a capture found under [`MonitorHealth`].
#[derive(Debug, PartialEq, Eq)]
pub struct MonitorReading {
    /// The status for the manager, if this state has one.
    pub report: Option<AnalysisReport>,
    /// A failure that differs from the previous one: warn about it once.
    pub new_failure: Option<wlr_audio::MonitorFailure>,
}

impl MonitorHealth {
    /// One look at a capture: its spectrum `state` and current `failure`.
    pub fn observe(
        &mut self,
        state: wlr_audio::SpectrumState,
        failure: Option<wlr_audio::MonitorFailure>,
    ) -> MonitorReading {
        use wlr_audio::SpectrumState;
        let new_failure = if failure == self.failure {
            None
        } else {
            self.failure.clone_from(&failure);
            failure
        };
        let report = match state {
            SpectrumState::Fresh | SpectrumState::Stale => Some(AnalysisReport::Active),
            SpectrumState::Unavailable => self.failure.as_ref().map(AnalysisReport::unavailable),
            SpectrumState::Stopped => None,
        };
        MonitorReading {
            report,
            new_failure,
        }
    }
}

/// Sends [`AnalysisReport`]s to the manager, each change once.
pub struct AnalysisReporter {
    control: Option<crate::manager::WorkerControl>,
    last: Option<AnalysisReport>,
}
impl AnalysisReporter {
    /// A reporter for a managed display process; standalone runs report nothing.
    pub fn new(control: Option<&crate::manager::WorkerControl>) -> Self {
        Self {
            control: control.cloned(),
            last: None,
        }
    }
    /// Sends `report` unless it equals the last one. A full control queue
    /// only delays the status; it never stops the wallpaper.
    pub fn report(&mut self, report: AnalysisReport) {
        if self.last.as_ref() == Some(&report) {
            return;
        }
        if let Some(control) = &self.control
            && let Err(error) = control.audio_analysis(&report)
        {
            eprintln!("sound analysis status not sent: {error:#}");
            return;
        }
        self.last = Some(report);
    }
}

/// Immutable factory policy. No descriptor or device exists until a presenter polls.
#[derive(Clone)]
pub struct GroupPolicy {
    project: std::path::PathBuf,
    group: Option<String>,
    token: String,
    runtime: std::path::PathBuf,
    playback_allowed: Option<Arc<AtomicBool>>,
}
impl GroupPolicy {
    pub fn new(project: &Path, group: Option<&str>) -> Result<Self> {
        let identity = group_identity(project, group)?;
        Ok(Self {
            project: project.canonicalize()?,
            // The per-user private directory of this OS: `XDG_RUNTIME_DIR`,
            // `TMPDIR` on macOS (the manager link's directory as well).
            runtime: std::env::var_os(wlr_control::discovery::RUNTIME_DIR_ENV)
                .filter(|value| !value.is_empty())
                .with_context(|| {
                    format!(
                        "audio ownership requires a private {}",
                        wlr_control::discovery::RUNTIME_DIR_ENV
                    )
                })?
                .into(),
            group: group.map(str::to_owned),
            token: format!("wlr-{}", lock_name(&identity).trim_end_matches(".lock")),
            playback_allowed: None,
        })
    }
    /// Managed candidates keep final audio settings while holding native playback.
    /// The owning transaction permits once, after old native retirement succeeds.
    pub fn held(mut self, allowed: Arc<AtomicBool>) -> Self {
        self.playback_allowed = Some(allowed);
        self
    }
    pub fn client(&self) -> GroupClient {
        GroupClient {
            policy: self.clone(),
            lease: None,
            attempted: None,
            reported: false,
            issued: false,
        }
    }
    /// Takes the group lease now, or reports that another participant owns it.
    ///
    /// A controller-hosted output must know before it commits a renderer to its
    /// clock: a client that only waits for ownership never reaches a media cut,
    /// so its renderer can neither confirm nor advance. The lease moves into the
    /// returned client and is released by [`GroupClient::finish`].
    pub fn acquire_owned(&self) -> Result<Option<GroupClient>> {
        let lease = PlaybackGroup::acquire_at(&self.runtime, &self.project, self.group.as_deref())?;
        Ok(lease.is_owner().then(|| GroupClient {
            policy: self.clone(),
            lease: Some(lease),
            attempted: Some(Instant::now()),
            reported: false,
            issued: false,
        }))
    }
}
/// One presenter owns the lease only across its native lifetime.
pub struct GroupClient {
    policy: GroupPolicy,
    lease: Option<PlaybackGroup>,
    attempted: Option<Instant>,
    reported: bool,
    /// The lease token was handed to a caller that may open native playback.
    issued: bool,
}
impl GroupClient {
    #[cfg(test)]
    pub(crate) fn cpu_held() -> Self {
        GroupPolicy {
            project: std::path::PathBuf::new(),
            group: None,
            token: "cpu-test-only".into(),
            runtime: std::path::PathBuf::new(),
            playback_allowed: Some(Arc::new(AtomicBool::new(false))),
        }
        .client()
    }
    pub fn poll(&mut self, now: Instant) -> Result<Option<&str>> {
        if self
            .policy
            .playback_allowed
            .as_ref()
            .is_some_and(|allowed| !allowed.load(Ordering::Acquire))
        {
            return Ok(None);
        }
        if self.lease.is_none()
            && self
                .attempted
                .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(1))
        {
            self.attempted = Some(now);
            let lease = PlaybackGroup::acquire_at(
                &self.policy.runtime,
                &self.policy.project,
                self.policy.group.as_deref(),
            )?;
            if lease.is_owner() {
                self.lease = Some(lease);
            } else if !self.reported {
                eprintln!(
                    "audio playback group already has an owner; this visual client is muted while waiting for ownership"
                );
                self.reported = true;
            }
        }
        let token = self.lease.as_ref().map(|_| self.policy.token.as_str());
        self.issued |= token.is_some();
        Ok(token)
    }
    /// The presenter's native stream is retired (a desktop pause): another
    /// participant of the group may take the lease and play the sound. This
    /// client asks again at its next poll and waits while someone else
    /// holds it, so a resume does not take the sound back.
    #[cfg(target_os = "linux")]
    pub fn yield_lease(&mut self) {
        if self.lease.take().is_some() {
            self.attempted = None;
            self.issued = false;
            self.reported = false;
        }
    }
    pub fn finish(&mut self, cleanup_failed: bool) {
        if let Some(lease) = self.lease.take()
            && cleanup_failed
        {
            // Caller propagates a fatal shutdown error; no factory/retry follows.
            lease.hold_until_process_exit_on_cleanup_failure();
        }
    }
}

impl Drop for GroupClient {
    fn drop(&mut self) {
        // Normal retirement calls finish(false) only after all native owners stop.
        // An unwinding/fatal path without that barrier must not release its lease
        // once it was issued to native playback. A lease never issued (taken by
        // acquire_owned, then setup failed) guards no native stream.
        self.finish(self.issued);
    }
}

/// Kernel lease retained until successful native retirement or fatal process exit.
#[derive(Debug)]
pub struct PlaybackGroup {
    _owner: Option<File>,
}
impl PlaybackGroup {
    pub fn is_owner(&self) -> bool {
        self._owner.is_some()
    }
    /// Quarantine the lease after a fatal cleanup failure.
    ///
    /// The caller must terminate the application without creating another presenter
    /// or retrying ownership. This fatal path can retain at most one descriptor per
    /// process. CLOEXEC remains set: process exit releases the kernel lease, while
    /// a still-live process cannot expose potentially live native audio to a successor.
    pub fn hold_until_process_exit_on_cleanup_failure(mut self) {
        if let Some(owner) = self._owner.take() {
            let _quarantined_descriptor = owner.into_raw_fd();
        }
    }
    fn acquire_at(runtime: &Path, project: &Path, group: Option<&str>) -> Result<Self> {
        if !runtime.is_absolute() {
            bail!("audio runtime directory must be an absolute path")
        }
        let identity = group_identity(project, group)?;
        // The process feature is used solely for the kernel effective UID. Environment
        // UID strings cannot establish ownership of the private runtime namespace.
        let uid = rustix::process::geteuid().as_raw();
        let runtime = File::from(rustix::fs::open(
            runtime,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        check_private(&runtime, uid, true)?;
        match rustix::fs::mkdirat(
            &runtime,
            "wallarium-audio",
            Mode::RUSR | Mode::WUSR | Mode::XUSR,
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        let directory = File::from(rustix::fs::openat(
            &runtime,
            "wallarium-audio",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        check_private(&directory, uid, true)?;
        let name = lock_name(&identity);
        let mut file = File::from(rustix::fs::openat(
            &directory,
            name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )?);
        check_private(&file, uid, false)?;
        match file.try_lock() {
            Ok(()) => {
                let previous = read_identity(&mut file)?;
                if !previous.is_empty() && previous != identity {
                    bail!("audio group identity hash collision; ownership file was not modified")
                }
                file.seek(SeekFrom::Start(0))?;
                file.write_all(&identity)?;
                file.set_len(identity.len() as u64)?;
                Ok(Self { _owner: Some(file) })
            }
            Err(TryLockError::Error(error)) => Err(error.into()),
            Err(TryLockError::WouldBlock) => {
                // A newly elected owner may not have finished writing its identity.
                // Bounded retry prevents misclassifying a partial header as a collision.
                let deadline = Instant::now() + Duration::from_millis(25);
                loop {
                    let previous = read_identity(&mut file)?;
                    if previous == identity {
                        return Ok(Self { _owner: None });
                    }
                    if !identity.starts_with(&previous) {
                        bail!("audio group identity hash collision")
                    }
                    if Instant::now() >= deadline {
                        bail!("audio group owner identity was not initialized within 25 ms")
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }
}

/// Resolves the project directory used as the default playback group identity.
pub(crate) fn canonical_project(project: &Path) -> Result<PathBuf> {
    let canonical = project
        .canonicalize()
        .context("canonical audio project identity")?;
    if !canonical.is_dir() {
        bail!("audio project identity must name a directory")
    }
    Ok(canonical)
}

fn group_identity(project: &Path, group: Option<&str>) -> Result<Vec<u8>> {
    let identity = if let Some(group) = group {
        AudioOptions {
            group: Some(group.to_owned()),
            ..Default::default()
        }
        .validate()?;
        [b"explicit\0".as_slice(), group.as_bytes()].concat()
    } else {
        let canonical = canonical_project(project)?;
        [b"project\0".as_slice(), canonical.as_os_str().as_bytes()].concat()
    };
    if identity.len() > 8192 {
        bail!("audio group identity exceeds 8192 bytes")
    }
    Ok(identity)
}
fn lock_name(identity: &[u8]) -> String {
    // Filename routing only: full identity is checked under/against the held lock.
    let mut hash = DefaultHasher::new();
    identity.hash(&mut hash);
    format!("{:016x}.lock", hash.finish())
}
fn check_private(file: &File, uid: u32, directory: bool) -> Result<()> {
    let info = file.metadata()?;
    if info.uid() != uid
        || info.mode() & 0o077 != 0
        || if directory {
            !info.is_dir()
        } else {
            !info.is_file() || info.nlink() != 1 || info.len() > 8192
        }
    {
        bail!(
            "audio group runtime entry must be private, user-owned and of the expected file type"
        );
    }
    Ok(())
}
fn read_identity(file: &mut File) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.take(8193).read_to_end(&mut bytes)?;
    if bytes.len() > 8192 {
        bail!("audio group identity file exceeds 8192 bytes")
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, symlink},
        process::{Command, Stdio},
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn analysis_sources_select_one_capture_target() {
        use wlr_audio::MonitorTarget;
        assert_eq!(
            monitor_target(DEFAULT_MONITOR),
            MonitorTarget::DefaultSinkMonitor
        );
        assert_eq!(
            monitor_target("speakers.monitor"),
            MonitorTarget::MonitorSource("speakers.monitor".into())
        );
    }

    #[test]
    fn a_monitor_failure_is_announced_once_and_reported_while_unavailable() {
        use wlr_audio::{MonitorFailure, MonitorFailureKind, SpectrumState};
        let failure = |kind, reason: &str| MonitorFailure {
            kind,
            reason: reason.into(),
        };
        let no_sink = failure(MonitorFailureKind::NoDefaultSink, "no default sink");
        let mut health = MonitorHealth::default();
        let connecting = health.observe(SpectrumState::Unavailable, None);
        assert_eq!(
            connecting,
            MonitorReading {
                report: None,
                new_failure: None
            }
        );
        let first = health.observe(SpectrumState::Unavailable, Some(no_sink.clone()));
        assert_eq!(first.new_failure.as_ref(), Some(&no_sink));
        assert_eq!(first.report, Some(AnalysisReport::unavailable(&no_sink)));
        let again = health.observe(SpectrumState::Unavailable, Some(no_sink.clone()));
        assert_eq!(
            again.new_failure, None,
            "the same failure is announced once"
        );
        assert_eq!(again.report, Some(AnalysisReport::unavailable(&no_sink)));
        let other = failure(MonitorFailureKind::MonitorOpenFailed, "monitor gone");
        let changed = health.observe(SpectrumState::Unavailable, Some(other.clone()));
        assert_eq!(changed.new_failure, Some(other.clone()));
        // A delivering capture is active even while the last failure is kept.
        for state in [SpectrumState::Fresh, SpectrumState::Stale] {
            let delivering = health.observe(state, Some(other.clone()));
            assert_eq!(delivering.report, Some(AnalysisReport::Active));
            assert_eq!(delivering.new_failure, None);
        }
        let paused = health.observe(SpectrumState::Stopped, None);
        assert_eq!(
            paused,
            MonitorReading {
                report: None,
                new_failure: None
            }
        );
        let back = health.observe(SpectrumState::Unavailable, Some(other.clone()));
        assert_eq!(
            back.new_failure,
            Some(other),
            "a failure after a clear is new"
        );
    }

    struct Fixture(std::path::PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "wlr-audio-lock-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&root)
                .unwrap();
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(root.join("runtime"))
                .unwrap();
            std::fs::create_dir(root.join("project")).unwrap();
            Self(root)
        }
        fn acquire(&self) -> PlaybackGroup {
            PlaybackGroup::acquire_at(&self.0.join("runtime"), &self.0.join("project"), None)
                .unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn options_are_bounded_and_silence_commands_never_enable_analysis() {
        let mut options = AudioOptions::default();
        for valid in ["0", "1", "25", "100"] {
            options.set_volume(valid).unwrap();
        }
        for bad in ["-1", "101", "256", "1.5", "NaN", ""] {
            assert!(options.set_volume(bad).is_err(), "{bad}");
        }
        options.source = Some("default-monitor".into());
        options.mute = true;
        assert_eq!(options.effective_volume("preview"), 0);
        assert_eq!(
            options.analysis_source("preview"),
            Some("default-monitor"),
            "mute does not disable explicit MONITOR analysis"
        );
        for command in ["inspect", "capture"] {
            assert_eq!(options.effective_volume(command), 0);
            assert_eq!(options.analysis_source(command), None);
        }
        for value in ["", "bad\nname", "x\0y"] {
            options.sink = Some(value.into());
            assert!(options.validate().is_err());
        }
        options.sink = None;
        options.group = Some("../escape".into());
        assert!(options.validate().is_err());
    }

    #[test]
    fn canonical_default_and_explicit_override_share_one_identity() {
        let fixture = Fixture::new();
        let project = fixture.0.join("project");
        symlink(&project, fixture.0.join("alias")).unwrap();
        assert_eq!(
            group_identity(&project, None).unwrap(),
            group_identity(&fixture.0.join("alias"), None).unwrap()
        );
        let owner = fixture.acquire();
        assert!(owner.is_owner());
        let alias =
            PlaybackGroup::acquire_at(&fixture.0.join("runtime"), &fixture.0.join("alias"), None)
                .unwrap();
        assert!(!alias.is_owner());
        drop(owner);
        // Concurrent subprocess tests can briefly inherit CLOEXEC descriptors
        // between fork and exec. Wait for that bounded handoff, not a new owner.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !fixture.acquire().is_owner() {
            assert!(
                Instant::now() < deadline,
                "released canonical lease stayed held"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        std::fs::create_dir(fixture.0.join("other-project")).unwrap();
        let owner =
            PlaybackGroup::acquire_at(&fixture.0.join("runtime"), &project, Some("playlist"))
                .unwrap();
        let duplicate = PlaybackGroup::acquire_at(
            &fixture.0.join("runtime"),
            &fixture.0.join("other-project"),
            Some("playlist"),
        )
        .unwrap();
        assert!(owner.is_owner());
        assert!(
            !duplicate.is_owner(),
            "explicit group overrides project identity"
        );
    }

    #[test]
    fn hostile_lock_entries_are_rejected_without_overwrite_or_wrong_owner() {
        let fixture = Fixture::new();
        let project = fixture.0.join("project");
        let runtime = fixture.0.join("runtime");
        drop(fixture.acquire());
        let path = runtime
            .join("wallarium-audio")
            .join(lock_name(&group_identity(&project, None).unwrap()));
        std::fs::write(&path, b"different full identity").unwrap();
        assert!(PlaybackGroup::acquire_at(&runtime, &project, None).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"different full identity");
        std::fs::remove_file(&path).unwrap();
        std::fs::write(fixture.0.join("target"), b"do not modify").unwrap();
        symlink(fixture.0.join("target"), &path).unwrap();
        assert!(PlaybackGroup::acquire_at(&runtime, &project, None).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(fixture.0.join("target"), &path).unwrap();
        assert!(PlaybackGroup::acquire_at(&runtime, &project, None).is_err());
        assert_eq!(
            std::fs::read(fixture.0.join("target")).unwrap(),
            b"do not modify"
        );
    }

    #[test]
    fn group_lock_child() {
        let Some(root) = std::env::var_os("WLR_AUDIO_LOCK_CHILD_ROOT") else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        let guard =
            PlaybackGroup::acquire_at(&root.join("runtime"), &root.join("project"), None).unwrap();
        let expected = std::env::var("WLR_AUDIO_LOCK_CHILD_OWNER").unwrap() == "1";
        assert_eq!(guard.is_owner(), expected, "real child lock election");
        if let Ok(mode) = std::env::var("WLR_AUDIO_LOCK_CHILD_QUARANTINE") {
            if mode == "monitor" {
                let mut client = GroupClient {
                    policy: GroupPolicy {
                        project: root.join("project"),
                        group: None,
                        token: "test".into(),
                        runtime: root.join("runtime"),
                        playback_allowed: None,
                    },
                    lease: Some(guard),
                    attempted: None,
                    reported: false,
                    issued: true,
                };
                let monitor: Result<()> = Err(anyhow::anyhow!("monitor cleanup failed"));
                let sound: Result<()> = Ok(());
                let combined = crate::web::finish(monitor, sound);
                client.finish(combined.is_err());
            } else {
                guard.hold_until_process_exit_on_cleanup_failure();
            }
        }
        if std::env::var_os("WLR_AUDIO_LOCK_CHILD_HOLD").is_some() {
            std::fs::write(root.join("child-ready"), b"ready").unwrap();
            let mut release = [0];
            std::io::stdin().read_exact(&mut release).unwrap();
        }
    }
    fn child(
        fixture: &Fixture,
        owner: bool,
        hold: bool,
        quarantine: Option<&str>,
    ) -> std::process::Child {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "audio::tests::group_lock_child", "--nocapture"])
            .env("WLR_AUDIO_LOCK_CHILD_ROOT", &fixture.0)
            .env("WLR_AUDIO_LOCK_CHILD_OWNER", if owner { "1" } else { "0" })
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        if hold {
            command.env("WLR_AUDIO_LOCK_CHILD_HOLD", "1");
        }
        if let Some(mode) = quarantine {
            command.env("WLR_AUDIO_LOCK_CHILD_QUARANTINE", mode);
        }
        command.spawn().unwrap()
    }
    #[test]
    fn real_process_lock_owner_lives_until_descriptor_drop_without_takeover() {
        let fixture = Fixture::new();
        let owner = fixture.acquire();
        assert!(
            child(&fixture, false, false, None)
                .wait()
                .unwrap()
                .success()
        );
        drop(owner);
        let mut process = child(&fixture, true, true, None);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fixture.0.join("child-ready").exists() {
            assert!(Instant::now() < deadline, "child ownership deadline");
            assert!(
                process.try_wait().unwrap().is_none(),
                "child exited before ownership confirmation"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let duplicate = fixture.acquire();
        assert!(!duplicate.is_owner());
        process.stdin.take().unwrap().write_all(b"x").unwrap();
        assert!(process.wait().unwrap().success());
        assert!(
            !duplicate.is_owner(),
            "a duplicate never automatically takes over after owner exits"
        );
        assert!(
            fixture.acquire().is_owner(),
            "only explicit new acquisition can become owner"
        );
    }
    #[test]
    fn fatal_cleanup_quarantines_lease_until_real_process_exit() {
        for mode in ["lease", "monitor"] {
            let fixture = Fixture::new();
            let mut process = child(&fixture, true, true, Some(mode));
            let check = (|| -> Result<()> {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !fixture.0.join("child-ready").exists() {
                    anyhow::ensure!(Instant::now() < deadline, "quarantine readiness deadline");
                    anyhow::ensure!(process.try_wait()?.is_none(), "child exited prematurely");
                    std::thread::sleep(Duration::from_millis(1));
                }
                anyhow::ensure!(
                    !fixture.acquire().is_owner(),
                    "fatal cleanup released lease"
                );
                process.stdin.take().unwrap().write_all(b"x")?;
                anyhow::ensure!(process.wait()?.success(), "child failed");
                anyhow::ensure!(fixture.acquire().is_owner(), "exit did not release lease");
                Ok(())
            })();
            if check.is_err() {
                let _ = process.kill();
                let _ = process.wait();
            }
            check.unwrap();
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn a_yielded_lease_goes_to_a_waiting_client_and_does_not_come_back() {
        let fixture = Fixture::new();
        let project = fixture.0.join("project");
        let identity = group_identity(&project, None).unwrap();
        let policy = GroupPolicy {
            project,
            group: None,
            token: lock_name(&identity),
            runtime: fixture.0.join("runtime"),
            playback_allowed: None,
        };
        let mut paused = policy.client();
        let mut visible = policy.client();
        let now = Instant::now();
        assert!(paused.poll(now).unwrap().is_some());
        assert!(visible.poll(now).unwrap().is_none());
        paused.yield_lease();
        // The waiting client takes it at its next retry (see the test below
        // for why an inherited descriptor may delay the first attempt).
        let mut retry = now;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            retry += Duration::from_secs(1);
            if visible.poll(retry).unwrap().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "yielded lease stayed held");
            std::thread::sleep(Duration::from_millis(1));
        }
        // The resumed client asks at once and waits: no transfer back.
        assert!(paused.poll(retry).unwrap().is_none());
        assert_eq!(paused.attempted, Some(retry));
        visible.finish(false);
        paused.finish(false);
    }

    #[test]
    fn presenter_group_retries_after_release_without_resetting_live_policy() {
        let fixture = Fixture::new();
        let project = fixture.0.join("project");
        let identity = group_identity(&project, None).unwrap();
        let policy = GroupPolicy {
            project,
            group: None,
            token: lock_name(&identity),
            runtime: fixture.0.join("runtime"),
            playback_allowed: None,
        };
        let mut primary = policy.client();
        let mut secondary = policy.client();
        let now = Instant::now();
        assert!(primary.poll(now).unwrap().is_some());
        assert!(secondary.poll(now).unwrap().is_none());
        primary.finish(false);
        assert!(
            secondary
                .poll(now + Duration::from_millis(999))
                .unwrap()
                .is_none()
        );
        let mut retry = now + Duration::from_secs(1);
        let first = secondary.poll(retry).unwrap().is_some();
        assert_eq!(secondary.attempted, Some(retry), "retry occurs at1s");
        // Other ordinary tests concurrently fork/exec media children. An inherited
        // CLOEXEC lease can remain live until exec, so release is an OS barrier,
        // not evidence that our first nonblocking election must already succeed.
        if !first {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                assert!(Instant::now() < deadline, "released lease stayed held");
                retry += Duration::from_secs(1);
                if secondary.poll(retry).unwrap().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        secondary.finish(false);
        assert!(fixture.acquire().is_owner());
    }

    /// Tells the test that a preparation ended.
    struct PreparationEnd(std::sync::mpsc::Sender<()>);
    impl std::task::Wake for PreparationEnd {
        fn wake(self: Arc<Self>) {
            let _ = self.0.send(());
        }
    }

    #[test]
    fn managed_scene_sound_prepares_cpu_before_ready_without_opening_held_native_route() {
        let fixture = Fixture::new();
        let project = fixture.0.join("project");
        let runtime = fixture.0.join("runtime");
        fs::write(
            project.join("project.json"),
            br#"{"type":"scene","file":"scene.json"}"#,
        )
        .unwrap();
        fs::write(project.join("scene.json"), br#"{"objects":[{"sound":["first-party-test.ogg"],"playbackmode":"loop","volume":1.0}]}"#).unwrap();
        fs::write(
            project.join("first-party-test.ogg"),
            include_bytes!("../../../fixtures/web/audio-codecs/tone.ogg"),
        )
        .unwrap();
        let sounds = wlr_content::load_scene_sounds(&project, None).unwrap();
        let policy = GroupPolicy {
            project,
            group: Some("cpu-prepare-barrier".into()),
            token: "cpu-prepare-barrier".into(),
            runtime: runtime.clone(),
            playback_allowed: None,
        }
        .held(Arc::new(AtomicBool::new(false)));
        let scene = wlr_content::Scene {
            draw_order: None,
            width: 1,
            height: 1,
            clear_color: [0.; 4],
            bloom: None,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
            images: vec![],
            particles: vec![],
            particle_atlases: Vec::new(),
            property_animations: Vec::new(),
            property_modules: vec![],
            sounds,
        };
        let mut sounds = crate::scene_audio::SceneSounds::new(
            &scene,
            wlr_audio::PlaybackOptions {
                sink: Some("invalid-native-sink-must-never-open".into()),
                volume: 1.,
                muted: false,
            },
            policy.client(),
            // Two FFmpeg processes start here. The test is not about how fast.
            wlr_video::PrepareCancel::within(Duration::from_secs(120)),
        )
        .unwrap()
        .unwrap();
        assert!(
            !sounds.prepared_for_activation(),
            "unjoined CPU preparation cannot retire old audio"
        );
        let (sender, ended) = std::sync::mpsc::channel();
        sounds.set_preparation_waker(&std::task::Waker::from(Arc::new(PreparationEnd(sender))));
        ended
            .recv_timeout(Duration::from_secs(150))
            .expect("the preparation ends within its budget");
        let result = sounds.update(Duration::ZERO);
        if !sounds.prepared_for_activation() {
            let cleanup = sounds.stop();
            sounds.finish_shutdown(cleanup.is_err());
            panic!("CPU preparation did not become ready: {result:?}; cleanup {cleanup:?}");
        }
        result.unwrap();
        // Further updates must retain CPU readiness with native permission closed.
        sounds.update(Duration::from_millis(100)).unwrap();
        assert!(sounds.prepared_for_activation());
        assert!(
            !runtime.join("wallarium-audio").exists(),
            "held candidate must not acquire a lease"
        );
        let cleanup = sounds.stop();
        sounds.finish_shutdown(cleanup.is_err());
        cleanup.unwrap();
        assert!(!sounds.prepared_for_activation());
    }

    #[test]
    fn managed_audio_hold_does_not_acquire_and_permission_opens_existing_route_once() {
        let fixture = Fixture::new();
        let project = fixture.0.join("project");
        let identity = group_identity(&project, None).unwrap();
        let policy = GroupPolicy {
            project,
            group: None,
            token: lock_name(&identity),
            runtime: fixture.0.join("runtime"),
            playback_allowed: None,
        };
        let permission = Arc::new(AtomicBool::new(false));
        let mut held = policy.clone().held(Arc::clone(&permission)).client();
        let now = Instant::now();
        assert!(held.poll(now).unwrap().is_none());
        assert!(
            held.attempted.is_none(),
            "held route does not enter lease election"
        );
        assert!(!fixture.0.join("runtime/wallarium-audio").exists());
        let mut legacy = policy.client();
        assert!(
            legacy.poll(now).unwrap().is_some(),
            "legacy default stays allowed"
        );
        permission.store(true, Ordering::Release);
        assert!(
            held.poll(now).unwrap().is_none(),
            "permission must not steal legacy lease"
        );
        legacy.finish(false);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut tick = now + Duration::from_secs(1);
        while held.poll(tick).unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "owned legacy lease did not release"
            );
            tick += Duration::from_secs(1);
            std::thread::sleep(Duration::from_millis(1));
        }
        let attempted = held.attempted;
        assert!(held.poll(tick + Duration::from_secs(10)).unwrap().is_some());
        assert_eq!(
            held.attempted, attempted,
            "allowed route does not acquire twice"
        );
        held.finish(false);
        let mut cancelled = policy.held(Arc::new(AtomicBool::new(false))).client();
        assert!(cancelled.poll(now).unwrap().is_none());
        cancelled.finish(false);
        assert!(
            cancelled.lease.is_none(),
            "cancelling held creates no playback owner"
        );
    }
}
