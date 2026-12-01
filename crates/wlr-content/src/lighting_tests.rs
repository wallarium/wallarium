use super::*;

fn light(kind: LightKind) -> SceneLight {
    SceneLight {
        object: 0,
        kind,
        color: [1.0, 0.5, 0.25],
        intensity: 2.0,
        radius: 100.0,
        exponent: 3.0,
        origin: [10.0, 20.0, 30.0],
        angle: 0.0,
        inner_cone: 60.0,
        outer_cone: 90.0,
        visible: true,
    }
}

fn lighting(lights: Vec<SceneLight>, counts: LightCounts) -> SceneLighting {
    SceneLighting {
        ambient: [0.3, 0.3, 0.3],
        skylight: [0.1, 0.2, 0.3],
        counts,
        lights,
    }
}

fn close(a: &[f32], b: &[f32]) {
    assert_eq!(a.len(), b.len(), "{a:?} vs {b:?}");
    for (x, y) in a.iter().zip(b) {
        assert!((x - y).abs() < 1e-4, "{a:?} vs {b:?}");
    }
}

#[test]
fn spot_packs_premultiplied_colour_radius_cone_cosines_and_facing() {
    let mut spot = light(LightKind::Spot);
    spot.angle = std::f32::consts::FRAC_PI_2;
    let scene = lighting(
        vec![spot],
        LightCounts {
            spot: 1,
            ..LightCounts::default()
        },
    );
    close(
        &scene.pack(LightField::SpotColor, 1),
        &[2.0, 1.0, 0.5, 100.0],
    );
    close(
        &scene.pack(LightField::SpotOrigin, 1),
        &[10.0, 20.0, 30.0, 0.5],
    );
    // Facing +X rotated by 90° is +Y; the outer cone cosine sits in w.
    close(
        &scene.pack(LightField::SpotDirection, 1),
        &[0.0, 1.0, 0.0, 0.0],
    );
    close(
        &scene.pack(LightField::SpotExponent, 1),
        &[3.0, 0.0, 0.0, 0.0],
    );
}

#[test]
fn hidden_lights_keep_their_slot_with_zero_colour_and_missing_slots_are_zero() {
    let mut hidden = light(LightKind::Point);
    hidden.visible = false;
    let scene = lighting(
        vec![hidden],
        LightCounts {
            point: 2,
            ..LightCounts::default()
        },
    );
    close(
        &scene.pack(LightField::PointColor, 2),
        &[0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 0.0],
    );
    close(
        &scene.pack(LightField::PointOrigin, 2),
        &[10.0, 20.0, 30.0, 3.0, 0.0, 0.0, 0.0, 0.0],
    );
}

#[test]
fn combo_count_limits_packed_lights_in_source_order_and_kinds_do_not_mix() {
    let mut first = light(LightKind::Point);
    first.origin = [1.0, 0.0, 0.0];
    let mut second = light(LightKind::Point);
    second.origin = [2.0, 0.0, 0.0];
    let scene = lighting(
        vec![light(LightKind::LegacyPoint), first, second],
        LightCounts {
            point: 1,
            ..LightCounts::default()
        },
    );
    close(
        &scene.pack(LightField::PointOrigin, 1),
        &[1.0, 0.0, 0.0, 3.0],
    );
    // The legacy light alone feeds the four-light arrays.
    let positions = scene.pack(LightField::LegacyPosition, 4);
    close(&positions[..3], &[10.0, 20.0, 30.0]);
    assert!(positions[3..].iter().all(|v| *v == 0.0));
}

#[test]
fn directional_points_from_the_surface_to_the_light() {
    let scene = lighting(
        vec![light(LightKind::Directional)],
        LightCounts {
            directional: 1,
            ..LightCounts::default()
        },
    );
    close(
        &scene.pack(LightField::DirectionalDirection, 1),
        &[-1.0, 0.0, 0.0, 0.0],
    );
    close(
        &scene.pack(LightField::DirectionalColor, 1),
        &[2.0, 1.0, 0.5, 0.0],
    );
}

#[test]
fn legacy_premultiplied_spreads_the_fourth_light_over_the_w_column() {
    let lights = (0..4)
        .map(|i| {
            let mut l = light(LightKind::LegacyPoint);
            l.color = [1.0, 1.0, 1.0];
            l.intensity = (i + 1) as f32;
            l.radius = 10.0;
            l
        })
        .collect();
    let scene = lighting(lights, LightCounts::default());
    // colour · intensity · radius²; light 3 (intensity 4) in w.
    close(
        &scene.pack(LightField::LegacyColorPremultiplied, 3),
        &[
            100.0, 100.0, 100.0, 400.0, 200.0, 200.0, 200.0, 400.0, 300.0, 300.0, 300.0, 400.0,
        ],
    );
    close(
        &scene.pack(LightField::LegacyColorRadius, 4)[12..],
        &[4.0, 4.0, 4.0, 10.0],
    );
}

#[test]
fn reserved_names_require_the_engine_type_and_combo_length() {
    let counts = LightCounts {
        spot: 1,
        ..LightCounts::default()
    };
    assert_eq!(
        LightField::from_uniform("g_LSpot_Color", ValueType::Vec4, 1, counts),
        Some(Ok(LightField::SpotColor))
    );
    assert!(matches!(
        LightField::from_uniform("g_LSpot_Color", ValueType::Vec4, 2, counts),
        Some(Err(_))
    ));
    assert!(matches!(
        LightField::from_uniform("g_LightAmbientColor", ValueType::Vec4, 1, counts),
        Some(Err(_))
    ));
    assert!(matches!(
        LightField::from_uniform("g_LPoint_Color", ValueType::Vec4, 0, counts),
        Some(Err(_))
    ));
    assert_eq!(
        LightField::from_uniform("g_Other", ValueType::Vec4, 1, counts),
        None
    );
}

#[test]
fn std140_pads_vec3_array_elements_to_sixteen_bytes() {
    let scene = lighting(vec![light(LightKind::LegacyPoint)], LightCounts::default());
    let uniform = LightUniform {
        field: LightField::LegacyPosition,
        len: 4,
    };
    let bytes = scene.std140(uniform);
    assert_eq!(bytes.len(), 64);
    let floats: Vec<f32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect();
    close(&floats[..4], &[10.0, 20.0, 30.0, 0.0]);
    let ambient = LightUniform {
        field: LightField::AmbientColor,
        len: 1,
    };
    assert_eq!(scene.std140(ambient).len(), 12);
}

fn apply(m: &[f32; 16], p: [f32; 3]) -> [f32; 4] {
    let mut out = [0.0; 4];
    for (row, value) in out.iter_mut().enumerate() {
        *value = m[row] * p[0] + m[4 + row] * p[1] + m[8 + row] * p[2] + m[12 + row];
    }
    out
}

#[test]
fn layer_model_places_local_pixels_on_the_quad_and_view_projection_undoes_it() {
    let frame = LayerFrame {
        origin: [100.0, 50.0, 0.0],
        size: [40.0, 20.0],
        scale: [2.0, 1.0, 1.0],
        angle: std::f32::consts::FRAC_PI_2,
        extent: [80, 40],
    };
    let m = frame.matrices();
    // Local (0,0) is the quad's corner: centre − Rz·S·(20,10) = (100+10, 50−40).
    close(&apply(&m.model, [0.0, 0.0, 0.0])[..3], &[110.0, 10.0, 0.0]);
    // Local extent corner is the opposite quad corner.
    close(&apply(&m.model, [80.0, 40.0, 0.0])[..3], &[90.0, 90.0, 0.0]);
    // model then view-projection equals the unlit local projection.
    for p in [[0.0, 0.0, 0.0], [80.0, 40.0, 0.0], [20.0, 30.0, 0.0]] {
        let world = apply(&m.model, p);
        let clip = apply(&m.view_projection, [world[0], world[1], world[2]]);
        close(
            &clip,
            &[2.0 * p[0] / 80.0 - 1.0, 2.0 * p[1] / 40.0 - 1.0, 0.0, 1.0],
        );
    }
    // The normal matrix keeps +Z and turns the tangent with the layer.
    close(&m.normal[6..], &[0.0, 0.0, 1.0]);
    close(&m.normal[..2], &[0.0, 0.5]);
}

#[test]
fn degenerate_layer_keeps_a_finite_local_projection() {
    let frame = LayerFrame {
        origin: [0.0; 3],
        size: [10.0, 10.0],
        scale: [0.0, 1.0, 1.0],
        angle: 0.0,
        extent: [10, 10],
    };
    let m = frame.matrices();
    assert!(m.view_projection.iter().all(|v| v.is_finite()));
    assert!(m.normal.iter().all(|v| v.is_finite()));
    close(&m.view_projection[..2], &[0.2, 0.0]);
}
