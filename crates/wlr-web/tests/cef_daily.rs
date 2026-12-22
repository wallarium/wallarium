//! Authored CSS geometry and delivered-frame evidence through the public CEF path.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wlr_web::{CefConfig, CefInstance, CefLifetime, CefPoll, CefViewport, OwnedPaint, WebAssets};

const CASES: [([u32; 2], [u32; 2]); 5] = [
    ([701, 503], [877, 629]),
    ([2304, 1440], [2880, 1800]),
    ([1440, 2304], [1800, 2880]),
    ([2304, 1440], [2880, 1800]),
    ([701, 503], [877, 629]),
];
// Independently reviewed literal Blink135 DOM integers; not observed-frame values.
const DOM_CASES: [[u32; 2]; 5] = [
    [702, 503],
    [2304, 1440],
    [1440, 2304],
    [2304, 1440],
    [702, 503],
];

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/daily-geometry")
}

fn configuration(seconds: u64) -> CefConfig {
    let runtime = PathBuf::from(
        std::env::var_os("WLR_CEF_RUNTIME").expect("explicit exact CEF158 runtime is required"),
    );
    CefConfig::new(Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")), &runtime)
        .expect("exact trusted helper and runtime")
        .with_lifetime(CefLifetime::Bounded(Duration::from_secs(seconds)))
        .expect("explicit bounded geometry trial")
}

fn pixel(frame: &OwnedPaint, x: usize, y: usize) -> [u8; 4] {
    let offset = y * frame.stride + x * 4;
    frame.pixels[offset..offset + 4]
        .try_into()
        .expect("BGRA pixel")
}

fn css_pixel(frame: &OwnedPaint, x: u32, y: u32, scale120: u32) -> [u8; 4] {
    pixel(
        frame,
        (u64::from(x) * u64::from(scale120) / 120) as usize,
        (u64::from(y) * u64::from(scale120) / 120) as usize,
    )
}

fn bit_word(frame: &OwnedPaint, row: u32, scale120: u32) -> Option<u32> {
    let mut word = 0;
    for bit in 0..16 {
        match css_pixel(frame, 34 + bit * 6, row + 2, scale120) {
            [255, 255, 255, 255] => word |= 1 << bit,
            [0, 0, 0, 255] => {}
            _ => return None,
        }
    }
    Some(word)
}

fn validate_envelope(frame: &OwnedPaint, viewport: CefViewport, generation: u64) {
    assert_eq!(
        frame.generation, generation,
        "no stale delivered resize generation"
    );
    assert_eq!([frame.width, frame.height], viewport.physical_size());
    assert_eq!(frame.stride, frame.width as usize * 4);
    assert_eq!(frame.pixels.len(), frame.stride * frame.height as usize);
}

fn matches_geometry(frame: &OwnedPaint, viewport: CefViewport) -> bool {
    let [width, height] = viewport.css_size();
    let [dom_width, dom_height] = viewport.dom_inner_size();
    let scale = viewport.scale120();
    let right = frame.width as usize - 1;
    let bottom = frame.height as usize - 1;
    // Literal edge colors and CSS media rules are independent of JS geometry bits.
    pixel(frame, 0, 0) == [0, 0, 255, 255]
        && pixel(frame, right, 0) == [0, 255, 0, 255]
        && pixel(frame, 0, bottom) == [255, 0, 0, 255]
        && pixel(frame, right, bottom) == [0, 255, 255, 255]
        && pixel(frame, right, bottom / 2) == [86, 52, 18, 255]
        && pixel(frame, right / 2, bottom) == [86, 52, 18, 255]
        && css_pixel(frame, 12, 24, scale)
            == if width >= 1000 {
                [0, 200, 0, 255]
            } else {
                [0, 0, 200, 255]
            }
        && css_pixel(frame, 24, 24, scale)
            == if height >= width {
                [200, 100, 0, 255]
            } else {
                [0, 100, 200, 255]
            }
        && bit_word(frame, 32, scale) == Some(dom_width)
        && bit_word(frame, 38, scale) == Some(dom_height)
        && bit_word(frame, 44, scale) == Some(scale)
}

#[derive(Default)]
struct Delivery {
    frames: u64,
    bytes: u64,
    sequence_gaps: u64,
    last_sequence: u64,
    last_service: Option<Instant>,
    max_service_gap: Duration,
}
impl Delivery {
    fn serviced(&mut self) {
        let now = Instant::now();
        if let Some(previous) = self.last_service {
            self.max_service_gap = self.max_service_gap.max(now.duration_since(previous));
        }
        self.last_service = Some(now);
    }
    fn received(&mut self, frame: &OwnedPaint) {
        assert!(
            frame.sequence > self.last_sequence,
            "unique monotonic delivered sequence"
        );
        if self.last_sequence != 0 {
            self.sequence_gaps += frame.sequence - self.last_sequence - 1;
        }
        self.last_sequence = frame.sequence;
        self.frames += 1;
        self.bytes += frame.pixels.len() as u64;
    }
}

/// Authored progress is independent of transport sequence and incidental repaints.
#[derive(Default)]
struct AuthoredProgress {
    counter: Option<u16>,
    timestamp: Option<Duration>,
    last_advance: Duration,
}
impl AuthoredProgress {
    fn observe(
        &mut self,
        counter: u16,
        timestamp: Duration,
        elapsed: Duration,
    ) -> Result<bool, &'static str> {
        // A capture clock may have finite resolution, so equal timestamps are valid.
        // A backwards callback timestamp is never evidence of fresh authored work.
        if self.timestamp.is_some_and(|previous| timestamp < previous) {
            return Err("callback timestamp moved backwards");
        }
        let advanced = if let Some(previous) = self.counter {
            match counter.wrapping_sub(previous) {
                0 => false,
                1..=32767 => true,
                _ => return Err("authored counter moved backwards or by ambiguous half-range"),
            }
        } else {
            // Establish a baseline once. Repeated identical frames cannot renew it.
            self.last_advance = elapsed;
            false
        };
        if advanced {
            self.last_advance = elapsed;
        }
        self.counter = Some(counter);
        self.timestamp = Some(timestamp);
        Ok(advanced)
    }

    fn is_fresh(&self, elapsed: Duration) -> bool {
        elapsed.saturating_sub(self.last_advance) < Duration::from_secs(5)
    }
}

fn service_pause(session: &CefInstance) {
    // Partial frame/ACK work receives prompt service; do not impose8ms per2MiB.
    std::thread::sleep(Duration::from_millis(if session.needs_frame_service() {
        1
    } else {
        8
    }));
}

fn geometry_observation(frame: &OwnedPaint, viewport: CefViewport) -> String {
    let right = frame.width as usize - 1;
    let bottom = frame.height as usize - 1;
    let scale = viewport.scale120();
    format!(
        "sequence={}, timestamp={:?}, BGRA corners[TL,TR,BL,BR]={:?}, right_mid={:?}, bottom_mid={:?}, CSSmarkers[wide,portrait]={:?}, DOMbits[innerWidth,innerHeight,DPR120]={:?}",
        frame.sequence,
        frame.timestamp,
        [
            pixel(frame, 0, 0),
            pixel(frame, right, 0),
            pixel(frame, 0, bottom),
            pixel(frame, right, bottom)
        ],
        pixel(frame, right, bottom / 2),
        pixel(frame, right / 2, bottom),
        [
            css_pixel(frame, 12, 24, scale),
            css_pixel(frame, 24, 24, scale)
        ],
        [
            bit_word(frame, 32, scale),
            bit_word(frame, 38, scale),
            bit_word(frame, 44, scale)
        ]
    )
}

fn await_geometry(session: &mut CefInstance, viewport: CefViewport, delivery: &mut Delivery) {
    let deadline = Instant::now() + Duration::from_secs(8);
    let generation = session
        .view(wlr_web::CefViewId::FIRST)
        .unwrap()
        .generation();
    let mut observed_frames = 0u64;
    let mut pending_polls = 0u64;
    let mut last_observation = None;
    loop {
        if Instant::now() >= deadline {
            eprintln!(
                "geometry timeout requestedDIP={:?}, expectedDOM={:?}, physical={:?}, generation={generation}, observed_frames={observed_frames}, pending_polls={pending_polls}, total_delivered={}, last_observation={last_observation:?}",
                viewport.css_size(),
                viewport.dom_inner_size(),
                viewport.physical_size(),
                delivery.frames
            );
            panic!("final authored CSS/DPR paint: {}", session.diagnostics());
        }
        delivery.serviced();
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("public production frame transport")
        {
            CefPoll::Frame(frame) => {
                observed_frames += 1;
                if observed_frames == 1 {
                    println!(
                        "first geometry envelope requestedDIP={:?}, expectedDOM={:?}, scale120={}, expected_physical={:?}, observed={}x{}, stride={}, bytes={}, generation={}, sequence={}, observed_frames={observed_frames}, pending_polls={pending_polls}",
                        viewport.css_size(),
                        viewport.dom_inner_size(),
                        viewport.scale120(),
                        viewport.physical_size(),
                        frame.width,
                        frame.height,
                        frame.stride,
                        frame.pixels.len(),
                        frame.generation,
                        frame.sequence
                    );
                }
                validate_envelope(&frame, viewport, generation);
                delivery.received(&frame);
                let observation = geometry_observation(&frame, viewport);
                if observed_frames == 1 {
                    println!("first geometry pixels: {observation}");
                }
                last_observation = Some(observation);
                if matches_geometry(&frame, viewport) {
                    println!(
                        "geometry requestedDIP={:?}, expectedDOM={:?}, scale120={}, physical={:?}, generation={generation}, sequence={}, delivered={}, bytes={}, sequence_gaps={}, max_service_gap={:?}",
                        viewport.css_size(),
                        viewport.dom_inner_size(),
                        viewport.scale120(),
                        viewport.physical_size(),
                        frame.sequence,
                        delivery.frames,
                        delivery.bytes,
                        delivery.sequence_gaps,
                        delivery.max_service_gap
                    );
                    session
                        .view_mut(wlr_web::CefViewId::FIRST)
                        .unwrap()
                        .recycle_paint(frame)
                        .expect("return immutable canvas");
                    return;
                }
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .expect("return immutable canvas");
            }
            CefPoll::Stopped => panic!("stopped before final authored geometry"),
            CefPoll::Pending => pending_polls += 1,
        }
        service_pause(session);
    }
}

#[test]
fn exact_authored_geometry_cases_and_static_fixture_are_bounded() {
    for ((css, physical), dom) in CASES.into_iter().zip(DOM_CASES) {
        let viewport = CefViewport::new(css, 150).expect("bounded exact CSS geometry");
        assert_eq!(viewport.css_size(), css);
        assert_eq!(viewport.physical_size(), physical);
        assert_eq!(viewport.dom_inner_size(), dom);
        assert_eq!(viewport.scale120(), 150);
    }
    let root = fixture();
    WebAssets::open(&root, "static.html").expect("normal rooted static fixture");
    let html = std::fs::read_to_string(root.join("static.html")).expect("authored static entry");
    let geometry =
        std::fs::read_to_string(root.join("geometry.js")).expect("authored geometry script");
    assert!(!html.contains("animation.js"));
    assert!(!geometry.contains("requestAnimationFrame"));
    assert!(!geometry.contains("setInterval"));
    assert!(!geometry.contains("setTimeout"));
    let total: u64 = std::fs::read_dir(root)
        .expect("fixture directory")
        .map(|entry| {
            let metadata = entry
                .expect("fixture entry")
                .metadata()
                .expect("fixture metadata");
            assert!(metadata.is_file() && metadata.len() < 4 * 1024 * 1024);
            metadata.len()
        })
        .sum();
    assert!(total < 32 * 1024 * 1024);
}

#[test]
#[ignore = "requires exact CEF158, scaled production frame transport and sandbox; explicit WLR_CEF_RUNTIME"]
fn exact_css_scale_and_static_resize_publish_final_new_generation() {
    let first = CefViewport::new(CASES[0].0, 150).expect("odd scaled geometry");
    let assets = WebAssets::open(&fixture(), "static.html").expect("authored static project");
    let mut session = CefInstance::launch_project_scaled(&configuration(60), assets, first)
        .expect("bounded scaled production session");
    let mut delivery = Delivery::default();
    await_geometry(&mut session, first, &mut delivery);
    for (css, _) in &CASES[1..] {
        let viewport = CefViewport::new(*css, 150).expect("next exact CSS geometry");
        let old_generation = session
            .view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .generation();
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .resize_viewport(viewport)
            .expect("new scaled viewport");
        assert!(
            session
                .view(wlr_web::CefViewId::FIRST)
                .unwrap()
                .generation()
                > old_generation
        );
        await_geometry(&mut session, viewport, &mut delivery);
    }
    // Static final paint must be obtainable without an authored animation tick.
    // Incidental lifecycle repaints are allowed and counted, never a quietness oracle.
    let end = Instant::now() + Duration::from_millis(300);
    let final_viewport = CefViewport::new(CASES[CASES.len() - 1].0, 150).expect("final viewport");
    while Instant::now() < end {
        delivery.serviced();
        if let CefPoll::Frame(frame) = session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("static final service")
        {
            validate_envelope(
                &frame,
                final_viewport,
                session
                    .view(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .generation(),
            );
            delivery.received(&frame);
            assert!(matches_geometry(&frame, final_viewport));
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .recycle_paint(frame)
                .expect("return immutable canvas");
        }
        service_pause(&session);
    }
    println!(
        "static final observation: delivered={}, sequence_gaps={}, max_service_gap={:?}",
        delivery.frames, delivery.sequence_gaps, delivery.max_service_gap
    );
    session.stop().expect("owned static session cleanup");
    assert!(
        matches!(
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .poll_frame(),
            Ok(CefPoll::Stopped) | Err(_)
        ),
        "no late paint after stop"
    );
}

#[test]
#[ignore = "120second coordinated native trial; exact CEF158 and production transport; explicit WLR_CEF_RUNTIME"]
fn exact_edp_animation_delivers_observable_progress_for_120_seconds() {
    let viewport = CefViewport::new([2304, 1440], 150).expect("current eDP CSS/scale");
    let assets = WebAssets::open(&fixture(), "animated.html").expect("authored animated project");
    //120s observation plus explicit bounded startup/shutdown margin; never continuous fallback.
    let mut session = CefInstance::launch_project_scaled(&configuration(140), assets, viewport)
        .expect("bounded production animated session");
    let mut delivery = Delivery::default();
    await_geometry(&mut session, viewport, &mut delivery);
    // Exclude readiness/warmup paints from the measured120second delivery totals.
    delivery = Delivery {
        last_sequence: delivery.last_sequence,
        ..Delivery::default()
    };
    let started = Instant::now();
    let mut checkpoint = 0;
    let mut previous_count = delivery.frames;
    let mut authored = AuthoredProgress::default();
    let mut counter_changes = 0;
    let mut previous_changes = 0;
    let generation = session
        .view(wlr_web::CefViewId::FIRST)
        .unwrap()
        .generation();
    loop {
        // Check before consuming another frame too: an overdue arrival must not
        // erase an already expired authored-progress deadline after a service gap.
        assert!(
            authored.is_fresh(started.elapsed()),
            "no forward authored advancement for5seconds: {}",
            session.diagnostics()
        );
        delivery.serviced();
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("production delivered paint")
        {
            CefPoll::Frame(frame) => {
                validate_envelope(&frame, viewport, generation);
                delivery.received(&frame);
                assert!(
                    matches_geometry(&frame, viewport),
                    "exact animated CSS geometry"
                );
                let counter =
                    bit_word(&frame, 80, viewport.scale120()).expect("authored animation bits");
                if authored
                    .observe(
                        u16::try_from(counter).expect("sixteen authored bits"),
                        frame.timestamp,
                        started.elapsed(),
                    )
                    .expect("forward authored counter and nondecreasing callback timestamp")
                {
                    counter_changes += 1;
                }
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .expect("return immutable canvas");
            }
            CefPoll::Stopped => panic!("stopped before120second checkpoint"),
            CefPoll::Pending => {}
        }
        let elapsed = started.elapsed();
        assert!(
            authored.is_fresh(elapsed),
            "no forward authored advancement for5seconds: {}",
            session.diagnostics()
        );
        if elapsed >= Duration::from_secs([30, 90, 120][checkpoint]) {
            assert!(
                delivery.frames > previous_count && counter_changes > previous_changes,
                "independent authored progress in each checkpoint interval"
            );
            println!(
                "sustained elapsed={elapsed:?}, delivered={}, bytes={}, sequence_gaps={}, authored_changes={counter_changes}, delivered_fps={:.3}, max_service_gap={:?}",
                delivery.frames,
                delivery.bytes,
                delivery.sequence_gaps,
                delivery.frames as f64 / elapsed.as_secs_f64(),
                delivery.max_service_gap
            );
            previous_count = delivery.frames;
            previous_changes = counter_changes;
            checkpoint += 1;
            if checkpoint == 3 {
                break;
            }
        }
        service_pause(&session);
    }
    session.stop().expect("owned120second trial cleanup");
    assert!(
        matches!(
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .poll_frame(),
            Ok(CefPoll::Stopped) | Err(_)
        ),
        "no late paint after stop"
    );
}

#[test]
fn authored_counter_rejects_two_frame_replay_despite_fresh_timestamps() {
    let mut progress = AuthoredProgress::default();
    assert!(!progress.observe(1, Duration::ZERO, Duration::ZERO).unwrap());
    assert!(
        progress
            .observe(2, Duration::from_secs(1), Duration::from_secs(1))
            .unwrap()
    );
    assert!(
        progress
            .observe(1, Duration::from_secs(2), Duration::from_secs(2))
            .is_err()
    );
}

#[test]
fn unchanged_frames_do_not_extend_the_authored_watchdog() {
    let mut progress = AuthoredProgress::default();
    progress
        .observe(10, Duration::ZERO, Duration::ZERO)
        .unwrap();
    assert!(
        !progress
            .observe(10, Duration::from_secs(4), Duration::from_secs(4))
            .unwrap()
    );
    assert!(progress.is_fresh(Duration::from_secs(4)));
    assert!(!progress.is_fresh(Duration::from_secs(5)));
    assert!(
        !progress
            .observe(10, Duration::from_secs(5), Duration::from_secs(5))
            .unwrap()
    );
    assert!(!progress.is_fresh(Duration::from_secs(5)));
}

#[test]
fn authored_counter_wrap_is_forward_but_half_range_is_ambiguous() {
    let mut progress = AuthoredProgress::default();
    progress
        .observe(u16::MAX, Duration::ZERO, Duration::ZERO)
        .unwrap();
    // Equal capture timestamps are possible at finite clock precision.
    assert!(
        progress
            .observe(0, Duration::ZERO, Duration::from_secs(4))
            .unwrap()
    );
    assert!(progress.is_fresh(Duration::from_secs(8)));
    assert!(
        progress
            .observe(32768, Duration::from_secs(5), Duration::from_secs(5))
            .is_err()
    );
}

#[test]
fn forward_authored_counter_cannot_hide_a_backwards_timestamp() {
    let mut progress = AuthoredProgress::default();
    progress
        .observe(100, Duration::from_secs(2), Duration::ZERO)
        .unwrap();
    assert!(
        progress
            .observe(101, Duration::from_secs(1), Duration::from_secs(1))
            .is_err()
    );
}
