use super::fixtures::*;
use super::*;
use serde_json::json;

/// Detector watching `eDP-1` with workspaces 1 (active, active window
/// `active`) and 2 (inactive), fed `windows` as the initial snapshot.
pub(crate) fn detector(windows: Vec<Value>, active: Option<u64>) -> Detector {
    let mut detector = Detector::default();
    detector.set_output(OUT, Some(SIZE)).unwrap();
    detector.on_event(
        &json!({"WorkspacesChanged":{"workspaces":[workspace(1,OUT,true,active),workspace(2,OUT,false,None)]}}),
    );
    detector.on_event(&json!({"WindowsChanged":{"windows":windows}}));
    detector
}

fn raw(windows: Vec<Value>, active: Option<u64>) -> Visibility {
    detector(windows, active).classify(OUT)
}

#[test]
fn desktop_visibility_classifies_layouts_by_table() {
    use Visibility::*;
    let cases: Vec<(&str, Vec<Value>, Option<u64>, Visibility)> = vec![
        ("empty workspace", vec![], None, Open),
        (
            "windows only on another workspace",
            vec![tiled(1, 2, 1, (2304., 1440.))],
            None,
            Open,
        ),
        ("one half column", vec![tiled(1, 1, 1, HALF)], Some(1), Open),
        (
            "two half columns fill the view",
            vec![tiled(1, 1, 1, HALF), tiled(2, 1, 2, HALF)],
            Some(1),
            Occluded,
        ),
        (
            "four columns, active last (scrolled to the end)",
            (1..=4).map(|id| tiled(id, 1, id, HALF)).collect(),
            Some(4),
            Occluded,
        ),
        (
            "maximized column with gaps (94 %)",
            vec![tiled(1, 1, 1, (2280., 1368.))],
            Some(1),
            Occluded,
        ),
        (
            "column at 85 % width stays open",
            vec![tiled(1, 1, 1, (1958., 1440.))],
            Some(1),
            Open,
        ),
        (
            "two stacked tiles in one column",
            vec![tiled(1, 1, 1, (2280., 684.)), tiled(2, 1, 1, (2280., 684.))],
            Some(2),
            Occluded,
        ),
        (
            "fullscreen active tile",
            vec![tiled(1, 1, 1, (2304., 1440.))],
            Some(1),
            Fullscreen,
        ),
        (
            "fullscreen-sized tile that is not active is only occluding",
            vec![tiled(1, 1, 1, (2304., 1440.)), tiled(2, 1, 2, HALF)],
            Some(2),
            Occluded,
        ),
        (
            "active narrow column at the strip end next to a wide one",
            vec![
                tiled(1, 1, 1, (1500., 1440.)),
                tiled(2, 1, 2, (300., 1440.)),
            ],
            Some(2),
            Open,
        ),
        (
            "floating without position adds nothing",
            vec![floating(1, 1, (2304., 1440.), None)],
            Some(1),
            Open,
        ),
        (
            "floating covering the output is fullscreen",
            vec![floating(1, 1, (2304., 1440.), Some((0., 0.)))],
            Some(1),
            Fullscreen,
        ),
        (
            "large floating at 95 %",
            vec![floating(1, 1, (2304., 1368.), Some((0., 72.)))],
            Some(1),
            Occluded,
        ),
        (
            "overlapping floating windows are not double counted",
            vec![
                floating(1, 1, (1500., 1440.), Some((0., 0.))),
                floating(2, 1, (1500., 1440.), Some((500., 0.))),
            ],
            Some(1),
            Open,
        ),
        (
            "floating active window: every tiled column is tried",
            vec![
                tiled(1, 1, 1, (2280., 1368.)),
                tiled(2, 1, 2, (400., 1368.)),
                floating(3, 1, (300., 200.), None),
            ],
            Some(3),
            Occluded,
        ),
        (
            "floating active window over one half column",
            vec![
                tiled(1, 1, 1, HALF),
                floating(2, 1, (300., 200.), Some((10., 10.))),
            ],
            Some(2),
            Open,
        ),
        (
            "half column plus floating over the other half sum up",
            vec![
                tiled(1, 1, 1, (1152., 1440.)),
                floating(2, 1, (1152., 1440.), Some((1152., 0.))),
            ],
            Some(1),
            Occluded,
        ),
        (
            "floating over the same half column does not add",
            vec![
                tiled(1, 1, 1, (1152., 1440.)),
                floating(2, 1, (1152., 1440.), Some((0., 0.))),
            ],
            Some(2),
            Open,
        ),
    ];
    for (name, windows, active, expected) in cases {
        assert_eq!(raw(windows, active), expected, "{name}");
    }
}

/// The EventStream of niri 26.12 on two 1280x800 monitors while windows were
/// opened, scrolled, stacked, tabbed, floated and made fullscreen. The lines
/// between the events are the steps: what was done and, measured on
/// screenshots taken right after it, the share of the wallpaper in sight on
/// every monitor.
const RECORDING: &str = include_str!("fixtures/niri/v26.12.jsonl");

#[test]
fn desktop_visibility_agrees_with_the_screen_of_niri_26_12() {
    let mut detector = Detector::default();
    let mut fullscreen = Vec::new();
    let mut steps = 0;
    for line in RECORDING.lines() {
        let line: Value = serde_json::from_str(line).unwrap();
        let Some(step) = line["step"].as_str() else {
            detector.on_event(&line);
            assert_eq!(detector.fault(), None, "{line}");
            continue;
        };
        steps += 1;
        for (output, screen) in line["outputs"].as_object().unwrap() {
            let (width, height) = pair(&screen["size"]).unwrap();
            let size = Size { width, height };
            detector.set_output(output, Some(size)).unwrap();
            let visibility = detector.classify(output);
            let covered = screen["seen"].as_f64().unwrap() <= 1. - OCCLUDED_COVERAGE;
            let told = match step {
                // Zoomed out, the workspaces no longer stand where the events say.
                "overview over fullscreen" => false,
                // The events are the same as with the small tab shown.
                "the tall tab beside the active column" => false,
                _ => covered,
            };
            assert_eq!(
                visibility.is_hidden(),
                told,
                "{step}: {output} is {visibility:?}, {screen}"
            );
            if visibility == Visibility::Fullscreen {
                fullscreen.push((step.to_owned(), output.to_owned()));
            }
        }
    }
    assert_eq!(steps, 43, "the whole recording was replayed");
    let expected = [
        ("maximized to the edges", "Virtual-1"),
        ("fullscreen", "Virtual-1"),
        ("fullscreen again", "Virtual-1"),
        ("fullscreen workspace", "Virtual-1"),
        ("overview closed", "Virtual-1"),
        ("a floating window opens over fullscreen", "Virtual-1"),
        ("the floating window is active", "Virtual-1"),
        ("the floating window is closed", "Virtual-1"),
        ("tabs fullscreen", "Virtual-1"),
        ("fullscreen on the second monitor", "Virtual-2"),
        ("fullscreen at scale 1.5", "Virtual-2"),
    ]
    .map(|(step, output)| (step.to_owned(), output.to_owned()));
    assert_eq!(fullscreen, expected);
}

/// A tile as niri 26.12 reports it: tile `index` of `column` on workspace 1.
fn tile(id: u64, (column, index): (u64, u64), size: (f64, f64), pos: Option<(f64, f64)>) -> Value {
    let mut window = tiled(id, 1, column, size);
    window["layout"]["pos_in_scrolling_layout"] = json!([column, index]);
    window["layout"]["tile_pos_in_workspace_view"] = json!(pos);
    window
}

#[test]
fn desktop_visibility_floating_windows_add_to_placed_columns() {
    let column = || tile(1, (1, 1), HALF, Some((12., 60.)));
    let beside = floating(2, 1, HALF, Some((1158., 60.)));
    assert_eq!(
        raw(vec![column(), beside], Some(1)),
        Visibility::Occluded,
        "over the other half"
    );
    let above = floating(2, 1, HALF, Some((12., 60.)));
    assert_eq!(
        raw(vec![column(), above], Some(1)),
        Visibility::Open,
        "over the column"
    );
}

#[test]
fn desktop_visibility_shown_tab_is_not_guessed() {
    use Visibility::*;
    let small = (1134.4, 400.);
    let (left, right) = (Some((12., 60.)), Some((1158., 60.)));
    let cases: Vec<(&str, Vec<Value>, Option<u64>, Visibility)> = vec![
        (
            "a tall tab may be hidden behind a small one",
            vec![
                tile(1, (1, 1), HALF, left),
                tile(2, (1, 2), small, left),
                tile(3, (2, 1), HALF, right),
            ],
            Some(3),
            Open,
        ),
        (
            "the active tab is the shown one",
            vec![
                tile(1, (1, 1), HALF, left),
                tile(2, (1, 2), small, left),
                tile(3, (2, 1), HALF, right),
            ],
            Some(1),
            Occluded,
        ),
        (
            "tabs of one size cover the same whichever is shown",
            vec![
                tile(1, (1, 1), HALF, left),
                tile(2, (1, 2), HALF, left),
                tile(3, (2, 1), HALF, right),
            ],
            Some(3),
            Occluded,
        ),
        (
            "the shown tab may be the narrow one, out of view",
            vec![
                tile(1, (1, 1), HALF, Some((-500., 60.))),
                tile(2, (1, 2), (400., 1368.), None),
                tile(3, (2, 1), (1654., 1440.), Some((650., 0.))),
            ],
            Some(3),
            Open,
        ),
        (
            "stacked tiles are all shown",
            vec![
                tile(1, (1, 1), (2280., 678.), Some((12., 60.))),
                tile(2, (1, 2), (2280., 678.), Some((12., 750.))),
                tile(3, (1, 3), (2280., 678.), None),
            ],
            Some(3),
            Occluded,
        ),
    ];
    for (name, windows, active, expected) in cases {
        assert_eq!(raw(windows, active), expected, "{name}");
    }
}

#[test]
fn desktop_visibility_tile_without_a_position_is_out_of_view_only_on_a_niri_that_reports_them() {
    let full = (2280., 1368.);
    let unplaced = |detector: &mut Detector| {
        detector.on_event(&json!({"WindowsChanged":{"windows":[tile(1, (1, 1), full, None)]}}));
    };
    let mut detector = detector(vec![tile(1, (1, 1), full, None)], Some(1));
    assert_eq!(detector.classify(OUT), Visibility::Occluded, "older niri");
    detector
        .on_event(&json!({"WindowsChanged":{"windows":[tile(1, (1, 1), full, Some((12., 60.)))]}}));
    assert_eq!(detector.classify(OUT), Visibility::Occluded, "in view");
    unplaced(&mut detector);
    assert_eq!(detector.classify(OUT), Visibility::Open, "out of view");
    // The next connection may lead to another niri.
    detector.disconnect();
    detector.on_event(&json!({"WorkspacesChanged":{"workspaces":[workspace(1,OUT,true,Some(1))]}}));
    unplaced(&mut detector);
    assert_eq!(detector.classify(OUT), Visibility::Occluded, "older niri");
}

#[test]
fn desktop_visibility_unknown_without_snapshot_size_or_layout() {
    let mut detector = Detector::default();
    detector.set_output(OUT, None).unwrap();
    assert_eq!(detector.classify(OUT), Visibility::Unknown, "no snapshot");
    let mut sized = self::detector(vec![tiled(1, 1, 1, (2304., 1440.))], Some(1));
    assert_eq!(sized.classify(OUT), Visibility::Fullscreen);
    sized.set_output(OUT, None).unwrap();
    assert_eq!(sized.classify(OUT), Visibility::Unknown, "size withdrawn");
    sized
        .set_output(
            OUT,
            Some(Size {
                width: f64::NAN,
                height: 1.,
            }),
        )
        .unwrap();
    assert_eq!(sized.classify(OUT), Visibility::Unknown, "invalid size");
    assert_eq!(
        sized.classify("HDMI-A-1"),
        Visibility::Unknown,
        "unwatched output"
    );
    sized.remove_output(OUT);
    assert_eq!(sized.classify(OUT), Visibility::Unknown, "removed output");
    assert!(
        sized.raw_visibility().is_empty(),
        "removed output is unwatched"
    );
    let names: Vec<&str> = [
        Visibility::Open,
        Visibility::Occluded,
        Visibility::Fullscreen,
        Visibility::Unknown,
    ]
    .map(Visibility::as_str)
    .to_vec();
    assert_eq!(names, ["open", "occluded", "fullscreen", "unknown"]);
    let mut no_layout = tiled(2, 1, 2, HALF);
    no_layout.as_object_mut().unwrap().remove("layout");
    assert_eq!(
        raw(vec![tiled(1, 1, 1, (2304., 1440.)), no_layout], Some(1)),
        Visibility::Unknown,
        "older niri without layout fields"
    );
    let mut no_workspace = Detector::default();
    no_workspace.set_output("DP-2", Some(SIZE)).unwrap();
    no_workspace.on_event(&json!({"WorkspacesChanged":{"workspaces":[]}}));
    no_workspace.on_event(&json!({"WindowsChanged":{"windows":[]}}));
    assert_eq!(
        no_workspace.classify("DP-2"),
        Visibility::Unknown,
        "output without workspace"
    );
}

#[test]
fn desktop_visibility_overview_and_workspace_switch_follow_the_layout() {
    let mut detector = detector(vec![tiled(1, 1, 1, (2280., 1368.))], Some(1));
    assert_eq!(detector.classify(OUT), Visibility::Occluded);
    detector.on_event(&json!({"OverviewOpenedOrClosed":{"is_open":true}}));
    assert_eq!(
        detector.classify(OUT),
        Visibility::Open,
        "overview shows it"
    );
    detector.on_event(&json!({"OverviewOpenedOrClosed":{"is_open":false}}));
    assert_eq!(detector.classify(OUT), Visibility::Occluded);
    detector.on_event(&json!({"WorkspaceActivated":{"id":2,"focused":true}}));
    assert_eq!(detector.classify(OUT), Visibility::Open, "empty workspace");
    detector.on_event(&json!({"WorkspaceActivated":{"id":1,"focused":true}}));
    assert_eq!(detector.classify(OUT), Visibility::Occluded);
}

#[test]
fn desktop_visibility_window_open_fullscreen_and_close() {
    let mut detector = detector(vec![tiled(1, 1, 1, HALF)], Some(1));
    assert_eq!(detector.classify(OUT), Visibility::Open);
    detector.on_event(&json!({"WindowOpenedOrChanged":{"window":tiled(2,1,2,HALF)}}));
    assert_eq!(
        detector.raw_visibility(),
        BTreeMap::from([(OUT.to_owned(), Visibility::Occluded)]),
        "classification is unfiltered: no enter delay here"
    );
    detector.on_event(
        &json!({"WindowLayoutsChanged":{"changes":[[2,{"pos_in_scrolling_layout":[2,1],"tile_size":[2304.0,1440.0]}]]}}),
    );
    assert_eq!(
        detector.classify(OUT),
        Visibility::Occluded,
        "active window is 1"
    );
    detector
        .on_event(&json!({"WorkspaceActiveWindowChanged":{"workspace_id":1,"active_window_id":2}}));
    assert_eq!(detector.classify(OUT), Visibility::Fullscreen);
    detector.on_event(&json!({"WindowClosed":{"id":2}}));
    assert_eq!(detector.classify(OUT), Visibility::Open);
}

#[test]
fn desktop_visibility_disconnect_and_faults_report_unknown() {
    let mut detector = detector(vec![tiled(1, 1, 1, (2304., 1440.))], Some(1));
    assert_eq!(detector.classify(OUT), Visibility::Fullscreen);
    detector.disconnect();
    assert_eq!(detector.classify(OUT), Visibility::Unknown);
    let mut faulty = self::detector(vec![tiled(1, 1, 1, (2304., 1440.))], Some(1));
    faulty.on_event(&json!({"WindowClosed":{"id":"x"}}));
    assert_eq!(faulty.classify(OUT), Visibility::Unknown);
    assert_eq!(faulty.fault(), Some("niri closed id missing"));
    faulty.on_event(&json!({"WindowsChanged":{"windows":[]}}));
    assert_eq!(
        faulty.classify(OUT),
        Visibility::Unknown,
        "fault holds until reconnect"
    );
    let too_many: Vec<Value> = (0..=4096).map(|id| tiled(id, 2, 1, HALF)).collect();
    let mut bounded = self::detector(too_many, None);
    assert_eq!(bounded.fault(), Some("niri list exceeds bound"));
    assert_eq!(bounded.classify(OUT), Visibility::Unknown);
    bounded.disconnect();
    assert_eq!(bounded.fault(), None);
    for event in [
        json!([]),
        json!({"A":{},"B":{}}),
        json!({"WindowsChanged":{"windows":[{"id":1},{"id":1}]}}),
    ] {
        let mut detector = Detector::default();
        detector.on_event(&event);
        assert!(detector.fault().is_some(), "{event}");
    }
    let mut outputs = Detector::default();
    for index in 0..32 {
        outputs.set_output(&format!("DP-{index}"), None).unwrap();
    }
    assert!(outputs.set_output("DP-32", None).is_err());
    assert!(outputs.set_output("", None).is_err());
}

#[test]
fn desktop_visibility_unrelated_and_future_events_change_nothing() {
    let mut detector = detector(vec![tiled(1, 1, 1, HALF)], Some(1));
    for event in [
        json!({"WindowFocusChanged":{"id":null}}),
        json!({"WindowFocusTimestampChanged":{"id":1,"focus_timestamp":{"secs":1,"nanos":0}}}),
        json!({"KeyboardLayoutSwitched":{"idx":0}}),
        json!({"FutureEvent":{"anything":[1,2,3]}}),
    ] {
        detector.on_event(&event);
        assert_eq!(detector.fault(), None, "{event}");
        assert_eq!(detector.classify(OUT), Visibility::Open, "{event}");
    }
}

/// Real niri 26.04 `windows` entry from the development machine (pid and
/// title removed): a floating system monitor on the 2560x1440 HDMI output,
/// placed below the 68 px panel; it covers 94 % of the output.
#[test]
fn desktop_visibility_real_floating_window_occludes() {
    const HDMI: &str = "HDMI-A-1";
    let window: Value = serde_json::from_str(
        r#"{"id": 172, "app_id": "dev.duxlabs.shell", "workspace_id": 14, "is_focused": false,
        "is_floating": true, "is_urgent": false, "layout": {"pos_in_scrolling_layout": null,
        "tile_size": [2554.0, 1357.0], "window_size": [2554, 1357],
        "tile_pos_in_workspace_view": [1.0, 68.0], "window_offset_in_tile": [0.0, 0.0]},
        "focus_timestamp": {"secs": 73046, "nanos": 881152254}}"#,
    )
    .unwrap();
    let mut detector = Detector::default();
    detector
        .set_output(
            HDMI,
            Some(Size {
                width: 2560.,
                height: 1440.,
            }),
        )
        .unwrap();
    detector.on_event(
        &json!({"WorkspacesChanged":{"workspaces":[workspace(14,HDMI,true,Some(172)),workspace(15,HDMI,false,None)]}}),
    );
    detector.on_event(&json!({"WindowsChanged":{"windows":[window]}}));
    assert_eq!(detector.classify(HDMI), Visibility::Occluded);
    // Moved half off the output by a layout change: no longer occluding.
    detector.on_event(
        &json!({"WindowLayoutsChanged":{"changes":[[172,{"pos_in_scrolling_layout":null,
        "tile_size":[2554.0,1357.0],"window_size":[2554,1357],
        "tile_pos_in_workspace_view":[1280.0,68.0],"window_offset_in_tile":[0.0,0.0]}]]}}),
    );
    assert_eq!(detector.classify(HDMI), Visibility::Open);
}
