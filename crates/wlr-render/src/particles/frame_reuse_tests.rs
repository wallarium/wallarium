//! Per-frame storage reuse in particle preparation: golden digests pinned
//! before the reuse change, recycled-versus-fresh differential runs, and a
//! per-thread allocation count of steady-state frames.
use super::*;

/// Counts heap allocations of the current thread only, so parallel tests
/// in this binary do not disturb a measurement.
#[allow(unsafe_code)]
mod counting {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::Cell,
    };

    thread_local! {
        static COUNT: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
    }

    fn count(bytes: usize) {
        // `try_with`: allocations during thread teardown are simply not counted.
        let _ = COUNT.try_with(|cell| {
            let (n, total) = cell.get();
            cell.set((n + 1, total + bytes as u64));
        });
    }

    pub struct Counting;

    // SAFETY: every method forwards its exact arguments to `System`, which
    // upholds the GlobalAlloc contract; the const thread-local counter has no
    // destructor and never allocates.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            count(layout.size());
            // SAFETY: the caller's layout contract is forwarded unchanged.
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            count(layout.size());
            // SAFETY: the caller's layout contract is forwarded unchanged.
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: ptr/layout came from this allocator, i.e. from `System`.
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            count(new_size);
            // SAFETY: ptr/layout came from `System`; new_size is the caller's.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    #[global_allocator]
    static GLOBAL: Counting = Counting;

    /// (allocations + reallocations, requested bytes) of this thread so far.
    pub fn now() -> (u64, u64) {
        COUNT.with(Cell::get)
    }
}

/// FNV-1a over the drawn output of one frame: instance bytes, then pages.
fn digest(hash: &mut u64, snapshot: &Snapshot) {
    let mut feed = |bytes: &[u8]| {
        for &byte in bytes {
            *hash = (*hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    feed(&(snapshot.instances.len() as u64).to_le_bytes());
    feed(bytemuck::cast_slice(&snapshot.instances));
    for &page in &snapshot.pages {
        feed(&(page as u64).to_le_bytes());
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// Frame clock: a 60 Hz run, a jump, a backward seek and a resumed run.
fn times() -> impl Iterator<Item = Duration> {
    (0..40u64)
        .map(|frame| Duration::from_nanos(frame * 16_666_667))
        .chain([
            Duration::from_millis(7_000),
            Duration::from_millis(7_016),
            Duration::from_millis(1_000),
        ])
        .chain((0..20u64).map(|frame| Duration::from_nanos(1_020_000_000 + frame * 16_666_667)))
}

fn pooled() -> ParticleSystem {
    let mut system = tests::system();
    system.rate = 120.;
    system.lifetime = [3., 6.];
    system.max_count = 500;
    system.start_time = 4.;
    system.velocity_min = [-80., -80., 0.];
    system.velocity_max = [80., 80., 0.];
    system.gravity = [0., -15., 0.];
    system
}

/// Fixtures covering every `snapshot_particles` path and the rope rebuild.
fn fixtures() -> Vec<(&'static str, ParticleSystem, bool)> {
    let mut list = Vec::new();
    list.push(("pool", pooled(), false));
    let mut atlas = pooled();
    atlas.random_frame = true;
    list.push(("pool_atlas", atlas, true));
    let mut turbulent = pooled();
    turbulent.rate = 30.;
    turbulent.max_count = 60;
    turbulent.turbulence = Some(wlr_content::ParticleTurbulence {
        speed: [10., 20.],
        phase: [0.1, 0.8],
        scale: 0.5,
        time_scale: 0.1,
        mask: [1.; 3],
        audio: None,
    });
    list.push(("pool_turbulence", turbulent, false));
    let mut worldspace = pooled();
    worldspace.rate = 30.;
    worldspace.max_count = 60;
    worldspace.placement.worldspace = true;
    list.push(("pool_worldspace", worldspace, false));
    let mut chain = pooled();
    chain.rate = 20.;
    chain.max_count = 40;
    chain.rope = Some(wlr_content::ParticleRope::Chain { subdivision: 3 });
    list.push(("pool_rope_chain", chain, false));
    let mut trail = pooled();
    trail.rate = 20.;
    trail.max_count = 40;
    trail.rope = Some(wlr_content::ParticleRope::Trail {
        length: 0.5,
        segments: 4,
    });
    list.push(("pool_rope_trail", trail, false));
    let mut cached = tests::system();
    cached.rate = 40.;
    cached.lifetime = [1., 2.];
    cached.velocity_min = [-50., -50., 0.];
    cached.velocity_max = [50., 50., 0.];
    list.push(("rate_cached", cached, false));
    let mut rate_atlas = tests::system();
    rate_atlas.rate = 40.;
    rate_atlas.lifetime = [1., 2.];
    rate_atlas.random_frame = true;
    list.push(("rate_atlas", rate_atlas, true));
    let mut burst = tests::system();
    burst.rate = 0.;
    burst.emission_burst = Some(50);
    burst.max_count = 50;
    burst.lifetime = [0.5, 3.];
    burst.velocity_min = [-50., -50., 0.];
    burst.velocity_max = [50., 50., 0.];
    list.push(("burst", burst, false));
    let mut idle = tests::system();
    idle.rate = 0.;
    list.push(("rate_zero", idle, false));
    list
}

/// A system driven the way `ParticleRenderer::prepare` drives it.
struct Driver {
    state: EventState,
    playback: Option<atlas::Playback>,
    /// Takes the generic path (turbulence, trail or worldspace in the scene).
    generic: bool,
    /// Returns consumed buffers to the simulation, as the renderer does.
    recycle: bool,
}

impl Driver {
    fn new(system: &ParticleSystem, atlas: bool) -> Self {
        let params = make_uniform(system, [200, 100]).unwrap();
        let state = EventState {
            simulation: Simulation::new(system, SEED).unwrap(),
            base_model: params.model,
            params,
            atlas: None,
        };
        let generic = state.simulation.turbulence.is_some()
            || state.simulation.trail.is_some()
            || state.simulation.worldspace.is_some();
        Self {
            state,
            playback: atlas.then(|| atlas::Playback::for_test(8)),
            generic,
            recycle: true,
        }
    }

    /// One prepared frame; `consume` sees the snapshot before it is released.
    fn frame(&mut self, time: Duration, consume: impl FnOnce(&Snapshot)) {
        let playback = self.playback.as_ref();
        let simulation = &mut self.state.simulation;
        if self.generic {
            simulation.set_model(self.state.params.model).unwrap();
        }
        let snapshot = simulation
            .snapshot_with_atlas_budget(time, playback, &mut 0)
            .unwrap();
        consume(&snapshot);
        // As `ParticleDraw::commit`: the prepared frame keeps a copy of pages.
        std::hint::black_box(snapshot.pages.clone());
        if self.recycle {
            simulation.recycle(snapshot);
        }
    }
}

fn run(system: &ParticleSystem, atlas: bool, recycle: bool) -> u64 {
    let mut driver = Driver::new(system, atlas);
    driver.recycle = recycle;
    let mut hash = FNV_OFFSET;
    for time in times() {
        driver.frame(time, |snapshot| digest(&mut hash, snapshot));
    }
    hash
}

/// Digests recorded on main ab6f6cc, before per-frame storage was reused; re-pinned
/// when `Instance` gained `uv_next` and then `uv_next_basis` (the first 160 bytes of
/// every instance still hash to the ab6f6cc values; the first 176 to dae98b42's).
/// Re-pinned again when `colorrandom` came to draw one number per birth instead of
/// three (decision `particles/colorrandom-one-draw`).
const GOLDEN: &[(&str, u64)] = &[
    ("pool", 0x6319a335a71e26df),
    ("pool_atlas", 0x64e48e510254ad8f),
    ("pool_turbulence", 0x62cc64cadf611228),
    ("pool_worldspace", 0x2fb1367f2e2c7e14),
    ("pool_rope_chain", 0x6ee902fbc4a34ae6),
    ("pool_rope_trail", 0x835b7ec672ccb966),
    ("rate_cached", 0x5282a88d7c6829ce),
    ("rate_atlas", 0x9ac93c4e7f805825),
    ("burst", 0x927b701f4c18e11d),
    ("rate_zero", 0x52014397078ac885),
];

#[test]
fn snapshots_match_digests_pinned_before_storage_reuse() {
    let mut actual = Vec::new();
    for (name, system, atlas) in fixtures() {
        actual.push((name, run(&system, atlas, true)));
    }
    let printed: Vec<_> = actual
        .iter()
        .map(|(name, hash)| format!("(\"{name}\", {hash:#018x}),"))
        .collect();
    eprintln!("{}", printed.join("\n"));
    assert_eq!(actual, GOLDEN);
}

#[test]
fn fresh_storage_every_frame_matches_the_same_digests() {
    for ((name, system, atlas), (golden, hash)) in fixtures().into_iter().zip(GOLDEN) {
        assert_eq!(name, *golden);
        assert_eq!(run(&system, atlas, false), *hash, "{name}");
    }
}

/// Steady-state allocations per frame of one system, after warm-up.
fn allocations_per_frame(system: &ParticleSystem, atlas: bool) -> (f64, f64) {
    let mut driver = Driver::new(system, atlas);
    let warm = Duration::from_secs(8);
    for frame in 0..30u64 {
        driver.frame(warm + Duration::from_nanos(frame * 16_666_667), |_| {});
    }
    const FRAMES: u64 = 60;
    let before = counting::now();
    for frame in 30..30 + FRAMES {
        driver.frame(
            warm + Duration::from_nanos(frame * 16_666_667),
            |snapshot| {
                std::hint::black_box(&snapshot.instances);
            },
        );
    }
    let after = counting::now();
    (
        (after.0 - before.0) as f64 / FRAMES as f64,
        (after.1 - before.1) as f64 / FRAMES as f64,
    )
}

/// Before storage reuse (ab6f6cc) the bench heavy system allocated 12.9
/// times / 1.31 MB per frame. What remains is pool bookkeeping (B-tree
/// nodes), the exact-size page copy and the rope chain's spline scratch.
#[test]
fn steady_state_frames_allocate_only_bookkeeping() {
    let mut heavy = pooled();
    heavy.rate = 700.;
    heavy.max_count = 4000;
    let mut report = Vec::new();
    for (name, system, atlas) in
        fixtures()
            .into_iter()
            .chain([("bench_heavy_system", heavy, false)])
    {
        let (count, bytes) = allocations_per_frame(&system, atlas);
        report.push(format!("{name}: {count:.2} allocations, {bytes:.0} bytes"));
        assert!(count <= 3. && bytes <= 16_384., "{name}: {count} / {bytes}");
    }
    eprintln!("{}", report.join("\n"));
}

/// A root whose particles spawn a burst child on death (event runtime path).
fn event_scene() -> (event_death::Runtime, Vec<EventState>) {
    let mut child = tests::system();
    child.rate = 0.;
    child.emission_burst = Some(3);
    child.max_count = 3;
    child.lifetime = [0.4, 0.8];
    child.velocity_min = [-30., -30., 0.];
    child.velocity_max = [30., 30., 0.];
    let mut root = tests::system();
    root.rate = 6.;
    root.lifetime = [0.5, 1.];
    root.max_count = 8;
    root.event_children = vec![wlr_content::ParticleEventChild {
        trigger: wlr_content::ParticleEventTrigger::Death,
        probability: 1.,
        max_count: 4,
        systems: vec![child],
    }];
    let roots = [root];
    let plan = event_death::Plan::new(&roots).unwrap();
    let states = plan
        .templates
        .iter()
        .map(|system| {
            let params = make_uniform(system, [200, 100]).unwrap();
            EventState {
                simulation: Simulation::new(system, SEED).unwrap(),
                base_model: params.model,
                params,
                atlas: None,
            }
        })
        .collect();
    (plan.finish(), states)
}

/// One event-runtime frame the way `ParticleRenderer::prepare` drives it.
fn event_frame(
    runtime: &mut event_death::Runtime,
    states: &mut [EventState],
    spare: &mut Vec<&'static mut EventState>,
    time: Duration,
    mut consume: impl FnMut(&Snapshot),
) {
    let mut draws = recycle_borrows(std::mem::take(spare));
    draws.extend(states.iter_mut());
    let frames = runtime.prepare(&mut draws, &[], time);
    *spare = recycle_borrows(draws);
    let mut frames = frames.unwrap();
    for (state, snapshot) in states.iter_mut().zip(frames.drain(..)) {
        consume(&snapshot);
        std::hint::black_box(snapshot.pages.clone());
        state.simulation.recycle(snapshot);
    }
    runtime.recycle(frames);
}

#[test]
fn event_runtime_snapshots_match_digest_pinned_before_storage_reuse() {
    let (mut runtime, mut states) = event_scene();
    let mut spare = Vec::new();
    let mut hash = FNV_OFFSET;
    let mut drawn = 0;
    for time in times() {
        event_frame(&mut runtime, &mut states, &mut spare, time, |snapshot| {
            drawn += snapshot.instances.len();
            digest(&mut hash, snapshot);
        });
    }
    assert!(drawn > 0);
    eprintln!("event_runtime: {hash:#018x}");
    assert_eq!(hash, EVENT_GOLDEN);
}

const EVENT_GOLDEN: u64 = 0xc0d5754a5d0fe7fe;

/// Before storage reuse the event runtime allocated 5.4 times per frame.
#[test]
fn event_runtime_steady_state_allocates_only_event_bookkeeping() {
    let (mut runtime, mut states) = event_scene();
    let mut spare = Vec::new();
    let at = |frame: u64| Duration::from_nanos(frame * 16_666_667);
    for frame in 0..30u64 {
        event_frame(&mut runtime, &mut states, &mut spare, at(frame), |_| {});
    }
    const FRAMES: u64 = 60;
    let before = counting::now();
    for frame in 30..30 + FRAMES {
        event_frame(&mut runtime, &mut states, &mut spare, at(frame), |_| {});
    }
    let after = counting::now();
    let count = (after.0 - before.0) as f64 / FRAMES as f64;
    let bytes = (after.1 - before.1) as f64 / FRAMES as f64;
    eprintln!("event_runtime: {count:.2} allocations, {bytes:.0} bytes");
    assert!(count <= 2. && bytes <= 1024., "{count} / {bytes}");
}
