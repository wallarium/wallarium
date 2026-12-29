//! The whole loop against a compositor that answers a withdrawal as KWin does, and
//! against one whose monitor is off: it takes every commit and asks for no frame.
use super::*;
use crate::fake_compositor::{Compositor, Display, string};
use std::process::Command;

/// Set in the process that is the client: the loop finds its display by the environment.
const PROBE: &str = "WLR_TEST_WITHDRAWAL_CLIENT";
const TESTS: &str = "platform::wayland::withdrawal_compositor_tests::";
const GLOBALS: [(&str, u32); 4] = [
    ("wl_compositor", 6),
    ("xdg_wm_base", 6),
    ("wp_viewporter", 1),
    ("wp_fractional_scale_manager_v1", 1),
];

/// Shows nothing and gives way as soon as it knows its visual.
struct GivesWay {
    stop: StopToken,
    request: Option<VisualWithdrawalRequest>,
}
impl Presenter for GivesWay {
    type Error = std::io::Error;
    fn resize(&mut self, _: SurfaceSize) -> Result<(), Self::Error> {
        Ok(())
    }
    fn present(&mut self, _: Duration) -> Result<PresentOutcome, Self::Error> {
        Ok(PresentOutcome::Skipped)
    }
    fn visual_state(&mut self, expected: VisualBinding) -> Result<(), Self::Error> {
        if expected.size.scale120 == 180 {
            self.request = Some(VisualWithdrawalRequest {
                sequence: 1,
                expected,
            });
        }
        Ok(())
    }
    fn take_visual_withdrawal_request(&mut self) -> Option<VisualWithdrawalRequest> {
        self.request.take()
    }
    fn fence_visual(&mut self, _: VisualWithdrawalRequest) -> Result<VisualFence, Self::Error> {
        Ok(VisualFence::Fenced)
    }
    fn visual_withdrawn(&mut self, receipt: VisualWithdrawalReceipt) -> Result<(), Self::Error> {
        assert_eq!(receipt.binding.size.scale120, 180);
        println!("withdrawn");
        self.stop.stop();
        Ok(())
    }
    fn update(&mut self, _: Duration) -> Result<(), Self::Error> {
        Ok(())
    }
    fn shutdown(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Always has another frame to show.
struct Moving {
    size: PhysicalSize,
}
impl Presenter for Moving {
    type Error = std::io::Error;
    fn resize(&mut self, size: SurfaceSize) -> Result<(), Self::Error> {
        self.size = size.physical;
        Ok(())
    }
    fn present(&mut self, _: Duration) -> Result<PresentOutcome, Self::Error> {
        println!("frame {}x{}", self.size.width, self.size.height);
        Ok(PresentOutcome::Presented)
    }
}

fn options(stop: &StopToken, duration: Duration) -> RunOptions {
    RunOptions {
        pointer_policy: PointerPolicy::default(),
        mode: OutputMode::Preview {
            width: 1280,
            height: 720,
        },
        duration: Some(duration),
        max_fps: 30,
        fps_mode: FpsMode::default(),
        stop: stop.clone(),
        hold: SurfaceHold::default(),
        compositor_ipc: None,
    }
}

fn client() {
    let stop = StopToken::default();
    let report = run_inner(
        options(&stop, Duration::from_secs(5)),
        |_, _| {
            Ok::<_, FactoryError<std::io::Error>>(GivesWay {
                stop: stop.clone(),
                request: None,
            })
        },
        None,
    )
    .expect("a clean end");
    assert_eq!(report.reason, StopReason::Requested);
}

/// The objects the client made, by what the compositor does with them.
#[derive(Default)]
struct Objects {
    compositor: u32,
    shell: u32,
    scales: u32,
    surface: u32,
    xdg_surface: u32,
    toplevel: u32,
    scale: u32,
}

fn scale(compositor: &mut Compositor, object: u32, scale120: u32) {
    compositor.event(object, 0, &scale120.to_ne_bytes());
}

/// What the compositor does once it has configured the surface.
#[derive(Clone, Copy)]
enum Then {
    /// Serves the client until its surface has lost its buffer and it asks for
    /// an answer, which comes after this time.
    AnswersAfter(Duration),
    /// Gives the surface another scale. No frame callback is ever answered.
    Rescales,
}

fn serve(compositor: &mut Compositor, then: Then) {
    const DISPLAY: u32 = 1;
    compositor.advertise(&GLOBALS);
    let mut known = Objects::default();
    let (mut configured, mut withdrawn) = (false, false);
    loop {
        let (object, opcode, arguments) = compositor.request();
        let word = |bytes: Option<&[u8; 4]>| bytes.map_or(0, |bytes| u32::from_ne_bytes(*bytes));
        let (first, id) = (word(arguments.first_chunk()), word(arguments.last_chunk()));
        if object == DISPLAY && opcode == 0 {
            if withdrawn && let Then::AnswersAfter(time) = then {
                std::thread::sleep(time);
            }
            compositor.done(id);
            if withdrawn {
                // The surface is on no output now: the scale of none is 1.
                scale(compositor, known.scale, 120);
                return;
            }
        } else if let Some(global) = GLOBALS.iter().find(|(interface, _)| {
            // wl_registry.bind names the interface.
            arguments.len() > 12 && arguments[4..].starts_with(&string(interface))
        }) {
            match global.0 {
                "wl_compositor" => known.compositor = id,
                "xdg_wm_base" => known.shell = id,
                "wp_fractional_scale_manager_v1" => known.scales = id,
                _ => {}
            }
        } else if object == known.compositor && opcode == 0 {
            known.surface = id;
        } else if object == known.shell && opcode == 2 {
            known.xdg_surface = first;
        } else if object == known.xdg_surface && opcode == 1 {
            known.toplevel = id;
        } else if object == known.scales && opcode == 1 {
            known.scale = first;
        } else if object == known.surface && opcode == 1 {
            withdrawn = configured && first == 0;
        } else if object == known.surface && opcode == 6 && !configured {
            configured = true;
            // No size of its own, no states.
            compositor.event(known.toplevel, 0, &[0; 12]);
            scale(compositor, known.scale, 180);
            compositor.event(known.xdg_surface, 0, &1_u32.to_ne_bytes());
            if matches!(then, Then::Rescales) {
                std::thread::sleep(Duration::from_millis(500));
                scale(compositor, known.scale, 240);
                return;
            }
        }
    }
}

/// KWin answers the withdrawal and tells the surface scale 1 in the same breath.
#[test]
fn a_surface_told_the_scale_of_no_output_is_withdrawn() {
    withdraws(
        "a_surface_told_the_scale_of_no_output_is_withdrawn",
        Duration::ZERO,
    );
}

/// A compositor on a busy machine takes a second to answer. That is no failure:
/// the process leaves clean.
#[test]
fn a_late_answer_still_withdraws_the_surface() {
    withdraws(
        "a_late_answer_still_withdraws_the_surface",
        Duration::from_secs(1),
    );
}

fn withdraws(test: &str, answers_after: Duration) {
    if std::env::var_os(PROBE).is_some() {
        return client();
    }
    let text = run_client(test, Then::AnswersAfter(answers_after));
    assert!(text.contains("withdrawn"), "{text}");
}

/// With the monitor off the compositor asks for no frame, and a second present
/// would wait for it inside the driver. New images have none before them.
#[test]
fn a_monitor_that_is_off_gets_one_frame_for_each_configuration() {
    let test = "a_monitor_that_is_off_gets_one_frame_for_each_configuration";
    if std::env::var_os(PROBE).is_some() {
        let report = run_inner(
            options(&StopToken::default(), Duration::from_secs(2)),
            |_, size| {
                Ok::<_, FactoryError<std::io::Error>>(Moving {
                    size: size.physical,
                })
            },
            None,
        )
        .expect("a clean end");
        assert_eq!(report.reason, StopReason::Deadline);
        return;
    }
    let text = run_client(test, Then::Rescales);
    let frames: Vec<_> = text
        .lines()
        .filter(|line| line.contains("frame "))
        .collect();
    assert_eq!(frames.len(), 2, "{text}");
    assert!(frames[0].ends_with("frame 1920x1080"), "{text}");
    assert!(frames[1].ends_with("frame 2560x1440"), "{text}");
}

/// What the client of `test` printed until its clean end.
fn run_client(test: &str, then: Then) -> String {
    let display = Display::new("withdrawal");
    let child = Command::new(std::env::current_exe().expect("this test"))
        .args(["--exact", &format!("{TESTS}{test}"), "--nocapture"])
        .env(PROBE, "1")
        .env("WAYLAND_DISPLAY", display.path())
        .env_remove("WAYLAND_SOCKET")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("the client");
    let mut compositor = display.accept();
    serve(&mut compositor, then);
    let output = child.wait_with_output().expect("the client ends");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    text
}
