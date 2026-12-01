use super::*;
use crate::visible_crop::output_region;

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
        cover([0., 0.5]).surface_to_content_uv(surface, scene, output),
        Some([0.125, 0.375])
    );
    assert_eq!(
        cover([1., 0.5]).surface_to_content_uv(surface, scene, output),
        Some([0.625, 0.375])
    );
    assert_eq!(
        contain().surface_to_content_uv(surface, scene, output),
        Some([0.25, 0.25])
    );
    assert_eq!(
        contain().surface_to_content_uv([0.25, 0.125], scene, output),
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
    let whole = output_region(SCENE, [144, 256], contain());
    assert_eq!(
        [whole.x0, whole.y0, whole.x1, whole.y1],
        [0., 0., 320., 200.]
    );
    let whole = output_region(SCENE, [420, 180], stretch());
    assert_eq!(
        [whole.x0, whole.y0, whole.x1, whole.y1],
        [0., 0., 320., 200.]
    );
    // Cover 9:16 at position 0 shows the left 112.5 scene units.
    let left = output_region(SCENE, [144, 256], cover([0., 0.5]));
    assert_eq!([left.x0, left.x1], [0., 112.5]);
    let right = output_region(SCENE, [144, 256], cover([1., 0.5]));
    assert_eq!([right.x0, right.x1], [207.5, 320.]);
    // Cover 21:9 at position Y 0 shows the top (scene Y up).
    let top = output_region(SCENE, [420, 180], cover([0.5, 0.]));
    assert!((top.y1 - 200.).abs() < 1e-9 && (top.y0 - (200. - 320. * 180. / 420.)).abs() < 1e-9);
    let bottom = output_region(SCENE, [420, 180], cover([0.5, 1.]));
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
