use super::{PlayingStream, Snapshot};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const ATTACK: Duration = Duration::from_secs(1);
const RELEASE: Duration = Duration::from_secs(3);
const REPORTED_STREAM_LIMIT: usize = 8;
const NAME_LIMIT: usize = 64;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct StreamFacts {
    pub(super) index: u32,
    pub(super) client: Option<u32>,
    pub(super) corked: bool,
    pub(super) muted: bool,
    pub(super) audible_volume: bool,
    pub(super) engine_owned: bool,
    pub(super) pid: Option<u32>,
    pub(super) name: Option<String>,
    pub(super) media_role: Option<String>,
}

fn plays(facts: &StreamFacts, own_pid: u32) -> bool {
    !facts.engine_owned
        && facts.pid != Some(own_pid)
        && !facts.corked
        && !facts.muted
        && facts.audible_volume
        && facts.client.is_some()
        && facts.media_role.as_deref() != Some("event")
}

pub(super) fn bounded_text(text: &str) -> String {
    text.chars().take(NAME_LIMIT).collect()
}

pub(super) fn playing_streams(
    streams: &BTreeMap<u32, StreamFacts>,
    own_pid: u32,
) -> Vec<PlayingStream> {
    streams
        .values()
        .filter(|facts| plays(facts, own_pid))
        .take(REPORTED_STREAM_LIMIT)
        .map(|facts| PlayingStream {
            name: facts.name.clone(),
            pid: facts.pid,
        })
        .collect()
}

#[derive(Default)]
pub(super) struct Hysteresis {
    playing: Option<bool>,
    deadline: Option<Instant>,
}

impl Hysteresis {
    pub(super) fn observe(&mut self, raw: Option<bool>, now: Instant) -> Option<bool> {
        let Some(raw) = raw else {
            *self = Self::default();
            return None;
        };
        let playing = self.playing.get_or_insert(false);
        if *playing == raw {
            self.deadline = None;
        } else {
            let delay = if raw { ATTACK } else { RELEASE };
            let deadline = self.deadline.get_or_insert(now + delay);
            if now >= *deadline {
                *playing = raw;
                self.deadline = None;
            }
        }
        self.playing
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
}

impl Snapshot {
    pub(super) fn update(
        &mut self,
        playing: Option<bool>,
        watch: &'static str,
        streams: Vec<PlayingStream>,
    ) -> bool {
        if self.playing == playing && self.watch == watch && self.streams == streams {
            return false;
        }
        self.revision = self.revision.saturating_add(1);
        self.playing = playing;
        self.watch = watch;
        self.streams = streams;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN_PID: u32 = 42;

    fn active_stream() -> StreamFacts {
        StreamFacts {
            index: 1,
            client: Some(1),
            corked: false,
            muted: false,
            audible_volume: true,
            engine_owned: false,
            pid: Some(1),
            name: Some("Player".into()),
            media_role: Some("music".into()),
        }
    }

    #[test]
    fn active_foreign_client_plays_even_when_pid_is_missing() {
        let mut facts = active_stream();
        assert!(plays(&facts, OWN_PID));
        facts.pid = None;
        assert!(plays(&facts, OWN_PID));
    }

    #[test]
    fn corked_stream_does_not_play() {
        let mut facts = active_stream();
        facts.corked = true;
        assert!(!plays(&facts, OWN_PID));
    }

    #[test]
    fn muted_stream_does_not_play() {
        let mut facts = active_stream();
        facts.muted = true;
        assert!(!plays(&facts, OWN_PID));
    }

    #[test]
    fn zero_volume_does_not_play() {
        let mut facts = active_stream();
        facts.audible_volume = false;
        assert!(!plays(&facts, OWN_PID));
    }

    #[test]
    fn engine_owned_stream_does_not_play() {
        let mut facts = active_stream();
        facts.engine_owned = true;
        assert!(!plays(&facts, OWN_PID));
    }

    #[test]
    fn current_process_stream_does_not_play() {
        let mut facts = active_stream();
        facts.pid = Some(OWN_PID);
        assert!(!plays(&facts, OWN_PID));
    }

    #[test]
    fn stream_without_client_does_not_play() {
        let mut facts = active_stream();
        facts.client = None;
        assert!(!plays(&facts, OWN_PID));
    }

    #[test]
    fn event_role_does_not_play() {
        let mut facts = active_stream();
        facts.media_role = Some("event".into());
        assert!(!plays(&facts, OWN_PID));
    }

    #[test]
    fn attack_requires_one_continuous_second_and_exposes_deadline() {
        let at = Instant::now();
        let mut detector = Hysteresis::default();
        let just_short = at + Duration::from_millis(999);
        assert_eq!(detector.observe(Some(true), at), Some(false));
        assert_eq!(detector.deadline(), Some(at + Duration::from_secs(1)));
        assert_eq!(detector.observe(Some(true), just_short), Some(false));
        assert_eq!(detector.observe(Some(false), just_short), Some(false));
        assert_eq!(detector.deadline(), None);

        let restarted = at + Duration::from_secs(2);
        let deadline = restarted + Duration::from_secs(1);
        assert_eq!(detector.observe(Some(true), restarted), Some(false));
        assert_eq!(detector.deadline(), Some(deadline));
        assert_eq!(detector.observe(Some(true), deadline), Some(true));
        assert_eq!(detector.deadline(), None);
    }

    #[test]
    fn release_requires_three_continuous_seconds_and_exposes_deadline() {
        let at = Instant::now();
        let mut detector = Hysteresis::default();
        detector.observe(Some(true), at);
        let paused = at + Duration::from_secs(1);
        assert_eq!(detector.observe(Some(true), paused), Some(true));
        let short_pause = paused + Duration::from_millis(2999);
        assert_eq!(detector.observe(Some(false), paused), Some(true));
        assert_eq!(detector.deadline(), Some(paused + Duration::from_secs(3)));
        assert_eq!(detector.observe(Some(false), short_pause), Some(true));
        assert_eq!(detector.observe(Some(true), short_pause), Some(true));
        assert_eq!(detector.deadline(), None);

        let paused_again = paused + Duration::from_secs(5);
        let deadline = paused_again + Duration::from_secs(3);
        assert_eq!(detector.observe(Some(false), paused_again), Some(true));
        assert_eq!(detector.deadline(), Some(deadline));
        assert_eq!(detector.observe(Some(false), deadline), Some(false));
        assert_eq!(detector.deadline(), None);
    }

    #[test]
    fn unknown_clears_the_signal_and_pending_deadline() {
        let at = Instant::now();
        let mut detector = Hysteresis::default();
        detector.observe(Some(true), at);
        assert_eq!(detector.observe(Some(true), at + ATTACK), Some(true));
        let disconnected = at + Duration::from_secs(2);
        assert_eq!(detector.observe(Some(false), disconnected), Some(true));
        assert_eq!(detector.observe(None, disconnected), None);
        assert_eq!(detector.deadline(), None);
        let reconnected = disconnected + Duration::from_secs(5);
        assert_eq!(detector.observe(Some(true), reconnected), Some(false));
        assert_eq!(detector.deadline(), Some(reconnected + ATTACK));
    }

    #[test]
    fn reported_streams_skip_inactive_inputs_and_keep_first_eight_in_index_order() {
        let mut streams = BTreeMap::new();
        for index in (0..16).rev() {
            let mut facts = active_stream();
            facts.index = index;
            facts.pid = Some(100 + index);
            facts.corked = index == 0;
            streams.insert(facts.index, facts);
        }
        let reported = playing_streams(&streams, OWN_PID);
        let pids: Vec<_> = reported.iter().map(|stream| stream.pid).collect();
        assert_eq!(pids, (101..=108).map(Some).collect::<Vec<_>>());
        assert_eq!(playing_streams(&streams, OWN_PID), reported);
    }

    #[test]
    fn report_bounds_names_in_characters() {
        let prefix = "猫".repeat(64);
        assert_eq!(bounded_text(&format!("{prefix} Player")), prefix);
    }

    #[test]
    fn revision_moves_for_each_changed_field_and_stays_for_identical_updates() {
        let mut snapshot = Snapshot {
            revision: 0,
            playing: None,
            watch: "starting",
            streams: Vec::new(),
        };
        assert!(!snapshot.update(None, "starting", Vec::new()));
        assert!(snapshot.update(None, "disconnected", Vec::new()));
        assert_eq!(snapshot.revision, 1);
        assert!(snapshot.update(None, "connected", Vec::new()));
        assert_eq!(snapshot.revision, 2);
        assert!(snapshot.update(Some(false), "connected", Vec::new()));
        assert_eq!(snapshot.revision, 3);
        let raw = vec![PlayingStream {
            name: Some("Player".into()),
            pid: Some(1),
        }];
        assert!(snapshot.update(Some(false), "connected", raw.clone()));
        assert_eq!(snapshot.revision, 4);
        assert!(!snapshot.update(Some(false), "connected", raw));
        assert_eq!(snapshot.revision, 4);
    }
}
