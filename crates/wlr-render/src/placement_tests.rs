use super::*;
use crate::visible_crop::output_region;
use wlr_content::CameraZoom;

const SCENE: [u32; 2] = [320, 200];

fn cover(position: [f64; 2]) -> Placement {
    Placement::new(Fit::Cover, position).expect("cover position")
}

fn contain() -> Placement {
    Placement::new(Fit::Contain, Placement::CENTER).expect("contain")
}

fn stretch() -> Placement {
    Placement::new(Fit::Stretch, Placement::CENTER).expect("stretch")
}

#[test]
fn fit_names_round_trip_and_unknown_is_rejected() {
    for fit in [Fit::Cover, Fit::Contain, Fit::Stretch] {
        assert_eq!(Fit::parse(fit.name()), Some(fit));
    }
    assert_eq!(Fit::parse("fill"), None);
    assert_eq!(Fit::parse("Cover"), None);
}

#[test]
fn position_is_bounded_and_belongs_to_cover() {
    for bad in [
        [-0.1, 0.5],
        [0.5, 1.5],
        [f64::NAN, 0.5],
        [0.5, f64::INFINITY],
    ] {
        assert!(Placement::new(Fit::Cover, bad).is_err(), "{bad:?}");
    }
    assert!(Placement::new(Fit::Cover, [0., 1.]).is_ok());
    assert!(Placement::new(Fit::Contain, [0., 0.5]).is_err());
    assert!(Placement::new(Fit::Stretch, [0.5, 1.]).is_err());
    assert_eq!(Placement::default(), cover(Placement::CENTER));
}

#[test]
fn centered_cover_is_the_former_cover_scale_with_zero_offset() {
    for output in [[160, 100], [420, 180], [144, 256], [97, 61]] {
        let transform = Placement::default().transform(SCENE, output);
        assert_eq!(transform.scale, crate::cover_scale(SCENE, output));
        assert_eq!(transform.offset.map(f32::to_bits), [0; 2]);
        assert!(transform.margins(output).is_empty(), "{output:?}");
    }
}

#[test]
fn any_placement_is_the_identity_on_a_scene_sized_target() {
    for placement in [cover([0., 1.]), cover([1., 0.3]), contain(), stretch()] {
        let transform = placement.transform(SCENE, SCENE);
        assert_eq!(transform.uniform(), [1., 1., 0., 0.], "{placement:?}");
    }
}

#[test]
fn cover_position_moves_the_crop_window_to_the_edges() {
    // 9:16 crops X: position 0 puts the scene's left edge on the output's.
    let narrow = [144, 256];
    let left = cover([0., 0.5]).transform(SCENE, narrow);
    assert!((f64::from(left.offset[0] - left.scale[0]) + 1.).abs() < 1e-6);
    let right = cover([1., 0.5]).transform(SCENE, narrow);
    assert!((f64::from(right.offset[0] + right.scale[0]) - 1.).abs() < 1e-6);
    // 21:9 crops Y: position 0 shows the top (clip Y up).
    let wide = [420, 180];
    let top = cover([0.5, 0.]).transform(SCENE, wide);
    assert!((f64::from(top.offset[1] + top.scale[1]) - 1.).abs() < 1e-6);
    let bottom = cover([0.5, 1.]).transform(SCENE, wide);
    assert!((f64::from(bottom.offset[1] - bottom.scale[1]) + 1.).abs() < 1e-6);
    for transform in [left, right, top, bottom] {
        assert!(transform.margins(narrow).is_empty() && transform.margins(wide).is_empty());
    }
}

#[test]
fn contain_leaves_symmetric_margins_and_stretch_none() {
    // 21:9: content 288x180 centered, 66 px bars left and right.
    let wide = [420, 180];
    let transform = contain().transform(SCENE, wide);
    assert_eq!(transform.content_pixels(wide), [66, 0, 354, 180]);
    assert_eq!(
        transform.margins(wide),
        vec![[0, 0, 66, 180], [354, 0, 66, 180]]
    );
    // 9:16: content 144x90, 83 px bars top and bottom.
    let narrow = [144, 256];
    let transform = contain().transform(SCENE, narrow);
    assert_eq!(transform.content_pixels(narrow), [0, 83, 144, 173]);
    assert_eq!(
        transform.margins(narrow),
        vec![[0, 0, 144, 83], [0, 173, 144, 83]]
    );
    // Same aspect (16:10): no margins.
    assert!(
        contain()
            .transform(SCENE, [160, 100])
            .margins([160, 100])
            .is_empty()
    );
    for output in [wide, narrow, [160, 100]] {
        let transform = stretch().transform(SCENE, output);
        assert_eq!(transform.uniform(), [1., 1., 0., 0.]);
        assert!(transform.margins(output).is_empty());
    }
}

/// Mouse under contain: a point in a margin is not on the scene; a point on
/// the scene maps to its scene coordinates.
#[test]
fn contain_pointer_in_a_margin_misses_and_on_the_scene_maps_exactly() {
    let wide = [420, 180];
    let transform = contain().transform(SCENE, wide);
    // Column 30 of 420 lies in the left bar, column 400 in the right one.
    assert_eq!(transform.surface_to_content([30. / 420., 0.5]), None);
    assert_eq!(transform.surface_to_content([400. / 420., 0.2]), None);
    // Pixel (66 + 72, 45) is a quarter across and down the 288x180 content.
    let inside = transform
        .surface_to_content([138. / 420., 45. / 180.])
        .expect("on the scene");
    assert!(
        (inside[0] - 0.25).abs() < 1e-6 && (inside[1] - 0.25).abs() < 1e-6,
        "{inside:?}"
    );
    // The content edges are on the scene.
    assert!(transform.surface_to_content([66. / 420., 0.]).is_some());
    assert!(transform.surface_to_content([354. / 420., 1.]).is_some());
    let narrow = [144, 256];
    let transform = contain().transform(SCENE, narrow);
    assert_eq!(transform.surface_to_content([0.5, 10. / 256.]), None);
    assert_eq!(transform.surface_to_content([0.5, 250. / 256.]), None);
    let inside = transform
        .surface_to_content([36. / 144., 128. / 256.])
        .expect("on the scene");
    assert!((inside[0] - 0.25).abs() < 1e-6 && (inside[1] - 0.5).abs() < 1e-6);
}

#[test]
fn cover_pointer_is_the_former_mapping_and_follows_the_position() {
    let output = [144, 256];
    let scale = crate::cover_scale(SCENE, output);
    for surface in [[0., 0.], [0.3, 0.7], [1., 1.], [0.5, 0.5]] {
        let former = crate::map_surface_uv(surface, scale)
            .expect("former mapping")
            .components();
        let placed = Placement::default()
            .transform(SCENE, output)
            .surface_to_content(surface)
            .expect("cover never misses");
        assert_eq!(placed.map(f64::to_bits), former.map(f64::to_bits));
    }
    // Position 0: the output's left edge is the scene's left edge.
    let left = cover([0., 0.5]).transform(SCENE, output);
    assert_eq!(left.surface_to_content([0., 0.5]), Some([0., 0.5]));
    let right = cover([1., 0.5]).transform(SCENE, output);
    assert_eq!(right.surface_to_content([1., 0.5]), Some([1., 0.5]));
}

#[test]
fn surface_to_content_uv_uses_the_crop_position_and_excludes_margins() {
    let scene = [200, 100];
    let output = [100, 100];
    let surface = [0.25, 0.375];
    assert_eq!(
        cover([0., 0.5]).surface_to_content_uv(surface, scene, output, CameraZoom::ONE),
        Some([0.125, 0.375])
    );
    assert_eq!(
        cover([1., 0.5]).surface_to_content_uv(surface, scene, output, CameraZoom::ONE),
        Some([0.625, 0.375])
    );
    assert_eq!(
        contain().surface_to_content_uv(surface, scene, output, CameraZoom::ONE),
        Some([0.25, 0.25])
    );
    assert_eq!(
        contain().surface_to_content_uv([0.25, 0.125], scene, output, CameraZoom::ONE),
        None
    );
}

#[test]
fn stretch_pointer_is_the_surface_point() {
    let transform = stretch().transform(SCENE, [144, 256]);
    assert_eq!(transform.surface_to_content([0.2, 0.9]), Some([0.2, 0.9]));
}

#[test]
fn visible_region_follows_the_placement() {
    let whole = output_region(SCENE, [144, 256], contain(), CameraZoom::ONE);
    assert_eq!(
        [whole.x0, whole.y0, whole.x1, whole.y1],
        [0., 0., 320., 200.]
    );
    let whole = output_region(SCENE, [420, 180], stretch(), CameraZoom::ONE);
    assert_eq!(
        [whole.x0, whole.y0, whole.x1, whole.y1],
        [0., 0., 320., 200.]
    );
    // Cover 9:16 at position 0 shows the left 112.5 scene units.
    let left = output_region(SCENE, [144, 256], cover([0., 0.5]), CameraZoom::ONE);
    assert_eq!([left.x0, left.x1], [0., 112.5]);
    let right = output_region(SCENE, [144, 256], cover([1., 0.5]), CameraZoom::ONE);
    assert_eq!([right.x0, right.x1], [207.5, 320.]);
    // Cover 21:9 at position Y 0 shows the top (scene Y up).
    let top = output_region(SCENE, [420, 180], cover([0.5, 0.]), CameraZoom::ONE);
    assert!((top.y1 - 200.).abs() < 1e-9 && (top.y0 - (200. - 320. * 180. / 420.)).abs() < 1e-9);
    let bottom = output_region(SCENE, [420, 180], cover([0.5, 1.]), CameraZoom::ONE);
    assert!(bottom.y0.abs() < 1e-9);
}

#[test]
fn video_window_keeps_cover_and_places_contain_and_stretch() {
    let frame = [320, 200];
    let (extent, shift) = Placement::default().frame_window(frame, [144, 256]);
    let ratio = (144. / 256.) / (320f32 / 200.);
    assert_eq!(extent, [ratio, 1.]);
    assert_eq!(shift, [0., 0.]);
    let (extent, _) = contain().frame_window(frame, [144, 256]);
    assert_eq!(extent, [1., 1. / ratio]);
    let (extent, _) = contain().frame_window(frame, [420, 180]);
    assert!(extent[0] > 1. && extent[1] == 1.);
    assert_eq!(
        stretch().frame_window(frame, [420, 180]),
        ([1., 1.], [0., 0.])
    );
    // Cover at position 0: UV window [0, ratio] on X.
    let (extent, shift) = cover([0., 0.5]).frame_window(frame, [144, 256]);
    assert!(((0.5 + shift[0] - extent[0] * 0.5) as f64).abs() < 1e-6);
    let (extent, shift) = cover([0.5, 1.]).frame_window(frame, [420, 180]);
    assert!(((0.5 + shift[1] + extent[1] * 0.5) as f64 - 1.).abs() < 1e-6);
}

fn zoom(value: f32) -> CameraZoom {
    CameraZoom::new(value).expect("zoom in 1..=16")
}

/// The camera zoom multiplies the window's scale and keeps its offset: the
/// scene centre (clip origin of the content) stays where the placement put it.
#[test]
fn zoom_scales_transform_about_scene_centre() {
    let wide = [420, 180];
    let centered = Placement::default().transform(SCENE, wide);
    let zoomed = Placement::default().scene(SCENE, wide, zoom(2.));
    let transform = zoomed.transform();
    assert_eq!(
        transform.scale,
        [centered.scale[0] * 2., centered.scale[1] * 2.]
    );
    assert_eq!(transform.offset.map(f32::to_bits), [0; 2]);
    assert!(zoomed.margins().is_empty());
    // Position 0 on a 9:16 output: the placement's offset is kept, so the
    // zoomed scene's centre sits where the unzoomed scene's centre sat and
    // its left edge leaves the output.
    let narrow = [144, 256];
    let left = cover([0., 0.5]).transform(SCENE, narrow);
    let zoomed = cover([0., 0.5]).scene(SCENE, narrow, zoom(2.));
    let transform = zoomed.transform();
    assert_eq!(transform.offset, left.offset);
    assert_eq!(transform.scale, [left.scale[0] * 2., left.scale[1] * 2.]);
    assert!(f64::from(transform.offset[0] - transform.scale[0]) < -1.);
    // Pointer at the output point that shows the scene centre stays on it.
    let centre_on_output = [0.5 + f64::from(left.uv_shift()[0]), 0.5];
    let mapped = zoomed
        .surface_to_content(centre_on_output)
        .expect("on the scene");
    assert!((mapped[0] - 0.5).abs() < 1e-6 && (mapped[1] - 0.5).abs() < 1e-6);
    // The pointer mapping inverts the drawn transform.
    for surface in [[0.1, 0.2], [0.9, 0.6]] {
        let scene = zoomed.surface_to_content(surface).expect("on the scene");
        let drawn = transform.surface_to_content(surface).expect("on the scene");
        assert!((scene[0] - drawn[0]).abs() < 1e-6 && (scene[1] - drawn[1]).abs() < 1e-6);
    }
}

/// The output shows the central `1 / zoom` window of the scene: the surface
/// corners map onto that window. Contain keeps its margins: they stay black
/// and a pointer there is not on the scene.
#[test]
fn zoom_maps_surface_to_inner_content_window() {
    let same = [160, 100];
    let at = |surface| Placement::default().surface_to_content_uv(surface, SCENE, same, zoom(2.));
    assert_eq!(at([0., 0.]), Some([0.25, 0.25]));
    assert_eq!(at([1., 1.]), Some([0.75, 0.75]));
    assert_eq!(at([0.5, 0.5]), Some([0.5, 0.5]));
    let quarter = at([0.25, 0.75]).expect("on the scene");
    assert!((quarter[0] - 0.375).abs() < 1e-9 && (quarter[1] - 0.625).abs() < 1e-9);
    // Contain 21:9 at zoom 2: the 66 px bars stay, column 30 is still a margin.
    let wide = [420, 180];
    let contained = contain().scene(SCENE, wide, zoom(2.));
    assert_eq!(contained.content_pixels(), [66, 0, 354, 180]);
    assert_eq!(
        contained.margins(),
        vec![[0, 0, 66, 180], [354, 0, 66, 180]]
    );
    assert_eq!(
        contain().surface_to_content_uv([30. / 420., 0.5], SCENE, wide, zoom(2.)),
        None
    );
    // The window's left edge is the camera window's left edge.
    let edge = contain()
        .surface_to_content_uv([66. / 420., 0.5], SCENE, wide, zoom(2.))
        .expect("on the scene");
    assert!((edge[0] - 0.25).abs() < 1e-6 && (edge[1] - 0.5).abs() < 1e-6);
}

/// Zoom one changes no bit of any transform, margin, pointer mapping or
/// visible region.
#[test]
fn zoom_one_is_bit_identical() {
    let placements = [
        Placement::default(),
        cover([0., 1.]),
        cover([1., 0.3]),
        contain(),
        stretch(),
    ];
    for placement in placements {
        for output in [[160, 100], [420, 180], [144, 256], [97, 61], SCENE] {
            let transform = placement.transform(SCENE, output);
            let scene = placement.scene(SCENE, output, CameraZoom::ONE);
            assert_eq!(
                scene.transform().uniform().map(f32::to_bits),
                transform.uniform().map(f32::to_bits),
                "{placement:?} {output:?}"
            );
            assert_eq!(scene.margins(), transform.margins(output));
            for surface in [[0., 0.], [0.3, 0.7], [1., 1.], [30. / 420., 0.5]] {
                assert_eq!(
                    placement
                        .surface_to_content_uv(surface, SCENE, output, CameraZoom::ONE)
                        .map(|uv| uv.map(f64::to_bits)),
                    transform
                        .surface_to_content(surface)
                        .map(|uv| uv.map(f64::to_bits)),
                    "{placement:?} {output:?} {surface:?}"
                );
            }
        }
    }
    let left = output_region(SCENE, [144, 256], cover([0., 0.5]), CameraZoom::ONE);
    assert_eq!(
        [left.x0, left.y0, left.x1, left.y1].map(f64::to_bits),
        [0., 0., 112.5, 200.].map(f64::to_bits)
    );
    // Contain and stretch show the whole scene, exactly, on any output.
    for scene in [SCENE, [1600, 900], [3440, 1440]] {
        for output in [[1366, 768], [420, 180], [144, 256], [97, 61], [2880, 1800]] {
            for placement in [contain(), stretch()] {
                let whole = output_region(scene, output, placement, CameraZoom::ONE);
                assert_eq!(
                    [whole.x0, whole.y0, whole.x1, whole.y1].map(f64::to_bits),
                    [0., 0., f64::from(scene[0]), f64::from(scene[1])].map(f64::to_bits),
                    "{placement:?} {scene:?} on {output:?}"
                );
            }
        }
    }
}

/// The visible region under zoom is the placement's window region contracted
/// toward the scene centre, in scene units (Y up); contain shows exactly the
/// camera window.
#[test]
fn zoom_narrows_the_visible_region_to_the_camera_window() {
    let whole = output_region(SCENE, [160, 100], Placement::default(), zoom(2.));
    assert_eq!(
        [whole.x0, whole.y0, whole.x1, whole.y1],
        [80., 50., 240., 150.]
    );
    for zoom in [zoom(4.), zoom(1.2)] {
        let contained = output_region(SCENE, [420, 180], contain(), zoom);
        let [hw, hh] = [160. / f64::from(zoom.get()), 100. / f64::from(zoom.get())];
        let expected = [160. - hw, 100. - hh, 160. + hw, 100. + hh];
        let actual = [contained.x0, contained.y0, contained.x1, contained.y1];
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(actual, expected)| (actual - expected).abs() < 1e-9),
            "{zoom:?}: {actual:?}"
        );
    }
    // Cover 9:16 at position 0: the left 112.5 units of the camera window are
    // the units 80..136.25 of the scene.
    let left = output_region(SCENE, [144, 256], cover([0., 0.5]), zoom(2.));
    assert_eq!([left.x0, left.x1], [80., 136.25]);
    assert_eq!([left.y0, left.y1], [50., 150.]);
}
