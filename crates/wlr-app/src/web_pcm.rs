use anyhow::{Result, bail};
use std::time::{Duration, Instant};
use wlr_audio::reopen::ReopenBackoff;
use wlr_audio::{Playback, PlaybackOptions, PlaybackRecoveryReason, PlaybackState, SubmitStatus};
use wlr_web::{CefInstance, OwnedPcm};

pub(crate) const UPDATE_INTERVAL: Duration = Duration::from_millis(8);
const MAX_PACKET_BYTES: usize = wlr_web::PCM_CHUNK_FRAMES * 2 * size_of::<f32>();
// Same80ms raw-work ceiling as the previous8 maximum-size packets, not a FIFO.
const MAX_WORK_BYTES: usize = 8 * MAX_PACKET_BYTES;
const MAX_OPERATIONS: usize = 64;

#[derive(Default)]
struct DrainStats {
    chunks: usize,
    frames: usize,
    bytes: usize,
}
fn drain_available(
    held: &mut Option<(OwnedPcm, Instant)>,
    mut poll: impl FnMut() -> Result<Option<OwnedPcm>>,
    mut submit: impl FnMut(&OwnedPcm, Instant, bool) -> Result<bool>,
) -> Result<DrainStats> {
    let mut stats = DrainStats::default();
    for _ in 0..MAX_OPERATIONS {
        // Reserve the maximum contract packet before polling; never exceed80ms work.
        if stats.bytes + MAX_PACKET_BYTES > MAX_WORK_BYTES {
            break;
        }
        let (packet, since, observed) = match held.take() {
            Some((packet, since)) => (packet, since, true),
            None => match poll()? {
                Some(packet) => {
                    stats.chunks += 1;
                    stats.frames += packet.samples.len() / 2;
                    (packet, Instant::now(), false)
                }
                None => break,
            },
        };
        anyhow::ensure!(
            packet.samples.len() * size_of::<f32>() <= MAX_PACKET_BYTES,
            "browser PCM exceeds packet contract"
        );
        validate_layout(&packet)?;
        stats.bytes += packet.samples.len() * size_of::<f32>();
        if !submit(&packet, since, observed)? {
            *held = Some((packet, since));
            break;
        }
    }
    Ok(stats)
}
fn prefill_reason(
    accepted_frames: u64,
    last_accepted: Option<Instant>,
    now: Instant,
) -> Option<&'static str> {
    if accepted_frames >= 4800 {
        Some("100ms accepted PCM")
    } else if accepted_frames > 0
        && last_accepted
            .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_millis(100))
    {
        Some("100ms idle since last accepted PCM")
    } else {
        None
    }
}

/// One browser stream generation, one native stream and at most one held packet.
pub struct WebPcmPlayback {
    options: PlaybackOptions,
    native_group: Option<String>,
    takeover: bool,
    timestamp_origin: Duration,
    generation: Option<u64>,
    playback: Option<Playback>,
    continuity: Continuity,
    held: Option<(OwnedPcm, Instant)>,
    terminal: bool,
    started: bool,
    last_accepted: Option<Instant>,
    accepted_frames: u64,
    trace: bool,
    trace_remaining: u8,
    trace_epoch: Instant,
    previous_update: Option<Instant>,
    retiring: bool,
    browser_retiring: bool,
    desktop_paused: bool,
    retry_at: Option<Instant>,
    /// The shared reopen policy (decision `audio/one-reopen-policy`).
    backoff: ReopenBackoff,
    /// The stream now retiring was lost to an underrun.
    underrun: bool,
    cleanup_fault: Option<std::sync::Arc<str>>,
    #[cfg(test)]
    discarded: u64,
}
#[derive(Default)]
struct Continuity {
    sequence: Option<u64>,
    frames: u64,
}
fn validate_layout(packet: &OwnedPcm) -> Result<()> {
    if packet.samples.is_empty()
        || packet.samples.len() > 960
        || !packet.samples.len().is_multiple_of(2)
        || packet
            .samples
            .iter()
            .any(|value| !value.is_finite() || value.abs() > 1.)
    {
        bail!("invalid browser PCM packet");
    }
    Ok(())
}
impl Continuity {
    fn observe(&mut self, packet: &OwnedPcm) -> Result<()> {
        self.observe_at(packet, Duration::ZERO)
    }
    fn observe_at(&mut self, packet: &OwnedPcm, origin: Duration) -> Result<()> {
        validate_layout(packet)?;
        let expected = Duration::from_secs_f64(self.frames as f64 / 48_000.);
        if self
            .sequence
            .is_some_and(|last| last.checked_add(1) != Some(packet.sequence))
            || packet.timestamp.saturating_sub(origin).abs_diff(expected)
                > Duration::from_secs_f64(1. / 48_000.)
        {
            bail!("browser PCM sequence/PTS gap");
        }
        self.sequence = Some(packet.sequence);
        self.frames += (packet.samples.len() / 2) as u64;
        Ok(())
    }
}
impl WebPcmPlayback {
    pub fn new(options: PlaybackOptions) -> Self {
        Self {
            options,
            native_group: None,
            takeover: false,
            timestamp_origin: Duration::ZERO,
            generation: None,
            playback: None,
            continuity: Continuity::default(),
            held: None,
            terminal: false,
            started: false,
            last_accepted: None,
            accepted_frames: 0,
            trace: std::env::var_os("WLR_WEB_PCM_TRACE").is_some(),
            trace_remaining: 40,
            trace_epoch: Instant::now(),
            previous_update: None,
            retiring: false,
            browser_retiring: false,
            desktop_paused: false,
            retry_at: None,
            backoff: ReopenBackoff::default(),
            underrun: false,
            cleanup_fault: None,
            #[cfg(test)]
            discarded: 0,
        }
    }
    fn retire(&mut self, reason: &str) -> Result<()> {
        self.retire_lost(reason, false)
    }
    /// Retires the stream; `underrun` when it was lost to an underrun.
    fn retire_lost(&mut self, reason: &str, underrun: bool) -> Result<()> {
        self.underrun = underrun;
        if !self.terminal {
            eprintln!("web audio Unavailable: {reason}; retiring before fresh live PCM recovery");
        }
        self.terminal = true;
        self.held = None;
        self.retiring = true;
        self.retry_at = None;
        self.advance_retirement(Instant::now())
    }
    fn advance_retirement(&mut self, now: Instant) -> Result<()> {
        if let Some(fault) = &self.cleanup_fault {
            bail!("web PCM cleanup: {fault}");
        }
        if !self.retiring {
            return Ok(());
        }
        let retired = match &mut self.playback {
            Some(playback) => match playback.poll_retire() {
                Ok(report) => report.is_some(),
                Err(error) => {
                    self.cleanup_fault = Some(error.to_string().into());
                    return Err(error.into());
                }
            },
            None => true,
        };
        if retired {
            self.playback = None;
            self.retiring = false;
            self.retry_at = Some(now + self.backoff.delay(self.underrun));
            self.backoff.attempt();
            self.underrun = false;
        }
        Ok(())
    }
    fn resume_current_packets(&mut self, now: Instant) {
        if !self.desktop_paused
            && !self.browser_retiring
            && !self.retiring
            && self.retry_at.is_some_and(|at| now >= at)
        {
            self.retry_at = None;
            self.terminal = false;
            self.takeover = true;
            self.started = false;
            self.last_accepted = None;
            self.accepted_frames = 0;
        }
    }
    fn start(&mut self, reason: &str) {
        let playback = self.playback.as_ref().expect("start has a native stream");
        if self.trace && self.trace_remaining > 0 {
            let snapshot = playback.snapshot();
            eprintln!(
                "web-pcm-trace START elapsed_ms={} reason={reason} accepted={} validated={} native={snapshot:?}",
                self.trace_epoch.elapsed().as_millis(),
                self.accepted_frames,
                self.continuity.frames
            );
        }
        playback.start();
        self.started = true;
    }
    pub fn update(&mut self, session: &mut CefInstance) -> Result<()> {
        self.update_inner(session, None)
    }
    pub fn update_grouped(
        &mut self,
        session: &mut CefInstance,
        group: &mut crate::audio::GroupClient,
    ) -> Result<()> {
        self.update_inner(session, Some(group))
    }
    fn update_inner(
        &mut self,
        session: &mut CefInstance,
        mut group: Option<&mut crate::audio::GroupClient>,
    ) -> Result<()> {
        let now = Instant::now();
        let gap = self
            .previous_update
            .replace(now)
            .map_or(Duration::ZERO, |previous| now.duration_since(previous));
        self.advance_retirement(now)?;
        if self.yields_group_lease()
            && let Some(group) = group.as_deref_mut()
        {
            group.yield_lease();
        }
        self.resume_current_packets(now);
        if gap > Duration::from_millis(500) && self.playback.is_some() && !self.retiring {
            self.retire("host dispatch gap exceeded500ms; stale queued tail discarded")?;
        }
        let mut playing = false;
        if let Some(playback) = &self.playback {
            let snapshot = playback.snapshot();
            if !self.retiring
                && (snapshot.state == PlaybackState::Failed
                    || snapshot.recovery_reason.is_some()
                    || snapshot.underruns > 0)
            {
                let underrun = snapshot.state != PlaybackState::Failed
                    && snapshot.error.is_none()
                    && matches!(
                        snapshot.recovery_reason,
                        None | Some(PlaybackRecoveryReason::Underrun)
                    );
                let reason = snapshot
                    .error
                    .as_deref()
                    .unwrap_or("native playback underflow");
                self.retire_lost(reason, underrun)?;
            } else {
                playing = !self.retiring
                    && snapshot.state == PlaybackState::Playing
                    && snapshot.played.is_some();
            }
        }
        self.backoff.observe_playing(playing, now);
        // Temporarily move the single held packet to keep source ownership disjoint
        // from mutable native playback state; no cloned packet or second queue.
        let mut held = self.held.take();
        let result = drain_available(
            &mut held,
            || Ok(session.poll_audio()?),
            |packet, since, observed| {
                if self.desktop_paused {
                    return Ok(true);
                }
                if let Some(group) = group.as_deref_mut() {
                    let Some(token) = group.poll(Instant::now())? else {
                        // Drain and discard live browser PCM while another client owns
                        // native audio. No paused browser queue or rewind on takeover.
                        self.generation =
                            Some(self.generation.map_or(packet.generation, |generation| {
                                generation.max(packet.generation)
                            }));
                        self.takeover = true;
                        return Ok(true);
                    };
                    if self.native_group.is_none() {
                        self.native_group = Some(token.to_owned());
                    }
                }
                self.submit_packet(packet, since, observed)
            },
        );
        self.held = held;
        let stats = result?;
        // Drain already-available data BEFORE deciding whether to uncork.
        if !self.started
            && !self.terminal
            && self.playback.is_some()
            && let Some(reason) =
                prefill_reason(self.accepted_frames, self.last_accepted, Instant::now())
        {
            self.start(reason);
        }
        let DrainStats {
            chunks,
            frames,
            bytes,
        } = stats;
        if self.trace && self.trace_remaining > 0 && self.generation.is_some() {
            self.trace_remaining -= 1;
            eprintln!(
                "web-pcm-trace update elapsed_ms={} gap_ms={:.3} chunks={chunks} frames={frames} work_bytes={bytes} generation={:?} sequence={:?} accepted={} validated={} held={} started={} terminal={} native={:?}",
                self.trace_epoch.elapsed().as_millis(),
                gap.as_secs_f64() * 1000.,
                self.generation,
                self.continuity.sequence,
                self.accepted_frames,
                self.continuity.frames,
                self.held.is_some(),
                self.started,
                self.terminal,
                self.playback.as_ref().map(Playback::snapshot)
            );
        }
        Ok(())
    }
    fn submit_packet(
        &mut self,
        packet: &OwnedPcm,
        held_since: Instant,
        observed: bool,
    ) -> Result<bool> {
        if self
            .generation
            .is_some_and(|generation| packet.generation < generation)
        {
            return Ok(true);
        }
        if self.generation != Some(packet.generation) {
            // Never overlap native streams when authored media restarts.
            if self.playback.is_some() {
                self.retire("the page started a new stream or the browser lost sound")?;
            }
            self.generation = Some(packet.generation);
            self.continuity = Continuity::default();
            self.timestamp_origin = Duration::ZERO;
            self.started = false;
            self.last_accepted = None;
            self.accepted_frames = 0;
        }
        if self.takeover {
            self.timestamp_origin = packet.timestamp;
            self.continuity = Continuity::default();
            self.takeover = false;
        }
        if self.terminal {
            #[cfg(test)]
            {
                self.discarded += 1;
            }
            return Ok(true);
        }
        if held_since.elapsed() > Duration::from_millis(250) {
            self.retire("PCM backpressure exceeded250ms; late backlog discarded")?;
            return Ok(true);
        }
        // A held packet was already validated, but not accepted into native PCM.
        if !observed
            && let Err(error) = if self.timestamp_origin.is_zero() {
                self.continuity.observe(packet)
            } else {
                self.continuity.observe_at(packet, self.timestamp_origin)
            }
        {
            self.retire(&error.to_string())?;
            return Ok(true);
        }
        if self.playback.is_none() {
            // The options carry the current mute into every fresh native stream.
            let native = match &self.native_group {
                Some(group) => Playback::new_grouped(self.options.clone(), group.to_owned()),
                None => Playback::new(self.options.clone()),
            };
            match native {
                Ok(playback) => {
                    self.playback = Some(playback);
                }
                Err(error) => {
                    self.retire(&error.to_string())?;
                    return Ok(true);
                }
            }
        }
        let playback = self.playback.as_ref().expect("created native playback");
        match playback.submit(
            &packet.samples,
            packet.timestamp.saturating_sub(self.timestamp_origin),
        ) {
            Ok(SubmitStatus::Full) => return Ok(false),
            Ok(SubmitStatus::Accepted) => {
                self.accepted_frames += (packet.samples.len() / 2) as u64;
                self.last_accepted = Some(Instant::now());
            }
            Err(error) => self.retire(&error.to_string())?,
        }
        Ok(true)
    }
    /// Actual native retirement drops queued PCM before a new browser count.
    /// Once retired, the group lease goes to whoever plays the wallpaper on a
    /// visible output (`yields_group_lease`); bounded provider draining continues.
    pub(crate) fn set_desktop_paused(&mut self, paused: bool) -> Result<()> {
        if self.desktop_paused == paused {
            return Ok(());
        }
        self.desktop_paused = paused;
        if paused {
            self.held = None;
            self.terminal = true;
            self.retiring = true;
            self.retry_at = None;
            self.advance_retirement(Instant::now())?;
        }
        Ok(())
    }
    /// The wallpaper's volume changed live (gain in 0..=1): the open native
    /// stream and every later one play at it. A gain the open stream refuses
    /// is reported once; the next stream opens at it.
    pub(super) fn set_volume(&mut self, gain: f32) -> Result<()> {
        if self.options.volume != gain {
            self.options.volume = gain;
            if let Some(playback) = &self.playback {
                playback.set_volume(gain)?;
            }
        }
        Ok(())
    }
    /// Desktop mute or the wallpaper's mute: the stream stays open and silent.
    /// Paused with its native stream retired: the page's sound may go to
    /// another output of the wallpaper while it is paused (decision
    /// `audio/manager-sound-handover`).
    fn yields_group_lease(&self) -> bool {
        self.desktop_paused && !self.retiring && self.playback.is_none()
    }
    pub(super) fn set_desktop_muted(&mut self, muted: bool) {
        if self.options.muted != muted {
            self.options.muted = muted;
            if let Some(playback) = &self.playback {
                playback.set_muted(muted);
            }
        }
    }
    pub fn retire_browser(&mut self) -> Result<bool> {
        if !self.browser_retiring {
            self.browser_retiring = true;
            self.retire("retiring old browser PCM before CEF replacement")?;
        }
        self.advance_retirement(Instant::now())?;
        Ok(!self.retiring && self.playback.is_none())
    }
    pub fn reset_browser_epoch(&mut self) {
        self.generation = None;
        self.continuity = Continuity::default();
        self.held = None;
        self.terminal = false;
        self.browser_retiring = false;
        self.retry_at = None;
        self.started = false;
        self.last_accepted = None;
        self.accepted_frames = 0;
        self.timestamp_origin = Duration::ZERO;
        self.takeover = false;
    }
    pub fn stop(&mut self) -> Result<()> {
        self.held = None;
        let cleanup = self
            .playback
            .as_mut()
            .map_or(Ok(()), |playback| finish_retirement(playback.retire()));
        if let Err(error) = cleanup {
            self.cleanup_fault
                .get_or_insert_with(|| error.to_string().into());
        } else {
            self.playback = None;
        }
        if let Some(fault) = &self.cleanup_fault {
            bail!("web PCM cleanup: {fault}");
        }
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn native_snapshot(&self) -> Option<wlr_audio::PlaybackSnapshot> {
        self.playback.as_ref().map(Playback::snapshot)
    }
    #[cfg(test)]
    pub(crate) fn status(&self) -> (Option<u64>, bool, u64) {
        (self.generation, self.terminal, self.discarded)
    }
}

fn finish_retirement(
    result: std::result::Result<wlr_audio::PlaybackRetirement, wlr_audio::AudioError>,
) -> Result<()> {
    let report = result?;
    if let Some(fault) = report.operational_fault {
        eprintln!("web audio Unavailable (retired): {fault}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_mute_keeps_pcm_queued_and_carries_to_the_next_browser() {
        let mut pcm = WebPcmPlayback::new(PlaybackOptions::default());
        pcm.held = Some((packet(10, 480), Instant::now()));
        pcm.started = true;
        pcm.set_desktop_muted(true);
        assert!(pcm.held.is_some() && pcm.started && !pcm.desktop_paused);
        pcm.reset_browser_epoch();
        assert!(pcm.options.muted);
        pcm.set_desktop_muted(false);
        assert!(!pcm.options.muted);
    }

    #[test]
    fn a_paused_page_yields_its_group_lease_once_its_stream_retired() {
        let mut pcm = WebPcmPlayback::new(PlaybackOptions::default());
        assert!(!pcm.yields_group_lease());
        pcm.set_desktop_paused(true).unwrap();
        assert!(pcm.yields_group_lease());
        pcm.set_desktop_paused(false).unwrap();
        assert!(!pcm.yields_group_lease());
    }

    #[test]
    fn live_volume_keeps_pcm_queued_and_carries_to_the_next_stream() {
        let mut pcm = WebPcmPlayback::new(PlaybackOptions {
            volume: 0.4,
            ..PlaybackOptions::default()
        });
        pcm.held = Some((packet(10, 480), Instant::now()));
        pcm.started = true;
        pcm.set_volume(0.7).unwrap();
        assert!(pcm.held.is_some() && pcm.started);
        pcm.reset_browser_epoch();
        assert_eq!(pcm.options.volume, 0.7);
    }

    #[test]
    fn desktop_policy_browser_pcm_retires_and_drops_held_tail_before_fresh_origin() {
        let mut pcm = WebPcmPlayback::new(PlaybackOptions::default());
        let now = Instant::now();
        pcm.native_group = Some("owned-group".into());
        pcm.held = Some((packet(10, 480), now));
        pcm.started = true;
        pcm.accepted_frames = 480;
        pcm.set_desktop_paused(true).unwrap();
        assert!(pcm.held.is_none() && pcm.terminal && !pcm.retiring);
        assert_eq!(
            pcm.native_group.as_deref(),
            Some("owned-group"),
            "keep lease identity while native stream is retired"
        );
        // No native worker is opened: actual missing-owner retirement completed.
        // With a real owner advance_retirement requires its poll_retire report.
        pcm.resume_current_packets(now + Duration::from_secs(3));
        assert!(
            pcm.terminal && !pcm.takeover,
            "pending/paused browser cannot acquire a new clock origin"
        );
        pcm.set_desktop_paused(false).unwrap();
        pcm.resume_current_packets(now + Duration::from_secs(3));
        assert!(!pcm.terminal && pcm.takeover && !pcm.started && pcm.accepted_frames == 0);
        pcm.cleanup_fault = Some("actual unknown cleanup".into());
        assert!(
            pcm.set_desktop_paused(true).is_err(),
            "pause cannot hide an actual cleanup blocker"
        );
    }
    #[test]
    fn recovery_waits_for_retirement_and_backoff_then_rebases_only_current_pcm() {
        let mut pcm = WebPcmPlayback::new(PlaybackOptions::default());
        let now = Instant::now();
        pcm.terminal = true;
        pcm.retiring = true;
        pcm.held = Some((packet(10, 480), now));
        // No native worker here: this exercises the production completed-retirement
        // and timer transition without opening any server connection.
        pcm.advance_retirement(now).unwrap();
        assert!(!pcm.retiring && pcm.terminal);
        assert_eq!(pcm.retry_at, Some(now + wlr_audio::reopen::FIRST_DELAY));
        pcm.resume_current_packets(now + Duration::from_millis(249));
        assert!(pcm.terminal);
        pcm.resume_current_packets(now + Duration::from_millis(250));
        assert!(!pcm.terminal && pcm.takeover && !pcm.started);
        assert_eq!(pcm.accepted_frames, 0);
        for _ in 0..10 {
            pcm.retiring = true;
            pcm.advance_retirement(now).unwrap();
        }
        assert_eq!(
            pcm.backoff.delay(false),
            wlr_audio::reopen::MAX_DELAY,
            "consecutive reopens without a healthy second back off up to the cap"
        );
        let mut continuity = Continuity::default();
        let mut current = packet(900, 480);
        current.timestamp = Duration::from_secs(37);
        continuity.observe_at(&current, current.timestamp).unwrap();
        current.sequence += 1;
        current.timestamp += Duration::from_millis(10);
        continuity
            .observe_at(&current, Duration::from_secs(37))
            .unwrap();
        assert_eq!(continuity.frames, 960);
    }
    #[test]
    fn web_pcm_reopens_by_the_shared_policy_and_at_once_after_a_first_underrun() {
        let mut pcm = WebPcmPlayback::new(PlaybackOptions::default());
        let now = Instant::now();
        let mut lose = |underrun| {
            pcm.retiring = true;
            pcm.underrun = underrun;
            pcm.advance_retirement(now).unwrap();
            pcm.retry_at.unwrap() - now
        };
        assert_eq!(
            lose(true),
            Duration::ZERO,
            "the first underrun reopens at once"
        );
        assert_eq!(lose(true), wlr_audio::reopen::delay(1));
        assert_eq!(lose(false), wlr_audio::reopen::delay(2));
        assert_eq!(lose(false), wlr_audio::reopen::MAX_DELAY);
    }
    #[test]
    fn healthy_playing_for_one_second_resets_reopen_backoff_to_initial() {
        let mut pcm = WebPcmPlayback::new(PlaybackOptions::default());
        let now = Instant::now();
        for _ in 0..6 {
            pcm.retiring = true;
            pcm.advance_retirement(now).unwrap();
        }
        assert_eq!(pcm.backoff.delay(false), wlr_audio::reopen::MAX_DELAY);
        // Interrupted health does not count toward the reset window.
        pcm.backoff.observe_playing(true, now);
        pcm.backoff
            .observe_playing(false, now + Duration::from_millis(900));
        pcm.backoff
            .observe_playing(true, now + Duration::from_millis(1000));
        pcm.backoff
            .observe_playing(true, now + Duration::from_millis(1999));
        assert_eq!(pcm.backoff.delay(false), wlr_audio::reopen::MAX_DELAY);
        pcm.backoff
            .observe_playing(true, now + Duration::from_millis(2000));
        pcm.retiring = true;
        pcm.advance_retirement(now).unwrap();
        assert_eq!(
            pcm.retry_at,
            Some(now + wlr_audio::reopen::FIRST_DELAY),
            "next recovery after a healthy second waits the initial delay again"
        );
    }
    #[test]
    fn malformed_pcm_is_fatal_even_when_consumer_would_discard() {
        let mut invalid = packet(0, 480);
        invalid.samples[0] = f32::NAN;
        let mut called = false;
        let mut invalid = Some(invalid);
        let result = drain_available(
            &mut None,
            || Ok(invalid.take()),
            |_, _, _| {
                called = true;
                Ok(true)
            },
        );
        assert!(result.is_err() && !called);
    }
    fn packet(sequence: u64, frames: usize) -> OwnedPcm {
        OwnedPcm {
            samples: vec![0.; frames * 2],
            timestamp: Duration::ZERO,
            sequence,
            generation: 1,
        }
    }
    #[test]
    fn production_drain_consumes_three_available_callbacks_through_none_in_one_update() {
        let mut packets = std::collections::VecDeque::new();
        for callback in 0..3 {
            for (chunk, frames) in [480, 480, 64].into_iter().enumerate() {
                packets.push_back(packet(callback * 3 + chunk as u64, frames));
            }
        }
        let mut polled_none = false;
        let mut accepted = Vec::new();
        let mut held = None;
        let stats = drain_available(
            &mut held,
            || {
                let next = packets.pop_front();
                polled_none |= next.is_none();
                Ok(next)
            },
            |packet, _, observed| {
                assert!(!observed);
                accepted.push(packet.sequence);
                Ok(true)
            },
        )
        .unwrap();
        assert!(polled_none && packets.is_empty() && held.is_none());
        assert_eq!(accepted, (0..9).collect::<Vec<_>>());
        assert_eq!((stats.chunks, stats.frames, stats.bytes), (9, 3072, 24576));
    }
    #[test]
    fn production_drain_bounds_byte_work_and_tiny_packet_operations() {
        let mut held = None;
        let stats =
            drain_available(&mut held, || Ok(Some(packet(1, 480))), |_, _, _| Ok(true)).unwrap();
        assert_eq!(stats.bytes, MAX_WORK_BYTES);
        assert_eq!(stats.chunks, 8);
        let stats =
            drain_available(&mut held, || Ok(Some(packet(1, 1))), |_, _, _| Ok(true)).unwrap();
        assert_eq!(stats.chunks, MAX_OPERATIONS);
        assert_eq!(stats.bytes, MAX_OPERATIONS * 8);
    }
    #[test]
    fn full_holds_one_validated_packet_but_never_counts_as_accepted_prefill() {
        let now = Instant::now();
        let mut held = None;
        let mut continuity = Continuity::default();
        let mut accepted = 0;
        drain_available(
            &mut held,
            || Ok(Some(packet(1, 480))),
            |packet, _, observed| {
                assert!(!observed);
                continuity.observe(packet)?;
                Ok(false)
            },
        )
        .unwrap();
        assert_eq!(continuity.frames, 480);
        assert_eq!(
            prefill_reason(accepted, None, now + Duration::from_secs(1)),
            None
        );
        drain_available(
            &mut held,
            || Ok(None),
            |packet, _, observed| {
                assert!(observed);
                accepted += (packet.samples.len() / 2) as u64;
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(accepted, 480);
        assert!(held.is_none());
        assert_eq!(
            prefill_reason(accepted, Some(now), now + Duration::from_millis(99)),
            None
        );
        assert_eq!(
            prefill_reason(accepted, Some(now), now + Duration::from_millis(100)),
            Some("100ms idle since last accepted PCM")
        );
    }
    #[test]
    fn ongoing_acceptance_resets_short_stream_idle_and_full_prefill_starts_after_drain() {
        let now = Instant::now();
        for step in 1..5 {
            let last = now + Duration::from_millis(step * 21);
            assert_eq!(
                prefill_reason(step * 1024, Some(last), last + Duration::from_millis(20)),
                None
            );
        }
        assert_eq!(
            prefill_reason(4800, Some(now), now),
            Some("100ms accepted PCM")
        );
        // Recent data arriving in this update replaces an old idle timestamp.
        assert_eq!(
            prefill_reason(1024, Some(now), now + Duration::from_millis(100)),
            Some("100ms idle since last accepted PCM")
        );
        assert_eq!(
            prefill_reason(
                2048,
                Some(now + Duration::from_millis(100)),
                now + Duration::from_millis(100)
            ),
            None
        );
    }
    #[test]
    fn typed_retirement_keeps_operational_fault_separate_from_real_cleanup_failure() {
        finish_retirement(Ok(wlr_audio::PlaybackRetirement {
            operational_fault: Some("stream killed".into()),
        }))
        .unwrap();
        let error = finish_retirement(Err(wlr_audio::AudioError::Timeout(
            "joining owned playback",
        )))
        .unwrap_err();
        assert!(error.to_string().contains("joining owned playback"));
        assert!(error.downcast_ref::<wlr_audio::AudioError>().is_some());
        assert!(
            finish_retirement(Err(wlr_audio::AudioError::Backend(
                "native disconnect failed".to_owned()
            )))
            .is_err(),
            "a cleanup Err is never ignored based on its error variant"
        );
    }
    #[test]
    fn browser_pcm_continuity_rejects_missing_start_gap_and_invalid_samples() {
        let packet = |sequence, millis| OwnedPcm {
            samples: vec![0.; 960],
            timestamp: Duration::from_millis(millis),
            sequence,
            generation: 9,
        };
        let mut continuity = Continuity::default();
        assert!(continuity.observe(&packet(1, 10)).is_err());
        continuity.observe(&packet(7, 0)).unwrap();
        continuity.observe(&packet(8, 10)).unwrap();
        assert!(continuity.observe(&packet(10, 20)).is_err());
        assert!(continuity.observe(&packet(9, 30)).is_err());
        let mut invalid = packet(9, 20);
        invalid.samples[0] = f32::NAN;
        assert!(continuity.observe(&invalid).is_err());
    }
}
