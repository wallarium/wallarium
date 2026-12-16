//! CPU tests of the visible-region crop: regions, footprints and scissors.
use super::*;

thread_local! {
    /// Drops the blur footprint growth (negative control of the GPU tests).
    pub(crate) static NARROW_BLUR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Rect {
    Rect { x0, y0, x1, y1 }
}

fn inside(rect: Rect, point: [f64; 2]) -> bool {
    // Parameters are f32 uniforms; the expected positions are f64.
    const EPS: f64 = 1e-6;
    point[0] >= rect.x0 - EPS
        && point[0] <= rect.x1 + EPS
        && point[1] >= rect.y0 - EPS
        && point[1] <= rect.y1 + EPS
}

#[test]
fn a_wide_scene_on_a_16_10_output_shows_its_middle_two_thirds() {
    // 1888636115: 3440×1440 on eDP 2880×1800, cover scale 1.25.
    let region = output_region(
        [3440, 1440],
        [2880, 1800],
        crate::Placement::default(),
        wlr_content::CameraZoom::ONE,
    );
    assert_eq!(region, rect(568., 0., 2872., 1440.));
    // Same aspect: the whole scene.
    assert_eq!(
        output_region(
            [1920, 1080],
            [3840, 2160],
            crate::Placement::default(),
            wlr_content::CameraZoom::ONE
        ),
        rect(0., 0., 1920., 1080.)
    );
}

#[test]
fn layer_uv_follows_the_composite_placement() {
    let mut params = Params::default();
    params.v[7] = [1720., 720., 3440., 1440.];
    let uv = layer_uv(&params, [1720., 720.], rect(568., 0., 2872., 1440.)).expect("visible");
    assert!((uv.x0 - 568. / 3440.).abs() < 1e-12 && (uv.x1 - 2872. / 3440.).abs() < 1e-12);
    assert_eq!((uv.y0, uv.y1), (0., 1.));
    // Shake moves the layer: the visible UV moves the other way.
    let moved = layer_uv(&params, [1750., 720.], rect(568., 0., 2872., 1440.)).expect("visible");
    assert!((moved.x0 - 538. / 3440.).abs() < 1e-12);
    // Scene Y up maps to UV Y down.
    let top = layer_uv(&params, [1720., 720.], rect(0., 1080., 3440., 1440.)).expect("visible");
    assert_eq!((top.y0, top.y1), (0., 0.25));
    // Degenerate (hidden) and off-screen layers are not planned.
    params.v[7][2] = 0.;
    assert!(layer_uv(&params, [1720., 720.], Rect::UNIT).is_none());
    params.v[7][2] = 100.;
    assert!(layer_uv(&params, [-500., 720.], rect(0., 0., 3440., 1440.)).is_none());
}

#[test]
fn scissors_cover_every_texel_centre_plus_one_and_skip_whole_targets() {
    assert_eq!(scissor(Rect::UNIT, [100, 50]), None);
    assert_eq!(
        scissor(rect(0.25, 0., 0.75, 1.), [100, 50]),
        Some([24, 0, 52, 50])
    );
    // An empty or out-of-range need still draws at least one texel inside.
    assert_eq!(
        scissor(rect(1., 1., 1., 1.), [100, 50]),
        Some([99, 49, 1, 1])
    );
}

#[test]
fn a_wrapping_read_past_an_edge_needs_the_whole_axis() {
    let past = rect(-0.01, 0.2, 0.5, 0.6);
    assert_eq!(past.sampled(false), rect(0., 0.2, 0.5, 0.6));
    assert_eq!(past.sampled(true), rect(0., 0.2, 1., 0.6));
}

fn params(mode: u32, set: impl FnOnce(&mut [[f32; 4]; 16])) -> Params {
    let mut params = Params::default();
    params.v[0][0] = mode as f32;
    set(&mut params.v);
    params
}

/// Every sample position `scene.wgsl` reads for a grid of output UVs in `output`.
fn assert_covers(params: &Params, output: Rect, samples: impl Fn([f64; 2]) -> Vec<[f64; 2]>) {
    let read = footprint(params, 0, output).expect("image is read");
    for i in 0..=20 {
        for j in 0..=20 {
            let uv = [
                output.x0 + (output.x1 - output.x0) * f64::from(i) / 20.,
                output.y0 + (output.y1 - output.y0) * f64::from(j) / 20.,
            ];
            for point in samples(uv) {
                assert!(inside(read, point), "{point:?} of {uv:?} outside {read:?}");
            }
        }
    }
}

#[test]
fn godrays_cast_footprint_covers_every_radial_and_directional_sample() {
    let output = rect(0.165, 0.1, 0.835, 0.9);
    for (center, length) in [([0.8, 1.2], 0.3), ([-0.5, 0.4], 0.9), ([0.5, 0.5], 1.4)] {
        let cast = params(2, |v| v[2] = [0., center[0], center[1], length]);
        assert_covers(&cast, output, |uv| {
            (0..30)
                .map(|k| {
                    let s = 1. - f64::from(k) / 29.;
                    let l = f64::from(length);
                    [
                        uv[0] + (f64::from(center[0]) - uv[0]) * l * s,
                        uv[1] + (f64::from(center[1]) - uv[1]) * l * s,
                    ]
                })
                .collect()
        });
    }
    let directional = params(2, |v| {
        v[2][3] = 0.7;
        v[11] = [0., 1., 0.3, -0.2];
    });
    assert_covers(&directional, output, |uv| {
        (0..50)
            .map(|k| {
                let s = 1. - f64::from(k) / 49.;
                [uv[0] + 0.3 * 0.7 * s, uv[1] - 0.2 * 0.7 * s]
            })
            .collect()
    });
}

#[test]
fn blur_and_ripple_footprints_cover_their_taps() {
    let output = rect(0.3, 0.3, 0.6, 0.6);
    for (kernel, taps) in [(0., 6.), (1., 3.), (2., 1.)] {
        let blur_x = params(3, |v| v[4] = [30., kernel, -0.01, 0.02]);
        assert_covers(&blur_x, output, |uv| {
            [-taps, taps]
                .map(|k: f64| [uv[0] + k * -0.01, uv[1]])
                .to_vec()
        });
        let blur_y = params(4, |v| v[4] = [30., kernel, -0.01, 0.02]);
        assert_covers(&blur_y, output, |uv| {
            [-taps, taps]
                .map(|k: f64| [uv[0], uv[1] + k * 0.02])
                .to_vec()
        });
    }
    let ripple = params(8, |v| v[2] = [1., 0.4, 2., 0.]);
    let shift = f64::from(0.4f32) * f64::from(0.4f32);
    assert_covers(&ripple, output, |uv| {
        [[-1., -1.], [1., 1.], [1., -1.]]
            .map(|n| [uv[0] + n[0] * shift, uv[1] + n[1] * shift])
            .to_vec()
    });
}

#[test]
fn unread_slots_need_nothing_and_unknown_modes_need_everything() {
    let output = rect(0.3, 0.3, 0.6, 0.6);
    // Tint and pulse bind the chain at slot 2 without reading it; the base
    // (mask) slot only when a mask is enabled.
    assert_eq!(footprint(&params(6, |_| {}), 2, output), None);
    assert_eq!(footprint(&params(6, |_| {}), 1, output), None);
    assert_eq!(footprint(&params(7, |_| {}), 1, output), None);
    assert_eq!(
        footprint(&params(6, |v| v[6][2] = 1.), 1, output),
        Some(Rect::UNIT)
    );
    // Godrays: the downsample mask only when present; combine reads its base.
    assert_eq!(footprint(&params(1, |_| {}), 1, output), None);
    assert_eq!(
        footprint(&params(1, |v| v[11][0] = 1.), 1, output),
        Some(output)
    );
    assert_eq!(footprint(&params(5, |_| {}), 1, output), Some(output));
    assert_eq!(footprint(&params(3, |_| {}), 1, output), None);
    // The lit reflection resample and anything unknown read everything.
    assert_eq!(footprint(&params(9, |_| {}), 0, output), Some(Rect::UNIT));
    assert_eq!(footprint(&params(42, |_| {}), 0, output), Some(Rect::UNIT));
}

#[test]
fn output_sizes_union_age_out_and_evict_the_least_recent() {
    let scene = [3440, 1440];
    let mut outputs = Outputs::default();
    assert_eq!(
        outputs.region(
            scene,
            crate::Placement::default(),
            wlr_content::CameraZoom::ONE,
            0
        ),
        None
    );
    outputs.touch([2880, 1800], 1);
    outputs.touch([1920, 1080], 1);
    // eDP ∪ 16:9: the wider 16:9 crop.
    assert_eq!(
        outputs.region(
            scene,
            crate::Placement::default(),
            wlr_content::CameraZoom::ONE,
            2
        ),
        Some(output_region(
            scene,
            [1920, 1080],
            crate::Placement::default(),
            wlr_content::CameraZoom::ONE
        ))
    );
    outputs.touch([2880, 1800], 300);
    assert_eq!(
        outputs.region(
            scene,
            crate::Placement::default(),
            wlr_content::CameraZoom::ONE,
            300
        ),
        Some(output_region(
            scene,
            [2880, 1800],
            crate::Placement::default(),
            wlr_content::CameraZoom::ONE
        )),
        "a size nobody composed for RETAIN productions stops widening"
    );
    let previous = outputs.replace(&[[100, 100]], 300);
    assert_eq!(previous.entries.len(), 1);
    for side in 0..MAX_OUTPUTS as u32 {
        outputs.touch([200 + side, 100], 301 + u64::from(side));
    }
    assert_eq!(outputs.entries.len(), MAX_OUTPUTS);
    assert!(!outputs.entries.iter().any(|entry| entry.0 == [100, 100]));
}
