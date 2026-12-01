#![cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        reason = "only the Linux MPRIS observer feeds the player table"
    )
)]

use std::{
    borrow::Cow,
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
use crate::media_source::ThumbnailFile;

// Seven fields can each double in size when escaped in a worker command.
pub(crate) const MAX_TEXT_BYTES: usize = 256;
const TIMELINE_INTERVAL: Duration = Duration::from_secs(1);
const POSITION_POLL_TOLERANCE: f64 = 1.0;

/// Discriminants are the Wallpaper Engine constants. The wire uses lowercase strings.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[repr(u8)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Playback {
    #[default]
    Stopped = 0,
    Playing = 1,
    Paused = 2,
}

impl Playback {
    fn priority(self) -> u8 {
        match self {
            Self::Stopped => 0,
            Self::Paused => 1,
            Self::Playing => 2,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Properties {
    pub(crate) title: String,
    pub(crate) artist: String,
    pub(crate) sub_title: String,
    pub(crate) album_title: String,
    pub(crate) album_artist: String,
    pub(crate) genres: String,
    pub(crate) content_type: String,
}

impl Properties {
    fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("title", &self.title),
            ("artist", &self.artist),
            ("sub_title", &self.sub_title),
            ("album_title", &self.album_title),
            ("album_artist", &self.album_artist),
            ("genres", &self.genres),
            ("content_type", &self.content_type),
        ] {
            ensure!(
                value.len() <= MAX_TEXT_BYTES && !value.chars().any(char::is_control),
                "invalid media text in {name}"
            );
        }
        Ok(())
    }
}

pub(crate) fn sanitize(mut value: String) -> String {
    value.retain(|character| !character.is_control());
    let value = value.trim();
    value[..value.floor_char_boundary(MAX_TEXT_BYTES)].to_owned()
}

fn join_values(values: Vec<String>) -> String {
    let mut joined = String::new();
    for mut value in values {
        value.retain(|character| !character.is_control());
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push_str(", ");
        }
        joined.push_str(value);
        if joined.len() >= MAX_TEXT_BYTES {
            break;
        }
    }
    sanitize(joined)
}

/// Position and duration are in seconds. Rate is a multiplier.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Timeline {
    pub(crate) position: f64,
    pub(crate) duration: f64,
    pub(crate) rate: f64,
    // Identifies the last source change to the visible position across snapshots.
    pub(crate) position_revision: u64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Snapshot {
    pub(crate) playback: Playback,
    pub(crate) properties: Properties,
    pub(crate) timeline: Option<Timeline>,
}

/// The manager extrapolates the snapshot's position to the time it sends this update.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Update {
    pub(crate) revision: u64,
    pub(crate) snapshot: Snapshot,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(crate) thumbnail: Option<Thumbnail>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(crate) previous_thumbnail_id: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Thumbnail {
    pub(crate) id: u64,
    // Primary, secondary, tertiary, text, high contrast.
    pub(crate) colors: [[u8; 3]; 5],
}

impl Update {
    pub(crate) fn parse(json: &str) -> Result<Self> {
        let update: Self = serde_json::from_str(json)?;
        update.snapshot.properties.validate()?;
        ensure!(
            update.thumbnail.is_none_or(|thumbnail| thumbnail.id > 0),
            "invalid media thumbnail ID"
        );
        ensure!(
            update
                .previous_thumbnail_id
                .is_none_or(|id| id > 0 && thumbnail_id(&update) != Some(id)),
            "invalid previous media thumbnail ID"
        );
        if let Some(timeline) = update.snapshot.timeline {
            ensure!(
                timeline.position.is_finite()
                    && timeline.position >= 0.0
                    && timeline.duration.is_finite()
                    && timeline.duration >= 0.0
                    && valid_rate(timeline.rate),
                "invalid media timeline"
            );
        }
        Ok(update)
    }
}

fn valid_rate(rate: f64) -> bool {
    (-16.0..=16.0).contains(&rate)
}

#[derive(Debug, Default)]
pub(crate) struct Metadata {
    pub(crate) track_id: Option<String>,
    pub(crate) art_url: Option<String>,
    pub(crate) title: String,
    pub(crate) artists: Vec<String>,
    pub(crate) album: String,
    pub(crate) album_artists: Vec<String>,
    pub(crate) genres: Vec<String>,
    pub(crate) length: Option<Duration>,
}

#[derive(Debug, Default)]
pub(crate) struct PlayerValues {
    pub(crate) status: Option<Playback>,
    pub(crate) metadata: Option<Metadata>,
    pub(crate) position: Option<Duration>,
    pub(crate) rate: Option<f64>,
}

#[derive(Debug)]
pub(crate) struct Read {
    pub(crate) owner: String,
    generation: u64,
    sent_serial: u64,
    metadata_invalidation_serial: Option<u64>,
}

impl Read {
    pub(crate) fn record_metadata_invalidation(&mut self) {
        self.metadata_invalidation_serial = Some(self.sent_serial);
    }

    pub(crate) fn carry_metadata_invalidation(&mut self, previous: &Self) {
        self.metadata_invalidation_serial = self
            .metadata_invalidation_serial
            .max(previous.metadata_invalidation_serial);
    }
}

#[derive(Debug)]
pub(crate) struct PositionRead {
    pub(crate) owner: String,
    generation: u64,
    anchor_serial: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Appearance {
    Initial,
    Live,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Message {
    FullRead {
        sent_serial: u64,
        metadata_invalidation_serial: Option<u64>,
    },
    Signal,
}

impl Message {
    fn allows(self, last_update: u64) -> bool {
        match self {
            Self::FullRead { sent_serial, .. } => last_update <= sent_serial,
            Self::Signal => true,
        }
    }
}

#[derive(Debug)]
struct Anchor {
    position: f64,
    at: Instant,
    rate: f64,
}

impl Anchor {
    fn position(&self, now: Instant, playback: Playback, duration: Option<f64>) -> f64 {
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        let position = match playback {
            Playback::Playing => self.position + elapsed * self.rate,
            Playback::Paused | Playback::Stopped => self.position,
        };
        position.clamp(0.0, duration.unwrap_or(f64::MAX))
    }
}

#[derive(Debug)]
struct Player {
    names: BTreeSet<String>,
    generation: u64,
    activity: u64,
    new_activity: Option<u64>,
    playback: Playback,
    playback_serial: u64,
    rate_serial: u64,
    metadata_serial: u64,
    track_id: Option<String>,
    art_url: Option<String>,
    title: String,
    track_serial: Option<u64>,
    properties: Properties,
    duration: Option<f64>,
    anchor: Anchor,
    anchor_serial: u64,
    position_serial: u64,
}

impl Player {
    fn new(now: Instant) -> Self {
        Self {
            names: BTreeSet::new(),
            generation: 0,
            activity: 0,
            new_activity: None,
            playback: Playback::Stopped,
            playback_serial: 0,
            rate_serial: 0,
            metadata_serial: 0,
            track_id: None,
            art_url: None,
            title: String::new(),
            track_serial: None,
            properties: Properties::default(),
            duration: None,
            anchor: Anchor {
                position: 0.0,
                at: now,
                rate: 1.0,
            },
            anchor_serial: 0,
            position_serial: 0,
        }
    }

    fn apply_metadata(&mut self, metadata: Metadata) -> (bool, bool) {
        let track_id_changed = self.track_id != metadata.track_id;
        let title_changed = self.title != metadata.title;
        let track_replaced = match (&self.track_id, &metadata.track_id) {
            (Some(_), Some(_)) => track_id_changed,
            (None, None) => title_changed && !self.title.is_empty() && !metadata.title.is_empty(),
            _ => false,
        };
        self.track_id = metadata.track_id;
        if title_changed {
            // Keep the source title for track identity even if the visible title was truncated.
            self.title = metadata.title;
            self.properties.title = sanitize(self.title.clone());
        }
        self.art_url = metadata.art_url;
        self.properties.artist = join_values(metadata.artists);
        self.properties.album_title = sanitize(metadata.album);
        self.properties.album_artist = join_values(metadata.album_artists);
        self.properties.genres = join_values(metadata.genres);
        self.duration = metadata.length.map(|length| length.as_secs_f64());
        (track_id_changed || title_changed, track_replaced)
    }

    fn apply(&mut self, values: PlayerValues, now: Instant, serial: u64, message: Message) {
        let status = values
            .status
            .filter(|_| message.allows(self.playback_serial));
        let rate = values
            .rate
            .filter(|&rate| valid_rate(rate))
            .filter(|_| message.allows(self.rate_serial));
        if message == Message::Signal {
            if status.is_some() {
                self.playback_serial = serial;
            }
            if rate.is_some() {
                self.rate_serial = serial;
            }
        }
        let playback = status.unwrap_or(self.playback);
        let playback_changed = playback != self.playback;
        let rate = rate.unwrap_or(self.anchor.rate);
        let estimated_position = self.anchor.position(now, self.playback, self.duration);
        let duration = self.duration;
        let (track_changed, track_replaced) = values
            .metadata
            .filter(|_| message.allows(self.metadata_serial))
            .map(|metadata| {
                // Metadata signals replace the whole property, including absent keys.
                if message == Message::Signal {
                    self.metadata_serial = serial;
                }
                self.apply_metadata(metadata)
            })
            .unwrap_or_default();
        let duration_changed = duration != self.duration;
        if track_changed {
            self.track_serial = Some(serial);
        }
        self.playback = playback;
        // Signal order determines playback and track activity.
        if playback == Playback::Playing {
            let activity = match message {
                Message::Signal if playback_changed || track_changed => Some(serial),
                Message::FullRead {
                    metadata_invalidation_serial,
                    ..
                } if track_replaced => metadata_invalidation_serial,
                _ => None,
            };
            if let Some(activity) = activity {
                self.activity = self.activity.max(activity);
            }
        }
        let full_read = matches!(message, Message::FullRead { .. });
        if full_read
            && let Some(activity) = self.new_activity.take()
            && status == Some(Playback::Playing)
        {
            // Order appearances by acquisition, even when their reads complete out of order.
            self.activity = self.activity.max(activity);
        }
        let position = values
            .position
            .filter(|_| message.allows(self.position_serial));
        // Playback and rate changes can reanchor without supplying a position.
        if position.is_none() && !message.allows(self.anchor_serial.max(self.position_serial)) {
            // An untouched rate still applies from the newer position sample.
            self.anchor.rate = rate;
            return;
        }
        if full_read
            || position.is_some()
            || rate != self.anchor.rate
            || playback_changed
            || track_changed
            || duration_changed
        {
            if position.is_some() || track_changed {
                self.position_serial = serial;
            }
            let position = position.map_or(
                if track_changed {
                    0.0
                } else {
                    estimated_position
                },
                |position| position.as_secs_f64(),
            );
            self.anchor = Anchor {
                position: position.clamp(0.0, self.duration.unwrap_or(f64::MAX)),
                at: now,
                rate,
            };
            self.anchor_serial = serial;
        }
    }

    fn snapshot(&self, now: Instant, position_revision: u64) -> Snapshot {
        Snapshot {
            playback: self.playback,
            properties: self.properties.clone(),
            timeline: self
                .duration
                .filter(|&duration| duration > 0.0)
                .map(|duration| Timeline {
                    position: self.anchor.position(now, self.playback, Some(duration)),
                    duration,
                    rate: self.anchor.rate,
                    position_revision,
                }),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ArtTrack<'a> {
    Id(Cow<'a, str>),
    Metadata {
        title_serial: Option<u64>,
        artist: Cow<'a, str>,
        album: Cow<'a, str>,
    },
}

#[derive(Debug, Default)]
pub(crate) struct Players {
    owners: BTreeMap<String, Player>,
    serial: u64,
    revision: u64,
    position_revision: u64,
}

impl Players {
    #[must_use = "an appearance needs a full read"]
    pub(crate) fn appeared(
        &mut self,
        well_known: &str,
        owner: &str,
        appearance: Appearance,
        now: Instant,
    ) -> Read {
        let before = self.observed(now);
        self.detach_name(well_known, Some(owner));
        self.serial += 1;
        let generation = self.serial;
        let player = self.owners.entry(owner.to_owned()).or_insert_with(|| {
            let mut player = Player::new(now);
            if appearance == Appearance::Live {
                player.new_activity = Some(generation);
            }
            player
        });
        player.names.insert(well_known.to_owned());
        player.generation = generation;
        self.revise(before, now);
        Read {
            owner: owner.to_owned(),
            generation,
            sent_serial: self.serial,
            metadata_invalidation_serial: None,
        }
    }

    pub(crate) fn vanished(&mut self, well_known: &str, now: Instant) {
        let before = self.observed(now);
        self.detach_name(well_known, None);
        self.revise(before, now);
    }

    fn detach_name(&mut self, well_known: &str, keep_owner: Option<&str>) {
        self.owners.retain(|owner, player| {
            if Some(owner.as_str()) != keep_owner {
                player.names.remove(well_known);
            }
            !player.names.is_empty()
        });
    }

    /// Gets a ticket for a full read requested after invalidation.
    pub(crate) fn read_ticket(&self, owner: &str) -> Option<Read> {
        let player = self.owners.get(owner)?;
        Some(Read {
            owner: owner.to_owned(),
            generation: player.generation,
            sent_serial: self.serial,
            metadata_invalidation_serial: None,
        })
    }

    pub(crate) fn is_current_read(&self, ticket: &Read) -> bool {
        self.owners
            .get(&ticket.owner)
            .is_some_and(|player| player.generation == ticket.generation)
    }

    /// A queued replacement can be sent after further changes to the player.
    pub(crate) fn mark_read_sent(&self, ticket: &mut Read) {
        ticket.sent_serial = self.serial;
    }

    pub(crate) fn owner_count(&self) -> usize {
        self.owners.len()
    }

    pub(crate) fn name_count(&self, owner: &str) -> usize {
        self.owners
            .get(owner)
            .map_or(0, |player| player.names.len())
    }

    pub(crate) fn has_name(&self, owner: &str, name: &str) -> bool {
        self.owners
            .get(owner)
            .is_some_and(|player| player.names.contains(name))
    }

    pub(crate) fn read(&mut self, ticket: Read, values: PlayerValues, now: Instant) {
        let before = self.observed(now);
        if let Some(player) = self.owners.get_mut(&ticket.owner)
            && player.generation == ticket.generation
        {
            self.serial += 1;
            player.apply(
                values,
                now,
                self.serial,
                Message::FullRead {
                    sent_serial: ticket.sent_serial,
                    metadata_invalidation_serial: ticket.metadata_invalidation_serial,
                },
            );
            self.revise(before, now);
        }
    }

    pub(crate) fn changed(
        &mut self,
        owner: &str,
        values: PlayerValues,
        invalidated: &[&str],
        now: Instant,
    ) -> bool {
        let before = self.observed(now);
        let Some(player) = self.owners.get_mut(owner) else {
            return false;
        };
        self.serial += 1;
        player.apply(values, now, self.serial, Message::Signal);
        self.revise(before, now);
        invalidated
            .iter()
            .any(|name| matches!(*name, "PlaybackStatus" | "Metadata" | "Rate" | "Position"))
    }

    pub(crate) fn seeked(&mut self, owner: &str, position: Duration, now: Instant) {
        self.changed(
            owner,
            PlayerValues {
                position: Some(position),
                ..PlayerValues::default()
            },
            &[],
            now,
        );
    }

    pub(crate) fn clear(&mut self, now: Instant) {
        let before = self.observed(now);
        self.owners.clear();
        self.revise(before, now);
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn snapshot(&self, now: Instant) -> Snapshot {
        self.observed(now).0
    }

    fn selected(&self) -> Option<(&str, &Player)> {
        self.owners
            .iter()
            .max_by_key(|&(_, player)| {
                (
                    player.playback.priority(),
                    player.activity,
                    Reverse(player.names.first()),
                )
            })
            .map(|(owner, player)| (owner.as_str(), player))
    }

    pub(crate) fn selected_art(&self) -> Option<(&str, Option<&str>, ArtTrack<'_>)> {
        let (owner, player) = self.selected()?;
        let track = match player.track_id.as_deref() {
            Some(id) => ArtTrack::Id(Cow::Borrowed(id)),
            None => ArtTrack::Metadata {
                title_serial: player.track_serial,
                artist: Cow::Borrowed(&player.properties.artist),
                album: Cow::Borrowed(&player.properties.album_title),
            },
        };
        Some((owner, player.art_url.as_deref(), track))
    }

    pub(crate) fn playing_owner(&self) -> Option<&str> {
        let (owner, player) = self.selected()?;
        (player.playback == Playback::Playing).then_some(owner)
    }

    pub(crate) fn position_ticket(&self) -> Option<PositionRead> {
        let (owner, player) = self.selected()?;
        (player.playback == Playback::Playing).then(|| PositionRead {
            owner: owner.to_owned(),
            generation: player.generation,
            anchor_serial: player.anchor_serial,
        })
    }

    pub(crate) fn position_reply(
        &mut self,
        ticket: PositionRead,
        position: Duration,
        now: Instant,
    ) {
        if self.playing_owner() != Some(ticket.owner.as_str()) {
            return;
        }
        let Some(player) = self.owners.get_mut(&ticket.owner) else {
            return;
        };
        if player.generation != ticket.generation || player.anchor_serial != ticket.anchor_serial {
            return;
        }
        let estimate = player
            .anchor
            .position(now, player.playback, player.duration);
        let actual = position
            .as_secs_f64()
            .min(player.duration.unwrap_or(f64::MAX));
        self.serial += 1;
        if (actual - estimate).abs() > POSITION_POLL_TOLERANCE {
            player.apply(
                PlayerValues {
                    position: Some(position),
                    ..PlayerValues::default()
                },
                now,
                self.serial,
                Message::Signal,
            );
            self.revision += 1;
            self.position_revision = self.revision;
        } else {
            // A sample within tolerance still supersedes an earlier GetAll position.
            player.position_serial = self.serial;
        }
    }

    fn observed(&self, now: Instant) -> (Snapshot, Option<u64>) {
        let Some((_, player)) = self.selected() else {
            return (Snapshot::default(), None);
        };
        let snapshot = player.snapshot(now, self.position_revision);
        let track = snapshot.timeline.and(player.track_serial);
        (snapshot, track)
    }

    fn revise(&mut self, before: (Snapshot, Option<u64>), now: Instant) {
        // Sample both sides at the same instant so playback progress leaves the revision alone.
        let after = self.observed(now);
        if before != after {
            self.revision += 1;
            if before.0.timeline.map(|timeline| timeline.position)
                != after.0.timeline.map(|timeline| timeline.position)
            {
                self.position_revision = self.revision;
            }
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Event {
    Status { enabled: bool },
    Properties(Properties),
    Thumbnail { has: bool, colors: [[f32; 3]; 5] },
    Playback(Playback),
    Timeline { position: f64, duration: f64 },
}

#[derive(Debug)]
#[allow(dead_code, reason = "retained for binding the media texture slots")]
pub(crate) struct ThumbnailImage {
    pub(crate) id: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: Vec<u8>,
    pub(crate) png: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(crate) struct Received {
    pub(crate) update: Update,
    pub(crate) at: Instant,
    pub(crate) thumbnail: Option<Arc<ThumbnailImage>>,
    pub(crate) previous_thumbnail: Option<Arc<ThumbnailImage>>,
    #[cfg(target_os = "linux")]
    _thumbnail_files: [Option<Arc<ThumbnailFile>>; 2],
    initial_stopped: bool,
}

impl Received {
    pub(crate) fn new(update: Update, at: Instant) -> Self {
        Self {
            update,
            at,
            thumbnail: None,
            previous_thumbnail: None,
            #[cfg(target_os = "linux")]
            _thumbnail_files: [None, None],
            initial_stopped: false,
        }
    }

    /// Shares the lifetime of the published cover files with snapshot readers.
    #[cfg(target_os = "linux")]
    pub(crate) fn with_thumbnail_files(mut self, files: [Option<&Arc<ThumbnailFile>>; 2]) -> Self {
        self._thumbnail_files = files.map(|file| file.cloned());
        self
    }

    /// The first local delivery when the worker's discovery deadline expires.
    pub(crate) fn initial_stopped(at: Instant) -> Self {
        Self {
            initial_stopped: true,
            ..Self::new(
                Update {
                    revision: 1,
                    snapshot: Snapshot::default(),
                    thumbnail: None,
                    previous_thumbnail_id: None,
                },
                at,
            )
        }
    }

    /// Samples the anchor again just before sending the update to a worker.
    pub(crate) fn update_at(&self, now: Instant) -> Update {
        let mut update = self.update.clone();
        if let Some(timeline) = update.snapshot.timeline.as_mut() {
            timeline.position = self.position(*timeline, now);
        }
        update
    }

    fn position(&self, timeline: Timeline, now: Instant) -> f64 {
        Anchor {
            position: timeline.position,
            at: self.at,
            rate: timeline.rate,
        }
        .position(now, self.update.snapshot.playback, Some(timeline.duration))
    }

    fn timeline_changed(&self, timeline: Timeline, previous: &Self) -> bool {
        if self.update.revision == previous.update.revision {
            return false;
        }
        let before = &previous.update.snapshot;
        let Some(old_timeline) = before.timeline else {
            return true;
        };
        let after = &self.update.snapshot;
        // A new title with a reset to zero can identify a track change even
        // during the first second, when a position jump alone is ambiguous.
        let track_restarted = after.properties.title != before.properties.title
            && timeline.position == 0.0
            && old_timeline.position > 0.0;
        after.playback != before.playback
            || timeline.duration != old_timeline.duration
            || timeline.rate != old_timeline.rate
            || track_restarted
            || timeline.position_revision != old_timeline.position_revision
            || (after.playback != Playback::Playing && timeline.position != old_timeline.position)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Delivery {
    initial_stopped: Option<Received>,
    latest: Option<Received>,
    delivered: Option<Received>,
    last_timeline_at: Option<Instant>,
}

impl Delivery {
    pub(crate) fn receive(&mut self, received: Received) {
        if received.initial_stopped {
            // Keep the timeout state for the first accepted tick even if a
            // real snapshot arrives while ticks are paused or a tick is busy.
            self.initial_stopped = Some(received);
            return;
        }
        // Keep the existing position anchor when the same snapshot is sent again.
        let same = |other: &Received| {
            other.update.snapshot == received.update.snapshot
                && thumbnail_id(&other.update) == thumbnail_id(&received.update)
                && other.update.previous_thumbnail_id == received.update.previous_thumbnail_id
        };
        if self.latest.as_ref().is_some_and(same) {
            return;
        }
        if self.delivered.as_ref().is_some_and(same) {
            self.latest = None;
        } else {
            self.latest = Some(received);
        }
    }

    /// Prepares one tick. Dropping it leaves the pending state available to the next tick.
    pub(crate) fn pending(&mut self, now: Instant) -> Pending<'_> {
        let mut events = Vec::new();
        if let Some(latest) = self
            .initial_stopped
            .as_ref()
            .or(self.latest.as_ref())
            .or(self.delivered.as_ref())
        {
            let previous = self.delivered.as_ref();
            let snapshot = &latest.update.snapshot;
            if previous.is_none() {
                events.push(Event::Status { enabled: true });
            }
            if previous
                .is_none_or(|received| received.update.snapshot.properties != snapshot.properties)
            {
                events.push(Event::Properties(snapshot.properties.clone()));
            }
            if previous.is_none_or(|received| {
                thumbnail_id(&received.update) != thumbnail_id(&latest.update)
            }) {
                let thumbnail = latest.update.thumbnail;
                events.push(Event::Thumbnail {
                    has: thumbnail.is_some(),
                    colors: thumbnail.map_or([[0.0; 3]; 5], |thumbnail| {
                        thumbnail
                            .colors
                            .map(|rgb| rgb.map(|channel| f32::from(channel) / 255.0))
                    }),
                });
            }
            if previous
                .is_none_or(|received| received.update.snapshot.playback != snapshot.playback)
            {
                events.push(Event::Playback(snapshot.playback));
            }
            if let Some(timeline) = snapshot.timeline {
                let changed =
                    previous.is_none_or(|received| latest.timeline_changed(timeline, received));
                let due = snapshot.playback == Playback::Playing
                    && self
                        .last_timeline_at
                        .is_none_or(|at| now.saturating_duration_since(at) >= TIMELINE_INTERVAL);
                if changed || due {
                    events.push(Event::Timeline {
                        position: latest.position(timeline, now),
                        duration: timeline.duration,
                    });
                }
            }
        }
        Pending {
            delivery: self,
            events,
            now,
        }
    }
}

fn thumbnail_id(update: &Update) -> Option<u64> {
    update.thumbnail.map(|thumbnail| thumbnail.id)
}

#[must_use]
pub(crate) struct Pending<'a> {
    delivery: &'a mut Delivery,
    events: Vec<Event>,
    now: Instant,
}

impl Pending<'_> {
    pub(crate) fn events(&self) -> &[Event] {
        &self.events
    }

    /// Acknowledges the whole batch after the runtime accepts the tick.
    pub(crate) fn commit(self) {
        if let Some(latest) = self
            .delivery
            .initial_stopped
            .take()
            .or_else(|| self.delivery.latest.take())
        {
            self.delivery.delivered = Some(latest);
        }
        if self
            .events
            .iter()
            .any(|event| matches!(event, Event::Timeline { .. }))
        {
            self.delivery.last_timeline_at = Some(self.now);
        }
    }
}

#[cfg(test)]
#[path = "../tests/media/contract.rs"]
mod tests;
