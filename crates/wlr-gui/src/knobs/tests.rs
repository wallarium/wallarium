use wlr_control::protocol::{
    Assignment, OutputPower, OutputStatus, PowerMode, PowerPolicy, PropertyValue, Request, Stage,
    StatusV1,
};

use super::*;
use crate::precondition::Form;

/// A monitor whose «Covered by windows» limit is `limit` (`reduce`) and
/// `fps` (cap).
fn assignment(output: &str, limit: u32, fps: u32) -> Assignment {
    let mut a = Assignment::new(output, "/w/scene");
    a.power = Some(OutputPower {
        occluded: Some(PowerPolicy::reduce(limit)),
        fullscreen: None,
    });
    a.fps = Some(fps);
    a
}

fn status(outputs: &[Assignment]) -> StatusV1 {
    StatusV1 {
        outputs: outputs
            .iter()
            .map(|a| OutputStatus {
                name: a.output.clone(),
                connected: true,
                stage: Stage::Active,
                enabled: true,
                confirmed: Some(a.clone()),
                desired: Some(a.clone()),
                refresh_mhz: Some(60_000),
                ..OutputStatus::default()
            })
            .collect(),
        ..crate::test_support::empty_status()
    }
}

/// The panel over `st`: the form filled for every output, a knob row of `kind`
/// on a 100 px track ([`Panel::limit`]: one pixel per frame per second).
struct Panel {
    st: StatusV1,
    form: Form,
    sources: Vec<Source>,
    row: Row,
}

impl Panel {
    fn new(kind: Kind, outputs: &[Assignment]) -> Self {
        Self::with_refresh(kind, outputs, |_| Some(60_000))
    }

    /// The «Covered by windows» limit on a 0..=100 scale, so that a pixel of
    /// the track is one frame per second.
    fn limit(outputs: &[Assignment]) -> Self {
        Self::with_ranges(
            Kind::Occluded,
            outputs,
            |_| Some(60_000),
            |_| Ranges {
                reduce: (0, 100),
                ..Ranges::default()
            },
        )
    }

    fn with_refresh(
        kind: Kind,
        outputs: &[Assignment],
        refresh: impl Fn(&str) -> Option<u32>,
    ) -> Self {
        Self::with_ranges(kind, outputs, refresh, |_| Ranges::default())
    }

    fn with_ranges(
        kind: Kind,
        outputs: &[Assignment],
        refresh: impl Fn(&str) -> Option<u32>,
        ranges: impl FnOnce(&[Source]) -> Ranges,
    ) -> Self {
        let mut st = status(outputs);
        for output in &mut st.outputs {
            output.refresh_mhz = refresh(&output.name);
        }
        let names: Vec<String> = outputs.iter().map(|a| a.output.clone()).collect();
        let mut form = Form::default();
        form.fill(Some(&st), &names);
        let sources = sources_of(&form, refresh, |_| 100);
        let all: Vec<&str> = names.iter().map(String::as_str).collect();
        let row = Row::new(
            kind,
            kind.scale(&ranges(&sources)).expect("a scale"),
            100.0,
            &sources,
            &colors(all),
        );
        Self {
            st,
            form,
            sources,
            row,
        }
    }

    fn command(&self, changes: &[Change]) -> Request {
        command(
            self.row.kind(),
            changes,
            &self.sources,
            Some(&self.st),
            self.form.bases(),
        )
        .expect("a request")
    }
}

/// The outputs a `set-assignment` assigns and the ones it expects, in order.
fn touched(request: &Request) -> (Vec<String>, Vec<String>) {
    match request {
        Request::SetAssignment {
            assignments,
            expected_assignment,
            ..
        } => (
            assignments.outputs().cloned().collect(),
            expected_assignment
                .as_ref()
                .map(|e| e.keys().cloned().collect())
                .unwrap_or_default(),
        ),
        other => panic!("set-assignment expected, got {other:?}"),
    }
}

fn limit_of(request: &Request, output: &str) -> Option<u32> {
    crate::test_support::of(request, output)
        .power
        .and_then(|p| p.occluded)
        .and_then(|p| p.fps)
}

// Two monitors at a 40 fps limit share one knob at x = 40; in name order DP-1 is the
// right half (sector 0), HDMI-A-1 the left one.
const RIGHT_HALF: (f64, f64) = (48.0, 0.0);
const CENTRE: (f64, f64) = (40.0, 0.0);

#[test]
fn knobs_single_limit_uses_a_plain_face_and_value_only_tooltip() {
    let mut p = Panel::limit(&[assignment("DP-1", 40, 60)]);
    p.row.hover(RIGHT_HALF.0, RIGHT_HALF.1);
    let view = p.row.view();
    let [only] = view.knobs.as_slice() else {
        panic!("one knob expected, got {:?}", view.knobs);
    };
    assert_eq!(only.view.face, Face::Simple);
    assert!(only.view.labels.is_empty());
    assert_eq!(only.hover, HoverPart::Center);
    assert_eq!(only.label, Kind::Occluded.label());
    assert_eq!(only.value, "40 fps");
    assert_eq!(view.tooltip, Some(("40 fps".into(), 0.4)));
    assert!(!view.mixed);
    assert!(view.values_line.is_empty());
}

#[test]
fn knobs_single_frame_rate_labels_monitor_rate() {
    let mut divisor = assignment("DP-1", 40, 30);
    divisor.fps_mode = FpsMode::RefreshDivisor;
    divisor.fps = None;
    divisor.divisor = Some(1);
    for (assignment, expected) in [
        (assignment("DP-1", 40, 60), "as fast as the monitor"),
        (assignment("DP-1", 40, 200), "as fast as the monitor"),
        (assignment("DP-1", 40, 30), "30 fps"),
        (divisor, "as fast as the monitor"),
    ] {
        let mut panel = Panel::new(Kind::FrameRate, &[assignment]);
        let x = panel.row.view().knobs[0].view.x;
        panel.row.hover(x, 0.0);
        let view = panel.row.view();
        assert_eq!(view.value_text, expected);
        assert_eq!(view.knobs[0].value, expected);
        assert_eq!(view.tooltip.expect("a tooltip").0, expected);
    }
}

fn ranges_at_refresh(sources: &[Source]) -> Ranges {
    Ranges {
        fps: fps_range(sources),
        ..Ranges::default()
    }
}

#[test]
fn fps_range_uses_the_highest_known_or_fallback_refresh() {
    let mut fast = Source {
        name: "DP-1".into(),
        settings: Settings::default(),
        refresh_mhz: Some(144_000),
        rate: 100,
    };
    let mut slow = Source {
        name: "eDP-1".into(),
        refresh_mhz: Some(60_000),
        ..fast.clone()
    };
    assert_eq!(fps_range(&[]), (1.0, 240.0));
    assert_eq!(fps_range(&[slow.clone(), fast.clone()]), (1.0, 144.0));
    for (refresh_mhz, max) in [
        (Some(1), 0.001),
        (Some(119_999), 119.999),
        (Some(120_001), 120.001),
        (Some(240_001), 240.0),
        (Some(360_000), 240.0),
    ] {
        fast.refresh_mhz = refresh_mhz;
        assert_eq!(fps_range(std::slice::from_ref(&fast)), (1.0, max));
    }
    fast.settings.fps_mode = FpsMode::RefreshDivisor;
    assert_eq!(fps_range(&[slow.clone(), fast.clone()]), (1.0, 360.0));
    fast.refresh_mhz = Some(240_001);
    assert_eq!(fps_range(&[slow.clone(), fast.clone()]), (1.0, 240.001));
    fast.settings.fps_mode = FpsMode::Cap;
    fast.refresh_mhz = None;
    assert_eq!(fps_range(&[slow.clone(), fast]), (1.0, 240.0));
    for refresh_mhz in [None, Some(0)] {
        slow.refresh_mhz = refresh_mhz;
        assert_eq!(fps_range(std::slice::from_ref(&slow)), (1.0, 240.0));
        slow.settings.fps_mode = FpsMode::RefreshDivisor;
        assert_eq!(fps_range(std::slice::from_ref(&slow)), (1.0, 60.0));
        slow.settings.fps_mode = FpsMode::Cap;
    }
}

#[test]
fn frame_rate_slider_ends_at_the_monitor_rate_in_both_modes() {
    let kind = Kind::FrameRate;
    let mut divisor = assignment("DP-1", 40, 30);
    divisor.fps_mode = FpsMode::RefreshDivisor;
    divisor.fps = None;
    divisor.divisor = Some(1);
    for current in [
        divisor,
        assignment("DP-1", 40, 120),
        assignment("DP-1", 40, 200),
    ] {
        let stored_cap = current.fps;
        let panel = Panel::with_ranges(kind, &[current], |_| Some(120_001), ranges_at_refresh);
        let view = panel.row.view();
        let [knob] = view.knobs.as_slice() else {
            panic!("expected one frame-rate knob");
        };
        assert_eq!((knob.t, knob.view.x), (1.0, 100.0));
        assert_eq!(view.value_text, "as fast as the monitor");
        assert_eq!(knob.value, "as fast as the monitor");
        if let Some(stored_cap) = stored_cap {
            assert_eq!(panel.sources[0].settings.fps, stored_cap);
        }
    }

    let panel = Panel::with_ranges(
        kind,
        &[assignment("DP-1", 40, 60)],
        |_| Some(120_000),
        ranges_at_refresh,
    );
    let view = panel.row.view();
    assert!((view.knobs[0].view.x - 50.0).abs() < 1.0);
    assert_eq!(view.value_text, "60 fps");
}

#[test]
fn frame_rate_knob_repositions_when_a_status_changes_refresh() {
    let kind = Kind::FrameRate;
    let mut panel = Panel::with_ranges(
        kind,
        &[assignment("DP-1", 40, 60)],
        |_| Some(120_000),
        ranges_at_refresh,
    );
    panel.sources[0].refresh_mhz = Some(60_000);
    let scale = kind.scale(&ranges_at_refresh(&panel.sources)).unwrap();
    panel.row.update(scale, &panel.sources, &colors(["DP-1"]));
    let view = panel.row.view();
    assert_eq!((view.knobs[0].t, view.knobs[0].view.x), (1.0, 100.0));
    assert_eq!(view.value_text, "as fast as the monitor");
}

#[test]
fn frame_rate_drag_cannot_write_an_out_of_range_cap_by_snapping() {
    let mut panel = Panel::with_ranges(
        Kind::FrameRate,
        &[assignment("DP-1", 40, 60), assignment("eDP-1", 40, 200)],
        |_| Some(120_000),
        ranges_at_refresh,
    );
    let view = panel.row.view();
    assert!(panel.row.press(view.knobs[0].view.x, 0.0));
    panel.row.move_to(105.0);
    assert!(
        !panel.row.view().snap,
        "the stored 200 cap cannot be merged into"
    );
    assert_eq!(panel.row.release().unwrap()[0].value, 120.0);
    assert_eq!(panel.sources[1].settings.fps, 200);
}

#[test]
fn frame_rate_divisor_reaches_full_refresh_with_arrow_or_drag() {
    let mut divisor = assignment("DP-1", 40, 30);
    divisor.fps_mode = FpsMode::RefreshDivisor;
    divisor.fps = None;
    divisor.divisor = Some(2);
    for refresh in [240_001, 360_000] {
        let start = || {
            Panel::with_ranges(
                Kind::FrameRate,
                std::slice::from_ref(&divisor),
                |_| Some(refresh),
                ranges_at_refresh,
            )
        };
        let mut arrow = start();
        let changes = arrow
            .row
            .key(Key::Right, false)
            .command
            .expect("a step to ÷1");
        assert_eq!(
            crate::test_support::of(&arrow.command(&changes), "DP-1").divisor,
            Some(1)
        );
        assert_eq!(arrow.row.view().knobs[0].t, 1.0, "{refresh} mHz after →");

        let mut drag = start();
        let x = drag.row.view().knobs[0].view.x;
        assert!(drag.row.press(x, 0.0));
        drag.row.move_to(100.0);
        assert_eq!(
            drag.row.view().knobs[0].t,
            1.0,
            "{refresh} mHz while dragging"
        );
        let changes = drag.row.release().expect("a drag to ÷1");
        assert_eq!(
            crate::test_support::of(&drag.command(&changes), "DP-1").divisor,
            Some(1)
        );
        assert_eq!(
            drag.row.view().knobs[0].t,
            1.0,
            "{refresh} mHz after release"
        );
    }
}

#[test]
fn frame_rate_drag_sends_a_whole_cap_within_a_fractional_scale() {
    for (refresh, expected) in [(119_999, Some(119)), (1, None)] {
        let mut panel = Panel::with_ranges(
            Kind::FrameRate,
            &[assignment("DP-1", 40, 60)],
            |_| Some(refresh),
            ranges_at_refresh,
        );
        assert!(panel.row.press(panel.row.view().knobs[0].view.x, 0.0));
        panel.row.move_to(100.0);
        let changes = panel.row.release();
        let sent =
            changes.map(|changes| crate::test_support::of(&panel.command(&changes), "DP-1").fps);
        assert_eq!(sent, expected.map(Some), "{refresh} mHz");
    }
}

#[test]
fn frame_rate_drag_keeps_the_protocol_cap_on_a_faster_divisor_scale() {
    let mut divisor = assignment("HDMI-A-1", 40, 30);
    divisor.fps_mode = FpsMode::RefreshDivisor;
    divisor.fps = None;
    divisor.divisor = Some(2);
    let mut panel = Panel::with_ranges(
        Kind::FrameRate,
        &[assignment("DP-1", 40, 60), divisor],
        |name| Some(if name == "DP-1" { 120_000 } else { 360_000 }),
        ranges_at_refresh,
    );
    assert!(panel.row.press(panel.row.view().knobs[0].view.x, 0.0));
    panel.row.move_to(100.0);
    let changes = panel.row.release().expect("a bounded cap change");
    assert_eq!(changes[0].value, 240.0);
    let request = panel.command(&changes);
    assert_eq!(touched(&request).0, ["DP-1"]);
    assert_eq!(crate::test_support::of(&request, "DP-1").fps, Some(240));
}

#[test]
fn frame_rate_caps_at_the_same_position_stay_independently_editable() {
    let mut panel = Panel::with_ranges(
        Kind::FrameRate,
        &[assignment("DP-1", 40, 120), assignment("HDMI-A-1", 40, 200)],
        |_| Some(120_000),
        ranges_at_refresh,
    );
    let view = panel.row.view();
    assert!(view.mixed, "different stored caps");
    assert_eq!(view.knobs.len(), 2);
    for (knob, cap) in view.knobs.iter().zip([120.0, 200.0]) {
        assert_eq!(knob.view.value, cap);
        assert_eq!((knob.t, knob.view.x), (1.0, 100.0));
    }
    for _ in 0..2 {
        assert!(panel.row.key(Key::Tab, false).handled);
    }
    assert!(panel.row.view().knobs[1].view.selected);
    let changes = panel
        .row
        .key(Key::Left, false)
        .command
        .expect("one cap changes");
    let request = panel.command(&changes);
    assert_eq!(touched(&request).0, ["HDMI-A-1"]);
    assert_eq!(crate::test_support::of(&request, "HDMI-A-1").fps, Some(119));
    assert_eq!(panel.row.monitor_value("DP-1"), Some(120.0));
}

#[test]
fn knobs_frame_rate_merge_requires_every_monitor_to_reach_refresh() {
    let mut panel = Panel::with_refresh(
        Kind::FrameRate,
        &[assignment("DP-1", 40, 60), assignment("HDMI-A-1", 40, 30)],
        |name| Some(if name == "DP-1" { 60_000 } else { 144_000 }),
    );

    let view = panel.row.view();
    assert_eq!(
        view.values_line,
        "DP-1: as fast as the monitor · HDMI-A-1: 30 fps"
    );
    assert!(panel.row.press(view.knobs[0].view.x, 0.0));
    panel.row.move_to(view.knobs[1].view.x);
    let preview = panel.row.view();
    assert!(preview.snap);
    assert_eq!(
        preview.tooltip.expect("a merge tooltip").0,
        "Release to merge · 60 fps"
    );
    assert!(panel.row.release().is_some());

    let merged = panel.row.view();
    assert_eq!(merged.knobs.len(), 1);
    assert_eq!(merged.knobs[0].value, "60 fps");
    assert_eq!(merged.value_text, "60 fps");
}

#[test]
fn fps_presets_require_all_caps_and_send_only_the_changed_output() {
    let cap = assignment("DP-1", 40, 60);
    let mut divisor = assignment("HDMI-A-1", 40, 30);
    divisor.fps_mode = FpsMode::RefreshDivisor;
    divisor.fps = None;
    divisor.divisor = Some(2);
    for outputs in [[cap.clone(), divisor.clone()], [divisor, cap.clone()]] {
        let panel = Panel::with_refresh(Kind::FrameRate, &outputs, |name| {
            Some(if name == "DP-1" { 60_000 } else { 144_000 })
        });
        assert_eq!(
            fps_presets(&panel.sources).next(),
            None,
            "order: {outputs:?}"
        );
        assert!(
            fps_preset_changes(&panel.sources, 60.0).is_empty(),
            "the preset sends no change to a mixed row: {outputs:?}"
        );
    }

    let panel = Panel::new(Kind::FrameRate, &[cap, assignment("HDMI-A-1", 40, 30)]);
    assert!(fps_presets(&panel.sources).any(|preset| preset == 60));
    let request = panel.command(&fps_preset_changes(&panel.sources, 60.0));
    let outputs = vec![String::from("HDMI-A-1")];
    assert_eq!(touched(&request), (outputs.clone(), outputs));
    let changed = crate::test_support::of(&request, "HDMI-A-1");
    assert_eq!(changed.fps_mode, FpsMode::Cap);
    assert_eq!(changed.fps, Some(60));
}

#[test]
fn fps_preset_above_the_cap_scale_sends_nothing() {
    let panel = |refresh| {
        Panel::with_ranges(
            Kind::FrameRate,
            &[assignment("DP-1", 40, 30)],
            |_| Some(refresh),
            ranges_at_refresh,
        )
    };
    let slower = panel(60_000);
    assert!(fps_preset_changes(&slower.sources, 144.0).is_empty());

    let faster = panel(144_000);
    let request = faster.command(&fps_preset_changes(&faster.sources, 144.0));
    assert_eq!(touched(&request).0, ["DP-1"]);
    assert_eq!(crate::test_support::of(&request, "DP-1").fps, Some(144));
}

#[test]
fn offered_fps_presets_follow_the_exact_cap_scale() {
    let mut source = Source {
        name: "DP-1".into(),
        settings: Settings::default(),
        refresh_mhz: Some(60_000),
        rate: 100,
    };
    for (refresh_mhz, expected) in [
        (60_000, [24, 30, 60].as_slice()),
        (143_999, [24, 30, 60, 120].as_slice()),
        (144_000, [24, 30, 60, 120, 144].as_slice()),
    ] {
        source.refresh_mhz = Some(refresh_mhz);
        assert!(fps_presets(std::slice::from_ref(&source)).eq(expected.iter().copied()));
    }
}

#[test]
fn knobs_single_limit_drag_and_arrow_send_one_output() {
    let mut p = Panel::limit(&[assignment("DP-1", 40, 60)]);
    assert!(p.row.press(RIGHT_HALF.0, RIGHT_HALF.1));
    p.row.move_to(78.0);
    let view = p.row.view();
    assert_eq!(view.knobs[0].view.face, Face::Simple);
    assert_eq!(view.tooltip, Some(("70 fps".into(), 0.7)));
    let changes = p.row.release().expect("a command on release");
    let request = p.command(&changes);
    let (assigned, expected) = touched(&request);
    assert_eq!(assigned, ["DP-1"]);
    assert_eq!(expected, ["DP-1"]);
    assert_eq!(limit_of(&request, "DP-1"), Some(70));

    let changes = p
        .row
        .key(Key::Right, false)
        .command
        .expect("a command on arrow");
    let request = p.command(&changes);
    let (assigned, expected) = touched(&request);
    assert_eq!(assigned, ["DP-1"]);
    assert_eq!(expected, ["DP-1"]);
    assert_eq!(limit_of(&request, "DP-1"), Some(71));
}

#[test]
fn knobs_release_after_detaching_one_sector_sends_only_that_monitor() {
    let mut p = Panel::limit(&[assignment("HDMI-A-1", 40, 60), assignment("DP-1", 40, 60)]);
    assert!(p.row.press(RIGHT_HALF.0, RIGHT_HALF.1));
    p.row.move_to(78.0);
    assert!(
        p.row.view().path.is_some(),
        "a detached sector draws its path"
    );
    let changes = p.row.release().expect("a command on release");
    let request = p.command(&changes);
    assert_eq!(
        touched(&request),
        (vec!["DP-1".to_owned()], vec!["DP-1".to_owned()])
    );
    assert_eq!(limit_of(&request, "DP-1"), Some(70));
}

#[test]
fn knobs_moving_the_whole_knob_sends_both_in_one_request() {
    let mut p = Panel::limit(&[assignment("HDMI-A-1", 40, 60), assignment("DP-1", 40, 60)]);
    assert!(p.row.press(CENTRE.0, CENTRE.1));
    p.row.move_to(55.0);
    let changes = p.row.release().expect("a command on release");
    let request = p.command(&changes);
    let (mut assigned, mut expected) = touched(&request);
    assigned.sort();
    expected.sort();
    assert_eq!(assigned, ["DP-1", "HDMI-A-1"]);
    assert_eq!(expected, ["DP-1", "HDMI-A-1"]);
    assert_eq!(limit_of(&request, "DP-1"), Some(55));
    assert_eq!(limit_of(&request, "HDMI-A-1"), Some(55));
    // Each keeps its own other fields.
    assert_eq!(crate::test_support::of(&request, "DP-1").fps, Some(60));
}

#[test]
fn knobs_snapping_gives_the_dragged_monitor_the_target_value() {
    let mut p = Panel::limit(&[assignment("HDMI-A-1", 40, 60), assignment("DP-1", 70, 60)]);
    assert!(p.row.press(70.0, 0.0));
    p.row.move_to(45.0);
    let view = p.row.view();
    assert!(view.snap, "the merge hint shows near the other knob");
    assert!(view.knobs.iter().any(|k| k.view.snap_target));
    let changes = p.row.release().expect("a command on release");
    let request = p.command(&changes);
    assert_eq!(touched(&request).0, ["DP-1"]);
    assert_eq!(limit_of(&request, "DP-1"), Some(40));
    assert_eq!(p.row.monitor_value("HDMI-A-1"), Some(40.0));
    assert_eq!(p.row.monitor_value("DP-1"), Some(40.0));
    assert_eq!(p.row.view().knobs.len(), 1, "one knob after the merge");
}

#[test]
fn knobs_escape_during_a_drag_sends_nothing() {
    let mut p = Panel::limit(&[assignment("HDMI-A-1", 40, 60), assignment("DP-1", 40, 60)]);
    assert!(p.row.press(CENTRE.0, CENTRE.1));
    p.row.move_to(80.0);
    let outcome = p.row.key(Key::Escape, false);
    assert!(outcome.handled);
    assert_eq!(outcome.command, None);
    assert_eq!(p.row.release(), None);
    assert_eq!(p.row.monitor_value("DP-1"), Some(40.0));
}

#[test]
fn knobs_a_key_sends_at_once() {
    let mut p = Panel::limit(&[assignment("HDMI-A-1", 40, 60), assignment("DP-1", 30, 60)]);
    assert!(p.row.key(Key::Tab, false).handled);
    let outcome = p.row.key(Key::Right, false);
    let changes = outcome.command.expect("a key commits");
    let request = p.command(&changes);
    assert_eq!(touched(&request).0, ["DP-1"]);
    assert_eq!(limit_of(&request, "DP-1"), Some(31));
}

#[test]
fn knobs_accessible_increment_steps_that_knob() {
    let mut p = Panel::limit(&[assignment("HDMI-A-1", 40, 60), assignment("DP-1", 30, 60)]);
    // Knobs in value order: DP-1 (30), HDMI-A-1 (40).
    let changes = p.row.step_knob(1, true, false).expect("a command");
    assert_eq!(
        changes,
        [Change {
            monitor: "HDMI-A-1".into(),
            value: 41.0
        }]
    );
}

#[test]
fn knobs_frame_rate_in_divisor_mode_walks_the_monitor_divisors() {
    let mut a = assignment("HDMI-A-1", 40, 60);
    a.fps_mode = wlr_control::protocol::FpsMode::RefreshDivisor;
    a.fps = None;
    a.divisor = Some(2);
    let b = assignment("DP-1", 40, 30);
    let mut p = Panel::new(Kind::FrameRate, &[a, b]);
    let views = p.row.view();
    // 60 Hz ÷ 2 and a cap of 30: equal values, different point sets — two knobs.
    assert_eq!(views.knobs.len(), 2);
    assert!(p.row.key(Key::Tab, false).handled);
    assert!(p.row.key(Key::Tab, false).handled);
    let selected = p.row.view().knobs.into_iter().find(|k| k.view.selected);
    let names = selected.expect("a knob selected").view.names;
    let outcome = p.row.key(Key::Right, false);
    let changes = outcome.command.expect("a command");
    let request = p.command(&changes);
    if names == ["HDMI-A-1"] {
        let sent = crate::test_support::of(&request, "HDMI-A-1");
        assert_eq!(
            sent.divisor,
            Some(1),
            "the next point of 60 Hz after 30 is 60 (÷1)"
        );
    } else {
        assert_eq!(crate::test_support::of(&request, "DP-1").fps, Some(31));
    }
}

#[test]
fn knobs_occluded_limit_keeps_reduce() {
    let mut a = assignment("HDMI-A-1", 40, 60);
    let reduce = PowerPolicy {
        mode: PowerMode::Reduce,
        fps: Some(15),
    };
    a.power = Some(wlr_control::protocol::OutputPower {
        occluded: Some(reduce),
        fullscreen: None,
    });
    let mut b = a.clone();
    b.output = "DP-1".into();
    let mut p = Panel::new(Kind::Occluded, &[a, b]);
    let changes = p
        .row
        .key(Key::Right, true)
        .command
        .expect("one knob takes arrows");
    let request = p.command(&changes);
    let sent = crate::test_support::of(&request, "DP-1");
    let occluded = sent.power.and_then(|p| p.occluded).expect("occluded");
    assert_eq!(occluded.mode, PowerMode::Reduce);
    assert_eq!(occluded.fps, Some(20));
}

#[test]
fn knobs_fullscreen_groups_equal_caps_and_keeps_monitor_colors() {
    let mut a = assignment("DP-1", 40, 60);
    a.power = Some(OutputPower {
        fullscreen: Some(PowerPolicy::reduce(20)),
        ..OutputPower::default()
    });
    let mut b = assignment("HDMI-A-1", 30, 60);
    b.power = Some(OutputPower {
        occluded: Some(PowerPolicy::OFF),
        fullscreen: Some(PowerPolicy::reduce(20)),
    });
    let view = Panel::new(Kind::Fullscreen, &[a, b]).row.view();
    let [only] = view.knobs.as_slice() else {
        panic!("one shared knob expected, got {:?}", view.knobs);
    };
    assert!(!view.mixed);
    assert_eq!(only.view.face, Face::Sectors(2));
    assert_eq!(only.view.names, ["DP-1", "HDMI-A-1"]);
    assert_eq!(only.view.colors, [0, 1]);
    assert_eq!(only.view.value, 20.0);
}

#[test]
fn knobs_fullscreen_uses_default_cap_for_pause() {
    let mut a = assignment("DP-1", 40, 60);
    a.power = Some(OutputPower {
        occluded: Some(PowerPolicy::reduce(20)),
        fullscreen: Some(PowerPolicy::PAUSE),
    });
    let p = Panel::new(Kind::Fullscreen, &[a]);
    assert_eq!(
        p.row.monitor_value("DP-1"),
        Some(f64::from(PowerPolicy::DEFAULT_REDUCE_FPS))
    );
}

#[test]
fn knobs_fullscreen_changes_only_the_selected_outputs_fullscreen_policy() {
    let mut a = assignment("DP-1", 40, 24);
    a.power = Some(OutputPower {
        occluded: Some(PowerPolicy::OFF),
        fullscreen: Some(PowerPolicy::reduce(20)),
    });
    let mut b = assignment("HDMI-A-1", 30, 60);
    b.power = Some(OutputPower {
        occluded: Some(PowerPolicy::PAUSE),
        fullscreen: Some(PowerPolicy::reduce(30)),
    });
    let mut expected_assignment = a.clone();
    let mut p = Panel::new(Kind::Fullscreen, &[a, b]);
    let view = p.row.view();
    let [first, second] = view.knobs.as_slice() else {
        panic!("two distinct knobs expected, got {:?}", view.knobs);
    };
    assert!(view.mixed);
    assert_eq!(first.view.face, Face::Sectors(1));
    assert_eq!(first.view.names, ["DP-1"]);
    assert_eq!(first.view.colors, [0]);
    assert_eq!(first.view.value, 20.0);
    assert_eq!(second.view.face, Face::Sectors(1));
    assert_eq!(second.view.names, ["HDMI-A-1"]);
    assert_eq!(second.view.colors, [1]);
    assert_eq!(second.view.value, 30.0);

    let changes = p.row.step_knob(0, true, false).expect("a command");
    let request = p.command(&changes);
    let (assigned, expected) = touched(&request);
    assert_eq!(assigned, ["DP-1"]);
    assert_eq!(expected, ["DP-1"]);
    expected_assignment.power = Some(OutputPower {
        occluded: Some(PowerPolicy::OFF),
        fullscreen: Some(PowerPolicy::reduce(21)),
    });
    assert_eq!(
        crate::test_support::of(&request, "DP-1"),
        expected_assignment.canonical()
    );
}

#[test]
fn knobs_limit_step_keeps_the_forms_wallpaper_when_status_is_stale() {
    let mut old = assignment("DP-1", 40, 60);
    old.preset = Some("/w/old-preset".into());
    old.properties
        .insert("effect".into(), PropertyValue::Bool(false));
    let current = Assignment {
        project: "/w/other".into(),
        preset: Some("/w/current-preset".into()),
        properties: BTreeMap::from([("effect".into(), PropertyValue::Bool(true))]),
        ..assignment("DP-1", 40, 60)
    };
    let mut panel = Panel::limit(std::slice::from_ref(&current));
    panel.st = status(&[old]);
    let changes = panel.row.step_knob(0, true, false).expect("a limit change");
    let request = panel.command(&changes);

    let mut want = current.clone();
    want.power = Some(OutputPower {
        occluded: Some(PowerPolicy::reduce(41)),
        fullscreen: None,
    });
    assert_eq!(crate::test_support::of(&request, "DP-1"), want.canonical());
    assert_eq!(
        request
            .expected_assignment()
            .and_then(|bases| bases.get("DP-1")),
        Some(&Some(current))
    );
}

#[test]
fn knobs_consecutive_rate_and_settings_requests_keep_pending_changes() {
    let mut p = Panel::limit(&[assignment("DP-1", 40, 24)]);
    let changes = p.row.step_knob(0, true, false).expect("a limit change");
    let limit_request = p.command(&changes);
    let limit_edits = edits(Kind::Occluded, &changes, &p.sources);
    p.form.committed(&limit_edits, &limit_request);

    let rate_request = command(
        Kind::Rate,
        &[Change {
            monitor: "DP-1".into(),
            value: 1.25,
        }],
        &p.sources,
        Some(&p.st),
        p.form.bases(),
    )
    .expect("a rate request");
    let after_limit = crate::test_support::of(&limit_request, "DP-1");
    let after_rate = crate::test_support::of(&rate_request, "DP-1");
    assert_eq!(
        rate_request.expected_assignment().expect("form bases")["DP-1"],
        Some(after_limit.clone())
    );
    assert_eq!(
        after_rate,
        Assignment {
            playback_rate: playback::field_of(125),
            ..after_limit
        }
    );
    p.form.committed(&[], &rate_request);

    let mut edits = p.form.own().to_vec();
    edits[0].1.fullscreen = PowerPolicy::reduce(20);
    let settings_request =
        settings_command(Some(&p.st), &edits, p.form.bases()).expect("a settings request");
    assert_eq!(
        settings_request.expected_assignment().expect("form bases")["DP-1"],
        Some(after_rate)
    );
    assert_eq!(
        crate::test_support::of(&settings_request, "DP-1"),
        Assignment {
            fps: Some(24),
            power: Some(OutputPower {
                occluded: Some(PowerPolicy::reduce(41)),
                fullscreen: Some(PowerPolicy::reduce(20)),
            }),
            playback_rate: playback::field_of(125),
            ..Assignment::new("DP-1", "/w/scene")
        }
        .canonical()
    );
}

#[test]
fn knobs_colour_of_a_monitor_is_its_place_by_name_among_all() {
    let all = ["HDMI-A-1", "DP-1", "eDP-1", "DP-2"];
    let c = colors(all);
    // Name order without case: DP-1, DP-2, eDP-1, HDMI-A-1.
    assert_eq!(c["DP-1"], 0);
    assert_eq!(c["DP-2"], 1);
    assert_eq!(c["eDP-1"], 2);
    assert_eq!(c["HDMI-A-1"], 3);
    // Checking other monitors does not move a colour: it does not depend on
    // the checked set at all, only on the known monitors.
    let shuffled = colors(["eDP-1", "DP-2", "HDMI-A-1", "DP-1"]);
    assert_eq!(c, shuffled);
}

#[test]
fn knobs_palette_has_no_repeats_up_to_five() {
    let five = colors(["A-1", "B-1", "C-1", "D-1", "E-1"]);
    let mut seen: Vec<usize> = five.values().copied().collect();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), PALETTE);
    let six = colors(["A-1", "B-1", "C-1", "D-1", "E-1", "F-1"]);
    assert_eq!(six["F-1"], six["A-1"], "the sixth wraps around");
}

#[test]
fn knobs_segment_dots_follow_each_monitors_value() {
    // DP-1 (colour 0) and eDP-1 (2) on segment 1, HDMI-A-1 (3) on segment 0.
    let dots = segment_dots(&[(3, 0), (0, 1), (2, 1)], 3);
    assert_eq!(dots, vec![vec![3], vec![0, 2], Vec::<usize>::new()]);
    // An index outside the range is on no segment.
    assert_eq!(
        segment_dots(&[(0, -1), (1, 7)], 2),
        vec![Vec::<usize>::new(), Vec::new()]
    );
}

#[test]
fn knobs_accessible_label_names_the_monitors() {
    let p = Panel::limit(&[assignment("HDMI-A-1", 40, 60), assignment("DP-1", 30, 60)]);
    let view = p.row.view();
    assert_eq!(view.knobs.len(), 2);
    assert!(
        view.knobs[0].label.contains("DP-1"),
        "{}",
        view.knobs[0].label
    );
    assert!(view.knobs[1].label.contains("HDMI-A-1"));
    assert!(view.knobs[0].label.contains("Covered by windows"));
    assert_eq!(view.knobs[0].value, "30 fps");
    let together = Panel::limit(&[assignment("HDMI-A-1", 40, 60), assignment("DP-1", 40, 60)]);
    let label = &together.row.view().knobs[0].label;
    assert!(
        label.contains("DP-1") && label.contains("HDMI-A-1"),
        "{label}"
    );
}

#[test]
fn knobs_tooltip_names_the_hovered_knob_and_counts_past_three() {
    let mut p = Panel::new(
        Kind::FrameRate,
        &[assignment("HDMI-A-1", 40, 60), assignment("DP-1", 40, 60)],
    );
    // 60 fps of 1..=240 on 100 px.
    let x = (60.0 - 1.0) / 239.0 * 100.0;
    p.row.hover(x, 0.0);
    let view = p.row.view();
    assert_eq!(view.knobs[0].hover, HoverPart::Center);
    let (text, _) = view.tooltip.expect("a tooltip");
    assert_eq!(text, "DP-1, HDMI-A-1 · as fast as the monitor");
    assert_eq!(
        names_text(&["A".into(), "B".into(), "C".into(), "D".into(), "E".into()]),
        "A, B, C and 2 more"
    );
}

#[test]
fn knobs_counter_click_opens_the_detach_list() {
    let outs: Vec<Assignment> = ["A-1", "B-1", "C-1", "D-1"]
        .iter()
        .map(|n| assignment(n, 40, 60))
        .collect();
    let mut p = Panel::limit(&outs);
    assert!(p.row.press(CENTRE.0, CENTRE.1));
    assert_eq!(p.row.release(), None, "a click commits nothing");
    let list = p.row.view().list;
    assert_eq!(list.len(), 4);
    assert!(p.row.pick("C-1"));
    assert!(p.row.view().list.is_empty(), "picking closes the list");
    let changes = p.row.key(Key::Right, false).command.expect("a command");
    assert_eq!(
        changes,
        [Change {
            monitor: "C-1".into(),
            value: 41.0
        }]
    );
}

#[test]
fn knobs_multiple_switch_converts_each_monitor_over_its_refresh() {
    let mut a = assignment("HDMI-A-1", 40, 60);
    a.fps_mode = wlr_control::protocol::FpsMode::RefreshDivisor;
    a.fps = None;
    a.divisor = Some(2);
    let p = Panel::new(Kind::FrameRate, &[a, assignment("DP-1", 40, 30)]);
    let on = multiple_edits(&p.sources, true);
    assert_eq!(on.len(), 1, "HDMI-A-1 is in that mode already");
    assert_eq!(on[0].0, "DP-1");
    assert_eq!(on[0].1.divisor, 2, "60 Hz ÷ 2 is nearest to 30");
    let off = multiple_edits(&p.sources, false);
    assert_eq!(off.len(), 1);
    assert_eq!((off[0].0.as_str(), off[0].1.fps), ("HDMI-A-1", 30));
}
