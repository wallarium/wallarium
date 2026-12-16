//! Bounded square-pixel geometry from rational SAR and canonical display rotations.
use crate::{
    VideoError,
    probe::{CONTENT_LIGHT_LEVEL, DISPLAY_MATRIX, MASTERING_DISPLAY, MAX_PIXELS, VideoAlphaMode},
};
use serde_json::Value;

/// Effective SAR selected by the existing geometry policy, not a raw metadata claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SampleAspect {
    Identity,
    Resampled,
}

pub(crate) struct Geometry {
    pub(crate) sample_aspect: SampleAspect,
    pub(crate) explicit_sample_aspect: bool,
    pub(crate) has_rotation: bool,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) suffix: String,
}
fn unsupported() -> VideoError {
    VideoError::Unsupported("video display transform or side data")
}
fn angle(value: &Value) -> Result<i32, VideoError> {
    let number = value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .ok_or_else(unsupported)?;
    if !number.is_finite() || number.abs() > 360.0 || (number - number.round()).abs() > 0.000001 {
        return Err(unsupported());
    }
    let angle = (number.round() as i32).rem_euclid(360);
    if angle % 90 != 0 {
        return Err(unsupported());
    }
    Ok(angle)
}
fn matrix(value: &Value) -> Result<i32, VideoError> {
    let text = value
        .as_str()
        .filter(|text| text.len() <= 512)
        .ok_or_else(unsupported)?;
    let mut entries = Vec::with_capacity(9);
    for (row, line) in text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
    {
        let (index, values) = line.split_once(':').ok_or_else(unsupported)?;
        if row >= 3 || index.trim() != format!("{row:08x}") {
            return Err(unsupported());
        }
        let values = values
            .split_whitespace()
            .map(str::parse::<i32>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| unsupported())?;
        if values.len() != 3 {
            return Err(unsupported());
        }
        entries.extend(values);
    }
    // libavutil/display.h: row-vector affine map; positive extracted rotation
    // is counterclockwise. Refuse translation, perspective, shear and reflection.
    if entries.len() != 9
        || entries[2] != 0
        || entries[5] != 0
        || entries[6] != 0
        || entries[7] != 0
        || entries[8] != 1_073_741_824
    {
        return Err(unsupported());
    }
    match [entries[0], entries[1], entries[3], entries[4]] {
        [65_536, 0, 0, 65_536] => Ok(0),
        [0, -65_536, 65_536, 0] => Ok(90),
        [-65_536, 0, 0, -65_536] => Ok(180),
        [0, 65_536, -65_536, 0] => Ok(270),
        _ => Err(unsupported()),
    }
}
// FFmpeg n9.0.2 libavfilter/framepool.c45-68: default video pool aligns
// width/height and allocates each plane separately, with one alignment tail.
// 64 is the pinned x86 allocator's maximum alignment; not an aggregate RSS cap.
fn alpha_plane_bytes(width: u64, height: u64) -> Result<u64, VideoError> {
    let aligned = |value: u64| value.checked_add(63).map(|v| v / 64 * 64);
    let bytes = aligned(width)
        .and_then(|w| aligned(height).and_then(|h| w.checked_mul(h)))
        .and_then(|pixels| pixels.checked_mul(2))
        .and_then(|size| size.checked_add(64))
        .ok_or(VideoError::Limit("alpha SAR plane allocation"))?;
    if bytes > 64 * 1024 * 1024 {
        return Err(VideoError::Limit("alpha SAR plane allocation"));
    }
    Ok(bytes)
}

pub(crate) fn geometry(
    stream: &Value,
    width: u64,
    height: u64,
    alpha: VideoAlphaMode,
) -> Result<Geometry, VideoError> {
    let sar = match stream.get("sample_aspect_ratio") {
        None | Some(Value::Null) => "unknown",
        Some(Value::String(value)) => value,
        _ => return Err(VideoError::Unsupported("invalid sample aspect ratio")),
    };
    let (numerator, denominator) = match sar {
        "unknown" | "0:1" => (1, 1),
        sar => {
            let (n, d) = sar
                .split_once(':')
                .ok_or(VideoError::Unsupported("invalid sample aspect ratio"))?;
            let n = n.parse::<u64>().ok().filter(|n| (1..=65_535).contains(n));
            let d = d.parse::<u64>().ok().filter(|d| (1..=65_535).contains(d));
            (
                n.ok_or(VideoError::Unsupported("invalid sample aspect ratio"))?,
                d.ok_or(VideoError::Unsupported("invalid sample aspect ratio"))?,
            )
        }
    };
    // Nearest square-pixel extent (half upwards), calculated before rotation.
    let square_width = width
        .checked_mul(numerator)
        .and_then(|n| n.checked_add(denominator / 2))
        .map(|n| n / denominator)
        .ok_or(VideoError::Limit("sample aspect ratio extent"))?;
    if square_width == 0
        || height == 0
        || square_width > 8192
        || height > 8192
        || square_width
            .checked_mul(height)
            .is_none_or(|n| n > MAX_PIXELS)
    {
        return Err(VideoError::Limit("display geometry extent"));
    }
    let mut rotation = None;
    if let Some(side) = stream
        .get("side_data_list")
        .filter(|value| !value.is_null())
    {
        let side = side.as_array().ok_or_else(unsupported)?;
        for item in side {
            match item["side_data_type"].as_str() {
                // Static HDR metadata does not transform the picture; the colour
                // resolution reads its peaks.
                Some(MASTERING_DISPLAY | CONTENT_LIGHT_LEVEL) => continue,
                Some(DISPLAY_MATRIX) if rotation.is_none() => {}
                _ => return Err(unsupported()),
            }
            let actual = matrix(&item["displaymatrix"])?;
            if let Some(reported) = item.get("rotation").filter(|value| !value.is_null())
                && angle(reported)? != actual
            {
                return Err(unsupported());
            }
            rotation = Some(actual);
        }
    }
    if let Some(tag) = stream["tags"]
        .get("rotate")
        .filter(|value| !value.is_null())
    {
        let tag = angle(tag)?;
        if rotation.is_some_and(|actual| actual != tag) {
            return Err(unsupported());
        }
        rotation = Some(tag);
    }
    let rotation = rotation.unwrap_or(0);
    let mut suffix = String::new();
    if numerator != denominator {
        if alpha == VideoAlphaMode::Straight {
            alpha_plane_bytes(width, height)?;
            alpha_plane_bytes(square_width, height)?;
        }
        match alpha {
            VideoAlphaMode::Opaque => suffix.push_str(&format!(
                ",scale=w={square_width}:h={height}:flags=bicubic,setsar=1"
            )),
            VideoAlphaMode::Straight => suffix.push_str(&format!(
                ",format=gbrap16le,premultiply=inplace=1:planes=7,scale=w={square_width}:h={height}:flags=bilinear+accurate_rnd+bitexact,format=gbrap16le,unpremultiply=inplace=1:planes=7,format=rgba,setsar=1"
            )),
        }
    }
    match rotation {
        90 => suffix.push_str(",transpose=cclock,setsar=1"),
        180 => suffix.push_str(",hflip,vflip,setsar=1"),
        270 => suffix.push_str(",transpose=clock,setsar=1"),
        _ => {}
    }
    let (width, height) = if matches!(rotation, 90 | 270) {
        (height, square_width)
    } else {
        (square_width, height)
    };
    Ok(Geometry {
        explicit_sample_aspect: !matches!(sar, "unknown" | "0:1"),
        has_rotation: rotation != 0,
        sample_aspect: if numerator == denominator {
            SampleAspect::Identity
        } else {
            SampleAspect::Resampled
        },
        width: width as u32,
        height: height as u32,
        suffix,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn opaque_geometry(stream: &Value, width: u64, height: u64) -> Result<Geometry, VideoError> {
        geometry(stream, width, height, VideoAlphaMode::Opaque)
    }
    #[test]
    fn alpha_sar_per_plane_alignment_is_checked_without_shrinking_pixel_cap() {
        assert_eq!(alpha_plane_bytes(8, 4).unwrap(), 8256);
        assert_eq!(alpha_plane_bytes(4096, 2048).unwrap(), 16_777_280);
        assert!(alpha_plane_bytes(u64::MAX, 4).is_err());
        assert!(alpha_plane_bytes(8192, 8192).is_err());
        // Source and target remain at the existing8M pixel ceiling, not a
        // fictitious64MiB aggregate allocation ceiling.
        let source = json!({"sample_aspect_ratio":"2:1"});
        assert_eq!(
            geometry(&source, 2048, 2048, VideoAlphaMode::Straight)
                .unwrap()
                .width,
            4096
        );
        let rounding = json!({"sample_aspect_ratio":"65534:65535"});
        assert!(geometry(&rounding, 4096, 2048, VideoAlphaMode::Straight).is_ok());
    }
    #[test]
    fn alpha_sar_high_precision_resampling_precedes_lossless_rotation() {
        let mut source = side(CCW, 90);
        source["sample_aspect_ratio"] = json!("3:2");
        let actual = geometry(&source, 8, 4, VideoAlphaMode::Straight).unwrap();
        assert_eq!((actual.width, actual.height), (4, 12));
        assert_eq!(
            actual.suffix,
            ",format=gbrap16le,premultiply=inplace=1:planes=7,scale=w=12:h=4:flags=bilinear+accurate_rnd+bitexact,format=gbrap16le,unpremultiply=inplace=1:planes=7,format=rgba,setsar=1,transpose=cclock,setsar=1"
        );
        let rounding = geometry(
            &json!({"sample_aspect_ratio":"100:101"}),
            8,
            4,
            VideoAlphaMode::Straight,
        )
        .unwrap();
        assert_eq!(rounding.width, 8);
        assert!(rounding.suffix.contains("premultiply=inplace=1:planes=7"));
        assert!(
            geometry(
                &json!({"sample_aspect_ratio":"2:2"}),
                8,
                4,
                VideoAlphaMode::Straight
            )
            .unwrap()
            .suffix
            .is_empty()
        );
    }

    fn side(text: &str, rotation: i32) -> Value {
        json!({"side_data_list":[{"side_data_type":"Display Matrix","displaymatrix":text,"rotation":rotation}]})
    }
    const CCW: &str = "\n00000000: 0 -65536 0\n00000001: 65536 0 0\n00000002: 0 0 1073741824\n";
    #[test]
    fn sar_is_applied_before_rotation_and_missing_sar_is_identity() {
        let fractional = opaque_geometry(&json!({"sample_aspect_ratio":"2:3"}), 8, 4).unwrap();
        assert_eq!((fractional.width, fractional.height), (5, 4));
        let plain = opaque_geometry(&json!({}), 8, 4).unwrap();
        assert_eq!((plain.width, plain.height), (8, 4));
        assert!(plain.suffix.is_empty());
        let mut source = side(CCW, 90);
        source["sample_aspect_ratio"] = json!("2:1");
        let actual = opaque_geometry(&source, 8, 4).unwrap();
        assert_eq!((actual.width, actual.height), (4, 16));
        assert!(actual.suffix.find("scale=").unwrap() < actual.suffix.find("transpose=").unwrap());
        assert!(actual.suffix.contains("cclock"));
    }
    #[test]
    fn noncanonical_and_contradictory_transforms_never_admit() {
        assert!(opaque_geometry(&json!({"sample_aspect_ratio":42}), 8, 4).is_err());
        assert!(opaque_geometry(&json!({"sample_aspect_ratio":{}}), 8, 4).is_err());
        let mut contradictory = side(CCW, 90);
        contradictory["tags"] = json!({"rotate":"270"});
        assert!(opaque_geometry(&contradictory, 8, 4).is_err());
        assert!(opaque_geometry(&side(CCW, 270), 8, 4).is_err());
        assert!(opaque_geometry(&side(&CCW.replace("65536 0 0", "65536 1 0"), 90), 8, 4).is_err());
        assert!(opaque_geometry(&json!({"sample_aspect_ratio":"999999999999:1"}), 8, 4).is_err());
        assert!(opaque_geometry(&json!({"sample_aspect_ratio":"2:1"}), 8192, 1024).is_err());
        assert!(
            opaque_geometry(
                &json!({"side_data_list":[{"side_data_type":"Spherical Mapping"}]}),
                8,
                4
            )
            .is_err()
        );
    }
    #[test]
    fn static_hdr_metadata_is_not_a_transform() {
        let mut source = json!({"side_data_list":[
            {"side_data_type":"Content light level metadata","max_content":1000},
            {"side_data_type":"Mastering display metadata","max_luminance":"4000/1"},
        ]});
        let plain = opaque_geometry(&source, 8, 4).unwrap();
        assert_eq!(
            (plain.width, plain.height, plain.has_rotation),
            (8, 4, false)
        );
        assert!(plain.suffix.is_empty());
        source["side_data_list"]
            .as_array_mut()
            .unwrap()
            .extend(side(CCW, 90)["side_data_list"].as_array().unwrap().clone());
        let rotated = opaque_geometry(&source, 8, 4).unwrap();
        assert_eq!((rotated.width, rotated.height), (4, 8));
        // A second display matrix stays contradictory metadata.
        source["side_data_list"]
            .as_array_mut()
            .unwrap()
            .extend(side(CCW, 90)["side_data_list"].as_array().unwrap().clone());
        assert!(opaque_geometry(&source, 8, 4).is_err());
    }
}
