//! Linux MPRIS source. The manager starts one observer before restoring wallpapers.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::{self, Read as _},
    net::Shutdown,
    num::NonZeroU32,
    os::{
        fd::OwnedFd,
        unix::{fs::MetadataExt, net::UnixStream},
    },
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    task::Waker,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use async_io::{Async, Timer};
use futures_lite::{StreamExt, future};
use zbus::{
    Address, Connection, MessageStream,
    address::{Transport, transport::UnixSocket},
    connection::{
        Builder, Socket,
        socket::{BoxedSplit, ReadHalf},
    },
    message::{EndianSig, Header, Message, PrimaryHeader, Type},
    names::{UniqueName, WellKnownName},
    zvariant::{
        Signature, Value,
        serialized::{Context as Encoding, Data},
    },
};

use super::art::{self, Cover, Store, ThumbnailFile};
use crate::media::{
    self, Appearance, ArtTrack, Metadata, Playback, PlayerValues, Players, PositionRead, Read,
    Received, Thumbnail, Update,
};

const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const MPRIS: &str = "org.mpris.MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const CALL_LIMIT: Duration = Duration::from_secs(1);
// Allow one call limit to connect and one for initial reads to settle, while
// bounding startup even if D-Bus setup or player discovery takes longer.
const DISCOVERY_LIMIT: Duration = CALL_LIMIT.saturating_mul(2);
const PUBLICATION_INTERVAL: Duration = Duration::from_millis(100);
const POSITION_INTERVAL: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const READ_RETRY_DELAYS: [Duration; 3] = [
    CALL_LIMIT,
    CALL_LIMIT.saturating_mul(2),
    CALL_LIMIT.saturating_mul(4),
];
const MAX_PLAYERS: usize = 64;
const MAX_NAMES_PER_OWNER: usize = 64;
const MAX_NAMES: usize = MAX_PLAYERS * MAX_NAMES_PER_OWNER;
const MAX_BUS_NAME_BYTES: usize = 255;
const MAX_PLAYER_BODY: usize = 256 * 1024;
const MAX_LIST_BODY: usize = 2 * 1024 * 1024;
const FIXED_HEADER_LEN: usize = 16;
// ListNames replies carry only the bus sender, destination, reply serial and signature.
const MAX_LIST_HEADER_FIELDS: usize = 4096;
const MAX_TIMELINE_MICROS: u64 = 366 * 24 * 60 * 60 * 1_000_000;
const MAX_ART_URL_BYTES: usize = 4096;
const ART_LOAD_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ABANDONED_ART_LOADS: usize = 4;
const ART_REFRESH_WINDOW: Duration = Duration::from_secs(2);
const ART_REFRESH_DELAYS: &[Duration] = &[
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_millis(1500),
    // Leave time for the final metadata check before the window closes.
    Duration::from_millis(1950),
];

type Slot = Arc<Mutex<Option<Received>>>;

pub(crate) struct Source {
    slot: Slot,
    discovery_deadline: Instant,
    thread: Option<(UnixStream, JoinHandle<()>)>,
}

impl Source {
    pub(crate) fn start(directory: &Path, wake: Waker) -> Result<Self> {
        let discovery_deadline = Instant::now() + DISCOVERY_LIMIT;
        let (stop, peer) = UnixStream::pair()?;
        let peer = Async::new(peer)?;
        let slot = Slot::default();
        let publication = Arc::clone(&slot);
        let loader = match ArtLoader::new(directory, Arc::new(art::load)) {
            Ok(loader) => Some(loader),
            Err(error) => {
                eprintln!("manager MPRIS: starting cover loader: {error:#}");
                None
            }
        };
        let thread = thread::Builder::new()
            .name("manager-mpris".into())
            .spawn(move || {
                zbus::block_on(future::or(
                    async {
                        // Closing the manager's end interrupts connect, reads and backoff alike.
                        let _ = peer.read_with(|mut socket| socket.read(&mut [0])).await;
                    },
                    watch(&publication, &wake, loader),
                ));
            })?;
        Ok(Self {
            slot,
            discovery_deadline,
            thread: Some((stop, thread)),
        })
    }

    /// An empty slot keeps the discovery wait, with zero triggering the worker's timeout.
    pub(crate) fn discovery_pending(&self, now: Instant) -> Option<Duration> {
        self.slot
            .lock()
            .expect("MPRIS snapshot poisoned")
            .is_none()
            .then(|| self.discovery_deadline.saturating_duration_since(now))
    }

    pub(crate) fn snapshot_since(&self, seen: u64) -> Option<Received> {
        self.slot
            .lock()
            .expect("MPRIS snapshot poisoned")
            .as_ref()
            .filter(|received| received.update.revision > seen)
            .cloned()
    }

    /// Requests stop and returns whether the observer had to be detached.
    pub(crate) fn close(mut self, deadline: Instant) -> bool {
        self.close_thread(deadline)
    }

    fn close_thread(&mut self, deadline: Instant) -> bool {
        let Some((stop, thread)) = self.thread.take() else {
            return false;
        };
        // EOF wakes the async stop branch. The deadline also covers native
        // setup and teardown before that branch can complete.
        drop(stop);
        crate::thread_stop::observer_detached("MPRIS", thread, deadline)
    }

    #[cfg(test)]
    pub(crate) fn with_thread(stop: UnixStream, thread: JoinHandle<()>) -> Self {
        Self {
            slot: Slot::default(),
            discovery_deadline: Instant::now(),
            thread: Some((stop, thread)),
        }
    }

    #[cfg(test)]
    pub(crate) fn fake() -> (Self, Slot) {
        Self::fake_pending(Duration::ZERO)
    }

    #[cfg(test)]
    pub(crate) fn fake_pending(remaining: Duration) -> (Self, Slot) {
        let slot = Slot::default();
        (
            Self {
                slot: Arc::clone(&slot),
                discovery_deadline: Instant::now() + remaining,
                thread: None,
            },
            slot,
        )
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.close_thread(Instant::now() + crate::thread_stop::OBSERVER_CLOSE_BOUND);
    }
}

struct ArtRequest {
    generation: u64,
    path: PathBuf,
    kind: ArtLoadKind,
}

struct ArtReply {
    id: u64,
    ready_at: Instant,
    version: Option<ArtFileVersion>,
    cover: Result<Option<Cover>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ArtFileVersion {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl ArtFileVersion {
    fn read(path: &Path) -> Option<Self> {
        let metadata = fs::symlink_metadata(path).ok()?;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

enum ArtLoadKind {
    Load,
    RecordVersion,
    Refresh {
        previous: Option<ArtFileVersion>,
        until: Instant,
    },
}

struct ArtReplies {
    ready: Mutex<VecDeque<ArtReply>>,
    wake: async_channel::Sender<()>,
}

impl ArtReplies {
    fn notify(&self) {
        // One pending wake is enough for the observer to check the queue again.
        let _ = self.wake.try_send(());
    }
}

struct ArtJob {
    id: u64,
    generation: u64,
    deadline: Instant,
}

type LoadCover = dyn Fn(&Path) -> Result<Cover> + Send + Sync;

struct ArtLoad {
    id: u64,
    path: PathBuf,
    kind: ArtLoadKind,
    load: Arc<LoadCover>,
    replies: Weak<ArtReplies>,
}

impl ArtLoad {
    fn run(self, now: impl FnOnce() -> Instant) -> Option<Arc<ArtReplies>> {
        let (version, cover) = catch_unwind(AssertUnwindSafe(|| self.read()))
            .unwrap_or_else(|_| (None, Err(anyhow::anyhow!("cover loader panicked"))));
        // A stalled load must let the observer drop the reply queue on shutdown.
        let replies = self.replies.upgrade()?;
        {
            let mut ready = replies.ready.lock().expect("cover reply queue poisoned");
            // Stamp the reply under the same lock that guards expiry.
            ready.push_back(ArtReply {
                id: self.id,
                ready_at: now(),
                version,
                cover,
            });
        }
        Some(replies)
    }

    fn read(&self) -> (Option<ArtFileVersion>, Result<Option<Cover>>) {
        // Sample before decoding so a rewrite during a read can be picked up by the next probe.
        let version = match self.kind {
            ArtLoadKind::Load => None,
            ArtLoadKind::RecordVersion => ArtFileVersion::read(&self.path),
            ArtLoadKind::Refresh { previous, until } => {
                if Instant::now() >= until {
                    return (previous, Ok(None));
                }
                let version = ArtFileVersion::read(&self.path);
                if version == previous || Instant::now() >= until {
                    return (previous, Ok(None));
                }
                version
            }
        };
        (version, (self.load)(&self.path).map(Some))
    }
}

struct ArtLoader {
    load: Arc<LoadCover>,
    spawn: Box<dyn FnMut(ArtLoad) -> io::Result<()> + Send>,
    replies: Arc<ArtReplies>,
    wakes: async_channel::Receiver<()>,
    store: Store,
    next_id: u64,
    active: Option<ArtJob>,
    abandoned: usize,
}

impl ArtLoader {
    fn new(directory: &Path, load: Arc<LoadCover>) -> Result<Self> {
        let store = Store::open(directory)?;
        let (wake, wakes) = async_channel::bounded(1);
        Ok(Self {
            load,
            spawn: Box::new(Self::spawn_cover),
            replies: Arc::new(ArtReplies {
                ready: Mutex::default(),
                wake,
            }),
            wakes,
            store,
            next_id: 0,
            active: None,
            abandoned: 0,
        })
    }

    #[cfg(test)]
    fn with_spawn(
        directory: &Path,
        load: Arc<LoadCover>,
        spawn: impl FnMut(ArtLoad) -> io::Result<()> + Send + 'static,
    ) -> Result<Self> {
        let mut loader = Self::new(directory, load)?;
        loader.spawn = Box::new(spawn);
        Ok(loader)
    }

    fn spawn_cover(task: ArtLoad) -> io::Result<()> {
        // Detach immediately so a stalled mount cannot delay the observer or shutdown.
        drop(
            thread::Builder::new()
                .name("manager-media-art".into())
                .spawn(move || {
                    if let Some(replies) = task.run(Instant::now) {
                        replies.notify();
                    }
                })?,
        );
        Ok(())
    }

    fn start_pending(&mut self, selection: &mut ArtSelection, now: Instant) {
        if self.active.is_some() {
            return;
        }
        if self.abandoned >= MAX_ABANDONED_ART_LOADS {
            if selection
                .pending
                .as_ref()
                .is_some_and(|request| request.generation == selection.generation)
            {
                selection.thumbnail = None;
            }
            return;
        }
        let Some(ArtRequest {
            generation,
            path,
            kind,
        }) = selection
            .pending
            .take()
            .or_else(|| selection.refresh.as_mut()?.probe(selection.generation, now))
        else {
            return;
        };
        let id = self.next_id;
        let task = ArtLoad {
            id,
            path,
            kind,
            load: Arc::clone(&self.load),
            replies: Arc::downgrade(&self.replies),
        };
        if let Err(error) = (self.spawn)(task) {
            eprintln!("manager MPRIS: starting cover load thread: {error}");
            if generation == selection.generation {
                selection.load_failed();
            }
            return;
        }
        self.next_id += 1;
        self.active = Some(ArtJob {
            id,
            generation,
            deadline: now + ART_LOAD_TIMEOUT,
        });
    }

    fn deadline(&self) -> Option<Instant> {
        self.active.as_ref().map(|job| job.deadline)
    }

    fn refresh_due(&self, selection: &ArtSelection) -> Option<Instant> {
        if self.active.is_some() || self.abandoned >= MAX_ABANDONED_ART_LOADS {
            return None;
        }
        selection.refresh.as_ref()?.due()
    }

    fn has_jobs(&self) -> bool {
        self.active.is_some() || self.abandoned != 0
    }

    fn expire(&mut self, selection: &mut ArtSelection, now: Instant) {
        loop {
            let mut ready = self
                .replies
                .ready
                .lock()
                .expect("cover reply queue poisoned");
            let Some(reply) = ready.pop_front() else {
                let expired = self.active.take_if(|job| now >= job.deadline);
                drop(ready);
                if let Some(job) = expired {
                    self.abandoned += 1;
                    selection.timed_out(job.generation);
                }
                return;
            };
            drop(ready);
            self.complete(reply, selection);
        }
    }

    fn complete(&mut self, reply: ArtReply, selection: &mut ArtSelection) {
        match self.active.take_if(|job| job.id == reply.id) {
            Some(job) if reply.ready_at <= job.deadline => {
                if job.generation != selection.generation {
                    return;
                }
                if let Some(cover) = reply.cover.transpose() {
                    selection.reply(job.generation, cover, &mut self.store);
                }
                if let Some(refresh) = selection.refresh.as_mut() {
                    refresh.started_at.get_or_insert(reply.ready_at);
                    refresh.version = reply.version;
                }
            }
            Some(job) => selection.timed_out(job.generation),
            None => {
                // Each started job records one reply, including jobs whose load panics.
                self.abandoned -= 1;
            }
        }
    }

    async fn reply(&self) -> ArtReply {
        loop {
            let reply = self
                .replies
                .ready
                .lock()
                .expect("cover reply queue poisoned")
                .pop_front();
            if let Some(reply) = reply {
                return reply;
            }
            self.wakes
                .recv()
                .await
                .expect("the cover loader keeps both channel ends open");
        }
    }
}

struct ArtRefresh {
    // The first successful read anchors every check for this selection.
    started_at: Option<Instant>,
    delays: &'static [Duration],
    path: Option<PathBuf>,
    version: Option<ArtFileVersion>,
}

impl ArtRefresh {
    fn due(&self) -> Option<Instant> {
        self.path.as_ref()?;
        let started_at = self.started_at?;
        self.delays.first().map(|&delay| started_at + delay)
    }

    fn probe(&mut self, generation: u64, now: Instant) -> Option<ArtRequest> {
        let started_at = self.started_at?;
        let until = started_at + ART_REFRESH_WINDOW;
        if now >= until {
            self.delays = &[];
            return None;
        }
        let path = self.path.as_ref()?;
        let elapsed = now.saturating_duration_since(started_at);
        let due = self.delays.partition_point(|&delay| delay <= elapsed);
        if due == 0 {
            return None;
        }
        // Skip missed checks if a previous load occupied the slot.
        self.delays = &self.delays[due..];
        Some(ArtRequest {
            generation,
            path: path.clone(),
            kind: ArtLoadKind::Refresh {
                previous: self.version,
                until,
            },
        })
    }
}

#[derive(Default)]
struct ArtSelection {
    owner: Option<String>,
    url: Option<String>,
    track: Option<ArtTrack<'static>>,
    generation: u64,
    pending: Option<ArtRequest>,
    refresh: Option<ArtRefresh>,
    thumbnail: Option<Thumbnail>,
    retained_files: [Option<Arc<ThumbnailFile>>; 2],
    logged_schemes: HashSet<String>,
}

impl ArtSelection {
    fn select(&mut self, selected: Option<(&str, Option<&str>, ArtTrack<'_>)>, now: Instant) {
        let (owner, url, track) = selected.map_or((None, None, None), |(owner, url, track)| {
            (Some(owner), url, Some(track))
        });
        let same_owner = self.owner.as_deref() == owner;
        let same_url = self.url.as_deref() == url;
        let same_track = self.track == track;
        if same_owner && same_url && same_track {
            return;
        }
        if !same_owner {
            self.logged_schemes.clear();
            self.owner = owner.map(str::to_owned);
        }
        if !same_owner || !same_track {
            self.refresh = matches!(track, Some(ArtTrack::Id(_))).then_some(ArtRefresh {
                started_at: None,
                delays: ART_REFRESH_DELAYS,
                path: None,
                version: None,
            });
        }
        self.track = track.map(|track| match track {
            ArtTrack::Id(id) => ArtTrack::Id(Cow::Owned(id.into_owned())),
            ArtTrack::Metadata {
                title_serial,
                artist,
                album,
            } => ArtTrack::Metadata {
                title_serial,
                artist: Cow::Owned(artist.into_owned()),
                album: Cow::Owned(album.into_owned()),
            },
        });
        if same_owner && same_url && url.is_none() {
            return;
        }
        self.url = url.map(str::to_owned);
        self.generation += 1;
        let path = url.and_then(art::local_path);
        let kind = match self.refresh.as_mut() {
            Some(refresh)
                if refresh
                    .started_at
                    .is_none_or(|started_at| now < started_at + ART_REFRESH_WINDOW)
                    && !refresh.delays.is_empty() =>
            {
                refresh.path = path.clone();
                refresh.version = None;
                ArtLoadKind::RecordVersion
            }
            _ => {
                self.refresh = None;
                ArtLoadKind::Load
            }
        };
        self.pending = path.map(|path| ArtRequest {
            generation: self.generation,
            path,
            kind,
        });
        // Identical PNGs keep their ID and visibility while a local replacement loads.
        if self.pending.is_none() {
            self.thumbnail = None;
            if let Some(scheme) = url.and_then(art::scheme)
                && !scheme.eq_ignore_ascii_case("file")
                && self.logged_schemes.len() < 16
                && self.logged_schemes.insert(scheme.to_ascii_lowercase())
            {
                let prefix = &scheme[..scheme.len().min(32)];
                eprintln!("manager MPRIS: ignoring cover with URL scheme {prefix:?}");
            }
        }
    }

    fn reply(&mut self, generation: u64, cover: Result<Cover>, store: &mut Store) {
        if generation != self.generation {
            return;
        }
        match cover.and_then(|cover| store.install(cover)) {
            Ok(thumbnail) => self.thumbnail = Some(thumbnail),
            Err(_) => {
                eprintln!("manager MPRIS: could not load local cover");
                self.load_failed();
            }
        }
        self.retained_files = store.retained_files();
    }

    fn retained_file(&self, id: u64) -> Option<&Arc<ThumbnailFile>> {
        self.retained_files
            .iter()
            .flatten()
            .find(|file| file.id() == id)
    }

    fn timed_out(&mut self, generation: u64) {
        if generation == self.generation {
            eprintln!("manager MPRIS: local cover load timed out");
            self.load_failed();
        }
    }

    fn load_failed(&mut self) {
        self.thumbnail = None;
        if self
            .refresh
            .as_ref()
            .is_some_and(|refresh| refresh.started_at.is_none())
        {
            self.refresh = None;
        }
    }
}

struct ReadRetry {
    due: Instant,
    ticket: Read,
    retries: usize,
}

#[derive(Default)]
struct Core {
    players: Players,
    art: ArtSelection,
    position_poll: Option<(String, Instant)>,
    read_retries: Vec<ReadRetry>,
    published: Option<(u64, Option<Thumbnail>, Option<u64>)>,
    published_cover_files: [Option<Arc<ThumbnailFile>>; 2],
    next_publication_at: Option<Instant>,
    publication_due: Option<Instant>,
    revision: u64,
    player_limit_logged: bool,
    name_limit_logged: bool,
}

enum Event<'a> {
    Enumerated {
        name: &'a str,
        owner: &'a str,
    },
    OwnerChanged {
        name: &'a str,
        new: Option<&'a str>,
    },
    Changed {
        owner: &'a str,
        values: PlayerValues,
        invalidated: &'a [&'a str],
    },
    Seeked {
        owner: &'a str,
        position: Duration,
    },
    Reply {
        ticket: Read,
        values: PlayerValues,
    },
    PositionReply {
        ticket: PositionRead,
        position: Duration,
    },
    BusLost,
}

impl Core {
    fn event(&mut self, event: Event<'_>, now: Instant) -> Option<Read> {
        let ownership_changed = matches!(
            &event,
            Event::Enumerated { .. } | Event::OwnerChanged { .. } | Event::BusLost
        );
        let mut read = match event {
            Event::Enumerated { name, owner } => {
                self.appeared(name, owner, Appearance::Initial, now)
            }
            Event::OwnerChanged { name, new } => {
                self.players.vanished(name, now);
                new.and_then(|owner| self.appeared(name, owner, Appearance::Live, now))
            }
            Event::Changed {
                owner,
                values,
                invalidated,
            } => {
                if self.players.changed(owner, values, invalidated, now) {
                    self.players.read_ticket(owner).map(|mut ticket| {
                        if invalidated.contains(&"Metadata") {
                            ticket.record_metadata_invalidation();
                        }
                        ticket
                    })
                } else {
                    None
                }
            }
            Event::Seeked { owner, position } => {
                self.players.seeked(owner, position, now);
                None
            }
            Event::Reply { ticket, values } => {
                self.players.read(ticket, values, now);
                None
            }
            Event::PositionReply { ticket, position } => {
                self.players.position_reply(ticket, position, now);
                None
            }
            Event::BusLost => {
                self.players.clear(now);
                self.player_limit_logged = false;
                self.name_limit_logged = false;
                None
            }
        };
        if ownership_changed || read.is_some() {
            self.read_retries.retain(|retry| {
                if !self.players.is_current_read(&retry.ticket) {
                    return false;
                }
                if let Some(ticket) = read
                    .as_mut()
                    .filter(|ticket| ticket.owner == retry.ticket.owner)
                {
                    // A signal can request a new read before the retry is due.
                    ticket.carry_metadata_invalidation(&retry.ticket);
                    return false;
                }
                true
            });
        }
        self.update_selection(now);
        read
    }

    fn read_timed_out(&mut self, ticket: Read, retries: usize, now: Instant) {
        if let Some(&delay) = READ_RETRY_DELAYS.get(retries)
            && self.players.is_current_read(&ticket)
        {
            self.read_retries.push(ReadRetry {
                due: now + delay,
                ticket,
                retries: retries + 1,
            });
        }
    }

    fn read_retry_due(&self) -> Option<Instant> {
        self.read_retries.iter().map(|retry| retry.due).min()
    }

    /// Earliest instant when the observer must wake without a bus message.
    fn timer_due(&self) -> Option<Instant> {
        self.read_retry_due()
            .into_iter()
            .chain(self.publication_due)
            .min()
    }

    /// The deadline the observe loop waits for a bus message with: the
    /// discovery settle limit, a due position read (unless one is in flight),
    /// the cover loader deadlines and [`Self::timer_due`].
    fn observer_wake_by(
        &self,
        settle_by: Option<Instant>,
        position_pending: bool,
        art: [Option<Instant>; 2],
    ) -> Option<Instant> {
        let position_due = if position_pending {
            None
        } else {
            self.position_due()
        };
        settle_by
            .into_iter()
            .chain(position_due)
            .chain(art.into_iter().flatten())
            .chain(self.timer_due())
            .min()
    }

    fn poll_read_retries(&mut self, now: Instant) -> Vec<ReadRetry> {
        self.read_retries
            .extract_if(.., |retry| retry.due <= now)
            .collect()
    }

    fn update_selection(&mut self, now: Instant) {
        self.art.select(self.players.selected_art(), now);
        let owner = self.players.playing_owner();
        if owner != self.position_poll.as_ref().map(|(owner, _)| owner.as_str()) {
            self.position_poll = owner.map(|owner| (owner.to_owned(), now + POSITION_INTERVAL));
        }
    }

    fn position_due(&self) -> Option<Instant> {
        self.position_poll.as_ref().map(|(_, due)| *due)
    }

    fn poll_position(&mut self, now: Instant) -> Option<PositionRead> {
        let (_, due) = self.position_poll.as_mut()?;
        if now < *due {
            return None;
        }
        *due = now + POSITION_INTERVAL;
        self.players.position_ticket()
    }

    fn appeared(
        &mut self,
        name: &str,
        owner: &str,
        appearance: Appearance,
        now: Instant,
    ) -> Option<Read> {
        let count = self.players.name_count(owner);
        if self.players.has_name(owner, name) {
            return None;
        }
        if count == 0 && self.players.owner_count() == MAX_PLAYERS {
            log_limit(&mut self.player_limit_logged, "ignoring players beyond 64");
            return None;
        }
        if count == MAX_NAMES_PER_OWNER {
            log_limit(
                &mut self.name_limit_logged,
                "ignoring player names beyond 64 per owner",
            );
            return None;
        }
        Some(self.players.appeared(name, owner, appearance, now))
    }

    fn publication(&mut self, now: Instant) -> Option<Received> {
        let thumbnail = self.art.thumbnail;
        let current_id = thumbnail.map(|thumbnail| thumbnail.id);
        // The last shown covers can rotate out of the store between publications.
        let previous_file = self
            .published_cover_files
            .iter()
            .flatten()
            .find(|file| Some(file.id()) != current_id);
        let previous_thumbnail_id = previous_file.map(|file| file.id());
        let state = (self.players.revision(), thumbnail, previous_thumbnail_id);
        self.publication_due = None;
        if self.published == Some(state) {
            return None;
        }
        if let Some(deadline) = self.next_publication_at
            && now < deadline
        {
            // Sample the current state when the window ends.
            self.publication_due = Some(deadline);
            return None;
        }
        // Playback, position and covers share a sequence that survives reconnects.
        self.published = Some(state);
        self.revision += 1;
        let current_file = current_id.and_then(|id| self.art.retained_file(id));
        let files = [current_file, previous_file];
        let received = Received::new(
            Update {
                revision: self.revision,
                snapshot: self.players.snapshot(now),
                thumbnail,
                previous_thumbnail_id,
            },
            now,
        )
        .with_thumbnail_files(files);
        if current_id.is_some() {
            self.published_cover_files = files.map(|file| file.cloned());
        }
        Some(received)
    }

    fn publish(&mut self, now: Instant, slot: &Slot, wake: &Waker) {
        if let Some(snapshot) = self.publication(now) {
            self.next_publication_at = Some(now + PUBLICATION_INTERVAL);
            let previous = slot
                .lock()
                .expect("MPRIS snapshot poisoned")
                .replace(snapshot);
            // Releasing the old snapshot can unlink files.
            drop(previous);
            wake.wake_by_ref();
        }
    }
}

fn log_limit(logged: &mut bool, reason: &str) {
    if !std::mem::replace(logged, true) {
        eprintln!("manager MPRIS: {reason}");
    }
}

type ListSerial = Arc<Mutex<Option<NonZeroU32>>>;

/// zbus reads the full frame after this check. Replay the bytes and descriptors
/// taken from the socket in the check, leaving its handshake buffer untouched.
#[derive(Debug)]
struct HeaderRead {
    socket: Arc<Async<UnixStream>>,
    bytes: VecDeque<u8>,
    fds: Vec<OwnedFd>,
}

impl HeaderRead {
    async fn prefetch(&mut self, out: &mut [u8], handshake: &[u8]) -> io::Result<()> {
        let buffered = out.len().min(handshake.len());
        out[..buffered].copy_from_slice(&handshake[..buffered]);
        let mut missing = &mut out[buffered..];
        while !missing.is_empty() {
            let (read, fds) = self.socket.recvmsg(missing).await?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "D-Bus header ended",
                ));
            }
            self.bytes.extend(&missing[..read]);
            self.fds.extend(fds);
            missing = &mut missing[read..];
        }
        Ok(())
    }
}

#[zbus::export::async_trait::async_trait]
impl ReadHalf for HeaderRead {
    async fn recvmsg(&mut self, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        if self.bytes.is_empty() {
            return self.socket.recvmsg(buf).await;
        }
        let read = self.bytes.read(buf)?;
        Ok((read, std::mem::take(&mut self.fds)))
    }
}

#[derive(Debug)]
struct BoundedRead {
    inner: HeaderRead,
    list_serial: ListSerial,
}

impl BoundedRead {
    async fn check_body_len(&mut self, handshake: &[u8]) -> zbus::Result<()> {
        let mut fixed = [0; FIXED_HEADER_LEN];
        self.inner.prefetch(&mut fixed, handshake).await?;
        let endian = EndianSig::try_from(fixed[0])?.into();
        let encoding = Encoding::new_dbus(endian, 0);
        let data = Data::new(&fixed[..], encoding);
        let (primary, fields_offset) = data.deserialize::<PrimaryHeader>()?;
        let body_len = primary.body_len() as usize;
        if body_len <= MAX_PLAYER_BODY {
            return Ok(());
        }

        let list_serial = *self.list_serial.lock().expect("ListNames serial poisoned");
        if body_len <= MAX_LIST_BODY
            && primary.msg_type() == Type::MethodReturn
            && let Some(serial) = list_serial
        {
            let (fields_len, _) = data.slice(fields_offset..).deserialize::<u32>()?;
            if fields_len as usize <= MAX_LIST_HEADER_FIELDS {
                let mut bytes = vec![0; FIXED_HEADER_LEN + fields_len as usize];
                bytes[..FIXED_HEADER_LEN].copy_from_slice(&fixed);
                let buffered_fields = handshake.get(FIXED_HEADER_LEN..).unwrap_or_default();
                self.inner
                    .prefetch(&mut bytes[FIXED_HEADER_LEN..], buffered_fields)
                    .await?;
                let data = Data::new(&bytes[..], encoding);
                let (header, _) = data.deserialize::<Header<'_>>()?;
                if header.reply_serial() == Some(serial)
                    && header.sender().is_some_and(|sender| sender.as_str() == BUS)
                {
                    return Ok(());
                }
            }
        }

        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "D-Bus message body exceeds size limit",
        )
        .into())
    }
}

#[zbus::export::async_trait::async_trait]
impl ReadHalf for BoundedRead {
    async fn receive_message(
        &mut self,
        seq: u64,
        already_received_bytes: &mut Vec<u8>,
        already_received_fds: &mut Vec<OwnedFd>,
    ) -> zbus::Result<Message> {
        if let Err(error) = self.check_body_len(already_received_bytes).await {
            let _ = self.inner.socket.get_ref().shutdown(Shutdown::Both);
            return Err(error);
        }
        self.inner
            .receive_message(seq, already_received_bytes, already_received_fds)
            .await
    }

    async fn recvmsg(&mut self, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        self.inner.socket.recvmsg(buf).await
    }

    fn can_pass_unix_fd(&self) -> bool {
        self.inner.socket.can_pass_unix_fd()
    }
}

#[derive(Debug)]
struct UnsupportedBusTransport;

impl std::fmt::Display for UnsupportedBusTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MPRIS requires a Unix session bus socket")
    }
}

impl std::error::Error for UnsupportedBusTransport {}

async fn connect(list_serial: ListSerial) -> Result<Connection> {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, socket_with};

    let address = Address::session()?;
    let Transport::Unix(unix) = address.transport() else {
        return Err(UnsupportedBusTransport.into());
    };
    let socket_address = match unix.path() {
        UnixSocket::File(path) => SocketAddrUnix::new(path)?,
        UnixSocket::Abstract(name) => SocketAddrUnix::new_abstract_name(name.as_encoded_bytes())?,
        _ => bail!("session bus address does not name a connectable Unix socket"),
    };
    let socket = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?;
    let connecting = match rustix::net::connect(&socket, &socket_address) {
        Ok(()) => false,
        Err(rustix::io::Errno::INPROGRESS) => true,
        Err(error) => return Err(io::Error::from(error).into()),
    };
    let socket = Async::new_nonblocking(UnixStream::from(socket))?;
    if connecting {
        socket.writable().await?;
        socket.get_ref().peer_addr()?;
    }

    let (read, write) = socket.split().take();
    let socket = BoxedSplit::new(
        Box::new(BoundedRead {
            inner: HeaderRead {
                socket: read,
                bytes: VecDeque::new(),
                fds: Vec::new(),
            },
            list_serial,
        }),
        Box::new(write),
    );
    let connection = Builder::socket(socket)
        .method_timeout(CALL_LIMIT)
        .build()
        .await?;
    if let Some(guid) = address.guid() {
        ensure!(
            connection.server_guid().inner() == guid,
            "D-Bus server GUID mismatch"
        );
    }
    Ok(connection)
}

async fn watch(slot: &Slot, wake: &Waker, mut loader: Option<ArtLoader>) {
    let mut core = Core::default();
    let mut backoff = CALL_LIMIT;
    let mut available = None;
    loop {
        let outcome = observe(
            &mut core,
            slot,
            wake,
            &mut loader,
            &mut available,
            &mut backoff,
        )
        .await;
        let now = Instant::now();
        core.event(Event::BusLost, now);
        core.publish(now, slot, wake);
        let unsupported_transport = outcome
            .as_ref()
            .is_err_and(|error| error.is::<UnsupportedBusTransport>());
        if (available.replace(false) != Some(false) || unsupported_transport)
            && let Err(error) = outcome
        {
            let reason: String = format!("{error:#}").chars().take(512).collect();
            eprintln!("manager MPRIS: bus unavailable: {reason:?}");
        }
        let reconnect_at = Instant::now() + backoff;
        if let Some(deadline) = core.publication_due {
            Timer::at(deadline).await;
            core.publish(Instant::now(), slot, wake);
        }
        if unsupported_transport {
            return;
        }
        Timer::at(reconnect_at).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn observe(
    core: &mut Core,
    slot: &Slot,
    wake: &Waker,
    loader: &mut Option<ArtLoader>,
    available: &mut Option<bool>,
    backoff: &mut Duration,
) -> Result<()> {
    let list_serial = ListSerial::default();
    let connection = future::or(connect(Arc::clone(&list_serial)), async {
        Timer::after(CALL_LIMIT).await;
        bail!("D-Bus connection timed out")
    })
    .await?;
    // Keep replies and signals in one ordered stream, including signals received during discovery.
    let messages = MessageStream::from(&connection);
    for rule in [
        format!(
            "type='signal',sender='{BUS}',interface='{BUS}',member='NameOwnerChanged',arg0namespace='{MPRIS}'"
        ),
        format!(
            "type='signal',interface='{PROPERTIES}',path='{PATH}',member='PropertiesChanged',arg0='{PLAYER}'"
        ),
        format!("type='signal',interface='{PLAYER}',path='{PATH}',member='Seeked'"),
    ] {
        future::or(
            async {
                connection
                    .call_method(
                        Some(BUS),
                        BUS_PATH,
                        Some(BUS),
                        "AddMatch",
                        &(rule.as_str(),),
                    )
                    .await?;
                Ok(())
            },
            async {
                Timer::after(CALL_LIMIT).await;
                bail!("D-Bus AddMatch timed out")
            },
        )
        .await?;
    }

    let mut bus = Bus {
        connection,
        messages,
        list_serial,
        pending: HashMap::new(),
        names: VecDeque::new(),
    };
    bus.request(Request::List).await?;
    // Let the first reads settle before publishing, with a limit on how long
    // an unanswered call can hold up the first snapshot.
    let mut settle_by = Some(Instant::now() + CALL_LIMIT);
    loop {
        let art_due = loader.as_ref().and_then(ArtLoader::deadline);
        let art_refresh_due = loader
            .as_ref()
            .filter(|_| settle_by.is_none())
            .and_then(|loader| loader.refresh_due(&core.art));
        let wake_by = core.observer_wake_by(
            settle_by,
            bus.position_pending(),
            [art_due, art_refresh_due],
        );
        let input = next_input(bus.next(wake_by), loader.as_ref()).await?;
        let now = Instant::now();
        match input {
            Input::Bus(Some(message)) => {
                let connected = handle_bus_message(core, loader.as_mut(), now, async |core| {
                    bus.handle(core, &message, now).await
                })
                .await?;
                if connected {
                    if available.replace(true) != Some(true) {
                        eprintln!("manager MPRIS: bus connected");
                    }
                    *backoff = CALL_LIMIT;
                }
            }
            Input::Bus(None) => {
                if let Some(loader) = loader.as_mut() {
                    loader.expire(&mut core.art, now);
                }
                for request in bus.expired(now) {
                    match request {
                        Request::List => bail!("D-Bus ListNames timed out"),
                        Request::Read {
                            next: Some(ticket), ..
                        } => bus.read(&core.players, ticket, 0).await?,
                        Request::Read {
                            ticket,
                            next: None,
                            retries,
                        } => core.read_timed_out(ticket, retries, now),
                        _ => {}
                    }
                }
            }
            Input::Art(reply) => {
                if let Some(loader) = loader.as_mut() {
                    loader.complete(reply, &mut core.art);
                    loader.expire(&mut core.art, now);
                }
            }
        }
        bus.resolve_names().await?;
        let now = Instant::now();
        if let Some(loader) = loader.as_mut() {
            loader.expire(&mut core.art, now);
        }
        if settle_by.is_some_and(|deadline| now >= deadline || bus.pending.is_empty()) {
            settle_by = None;
        }
        if settle_by.is_none() {
            if let Some(loader) = loader.as_mut() {
                loader.start_pending(&mut core.art, now);
            }
            core.publish(now, slot, wake);
        }
        for retry in core.poll_read_retries(now) {
            bus.read(&core.players, retry.ticket, retry.retries).await?;
        }
        if !bus.position_pending()
            && let Some(ticket) = core.poll_position(now)
        {
            bus.request(Request::Position(ticket)).await?;
        }
        // A ready stream must still let the outer stop future run.
        future::yield_now().await;
    }
}

async fn next_input(
    message: impl Future<Output = Result<Option<Message>>>,
    loader: Option<&ArtLoader>,
) -> Result<Input> {
    let bus = async { message.await.map(Input::Bus) };
    match loader.filter(|loader| loader.has_jobs()) {
        Some(loader) => {
            // Poll the bus first so a signal can invalidate a queued cover.
            future::or(bus, async { Ok(Input::Art(loader.reply().await)) }).await
        }
        None => bus.await,
    }
}

async fn handle_bus_message(
    core: &mut Core,
    loader: Option<&mut ArtLoader>,
    now: Instant,
    handle: impl AsyncFnOnce(&mut Core) -> Result<bool>,
) -> Result<bool> {
    // A selected message can invalidate a queued cover before it reaches the store.
    let connected = handle(core).await?;
    if let Some(loader) = loader {
        loader.expire(&mut core.art, now);
    }
    Ok(connected)
}

enum Input {
    Bus(Option<Message>),
    Art(ArtReply),
}

enum Request {
    List,
    Owner(String),
    Read {
        ticket: Read,
        next: Option<Read>,
        retries: usize,
    },
    Position(PositionRead),
}

struct Bus {
    connection: Connection,
    messages: MessageStream,
    list_serial: ListSerial,
    pending: HashMap<NonZeroU32, (Instant, Request)>,
    names: VecDeque<String>,
}

impl Bus {
    /// Returns whether the initial ListNames succeeded.
    async fn handle(&mut self, core: &mut Core, message: &Message, now: Instant) -> Result<bool> {
        if message.message_type() == Type::Signal {
            if let Some(ticket) = self.signal(core, message, now) {
                self.read(&core.players, ticket, 0).await?;
            }
        } else if matches!(message.message_type(), Type::MethodReturn | Type::Error)
            && let Some(request) = self.reply(message, now)
        {
            match request {
                Request::List => {
                    ensure!(
                        message.message_type() == Type::MethodReturn,
                        "D-Bus ListNames was refused"
                    );
                    let body = message.body();
                    let names = body
                        .deserialize::<Vec<&str>>()
                        .context("D-Bus ListNames reply")?;
                    let mut names = names.into_iter().filter(|name| mpris_name(name));
                    self.names
                        .extend(names.by_ref().take(MAX_NAMES).map(str::to_owned));
                    if names.next().is_some() {
                        log_limit(
                            &mut core.name_limit_logged,
                            "ignoring names beyond the MPRIS discovery limit",
                        );
                    }
                    return Ok(true);
                }
                Request::Owner(name) => {
                    let body = message.body();
                    if message.message_type() == Type::MethodReturn
                        && body.len() <= MAX_BUS_NAME_BYTES + 8
                        && let Ok(owner) = body.deserialize::<&str>()
                        && unique_owner(owner)
                        && let Some(ticket) =
                            core.event(Event::Enumerated { name: &name, owner }, now)
                    {
                        self.read(&core.players, ticket, 0).await?;
                    }
                }
                Request::Read {
                    next: Some(ticket), ..
                } => self.read(&core.players, ticket, 0).await?,
                Request::Read {
                    ticket,
                    next: None,
                    retries,
                } => handle_read_reply(core, ticket, retries, message, now),
                Request::Position(ticket) => {
                    let body = message.body();
                    if message.message_type() == Type::MethodReturn
                        && body.len() <= 16
                        && let Ok(Value::I64(value)) = body.deserialize::<Value<'_>>()
                        && let Some(position) = u64::try_from(value).ok().and_then(micros)
                    {
                        core.event(Event::PositionReply { ticket, position }, now);
                    }
                }
            }
        }
        Ok(false)
    }

    async fn request(&mut self, request: Request) -> Result<()> {
        let deadline = Instant::now() + CALL_LIMIT;
        let message = match &request {
            Request::List => Message::method_call(BUS_PATH, "ListNames")?
                .destination(BUS)?
                .interface(BUS)?
                .build(&())?,
            Request::Owner(name) => Message::method_call(BUS_PATH, "GetNameOwner")?
                .destination(BUS)?
                .interface(BUS)?
                .build(&(name.as_str(),))?,
            Request::Read { ticket, .. } => Message::method_call(PATH, "GetAll")?
                .destination(ticket.owner.as_str())?
                .interface(PROPERTIES)?
                .build(&(PLAYER,))?,
            Request::Position(ticket) => Message::method_call(PATH, "Get")?
                .destination(ticket.owner.as_str())?
                .interface(PROPERTIES)?
                .build(&(PLAYER, "Position"))?,
        };
        let serial = message.primary_header().serial_num();
        if matches!(request, Request::List) {
            // The reader can receive a reply as soon as the request reaches the bus.
            *self.list_serial.lock().expect("ListNames serial poisoned") = Some(serial);
        }
        future::or(async { Ok(self.connection.send(&message).await?) }, async {
            Timer::at(deadline).await;
            bail!("D-Bus method send timed out")
        })
        .await?;
        self.pending.insert(serial, (deadline, request));
        Ok(())
    }

    fn position_pending(&self) -> bool {
        self.pending
            .values()
            .any(|(_, request)| matches!(request, Request::Position(_)))
    }

    async fn next(&mut self, wake_by: Option<Instant>) -> Result<Option<Message>> {
        let deadline = self
            .pending
            .values()
            .map(|(deadline, _)| *deadline)
            .chain(wake_by)
            .min();
        let message = async {
            self.messages
                .next()
                .await
                .context("D-Bus stream ended")?
                .map(Some)
                .map_err(Into::into)
        };
        match deadline {
            Some(deadline) => {
                future::or(
                    async {
                        Timer::at(deadline).await;
                        Ok(None)
                    },
                    message,
                )
                .await
            }
            None => message.await,
        }
    }

    fn expired(&mut self, now: Instant) -> Vec<Request> {
        self.pending
            .extract_if(|_, (deadline, _)| *deadline <= now)
            .map(|(_, (_, request))| request)
            .collect()
    }

    async fn resolve_names(&mut self) -> Result<()> {
        if self.names.is_empty() {
            return Ok(());
        }
        let resolving = self
            .pending
            .values()
            .filter(|(_, request)| matches!(request, Request::Owner(_)))
            .count();
        for _ in resolving..MAX_PLAYERS {
            let Some(name) = self.names.pop_front() else {
                break;
            };
            self.request(Request::Owner(name)).await?;
        }
        Ok(())
    }

    async fn read(&mut self, players: &Players, mut ticket: Read, retries: usize) -> Result<()> {
        // Keep one outstanding read and at most one replacement per unique owner.
        for (_, request) in self.pending.values_mut() {
            if let Request::Read {
                ticket: current,
                next,
                ..
            } = request
                && current.owner == ticket.owner
            {
                // The replacement is the only reply that will be applied.
                ticket.carry_metadata_invalidation(next.as_ref().unwrap_or(current));
                *next = Some(ticket);
                return Ok(());
            }
        }
        players.mark_read_sent(&mut ticket);
        self.request(Request::Read {
            ticket,
            next: None,
            retries,
        })
        .await
    }

    fn reply(&mut self, message: &Message, now: Instant) -> Option<Request> {
        let header = message.header();
        let serial = header.reply_serial()?;
        let sender = header.sender()?.as_str();
        let (deadline, request) = self.pending.get(&serial)?;
        let accepted = match request {
            Request::List | Request::Owner(_) => sender == BUS,
            Request::Read { ticket, .. } => {
                sender == ticket.owner || (sender == BUS && message.message_type() == Type::Error)
            }
            Request::Position(ticket) => {
                *deadline >= now
                    && (sender == ticket.owner
                        || (sender == BUS && message.message_type() == Type::Error))
            }
        };
        if !accepted {
            return None;
        }
        if matches!(request, Request::List) {
            *self.list_serial.lock().expect("ListNames serial poisoned") = None;
        }
        self.pending.remove(&serial).map(|(_, request)| request)
    }

    fn signal(&mut self, core: &mut Core, message: &Message, now: Instant) -> Option<Read> {
        let header = message.header();
        let sender = header.sender()?.as_str();
        let body = message.body();
        match (header.interface()?.as_str(), header.member()?.as_str()) {
            (BUS, "NameOwnerChanged") if sender == BUS && header.path()?.as_str() == BUS_PATH => {
                if body.len() > 3 * (MAX_BUS_NAME_BYTES + 8) {
                    return None;
                }
                let (name, old, new) = body.deserialize::<(&str, &str, &str)>().ok()?;
                if !mpris_name(name)
                    || (!old.is_empty() && !unique_owner(old))
                    || (!new.is_empty() && !unique_owner(new))
                {
                    return None;
                }
                // A lookup from before this signal can report an obsolete owner.
                self.names.retain(|queued| queued != name);
                self.pending.retain(
                    |_, (_, request)| !matches!(request, Request::Owner(queued) if queued == name),
                );
                let ticket = core.event(
                    Event::OwnerChanged {
                        name,
                        new: (!new.is_empty()).then_some(new),
                    },
                    now,
                );
                if !old.is_empty() && core.players.name_count(old) == 0 {
                    self.pending.retain(|_, (_, request)| !matches!(request, Request::Read { ticket, .. } if ticket.owner == old));
                }
                ticket
            }
            (PROPERTIES, "PropertiesChanged")
                if header.path()?.as_str() == PATH && core.players.name_count(sender) > 0 =>
            {
                let (interface, values, invalidated) = body
                    .deserialize::<(&str, Properties<'_>, Vec<&str>)>()
                    .ok()?;
                if interface != PLAYER {
                    return None;
                }
                core.event(
                    Event::Changed {
                        owner: sender,
                        values: decode(&values),
                        invalidated: &invalidated,
                    },
                    now,
                )
            }
            (PLAYER, "Seeked")
                if header.path()?.as_str() == PATH && core.players.name_count(sender) > 0 =>
            {
                let position = micros(body.deserialize::<i64>().ok()?.try_into().ok()?)?;
                core.event(
                    Event::Seeked {
                        owner: sender,
                        position,
                    },
                    now,
                )
            }
            _ => None,
        }
    }
}

fn handle_read_reply(
    core: &mut Core,
    ticket: Read,
    retries: usize,
    message: &Message,
    now: Instant,
) {
    match message.message_type() {
        Type::MethodReturn => {
            if let Ok(values) = message.body().deserialize::<Properties<'_>>() {
                core.event(
                    Event::Reply {
                        ticket,
                        values: decode(&values),
                    },
                    now,
                );
            }
        }
        Type::Error => {
            if matches!(
                message.header().error_name().map(|name| name.as_str()),
                Some(
                    "org.freedesktop.DBus.Error.NoReply"
                        | "org.freedesktop.DBus.Error.Timeout"
                        | "org.freedesktop.DBus.Error.TimedOut"
                )
            ) {
                core.read_timed_out(ticket, retries, now);
            }
        }
        _ => {}
    }
}

fn mpris_name(name: &str) -> bool {
    name.len() <= MAX_BUS_NAME_BYTES
        && name
            .strip_prefix(MPRIS)
            .is_some_and(|suffix| suffix.starts_with('.') && suffix.len() > 1)
        && WellKnownName::try_from(name).is_ok()
}

fn unique_owner(name: &str) -> bool {
    name.len() <= MAX_BUS_NAME_BYTES && name.starts_with(':') && UniqueName::try_from(name).is_ok()
}

type Properties<'a> = HashMap<&'a str, Value<'a>>;

fn decode(values: &Properties<'_>) -> PlayerValues {
    let status = match values.get("PlaybackStatus").and_then(as_str) {
        Some("Playing") => Some(Playback::Playing),
        Some("Paused") => Some(Playback::Paused),
        Some("Stopped") => Some(Playback::Stopped),
        _ => None,
    };
    let metadata = match values.get("Metadata") {
        Some(Value::Dict(dict))
            if dict.signature() == &Signature::dict(Signature::Str, Signature::Variant) =>
        {
            let mut metadata = Metadata::default();
            for (key, value) in dict.iter() {
                let (Value::Str(key), Value::Value(value)) = (key, value) else {
                    continue;
                };
                match key.as_str() {
                    "mpris:trackid" => {
                        let id = match value.as_ref() {
                            Value::ObjectPath(path) => Some(path.as_str()),
                            value => as_str(value),
                        };
                        metadata.track_id = id.map(bounded_identity);
                    }
                    "mpris:artUrl" => {
                        metadata.art_url = as_str(value)
                            .filter(|url| url.len() <= MAX_ART_URL_BYTES)
                            .map(str::to_owned);
                    }
                    "xesam:title" => {
                        metadata.title = as_str(value).map_or_else(String::new, bounded_identity);
                    }
                    "xesam:artist" => {
                        metadata.artists = text_list(value);
                    }
                    "xesam:album" => {
                        metadata.album = as_str(value).map_or_else(String::new, bounded_text);
                    }
                    "xesam:albumArtist" => {
                        metadata.album_artists = text_list(value);
                    }
                    "xesam:genre" => {
                        metadata.genres = text_list(value);
                    }
                    "mpris:length" => {
                        metadata.length = match value.as_ref() {
                            Value::I64(value) => u64::try_from(*value).ok().and_then(micros),
                            Value::U64(value) => micros(*value),
                            _ => None,
                        };
                    }
                    _ => {}
                }
            }
            Some(metadata)
        }
        _ => None,
    };
    let position = match values.get("Position") {
        Some(Value::I64(value)) => u64::try_from(*value).ok().and_then(micros),
        _ => None,
    };
    let rate = match values.get("Rate") {
        Some(Value::F64(value)) => Some(*value),
        _ => None,
    };
    PlayerValues {
        status,
        metadata,
        position,
        rate,
    }
}

fn as_str<'a>(value: &'a Value<'_>) -> Option<&'a str> {
    match value {
        Value::Str(value) => Some(value.as_str()),
        _ => None,
    }
}

fn micros(value: u64) -> Option<Duration> {
    (value <= MAX_TIMELINE_MICROS).then_some(Duration::from_micros(value))
}

fn bounded_text(value: &str) -> String {
    media::sanitize(value.to_owned())
}

fn bounded_identity(value: &str) -> String {
    // Preserve the source identity beyond the visible text while bounding retained memory.
    value[..value.floor_char_boundary(4 * media::MAX_TEXT_BYTES)].to_owned()
}

fn text_list(value: &Value<'_>) -> Vec<String> {
    match value {
        Value::Str(value) => vec![bounded_text(value.as_str())],
        Value::Array(array) if array.element_signature() == &Signature::Str => {
            let mut result = Vec::new();
            let mut length = 0;
            for item in array.iter().filter_map(as_str) {
                let item = bounded_text(item);
                if !item.is_empty() {
                    length += item.len();
                    result.push(item);
                    if length >= media::MAX_TEXT_BYTES {
                        break;
                    }
                }
            }
            result
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
#[path = "../tests/media/mpris.rs"]
mod tests;
