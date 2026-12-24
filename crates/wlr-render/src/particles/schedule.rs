//! When the particles of a system are born and when they die. The schedule knows
//! neither what a particle looks like nor how it moves.
use super::{RenderError, biased_size, charge, random_for_birth};
use std::{cmp::Reverse, collections::BinaryHeap, time::Duration};
use wlr_content::ParticleSystem;

/// Lifetime initializer: uniform range, optionally biased by `u^exponent`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Lifetime {
    pub range: [f32; 2],
    pub exponent: f32,
}

impl Lifetime {
    /// The first draw of a particle's own random stream.
    pub fn draw(self, rng: &mut super::Random) -> f32 {
        if self.exponent == 1. {
            // Keeps the sampling of unordered endpoints.
            rng.range(self.range)
        } else {
            biased_size(self.range, self.exponent, rng.unit())
        }
    }

    pub fn longest(self) -> f32 {
        self.range[0].max(self.range[1])
    }
}

/// What makes a system give birth.
#[derive(Debug, Clone, Copy)]
enum Emission {
    /// All at once when the system starts.
    Burst(u32),
    /// At every tick `k / rate`.
    Ticks,
    /// At `rate` scaled by the sound of the frame (decision `particles/sound-emitter-loudest-band`).
    Sound,
}

/// The emitter as authored.
#[derive(Debug, Clone, Copy)]
pub(super) struct Emitter {
    emission: Emission,
    pub rate: f32,
    capacity: u32,
    lifetime: Lifetime,
    /// Nobody asks what happened before the oldest living particle, and the
    /// system never fills up: a jump in time costs nothing.
    forgets: bool,
    report_births: bool,
    report_deaths: bool,
}

impl Emitter {
    pub fn new(system: &ParticleSystem) -> Self {
        use wlr_content::ParticleEventTrigger::Death;
        let lifetime = Lifetime {
            range: system.lifetime,
            exponent: system.lifetime_exponent,
        };
        let emission = match (system.emission_burst, system.audio_emission) {
            (Some(count), _) => Emission::Burst(count),
            (None, Some(_)) => Emission::Sound,
            (None, None) => Emission::Ticks,
        };
        let most = (f64::from(system.rate) * f64::from(lifetime.longest())).ceil();
        let triggers = || system.event_children.iter().map(|child| child.trigger);
        Self {
            emission,
            rate: system.rate,
            capacity: system.max_count,
            lifetime,
            forgets: matches!(emission, Emission::Ticks)
                && system.event_children.is_empty()
                && !system.placement.worldspace
                && most <= f64::from(system.max_count),
            report_births: triggers().any(|trigger| trigger != Death),
            report_deaths: triggers().any(|trigger| trigger == Death),
        }
    }

    pub fn is_burst(&self) -> bool {
        matches!(self.emission, Emission::Burst(_))
    }

    /// Whether what lives now depends on what happened since the start.
    pub fn remembers(&self) -> bool {
        !self.forgets && !self.is_burst()
    }

    /// Particles of a burst.
    pub fn burst(&self) -> Option<u32> {
        match self.emission {
            Emission::Burst(count) => Some(count.min(self.capacity)),
            Emission::Ticks | Emission::Sound => None,
        }
    }

    pub fn tick_time(&self, tick: u64) -> Result<Duration, RenderError> {
        Duration::try_from_secs_f64(tick as f64 / f64::from(self.rate))
            .map_err(|_| input("particle emission timestamp overflow"))
    }

    pub fn life(&self, seed: u64, birth: u64) -> Duration {
        Duration::from_secs_f32(self.lifetime.draw(&mut random_for_birth(seed, birth)))
    }
}

/// A particle on the clock of its system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Lifespan {
    /// Number of the birth, from one.
    pub birth: u64,
    pub born: Duration,
    pub dies: Duration,
}

/// What event children of a system need to know of an advance.
#[derive(Debug, Default)]
pub(super) struct Events {
    pub births: Vec<Lifespan>,
    pub deaths: Vec<Lifespan>,
}

#[derive(Debug)]
pub(super) struct Schedule {
    pub emitter: Emitter,
    pub seed: u64,
    /// End of emission (exclusive): the death of the parent particle of a
    /// continuous event child.
    pub end: Option<Duration>,
    next_tick: u64,
    births: u64,
    /// The living by death, then by birth.
    queue: BinaryHeap<Reverse<(Duration, u64, Duration)>>,
    now: Option<Duration>,
    /// Emissions counted by a sound-driven emitter up to `now`.
    emitted: f64,
}

impl Schedule {
    pub const BYTES_EACH: u64 = size_of::<(Duration, u64, Duration)>() as u64;

    pub fn new(emitter: Emitter, seed: u64) -> Self {
        Self {
            emitter,
            seed,
            end: None,
            next_tick: 1,
            births: 0,
            queue: BinaryHeap::new(),
            now: None,
            emitted: 0.,
        }
    }

    /// Back to the start, with the same seed and end of emission.
    pub fn restart(&mut self) {
        let mut queue = std::mem::take(&mut self.queue);
        queue.clear();
        *self = Self {
            end: self.end,
            queue,
            ..Self::new(self.emitter, self.seed)
        };
    }

    /// No particle lives and none will be born.
    pub fn is_over(&self) -> bool {
        let Some(now) = self.now else { return false };
        self.queue.is_empty() && (self.emitter.is_burst() || self.end.is_some_and(|end| end <= now))
    }

    /// Goes on to `now`, never backwards. `admit` gets the particles born since
    /// that still live, in the order of their births; `loudness` scales the rate
    /// of a sound-driven emitter since the last advance.
    pub fn advance(
        &mut self,
        now: Duration,
        loudness: f64,
        events: &mut Events,
        work: &mut usize,
        mut admit: impl FnMut(Lifespan),
    ) -> Result<(), RenderError> {
        let mut born = |schedule: &mut Self, born: Duration| -> Result<(), RenderError> {
            schedule.births += 1;
            let birth = schedule.births;
            let dies = born
                .checked_add(schedule.emitter.life(schedule.seed, birth))
                .ok_or_else(|| input("particle expiry overflow"))?;
            schedule.queue.push(Reverse((dies, birth, born)));
            let lifespan = Lifespan { birth, born, dies };
            if schedule.emitter.report_births && !schedule.emitter.is_burst() {
                events.births.push(lifespan);
            }
            if dies > now {
                admit(lifespan);
            }
            Ok(())
        };
        match self.emitter.emission {
            Emission::Burst(_) => {
                for _ in self.births..u64::from(self.emitter.burst().unwrap_or(0)) {
                    born(self, Duration::ZERO)?;
                }
            }
            Emission::Ticks if self.emitter.rate > 0. => {
                self.tick(now, &mut events.deaths, work, &mut born)?;
            }
            Emission::Sound => {
                let slope = f64::from(self.emitter.rate) * loudness;
                self.pulse(now, slope, &mut events.deaths, work, &mut born)?;
            }
            Emission::Ticks => {}
        }
        self.expire(now, &mut events.deaths);
        self.now = Some(now);
        Ok(())
    }

    /// Takes everybody off who is dead at `time`.
    fn expire(&mut self, time: Duration, deaths: &mut Vec<Lifespan>) {
        while let Some(&Reverse((dies, birth, born))) = self.queue.peek()
            && dies <= time
        {
            self.queue.pop();
            if self.emitter.report_deaths {
                deaths.push(Lifespan { birth, born, dies });
            }
        }
    }

    fn is_full(&self) -> bool {
        self.queue.len() >= self.emitter.capacity as usize
    }

    fn tick(
        &mut self,
        now: Duration,
        deaths: &mut Vec<Lifespan>,
        work: &mut usize,
        born: &mut impl FnMut(&mut Self, Duration) -> Result<(), RenderError>,
    ) -> Result<(), RenderError> {
        let Emitter { rate, lifetime, .. } = self.emitter;
        let last = now.as_secs_f64() * f64::from(rate);
        if last >= u64::MAX as f64 {
            return Err(input(
                "particle emission clock exceeds supported tick range",
            ));
        }
        if self.emitter.forgets {
            let window = (f64::from(rate) * f64::from(lifetime.longest())).ceil() as u64;
            let first = (last as u64).saturating_sub(window);
            if self.next_tick < first {
                self.next_tick = first;
                self.births = first - 1;
                self.queue.clear();
            }
        }
        loop {
            let time = self.emitter.tick_time(self.next_tick)?;
            if time > now || self.end.is_some_and(|end| time >= end) {
                return Ok(());
            }
            charge(work, 1)?;
            self.expire(time, deaths);
            if !self.is_full() {
                born(self, time)?;
                self.next_tick += 1;
                continue;
            }
            // Ticks that find the system full are lost, never made up for: go to
            // the first one after the next death.
            let Some(&Reverse((free, ..))) = self.queue.peek() else {
                return Ok(());
            };
            if free > now {
                return Ok(());
            }
            let mut next = (free.as_secs_f64() * f64::from(rate)).ceil() as u64;
            next = next.max(self.next_tick + 1);
            while self.emitter.tick_time(next)? < free {
                next += 1;
            }
            while next > self.next_tick + 1 && self.emitter.tick_time(next - 1)? >= free {
                next -= 1;
            }
            self.next_tick = next;
        }
    }

    /// Between two frames the emitter runs at one `slope`, so the n-th birth is
    /// where the count crosses n.
    fn pulse(
        &mut self,
        now: Duration,
        slope: f64,
        deaths: &mut Vec<Lifespan>,
        work: &mut usize,
        born: &mut impl FnMut(&mut Self, Duration) -> Result<(), RenderError>,
    ) -> Result<(), RenderError> {
        let last = self.now.unwrap_or(Duration::ZERO);
        let start = self.emitted;
        let end = start + slope * now.saturating_sub(last).as_secs_f64();
        if !end.is_finite() || end >= u64::MAX as f64 {
            return Err(input(
                "particle audio emission count exceeds supported range",
            ));
        }
        while self.next_tick as f64 <= end {
            charge(work, 1)?;
            let since = (self.next_tick as f64 - start) / slope;
            let time = Duration::try_from_secs_f64(since.max(0.))
                .ok()
                .and_then(|since| last.checked_add(since))
                .ok_or_else(|| input("particle audio birth timestamp overflow"))?
                .min(now);
            self.expire(time, deaths);
            if !self.is_full() {
                born(self, time)?;
            }
            self.next_tick += 1;
        }
        self.emitted = end;
        Ok(())
    }
}

fn input(message: &str) -> RenderError {
    RenderError::Input(message.into())
}

#[cfg(test)]
#[path = "schedule_tests.rs"]
mod tests;
