use super::*;
use serde_json::json;

fn timeline(mode: &str) -> Value {
    json!({
        "c0": [
            {"frame": 4, "value": 1, "back": {"enabled": true, "x": -1, "y": 0}},
            {"frame": 0, "value": 0, "front": {"enabled": true, "x": 1, "y": 0}}
        ],
        "options": {"fps": 1, "length": 4, "mode": mode}
    })
}

fn parse(value: &Value, base: &[f32]) -> PropertyAnimation {
    PropertyAnimation::from_json(value, base, "fixture", "alpha").expect("valid timeline")
}

fn close(actual: f32, expected: f32) {
    assert!((actual - expected).abs() < 1.0e-6, "{actual} vs {expected}");
}

#[test]
fn property_animation_smoothstep_at_whole_frames_and_linear_between() {
    let animation = parse(&timeline("single"), &[0.7]);
    close(animation.sample(1.0)[0], 0.15625);
    close(animation.sample(2.0)[0], 0.5);
    close(animation.sample(1.5)[0], (0.15625 + 0.5) * 0.5);
}

#[test]
fn property_animation_disabled_handles_are_linear() {
    let mut value = timeline("single");
    value["c0"][0]["back"] = json!({"enabled": false, "x": -1, "y": 100});
    value["c0"][1]["front"] = json!({"enabled": false});
    let animation = parse(&value, &[0.0]);
    close(animation.sample(1.0)[0], 0.25);
    close(animation.sample(1.5)[0], 0.375);
}

#[test]
fn property_animation_loop_mirror_and_single() {
    let looped = parse(&timeline("loop"), &[0.0]);
    close(looped.sample(5.0)[0], 0.15625);
    assert_eq!(looped.sample(4.0)[0], 0.0);
    let mirror = parse(&timeline("mirror"), &[0.0]);
    assert_eq!(mirror.sample(4.0)[0], 1.0);
    close(mirror.sample(5.0)[0], 0.84375);
    assert_eq!(mirror.sample(8.0)[0], 0.0);
    let single = parse(&timeline("single"), &[0.0]);
    assert_eq!(single.sample(9.0)[0], 1.0);
    assert_eq!(single.sample(-1.0)[0], 0.0);
    assert_eq!(single.sample(f64::INFINITY)[0], 1.0);
    assert_eq!(single.sample(f64::NAN)[0], 0.0);
}

#[test]
fn property_animation_wraploop_uses_both_sides_of_the_seam() {
    let mut value = timeline("loop");
    value["c0"][0]["frame"] = json!(8);
    value["c0"][1]["frame"] = json!(2);
    value["options"]["length"] = json!(10);
    value["options"]["wraploop"] = json!(true);
    let wrapped = parse(&value, &[0.0]);
    close(wrapped.sample(9.0)[0], 0.84375);
    close(wrapped.sample(9.5)[0], (0.84375 + 0.5) * 0.5);
    close(wrapped.sample(10.0)[0], 0.5);
    close(wrapped.sample(11.0)[0], 0.15625);
    value["options"]["wraploop"] = Value::Null;
    let held = parse(&value, &[0.0]);
    assert_eq!(held.sample(9.0)[0], 1.0);
    assert_eq!(held.sample(11.0)[0], 0.0);
}

#[test]
fn property_animation_relative_channels_use_static_defaults_and_fractional_fps() {
    let mut value = timeline("single");
    value["options"]["fps"] = json!(0.1);
    value["relative"] = json!(true);
    value["c2"] = json!([{"frame": 1, "value": -2, "magic": true, "locklength": true}]);
    let animation = parse(&value, &[10.0, 20.0, 30.0]);
    let sample = animation.sample(10.0);
    close(sample[0], 10.15625);
    assert_eq!(sample[1..], [20.0, 28.0, 0.0]);

    value["c0"][0]["frame"] = json!(10);
    value["c0"][1]["frame"] = json!(9);
    value["options"]["length"] = json!(11);
    let adjacent = parse(&value, &[10.0, 20.0, 30.0]);
    close(adjacent.sample(95.0)[0], 10.5);
}

#[test]
fn property_animation_fractional_key_endpoints_and_handle_value_offsets() {
    let mut value = timeline("single");
    value["c0"][0]["frame"] = json!(3.5);
    value["c0"][1]["frame"] = json!(0.5);
    value["c0"][0]["back"]["y"] = json!(2);
    value["c0"][1]["front"]["y"] = json!(2);
    let animation = parse(&value, &[0.0]);
    assert_eq!(animation.sample(0.5)[0], 0.0);
    close(animation.sample(2.0)[0], 2.0);
    assert_eq!(animation.sample(3.5)[0], 1.0);
}

#[test]
fn property_animation_origin_and_scale_share_loader_alignment() {
    let curve = |property, value, base: &[f32]| {
        let animation = json!({
            "c0": [{"frame": 0, "value": value}],
            "options": {"fps": 1, "length": 1, "mode": "single"}
        });
        ImagePropertyAnimation::new(property, parse(&animation, base)).unwrap()
    };
    let mut state = ImageLayerState {
        pivot: [0.; 2],
        origin: [15.0, 20.0, 0.0],
        size: [10.0, 4.0],
        scale: [1.0; 3],
        angles: [0.0; 3],
        color: [1.0; 4],
        visible: true,
    };
    let anchor = [1.0, 0.0];
    curve(ImageProperty::Origin, 6.0, &[10.0, 20.0, 0.0]).apply(0.0, anchor, &mut state);
    assert_eq!(state.origin, [11.0, 20.0, 0.0]);
    curve(ImageProperty::Scale, 2.0, &[1.0; 3]).apply(0.0, anchor, &mut state);
    assert_eq!(state.scale, [2.0, 1.0, 1.0]);
    assert_eq!(state.origin, [16.0, 20.0, 0.0]);
}

#[test]
fn property_animation_invalid_or_paused_is_diagnosed_once() {
    let mut invalid = Vec::new();
    for (field, reason) in [
        ("/extra", "unknown animation field"),
        ("/options/extra", "unknown options field"),
        ("/c0/0/extra", "unknown key field"),
        ("/c0/0/back/extra", "unknown back field"),
    ] {
        let mut value = timeline("single");
        let (parent, key) = field.rsplit_once('/').unwrap();
        value.pointer_mut(parent).unwrap()[key] = json!(true);
        invalid.push((value, reason));
    }
    for (key, entry, reason) in [
        ("mode", json!("unrecognized"), "options.mode"),
        ("fps", json!(0), "options.fps"),
        ("length", json!("4"), "options.length"),
        ("startpaused", json!(true), "startpaused"),
    ] {
        let mut animation = timeline("single");
        animation["options"][key] = entry;
        invalid.push((animation, reason));
    }
    let mut empty = timeline("single");
    empty["c0"] = json!([]);
    invalid.push((empty, "1..=4096 keys"));
    let mut over = timeline("single");
    over["c0"] = Value::Array(vec![json!({"frame": 0, "value": 0}); MAX_KEYS + 1]);
    invalid.push((over, "1..=4096 keys"));
    let mut too_many = timeline("single");
    too_many["c1"] = json!([{"frame": 0, "value": 1}]);
    invalid.push((too_many, "component count"));

    for (animation, reason) in invalid {
        let (parsed, warnings) = crate::collect_warnings(|| {
            PropertyAnimation::from_json(&animation, &[0.7], "layer name", "alpha")
        });
        assert!(parsed.is_none());
        let [warning] = warnings.as_slice() else {
            panic!("{warnings:?}")
        };
        assert_eq!(warning.asset, "layer name");
        assert!(warning.message.contains("alpha"));
        assert!(warning.message.contains(reason), "{}", warning.message);
    }
}
