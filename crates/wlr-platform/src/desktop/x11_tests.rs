//! X11 adapter: EWMH property interpretation and the per-output
//! classification of a scene, on fixtures (no X server). The scenes model
//! what a Cinnamon/XFCE/MATE session lists: the desktop windows (ours and a
//! desktop manager's), a panel, framed windows with `_NET_FRAME_EXTENTS`,
//! GTK client-side decorations with a `_GTK_FRAME_EXTENTS` shadow,
//! override-redirect windows. [The values are from EWMH 1.5 and the plan's
//! source reading, not captured from a live session.]
use super::super::Visibility;
use super::*;

/// Atom numbers for the fixtures (any distinct values do).
fn atoms() -> Atoms {
    Atoms {
        _NET_CLIENT_LIST_STACKING: 300,
        _NET_CURRENT_DESKTOP: 301,
        _NET_SHOWING_DESKTOP: 302,
        _NET_SUPPORTING_WM_CHECK: 303,
        _NET_WM_STATE: 304,
        _NET_WM_STATE_FULLSCREEN: 305,
        _NET_WM_STATE_HIDDEN: 306,
        _NET_WM_DESKTOP: 307,
        _NET_WM_WINDOW_TYPE: 308,
        _NET_WM_WINDOW_TYPE_NORMAL: 309,
        _NET_WM_WINDOW_TYPE_DIALOG: 310,
        _NET_WM_WINDOW_TYPE_UTILITY: 311,
        _NET_WM_WINDOW_TYPE_DESKTOP: 312,
        _NET_WM_WINDOW_TYPE_DOCK: 313,
        _NET_WM_WINDOW_TYPE_TOOLBAR: 314,
        _NET_WM_WINDOW_TYPE_MENU: 315,
        _NET_WM_WINDOW_TYPE_SPLASH: 316,
        _NET_WM_WINDOW_TYPE_NOTIFICATION: 317,
        _NET_FRAME_EXTENTS: 318,
        _GTK_FRAME_EXTENTS: 319,
    }
}

const LEFT: Area = (0, 0, 1920, 1080);
const RIGHT: Area = (1920, 0, 2560, 1440);

fn outputs() -> Vec<(String, Area)> {
    vec![("eDP-1".into(), LEFT), ("DP-1".into(), RIGHT)]
}

fn window(area: Area) -> Client {
    Client {
        props: Props {
            role: Role::Window,
            fullscreen: false,
            hidden: false,
            desktop: Some(0),
            frame: [0; 4],
            shadow: [0; 4],
        },
        area,
    }
}

fn with(client: Client, change: impl FnOnce(&mut Props)) -> Client {
    let mut client = client;
    change(&mut client.props);
    client
}

fn scene(clients: Vec<Client>) -> Scene {
    Scene {
        outputs: outputs(),
        clients,
        current_desktop: Some(0),
        showing_desktop: false,
        override_redirect: Vec::new(),
    }
}

fn visibility(scene: &Scene) -> Vec<(String, Visibility)> {
    classify(scene)
        .expect("valid scene")
        .into_iter()
        .map(|(name, view)| (name, view.classify()))
        .collect()
}

fn expect(scene: &Scene, left: Visibility, right: Visibility) {
    assert_eq!(
        visibility(scene),
        [("DP-1".to_owned(), right), ("eDP-1".to_owned(), left)],
        "{scene:#?}"
    );
}

#[test]
fn desktop_windows_and_panels_never_cover() {
    use Visibility::Open;
    // Our background and nemo's desktop window on each output, a panel.
    let desktop = |area| with(window(area), |props| props.role = Role::Desktop);
    let scene = scene(vec![
        desktop(LEFT),
        desktop(RIGHT),
        desktop((0, 0, 4480, 1440)),
        desktop((0, 1040, 1920, 40)),
    ]);
    expect(&scene, Open, Open);
}

#[test]
fn a_maximized_framed_window_occludes_its_output_only() {
    use Visibility::{Occluded, Open};
    // A framed window: client area below a 30 px title bar under a 40 px panel;
    // the frame (title) hides the background too.
    let framed = with(window((0, 70, 1920, 970)), |props| {
        props.frame = [0, 0, 30, 0]
    });
    expect(&scene(vec![framed]), Occluded, Open);
    // Without the frame extents it would cover 970/1080 < 90 %.
    let bare = window((0, 70, 1920, 970));
    expect(&scene(vec![bare]), Open, Open);
}

#[test]
fn csd_shadow_is_not_coverage() {
    use Visibility::{Occluded, Open};
    // GTK client-side decorations: the window is 40 px larger on each side
    // than what it shows; the shadow is transparent.
    let shadowed = |visible: Area| {
        let (x, y, width, height) = visible;
        with(window((x - 40, y - 40, width + 80, height + 80)), |props| {
            props.shadow = [40; 4];
        })
    };
    expect(&scene(vec![shadowed(LEFT)]), Occluded, Open);
    // 85 % visible plus a shadow that would push it over 90 %.
    expect(&scene(vec![shadowed((0, 0, 1632, 1080))]), Open, Open);
    // A shadow larger than the window leaves nothing.
    let empty = with(window((0, 0, 50, 50)), |props| props.shadow = [40; 4]);
    assert_eq!(covered(&empty), None);
}

#[test]
fn fullscreen_goes_to_the_output_it_overlaps_most() {
    use Visibility::{Fullscreen, Occluded, Open};
    let video = with(window(RIGHT), |props| props.fullscreen = true);
    expect(&scene(vec![video]), Open, Fullscreen);
    // Straddling: mostly on the left output.
    let straddle = with(window((100, 0, 1920, 1080)), |props| {
        props.fullscreen = true
    });
    expect(&scene(vec![straddle]), Fullscreen, Open);
    // A fullscreen window off every output counts nowhere.
    let away = with(window((9000, 0, 100, 100)), |props| props.fullscreen = true);
    expect(&scene(vec![away]), Open, Open);
    // Fullscreen on the right, a maximized window on the left.
    let left = window(LEFT);
    expect(
        &scene(vec![
            left,
            with(window(RIGHT), |props| props.fullscreen = true),
        ]),
        Occluded,
        Fullscreen,
    );
}

#[test]
fn hidden_and_other_desktop_windows_do_not_count() {
    use Visibility::{Fullscreen, Occluded, Open};
    let minimized = with(window(LEFT), |props| props.hidden = true);
    let elsewhere = with(window(LEFT), |props| props.desktop = Some(1));
    let hidden_fullscreen = with(window(RIGHT), |props| {
        props.fullscreen = true;
        props.hidden = true;
    });
    expect(
        &scene(vec![minimized, elsewhere, hidden_fullscreen]),
        Open,
        Open,
    );
    // Sticky (all desktops) and unspecified desktops count.
    let sticky = with(window(LEFT), |props| props.desktop = Some(ALL_DESKTOPS));
    let unspecified = with(window(RIGHT), |props| {
        props.desktop = None;
        props.fullscreen = true;
    });
    expect(&scene(vec![sticky, unspecified]), Occluded, Fullscreen);
    // Toolbars, menus, splash screens never cover.
    let splash = with(window(LEFT), |props| props.role = Role::Other);
    expect(&scene(vec![splash]), Open, Open);
}

#[test]
fn show_desktop_uncovers_everything() {
    use Visibility::Open;
    let mut scene = scene(vec![
        window(LEFT),
        with(window(RIGHT), |props| props.fullscreen = true),
    ]);
    scene.showing_desktop = true;
    expect(&scene, Open, Open);
}

#[test]
fn a_full_output_override_redirect_window_is_fullscreen() {
    use Visibility::{Fullscreen, Open};
    // A lock screen (override-redirect) over the left output, a menu and a
    // tooltip on the right one.
    let mut with_lock = scene(Vec::new());
    with_lock.override_redirect = vec![LEFT, (2000, 100, 300, 400), (2400, 900, 120, 24)];
    expect(&with_lock, Fullscreen, Open);
    // One over the whole screen covers both.
    let mut whole = scene(Vec::new());
    whole.override_redirect = vec![(0, 0, 4480, 1440)];
    expect(&whole, Fullscreen, Fullscreen);
    // 85 % of the output is not enough.
    let mut partial = scene(Vec::new());
    partial.override_redirect = vec![(0, 0, 1632, 1080)];
    expect(&partial, Open, Open);
}

#[test]
fn malformed_scenes_are_refused() {
    let mut many = scene(Vec::new());
    many.outputs = (0..=MAX_OUTPUTS)
        .map(|index| (format!("OUT-{index}"), LEFT))
        .collect();
    assert_eq!(classify(&many), Err("x11 outputs exceed bound"));
    let mut duplicate = scene(Vec::new());
    duplicate.outputs = vec![("eDP-1".into(), LEFT), ("eDP-1".into(), RIGHT)];
    assert_eq!(classify(&duplicate), Err("duplicate x11 output"));
    let mut invalid = scene(Vec::new());
    invalid.outputs = vec![(String::new(), LEFT)];
    assert_eq!(classify(&invalid), Err("x11 output name invalid"));
    // A degenerate CRTC is Unknown, not an error.
    let mut degenerate = scene(Vec::new());
    degenerate.outputs = vec![("eDP-1".into(), (0, 0, 0, 1080))];
    assert_eq!(
        visibility(&degenerate),
        [("eDP-1".to_owned(), Visibility::Unknown)]
    );
}

#[test]
fn window_type_list_picks_the_first_known_role() {
    let atoms = atoms();
    let cases: &[(Option<&[u32]>, Role)] = &[
        // Absent or empty: normal (EWMH).
        (None, Role::Window),
        (Some(&[]), Role::Window),
        (Some(&[309]), Role::Window),
        (Some(&[310]), Role::Window),
        (Some(&[311]), Role::Window),
        (Some(&[312]), Role::Desktop),
        (Some(&[313]), Role::Desktop),
        (Some(&[316]), Role::Other),
        (Some(&[315, 309]), Role::Other),
        // An unknown vendor type first, then a known fallback.
        (Some(&[999, 309]), Role::Window),
        (Some(&[999, 313]), Role::Desktop),
        // Only unknown types: not counted.
        (Some(&[999]), Role::Other),
    ];
    for (types, expected) in cases {
        assert_eq!(role(*types, &atoms), *expected, "{types:?}");
    }
}

#[test]
fn properties_are_read_defensively() {
    let atoms = atoms();
    let props = props(
        Some(&[309]),
        Some(&[999, 305, 306]),
        Some(&[2, 7]),
        Some(&[1, 2, 30, 4]),
        Some(&[40, 40, 40, 40]),
        &atoms,
    );
    assert_eq!(
        props,
        Props {
            role: Role::Window,
            fullscreen: true,
            hidden: true,
            desktop: Some(2),
            frame: [1, 2, 30, 4],
            shadow: [40; 4],
        }
    );
    // Missing, short or absurd extents count as none.
    let props = props_of(None, Some(&[1, 2, 3]), Some(&[0, 0, 0, 100_000]));
    assert_eq!((props.frame, props.shadow), ([0; 4], [0; 4]));
    let props = props_of(Some(&[]), None, None);
    assert_eq!(props.desktop, None);
    assert!(!props.fullscreen && !props.hidden);
}

fn props_of(desktop: Option<&[u32]>, frame: Option<&[u32]>, shadow: Option<&[u32]>) -> Props {
    props(None, None, desktop, frame, shadow, &atoms())
}

#[test]
fn display_values_are_bounded() {
    assert!(valid_display(":0"));
    assert!(valid_display("localhost:10.0"));
    assert!(valid_display("/tmp/launch-x/org.xquartz:0"));
    assert!(!valid_display(""));
    assert!(!valid_display(":0\n"));
    assert!(!valid_display(&"x".repeat(256)));
}

/// Live check on a running X server with an EWMH window manager (or the
/// wlr-platform `live_fake_desktop_session` playing one): the snapshot
/// monitor's own thread on `DISPLAY`, watching `LIVE_OUTPUT` (default
/// `XWAYLAND0`); prints the status and visibility on every change for
/// `LIVE_SECONDS` (default 20).
///
/// `DISPLAY=:N cargo test -p wlr-platform live_x11_layout -- --ignored --nocapture`
#[test]
#[ignore = "needs a running X server"]
fn live_x11_layout_monitor() {
    use super::super::{Adapter, LayoutSource, snapshot::Monitor};
    use std::time::{Duration, Instant};
    let display = std::env::var("DISPLAY").expect("DISPLAY");
    let output = std::env::var("LIVE_OUTPUT").unwrap_or_else(|_| "XWAYLAND0".into());
    let seconds: u64 = std::env::var("LIVE_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(20);
    let (observed, changes) = std::sync::mpsc::sync_channel(64);
    let monitor = Monitor::spawn(Adapter::X11(display), None, Some(observed)).expect("monitor");
    monitor.set_outputs(&[(output, None)].into_iter().collect());
    let started = Instant::now();
    let mut seen = None;
    while started.elapsed() < Duration::from_secs(seconds) {
        let _ = changes.recv_timeout(Duration::from_millis(200));
        if let Some(layout) = monitor.changed_since(seen) {
            seen = Some((layout.epoch, layout.revision));
            println!(
                "{:>6.2}s visibility {:?}\n        status {}",
                started.elapsed().as_secs_f64(),
                layout.visibility,
                monitor.status()
            );
        }
    }
    println!("final status {}", monitor.status());
}
