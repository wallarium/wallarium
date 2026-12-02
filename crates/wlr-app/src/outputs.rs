//! `list-outputs`: desktop outputs from the platform, in control protocol form.

use std::time::Duration;

use wlr_control::protocol::{
    ErrorBody, ErrorCode, LogicalGeometry, OutputInfo, PhysicalSize, Transform,
};

/// Lists desktop outputs through a short-lived platform connection (no GPU),
/// bounded by `wait`.
///
/// # Errors
///
/// `no-display` without a reachable display, `deadline-exceeded`
/// after `wait`, `internal` for protocol or I/O failures.
pub(crate) fn list(wait: Duration) -> Result<Vec<OutputInfo>, ErrorBody> {
    match wlr_platform::enumerate_outputs(wait) {
        Ok(outputs) => Ok(outputs.into_iter().map(info).collect()),
        #[cfg(target_os = "linux")]
        Err(error @ wlr_platform::OutputsError::NoDisplay { .. }) => Err(ErrorBody::new(
            ErrorCode::NoDisplay,
            format!("{}: the window system is unavailable", chain(&error)),
        )),
        Err(error @ wlr_platform::OutputsError::Timeout(_)) => {
            Err(ErrorBody::new(ErrorCode::DeadlineExceeded, chain(&error)))
        }
        Err(error) => Err(ErrorBody::new(ErrorCode::Internal, chain(&error))),
    }
}

fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// Protocol form of one platform output description.
pub(crate) fn info(output: wlr_platform::OutputDescription) -> OutputInfo {
    OutputInfo {
        name: output.name,
        description: output.description,
        make: output.make,
        model: output.model,
        logical: output.logical.map(|logical| LogicalGeometry {
            x: logical.x,
            y: logical.y,
            width: logical.width,
            height: logical.height,
        }),
        physical: output.physical.map(|physical| PhysicalSize {
            width: physical.width,
            height: physical.height,
        }),
        scale: output.scale,
        refresh_mhz: output.refresh_mhz,
        transform: transform(output.transform),
    }
}

fn transform(transform: wlr_platform::OutputTransform) -> Transform {
    use wlr_platform::OutputTransform as Platform;
    match transform {
        Platform::Normal => Transform::Normal,
        Platform::Rotate90 => Transform::Rotate90,
        Platform::Rotate180 => Transform::Rotate180,
        Platform::Rotate270 => Transform::Rotate270,
        Platform::Flipped => Transform::Flipped,
        Platform::Flipped90 => Transform::Flipped90,
        Platform::Flipped180 => Transform::Flipped180,
        Platform::Flipped270 => Transform::Flipped270,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_output_maps_to_protocol_fields() {
        let platform = wlr_platform::OutputDescription {
            name: "DP-1".into(),
            description: Some("Dell U2720Q".into()),
            make: Some("Dell Inc.".into()),
            model: None,
            logical: Some(wlr_platform::LogicalGeometry {
                x: 2560,
                y: 0,
                width: 1440,
                height: 2560,
            }),
            physical: Some(wlr_platform::PhysicalSize {
                width: 3840,
                height: 2160,
            }),
            scale: 1.5,
            scale_source: wlr_platform::ScaleSource::Fractional,
            refresh_mhz: Some(59_997),
            transform: wlr_platform::OutputTransform::Rotate90,
        };
        let wire = serde_json::to_value(info(platform)).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"name":"DP-1","description":"Dell U2720Q","make":"Dell Inc.",
                "logical":{"x":2560,"y":0,"width":1440,"height":2560},
                "physical":{"width":3840,"height":2160},"scale":1.5,"refresh_mhz":59997,
                "transform":"90"})
        );
    }
}
