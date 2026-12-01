use crate::{ScriptError, Vec3};

/// HSV in turns with cyclic hue, finite saturation/value in [0, 1].
/// No upstream degree conversion or implicit clamping is applied.
pub fn hsv_to_rgb(hsv: Vec3) -> Result<Vec3, ScriptError> {
    let [h, s, v] = hsv.components();
    if !(0.0..=1.0).contains(&s) || !(0.0..=1.0).contains(&v) {
        return Err(ScriptError::InvalidResult);
    }
    let sector = h.rem_euclid(1.0) * 6.0;
    let chroma = v * s;
    let cross = chroma * (1.0 - (sector % 2.0 - 1.0).abs());
    let offset = v - chroma;
    let rgb = if sector < 1.0 {
        [chroma, cross, 0.0]
    } else if sector < 2.0 {
        [cross, chroma, 0.0]
    } else if sector < 3.0 {
        [0.0, chroma, cross]
    } else if sector < 4.0 {
        [0.0, cross, chroma]
    } else if sector < 5.0 {
        [cross, 0.0, chroma]
    } else {
        [chroma, 0.0, cross]
    };
    Vec3::new(rgb[0] + offset, rgb[1] + offset, rgb[2] + offset)
}
