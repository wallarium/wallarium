use super::*;
use crate::particles::{MAX_FRAME_WORK, SEED, tests::system};

struct Run {
    schedule: Schedule,
    living: Vec<Lifespan>,
    events: Events,
}

impl Run {
    fn new(rate: f32, capacity: u32, lifetime: [f32; 2]) -> Self {
        let mut system = system();
        system.rate = rate;
        system.max_count = capacity;
        system.lifetime = lifetime;
        Self::of(&system)
    }

    fn of(system: &ParticleSystem) -> Self {
        Self {
            schedule: Schedule::new(Emitter::new(system), SEED),
            living: Vec::new(),
            events: Events::default(),
        }
    }

    /// Advances to `now` and returns the work.
    fn to(&mut self, now: Duration, loudness: f64) -> Result<usize, RenderError> {
        let mut work = 0;
        self.living.retain(|life| life.dies > now);
        let living = &mut self.living;
        self.schedule
            .advance(now, loudness, &mut self.events, &mut work, |life| {
                living.push(life);
            })?;
        assert_eq!(self.schedule.queue.len(), self.living.len());
        Ok(work)
    }

    fn births(&self) -> Vec<u64> {
        self.living.iter().map(|life| life.birth).collect()
    }
}

const fn millis(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

#[test]
fn a_full_system_drops_ticks_without_backlog_and_refills_only_after_deaths() {
    let mut run = Run::new(4., 2, [1.; 2]);
    for (time, births) in [
        (249, vec![]),
        (250, vec![1]),
        (500, vec![1, 2]),
        (1000, vec![1, 2]),
        (1249, vec![1, 2]),
        (1250, vec![2, 3]),
        (1500, vec![3, 4]),
    ] {
        run.to(millis(time), 0.).unwrap();
        assert_eq!(run.births(), births, "time {time}");
    }
    assert_eq!(run.living[0].born, millis(1250));
    assert_eq!(run.living[1].born, millis(1500));
}

#[test]
fn skipped_ticks_match_a_slow_independent_admission_timeline() {
    let now = Duration::from_secs(30);
    let (mut births, mut alive) = (0, Vec::<Lifespan>::new());
    // Every attempted tick, without the jump of production.
    for tick in 1..=600 {
        let born = Duration::from_secs_f64(tick as f64 / 20.);
        alive.retain(|life| life.dies > born);
        if alive.len() < 3 {
            births += 1;
            let life = Duration::from_secs_f32(random_for_birth(SEED, births).range([0.2, 1.]));
            alive.push(Lifespan {
                birth: births,
                born,
                dies: born + life,
            });
        }
    }
    alive.retain(|life| life.dies > now);
    let mut run = Run::new(20., 3, [0.2, 1.]);
    run.to(now, 0.).unwrap();
    assert_eq!(run.schedule.births, births);
    assert_eq!(run.living, alive);
}

#[test]
fn work_follows_the_time_that_passed_and_not_the_uptime() {
    let mut run = Run::new(25., 360, [8., 20.]);
    let mut tick = 0;
    for (active, budget) in [(0, 376), (250, 8), (2250, 52), (2250, 1), (2283, 2)] {
        let work = run
            .to(Duration::from_secs(15) + millis(active), 0.)
            .unwrap();
        assert!(work <= budget, "{active} ms took {work}, limit {budget}");
        assert!(run.schedule.next_tick >= tick);
        tick = run.schedule.next_tick;
    }
    assert!(tick > 375, "a short advance does not start anew");
    let error = run.to(Duration::from_secs(48 * 3600 + 15), 0.).unwrap_err();
    assert!(error.to_string().contains("particle frame work exceeds"));
}

/// A system that never fills up keeps no past: any jump is as cheap as a frame,
/// and shows what a run without jumps does.
#[test]
fn a_system_that_never_fills_up_jumps_for_free() {
    let mut walked = Run::new(10., 100, [1., 2.]);
    for tenth in 0..=1000 {
        walked.to(millis(tenth * 100), 0.).unwrap();
    }
    let mut jumped = Run::new(10., 100, [1., 2.]);
    jumped.to(millis(100), 0.).unwrap();
    jumped.living.clear();
    let work = jumped.to(Duration::from_secs(100), 0.).unwrap();
    assert!(work <= 22, "{work}");
    assert_eq!(jumped.living, walked.living);
    let mut late = Run::new(10., 100, [1., 2.]);
    assert!(late.to(Duration::from_secs(1_000_000), 0.).unwrap() <= 22);
    assert!((9..=20).contains(&late.living.len()));
}

#[test]
fn a_replay_beyond_the_work_limit_is_refused() {
    let mut run = Run::new(100_000., 1000, [0.02; 2]);
    let error = run.to(Duration::from_secs(100), 0.).unwrap_err();
    assert!(error.to_string().contains("particle frame work exceeds"));
    // All systems of a scene draw on one counter.
    let mut run = Run::new(100., 1000, [10.; 2]);
    let mut work = MAX_FRAME_WORK - 10;
    let refused = run.schedule.advance(
        Duration::from_secs(1),
        0.,
        &mut Events::default(),
        &mut work,
        |_| {},
    );
    assert!(refused.is_err());
}

#[test]
fn a_burst_is_born_at_once_and_is_over_with_its_last_particle() {
    let mut system = system();
    system.rate = 0.;
    system.emission_burst = Some(5);
    system.max_count = 3;
    system.lifetime = [1., 2.];
    let mut run = Run::of(&system);
    run.to(Duration::ZERO, 0.).unwrap();
    assert_eq!(run.births(), [1, 2, 3]);
    assert!(run.living.iter().all(|life| life.born == Duration::ZERO));
    let last = run.living.iter().map(|life| life.dies).max().unwrap();
    run.to(last - Duration::from_nanos(1), 0.).unwrap();
    assert!(!run.schedule.is_over());
    run.to(last, 0.).unwrap();
    assert!(run.schedule.is_over());
    run.schedule.restart();
    run.to(Duration::ZERO, 0.).unwrap();
    assert_eq!(run.births(), [1, 2, 3]);
}

#[test]
fn an_emission_window_ends_births_and_waits_for_the_last_death() {
    let mut run = Run::new(10., 100, [1.; 2]);
    run.schedule.end = Some(millis(500));
    run.to(millis(1350), 0.).unwrap();
    assert_eq!(run.births(), [4]);
    assert!(!run.schedule.is_over());
    run.to(millis(1400), 0.).unwrap();
    assert!(run.schedule.is_over());
}

#[test]
fn sound_counts_births_across_frames_and_silence_has_none() {
    let mut system = system();
    system.rate = 10.;
    system.max_count = 50;
    system.lifetime = [5.; 2];
    system.audio_emission = Some(wlr_content::ParticleAudioResponse {
        channels: wlr_content::ParticleAudioChannels::Stereo,
        bands: [0, 15],
        level: wlr_content::ParticleAudioLevel::Loudest,
        bounds: [0., 1.],
        exponent: 1.,
    });
    let mut run = Run::of(&system);
    for (time, loudness, count) in [
        (1000, 0., 0),
        (2000, 1., 10),
        (2500, 0.5, 12),
        (3000, 0.5, 15),
        (4000, 0., 15),
    ] {
        run.to(millis(time), loudness).unwrap();
        assert_eq!(run.living.len(), count, "{time} ms");
    }
    // Births lie where the count crosses a whole number.
    assert!(run.living[9].born.abs_diff(millis(2000)) < Duration::from_micros(1));
    assert!(run.living[10].born.abs_diff(millis(2200)) < Duration::from_micros(1));
}

impl Schedule {
    pub fn count_births(&self) -> u64 {
        self.births
    }
}
