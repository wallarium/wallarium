//! CPU numeric oracles; no compositor, GPU, worker or external content.

use std::{f64::consts::LN_2, time::Duration};

use super::*;

fn sample(value: [f64; 2]) -> Option<SceneUv> {
    Some(SceneUv::new(value).expect("valid first-party point"))
}

fn near(actual: [f64; 2], expected: [f64; 2], tolerance: f64) {
    for (actual, expected) in actual.into_iter().zip(expected) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "actual {actual}, expected {expected}, tolerance {tolerance}"
        );
    }
}

fn pixels(state: &CameraState, width: u32, depth: [f32; 2]) -> [f64; 2] {
    state
        .offset()
        .origin_delta(width, [0.0; 2], depth)
        .expect("bounded first-party upload")
        .map(f64::from)
}

#[test]
fn analytic_held_target_half_life_and_partition_are_independent_of_frame_count() {
    let config = CameraConfig::new(0.2, LN_2, 1.0).unwrap();
    let point = sample([0.75, 1.0]); // At width200, the steady target is (10,-20).
    let initial = CameraState::new(config)
        .advanced(Duration::ZERO, point)
        .unwrap();
    let one = initial.advanced(Duration::from_secs(1), point).unwrap();
    near(pixels(&one, 200, [1.0; 2]), [5.0, -10.0], 1e-6);
    let two = one.advanced(Duration::from_secs(2), point).unwrap();
    near(pixels(&two, 200, [1.0; 2]), [7.5, -15.0], 1e-6);
    let half = initial.advanced(Duration::from_millis(500), point).unwrap();
    let partitioned = half.advanced(Duration::from_secs(1), point).unwrap();
    near(
        partitioned.offset().components(),
        one.offset().components(),
        1e-14,
    );
    let repeated = one
        .advanced(Duration::from_secs(1), sample([0.0, 0.0]))
        .unwrap();
    assert_eq!(
        repeated, one,
        "same timestamp must not integrate a second time"
    );
    assert_eq!(initial.offset().components(), [0.0; 2]);
    assert_ne!(pixels(&one, 200, [1.0; 2]), [10.0, -20.0]);
    // Euler would move by LN_2 of the target in this interval, not exactly half.
    assert!((pixels(&one, 200, [1.0; 2])[0] - 10.0 * LN_2).abs() > 1.0);
}

#[test]
fn actual_nonzero_delay_parameters_and_zero_depth_have_numeric_motion() {
    let state = CameraState::new(CameraConfig::new(0.5, 0.1, 0.15).unwrap())
        .advanced(Duration::ZERO, None)
        .unwrap()
        .advanced(Duration::from_secs(1), sample([0.75, 0.25]))
        .unwrap();
    // Independent preregistered numbers for 72*(1-exp(-.1)), not direct motion.
    near(pixels(&state, 3840, [1.0, 0.0]), [6.85170590, 0.0], 1e-5);
    near(pixels(&state, 3840, [0.8, 0.0]), [5.48136472, 0.0], 1e-5);
    near(pixels(&state, 3840, [0.5, 0.0]), [3.42585295, 0.0], 1e-5);
    assert_eq!(pixels(&state, 3840, [0.0; 2]), [0.0; 2]);
    near(pixels(&state, 3840, [0.0, 10.0]), [0.0, 68.5170590], 1e-5);
    assert!(pixels(&state, 3840, [1.0; 2])[0] < 7.0);
}

#[test]
fn actual_cover_and_one_y_conversion_produce_world_axis_offsets() {
    let point = map_surface_uv([0.75, 0.25], [2.0, 1.0]).unwrap();
    assert_eq!(point.components(), [0.625, 0.25]);
    let state = CameraState::new(CameraConfig::new(0.2, LN_2, 0.5).unwrap())
        .advanced(Duration::ZERO, None)
        .unwrap()
        .advanced(Duration::from_secs(1), Some(point))
        .unwrap();
    near(pixels(&state, 200, [1.0, 2.0]), [1.25, 5.0], 1e-6);
    near(pixels(&state, 200, [-1.0, -2.0]), [-1.25, -5.0], 1e-6);
    // Rotation is intentionally not an input to this scene-axis translation.
    // Compositing must add this delta after local rotation.
    near(state.offset().components(), [0.00625, 0.0125], 1e-15);
    assert_eq!(
        SceneUv::new([0.75, 0.25]).unwrap().components(),
        [0.75, 0.25]
    );
    let preceding = f32::from_bits(0x3f7f_ffff);
    assert_eq!(
        map_surface_uv([1.0, 0.0], [preceding; 2])
            .unwrap()
            .components(),
        [1.0, 0.0],
        "only the adjacent sub-one fill roundoff normalizes"
    );
    assert_eq!(
        map_surface_uv([0.5; 2], [f32::from_bits(0x3f7f_fffe), 1.0]),
        Err(CameraError::Cover)
    );
    let following = f32::from_bits(0x3f80_0001);
    near(
        map_surface_uv([1.0, 0.0], [following; 2])
            .unwrap()
            .components(),
        [0.9999999403953623, 0.000000059604637670851],
        1e-15,
    );
}

#[test]
fn neutral_pause_reanchor_seek_and_retained_resize_state_have_explicit_lifetimes() {
    let mut state = CameraState::new(CameraConfig::new(0.64, LN_2, 1.0).unwrap());
    state.reanchor(Duration::ZERO);
    state = state
        .advanced(Duration::from_secs(1), sample([0.75, 0.375]))
        .unwrap();
    near(pixels(&state, 100, [1.0; 2]), [8.0, 4.0], 1e-6);
    let paused = state.advanced(Duration::from_secs(1), None).unwrap();
    assert_eq!(
        paused, state,
        "held active clock freezes even if input is withdrawn"
    );
    let before = state.offset();
    state.reanchor(Duration::from_secs(101));
    assert_eq!(
        state.offset(),
        before,
        "known gap has no wall-clock catch-up"
    );
    state = state.advanced(Duration::from_secs(102), None).unwrap();
    near(pixels(&state, 100, [1.0; 2]), [4.0, 2.0], 1e-6);
    // Resize retains the state: only the actual cover used for future samples changes.
    near(state.offset().components(), [0.04, 0.02], 1e-15);
    let backwards = state.advanced(Duration::from_secs(5), None).unwrap();
    assert_eq!(backwards.offset().components(), [0.0; 2]);
    state.reset(Duration::from_secs(9));
    assert_eq!(state.offset().components(), [0.0; 2]);
    assert_eq!(
        CameraState::new(state.config).offset().components(),
        [0.0; 2]
    );
}

#[test]
fn validation_and_layer_failure_cannot_commit_a_proposed_state() {
    for invalid in [f64::NAN, f64::INFINITY, -0.1, 64.1] {
        assert_eq!(
            CameraConfig::new(invalid, 1.0, 1.0),
            Err(CameraError::Amount)
        );
        assert_eq!(
            CameraConfig::new(1.0, invalid, 1.0),
            Err(CameraError::Delay)
        );
    }
    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -64.1, 64.1] {
        assert_eq!(
            CameraConfig::new(1.0, 1.0, invalid),
            Err(CameraError::Influence)
        );
    }
    for accepted in [-64.0, -1.0, -0.1, -0.0, 0.0, 64.0] {
        assert!(CameraConfig::new(1.0, 1.0, accepted).is_ok());
    }
    assert_eq!(SceneUv::new([f64::NAN, 0.5]), Err(CameraError::Point));
    assert_eq!(SceneUv::new([1.1, 0.5]), Err(CameraError::Point));
    assert_eq!(
        map_surface_uv([0.5; 2], [0.0, 1.0]),
        Err(CameraError::Cover)
    );
    assert_eq!(
        map_surface_uv([0.5; 2], [f32::NAN, 1.0]),
        Err(CameraError::Cover)
    );
    let committed = CameraState::new(CameraConfig::new(1.0, 0.0, 1.0).unwrap())
        .advanced(Duration::ZERO, None)
        .unwrap();
    let candidate = committed
        .advanced(Duration::from_secs(1), sample([1.0, 0.0]))
        .unwrap();
    assert_eq!(
        candidate.offset().origin_delta(0, [0.0; 2], [1.0; 2]),
        Err(CameraError::SceneWidth)
    );
    assert_eq!(
        candidate
            .offset()
            .origin_delta(100, [0.0; 2], [f32::NAN, 0.0]),
        Err(CameraError::Depth)
    );
    assert_eq!(
        candidate.offset().origin_delta(100, [0.0; 2], [65.0, 0.0]),
        Err(CameraError::Depth)
    );
    assert_eq!(
        CameraOffset {
            pointer: [f64::MAX, 0.0],
            amount: 1.0,
        }
        .origin_delta(100, [0.0; 2], [1.0; 2]),
        Err(CameraError::Offset)
    );
    assert_eq!(
        CameraOffset {
            pointer: [1e38, 0.0],
            amount: 1.0,
        }
        .origin_delta(100, [0.0; 2], [1.0; 2]),
        Err(CameraError::Offset)
    );
    // A caller rejected one layer, so it does not install candidate. Both the
    // original timestamp and original offset remain intact; no rollback needed.
    assert_eq!(committed.previous, Some(Duration::ZERO));
    assert_eq!(committed.offset().components(), [0.0; 2]);
    for config in [
        CameraConfig::new(0.0, 1.0, 1.0).unwrap(),
        CameraConfig::new(1.0, 1.0, 0.0).unwrap(),
    ] {
        let neutral = CameraState::new(config)
            .advanced(Duration::ZERO, None)
            .unwrap()
            .advanced(Duration::from_secs(1), sample([1.0, 1.0]))
            .unwrap();
        assert_eq!(neutral.offset().components(), [0.0; 2]);
    }
    let zero_interval = committed
        .advanced(Duration::ZERO, sample([1.0, 0.0]))
        .unwrap();
    assert_eq!(zero_interval.offset().components(), [0.0; 2]);
    assert_eq!(
        candidate.offset().components(),
        [0.5; 2],
        "delay0 positive interval reaches target"
    );
}

#[test]
fn signed_influence_reverses_world_translation_without_changing_depth_or_axis_rules() {
    let point = sample([0.75, 0.25]);
    let negative = CameraState::new(CameraConfig::new(0.5, 0.0, -1.0).unwrap())
        .advanced(Duration::ZERO, None)
        .unwrap()
        .advanced(Duration::from_secs(1), point)
        .unwrap();
    let positive = CameraState::new(CameraConfig::new(0.5, 0.0, 1.0).unwrap())
        .advanced(Duration::ZERO, None)
        .unwrap()
        .advanced(Duration::from_secs(1), point)
        .unwrap();
    // Independent literal from centered (.25,+.25) * amount.5 * sign,
    // then width1000. The renderer's actual origin_delta f32 path is exercised.
    assert_eq!(pixels(&negative, 1000, [1.0; 2]), [-125.0, -125.0]);
    assert_eq!(pixels(&positive, 1000, [1.0; 2]), [125.0, 125.0]);
    assert_eq!(pixels(&negative, 1000, [0.0; 2]), [0.0; 2]);
    assert_eq!(pixels(&negative, 1000, [-1.0, 1.0]), [125.0, -125.0]);
    let center = negative
        .advanced(Duration::from_secs(2), sample([0.5; 2]))
        .unwrap();
    assert_eq!(pixels(&center, 1000, [1.0; 2]), [0.0; 2]);
}

#[test]
fn signed_target_half_life_pause_and_opposite_sample_transition_keep_the_same_rate_law() {
    let anchor = CameraState::new(CameraConfig::new(0.5, LN_2, -1.0).unwrap())
        .advanced(Duration::ZERO, None)
        .unwrap();
    let negative = anchor
        .advanced(Duration::from_secs(1), sample([0.75, 0.25]))
        .unwrap();
    // exp(-ln2)=.5: target(-125,-125), first interval(-62.5,-62.5).
    near(pixels(&negative, 1000, [1.0; 2]), [-62.5, -62.5], 1e-6);
    let paused = negative
        .advanced(Duration::from_secs(1), sample([0.25, 0.75]))
        .unwrap();
    assert_eq!(
        paused, negative,
        "dt0 never integrates the new signed target"
    );
    let positive = negative
        .advanced(Duration::from_secs(2), sample([0.25, 0.75]))
        .unwrap();
    // Halfway from -62.5 toward the reversed sample target+125 is +31.25.
    near(pixels(&positive, 1000, [1.0; 2]), [31.25, 31.25], 1e-6);
    assert_eq!(negative.previous, Some(Duration::from_secs(1)));
    near(pixels(&negative, 1000, [1.0; 2]), [-62.5, -62.5], 1e-6);
    let neutral = positive.advanced(Duration::from_secs(3), None).unwrap();
    near(pixels(&neutral, 1000, [1.0; 2]), [15.625, 15.625], 1e-6);
}

#[test]
fn parallax_position_follows_the_unscaled_pointer_with_the_camera_delay() {
    // Decision `shaders/parallax-position-smoothed-pointer`: Y up, centre when neutral, same one-pole law as the
    // displacement, but independent of amount and (signed) influence.
    let config = CameraConfig::new(0.2, LN_2, -3.0).unwrap();
    let state = CameraState::new(config);
    assert_eq!(state.parallax_position(), [0.5, 0.5]);
    let point = sample([1.0, 0.0]); // top-right corner of the scene
    let initial = state.advanced(Duration::ZERO, point).unwrap();
    assert_eq!(initial.parallax_position(), [0.5, 0.5]);
    let one = initial.advanced(Duration::from_secs(1), point).unwrap();
    near(one.parallax_position().map(f64::from), [0.75, 0.75], 1e-6);
    let settled = one.advanced(Duration::from_secs(60), point).unwrap();
    near(settled.parallax_position().map(f64::from), [1.0, 1.0], 1e-6);
    // Leaving returns toward the centre; a backward seek resets it.
    let back = settled.advanced(Duration::from_secs(61), None).unwrap();
    near(back.parallax_position().map(f64::from), [0.75, 0.75], 1e-6);
    let seek = back.advanced(Duration::from_secs(1), point).unwrap();
    assert_eq!(seek.parallax_position(), [0.5, 0.5]);
    let mut reset = settled;
    reset.reset(Duration::from_secs(70));
    assert_eq!(reset.parallax_position(), [0.5, 0.5]);
    // Delay zero reaches the pointer on the first positive interval.
    let immediate = CameraState::new(CameraConfig::new(0.0, 0.0, 0.0).unwrap())
        .advanced(Duration::ZERO, sample([0.25, 1.0]))
        .unwrap()
        .advanced(Duration::from_millis(16), sample([0.25, 1.0]))
        .unwrap();
    near(
        immediate.parallax_position().map(f64::from),
        [0.25, 0.0],
        1e-6,
    );
}

/// The clock of 2866203962: depth 1, amount 0.5, 590 right of and 140 below the
/// centre of a 3840x2160 scene. The original engine shows it further out by
/// half that distance while the pointer rests in the middle.
#[test]
fn an_off_centre_layer_is_displaced_by_its_position_while_the_pointer_rests() {
    let resting = CameraState::new(CameraConfig::new(0.5, 0.0, 0.1).unwrap());
    let delta = |state: &CameraState, from_centre, depth| {
        state
            .offset()
            .origin_delta(3840, from_centre, depth)
            .unwrap()
    };
    assert_eq!(delta(&resting, [590.0, -140.0], [1.0; 2]), [295.0, -70.0]);
    assert_eq!(delta(&resting, [590.0, -140.0], [-0.5, 0.0]), [-147.5, 0.0]);
    assert_eq!(delta(&resting, [0.0; 2], [1.0; 2]), [0.0; 2]);
    // The pointer part is added on top of the position.
    let moved = resting
        .advanced(Duration::ZERO, None)
        .unwrap()
        .advanced(Duration::from_secs(1), sample([1.0, 0.5]))
        .unwrap();
    assert_eq!(delta(&moved, [590.0, -140.0], [1.0; 2]), [391.0, -70.0]);
    let off = CameraState::new(CameraConfig::new(0.0, 0.0, 0.0).unwrap());
    assert_eq!(delta(&off, [590.0, -140.0], [1.0; 2]), [0.0; 2]);
}
