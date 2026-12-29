//! Parking of an independent display process through its real control:
//! refusals, protocol fences and the show frame's clock endpoint without a
//! platform; with `bench`, the whole park and show over the wire against the
//! sim platform loop.
use super::*;
use crate::manager::DescriptorError;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const LAUNCH: Ticket = Ticket {
    request: 7,
    connection: 3,
};

fn control() -> (WorkerControl, std::sync::mpsc::Receiver<Value>) {
    let (control, events) = WorkerControl::for_test(LAUNCH);
    control
        .set_show_terms(ShowTerms::new(
            TOKEN,
            true,
            &crate::config::WallpaperAudio::default(),
        ))
        .unwrap();
    (control, events)
}

fn bind(control: &WorkerControl, profile: ParkProfile) {
    control.set_park_terms(profile, Arc::default()).unwrap();
}

fn park(nonce: u64) -> Value {
    json!({"command":"park","request":LAUNCH.request,"nonce":nonce})
}

fn show_frame(request: u64, hosted: bool) -> Value {
    json!({"command":"show","request":request,"connection":4,"desktop":{"muted":false},
        "sound":{"audio":{"volume":40},"controller_audio":hosted,
            "audio_endpoint":hosted.then_some(TOKEN)},
        "pointer":true})
}

fn next(events: &std::sync::mpsc::Receiver<Value>, name: &str) -> Value {
    loop {
        let event = events
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap_or_else(|error| panic!("no {name} event: {error}"));
        if event["event"] == name {
            return event;
        }
    }
}

/// A process that cannot park says why at once and keeps showing its request.
#[test]
fn a_process_that_cannot_park_refuses_at_once_and_keeps_showing() {
    for profile in [
        None,
        Some(ParkProfile::Web),
        Some(ParkProfile::Video {
            output: wlr_video::VideoOutput::RgbaSrgb,
            own_sound: true,
        }),
    ] {
        let (control, events) = control();
        if let Some(profile) = profile {
            bind(&control, profile);
        }
        let sequence = control.geometry_changed(None).unwrap();
        control.prepared(8, 4, 128).unwrap();
        control.command_for_test(&park(5)).unwrap();
        let refused = next(&events, "park-refused");
        assert_eq!(
            (&refused["nonce"], &refused["request"]),
            (&json!(5), &json!(7))
        );
        assert!(
            refused["reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty())
        );
        assert_eq!(
            control.surface_hold().receipt(),
            None,
            "{profile:?}: no hold"
        );
        control
            .command_for_test(&json!({"command":"activate","sequence":sequence}))
            .expect("the refused process still serves its request");
    }
}

/// A Scene and a software-decoded silent Video park; its own Video sound or
/// a Web page does not (decision point 6).
#[test]
fn only_a_scene_or_a_silent_software_video_may_park() {
    let silent = ParkProfile::Video {
        output: wlr_video::VideoOutput::RgbaSrgb,
        own_sound: false,
    };
    assert_eq!(ParkProfile::Scene.refusal(), None);
    assert_eq!(silent.refusal(), None);
    assert!(ParkProfile::Web.refusal().is_some());
    assert!(
        ParkProfile::Video {
            output: wlr_video::VideoOutput::RgbaSrgb,
            own_sound: true,
        }
        .refusal()
        .is_some()
    );
}

/// A wallpaper that leaves the screen owes no picture.
#[test]
fn a_parking_process_drops_its_picture_request() {
    let (control, _events) = control();
    bind(&control, ParkProfile::Scene);
    let ask = json!({"command":"save-still",
        "still":{"id":1,"output":"A","path":"/cache/still.jpg"}});
    control.command_for_test(&ask).unwrap();
    control.command_for_test(&park(5)).unwrap();
    assert_eq!(control.stills().take(None), None);
    assert!(control.command_for_test(&ask).is_err());
}

/// `park` names the request being shown; anything else is a defect of the
/// manager, as is a show of a process that is not parked.
#[test]
fn park_and_show_outside_their_phase_are_protocol_errors() {
    let (control, _events) = control();
    bind(&control, ParkProfile::Scene);
    let stale = json!({"command":"park","request":6,"nonce":1});
    assert!(control.command_for_test(&stale).is_err());
    assert!(control.show(&show_frame(9, false), Vec::new()).is_err());
    control.command_for_test(&park(1)).unwrap();
    assert!(
        control.command_for_test(&park(2)).is_err(),
        "a second park while parking"
    );
    assert!(
        control
            .command_for_test(&json!({"command":"activate","sequence":0}))
            .is_err(),
        "a parking process serves no request"
    );
    control
        .command_for_test(&json!({"command":"status"}))
        .expect("status while parking");
}

/// The show frame brings exactly the clock endpoint its sound announces.
#[test]
fn show_takes_only_the_endpoint_its_hosted_sound_announces() {
    use std::os::unix::net::UnixDatagram;
    let endpoint = || OwnedFd::from(UnixDatagram::pair().unwrap().1);
    let hosted = show_frame(9, true);
    let silent = show_frame(9, false);
    let refusal = |sound: &Value, descriptors| {
        *audio_endpoint(DescriptorFrame::Show, sound, TOKEN, descriptors)
            .unwrap_err()
            .downcast_ref::<DescriptorError>()
            .expect("typed refusal")
    };
    assert!(
        audio_endpoint(
            DescriptorFrame::Show,
            &hosted["sound"],
            TOKEN,
            vec![endpoint()]
        )
        .unwrap()
        .is_some()
    );
    assert_eq!(
        refusal(&hosted["sound"], Vec::new()),
        DescriptorError::Missing(DescriptorFrame::Show)
    );
    assert_eq!(
        refusal(&silent["sound"], vec![endpoint()]),
        DescriptorError::Unexpected(DescriptorFrame::Show, 1)
    );
    assert!(
        audio_endpoint(DescriptorFrame::Show, &silent["sound"], TOKEN, Vec::new())
            .unwrap()
            .is_none()
    );
}

/// The worker side of one sim output, making the same control calls as the
/// independent Shared presenter: factory entry and configure, prepared once
/// the source is ready, first present of the current identity, retirement.
#[cfg(feature = "bench")]
mod sim {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use wlr_platform::{PresentOutcome, Presenter, SurfaceSize, sim::SimDisplay};

    pub(super) struct Output {
        pub(super) control: WorkerControl,
        pub(super) display: Arc<SimDisplay>,
        pub(super) retired: Arc<AtomicUsize>,
        pub(super) requested: Option<(u64, u64)>,
    }

    impl Presenter for Output {
        type Error = std::io::Error;
        fn resize(&mut self, _: SurfaceSize) -> Result<(), Self::Error> {
            Ok(())
        }
        fn update(&mut self, _: Duration) -> Result<(), Self::Error> {
            if self.control.needs_preparation() {
                self.control
                    .prepared(8, 4, 128)
                    .map_err(std::io::Error::other)?;
            }
            Ok(())
        }
        fn presentation_allowed(&self) -> bool {
            self.control.presentation_allowed()
        }
        fn take_submission_request(&mut self) -> bool {
            let identity = self.control.submission_identity();
            self.requested.replace(identity) != Some(identity)
        }
        fn present(&mut self, _: Duration) -> Result<PresentOutcome, Self::Error> {
            let identity = self.control.submission_identity();
            let Some(image) = self.display.acquire() else {
                return Ok(PresentOutcome::Skipped);
            };
            self.display.present(image, Some(Instant::now()));
            self.control
                .first_present_submitted(identity)
                .map_err(std::io::Error::other)?;
            Ok(PresentOutcome::Presented)
        }
        fn shutdown(&mut self) -> Result<(), Self::Error> {
            self.retired.fetch_add(1, Ordering::AcqRel);
            self.control.native_retiring();
            self.control
                .native_retired(true)
                .map_err(std::io::Error::other)
        }
    }
}

/// Park over the wire: `parked` only after the surface is gone, the hosted
/// clock endpoint closed, no wakeups while parked; show: the new request's
/// configure, prepared and first present, with the clock endpoint that came
/// on the show frame's first byte.
#[cfg(feature = "bench")]
#[test]
fn a_parked_process_sleeps_and_shows_the_new_request_through_the_ordinary_path() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::fd::AsFd;
    use std::os::unix::net::{UnixDatagram, UnixStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use wlr_platform::sim::{SimConfig, SimDisplay};

    let (control, receiver) = control();
    bind(&control, ParkProfile::Scene);
    // The launch's hosted sound, as the bootstrap attaches it.
    control.set_controller_audio(true);
    let (launch_clock, launch_endpoint) = UnixDatagram::pair().unwrap();
    control
        .attach_hosted_sound(
            launch_endpoint,
            crate::managed_audio::ipc::Identity::new(LAUNCH.request, TOKEN).unwrap(),
        )
        .unwrap();
    let (waits, wire_waits) = std::sync::mpsc::sync_channel(1024);
    control.0.wire_wait_probe.set(waits).unwrap();
    let (manager, worker) = UnixStream::pair().unwrap();
    let wire = {
        let control = control.clone();
        std::thread::spawn(move || super::super::worker_wire(worker, &control, receiver))
    };
    let display = SimDisplay::new(SimConfig {
        refresh_hz: 60.0,
        jitter: Duration::ZERO,
        acquire_delay: Duration::ZERO,
        idle_callback: None,
        callback_jitter: Duration::ZERO,
        size: wlr_platform::PhysicalSize {
            width: 8,
            height: 4,
        },
    });
    let (made, retired) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let platform = {
        let (control, display, made, retired) = (
            control.clone(),
            Arc::clone(&display),
            Arc::clone(&made),
            Arc::clone(&retired),
        );
        let options = wlr_platform::RunOptions {
            pointer_policy: wlr_platform::PointerPolicy::Passthrough,
            mode: wlr_platform::OutputMode::Background {
                output: "sim-parked".into(),
            },
            duration: None,
            max_fps: 60,
            fps_mode: wlr_platform::FpsMode::Cap,
            stop: control.stop_token(),
            hold: control.surface_hold(),
            compositor_ipc: None,
        };
        std::thread::spawn(move || {
            let factory = |_, _| -> Result<_, wlr_platform::FactoryError<std::io::Error>> {
                made.fetch_add(1, Ordering::AcqRel);
                control
                    .factory_enter()
                    .and_then(|()| control.geometry_changed(None))
                    .map_err(|error| {
                        wlr_platform::FactoryError::Fatal(std::io::Error::other(error))
                    })?;
                Ok(sim::Output {
                    control: control.clone(),
                    display: Arc::clone(&display),
                    retired: Arc::clone(&retired),
                    requested: None,
                })
            };
            let result = wlr_platform::sim::run(options, Arc::clone(&display), factory);
            control
                .finish(
                    &result
                        .as_ref()
                        .map(drop)
                        .map_err(|error| anyhow::anyhow!("{error}")),
                )
                .unwrap();
            result
        })
    };
    let mut events = BufReader::new(manager.try_clone().unwrap());
    let waited = std::cell::Cell::new(false);
    let mut until = |name: &str| -> Value {
        loop {
            let mut line = String::new();
            events.read_line(&mut line).expect("worker event");
            let event: Value = serde_json::from_str(&line).expect("event JSON");
            waited.set(waited.get() || event["event"] == "waiting-for-output");
            if event["event"] == name {
                return event;
            }
        }
    };
    let send = |frame: &Value| {
        let mut bytes = serde_json::to_vec(frame).unwrap();
        bytes.push(b'\n');
        (&manager).write_all(&bytes).unwrap();
    };

    // Shown at launch: request 7 presents.
    let prepared = until("prepared");
    assert_eq!(prepared["request"], 7);
    send(&json!({"command":"activate","sequence":prepared["sequence"]}));
    assert_eq!(until("first-present-submitted")["request"], 7);

    control.note_picture_time(Duration::from_millis(1_234));
    send(&park(5));
    let parked = until("parked");
    assert_eq!(
        retired.load(Ordering::Acquire),
        1,
        "the surface is gone before the receipt"
    );
    assert_eq!(parked["request"], 7);
    assert_eq!(parked["nonce"], 5);
    assert_eq!(
        parked["report"],
        json!({"gpu_bytes":0,"sound":"released","position_ns":1_234_000_000})
    );
    assert!(!waited.get(), "a parked surface waits for no output");
    assert!(
        launch_clock.send(b"x").is_err(),
        "the launch's clock endpoint stayed open"
    );
    assert!(
        control
            .command_for_test(&json!({"command":"activate","sequence":prepared["sequence"]}))
            .is_err(),
        "a parked process serves no request"
    );

    // Parked: neither the platform loop nor the wire wakes.
    std::thread::sleep(Duration::from_millis(50));
    while wire_waits.try_recv().is_ok() {}
    let before = display.stats();
    std::thread::sleep(Duration::from_millis(400));
    let parked_stats = display.stats().since(&before);
    assert_eq!(
        (parked_stats.loop_iterations, parked_stats.presents),
        (0, 0),
        "the parked platform loop woke"
    );
    assert!(wire_waits.try_recv().is_err(), "the parked wire woke");

    // Show request 9 with a new clock endpoint on the frame's first byte.
    let (clock, endpoint) = UnixDatagram::pair().unwrap();
    let mut frame = serde_json::to_vec(&show_frame(9, true)).unwrap();
    frame.push(b'\n');
    crate::manager::write_bounded_with(
        &manager,
        &frame,
        Some(endpoint.as_fd()),
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    drop(endpoint);
    let configuring = until("configuring");
    assert!(waited.get(), "a shown process waits for its output");
    assert_eq!(
        (&configuring["request"], &configuring["connection"]),
        (&json!(9), &json!(4))
    );
    let prepared = until("prepared");
    assert_eq!(
        (&prepared["request"], &prepared["sequence"]),
        (&json!(9), &configuring["sequence"])
    );
    send(&json!({"command":"activate","sequence":prepared["sequence"]}));
    assert_eq!(until("first-present-submitted")["request"], 9);
    assert_eq!(made.load(Ordering::Acquire), 2, "one new surface");
    assert!(control.controller_audio(), "the show's sound is hosted");
    assert!(
        control.0.hosted_sound.lock().unwrap().is_some(),
        "the show's clock endpoint is read"
    );

    send(&json!({"command":"stop"}));
    assert_eq!(until("retired")["request"], 9);
    let report = platform.join().unwrap().expect("sim run");
    assert_eq!(report.reason, wlr_platform::StopReason::Requested);
    wire.join().unwrap().expect("wire");
    assert!(control.release_hosted_sound().unwrap());
    drop(clock);
}
