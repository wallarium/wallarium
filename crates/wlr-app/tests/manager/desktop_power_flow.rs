//! From a niri event to the effect on each output: the visibility detector
//! classifies, `Policy::update` applies the one hide delay, and the decision
//! under the default power policies is Cap(15) (occluded), Pause (fullscreen)
//! or Run (open, unknown).
use super::*;
use crate::config::power::{Action, OutputPower};
use crate::manager_runtime::desktop_policy::{
    Effect, HIDE_DELAY, Mode, Policy, Signal, SignalUpdate, group_targets,
};
use std::io::Write;
use wlr_platform::desktop::{
    Size,
    test_support::{Detector, HALF, OUT, SIZE, floating, niri_source, tiled, workspace},
};

const HDMI: &str = "HDMI-A-1";
const HDMI_SIZE: Size = Size {
    width: 1920.,
    height: 1080.,
};

/// Detector plus policy as the manager loop drives them: every event bumps the
/// source revision, every probe is a loop iteration at `now`.
struct Flow {
    detector: Detector,
    policy: Policy,
    revision: u64,
    start: Instant,
}

impl Flow {
    /// `eDP-1` (workspaces 1 active, 2 empty) and `HDMI-A-1` (workspace 3
    /// active), both without windows.
    fn new() -> Self {
        let mut detector = Detector::default();
        detector.set_output(OUT, Some(SIZE)).unwrap();
        detector.set_output(HDMI, Some(HDMI_SIZE)).unwrap();
        detector.on_event(&json!({"WorkspacesChanged":{"workspaces":[
            workspace(1, OUT, true, None),
            workspace(2, OUT, false, None),
            workspace(3, HDMI, true, None),
        ]}}));
        detector.on_event(&json!({"WindowsChanged":{"windows":[]}}));
        let mut policy = Policy::default();
        policy.configure(Mode::Auto).unwrap();
        let mut flow = Self {
            detector,
            policy,
            revision: 0,
            start: Instant::now(),
        };
        flow.event_at(0, None);
        flow
    }
    fn at(&self, ms: u64) -> Instant {
        self.start + Duration::from_millis(ms)
    }
    /// Feeds one niri event (or none) at `ms` and publishes the raw view.
    fn event_at(&mut self, ms: u64, event: Option<Value>) {
        if let Some(event) = event {
            self.detector.on_event(&event);
        }
        self.revision += 1;
        let now = self.at(ms);
        self.policy
            .update(
                SignalUpdate::Visibility {
                    epoch: 1,
                    revision: self.revision,
                    value: Signal::Known(self.detector.raw_visibility()),
                },
                now,
            )
            .unwrap();
    }
    fn effect_at(&mut self, ms: u64, output: &str) -> Effect {
        self.policy.advance(self.at(ms)).unwrap();
        self.policy.decide(output, &OutputPower::default()).effect
    }
}

#[test]
fn desktop_power_flow_occluded_caps_after_the_delay_and_restores_at_once() {
    let mut flow = Flow::new();
    assert_eq!(flow.effect_at(0, OUT), Effect::Run);
    // Two half-width columns cover eDP-1.
    flow.event_at(
        100,
        Some(json!({"WindowsChanged":{"windows":[tiled(1,1,1,HALF),tiled(2,1,2,HALF)]}})),
    );
    flow.event_at(
        100,
        Some(json!({"WorkspaceActiveWindowChanged":{"workspace_id":1,"active_window_id":2}})),
    );
    assert_eq!(flow.effect_at(1099, OUT), Effect::Run, "hide delay");
    assert_eq!(flow.effect_at(1100, OUT), Effect::Cap(15));
    assert_eq!(flow.effect_at(1100, HDMI), Effect::Run, "per output");
    let status = flow
        .policy
        .output_status(OUT, &OutputPower::default(), flow.at(1100));
    assert_eq!(status["summary"], "reduced: occluded");
    assert_eq!(status["cap"], 15);
    // Closing a column opens the output: full rate on the same iteration.
    flow.event_at(2000, Some(json!({"WindowClosed":{"id":2}})));
    assert_eq!(flow.effect_at(2000, OUT), Effect::Run, "no exit delay");
}

#[test]
fn desktop_power_flow_fullscreen_pauses_and_overview_or_workspace_switch_resume() {
    let mut flow = Flow::new();
    flow.event_at(
        0,
        Some(
            json!({"WindowsChanged":{"windows":[tiled(1,3,1,(1920.,1080.)),tiled(2,1,1,(2280.,1368.))]}}),
        ),
    );
    flow.event_at(
        0,
        Some(json!({"WorkspaceActiveWindowChanged":{"workspace_id":3,"active_window_id":1}})),
    );
    flow.event_at(
        0,
        Some(json!({"WorkspaceActiveWindowChanged":{"workspace_id":1,"active_window_id":2}})),
    );
    assert_eq!(flow.effect_at(999, HDMI), Effect::Run);
    assert_eq!(flow.effect_at(1000, HDMI), Effect::Pause, "fullscreen");
    assert_eq!(flow.effect_at(1000, OUT), Effect::Cap(15), "occluded");
    let status = flow
        .policy
        .output_status(HDMI, &OutputPower::default(), flow.at(1000));
    assert_eq!(status["summary"], "paused: fullscreen");
    // Overview shows every wallpaper: both outputs run at once.
    flow.event_at(
        1500,
        Some(json!({"OverviewOpenedOrClosed":{"is_open":true}})),
    );
    assert_eq!(flow.effect_at(1500, HDMI), Effect::Run);
    assert_eq!(flow.effect_at(1500, OUT), Effect::Run);
    flow.event_at(
        1600,
        Some(json!({"OverviewOpenedOrClosed":{"is_open":false}})),
    );
    assert_eq!(flow.effect_at(2599, OUT), Effect::Run, "re-entry waits");
    assert_eq!(flow.effect_at(2600, OUT), Effect::Cap(15));
    // Switching eDP-1 to its empty workspace resumes it, not HDMI-A-1.
    flow.event_at(
        3000,
        Some(json!({"WorkspaceActivated":{"id":2,"focused":true}})),
    );
    assert_eq!(flow.effect_at(3000, OUT), Effect::Run);
    assert_eq!(flow.effect_at(3000, HDMI), Effect::Pause);
}

#[test]
fn desktop_power_flow_alt_tab_and_kind_change_keep_one_delay() {
    let mut flow = Flow::new();
    flow.event_at(
        0,
        Some(json!({"WindowsChanged":{"windows":[tiled(1,1,1,(2280.,1368.))]}})),
    );
    flow.event_at(
        0,
        Some(json!({"WorkspaceActiveWindowChanged":{"workspace_id":1,"active_window_id":1}})),
    );
    // Alt-Tab to the empty workspace and back restarts the delay.
    flow.event_at(
        500,
        Some(json!({"WorkspaceActivated":{"id":2,"focused":true}})),
    );
    flow.event_at(
        800,
        Some(json!({"WorkspaceActivated":{"id":1,"focused":true}})),
    );
    assert_eq!(flow.effect_at(1500, OUT), Effect::Run);
    assert_eq!(flow.effect_at(1800, OUT), Effect::Cap(15));
    // Occluded -> fullscreen while hidden: immediate, the delay is not restarted.
    flow.event_at(
        2000,
        Some(
            json!({"WindowLayoutsChanged":{"changes":[[1,{"pos_in_scrolling_layout":[1,1],"tile_size":[2304.0,1440.0]}]]}}),
        ),
    );
    assert_eq!(flow.effect_at(2000, OUT), Effect::Pause);
    // A kind change during the delay keeps the hidden onset.
    let mut flow = Flow::new();
    flow.event_at(
        0,
        Some(json!({"WindowsChanged":{"windows":[tiled(1,1,1,(2280.,1368.))]}})),
    );
    flow.event_at(
        0,
        Some(json!({"WorkspaceActiveWindowChanged":{"workspace_id":1,"active_window_id":1}})),
    );
    flow.event_at(
        600,
        Some(
            json!({"WindowLayoutsChanged":{"changes":[[1,{"pos_in_scrolling_layout":[1,1],"tile_size":[2304.0,1440.0]}]]}}),
        ),
    );
    assert_eq!(flow.effect_at(999, OUT), Effect::Run);
    assert_eq!(flow.effect_at(1000, OUT), Effect::Pause);
}

#[test]
fn desktop_power_flow_unknown_layout_and_lost_stream_count_as_open() {
    let mut flow = Flow::new();
    flow.event_at(
        0,
        Some(json!({"WindowsChanged":{"windows":[floating(1,1,(2304.,1440.),Some((0.,0.)))]}})),
    );
    assert_eq!(flow.effect_at(1000, OUT), Effect::Pause);
    // The stream ends (niri restarted): every output is Unknown = open.
    flow.detector.disconnect();
    flow.event_at(1100, None);
    assert_eq!(flow.effect_at(1100, OUT), Effect::Run);
    // A malformed event is Unknown too, until the next stream.
    let mut flow = Flow::new();
    flow.event_at(
        0,
        Some(json!({"WindowsChanged":{"windows":[tiled(1,1,1,(2280.,1368.))]}})),
    );
    assert_eq!(flow.effect_at(1000, OUT), Effect::Cap(15));
    flow.event_at(1000, Some(json!({"WindowClosed":{"id":"bad"}})));
    assert_eq!(flow.effect_at(1000, OUT), Effect::Run);
    // No size from the worker yet: Unknown, full rate.
    flow.detector.disconnect();
    flow.detector.set_output(OUT, None).unwrap();
    flow.event_at(
        2000,
        Some(json!({"WorkspacesChanged":{"workspaces":[workspace(1,OUT,true,Some(1))]}})),
    );
    flow.event_at(
        2000,
        Some(json!({"WindowsChanged":{"windows":[tiled(1,1,1,(2304.,1440.))]}})),
    );
    assert_eq!(flow.effect_at(5000, OUT), Effect::Run);
}

#[test]
fn desktop_power_flow_output_power_overrides_apply_per_output() {
    let mut flow = Flow::new();
    flow.event_at(
        0,
        Some(
            json!({"WindowsChanged":{"windows":[tiled(1,1,1,(2280.,1368.)),tiled(2,3,1,(1900.,1060.))]}}),
        ),
    );
    flow.policy.advance(flow.at(1000)).unwrap();
    let off = OutputPower {
        occluded: Action::Off,
        ..OutputPower::default()
    };
    let paused = OutputPower {
        occluded: Action::Pause,
        ..OutputPower::default()
    };
    assert_eq!(flow.policy.decide(OUT, &off).effect, Effect::Run);
    assert_eq!(flow.policy.decide(HDMI, &paused).effect, Effect::Pause);
    assert_eq!(
        flow.policy.decide(HDMI, &OutputPower::default()).effect,
        Effect::Cap(15)
    );
    // Shared: each member keeps its own effect; the producer runs while any
    // live member is not paused.
    let (members, producer_paused) = group_targets(
        [
            (
                OUT,
                true,
                true,
                flow.policy.decide(OUT, &OutputPower::default()),
            ),
            (HDMI, true, true, flow.policy.decide(HDMI, &off)),
        ]
        .into_iter(),
    );
    assert_eq!(members[OUT], json!({"paused":false,"cap":15}));
    assert_eq!(members[HDMI], json!({"paused":false,"cap":null}));
    assert!(!producer_paused);
    let (_, producer_paused) = group_targets(
        [
            (OUT, true, true, flow.policy.decide(OUT, &paused)),
            (HDMI, true, true, flow.policy.decide(HDMI, &paused)),
        ]
        .into_iter(),
    );
    assert!(producer_paused, "every member paused");
}

/// Replays an EventStream recorded on niri 26.04 through the detector and the
/// policy, probing every 5 ms like the manager loop. Returns effect changes.
fn replay(fixture: &str) -> Vec<(u64, Effect)> {
    let mut detector = Detector::default();
    detector.set_output(OUT, Some(SIZE)).unwrap();
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    let start = Instant::now();
    let mut effect = Effect::Run;
    let mut changes = Vec::new();
    let mut probe = |policy: &mut Policy, ms: u64| {
        policy.advance(start + Duration::from_millis(ms)).unwrap();
        let next = policy.decide(OUT, &OutputPower::default()).effect;
        if next != effect {
            effect = next;
            changes.push((ms, next));
        }
    };
    let mut clock = 0;
    for (revision, line) in (1..).zip(fixture.lines().filter(|line| !line.trim().is_empty())) {
        let line: Value = serde_json::from_str(line).unwrap();
        let ms = line["t_ms"].as_u64().unwrap();
        while clock + 5 <= ms {
            clock += 5;
            probe(&mut policy, clock);
        }
        detector.on_event(&line["event"]);
        assert_eq!(detector.fault(), None, "{line}");
        policy
            .update(
                SignalUpdate::Visibility {
                    epoch: 1,
                    revision,
                    value: Signal::Known(detector.raw_visibility()),
                },
                start + Duration::from_millis(ms),
            )
            .unwrap();
        probe(&mut policy, ms);
    }
    probe(&mut policy, clock + 5_000);
    changes
}

#[test]
fn desktop_power_flow_recorded_niri_stream_caps_once() {
    // Four half columns on the active workspace: capped once the hide delay
    // has passed; short-lived windows opening and closing in place never
    // restore the full rate.
    let changes = replay(include_str!(
        "../../../../fixtures/niri/transient-windows.jsonl"
    ));
    assert_eq!(changes.len(), 1, "{changes:?}");
    let (ms, effect) = changes[0];
    assert_eq!(effect, Effect::Cap(15));
    assert!((1001..=1006).contains(&ms), "first probe after 1 s: {ms}");
}

#[test]
fn desktop_power_flow_reaches_the_worker_from_a_niri_socket() {
    use crate::manager_runtime::tests::Fixture;
    let directory = std::env::temp_dir().join(format!(
        "wlr-desktop-flow-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join("niri.sock");
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    let niri = thread::spawn(move || {
        let (mut peer, _) = listener.accept().unwrap();
        let mut request = [0u8; 14];
        peer.read_exact(&mut request).unwrap();
        let workspaces =
            json!({"WorkspacesChanged":{"workspaces":[workspace(1,"A",true,Some(1))]}});
        let windows = json!({"WindowsChanged":{"windows":[tiled(1,1,1,(1900.,1060.)),tiled(2,1,2,(20.,1080.))]}});
        peer.write_all(format!("{{\"Ok\":\"Handled\"}}\n{workspaces}\n{windows}\n").as_bytes())
            .unwrap();
        // Holds the stream open until the monitor stops.
        let mut eof = [0];
        let _ = peer.read(&mut eof);
    });
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    fixture.install(vec![a]);
    let (mut a, mut peer) = fixture.cpu_worker("A");
    a.visual = crate::manager_runtime::VisualRecord::reported(
        wlr_platform::VisualBinding {
            connection_generation: 1,
            surface_generation: 1,
            geometry_revision: 1,
            size: wlr_platform::SurfaceSize {
                physical: wlr_platform::PhysicalSize {
                    width: 1920,
                    height: 1080,
                },
                css_size: [1920, 1080],
                scale120: 120,
            },
        },
        true,
    );
    fixture.server.active.insert("A".into(), a);
    fixture.server.desktop.configure(Mode::Auto).unwrap();
    fixture
        .server
        .signals
        .set_layout(Some(niri_source(path.clone())));
    // Only guards against a hang: every wait below ends on an observed fact.
    let deadline = Instant::now() + Duration::from_secs(60);
    let power = OutputPower::default();
    // The hide delay starts at the loop iteration where the policy itself
    // takes the occluded classification, not when the monitor thread
    // publishes it. Polls like the manager loop until the policy holds it as
    // pending: connected and classified, still inside the delay, full rate.
    let onset = loop {
        let before = Instant::now();
        fixture.server.poll_desktop_policy().unwrap();
        let status = fixture.server.desktop.output_status("A", &power, before);
        if status["pending"]["visibility"] == "occluded" {
            assert_eq!(status["effect"], "run", "{status}");
            break before;
        }
        let source = fixture.server.signals.layout_status();
        assert!(Instant::now() < deadline, "{status} {source}");
        thread::sleep(Duration::from_millis(5));
    };
    // The iteration that sees the delay elapse applies the cap and delivers it.
    while fixture.server.desktop.decide("A", &power).effect != Effect::Cap(15) {
        assert!(Instant::now() < deadline, "the hide delay never elapsed");
        thread::sleep(Duration::from_millis(5));
        fixture.server.poll_desktop_policy().unwrap();
    }
    assert!(
        onset.elapsed() >= HIDE_DELAY,
        "capped before the hide delay"
    );
    let message = loop {
        let message =
            crate::manager_runtime::receive_until(&mut peer, 4096, deadline, None).unwrap();
        if message["policy"]["cap"] != Value::Null {
            break message;
        }
    };
    assert_eq!(message["policy"]["paused"], false);
    assert_eq!(message["policy"]["cap"], 15);
    let status = fixture.server.status().unwrap();
    let output = status["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|output| output["output"] == "A")
        .unwrap();
    assert_eq!(output["power"]["summary"], "reduced: occluded", "{status}");
    assert_eq!(output["power"]["cap"], 15);
    fixture.server.signals.set_layout(None);
    niri.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn other_audio_reaches_all_playback_owners_then_restores_the_idle_delivery_path() {
    use crate::managed_audio::{Command as AudioCommand, Output};
    use crate::manager_runtime::{controller_audio::Slot, tests::Fixture};
    use wlr_audio::other_audio::{PlayingStream, Snapshot};
    use wlr_control::protocol::{AudioMuteReason, AudioState};

    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    let b = fixture.assignment("B");
    let silent = fixture.assignment("C");
    let manually_muted = fixture.assignment("D");
    let (actor, _events, commands) = Output::cpu_channel();
    let (worker_a, mut peer_a) = fixture.cpu_worker("A");
    let (mut worker_b, mut peer_b) = fixture.cpu_worker("B");
    worker_b.ticket.request = 2;
    worker_b.audio_audible = true;
    fixture.server.audio.insert(
        "A".into(),
        Slot::test_live(actor, &a.project, None, worker_a.ticket.request),
    );
    fixture.install(vec![a.clone(), b.clone(), silent, manually_muted.clone()]);
    fixture.server.set_test_volume(&a, 25, false);
    fixture.server.set_test_volume(&b, 40, false);
    fixture.server.set_test_volume(&manually_muted, 40, true);
    let server = &mut fixture.server;
    server
        .enabled
        .extend(["A", "B", "C", "D"].map(String::from));
    server.active.insert("A".into(), worker_a);
    server.active.insert("B".into(), worker_b);
    server.configure_desktop(Mode::Auto).unwrap();
    server.poll_desktop_policy().unwrap();
    assert!(server.desktop_delivery.is_empty());
    let diagnostics = control::initial_snapshot(server).diagnostics.unwrap();
    assert_eq!(
        diagnostics["desktop_policy"]["global"]["other_audio"],
        "unknown"
    );
    assert_eq!(
        diagnostics["desktop_policy"].get("other_audio"),
        Some(&Value::Null)
    );
    let publish = |server: &mut Server, revision, playing| {
        server.signals.publish_other_audio(Snapshot {
            revision,
            playing,
            watch: if playing.is_some() {
                "connected"
            } else {
                "disconnected"
            },
            streams: if playing == Some(true) {
                vec![PlayingStream {
                    name: Some("Player".into()),
                    pid: Some(42),
                }]
            } else {
                Vec::new()
            },
        });
        server.poll_desktop_policy().unwrap();
    };
    let mut receive_mute = |muted| {
        for peer in [&mut peer_a, &mut peer_b] {
            let deadline = Instant::now() + Duration::from_secs(2);
            let message =
                crate::manager_runtime::receive_until(peer, 4096, deadline, None).unwrap();
            assert_eq!(message["command"], "desktop-pause");
            assert_eq!(message["policy"]["muted"], muted);
            assert_eq!(message["policy"]["paused"], false);
            assert_eq!(message["policy"]["cap"], Value::Null);
        }
        assert!(
            matches!(commands.try_recv().unwrap(), AudioCommand::SetMuted(value) if value == muted)
        );
    };
    publish(server, 1, Some(true));
    receive_mute(true);
    let status = control::initial_snapshot(server);
    let diagnostics = status.diagnostics.unwrap();
    assert_eq!(
        diagnostics["desktop_policy"]["global"]["other_audio"],
        "active"
    );
    assert_eq!(
        diagnostics["desktop_policy"]["other_audio"],
        json!({"watch":"connected","streams":[{"name":"Player","pid":42}]})
    );
    // Playback is the wallpaper's: one sound status per wallpaper.
    assert_eq!(
        ["A", "B", "C", "D"].map(|name| (
            name,
            server
                .output_sound_status(name)
                .and_then(|sound| sound.mute_reason)
        )),
        [
            ("A", Some(AudioMuteReason::MutedByOtherApp)),
            ("B", Some(AudioMuteReason::MutedByOtherApp)),
            ("C", None),
            ("D", None),
        ]
    );
    assert_eq!(
        server.output_sound_status("A").unwrap().state,
        AudioState::Ok
    );
    assert_eq!(
        serde_json::to_value(server.output_sound_status("B")).unwrap(),
        json!({"state":"ok","mute_reason":"muted-by-other-app"})
    );
    assert_eq!(
        status
            .wallpapers
            .iter()
            .filter_map(|wallpaper| wallpaper.sound.as_ref()?.mute_reason)
            .count(),
        2
    );
    assert!(status.outputs.iter().all(|output| output.audio.is_none()));
    publish(server, 2, Some(false));
    receive_mute(false);
    let status = control::initial_snapshot(server);
    assert_eq!(server.output_sound_status("A").unwrap().mute_reason, None);
    assert_eq!(server.output_sound_status("B"), None);
    assert_eq!(
        status.diagnostics.unwrap()["desktop_policy"]["global"]["other_audio"],
        "inactive"
    );
    assert!(server.desktop_delivery.is_empty());
    publish(server, 3, Some(true));
    receive_mute(true);
    publish(server, 4, None);
    receive_mute(false);
    let last_revision = server.desktop_wire_revision;
    server.poll_desktop_policy().unwrap();
    assert!(server.desktop_delivery.is_empty());
    assert_eq!(server.desktop_wire_revision, last_revision);
    assert!(matches!(
        commands.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    publish(server, 5, Some(true));
    receive_mute(true);
    server.enabled.clear();
    let last_revision = server.desktop_wire_revision;
    server.poll_desktop_policy().unwrap();
    assert!(
        server.signals.running().4,
        "the Scene actor still owns sound"
    );
    assert!(server.desktop.muted());
    assert_eq!(server.desktop_wire_revision, last_revision);

    server
        .desktop
        .set_manager(crate::config::power::ManagerPower {
            automute: false,
            ..server.desktop.manager()
        })
        .unwrap();
    server.poll_desktop_policy().unwrap();
    receive_mute(false);
    assert_eq!(server.signals.other_audio_status(), Value::Null);
    assert!(server.desktop_delivery.is_empty());
    server.audio.clear();
}

#[test]
fn other_audio_keeps_an_independent_worker_muted_during_silent_replacement() {
    independent_handoff_to_silent_video(0);
}

#[test]
fn video_without_an_audio_track_releases_other_audio_after_handoff() {
    independent_handoff_to_silent_video(25);
}

fn independent_handoff_to_silent_video(volume: u8) {
    use crate::manager_runtime::tests::Fixture;
    use wlr_audio::other_audio::Snapshot;
    use wlr_control::protocol::AudioMuteReason;

    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fs::write(
        assignment.project.join("project.json"),
        br#"{"type":"video","file":"clip.mp4"}"#,
    )
    .unwrap();
    fixture.install(vec![assignment.clone()]);
    fixture.server.set_test_volume(&assignment, 25, false);
    let (mut old, mut old_peer) = fixture.cpu_worker("A");
    // The old peer stands in for a Video worker with in-process playback.
    old.audio_audible = true;
    let (mut candidate, mut candidate_peer) = fixture.cpu_worker("A");
    candidate.ticket.request = 2;
    candidate.stage = Stage::Preparing;
    candidate.audio_audible = volume > 0;
    let server = &mut fixture.server;
    server.enabled.insert("A".into());
    server.active.insert("A".into(), old);
    server.configure_desktop(Mode::Auto).unwrap();
    server.signals.publish_other_audio(Snapshot {
        revision: 1,
        playing: Some(true),
        watch: "connected",
        streams: Vec::new(),
    });
    let receive_mute = |peer: &mut UnixStream, muted| {
        let deadline = Instant::now() + Duration::from_secs(2);
        let message = crate::manager_runtime::receive_until(peer, 4096, deadline, None).unwrap();
        assert_eq!(message["command"], "desktop-pause");
        assert_eq!(message["policy"]["muted"], muted);
    };
    server.poll_desktop_policy().unwrap();
    receive_mute(&mut old_peer, true);

    server.set_test_volume(&assignment, volume, false);
    if volume > 0 {
        send(
            &mut candidate_peer,
            &json!({"event":"status","request":2,"connection":0,"video_has_audio":false}),
        )
        .unwrap();
        server.advance("A", &mut candidate).unwrap();
        assert_eq!(candidate.stage, Stage::Preparing);
    }
    server.candidates.insert("A".into(), candidate);
    server.poll_desktop_policy().unwrap();
    assert!(server.signals.running().4);
    assert!(server.desktop.muted());
    let mute_reason = |server: &Server| {
        server
            .output_sound_status("A")
            .and_then(|sound| sound.mute_reason)
    };
    assert_eq!(mute_reason(server), Some(AudioMuteReason::MutedByOtherApp));
    old_peer.set_nonblocking(true).unwrap();
    assert_eq!(
        old_peer.read(&mut [0]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "the old worker received a policy update before the candidate's first frame",
    );
    receive_mute(&mut candidate_peer, true);

    server.candidates.get_mut("A").unwrap().stage = Stage::RetiringOld;
    server.active.get_mut("A").unwrap().stage = Stage::Retiring;
    server.poll_desktop_policy().unwrap();
    assert!(server.signals.running().4, "retirement has no receipt yet");
    let old = server.active.get_mut("A").unwrap();
    record_retirement(
        old,
        &json!({"event":"retired","request":1,"ok":true,"clean":true}),
    )
    .unwrap();
    let old = server.active.remove("A").unwrap();
    server.quarantine.push(old);
    let mut candidate = server.candidates.remove("A").unwrap();
    candidate.stage = Stage::Active;
    server.active.insert("A".into(), candidate);
    assert!(server.desktop.muted());
    assert_eq!(mute_reason(server), None);
    server.poll_desktop_policy().unwrap();
    receive_mute(&mut candidate_peer, false);
    assert!(!server.signals.running().4);
    assert_eq!(server.active["A"].stage, Stage::Active);
    assert_eq!(server.desktop.status()["global"]["other_audio"], "unknown");
    assert!(!server.desktop.muted());
    let last_revision = server.desktop_wire_revision;
    server.poll_desktop_policy().unwrap();
    assert!(server.desktop_delivery.is_empty());
    assert_eq!(server.desktop_wire_revision, last_revision);
}
