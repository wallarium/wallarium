//! One particle system over time: the schedule says who lives, the initializers
//! what each one is, the law where it is now.
use super::{
    Instance, RenderError, Snapshot, atlas,
    birth::{Birth, Birthplace, Initializers},
    cells::{BLOCK, Block, Cell, Cells, nanos, steps},
    charge,
    field::Field,
    law::{Law, Poses},
    schedule::{Emitter, Events, Lifespan, Schedule},
    validate,
    worldspace::{self, Matrix},
};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use wlr_content::{ParticleAudioResponse, ParticleRope, ParticleSystem};
use wlr_cpu::frame_pool::{self, FramePool, PoolTiming};

/// Fewer particles take less time than waking the workers.
const PARALLEL_MIN_PARTICLES: usize = 512;

#[derive(Debug, Clone, Copy)]
struct Living {
    life: Lifespan,
    cell: Cell,
}

/// Which frame of the atlas a particle shows.
#[derive(Debug, Clone, Copy)]
struct FrameRule {
    random: bool,
    multiplier: f32,
    blend: bool,
}

#[derive(Debug)]
pub(super) struct Simulation {
    pub schedule: Schedule,
    pub events: Events,
    law: Law,
    initializers: Initializers,
    field: Field,
    frame_rule: FrameRule,
    pub rope: Option<ParticleRope>,
    /// Model that worldspace particles are born with.
    basis: Option<Matrix>,
    audio: Option<ParticleAudioResponse>,
    loudness: f32,
    /// Speed of this system's clock against the scene clock.
    playback_rate: f64,
    /// How long the system runs before it is first shown.
    pub prewarm: Duration,
    pub max_count: u32,
    /// Start of the system on the clock of the noise fields.
    origin: Duration,
    /// Until when everybody is born and dead.
    now: Option<Duration>,
    /// Until when the living have moved.
    shown: Option<Duration>,
    cells: Cells,
    /// In the order of birth, which is the order of drawing.
    living: Vec<Living>,
    /// Those who died in the last advance. Their events still ask for them.
    ended: Vec<Living>,
    /// Room for the newly born until they get their cells; empty between frames.
    admitted: Vec<Lifespan>,
    /// Poses of the last frame, block by block.
    poses: Vec<Poses<BLOCK>>,
    workers: Workers,
    /// Buffers of the last consumed snapshot, refilled by the next one.
    spare: Snapshot,
}

/// Where a pool comes from when there is enough work for one. The shared one is
/// made at its first use.
pub(super) type PoolSource = fn() -> Option<&'static FramePool>;

#[derive(Debug)]
struct Workers {
    source: PoolSource,
    /// Sums all broadcasts of a frame that is measured.
    timing: Option<PoolTiming>,
}

impl Workers {
    fn pool(&self, particles: usize) -> Option<&'static FramePool> {
        (particles >= PARALLEL_MIN_PARTICLES)
            .then(self.source)
            .flatten()
    }
}

/// The workers of the process.
pub(super) fn shared_pool() -> Option<&'static FramePool> {
    frame_pool::shared(frame_pool::THREADS)
}

/// Runs `process` on every chunk, on the workers if there are any.
fn spread<C: Send>(
    pool: Option<&FramePool>,
    timing: &mut Option<PoolTiming>,
    chunks: impl Iterator<Item = C>,
    process: impl Fn(C) + Sync,
) {
    match pool {
        Some(pool) => {
            let spent = frame_pool::broadcast_chunks(pool, chunks, timing.is_some(), process);
            if let Some(timing) = timing {
                timing.add(spent);
            }
        }
        None => chunks.for_each(process),
    }
}

impl Simulation {
    pub fn new(system: &ParticleSystem, seed: u64) -> Result<Self, RenderError> {
        validate(system)?;
        let basis = system
            .placement
            .worldspace
            .then(|| worldspace::checked(system.placement.model))
            .transpose()?;
        Ok(Self {
            schedule: Schedule::new(Emitter::new(system), seed),
            events: Events::default(),
            law: Law::new(system),
            initializers: Initializers::new(system),
            field: Field::new(system, seed)?,
            frame_rule: FrameRule {
                random: system.random_frame,
                multiplier: system.sequence_multiplier,
                blend: system.frame_blend,
            },
            rope: system.rope,
            basis,
            audio: system.audio_emission,
            loudness: 0.,
            playback_rate: f64::from(system.playback_rate),
            prewarm: Duration::from_secs_f32(system.start_time),
            max_count: system.max_count,
            origin: Duration::ZERO,
            now: None,
            shown: None,
            cells: Cells::default(),
            living: Vec::new(),
            ended: Vec::new(),
            admitted: Vec::new(),
            poses: Vec::new(),
            workers: Workers {
                source: shared_pool,
                timing: None,
            },
            spare: Snapshot::default(),
        })
    }

    /// Memory of a particle between frames.
    pub const BYTES_EACH: u64 = Cells::BYTES_EACH
        + Schedule::BYTES_EACH
        + (2 * size_of::<Living>() + size_of::<Poses<BLOCK>>() / BLOCK) as u64;

    /// The system's own clock at a scene time: birth, life, motion and
    /// operators run on it (decision `particles/instance-rate-is-playback`).
    pub fn clock(&self, scene: Duration) -> Duration {
        scene.mul_f64(self.playback_rate)
    }

    /// Work of the busiest second of scene time, in steps of all particles.
    pub fn work_per_step(&self) -> f64 {
        f64::from(self.max_count) * self.field.count() as f64 * self.playback_rate
    }

    pub fn is_worldspace(&self) -> bool {
        self.basis.is_some()
    }

    pub fn is_over(&self) -> bool {
        self.schedule.is_over()
    }

    pub fn set_model(&mut self, model: Matrix) -> Result<(), RenderError> {
        if let Some(basis) = &mut self.basis {
            *basis = worldspace::checked(model)?;
        }
        self.field.set_model(model);
        Ok(())
    }

    pub fn set_pointer_position(&mut self, position: Option<[f32; 2]>, size: [u32; 2]) {
        self.field.set_pointer(position, size);
    }

    /// Strength of everything that follows the sound, for the next frame.
    pub fn set_audio_spectrum(&mut self, spectrum: &[[f32; 16]; 2]) {
        if let Some(audio) = self.audio {
            self.loudness = audio.response(spectrum).clamp(0., 1.);
        }
        self.field.set_audio_spectrum(spectrum);
    }

    /// Who computes the next frames, and whether to time them.
    pub fn plan_frame(&mut self, workers: PoolSource, timed: bool) {
        self.workers = Workers {
            source: workers,
            timing: timed.then(PoolTiming::default),
        };
    }

    pub fn pool_timing(&self) -> Option<PoolTiming> {
        self.workers.timing
    }

    /// Forgets every particle.
    pub fn reset(&mut self) {
        self.schedule.restart();
        self.events.births.clear();
        self.events.deaths.clear();
        self.cells.clear();
        self.living.clear();
        self.ended.clear();
        self.now = None;
        self.shown = None;
    }

    /// Starts another run: an event child gets a new parent particle. `end` is the
    /// end of its emission on its own clock.
    pub fn start_run(&mut self, seed: u64, origin: Duration, end: Option<Duration>) {
        self.reset();
        self.schedule.seed = seed;
        self.schedule.end = end;
        self.origin = origin;
        self.field.reseed(seed);
    }

    pub fn birth(&self, life: Lifespan) -> Birth {
        self.initializers.draw(
            self.law.noise(),
            life.birth,
            life.born,
            Birthplace {
                seed: self.schedule.seed,
                origin: self.origin,
                basis: self.basis.as_ref(),
                field_rate: self.field.rate(),
            },
        )
    }

    /// Lets everybody be born and die who does until `now`, on the clock of the
    /// system with its prewarm.
    pub fn admit(&mut self, now: Duration, work: &mut usize) -> Result<(), RenderError> {
        if self.now.is_some_and(|last| now < last) {
            // Nothing that depends on the past of the model or the pointer holds.
            self.reset();
        }
        self.now = Some(now);
        for ended in self.ended.drain(..) {
            self.cells.free(ended.cell);
        }
        let (cells, ended) = (&mut self.cells, &mut self.ended);
        self.living.retain(|one| {
            let lives = one.life.dies > now;
            if !lives {
                cells.stop(one.cell);
                ended.push(*one);
            }
            lives
        });
        let mut born = std::mem::take(&mut self.admitted);
        let loudness = f64::from(self.loudness);
        self.schedule
            .advance(now, loudness, &mut self.events, work, |life| {
                born.push(life)
            })?;
        for life in born.drain(..) {
            let birth = self.birth(life);
            let cell = self.cells.put(&birth, life.born);
            self.living.push(Living { life, cell });
        }
        self.admitted = born;
        Ok(())
    }

    /// At most this many steps take the living from `last` to `now`, one for the
    /// rest after the last whole step included.
    fn steps(&self, last: Option<Duration>, now: Duration) -> usize {
        let taken = |since: Duration| steps(nanos(now.saturating_sub(since))) as usize + 2;
        let last = last.unwrap_or(Duration::ZERO);
        // Births come in order: only the last of the living are new.
        let old = self.living.partition_point(|one| one.life.born <= last);
        let new = &self.living[old..];
        old * taken(last) + new.iter().map(|one| taken(one.life.born)).sum::<usize>()
    }

    /// The system at `time` after its start: what to draw, in the order of birth.
    pub fn frame(
        &mut self,
        time: Duration,
        atlas: Option<&atlas::Playback>,
        work: &mut usize,
    ) -> Result<Snapshot, RenderError> {
        let now = time
            .checked_add(self.prewarm)
            .ok_or_else(|| input("particle prewarm clock overflow"))?;
        self.admit(now, work)?;
        let last = self.shown.replace(now);
        let forces = (!self.field.is_empty()).then(|| self.field.forces());
        if let Some(forces) = forces
            && forces.count() != 0
        {
            charge(work, self.steps(last, now) * forces.count())?;
        }
        let (law, at) = (&self.law, nanos(now));
        let blocks = self.cells.blocks_mut();
        self.poses.resize(blocks.len(), Poses::ZERO);
        let mut timing = self.workers.timing;
        let pool = self.workers.pool(self.living.len());
        let share = blocks
            .len()
            .div_ceil(pool.map_or(1, |pool| pool.current_num_threads() * 3))
            .max(1);
        spread(
            pool,
            &mut timing,
            blocks.chunks_mut(share).zip(self.poses.chunks_mut(share)),
            |(blocks, poses)| {
                for (block, pose) in blocks.iter_mut().zip(poses) {
                    *pose = block.advance(law, forces, at);
                }
            },
        );
        let mut result = std::mem::take(&mut self.spare);
        let lost = match self.rope {
            None => self.instances(at, atlas, pool, &mut timing, &mut result),
            Some(rope) => {
                result.pages.clear();
                result.instances.clear();
                self.ribbon(rope, now, work, &mut result.instances)?;
                !result.instances.iter().all(Instance::is_finite)
            }
        };
        self.workers.timing = timing;
        if lost {
            return Err(input("particle motion exceeds finite storage"));
        }
        Ok(result)
    }

    /// Writes the living in the order of birth and tells whether anybody has got
    /// out of the numbers.
    fn instances(
        &self,
        now: u64,
        atlas: Option<&atlas::Playback>,
        pool: Option<&FramePool>,
        timing: &mut Option<PoolTiming>,
        result: &mut Snapshot,
    ) -> bool {
        let lost = AtomicBool::new(false);
        let count = self.living.len();
        result.instances.resize(count, Instance::EMPTY);
        result
            .pages
            .resize(if atlas.is_some() { count } else { 0 }, 0);
        let share = count
            .div_ceil(pool.map_or(1, |pool| pool.current_num_threads() * 3))
            .max(1);
        let mut pages = result.pages.chunks_mut(share);
        let chunks = self
            .living
            .chunks(share)
            .zip(result.instances.chunks_mut(share))
            .map(|(living, instances)| (living, instances, pages.next()));
        spread(pool, timing, chunks, |(living, instances, mut pages)| {
            for (at, (one, instance)) in living.iter().zip(instances).enumerate() {
                let frame = atlas.map(|atlas| {
                    let (lifetime, draw) = self.cells.frame_draws(one.cell);
                    let age = now.saturating_sub(nanos(one.life.born));
                    self.frame_rule.frame(atlas, age, lifetime, draw)
                });
                *instance = Instance::new(
                    &self.poses[one.cell.block()],
                    one.cell.lane(),
                    frame.as_ref(),
                );
                if let (Some(pages), Some(frame)) = (&mut pages, frame) {
                    pages[at] = frame.current.page;
                }
                if !instance.is_finite() {
                    lost.store(true, Ordering::Relaxed);
                }
            }
        });
        lost.into_inner()
    }

    /// Returns a consumed snapshot's buffers for the next frame. An empty one of an
    /// inactive event node keeps the current ones.
    pub fn recycle(&mut self, snapshot: Snapshot) {
        if snapshot.instances.capacity() >= self.spare.instances.capacity() {
            self.spare = snapshot;
        }
    }

    /// The living in the order of birth, each with its lifespan and pose.
    pub fn living(&self) -> impl ExactSizeIterator<Item = (Lifespan, &Poses<BLOCK>, usize)> {
        self.living
            .iter()
            .map(|one| (one.life, &self.poses[one.cell.block()], one.cell.lane()))
    }

    /// One particle at several ages. One that is not kept any more, or never was,
    /// is followed from its birth.
    pub fn poses_at<const N: usize>(
        &self,
        life: Lifespan,
        ages: [Duration; N],
        work: &mut usize,
    ) -> Result<Poses<N>, RenderError> {
        let kept = self
            .living
            .binary_search_by_key(&life.birth, |one| one.life.birth)
            .ok()
            .map(|at| &self.living[at])
            .or_else(|| self.ended.iter().find(|one| one.life.birth == life.birth))
            .filter(|one| one.life == life);
        let block = kept.map_or_else(
            || Block::alone(&self.birth(life)),
            |one| self.cells.repeat(one.cell),
        );
        let ages = ages.map(nanos);
        let forces = (!self.field.is_empty()).then(|| self.field.forces());
        if let Some(forces) = forces
            && forces.count() != 0
        {
            charge(work, block.steps_to(ages) * forces.count())?;
        }
        Ok(block.at(&self.law, forces, ages))
    }

    /// Where a particle is at `age`.
    pub fn position_at(
        &self,
        life: Lifespan,
        age: Duration,
        work: &mut usize,
    ) -> Result<[f32; 3], RenderError> {
        let poses = self.poses_at(life, [age], work)?;
        Ok(poses.position.map(|[axis]| axis))
    }
}

impl FrameRule {
    fn frame(
        self,
        atlas: &atlas::Playback,
        age: u64,
        lifetime: f32,
        draw: f32,
    ) -> atlas::FrameSample {
        if self.random {
            atlas.frame_random(draw)
        } else {
            atlas.frame_sequence(
                Duration::from_nanos(age),
                lifetime,
                self.multiplier,
                self.blend,
            )
        }
    }
}

fn input(message: &str) -> RenderError {
    RenderError::Input(message.into())
}

/// Reads of tests that look into a system.
#[cfg(test)]
impl Simulation {
    pub fn count(&self) -> usize {
        self.living.len()
    }

    pub fn snapshot(&mut self, time: Duration) -> Result<Vec<Instance>, RenderError> {
        self.snapshot_with_atlas(time, None)
            .map(|snapshot| snapshot.instances)
    }

    pub fn snapshot_with_atlas(
        &mut self,
        time: Duration,
        atlas: Option<&atlas::Playback>,
    ) -> Result<Snapshot, RenderError> {
        let result = self.frame(time, atlas, &mut 0);
        if result.is_err() {
            self.reset();
        }
        result
    }

    pub fn admitted(&self) -> u64 {
        self.schedule.count_births()
    }

    /// When a living particle was born.
    pub fn born(&self, birth: u64) -> Option<Duration> {
        let lives = |one: &&Living| one.life.birth == birth;
        self.living.iter().find(lives).map(|one| one.life.born)
    }

    /// The particle of a birth at `age`, if it lives then.
    pub fn particle(&self, birth: u64, age: f32) -> Option<Instance> {
        let born = match self.schedule.emitter.burst() {
            Some(_) => Duration::ZERO,
            None => self.schedule.emitter.tick_time(birth).unwrap(),
        };
        self.particle_state(birth, born, age)
    }

    pub fn particle_state(&self, birth: u64, born: Duration, age: f32) -> Option<Instance> {
        self.state_at(birth, born, Duration::try_from_secs_f32(age).ok()?)
    }

    pub fn particle_with_frame(
        &self,
        birth: u64,
        age: f32,
        frame: &atlas::FrameSample,
    ) -> Instance {
        let born = self.schedule.emitter.tick_time(birth).unwrap();
        let life = Lifespan {
            birth,
            born,
            dies: Duration::MAX,
        };
        let poses = self
            .poses_at(life, [Duration::from_secs_f32(age)], &mut 0)
            .unwrap();
        Instance::new(&poses, 0, Some(frame))
    }

    pub fn state_at(&self, birth: u64, born: Duration, age: Duration) -> Option<Instance> {
        let life = Lifespan {
            birth,
            born,
            dies: born + self.schedule.emitter.life(self.schedule.seed, birth),
        };
        let poses = self.poses_at(life, [age], &mut 0).unwrap();
        (born + age < life.dies).then(|| Instance::new(&poses, 0, None))
    }
}
