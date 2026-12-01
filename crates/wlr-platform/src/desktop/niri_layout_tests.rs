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
