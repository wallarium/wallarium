//! Bounded particle event graph (natural death, birth spawn, birth follow).
//! Runtime slots are preallocated, never queued on overflow.
use super::*;
use std::ops::Range;
use wlr_content::ParticleEventTrigger;

const MAX_RUNTIME_NODES: usize = 4096;
const MAX_AGGREGATE_PARTICLES: u64 = wlr_content::PARTICLE_MAX_EVENT_SLOTS;
const EVENT_DOMAIN: u64 = 0xd1ed_5eed_a61f_029b;
const BIRTH_EVENT_DOMAIN: u64 = 0x6a09_e667_f3bc_c909;

pub(super) struct Plan<'a> {
    pub templates: Vec<&'a ParticleSystem>,
    pub roots: Vec<Range<usize>>,
    nodes: Vec<Node>,
    records: Vec<Record>,
    slots: Vec<Slot>,
}
#[derive(Debug)]
struct Node {
    owner: Option<usize>,
    records: Vec<usize>,
}
#[derive(Debug)]
struct Record {
    trigger: ParticleEventTrigger,
    probability: f32,
    slots: Vec<usize>,
}
#[derive(Debug)]
struct Slot {
    /// Node whose particle events admit this slot.
    parent: usize,
    direct: Vec<usize>,
    nodes: Range<usize>,
    descendants: Range<usize>,
    /// Only finite bursts and no nested records: the slot's whole life is
    /// fixed at admission (decision `particles/shared-limits-frame-budget`).
    leaf: bool,
    active: Option<Spawn>,
}
#[derive(Debug, Clone, Copy)]
struct Spawn {
    at: Duration,
    offset: [f32; 3],
    order: u64,
    /// `eventfollow`: the parent particle the slot moves with until its death.
    follow: Option<Followed>,
    /// Leaf slots: the instant the last burst particle expires (the slot is
    /// free at and after it), so admission needs no intermediate snapshot.
    free_at: Option<Duration>,
}
#[derive(Debug, Clone, Copy)]
struct Followed {
    birth: u64,
    born: Duration,
    /// Parent clock origin (its own spawn time) and absolute natural death.
    origin: Duration,
    death: Duration,
}
#[derive(Debug, Clone, Copy)]
struct Event {
    at: Duration,
    birth: u64,
    born: Duration,
    trigger_birth: bool,
}

fn input(message: &str) -> RenderError {
    RenderError::Input(message.into())
}
impl<'a> Plan<'a> {
    pub fn new(systems: &'a [ParticleSystem]) -> Result<Self, RenderError> {
        let mut counts = (0usize, 0u64, 0usize);
        fn check(
            systems: &[ParticleSystem],
            weight: u64,
            depth: usize,
            trigger: Option<ParticleEventTrigger>,
            counts: &mut (usize, u64, usize),
        ) -> Result<(), RenderError> {
            let child = trigger.is_some();
            if depth > 8 || systems.len() > MAX_SYSTEMS {
                return Err(input("event child tree exceeds depth/template bounds"));
            }
            for system in systems {
                counts.2 = counts
                    .2
                    .checked_add(1)
                    .filter(|n| *n <= MAX_SYSTEMS)
                    .ok_or_else(|| input("event authored templates exceed64"))?;
                if !(1..=MAX_PARTICLES).contains(&system.max_count)
                    || system
                        .emission_burst
                        .is_some_and(|count| count == 0 || count > MAX_PARTICLES)
                {
                    return Err(input("invalid event capacity/burst"));
                }
                // A continuous child (decisions `particles/eventfollow-continuous-child`, `particles/eventspawn-continuous-child`) emits only while its
                // parent particle lives and owns no further event records; a
                // spawn child alone may be prewarmed.
                let continuous = matches!(
                    trigger,
                    Some(ParticleEventTrigger::Follow | ParticleEventTrigger::Spawn)
                ) && system.emission_burst.is_none()
                    && system.rate > 0.
                    && system.event_children.is_empty();
                let prewarm_ok = system.start_time == 0.
                    || (continuous
                        && trigger == Some(ParticleEventTrigger::Spawn)
                        && (0. ..=1.).contains(&system.start_time));
                let burst = system.emission_burst.is_some() && system.rate == 0.;
                if child && (!prewarm_ok || !(burst || continuous)) {
                    return Err(input(
                        "event child requires finite instantaneous zero-rate or continuous follow profile",
                    ));
                }
                if !child && system.emission_burst.is_some() {
                    return Err(input("burst emission outside event child"));
                }
                if system.emission_burst.is_some()
                    && system
                        .event_children
                        .iter()
                        .any(|record| record.trigger != ParticleEventTrigger::Death)
                {
                    return Err(input("birth events require a continuous parent emitter"));
                }
                if system.event_children.len() > MAX_SYSTEMS {
                    return Err(input("event child records exceed64"));
                }
                counts.0 = counts
                    .0
                    .checked_add(
                        usize::try_from(weight).map_err(|_| input("event slot count overflow"))?,
                    )
                    .filter(|n| *n <= MAX_RUNTIME_NODES)
                    .ok_or_else(|| input("event runtime nodes exceed4096"))?;
                counts.1 = counts
                    .1
                    .checked_add(
                        weight
                            .checked_mul(u64::from(system.max_count))
                            .ok_or_else(|| input("event particle count overflow"))?,
                    )
                    .filter(|n| *n <= MAX_AGGREGATE_PARTICLES)
                    .ok_or_else(|| input("event aggregate particle capacity exceeds1048576"))?;
                for record in &system.event_children {
                    if !record.probability.is_finite()
                        || !(0. ..=1.).contains(&record.probability)
                        || !(1..=1024).contains(&record.max_count)
                        || record.systems.is_empty()
                    {
                        return Err(input(
                            "invalid event probability/concurrent count/empty child",
                        ));
                    }
                    let next = weight
                        .checked_mul(u64::from(record.max_count))
                        .ok_or_else(|| input("event concurrent slot product overflow"))?;
                    check(
                        &record.systems,
                        next,
                        depth + 1,
                        Some(record.trigger),
                        counts,
                    )?;
                }
            }
            Ok(())
        }
        check(systems, 1, 0, None, &mut counts)?;
        let mut plan = Self {
            templates: Vec::with_capacity(counts.0),
            roots: Vec::with_capacity(systems.len()),
            nodes: Vec::with_capacity(counts.0),
            records: Vec::new(),
            slots: Vec::new(),
        };
        for system in systems {
            let start = plan.nodes.len();
            plan.add(system, None);
            plan.roots.push(start..plan.nodes.len());
        }
        Ok(plan)
    }
    fn add(&mut self, system: &'a ParticleSystem, owner: Option<usize>) -> usize {
        let node = self.nodes.len();
        self.templates.push(system);
        self.nodes.push(Node {
            owner,
            records: Vec::new(),
        });
        for child in &system.event_children {
            let record = self.records.len();
            self.records.push(Record {
                trigger: child.trigger,
                probability: child.probability,
                slots: Vec::with_capacity(child.max_count as usize),
            });
            self.nodes[node].records.push(record);
            for _ in 0..child.max_count {
                let slot = self.slots.len();
                let first_node = self.nodes.len();
                self.slots.push(Slot {
                    parent: node,
                    direct: Vec::new(),
                    nodes: 0..0,
                    descendants: 0..0,
                    leaf: false,
                    active: None,
                });
                self.records[record].slots.push(slot);
                let mut direct = Vec::with_capacity(child.systems.len());
                for system in &child.systems {
                    direct.push(self.add(system, Some(slot)));
                }
                self.slots[slot].direct = direct;
                self.slots[slot].nodes = first_node..self.nodes.len();
                self.slots[slot].descendants = slot + 1..self.slots.len();
                self.slots[slot].leaf = self.slots[slot].descendants.is_empty()
                    && child
                        .systems
                        .iter()
                        .all(|system| system.emission_burst.is_some());
            }
        }
        node
    }
    pub fn finish(self) -> Runtime {
        Runtime {
            roots: self.roots,
            follow_ticks: vec![0; self.nodes.len()],
            offsets: vec![[0.; 3]; self.nodes.len()],
            nodes: self.nodes,
            records: self.records,
            slots: self.slots,
            last: None,
            frames: Vec::new(),
            spare_frames: Vec::new(),
            work: 0,
            order: Vec::new(),
            sequence: 0,
        }
    }
}

#[derive(Debug)]
pub(super) struct Runtime {
    pub roots: Vec<Range<usize>>,
    /// Continuous `eventfollow` nodes: next emission tick (local `k / rate`)
    /// still to be placed at the parent's position of that instant.
    follow_ticks: Vec<u64>,
    /// Current placement offset of each node (spawn or followed position).
    offsets: Vec<[f32; 3]>,
    nodes: Vec<Node>,
    records: Vec<Record>,
    slots: Vec<Slot>,
    last: Option<Duration>,
    frames: Vec<Snapshot>,
    /// Allocation of the last returned frame list (see [`Runtime::recycle`]).
    spare_frames: Vec<Snapshot>,
    work: usize,
    pub order: Vec<usize>,
    sequence: u64,
}
impl Runtime {
    fn charge(&mut self, amount: usize) -> Result<(), RenderError> {
        charge(&mut self.work, amount)
    }
    pub fn reset(&mut self, draws: &mut [&mut EventState]) {
        for slot in &mut self.slots {
            slot.active = None;
        }
        for draw in draws {
            if draw.simulation.pool.is_some() {
                draw.simulation.pool = Some(EmissionPool::default());
            }
            draw.simulation.pending_deaths.clear();
            draw.simulation.pending_births.clear();
            draw.simulation.event_clock = None;
            draw.simulation.continuous_time = None;
            if let Some(state) = &mut draw.simulation.worldspace {
                state.reset();
            }
            if let Some(field) = &mut draw.simulation.turbulence {
                field.reset();
            }
            draw.simulation.burst_finished = false;
            draw.params.model = draw.base_model;
        }
        self.frames.clear();
        self.offsets.fill([0.; 3]);
        self.order.clear();
        self.sequence = 0;
        self.last = None;
    }
    pub fn prepare(
        &mut self,
        draws: &mut [&mut EventState],
        atlases: &[atlas::Draw],
        time: Duration,
    ) -> Result<Vec<Snapshot>, RenderError> {
        if self.last.is_some_and(|previous| time < previous) {
            self.reset(draws);
        }
        self.work = 0;
        self.frames = std::mem::take(&mut self.spare_frames);
        self.frames.clear();
        self.frames.resize_with(draws.len(), Snapshot::default);
        let result = (|| {
            for root in 0..self.roots.len() {
                let node = self.roots[root].start;
                let target = draws[node]
                    .simulation
                    .clock(time)
                    .checked_add(Duration::from_secs_f32(draws[node].simulation.start_time))
                    .ok_or_else(|| input("event prewarm clock overflow"))?;
                self.advance_node(node, target, draws, atlases)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            self.reset(draws);
            return Err(error);
        }
        self.order.clear();
        for root in 0..self.roots.len() {
            self.order_node(self.roots[root].start);
        }
        self.last = Some(time);
        Ok(std::mem::take(&mut self.frames))
    }
    /// Returns a drained frame list from [`Runtime::prepare`] for reuse.
    pub fn recycle(&mut self, frames: Vec<Snapshot>) {
        self.spare_frames = frames;
    }
    fn order_node(&mut self, node: usize) {
        self.order.push(node);
        for ordinal in 0..self.nodes[node].records.len() {
            let record = self.nodes[node].records[ordinal];
            let mut active: Vec<_> = self.records[record]
                .slots
                .iter()
                .copied()
                .filter(|slot| self.slots[*slot].active.is_some())
                .collect();
            active.sort_unstable_by_key(|slot| {
                self.slots[*slot].active.expect("selected live slot").order
            });
            for slot in active {
                for ordinal in 0..self.slots[slot].direct.len() {
                    let child = self.slots[slot].direct[ordinal];
                    self.order_node(child);
                }
            }
        }
    }
    /// The slot's placement at `target`: fixed spawn offset, or the followed
    /// parent particle's position (frozen at its natural death).
    fn current_offset(
        &mut self,
        owner: Option<usize>,
        spawn: Option<Spawn>,
        target: Duration,
        draws: &mut [&mut EventState],
    ) -> Result<[f32; 3], RenderError> {
        let Some(spawn) = spawn else {
            return Ok([0.; 3]);
        };
        let (Some(owner), Some(follow)) = (owner, spawn.follow) else {
            return Ok(spawn.offset);
        };
        let parent = self.slots[owner].parent;
        let age = target
            .min(follow.death)
            .checked_sub(follow.origin)
            .and_then(|local| local.checked_sub(follow.born))
            .ok_or_else(|| input("event follow clock before parent birth"))?;
        self.charge(1)?;
        let state = draws[parent]
            .simulation
            .sample_state(follow.birth, follow.born, age, false, &mut self.work)?
            .ok_or_else(|| input("invalid followed parent particle state"))?;
        particle_offset(draws[parent], self.offsets[parent], &state)
    }
    fn place(
        &mut self,
        node: usize,
        offset: [f32; 3],
        draws: &mut [&mut EventState],
    ) -> Result<(), RenderError> {
        let draw = &mut draws[node];
        draw.params.model = draw.base_model;
        for (axis, offset) in offset.into_iter().enumerate() {
            let value = draw.base_model[3][axis] + offset;
            if !value.is_finite() || value.abs() > 1_000_000. {
                return Err(input("event frozen placement outside affine bounds"));
            }
            draw.params.model[3][axis] = value;
        }
        self.offsets[node] = offset;
        Ok(())
    }
    fn advance_node(
        &mut self,
        node: usize,
        target: Duration,
        draws: &mut [&mut EventState],
        atlases: &[atlas::Draw],
    ) -> Result<(), RenderError> {
        self.charge(1 + draws[node].simulation.max_count as usize)?;
        let owner = self.nodes[node].owner;
        let spawn = owner.and_then(|owner| self.slots[owner].active);
        if owner.is_some() && spawn.is_none() {
            return Ok(());
        }
        let start = spawn.map_or(Duration::ZERO, |spawn| spawn.at);
        let local = target
            .checked_sub(start)
            .ok_or_else(|| input("event child clock before spawn"))?;
        let time = if spawn.is_none() {
            local
                .checked_sub(Duration::from_secs_f32(draws[node].simulation.start_time))
                .ok_or_else(|| input("event root before prewarm"))?
        } else {
            // A prewarmed continuous spawn child (decision `particles/eventspawn-continuous-child`) started its
            // clock before the admission; every other child has none.
            local
                .checked_add(Duration::from_secs_f32(draws[node].simulation.start_time))
                .ok_or_else(|| input("event child prewarm overflow"))?
        };
        if let Some(spawn) = spawn
            && spawn.follow.is_some()
            && draws[node].simulation.emission_burst.is_none()
        {
            self.place_follow_births(node, spawn, time, draws, atlases)?;
        }
        let current = self.current_offset(owner, spawn, target, draws)?;
        self.place(node, current, draws)?;
        let draw = &mut draws[node];
        draw.simulation.set_model(draw.params.model)?;
        let playback = draw.atlas.map(|index| &atlases[index].playback);
        // Event graph slots retain the established uncached solve/storage path.
        draw.simulation.allow_birth_cache = false;
        self.frames[node] =
            draw.simulation
                .snapshot_with_atlas_budget(time, playback, &mut self.work)?;
        let mut deaths = std::mem::take(&mut draw.simulation.pending_deaths);
        let mut births = std::mem::take(&mut draw.simulation.pending_births);
        let mut events: Vec<Event> = deaths
            .iter()
            .map(|death| (death, false))
            .chain(births.iter().map(|birth| (birth, true)))
            .map(|(event, trigger_birth)| Event {
                at: event.at,
                birth: event.birth,
                born: event.born,
                trigger_birth,
            })
            .collect();
        events.sort_unstable_by_key(|event| (event.at, event.birth, event.trigger_birth));
        for event in &events {
            self.charge(1)?;
            let at = start
                .checked_add(event.at)
                .ok_or_else(|| input("event particle timestamp overflow"))?;
            let endpoint = draws[node]
                .simulation
                .sample_state(
                    event.birth,
                    event.born,
                    event.at - event.born,
                    false,
                    &mut self.work,
                )?
                .ok_or_else(|| input("invalid exact particle event endpoint"))?;
            let offset = particle_offset(draws[node], current, &endpoint)?;
            for ordinal in 0..self.nodes[node].records.len() {
                let record = self.nodes[node].records[ordinal];
                let trigger = self.records[record].trigger;
                if event.trigger_birth == (trigger == ParticleEventTrigger::Death) {
                    continue;
                }
                self.advance_record(record, at, draws, atlases, false)?;
                // Separate event RNG domain; no parent/child initialization draw is consumed.
                let seed = draws[node].simulation.seed
                    ^ EVENT_DOMAIN
                    ^ if event.trigger_birth {
                        BIRTH_EVENT_DOMAIN
                    } else {
                        0
                    }
                    ^ event.birth.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                    ^ (ordinal as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                if Random(seed).unit() >= self.records[record].probability {
                    continue;
                }
                let free = self.records[record]
                    .slots
                    .iter()
                    .copied()
                    .find(|slot| self.slots[*slot].active.is_none());
                let Some(slot) = free else { continue }; // Capacity drops are not queued.
                self.sequence = self
                    .sequence
                    .checked_add(1)
                    .ok_or_else(|| input("event admission sequence overflow"))?;
                let follow = if trigger == ParticleEventTrigger::Follow {
                    let simulation = &draws[node].simulation;
                    let life = simulation
                        .lifetime_law()
                        .draw(&mut random_for_birth(simulation.seed, event.birth));
                    Some(Followed {
                        birth: event.birth,
                        born: event.born,
                        origin: start,
                        death: start
                            .checked_add(event.born)
                            .and_then(|born| born.checked_add(Duration::from_secs_f32(life)))
                            .ok_or_else(|| input("event follow death overflow"))?,
                    })
                } else {
                    None
                };
                // A continuous child emits only while its parent lives: the
                // follow record knows that death; a spawn record draws it the
                // same way (decision `particles/eventspawn-continuous-child`).
                let parent_death = match (follow, trigger) {
                    (Some(follow), _) => Some(follow.death),
                    (None, ParticleEventTrigger::Spawn) => {
                        let simulation = &draws[node].simulation;
                        let life = simulation
                            .lifetime_law()
                            .draw(&mut random_for_birth(simulation.seed, event.birth));
                        Some(
                            start
                                .checked_add(event.born)
                                .and_then(|born| born.checked_add(Duration::from_secs_f32(life)))
                                .ok_or_else(|| input("event spawn death overflow"))?,
                        )
                    }
                    (None, _) => None,
                };
                let window = parent_death
                    .map(|death| {
                        death
                            .checked_sub(at)
                            .ok_or_else(|| input("event parent death before spawn"))
                    })
                    .transpose()?;
                let first = self.slots[slot].nodes.start;
                for index in self.slots[slot].nodes.clone() {
                    let draw = &mut draws[index];
                    draw.simulation.seed = seed.wrapping_add((index - first) as u64);
                    draw.simulation.source_origin = at;
                    draw.simulation.continuous_time = None;
                    if let Some(state) = &mut draw.simulation.worldspace {
                        state.reset();
                    }
                    if let Some(field) = &mut draw.simulation.turbulence {
                        field.reseed(draw.simulation.seed);
                    }
                    draw.simulation.event_clock = None;
                    draw.simulation.burst_finished = false;
                    draw.simulation.pending_deaths.clear();
                    draw.simulation.pending_births.clear();
                    if draw.simulation.emission_burst.is_none() {
                        // Windowed emission needs the stateful pool path; the
                        // window is in the child's (prewarmed) clock.
                        let prewarm = Duration::from_secs_f32(draw.simulation.start_time);
                        draw.simulation.pool = Some(EmissionPool {
                            end: window
                                .map(|window| {
                                    window
                                        .checked_add(prewarm)
                                        .ok_or_else(|| input("event child window overflow"))
                                })
                                .transpose()?,
                            ..EmissionPool::default()
                        });
                    } else if draw.simulation.pool.is_some() {
                        draw.simulation.pool = Some(EmissionPool::default());
                    }
                    self.follow_ticks[index] = 1;
                }
                let free_at = if self.slots[slot].leaf {
                    Some(self.burst_expiry(slot, at, draws)?)
                } else {
                    None
                };
                self.slots[slot].active = Some(Spawn {
                    at,
                    offset,
                    order: self.sequence,
                    follow,
                    free_at,
                });
                self.advance_slot(slot, at, draws, atlases)?;
            }
        }
        deaths.clear();
        births.clear();
        draws[node].simulation.pending_deaths = deaths;
        draws[node].simulation.pending_births = births;
        for ordinal in 0..self.nodes[node].records.len() {
            let record = self.nodes[node].records[ordinal];
            self.advance_record(record, target, draws, atlases, true)?;
        }
        self.place(node, current, draws)
    }
    /// Absolute instant a leaf slot admitted at `at` becomes free: its last
    /// burst particle's exact expiry (the burst snapshot's finish condition).
    fn burst_expiry(
        &mut self,
        slot: usize,
        at: Duration,
        draws: &[&mut EventState],
    ) -> Result<Duration, RenderError> {
        let mut last = Duration::ZERO;
        for index in self.slots[slot].nodes.clone() {
            let simulation = &draws[index].simulation;
            let count = simulation
                .emission_burst
                .expect("leaf slots hold only bursts")
                .min(simulation.max_count);
            self.charge(count as usize)?;
            for birth in 1..=u64::from(count) {
                let life = simulation
                    .lifetime_law()
                    .draw(&mut random_for_birth(simulation.seed, birth));
                last = last.max(Duration::from_secs_f32(life));
            }
        }
        at.checked_add(last)
            .ok_or_else(|| input("event burst expiry overflow"))
    }
    /// Advances every active slot of `record` to `target`. An admission check
    /// (`render == false`) only needs to know which slots are free: a leaf
    /// slot is released by its precomputed expiry instead of a snapshot, so a
    /// replay costs per event, not per event times active slot.
    fn advance_record(
        &mut self,
        record: usize,
        target: Duration,
        draws: &mut [&mut EventState],
        atlases: &[atlas::Draw],
        render: bool,
    ) -> Result<(), RenderError> {
        for ordinal in 0..self.records[record].slots.len() {
            let slot = self.records[record].slots[ordinal];
            let Some(spawn) = self.slots[slot].active else {
                continue;
            };
            match spawn.free_at {
                Some(free_at) if !render => {
                    if free_at <= target {
                        self.release(slot, draws);
                    }
                }
                _ => self.advance_slot(slot, target, draws, atlases)?,
            }
        }
        Ok(())
    }
    /// Frees `slot` and returns its nodes' frame buffers to their simulations.
    fn release(&mut self, slot: usize, draws: &mut [&mut EventState]) {
        self.slots[slot].active = None;
        for node in self.slots[slot].nodes.clone() {
            let finished = std::mem::take(&mut self.frames[node]);
            draws[node].simulation.recycle(finished);
        }
    }
    /// Places a continuous `eventfollow` node at its parent's position of each
    /// emission tick up to `time` (local) and solves that instant, so a
    /// worldspace birth keeps the parent position of its own birth instant
    /// whatever the frame cadence (decision `particles/eventfollow-continuous-child`).
    fn place_follow_births(
        &mut self,
        node: usize,
        spawn: Spawn,
        time: Duration,
        draws: &mut [&mut EventState],
        atlases: &[atlas::Draw],
    ) -> Result<(), RenderError> {
        let owner = self.nodes[node].owner;
        let rate = f64::from(draws[node].simulation.rate);
        let end = draws[node]
            .simulation
            .pool
            .as_ref()
            .and_then(|pool| pool.end);
        loop {
            let tick = self.follow_ticks[node];
            let born = EmissionPool::tick_time(tick, rate)?;
            if born > time || end.is_none_or(|end| born >= end) {
                return Ok(());
            }
            self.charge(1 + draws[node].simulation.max_count as usize)?;
            let instant = spawn
                .at
                .checked_add(born)
                .ok_or_else(|| input("event follow emission clock overflow"))?;
            let offset = self.current_offset(owner, Some(spawn), instant, draws)?;
            self.place(node, offset, draws)?;
            let draw = &mut draws[node];
            draw.simulation.set_model(draw.params.model)?;
            let playback = draw.atlas.map(|index| &atlases[index].playback);
            let frame =
                draw.simulation
                    .snapshot_with_atlas_budget(born, playback, &mut self.work)?;
            draw.simulation.recycle(frame);
            self.follow_ticks[node] = tick + 1;
        }
    }
    fn advance_slot(
        &mut self,
        slot: usize,
        target: Duration,
        draws: &mut [&mut EventState],
        atlases: &[atlas::Draw],
    ) -> Result<(), RenderError> {
        for ordinal in 0..self.slots[slot].direct.len() {
            let node = self.slots[slot].direct[ordinal];
            self.advance_node(node, target, draws, atlases)?;
        }
        let empty = self.slots[slot]
            .direct
            .iter()
            .all(|node| draws[*node].simulation.burst_finished)
            && self.slots[slot]
                .descendants
                .clone()
                .all(|slot| self.slots[slot].active.is_none());
        if empty {
            self.release(slot, draws);
        }
        Ok(())
    }
}

/// Offset of a particle event position from `draw`'s base placement.
fn particle_offset(
    draw: &EventState,
    current: [f32; 3],
    endpoint: &Instance,
) -> Result<[f32; 3], RenderError> {
    let offset: [f64; 3] = std::array::from_fn(|row| {
        if draw.simulation.worldspace.is_some() {
            return f64::from(endpoint.position_size[row]) - f64::from(draw.base_model[3][row]);
        }
        f64::from(current[row])
            + (0..3)
                .map(|axis| {
                    f64::from(draw.base_model[axis][row]) * f64::from(endpoint.position_size[axis])
                })
                .sum::<f64>()
    });
    if offset
        .iter()
        .any(|v| !v.is_finite() || v.abs() > f64::from(f32::MAX))
    {
        return Err(input("event particle placement overflow"));
    }
    Ok(offset.map(|v| v as f32))
}

#[cfg(test)]
#[path = "event_death_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "birth_event_tests.rs"]
mod birth_tests;

#[cfg(test)]
#[path = "wave2_event_tests.rs"]
mod wave2_tests;
