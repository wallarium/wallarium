use super::*;

const ALL_TRANSFORMS: [(wl_output::Transform, OutputTransform, bool); 8] = [
    (wl_output::Transform::Normal, OutputTransform::Normal, false),
    (wl_output::Transform::_90, OutputTransform::Rotate90, true),
    (
        wl_output::Transform::_180,
        OutputTransform::Rotate180,
        false,
    ),
    (wl_output::Transform::_270, OutputTransform::Rotate270, true),
    (
        wl_output::Transform::Flipped,
        OutputTransform::Flipped,
        false,
    ),
    (
        wl_output::Transform::Flipped90,
        OutputTransform::Flipped90,
        true,
    ),
    (
        wl_output::Transform::Flipped180,
        OutputTransform::Flipped180,
        false,
    ),
    (
        wl_output::Transform::Flipped270,
        OutputTransform::Flipped270,
        true,
    ),
];

/// A 4K output with xdg-output data at the given logical size.
fn raw(logical: (i32, i32)) -> RawOutput {
    RawOutput {
        name: Some("DP-1".into()),
        description: Some("Dell U2720Q".into()),
        make: Some("Dell Inc.".into()),
        model: Some("DELL U2720Q".into()),
        integer_scale: 2,
        current_mode: Some(RawMode {
            width: 3840,
            height: 2160,
            refresh_mhz: 59_997,
        }),
        logical_position: Some((0, 0)),
        logical_size: Some(logical),
        ..RawOutput::default()
    }
}

fn described(raw: RawOutput) -> OutputDescription {
    describe(raw).expect("test output has a name")
}

#[test]
fn full_output_maps_every_field() {
    let output = described(raw((2560, 1440)));
    assert_eq!(
        output,
        OutputDescription {
            name: "DP-1".into(),
            description: Some("Dell U2720Q".into()),
            make: Some("Dell Inc.".into()),
            model: Some("DELL U2720Q".into()),
            logical: Some(LogicalGeometry {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            }),
            physical: Some(PhysicalSize {
                width: 3840,
                height: 2160,
            }),
            scale: 1.5,
            scale_source: ScaleSource::Fractional,
            refresh_mhz: Some(59_997),
            transform: OutputTransform::Normal,
        }
    );
}

#[test]
fn fractional_scale_comes_from_mode_over_logical_width() {
    for (logical, expected) in [
        ((3072, 1728), 1.25),
        ((2560, 1440), 1.5),
        ((1920, 1080), 2.0),
        ((3840, 2160), 1.0),
    ] {
        let output = described(raw(logical));
        assert_eq!(output.scale, expected, "logical {logical:?}");
        assert_eq!(output.scale_source, ScaleSource::Fractional);
    }
}

#[test]
fn fractional_scale_absorbs_logical_size_rounding() {
    // 2560x1600 at 1.5 → the compositor rounds the logical width to 1707.
    let mut output = raw((1707, 1067));
    output.current_mode = Some(RawMode {
        width: 2560,
        height: 1600,
        refresh_mhz: 60_000,
    });
    assert_eq!(described(output).scale, 1.5);
}

#[test]
fn rotated_output_compares_mode_height_with_logical_width() {
    let mut output = raw((1440, 2560));
    output.transform = OutputTransform::Rotate90;
    let output = described(output);
    assert_eq!(output.scale, 1.5);
    assert_eq!(output.scale_source, ScaleSource::Fractional);
    // physical stays the advertised (untransformed) mode.
    assert_eq!(
        output.physical,
        Some(PhysicalSize {
            width: 3840,
            height: 2160,
        })
    );
}

#[test]
fn without_xdg_output_scale_is_integer_and_logical_absent() {
    let mut output = raw((0, 0));
    output.logical_position = None;
    output.logical_size = None;
    let output = described(output);
    assert_eq!(output.logical, None);
    assert_eq!(output.scale, 2.0);
    assert_eq!(output.scale_source, ScaleSource::Integer);
}

#[test]
fn zero_logical_size_falls_back_to_integer_scale() {
    let output = described(raw((0, 0)));
    assert_eq!(output.logical, None);
    assert_eq!(output.scale, 2.0);
    assert_eq!(output.scale_source, ScaleSource::Integer);
}

#[test]
fn missing_mode_falls_back_to_integer_scale() {
    let mut output = raw((2560, 1440));
    output.current_mode = None;
    let output = described(output);
    assert_eq!(output.physical, None);
    assert_eq!(output.refresh_mhz, None);
    assert_eq!(output.scale_source, ScaleSource::Integer);
}

#[test]
fn unreported_integer_scale_reads_as_one() {
    let output = described(RawOutput {
        name: Some("HDMI-A-1".into()),
        integer_scale: 0,
        ..RawOutput::default()
    });
    assert_eq!(output.scale, 1.0);
    assert_eq!(output.scale_source, ScaleSource::Integer);
}

#[test]
fn zero_refresh_is_absent() {
    let mut output = raw((2560, 1440));
    output.current_mode = Some(RawMode {
        width: 3840,
        height: 2160,
        refresh_mhz: 0,
    });
    assert_eq!(described(output).refresh_mhz, None);
}

#[test]
fn name_and_description_fall_back_to_xdg_output() {
    let output = described(RawOutput {
        xdg_name: Some("eDP-1".into()),
        xdg_description: Some("Built-in".into()),
        ..RawOutput::default()
    });
    assert_eq!(output.name, "eDP-1");
    assert_eq!(output.description.as_deref(), Some("Built-in"));
    assert_eq!(output.make, None);
    assert_eq!(output.model, None);
}

#[test]
fn nameless_output_is_skipped() {
    assert_eq!(describe(RawOutput::default()), None);
}

#[test]
fn all_eight_transforms_map_and_swap_axes_for_quarter_turns() {
    for (protocol, expected, swaps) in ALL_TRANSFORMS {
        let transform = OutputTransform::from_protocol(WEnum::Value(protocol));
        assert_eq!(transform, expected);
        assert_eq!(transform.swaps_axes(), swaps, "{expected:?}");

        let logical = if swaps { (1440, 2560) } else { (2560, 1440) };
        let mut output = raw(logical);
        output.transform = transform;
        let output = described(output);
        assert_eq!(output.transform, expected);
        assert_eq!(output.scale, 1.5, "{expected:?}");
    }
    assert_eq!(
        OutputTransform::from_protocol(WEnum::Unknown(99)),
        OutputTransform::Normal
    );
}

#[test]
fn x11_output_uses_the_crtc_rectangle_and_the_global_scale() {
    let output = crate::x11::RandrOutput {
        name: "DP-1".into(),
        geometry: crate::x11::CrtcGeometry {
            x: 3840,
            y: -120,
            width: 2160,
            height: 3840,
        },
        mode_size: Some((3840, 2160)),
        refresh_mhz: Some(59_997),
        transform: OutputTransform::Rotate90,
    };
    let described = describe_x11(output, 180);
    assert_eq!(described.name, "DP-1");
    assert_eq!(
        described.logical,
        Some(LogicalGeometry {
            x: 2560,
            y: -80,
            width: 1440,
            height: 2560
        })
    );
    // Physical is the untransformed mode, as on Wayland.
    assert_eq!(
        described.physical,
        Some(PhysicalSize {
            width: 3840,
            height: 2160
        })
    );
    assert_eq!(described.scale, 1.5);
    assert_eq!(described.scale_source, ScaleSource::Global);
    assert_eq!(described.refresh_mhz, Some(59_997));
    assert_eq!(described.transform, OutputTransform::Rotate90);
    assert_eq!(
        (described.make, described.model, described.description),
        (None, None, None)
    );
}

#[test]
fn no_display_error_names_the_window_system_without_its_types() {
    let error = OutputsError::NoDisplay {
        backend: "X11",
        source: Box::new(std::io::Error::other("refused")),
    };
    assert_eq!(error.to_string(), "no X11 display");
    assert_eq!(
        std::error::Error::source(&error).map(ToString::to_string),
        Some("refused".into())
    );
}

/// Manual check against the running compositor:
/// `cargo test -p wlr-platform live_enumerate -- --ignored --nocapture`.
#[test]
#[ignore = "needs a running Wayland compositor"]
fn live_enumerate_prints_outputs() {
    let started = Instant::now();
    let outputs = enumerate_outputs(Duration::from_secs(2)).expect("enumerate outputs");
    println!("{} outputs in {:?}", outputs.len(), started.elapsed());
    for output in &outputs {
        println!("{output:#?}");
    }
    assert!(!outputs.is_empty());
}
