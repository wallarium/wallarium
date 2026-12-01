use super::*;

const R: f64 = 13.0;

/// 0..100 on a 100 px track: one pixel is one unit, so positions read as values.
fn scale() -> Scale {
    Scale {
        min: 0.0,
        max: 100.0,
        step: 1.0,
        big_step: 10.0,
    }
}

fn track() -> Track {
    Track {
        width_px: 100.0,
        snap_px: 6.0,
        click_slop_px: 3.0,
    }
}

fn mon(name: &str, value: f64, color: usize) -> MonitorInput {
    MonitorInput {
        name: name.to_owned(),
        value,
        color,
        points: None,
    }
}

fn mon_points(name: &str, value: f64, refresh: f64) -> MonitorInput {
    MonitorInput {
        points: Some(refresh_divisors(refresh)),
        ..mon(name, value, 0)
    }
}

fn knob(monitors: Vec<MonitorInput>) -> MultiKnob {
    MultiKnob::new(scale(), track(), monitors)
}

/// Knobs as `(value, [names])`, in value order.
fn layout(k: &MultiKnob) -> Vec<(f64, Vec<String>)> {
    k.knobs().into_iter().map(|v| (v.value, v.names)).collect()
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

fn change(monitor: &str, value: f64) -> Change {
    Change {
        monitor: monitor.to_owned(),
        value,
    }
}

#[test]
fn multi_knob_groups_equal_values_into_one_knob() {
    struct Case {
        values: &'static [(&'static str, f64)],
        want: &'static [(f64, &'static [&'static str])],
    }
    let cases = [
        Case {
            values: &[("HDMI-A-1", 60.0), ("DP-1", 30.0)],
            want: &[(30.0, &["DP-1"]), (60.0, &["HDMI-A-1"])],
        },
        Case {
            values: &[("HDMI-A-1", 60.0), ("DP-1", 60.0)],
            want: &[(60.0, &["DP-1", "HDMI-A-1"])],
        },
        Case {
            // Name order is case-insensitive: DP-1 < eDP-1 < HDMI-A-1.
            values: &[("HDMI-A-1", 60.0), ("eDP-1", 60.0), ("DP-1", 60.0)],
            want: &[(60.0, &["DP-1", "eDP-1", "HDMI-A-1"])],
        },
        Case {
            values: &[("HDMI-A-1", 60.0), ("eDP-1", 30.0), ("DP-1", 60.0)],
            want: &[(30.0, &["eDP-1"]), (60.0, &["DP-1", "HDMI-A-1"])],
        },
    ];
    for case in cases {
        let k = knob(case.values.iter().map(|(n, v)| mon(n, *v, 0)).collect());
        let want: Vec<_> = case.want.iter().map(|(v, n)| (*v, names(n))).collect();
        assert_eq!(layout(&k), want, "values {:?}", case.values);
        assert_eq!(k.mixed(), case.want.len() > 1);
    }
}

#[test]
fn multi_knob_counter_from_four_monitors() {
    let all = ["DP-1", "DP-2", "eDP-1", "HDMI-A-1", "HDMI-A-2"];
    for n in 1..=5 {
        let k = knob(all[..n].iter().map(|m| mon(m, 60.0, 0)).collect());
        let face = k.knobs()[0].face;
        let want = if n <= SECTOR_LIMIT {
            Face::Sectors(n)
        } else {
            Face::Counter(n)
        };
        assert_eq!(face, want, "{n} monitors");
    }
    assert_eq!(SECTOR_LIMIT, 3);
}

#[test]
fn multi_knob_hit_center_and_sector_by_angle() {
    let c = CENTER_RATIO * R;
    let s = 0.8 * R;
    let (sin120, cos120) = (120f64.to_radians().sin(), 120f64.to_radians().cos());
    // (dx, dy, members, expected); y grows downwards, sectors go clockwise from 12 o'clock.
    let cases: &[(f64, f64, usize, Option<Hit>)] = &[
        (0.0, 0.0, 2, Some(Hit::Center)),
        (c, 0.0, 2, Some(Hit::Center)),
        (c + 0.01, 0.0, 2, Some(Hit::Sector(0))),
        (0.0, -s, 2, Some(Hit::Sector(0))),
        (s, 0.0, 2, Some(Hit::Sector(0))),
        (0.0, s, 2, Some(Hit::Sector(1))),
        (-s, 0.0, 2, Some(Hit::Sector(1))),
        (-0.01, -s, 2, Some(Hit::Sector(1))),
        (s * sin120, -s * cos120, 3, Some(Hit::Sector(1))),
        (-s * sin120, -s * cos120, 3, Some(Hit::Sector(2))),
        (0.0, -s, 3, Some(Hit::Sector(0))),
        (s, 0.0, 1, Some(Hit::Center)),
        (s, 0.0, 4, Some(Hit::Center)),
        (R + 0.01, 0.0, 2, None),
        (R + 0.01, 0.0, 4, None),
    ];
    for &(dx, dy, n, want) in cases {
        assert_eq!(hit_test(dx, dy, R, n), want, "dx={dx} dy={dy} n={n}");
    }
}

#[test]
fn multi_knob_single_monitor_knob_is_all_center() {
    assert_eq!(hit_test(0.0, 0.0, R, 1), Some(Hit::Center));
    let edge = R - 0.01;
    for angle in [0.0_f64, 90.0, 180.0, 270.0, 359.0] {
        let (sin, cos) = angle.to_radians().sin_cos();
        assert_eq!(
            hit_test(edge * sin, -edge * cos, R, 1),
            Some(Hit::Center),
            "angle={angle}°"
        );
    }
    assert_eq!(hit_test(R + 0.01, 0.0, R, 1), None);

    let mut k = knob(vec![mon("eDP-1", 30.0, 0), mon("HDMI-A-1", 60.0, 1)]);
    let press_x = 30.0 + edge;
    assert_eq!(k.press(press_x, 0.0, R), Some(Hit::Center));
    k.move_to(press_x + 10.0);
    assert_eq!(
        layout(&k),
        vec![(40.0, names(&["eDP-1"])), (60.0, names(&["HDMI-A-1"]))]
    );
    assert_eq!(k.release(), Some(vec![change("eDP-1", 40.0)]));
}

#[test]
fn multi_knob_sector_drag_detaches_one_monitor() {
    let mut k = knob(vec![mon("HDMI-A-1", 60.0, 0), mon("DP-1", 60.0, 1)]);
    // Right half = sector 0 = DP-1.
    assert_eq!(k.press(60.0 + 0.8 * R, 0.0, R), Some(Hit::Sector(0)));
    k.move_to(60.0 + 0.8 * R - 22.0);
    let views = k.knobs();
    assert_eq!(
        layout(&k),
        vec![(38.0, names(&["DP-1"])), (60.0, names(&["HDMI-A-1"]))]
    );
    assert!(views[0].dragging && !views[1].dragging);
    assert_eq!(k.release(), Some(vec![change("DP-1", 38.0)]));
    assert_eq!(
        layout(&k),
        vec![(38.0, names(&["DP-1"])), (60.0, names(&["HDMI-A-1"]))]
    );
}

#[test]
fn multi_knob_center_drag_moves_whole_knob() {
    let mut k = knob(vec![mon("HDMI-A-1", 60.0, 0), mon("DP-1", 60.0, 1)]);
    assert_eq!(k.press(61.0, 1.0, R), Some(Hit::Center));
    k.move_to(41.0);
    assert_eq!(layout(&k), vec![(40.0, names(&["DP-1", "HDMI-A-1"]))]);
    assert_eq!(
        k.release(),
        Some(vec![change("DP-1", 40.0), change("HDMI-A-1", 40.0)])
    );
    assert_eq!(layout(&k), vec![(40.0, names(&["DP-1", "HDMI-A-1"]))]);
}

#[test]
fn multi_knob_drag_is_preview_only_until_release() {
    let mut k = knob(vec![mon("HDMI-A-1", 60.0, 0)]);
    k.press(60.0, 0.0, R);
    k.move_to(20.0);
    assert_eq!(k.monitor_value("HDMI-A-1"), Some(60.0));
    assert_eq!(k.knobs()[0].value, 20.0);
}

#[test]
fn multi_knob_escape_cancels_drag_without_command() {
    let mut k = knob(vec![mon("HDMI-A-1", 60.0, 0), mon("DP-1", 60.0, 1)]);
    k.press(60.0 + 0.8 * R, 0.0, R);
    k.move_to(30.0);
    let out = k.key(Key::Escape, false);
    assert_eq!(
        out,
        KeyOutcome {
            handled: true,
            command: None
        }
    );
    assert_eq!(layout(&k), vec![(60.0, names(&["DP-1", "HDMI-A-1"]))]);
    assert_eq!(k.release(), None);
    assert!(!k.is_dragging());
}

#[test]
fn multi_knob_click_without_move_selects() {
    let mut k = knob(vec![mon("HDMI-A-1", 60.0, 0), mon("DP-1", 30.0, 1)]);
    k.press(60.0 + 0.8 * R, 0.0, R);
    k.move_to(60.0 + 0.8 * R + 2.0); // inside the click slop
    assert_eq!(k.release(), None);
    let sel: Vec<_> = k.knobs().iter().map(|v| v.selected).collect();
    assert_eq!(sel, vec![false, true]);
}

#[test]
fn multi_knob_snaps_to_nearby_knob() {
    let mut k = knob(vec![mon("HDMI-A-1", 60.0, 0), mon("DP-1", 30.0, 1)]);
    k.press(30.0, 0.0, R);
    k.move_to(50.0); // 10 px away: no snap
    assert!(k.knobs().iter().all(|v| !v.snap_target));
    assert_eq!(k.knobs()[0].value, 50.0);
    k.move_to(55.0); // 5 px away, inside 6 px zone
    let views = k.knobs();
    let target: Vec<_> = views.iter().filter(|v| v.snap_target).collect();
    assert_eq!(target.len(), 1);
    assert_eq!(target[0].names, names(&["HDMI-A-1"]));
    assert_eq!(
        views.iter().find(|v| v.dragging).map(|v| v.value),
        Some(60.0)
    );
    assert_eq!(k.release(), Some(vec![change("DP-1", 60.0)]));
    assert_eq!(layout(&k), vec![(60.0, names(&["DP-1", "HDMI-A-1"]))]);
    assert!(!k.mixed());
}

#[test]
fn multi_knob_detached_sector_released_back_rejoins() {
    let mut k = knob(vec![mon("HDMI-A-1", 60.0, 0), mon("DP-1", 60.0, 1)]);
    k.press(60.0 + 0.8 * R, 0.0, R);
    k.move_to(60.0 + 0.8 * R + 20.0);
    k.move_to(60.0 + 0.8 * R + 4.0);
    assert!(k.knobs().iter().any(|v| v.snap_target));
    assert_eq!(k.release(), None);
    assert_eq!(layout(&k), vec![(60.0, names(&["DP-1", "HDMI-A-1"]))]);
}

#[test]
fn multi_knob_different_point_sets_never_merge() {
    // 60 Hz points: 60, 30, 20, 15, 12, 10, 8.57.., 7.5; 144 Hz: 144, 72, 48, 36, 28.8, 24, ...
    let mut k = knob(vec![
        mon_points("HDMI-A-1", 30.0, 60.0),
        mon_points("DP-1", 36.0, 144.0),
        mon_points("eDP-1", 30.0, 30.0), // 30 Hz panel: same value 30, other set
    ]);
    // Equal value 30, different point sets: two knobs at 30.
    assert_eq!(k.knobs().len(), 3);
    // Drag DP-1 (36) right onto HDMI-A-1's 30? Move it left by 5 px: 31 raw.
    k.press(36.0, 0.0, R);
    k.move_to(31.0);
    assert!(k.knobs().iter().all(|v| !v.snap_target));
    // Preview snaps to DP-1's own nearest point (28.8), not to 30.
    let dragged = k.knobs().into_iter().find(|v| v.dragging).map(|v| v.value);
    assert_eq!(dragged, Some(28.8));
    assert_eq!(k.release(), Some(vec![change("DP-1", 28.8)]));
    assert_eq!(k.knobs().len(), 3);
}

#[test]
fn multi_knob_same_point_set_snaps_and_merges() {
    let mut k = knob(vec![
        mon_points("HDMI-A-1", 30.0, 60.0),
        mon_points("DP-1", 20.0, 60.0),
    ]);
    k.press(20.0, 0.0, R);
    k.move_to(26.0);
    assert!(k.knobs().iter().any(|v| v.snap_target));
    assert_eq!(k.release(), Some(vec![change("DP-1", 30.0)]));
    assert_eq!(k.knobs().len(), 1);
}

#[test]
fn multi_knob_drag_snaps_to_points() {
    let mut k = knob(vec![mon_points("HDMI-A-1", 60.0, 60.0)]);
    k.press(60.0, 0.0, R);
    // Raw 27 → nearest of {..., 20, 30, 60} is 30.
    k.move_to(27.0);
    assert_eq!(k.knobs()[0].value, 30.0);
    // Raw 16.5 → 15 (|1.5|) beats 20 (|3.5|).
    k.move_to(16.5);
    assert_eq!(k.knobs()[0].value, 15.0);
    assert_eq!(k.release(), Some(vec![change("HDMI-A-1", 15.0)]));
}

#[test]
fn multi_knob_continuous_drag_snaps_to_step() {
    let mut k = MultiKnob::new(
        Scale {
            min: 0.0,
            max: 2.0,
            step: 0.25,
            big_step: 0.5,
        },
        track(),
        vec![mon("HDMI-A-1", 1.0, 0)],
    );
    k.press(50.0, 0.0, R);
    k.move_to(60.0); // raw 1.2 → 1.25
    assert_eq!(k.knobs()[0].value, 1.25);
    assert_eq!(k.knobs()[0].value_text, "1.25");
    k.move_to(500.0); // clamped to max
    assert_eq!(k.knobs()[0].value, 2.0);
}

#[test]
fn multi_knob_keyboard_steps_with_shift() {
    let mut k = knob(vec![mon("HDMI-A-1", 60.0, 0), mon("DP-1", 60.0, 1)]);
    // No selection, one knob: arrows act on it.
    let cases: &[(Key, bool, Option<f64>)] = &[
        (Key::Right, false, Some(61.0)),
        (Key::Right, true, Some(71.0)),
        (Key::Left, true, Some(61.0)),
        (Key::Left, false, Some(60.0)),
    ];
    for &(key, shift, want) in cases {
        let out = k.key(key, shift);
        assert!(out.handled);
        let want = want.map(|v| vec![change("DP-1", v), change("HDMI-A-1", v)]);
        assert_eq!(out.command, want, "{key:?} shift={shift}");
    }
    let mut edge = knob(vec![mon("HDMI-A-1", 0.0, 0)]);
    assert_eq!(
        edge.key(Key::Left, true),
        KeyOutcome {
            handled: true,
            command: None
        }
    );
}

#[test]
fn multi_knob_keyboard_needs_selection_when_mixed() {
    let mut k = knob(vec![mon("HDMI-A-1", 60.0, 0), mon("DP-1", 30.0, 1)]);
    assert!(!k.key(Key::Right, false).handled);
    k.key(Key::Tab, false);
    assert_eq!(
        k.key(Key::Right, false).command,
        Some(vec![change("DP-1", 31.0)])
    );
}

#[test]
fn multi_knob_keyboard_walks_points() {
    let mut k = knob(vec![mon_points("HDMI-A-1", 30.0, 60.0)]);
    assert_eq!(
        k.key(Key::Right, false).command,
        Some(vec![change("HDMI-A-1", 60.0)])
    );
    assert_eq!(k.key(Key::Right, false).command, None);
    assert_eq!(
        k.key(Key::Left, false).command,
        Some(vec![change("HDMI-A-1", 30.0)])
    );
    assert_eq!(
        k.key(Key::Left, false).command,
        Some(vec![change("HDMI-A-1", 20.0)])
    );
    // Shift: nearest point to 20 - 10 = 10 beyond 20.
    assert_eq!(
        k.key(Key::Left, true).command,
        Some(vec![change("HDMI-A-1", 10.0)])
    );
}

#[test]
fn multi_knob_keyboard_merges_on_equal_value() {
    let mut k = knob(vec![mon("HDMI-A-1", 60.0, 0), mon("DP-1", 59.0, 1)]);
    k.key(Key::Tab, false); // DP-1 at 59
    k.key(Key::Right, false);
    assert_eq!(layout(&k), vec![(60.0, names(&["DP-1", "HDMI-A-1"]))]);
}

#[test]
fn multi_knob_tab_walks_knobs_by_value() {
    let mut k = knob(vec![
        mon("HDMI-A-1", 60.0, 0),
        mon("DP-1", 30.0, 1),
        mon("eDP-1", 45.0, 2),
    ]);
    let selected = |k: &MultiKnob| -> Vec<String> {
        k.knobs()
            .into_iter()
            .find(|v| v.selected)
            .map(|v| v.names)
            .unwrap_or_default()
    };
    let mut seen = Vec::new();
    while k.key(Key::Tab, false).handled {
        seen.push(selected(&k));
    }
    assert_eq!(
        seen,
        vec![names(&["DP-1"]), names(&["eDP-1"]), names(&["HDMI-A-1"])]
    );
    // Past the last knob Tab leaves the widget and keeps the selection.
    assert_eq!(selected(&k), names(&["HDMI-A-1"]));
    assert!(k.key(Key::BackTab, false).handled);
    assert_eq!(selected(&k), names(&["eDP-1"]));

    let mut fresh = knob(vec![mon("HDMI-A-1", 60.0, 0), mon("DP-1", 30.0, 1)]);
    assert!(fresh.key(Key::BackTab, false).handled);
    assert_eq!(selected(&fresh), names(&["HDMI-A-1"]));
}

#[test]
fn multi_knob_detach_from_counter_through_list() {
    let all = ["DP-1", "DP-2", "eDP-1", "HDMI-A-1"];
    let mut k = knob(all.iter().map(|m| mon(m, 60.0, 0)).collect());
    assert!(k.select_monitor("eDP-1"));
    assert_eq!(k.selected_monitor(), Some("eDP-1"));
    assert_eq!(
        k.key(Key::Right, true).command,
        Some(vec![change("eDP-1", 70.0)])
    );
    assert_eq!(
        layout(&k),
        vec![
            (60.0, names(&["DP-1", "DP-2", "HDMI-A-1"])),
            (70.0, names(&["eDP-1"]))
        ]
    );
    assert!(!k.select_monitor("VGA-1"));
}

#[test]
fn multi_knob_press_monitor_drags_one_from_counter() {
    let all = ["DP-1", "DP-2", "eDP-1", "HDMI-A-1"];
    let mut k = knob(all.iter().map(|m| mon(m, 60.0, 0)).collect());
    assert!(k.press_monitor("DP-2", 60.0));
    k.move_to(80.0);
    assert_eq!(k.release(), Some(vec![change("DP-2", 80.0)]));
}

#[test]
fn multi_knob_view_carries_names_labels_colors() {
    let k = knob(vec![
        mon("HDMI-A-1", 60.0, 0),
        mon("DP-1", 60.0, 1),
        mon("eDP-1", 60.0, 2),
    ]);
    let v = &k.knobs()[0];
    assert_eq!(v.names, names(&["DP-1", "eDP-1", "HDMI-A-1"]));
    assert_eq!(v.labels, names(&["DP1", "E1", "H1"]));
    assert_eq!(v.colors, vec![1, 2, 0]);
    assert_eq!(v.value_text, "60");
    assert_eq!(v.x, 60.0);
}

#[test]
fn multi_knob_labels_are_short_and_unique() {
    let cases: &[(&[&str], &[&str])] = &[
        (&["HDMI-A-1", "HDMI-A-2"], &["H1", "H2"]),
        (&["DP-1", "HDMI-A-1", "eDP-1"], &["DP1", "H1", "E1"]),
        (&["HDMI-A-1", "HDMI-B-1"], &["HA1", "HB1"]),
        (&["DVI-I-1", "DVI-D-1", "DP-1"], &["DI1", "DD1", "DP1"]),
        (&["VGA-1", "Virtual-1"], &["VGA1", "VIRTUAL1"]),
        (&["eDP-1"], &["E1"]),
        (&["WAYLAND"], &["W"]),
    ];
    for &(input, want) in cases {
        assert_eq!(short_labels(input), names(want), "{input:?}");
    }
    let many = [
        "HDMI-A-1", "HDMI-A-2", "HDMI-B-1", "DP-1", "DP-2", "eDP-1", "DVI-D-1",
    ];
    let labels = short_labels(&many);
    let mut uniq = labels.clone();
    uniq.sort();
    uniq.dedup();
    assert_eq!(uniq.len(), labels.len(), "{labels:?}");
}

#[test]
fn multi_knob_sector_path_two_halves() {
    assert_eq!(sector_path(0, 2, R), "M 13 13 L 13 0 A 13 13 0 0 1 13 26 Z");
    assert_eq!(sector_path(1, 2, R), "M 13 13 L 13 26 A 13 13 0 0 1 13 0 Z");
    assert_eq!(
        sector_path(0, 1, R),
        "M 13 0 A 13 13 0 1 1 13 26 A 13 13 0 1 1 13 0 Z"
    );
    // Third of 3 starts at 240° (lower left) and ends at 12 o'clock.
    assert_eq!(
        sector_path(2, 3, 10.0),
        "M 10 10 L 1.34 15 A 10 10 0 0 1 10 0 Z"
    );
    assert_eq!(sector_path(3, 3, R), "");
    assert_eq!(sector_path(0, 0, R), "");
}

#[test]
fn multi_knob_refresh_divisors() {
    assert_eq!(
        refresh_divisors(60.0),
        vec![7.5, 60.0 / 7.0, 10.0, 12.0, 15.0, 20.0, 30.0, 60.0]
    );
}

#[test]
fn multi_knob_update_keeps_selection_by_name() {
    let mut k = knob(vec![mon("HDMI-A-1", 60.0, 0), mon("DP-1", 30.0, 1)]);
    k.key(Key::Tab, false);
    k.update_monitors(vec![
        mon("HDMI-A-1", 60.0, 0),
        mon("DP-1", 40.0, 1),
        mon("eDP-1", 10.0, 2),
    ]);
    assert_eq!(k.selected_monitor(), Some("DP-1"));
    assert_eq!(layout(&k)[1], (40.0, names(&["DP-1"])));
}

#[test]
fn multi_knob_select_knob_by_value_order() {
    let mut k = knob(vec![mon("HDMI-A-1", 40.0, 0), mon("DP-1", 30.0, 1)]);
    assert!(k.select_knob(1));
    assert_eq!(k.selected_monitor(), Some("HDMI-A-1"));
    assert!(!k.select_knob(2));
    let out = k.key(Key::Left, false);
    assert_eq!(out.command, Some(vec![change("HDMI-A-1", 39.0)]));
}
