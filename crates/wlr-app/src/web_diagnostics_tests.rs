//! Pure data and owned full-pipe tests of the actual Web trace/capture methods.
use super::*;
use std::{
    fs::File,
    io::{Read, Write},
    os::fd::OwnedFd,
    process::{Child, Command, Stdio},
};

/// A playback without a browser, with its one page.
pub(super) fn empty_playback() -> (WebPlayback, WebPageId) {
    let (pages, page) = PageSet::launched(
        CefViewport::new([2, 2], 120).unwrap(),
        WebPage::new(CefViewId::FIRST, 1),
    );
    let playback = WebPlayback {
        desktop: DesktopActivity::default(),
        paint_rate: PaintRate::default(),
        diagnostics: Box::new(WebDiagnostics {
            started: Some(Instant::now()),
            ..WebDiagnostics::default()
        }),
        retired_packet: None,
        diagnostics_finalized: false,
        pages,
        trace: Some(WebTrace::new(Instant::now())),
        session: None,
        gpu_frames: None,
        capture_waits_for_ready: false,
        recovery: None,
        recovery_requested: false,
        restarts: CefRestarts::default(),
        cleanup_failure: None,
        spectrum: SpectrumForwarding::default(),
        monitor: None,
        monitor_health: crate::audio::MonitorHealth::default(),
        analysis: crate::audio::AnalysisReporter::new(None),
        page_report: page_status::PageReport::default(),
        pcm: None,
        management: None,
        group: None,
    };
    (playback, page)
}
#[test]
fn explicit_start_is_independent_and_failed_retirement_is_not_exportable() {
    let (mut playback, _page) = empty_playback();
    playback.cleanup_failure = Some("retained fixture cleanup failure".into());
    assert!(playback.take_retired_packet().is_none());
    playback.sample_diagnostic_start();
    let first = playback.diagnostics.start.as_ref().unwrap().elapsed;
    playback.sample_diagnostic_start();
    assert_eq!(playback.diagnostics.start.as_ref().unwrap().elapsed, first);
    assert_eq!(playback.diagnostics.start_requests, 2);
    assert!(
        playback
            .diagnostics
            .start
            .as_ref()
            .unwrap()
            .provider
            .is_none()
    );
    assert!(
        playback.stop().is_err(),
        "retained cleanup failure must refuse successful retirement"
    );
    assert!(playback.take_retired_packet().is_none());
}
fn capped_sample() -> WebDiagnosticSample {
    WebDiagnosticSample {
        elapsed: Duration::from_secs(1),
        identity: None,
        provider: Some(DiagnosticText::new(
            "\u{1}".repeat(WEB_SAMPLE_BYTES + 1),
            WEB_SAMPLE_BYTES,
        )),
        trace: Some(DiagnosticText::new(
            "\u{2}".repeat(WEB_TRACE_BYTES + 1),
            WEB_TRACE_BYTES,
        )),
    }
}
#[test]
fn json_packet_escape_bound_and_explicit_loss_are_preserved() {
    let mut data = WebDiagnostics {
        start: Some(capped_sample()),
        initial_provider: Some(capped_sample()),
        start_requests: 1,
        ..WebDiagnostics::default()
    };
    for _ in 0..4 {
        data.warning("\u{3}".repeat(WEB_WARNING_BYTES + 7));
    }
    let packet = WebRetiredPacket {
        data,
        final_sample: capped_sample(),
        trace_samples: 4,
        trace_truncated: 3,
        first_trace: Some(DiagnosticText::new(
            "\u{4}".repeat(WEB_TRACE_BYTES),
            WEB_TRACE_BYTES,
        )),
        latest_trace: Some(DiagnosticText::new(
            "\u{5}".repeat(WEB_TRACE_BYTES),
            WEB_TRACE_BYTES,
        )),
    };
    let json = packet.into_json();
    assert_eq!(json["status"], "WEB_RETIRED_UNVERIFIED_DIAGNOSTICS");
    assert_eq!(json["warnings_overwritten"], 2);
    assert_eq!(json["warning_truncated_bytes"], 28);
    assert_eq!(json["trace_overwritten"], 2);
    assert_eq!(json["trace_truncated_bytes"], 3);
    assert_eq!(json["start"]["provider"]["truncated_bytes"], 1);
    assert!(json["first_cef"].is_null() && json["latest_cef"].is_null());
    assert!(json["measurement"].as_str().unwrap().starts_with("UNKNOWN"));
    assert!(serde_json::to_vec(&json).unwrap().len() <= WEB_PACKET_JSON_BYTES);
    const { assert!(6 * WEB_PACKET_TEXT_BYTES + 65536 <= WEB_PACKET_JSON_BYTES) };
}
#[test]
fn held_stderr_trace_child() {
    if std::env::var_os("WLR_APP_TEST_FULL_STDERR").is_none() {
        return;
    }
    let (mut playback, _page) = empty_playback();
    playback.sample_diagnostic_start();
    for _ in 0..32 {
        let (viewport, generation) = playback.trace_viewport();
        let trace = playback.trace.as_mut().unwrap();
        trace.emitted = Instant::now() - Duration::from_secs(6);
        trace.updates = trace.updates.saturating_add(1);
        trace.emit(viewport, generation, false);
        playback
            .diagnostics
            .warning("retained warning, not a stderr write".into());
    }
    // Exercise the real retained-cleanup-failure branch while actual stop captures
    // its final trace. Absence of a native owner alone is not an error.
    playback.cleanup_failure = Some("retained fixture cleanup failure".into());
    assert!(playback.stop().is_err());
    assert!(playback.take_retired_packet().is_none());
    let trace = playback.trace.as_ref().unwrap();
    assert_eq!(trace.samples, 33);
    assert!(trace.finalized);
    assert!(
        trace
            .latest
            .as_ref()
            .unwrap()
            .text
            .contains("web-trace final=true")
    );
    assert!(playback.diagnostics.start.is_some());
    assert_eq!(playback.diagnostics.warnings, 32);
    println!(
        "\nAPP_TRACE_FULL_PIPE completed actual_trace_samples={} actual_stop_capture=true retirement=UNKNOWN",
        trace.samples
    );
    std::io::stdout().flush().unwrap();
}
struct OwnedChild(Child);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[test]
fn actual_web_trace_and_stop_capture_do_not_wait_for_full_stderr() {
    let (reader, writer) = std::io::pipe().unwrap();
    let reader = File::from(OwnedFd::from(reader));
    let mut writer = File::from(OwnedFd::from(writer));
    let flags = rustix::fs::fcntl_getfl(&writer).unwrap();
    rustix::fs::fcntl_setfl(&writer, flags | rustix::fs::OFlags::NONBLOCK).unwrap();
    let mut filled = 0;
    loop {
        match writer.write(&[0; 4096]) {
            Ok(n) => {
                filled += n;
                assert!(filled <= 1024 * 1024);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            other => panic!("fill owned stderr: {other:?}"),
        }
    }
    rustix::fs::fcntl_setfl(&writer, flags & !rustix::fs::OFlags::NONBLOCK).unwrap();
    let mut child = OwnedChild(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "web::diagnostic_tests::held_stderr_trace_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("WLR_APP_TEST_FULL_STDERR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(writer))
            .spawn()
            .unwrap(),
    );
    let began = Instant::now();
    let deadline = began + Duration::from_secs(4);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "actual WebTrace/stop waited for full stderr"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(status.code(), Some(0));
    let mut output = String::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .take(16385)
        .read_to_string(&mut output)
        .unwrap();
    assert!(output.len() <= 16384);
    assert!(output.contains("APP_TRACE_FULL_PIPE completed"), "{output}");
    assert_eq!(
        rustix::io::ioctl_fionread(&reader).unwrap() as usize,
        filled,
        "reader stayed held/full"
    );
    println!(
        "actual App WebTrace/capture elapsed_ms={} owned_reap=true filled={filled}",
        began.elapsed().as_millis()
    );
}

#[test]
fn old_retirement_count_cannot_open_packet_for_current_failed_owner() {
    let (mut playback, _page) = empty_playback();
    playback.diagnostics.retirement_count = 1; // An older retired epoch is not this stop result.
    playback.cleanup_failure = Some("new owner retirement remains unknown".into());
    assert!(playback.stop().is_err());
    assert!(playback.take_retired_packet().is_none());
}
#[test]
fn packet_moves_are_send_and_utf8_caps_are_exact() {
    fn send<T: Send>() {}
    send::<WebRetiredPacket>();
    let text = DiagnosticText::new("😀".repeat(100), 7);
    assert_eq!(text.text, "😀");
    assert_eq!(text.truncated, 396);
}

#[test]
fn assigned_packet_moves_once_but_cannot_bypass_pending_gate() {
    // Pure private data/ownership seam, NOT an actual successful native Web stop.
    let (mut playback, _page) = empty_playback();
    let final_sample = playback.diagnostic_sample();
    playback.retired_packet = Some(Box::new(WebRetiredPacket {
        data: WebDiagnostics::default(),
        final_sample,
        first_trace: None,
        latest_trace: None,
        trace_samples: 0,
        trace_truncated: 0,
    }));
    assert!(playback.take_retired_packet().is_none());
    playback.diagnostics_finalized = true;
    assert!(playback.take_retired_packet().is_some());
    assert!(playback.take_retired_packet().is_none());
}

#[test]
fn desktop_policy_web_requires_matching_live_session_active_ack_and_replays_recovery() {
    use wlr_web::{CefBrowserActivity as Request, CefBrowserActivityStatus as Status};
    let mut a = DesktopActivity::default();
    let b = DesktopActivity::default();
    // The request page `a` last submitted.
    let mut sent = None;
    assert_eq!(
        a.request(sent, 1),
        None,
        "disabled policy does not touch legacy/default transport"
    );
    a.set(true);
    assert_eq!(a.request(sent, 1), Some(Request::Paused));
    sent = Some((1, true));
    assert!(
        !a.active(sent, 1, Status::Active),
        "old active observation cannot satisfy a desired pause"
    );
    assert!(!a.active(sent, 1, Status::Pausing));
    assert!(!a.active(sent, 1, Status::Paused));
    assert!(
        b.active(None, 2, Status::Active),
        "other browser remains independent"
    );
    a.set(false);
    assert!(
        !a.active(sent, 1, Status::Active),
        "request has not reached this session yet"
    );
    assert_eq!(a.request(sent, 1), Some(Request::Active));
    sent = Some((1, false));
    assert!(!a.active(sent, 1, Status::Resuming));
    assert!(
        a.active(sent, 1, Status::Active),
        "post-poll matching Active may admit the sole fresh static paint"
    );
    assert!(
        !a.active(sent, 2, Status::Active),
        "old session cache is not an applied receipt for replacement"
    );
    assert_eq!(a.request(sent, 2), Some(Request::Active));
    a.set(true);
    sent = Some((2, true));
    assert_eq!(
        a.request(sent, 3),
        Some(Request::Paused),
        "recovered browser inherits current pause before source polling"
    );
}

/// The surface can come back before the browser hears of the pause. A page
/// that does not change paints no more, so its staged paint must survive.
#[test]
fn a_pause_taken_back_before_an_update_keeps_the_staged_paint() {
    let (mut playback, page) = empty_playback();
    let view = playback.pages.get_mut(page.number()).unwrap();
    view.bound_view_mut().unwrap().staged = Some(OwnedPaint {
        width: 2,
        height: 2,
        stride: 8,
        pixels: vec![255; 16].into(),
        timestamp: Duration::ZERO,
        sequence: 1,
        generation: 1,
    });
    playback.set_desktop_paused(true);
    playback.set_desktop_paused(false);
    assert!(playback.has_frame(&page).unwrap());
}

#[test]
fn journal_child() {
    if std::env::var_os("WLR_APP_TEST_JOURNAL").is_none() {
        return;
    }
    let (mut playback, _page) = empty_playback();
    playback.trace = None;
    playback
        .recreate_browser("the page lost WebGL with the browser's GPU process\nall it said")
        .unwrap();
    let (mut playback, _page) = empty_playback();
    playback.trace = None;
    playback.attach_monitor("default-monitor").unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while playback.diagnostics.warnings == 0 {
        assert!(Instant::now() < until, "no sound server is there");
        // Without a browser the spectrum itself has nowhere to go.
        let _ = playback.update();
        std::thread::sleep(Duration::from_millis(5));
    }
}
#[test]
fn a_new_browser_and_a_lost_spectrum_are_in_the_journal_without_a_trace() {
    let empty = std::env::temp_dir().join(format!("wlr-journal-{}", std::process::id()));
    std::fs::create_dir(&empty).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "web::diagnostic_tests::journal_child",
            "--nocapture",
        ])
        .env("WLR_APP_TEST_JOURNAL", "1")
        .env_remove("WLR_WEB_TRACE")
        .env("XDG_RUNTIME_DIR", &empty)
        .env("PULSE_SERVER", format!("unix:{}/none", empty.display()))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    std::fs::remove_dir_all(&empty).unwrap();
    let journal = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{journal}");
    let told = |start: &str| {
        journal
            .lines()
            .filter(|line| line.starts_with(start))
            .count()
    };
    assert_eq!(
        told("web: the page lost WebGL with the browser's GPU process; starting the browser again"),
        1,
        "{journal}"
    );
    assert_eq!(told("web: output MONITOR unavailable"), 1, "{journal}");
}
