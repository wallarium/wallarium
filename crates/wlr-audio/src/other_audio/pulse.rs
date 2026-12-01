//! The monitor owns its PulseAudio-compatible connection on the worker thread.

use super::{
    Snapshot,
    detector::{Hysteresis, StreamFacts, bounded_text, playing_streams},
};
use crate::{AudioError, OWNER_PROPERTY, pulse::Pulse};
use libpulse_binding::{
    callbacks::ListResult,
    context::{
        OwnedContextRequest, State,
        introspect::SinkInputInfo,
        subscribe::{Facility, InterestMaskSet, Operation as Event},
    },
    error::Code,
    operation::State as OperationState,
    proplist::{
        Proplist,
        properties::{APPLICATION_NAME, APPLICATION_PROCESS_ID, MEDIA_ROLE},
    },
    volume::Volume,
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque, btree_map::Entry},
    os::{fd::AsFd, unix::net::UnixStream},
    panic::{AssertUnwindSafe, catch_unwind},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::Waker,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_INPUTS: usize = 1024;
const RETRY: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub(super) struct Worker {
    latest: Arc<Mutex<Snapshot>>,
    stop: Arc<AtomicBool>,
    stop_writer: Option<UnixStream>,
    join: Option<JoinHandle<()>>,
}

impl Worker {
    pub(super) fn start(wake: Waker) -> Result<Self, AudioError> {
        let latest = Arc::new(Mutex::new(Snapshot {
            revision: 0,
            playing: None,
            watch: "starting",
            streams: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let published = Arc::clone(&latest);
        let stopped = Arc::clone(&stop);
        let (stop_reader, stop_writer) = UnixStream::pair()?;
        let join = thread::Builder::new()
            .name("other-audio".into())
            .spawn(move || run(&published, &stopped, &wake, &stop_reader))?;
        Ok(Self {
            latest,
            stop,
            stop_writer: Some(stop_writer),
            join: Some(join),
        })
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        self.latest
            .lock()
            .expect("other-audio snapshot lock poisoned")
            .clone()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Closing the peer makes the mainloop fd readable at EOF, even if
        // shutdown races with event registration or entry into poll.
        drop(self.stop_writer.take());
        if let Some(join) = self.join.take() {
            join.thread().unpark();
            let _ = join.join();
        }
    }
}

type Publish<'a> = &'a dyn Fn(Option<bool>, &'static str, Vec<super::PlayingStream>) -> bool;

fn run(latest: &Mutex<Snapshot>, stop: &AtomicBool, wake: &Waker, stop_reader: &UnixStream) {
    let publish = |playing, watch, streams| {
        let changed = latest
            .lock()
            .expect("other-audio snapshot lock poisoned")
            .update(playing, watch, streams);
        if changed {
            wake.wake_by_ref();
        }
        changed
    };
    let own_pid = std::process::id();
    let mut hysteresis = Hysteresis::default();
    while !stop.load(Ordering::Acquire) {
        let mut retry_at = Instant::now() + RETRY;
        let result = Pulse::connect(stop).and_then(|mut pulse| {
            // Keep the event registered through watch; stop_reader outlives it.
            let _stop_event = pulse.watch_stop_fd(stop_reader.as_fd())?;
            let callbacks = Rc::new(Callbacks::default());
            let result = watch(
                &mut pulse,
                stop,
                own_pid,
                &callbacks,
                &mut hysteresis,
                &publish,
            );
            pulse.context.set_subscribe_callback(None);
            retry_at = Instant::now() + RETRY;
            result
        });
        if stop.load(Ordering::Acquire) {
            break;
        }
        let disconnected = publish(
            hysteresis.observe(None, Instant::now()),
            "disconnected",
            Vec::new(),
        );
        if disconnected && let Err(error) = result {
            eprintln!("other-audio: disconnected: {error}");
        }
        while !stop.load(Ordering::Acquire) {
            let remaining = retry_at.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::park_timeout(remaining);
        }
    }
    publish(None, "stopped", Vec::new());
}

#[derive(Default)]
struct Inbox {
    events: VecDeque<(u32, Event)>,
    items: Vec<StreamFacts>,
    complete: Option<bool>,
    overflowed: bool,
}

impl Inbox {
    fn event(&mut self, index: u32, event: Event) {
        if self.overflowed {
            return;
        }
        if let Some((_, pending)) = self.events.iter_mut().find(|(id, _)| *id == index) {
            // New and Removed invalidate older facts even if Changed follows them.
            if event != Event::Changed {
                *pending = event;
            }
        } else if self.events.len() < MAX_INPUTS {
            self.events.push_back((index, event));
        } else {
            self.overflowed = true;
        }
    }

    fn sink_input(&mut self, result: ListResult<&SinkInputInfo<'_>>) {
        match result {
            ListResult::Item(info) if self.items.len() < MAX_INPUTS => {
                self.items.push(stream_facts(info));
            }
            ListResult::Item(_) => self.overflowed = true,
            ListResult::End => self.complete = Some(true),
            ListResult::Error => self.complete = Some(false),
        }
    }
}

#[derive(Default)]
struct Callbacks {
    inbox: RefCell<Inbox>,
    panicked: Cell<bool>,
}

impl Callbacks {
    fn record(&self, update: impl FnOnce(&mut Inbox)) {
        if let Err(payload) =
            catch_unwind(AssertUnwindSafe(|| update(&mut self.inbox.borrow_mut())))
        {
            self.panicked.set(true);
            // A panic payload may also panic during destruction inside the C callback.
            std::mem::forget(payload);
        }
    }

    fn check(&self) -> Result<(), AudioError> {
        if self.panicked.get() || self.inbox.borrow().overflowed {
            return Err(AudioError::Backend(
                "other-audio callback failed or exceeded inventory bounds".into(),
            ));
        }
        Ok(())
    }
}

fn property<'a>(properties: &'a Proplist, key: &str) -> Option<&'a str> {
    let bytes = properties.get(key)?.strip_suffix(&[0])?;
    std::str::from_utf8(bytes).ok()
}

fn stream_facts(info: &SinkInputInfo<'_>) -> StreamFacts {
    let properties = &info.proplist;
    StreamFacts {
        index: info.index,
        // PulseAudio's protocol module can own a regular client stream.
        client: info.client,
        corked: info.corked,
        muted: info.mute,
        audible_volume: info.has_volume && info.volume.avg() > Volume::MUTED,
        engine_owned: properties.contains(OWNER_PROPERTY) == Some(true),
        pid: property(properties, APPLICATION_PROCESS_ID).and_then(|pid| pid.parse().ok()),
        name: property(properties, APPLICATION_NAME).map(bounded_text),
        media_role: property(properties, MEDIA_ROLE).map(bounded_text),
    }
}

struct Pending<F> {
    operation: OwnedContextRequest<F>,
    deadline: Instant,
}

impl<F> Pending<F> {
    fn start(
        pulse: &Pulse,
        operation: Option<OwnedContextRequest<F>>,
        request: &str,
    ) -> Result<Self, AudioError> {
        let operation = operation.ok_or_else(|| {
            AudioError::Backend(format!(
                "starting Pulse {request}: {}",
                pulse.context.errno()
            ))
        })?;
        Ok(Self {
            operation,
            deadline: Instant::now() + REQUEST_TIMEOUT,
        })
    }

    fn running(&self) -> bool {
        self.operation.get_state() == OperationState::Running
    }

    fn wait(&self, pulse: &mut Pulse, stop: &AtomicBool) -> Result<(), AudioError> {
        while self.running() {
            check_connection(pulse, stop)?;
            pulse.wait_for_events(wait_time(Instant::now(), None, Some(self.deadline))?)?;
        }
        check_connection(pulse, stop)
    }
}

fn check_connection(pulse: &Pulse, stop: &AtomicBool) -> Result<(), AudioError> {
    if stop.load(Ordering::Acquire) {
        return Err(AudioError::Backend(
            "other-audio observation stopped".into(),
        ));
    }
    let state = pulse.context.get_state();
    if state != State::Ready {
        return Err(AudioError::Backend(format!(
            "Pulse connection {state:?}: {}",
            pulse.context.errno()
        )));
    }
    Ok(())
}

fn wait_time(
    now: Instant,
    hysteresis: Option<Instant>,
    request: Option<Instant>,
) -> Result<Option<Duration>, AudioError> {
    if request.is_some_and(|deadline| now >= deadline) {
        return Err(AudioError::Timeout("querying Pulse sink inputs"));
    }
    Ok(hysteresis
        .into_iter()
        .chain(request)
        .map(|deadline| deadline.saturating_duration_since(now))
        .min())
}

fn request_inputs(
    pulse: &Pulse,
    callbacks: &Rc<Callbacks>,
    index: Option<u32>,
) -> Result<Pending<impl FnMut(ListResult<&SinkInputInfo<'_>>) + use<>>, AudioError> {
    let callbacks = Rc::clone(callbacks);
    let receive = move |result: ListResult<&SinkInputInfo<'_>>| {
        callbacks.record(|inbox| inbox.sink_input(result));
    };
    #[expect(
        unsafe_code,
        reason = "Thread-confined owned Pulse sink-input requests"
    )]
    let operation = {
        // SAFETY: the watch thread owns the standard mainloop and serializes
        // dispatch and guard access and teardown outside callbacks. The callback
        // only updates its local inbox. Requests drop before Pulse, even on unwind.
        unsafe {
            match index {
                Some(index) => pulse
                    .context
                    .get_sink_input_info_owned_local(index, receive),
                None => pulse.context.get_sink_input_info_list_owned_local(receive),
            }
        }
    };
    Pending::start(pulse, operation, "sink-input query")
}

fn initial_inventory(
    pulse: &mut Pulse,
    stop: &AtomicBool,
    callbacks: &Rc<Callbacks>,
) -> Result<Inventory, AudioError> {
    let events = Rc::clone(callbacks);
    pulse
        .context
        .set_subscribe_callback(Some(Box::new(move |facility, operation, index| {
            events.record(|inbox| {
                if let (Some(Facility::SinkInput), Some(event)) = (facility, operation) {
                    inbox.event(index, event);
                }
            });
        })));
    #[expect(
        unsafe_code,
        reason = "Thread-confined owned Pulse subscription request"
    )]
    let operation = {
        // SAFETY: registration, dispatch and guard access/teardown are serialized
        // on the watch thread. The acknowledgement only updates binding-owned
        // state. The mainloop lives through guard and context destruction.
        unsafe {
            pulse
                .context
                .subscribe_owned_local(InterestMaskSet::SINK_INPUT)
        }
    };
    let subscribe = Pending::start(pulse, operation, "sink-input subscription")?;
    subscribe.wait(pulse, stop)?;
    let subscribed = subscribe.operation.completion();
    drop(subscribe);
    callbacks.check()?;
    if subscribed != Some(true) {
        return Err(AudioError::Backend(format!(
            "Pulse sink-input subscription failed: {}",
            pulse.context.errno()
        )));
    }

    let list = request_inputs(pulse, callbacks, None)?;
    list.wait(pulse, stop)?;
    drop(list);
    callbacks.check()?;
    let mut inbox = callbacks.inbox.borrow_mut();
    if inbox.complete.take() != Some(true) {
        return Err(AudioError::Backend(format!(
            "listing Pulse sink inputs failed: {}",
            pulse.context.errno()
        )));
    }
    Ok(Inventory {
        facts: inbox
            .items
            .drain(..)
            .map(|facts| (facts.index, facts))
            .collect(),
        ..Inventory::default()
    })
}

struct Refresh<F> {
    index: u32,
    valid: bool,
    request: Pending<F>,
}

#[derive(Default)]
struct Inventory {
    facts: BTreeMap<u32, StreamFacts>,
    dirty: VecDeque<u32>,
}

impl Inventory {
    fn apply_changes<F>(
        &mut self,
        inbox: &mut Inbox,
        refresh: &mut Option<Refresh<F>>,
    ) -> Result<bool, AudioError> {
        let mut changed = false;
        for (index, event) in inbox.events.drain(..) {
            if event != Event::Changed {
                changed |= self.facts.remove(&index).is_some();
                if let Some(refresh) = refresh.as_mut().filter(|query| query.index == index) {
                    refresh.valid = false;
                }
            }
            if event == Event::Removed {
                self.dirty.retain(|id| *id != index);
            } else if !self.dirty.contains(&index) {
                if self.dirty.len() == MAX_INPUTS {
                    return Err(AudioError::Backend(
                        "too many pending Pulse sink inputs".into(),
                    ));
                }
                self.dirty.push_back(index);
            }
        }
        Ok(changed)
    }

    fn insert(&mut self, facts: StreamFacts) -> Result<bool, AudioError> {
        let full = self.facts.len() == MAX_INPUTS;
        match self.facts.entry(facts.index) {
            Entry::Occupied(mut current) => {
                if current.get() == &facts {
                    return Ok(false);
                }
                current.insert(facts);
            }
            Entry::Vacant(_) if full => {
                return Err(AudioError::Backend("too many Pulse sink inputs".into()));
            }
            Entry::Vacant(entry) => {
                entry.insert(facts);
            }
        }
        Ok(true)
    }
}

fn finish_refresh<F>(
    inventory: &mut Inventory,
    refresh: Refresh<F>,
    inbox: &mut Inbox,
    pulse: &Pulse,
) -> Result<bool, AudioError> {
    let complete = inbox.complete.take();
    let facts = inbox.items.pop();
    if !inbox.items.is_empty() {
        return Err(AudioError::Backend(
            "unexpected Pulse sink-input reply".into(),
        ));
    }
    match complete {
        Some(true) if refresh.valid => match facts {
            Some(facts) if facts.index == refresh.index => inventory.insert(facts),
            None => Ok(inventory.facts.remove(&refresh.index).is_some()),
            Some(_) => Err(AudioError::Backend("wrong Pulse sink-input index".into())),
        },
        Some(true) => Ok(false),
        Some(false) if pulse.context.errno().0.unsigned_abs() == Code::NoEntity as u32 => {
            // A sink input can disappear between its notification and the lookup.
            Ok(refresh.valid && inventory.facts.remove(&refresh.index).is_some())
        }
        _ => Err(AudioError::Backend(format!(
            "querying Pulse sink input {} failed: {}",
            refresh.index,
            pulse.context.errno()
        ))),
    }
}

fn watch(
    pulse: &mut Pulse,
    stop: &AtomicBool,
    own_pid: u32,
    callbacks: &Rc<Callbacks>,
    hysteresis: &mut Hysteresis,
    publish: Publish<'_>,
) -> Result<(), AudioError> {
    // Subscribe before enumerating so changes during startup are replayed against the list.
    let mut inventory = initial_inventory(pulse, stop, callbacks)?;
    let mut refresh: Option<Refresh<_>> = None;
    let mut changed = true;
    loop {
        check_connection(pulse, stop)?;
        callbacks.check()?;
        {
            let mut inbox = callbacks.inbox.borrow_mut();
            changed |= inventory.apply_changes(&mut inbox, &mut refresh)?;
            if refresh
                .as_ref()
                .is_some_and(|query| !query.request.running())
                && let Some(query) = refresh.take()
            {
                changed |= finish_refresh(&mut inventory, query, &mut inbox, pulse)?;
            }
        }
        let now = Instant::now();
        if changed
            || hysteresis
                .deadline()
                .is_some_and(|deadline| now >= deadline)
        {
            let streams = playing_streams(&inventory.facts, own_pid);
            let playing = hysteresis.observe(Some(!streams.is_empty()), now);
            publish(playing, "connected", streams);
            changed = false;
        }
        if refresh.is_none()
            && let Some(index) = inventory.dirty.pop_front()
        {
            refresh = Some(Refresh {
                index,
                valid: true,
                request: request_inputs(pulse, callbacks, Some(index))?,
            });
        }
        let request_deadline = refresh.as_ref().map(|query| query.request.deadline);
        pulse.wait_for_events(wait_time(
            Instant::now(),
            hysteresis.deadline(),
            request_deadline,
        )?)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libpulse_binding::{
        channelmap, format, sample, time::MicroSeconds, volume::ChannelVolumes,
    };

    fn module_owned_input(client: Option<u32>) -> SinkInputInfo<'static> {
        let mut volume = ChannelVolumes::default();
        volume.set(2, Volume::NORMAL);
        SinkInputInfo {
            index: 1,
            name: None,
            owner_module: Some(10),
            client,
            sink: 0,
            sample_spec: sample::Spec {
                format: sample::Format::S16le,
                rate: 48_000,
                channels: 2,
            },
            channel_map: channelmap::Map::default(),
            volume,
            buffer_usec: MicroSeconds(0),
            sink_usec: MicroSeconds(0),
            resample_method: None,
            driver: None,
            mute: false,
            proplist: Proplist::new().unwrap(),
            corked: false,
            has_volume: true,
            volume_writable: true,
            format: format::Info::new().unwrap(),
        }
    }

    #[test]
    fn client_of_protocol_module_plays_after_attack() {
        let facts = stream_facts(&module_owned_input(Some(7)));
        let streams = BTreeMap::from([(facts.index, facts)]);
        let playing = !playing_streams(&streams, 42).is_empty();
        let mut hysteresis = Hysteresis::default();
        let now = Instant::now();
        assert_eq!(hysteresis.observe(Some(playing), now), Some(false));
        assert_eq!(
            hysteresis.observe(Some(playing), now + Duration::from_secs(1)),
            Some(true)
        );
    }

    #[test]
    fn module_routing_without_client_does_not_play() {
        let facts = stream_facts(&module_owned_input(None));
        let streams = BTreeMap::from([(facts.index, facts)]);
        assert!(playing_streams(&streams, 42).is_empty());
    }

    #[test]
    fn wait_uses_only_hysteresis_and_request_deadlines() {
        let now = Instant::now();
        let soon = now + Duration::from_millis(10);
        let later = now + Duration::from_millis(25);
        let very_late = now + Duration::from_secs(5);
        assert_eq!(
            wait_time(now, Some(soon), Some(later)).unwrap(),
            Some(soon - now)
        );
        assert_eq!(
            wait_time(now, Some(later), Some(soon)).unwrap(),
            Some(soon - now)
        );
        assert_eq!(
            wait_time(now, Some(very_late), None).unwrap(),
            Some(very_late - now)
        );
        assert_eq!(wait_time(now, None, None).unwrap(), None);
        assert!(matches!(
            wait_time(now, None, Some(now)),
            Err(AudioError::Timeout(_))
        ));
    }

    #[test]
    fn subscription_events_preserve_identity_changes_and_bound_the_queue() {
        let mut inbox = Inbox::default();
        inbox.event(7, Event::Changed);
        inbox.event(7, Event::Removed);
        inbox.event(7, Event::New);
        inbox.event(7, Event::Changed);
        assert_eq!(inbox.events, [(7, Event::New)]);
        inbox.event(7, Event::Removed);
        assert_eq!(inbox.events, [(7, Event::Removed)]);

        for index in 8..(8 + MAX_INPUTS as u32) {
            inbox.event(index, Event::New);
        }
        assert_eq!(inbox.events.len(), MAX_INPUTS);
        assert!(inbox.overflowed);
    }
}
