//! Static authored text compiled into an ordinary ordered scene image.

use std::borrow::Cow;
use std::sync::Arc;

use serde_json::Value;

use super::{boolean, color_blend_mode, number, resolved, vector};
use crate::{
    BlendMode, ContentError, SceneImage, TextHorizontalAlign, TextLayout, TextVerticalAlign,
    assets::Assets, invalid, quantize_text_padding, rasterize_text, rasterize_text_layout,
    rasterize_text_padded, unsupported,
};

/// Pixels per inch at which authored points are converted (decision `text/pointsize-px-law`).
const POINTSIZE_DPI: f32 = 300.0;

/// Converts authored scene points at 300 DPI to pixels per em (decision `text/pointsize-px-law`).
///
/// # Errors
/// Returns an invalid scene error if the point size is nonpositive or nonfinite.
fn pointsize_to_px_per_em(pointsize: f32, asset: &str) -> Result<f32, ContentError> {
    if !pointsize.is_finite() || pointsize <= 0.0 {
        return Err(invalid(asset, "text pointsize must be finite positive"));
    }
    // Multiply first: `pointsize * 300 / 72` rounds once, so 24 points is exactly 100 px.
    Ok(pointsize * POINTSIZE_DPI / 72.0)
}

/// Loads static text; visibility and object ordering belong to the dispatcher.
#[cfg(test)]
pub(super) fn load(
    assets: &Assets,
    object: &Value,
    props: &Value,
    scene_asset: &str,
    scene_size: [u32; 2],
    budget: &mut usize,
) -> Result<SceneImage, ContentError> {
    load_configured(
        assets,
        object,
        props,
        scene_asset,
        scene_size,
        budget,
        None,
        None,
        &super::system_font::SystemFonts::with_roots(Vec::new()),
    )
    .map(|loaded| loaded.image)
}

/// The string a text object shows when no script supplies one (decision `text/non-string-value-no-crash`).
///
/// A string is shown as is and a number as its JSON text. Anything else (a
/// binding to a label property, whose `value` is a placeholder `false`, a
/// boolean, `null`, an array or an object) is an authoring defect: one content
/// warning, then the scene's own string `value`, or empty text without one.
/// One bad text never fails the whole scene.
fn authored_text<'a>(
    authored: Option<&'a Value>,
    resolved: Option<&'a Value>,
    scene_asset: &str,
) -> Cow<'a, str> {
    match resolved {
        Some(Value::String(text)) => return text.as_str().into(),
        Some(Value::Number(number)) => return number.to_string().into(),
        _ => {}
    }
    let binding = authored
        .and_then(|text| text.get("user"))
        .and_then(Value::as_str)
        .map_or_else(String::new, |key| format!(" of user property {key:?}"));
    let kind = match resolved {
        None | Some(Value::Null) => "no value",
        Some(Value::Bool(_)) => "a boolean",
        Some(Value::Array(_)) => "an array",
        Some(_) => "an object",
    };
    let fallback = authored
        .and_then(|text| text.get("value"))
        .and_then(Value::as_str);
    crate::warning::warn(
        scene_asset,
        format!(
            "text value{binding} is {kind}, not a string; drawing {}",
            if fallback.is_some_and(|text| !text.is_empty()) {
                "the scene text"
            } else {
                "empty text"
            }
        ),
    );
    fallback.unwrap_or_default().into()
}

/// Whether the effects of a text layer start from the scene behind it.
pub(super) fn copies_background(
    object: &Value,
    props: &Value,
    asset: &str,
    group_member: bool,
) -> Result<bool, ContentError> {
    let copies = boolean(object.get("copybackground"), false, props, asset)?;
    if copies && group_member {
        crate::warning::warn(
            asset,
            "copybackground of a text layer inside a composition group is ignored",
        );
    }
    Ok(copies && !group_member)
}

/// A text image and the inputs and offset used to rasterize it.
#[derive(Debug)]
pub(super) struct LoadedText<'text> {
    pub(super) image: SceneImage,
    pub(super) string: Cow<'text, str>,
    pub(super) pointsize: f32,
    pub(super) local: [f32; 2],
}

#[allow(clippy::too_many_arguments)]
pub(super) fn load_configured<'text>(
    assets: &Assets,
    object: &'text Value,
    props: &'text Value,
    scene_asset: &str,
    scene_size: [u32; 2],
    budget: &mut usize,
    text_value: Option<&'text str>,
    font_aliases: Option<&crate::SceneFontAliases>,
    system_fonts: &super::system_font::SystemFonts,
) -> Result<LoadedText<'text>, ContentError> {
    let layout = layout(object, props, scene_asset)?;
    let perspective = boolean(object.get("perspective"), false, props, scene_asset)?;
    let block_align = boolean(object.get("blockalign"), false, props, scene_asset)?;
    if object.get("script").is_some_and(|script| !script.is_null()) {
        return Err(unsupported(scene_asset, "text object script"));
    }
    // Effects are attached by the scene loader through the image effect chain.
    // Effect-free transparent glyphs composite directly over the preceding
    // scene, where copybackground changes nothing (see `copies_background`).
    if font_aliases.is_some() && boolean(object.get("opaquebackground"), false, props, scene_asset)?
    {
        return Err(unsupported(scene_asset, "opaque text background"));
    }
    let color_blend_mode = color_blend_mode(object, props, scene_asset)?;
    if font_aliases.is_some() {
        boolean(object.get("copybackground"), false, props, scene_asset)?;
    }
    let text = if let Some(value) = text_value {
        Cow::Borrowed(value)
    } else {
        let text = resolved(object.get("text"), props, scene_asset)?;
        if text
            .and_then(|value| value.get("script"))
            .is_some_and(|script| !script.is_null())
        {
            return Err(unsupported(scene_asset, "effective text script"));
        }
        authored_text(object.get("text"), text, scene_asset)
    };
    let multiline = text.contains([
        '\n', '\r', '\u{000b}', '\u{000c}', '\u{0085}', '\u{2028}', '\u{2029}',
    ]);
    // Block alignment only differs from per-line alignment when there are
    // several lines; its multi-line semantics are not established.
    if block_align && multiline {
        return Err(unsupported(scene_asset, "multi-line text blockalign"));
    }
    let font = object
        .get("font")
        .and_then(Value::as_str)
        .ok_or_else(|| unsupported(scene_asset, "text requires an explicit rooted font asset"))?;
    let pointsize = number(object.get("pointsize"), 32.0, props, scene_asset)?;
    let size_px = pointsize_to_px_per_em(pointsize, scene_asset)?;
    let mut origin = vector(
        object.get("origin"),
        [scene_size[0] as f32 / 2.0, scene_size[1] as f32 / 2.0, 0.0],
        props,
        scene_asset,
    )?;
    let scale = vector(object.get("scale"), [1.0; 3], props, scene_asset)?;
    let angles = vector(object.get("angles"), [0.0; 3], props, scene_asset)?;
    if angles[0] != 0.0 || angles[1] != 0.0 {
        return Err(unsupported(scene_asset, "3D text rotation"));
    }
    // Flat text projects identically through both cameras at z = 0.
    // Keep the camera choice so the renderer applies shake only to orthographic text.
    if perspective && origin[2] != 0.0 {
        return Err(unsupported(scene_asset, "perspective text with depth"));
    }
    let color = vector(object.get("color"), [1.0; 3], props, scene_asset)?;
    let alpha = number(object.get("alpha"), 1.0, props, scene_asset)?;
    if !alpha.is_finite() || alpha < 0.0 {
        return Err(invalid(
            scene_asset,
            "text alpha must be finite nonnegative",
        ));
    }
    let alpha = alpha.min(1.0);
    if color.iter().any(|value| !(0.0..=1.0).contains(value)) {
        return Err(invalid(scene_asset, "text color outside normalized range"));
    }
    let mut limits = assets.limits;
    limits.decoded_bytes = limits.decoded_bytes.min(
        limits
            .scene_decoded_bytes
            .checked_sub(*budget)
            .ok_or_else(|| invalid(scene_asset, "scene decoded image budget already exceeded"))?,
    );
    // A `systemfont_` name never reads the project namespace: an explicit
    // operator alias wins, otherwise a host substitute is looked up.
    let font_bytes = if font.starts_with("systemfont_") {
        match font_aliases.and_then(|aliases| aliases.get(font)) {
            Some(font_file) => Arc::new(super::system_font::read_font_file(font_file)?),
            None => Arc::new(system_fonts.resolve(font, scene_asset)?),
        }
    } else {
        assets
            .read_with_origin_bounded(font, crate::text::FONT_BYTES)?
            .0
    };
    // Default text retains the existing cropped ink center. Explicit paragraph
    // controls use the metric block anchor; serialized `size` is not wrap width.
    let paragraph = layout.max_width.is_some()
        || layout.max_rows.is_some()
        || layout.horizontal != TextHorizontalAlign::Center
        || layout.vertical != TextVerticalAlign::Center
        || multiline;
    let (image, local_offset) = if paragraph {
        let raster = rasterize_text_layout(&text, &font_bytes, size_px, layout, limits)?;
        // Paragraph coordinates are x-right/y-down; scene coordinates are y-up.
        (
            raster.image,
            [raster.center_offset[0], -raster.center_offset[1]],
        )
    } else {
        let padding = quantize_text_padding(layout.padding)?;
        let raster = if padding == 0 {
            rasterize_text(&text, &font_bytes, size_px, limits)?
        } else {
            rasterize_text_padded(&text, &font_bytes, size_px, padding, limits)?
        };
        let offset_x =
            raster.ink_origin[0] as f32 + raster.image.width as f32 * 0.5 - raster.advance[0] * 0.5;
        (raster.image, [offset_x, 0.0])
    };
    let charged = budget
        .checked_add(image.rgba.len())
        .filter(|charged| *charged <= limits.scene_decoded_bytes)
        .ok_or_else(|| invalid(scene_asset, "scene text image budget exceeded"))?;
    let (sin, cos) = angles[2].sin_cos();
    if paragraph {
        let offset = [local_offset[0] * scale[0], local_offset[1] * scale[1]];
        origin[0] += cos * offset[0] - sin * offset[1];
        origin[1] += sin * offset[0] + cos * offset[1];
    } else {
        // Keep the legacy floating-point evaluation order as well as its anchor.
        origin[0] += cos * local_offset[0] * scale[0];
        origin[1] += sin * local_offset[0] * scale[0];
    }
    if origin
        .iter()
        .any(|value| !value.is_finite() || value.abs() > 1.0e8)
    {
        return Err(invalid(
            scene_asset,
            "resolved text center outside finite scene range",
        ));
    }
    *budget = charged;
    let image = SceneImage {
        initially_visible: true,
        size: [image.width as f32, image.height as f32],
        source: crate::ImageSource::Texture(image),
        origin,
        // The loader sets what the camera reads.
        pivot: [0.; 2],
        parallax_depth: [0.; 2],
        perspective,
        scale,
        angles,
        color: [color[0], color[1], color[2], alpha],
        blend_mode: BlendMode::Translucent,
        color_blend_mode,
        effects: Vec::new(),
        puppet: None,
        mesh: None,
    };
    Ok(LoadedText {
        image,
        string: text,
        pointsize,
        local: local_offset,
    })
}

/// Only explicit enable flags activate maxima. Serialized `size` remains unused
/// metadata. `spacing` is read as additive (letter, line) pixel spacing: zero is
/// the identity and accepted, any other value is refused (decision `text/spacing-letter-line-pair`).
fn layout(object: &Value, props: &Value, asset: &str) -> Result<TextLayout, ContentError> {
    if resolved(object.get("spacing"), props, asset)?.is_some_and(|value| !value.is_null())
        && vector(object.get("spacing"), [0.0; 2], props, asset)? != [0.0; 2]
    {
        return Err(unsupported(asset, "nonzero text letter/line spacing"));
    }
    if let Some(value) = resolved(object.get("alignment"), props, asset)?
        && !value.is_null()
        && value.as_str() != Some("center")
    {
        return Err(unsupported(
            asset,
            "text legacy alignment other than center",
        ));
    }
    let horizontal = match resolved(object.get("horizontalalign"), props, asset)? {
        None | Some(Value::Null) => TextHorizontalAlign::Center,
        Some(value) => match value.as_str() {
            Some("left") => TextHorizontalAlign::Left,
            Some("center") => TextHorizontalAlign::Center,
            Some("right") => TextHorizontalAlign::Right,
            _ => return Err(unsupported(asset, "text horizontal alignment")),
        },
    };
    let vertical = match resolved(object.get("verticalalign"), props, asset)? {
        None | Some(Value::Null) => TextVerticalAlign::Center,
        Some(value) => match value.as_str() {
            Some("top") => TextVerticalAlign::Top,
            Some("center") => TextVerticalAlign::Center,
            Some("bottom") => TextVerticalAlign::Bottom,
            _ => return Err(unsupported(asset, "text vertical alignment")),
        },
    };
    let max_width = if boolean(object.get("limitwidth"), false, props, asset)? {
        let width = number(object.get("maxwidth"), 0.0, props, asset)?;
        if !(0.0 < width && width <= 65536.0) {
            return Err(invalid(asset, "text maxwidth must be finite in (0,65536]"));
        }
        Some(width)
    } else {
        None
    };
    let max_rows = if boolean(object.get("limitrows"), false, props, asset)? {
        let rows = resolved(object.get("maxrows"), props, asset)?;
        if rows
            .and_then(|value| value.get("script"))
            .is_some_and(|script| !script.is_null())
        {
            return Err(unsupported(asset, "text maxrows script"));
        }
        let value = rows
            .and_then(Value::as_f64)
            .filter(|rows| rows.is_finite() && (1.0..=4096.0).contains(rows) && rows.fract() == 0.0)
            .ok_or_else(|| invalid(asset, "text maxrows must be an integer in 1..4096"))?;
        Some(value as usize)
    } else {
        None
    };
    let padding = padding(object, props, asset)?;
    quantize_text_padding(padding)?;
    Ok(TextLayout {
        max_width,
        max_rows,
        padding,
        horizontal,
        vertical,
    })
}

// Effect output can extend beyond the raster bounds
// (decision `scenescript/live-text-canvas-grows`).
const CANVAS_MARGIN_X_EM: f32 = 1.0;
const CANVAS_MARGIN_Y_EM: f32 = 1.0;
/// Largest canvas side; the authored effect profile allows 8192.
pub(crate) const CANVAS_MAX_SIDE: u32 = 4096;

/// Whether a text object authors an effect chain (non-empty `effects`).
pub(super) fn has_effects(object: &Value) -> bool {
    object
        .get("effects")
        .is_some_and(|effects| !effects.as_array().is_some_and(Vec::is_empty))
}

/// How an effect chain samples a glyph raster.
pub(super) const CHAIN_SAMPLING: crate::TextureSampling = crate::TextureSampling {
    address: crate::TextureAddress::ClampToEdge,
    mag: crate::TextureFilter::Linear,
    min: crate::TextureFilter::Linear,
    mip: crate::TextureFilter::Linear,
};

/// The glyph raster as the source of an effect chain: one level whose logical
/// extent is the raster itself.
pub(crate) fn chain_source(raster: crate::DecodedImage) -> crate::ImageSource {
    let extent = [raster.width, raster.height];
    crate::ImageSource::TextureWithInfo {
        image: raster.into(),
        copy: crate::SourceCopy {
            info: crate::TextureInfo {
                storage: extent,
                logical: extent,
                flags: super::TEX_FLAG_CLAMP_UVS,
                sampling: CHAIN_SAMPLING,
                mip_extents: vec![extent],
            },
            texels: crate::TexelLayout::Rgba8,
        },
    }
}

/// Pads the first raster symmetrically around its existing quad centre and
/// returns the margin to reserve on growth (decision `scenescript/live-text-canvas-grows`).
pub(super) fn live_canvas(
    image: &mut SceneImage,
    object: &Value,
    props: &Value,
    asset: &str,
    limits: crate::Limits,
    budget: &mut usize,
) -> Result<[u32; 2], ContentError> {
    let crate::ImageSource::Texture(raster) = &image.source else {
        return Err(invalid(asset, "text raster source"));
    };
    if raster.width > CANVAS_MAX_SIDE || raster.height > CANVAS_MAX_SIDE {
        return Err(invalid(asset, "live text canvas exceeds 4096 pixels"));
    }
    let pointsize = number(object.get("pointsize"), 32.0, props, asset)?;
    let em_px = pointsize_to_px_per_em(pointsize, asset)?;
    let margin = |side: u32, em: f32| {
        let room = CANVAS_MAX_SIDE.saturating_sub(side) / 2;
        // Saturating float cast, then bounded by `room`.
        ((em_px * em).ceil() as u32).min(room)
    };
    let left = margin(raster.width, CANVAS_MARGIN_X_EM);
    let top = margin(raster.height, CANVAS_MARGIN_Y_EM);
    let extent = [raster.width + 2 * left, raster.height + 2 * top];
    let charged = budget
        .checked_sub(raster.rgba.len())
        .and_then(|rest| rest.checked_add(extent[0] as usize * extent[1] as usize * 4))
        .filter(|charged| *charged <= limits.scene_decoded_bytes)
        .ok_or_else(|| invalid(asset, "scene text image budget exceeded"))?;
    let canvas = place_in_canvas(raster, extent, [i64::from(left), i64::from(top)])
        .ok_or_else(|| invalid(asset, "text raster outside its canvas"))?;
    *budget = charged;
    image.size = [extent[0] as f32, extent[1] as f32];
    image.source = crate::ImageSource::Texture(canvas);
    Ok([left, top])
}

/// Copies a raster into a transparent canvas with its top-left pixel at
/// `offset`; `None` when it does not fit entirely.
pub(crate) fn place_in_canvas(
    raster: &crate::DecodedImage,
    extent: [u32; 2],
    offset: [i64; 2],
) -> Option<crate::DecodedImage> {
    let fits =
        |at: i64, size: u32, canvas: u32| at >= 0 && at + i64::from(size) <= i64::from(canvas);
    if !fits(offset[0], raster.width, extent[0]) || !fits(offset[1], raster.height, extent[1]) {
        return None;
    }
    let row = raster.width as usize * 4;
    if raster.rgba.len() != row * raster.height as usize {
        return None;
    }
    let stride = extent[0] as usize * 4;
    let mut rgba = vec![0; stride * extent[1] as usize];
    // Both offsets were checked nonnegative and inside the canvas.
    let [x, y] = offset.map(|v| v as usize);
    if row > 0 {
        for (index, line) in raster.rgba.chunks_exact(row).enumerate() {
            let start = (y + index) * stride + x * 4;
            rgba[start..start + row].copy_from_slice(line);
        }
    }
    Some(crate::DecodedImage {
        width: extent[0],
        height: extent[1],
        rgba,
    })
}

/// Effect border: a scalar (older scenes) or an `"x y"` pair (newer scenes,
/// decision `text/padding-number-or-pair`). Only an isotropic pair has an established meaning here.
fn padding(object: &Value, props: &Value, asset: &str) -> Result<f32, ContentError> {
    let pair = match resolved(object.get("padding"), props, asset)? {
        None => return Ok(0.0),
        Some(value) if value.is_number() || value.get("script").is_some() => {
            return number(object.get("padding"), 0.0, props, asset);
        }
        Some(_) => vector(object.get("padding"), [0.0; 2], props, asset)?,
    };
    if pair[0] != pair[1] {
        return Err(unsupported(asset, "anisotropic text padding"));
    }
    Ok(pair[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    const FONT: &[u8] = include_bytes!("../../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf");
    const EM_PX_AT_32_POINTS: f32 = 32.0 * POINTSIZE_DPI / 72.0;
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "wlr-text-scene-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("font.ttf"), FONT).unwrap();
            std::fs::write(root.join("project.json"), r#"{"type":"scene","file":"scene.json","general":{"properties":{"caption":{"value":"AБ"},"size":{"value":32}}}}"#.as_bytes()).unwrap();
            Self(root)
        }
        fn assets(&self) -> Assets {
            Assets::open(&self.0, None, crate::Limits::default()).unwrap()
        }
        fn scene(&self, objects: Value) {
            std::fs::write(
                self.0.join("scene.json"),
                serde_json::to_vec(&json!({
                    "general":{"orthogonalprojection":{"width":320,"height":180}},"objects":objects
                }))
                .unwrap(),
            )
            .unwrap();
        }
        fn image_assets(&self) {
            for directory in ["models", "materials", "shaders", "particles"] {
                std::fs::create_dir(self.0.join(directory)).unwrap();
            }
            std::fs::write(
                self.0.join("models/image.json"),
                br#"{"material":"materials/image.json"}"#,
            )
            .unwrap();
            std::fs::write(self.0.join("materials/image.json"), br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["image"]}]}"#).unwrap();
            for (name, bytes) in [
                (
                    "genericimage2.vert",
                    &include_bytes!("../shader/reference/genericimage2.vert")[..],
                ),
                (
                    "genericimage2.frag",
                    &include_bytes!("../shader/reference/genericimage2.frag")[..],
                ),
                (
                    "genericparticle.vert",
                    &include_bytes!("../shader/reference/genericparticle.vert")[..],
                ),
                (
                    "genericparticle.frag",
                    &include_bytes!("../shader/reference/genericparticle.frag")[..],
                ),
            ] {
                std::fs::write(self.0.join("shaders").join(name), bytes).unwrap();
            }
            let mut texture = b"TEXV0005\0TEXI0001\0".to_vec();
            for number in [0u32, 2, 2, 2, 2, 2, 0] {
                texture.extend_from_slice(&number.to_le_bytes());
            }
            texture.extend_from_slice(b"TEXB0001\0");
            for number in [1u32, 1, 2, 2, 16] {
                texture.extend_from_slice(&number.to_le_bytes());
            }
            texture.extend_from_slice(&[11, 22, 33, 255].repeat(4));
            std::fs::write(self.0.join("materials/image.tex"), texture).unwrap();
            std::fs::write(self.0.join("particles/test.json"), br#"{"flags":4,"maxcount":1,"material":"materials/particle.json","emitter":[{"name":"sphererandom"}],"renderer":[{"name":"sprite"}],"initializer":[],"operator":[]}"#).unwrap();
            std::fs::write(self.0.join("materials/particle.json"), br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["image"]}]}"#).unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn pointsize_converts_to_pixels_per_em_and_rejects_invalid_values() {
        for (pointsize, expected) in [(32.0, EM_PX_AT_32_POINTS), (24.0, 100.0), (9.0, 37.5)] {
            let actual = pointsize_to_px_per_em(pointsize, "scene.json").unwrap();
            assert!(
                (actual - expected).abs() < 1e-3,
                "{pointsize} points: expected {expected} px per em, got {actual}"
            );
        }
        for pointsize in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let error = pointsize_to_px_per_em(pointsize, "scene.json").unwrap_err();
            assert!(
                matches!(error, ContentError::Invalid { ref asset, ref reason }
                    if asset == "scene.json" && reason == "text pointsize must be finite positive"),
                "{pointsize} points: {error}"
            );
        }
    }

    #[test]
    fn scene_text_at_24_points_matches_a_100_pixel_em_raster() {
        let fixture = Fixture::new();
        let assets = fixture.assets();
        let text = "AБ";
        let object = json!({"text":text,"font":"font.ttf","pointsize":24});
        let actual = load(
            &assets,
            &object,
            &json!({}),
            "scene.json",
            [320, 180],
            &mut 0,
        )
        .unwrap();
        let expected = rasterize_text(text, FONT, 100.0, assets.limits).unwrap();
        assert_eq!(
            actual.size,
            [expected.image.width as f32, expected.image.height as f32]
        );
        assert_eq!(actual.source.as_texture(), Some(&expected.image));
    }

    #[test]
    fn crop_bearing_spaces_scale_rotation_and_color_follow_authored_center() {
        let fixture = Fixture::new();
        let assets = fixture.assets();
        for text in ["j", " j", "j "] {
            let raster = rasterize_text(text, FONT, EM_PX_AT_32_POINTS, assets.limits).unwrap();
            let offset = raster.ink_origin[0] as f32 + raster.image.width as f32 / 2.0
                - raster.advance[0] / 2.0;
            assert!(
                offset.abs() > 0.01,
                "fixture exercises nonzero bearing/space crop shift"
            );
            let object = json!({"text":text,"font":"font.ttf","origin":[100,90,0],"scale":[2,3,1],
                "angles":[0,0,std::f32::consts::FRAC_PI_2],"color":[0.2,0.4,0.6],"alpha":0.5});
            let mut budget = 0;
            let image = load(
                &assets,
                &object,
                &json!({}),
                "scene.json",
                [320, 180],
                &mut budget,
            )
            .unwrap();
            assert!((image.origin[0] - 100.0).abs() < 0.001);
            assert!(
                (image.origin[1] - (90.0 + 2.0 * offset)).abs() < 0.001,
                "crop shift must scale then rotate around logical center"
            );
            assert_eq!(image.scale, [2.0, 3.0, 1.0]);
            assert_eq!(image.color, [0.2, 0.4, 0.6, 0.5]);
            assert!(matches!(image.blend_mode, BlendMode::Translucent));
            assert_eq!(image.source.as_texture(), Some(&raster.image));
            assert_eq!(budget, image.source.as_texture().unwrap().rgba.len());
        }
    }

    #[test]
    fn property_font_namespace_and_remaining_budget_are_real_loader_inputs() {
        let fixture = Fixture::new();
        let shared = fixture.0.join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(shared.join("font.ttf"), FONT).unwrap();
        // A malformed project override must not silently fall through to a valid shared font.
        std::fs::write(fixture.0.join("font.ttf"), b"invalid override").unwrap();
        let assets = Assets::open(&fixture.0, Some(&shared), crate::Limits::default()).unwrap();
        let object =
            json!({"text":{"user":"caption"},"pointsize":{"user":"size"},"font":"font.ttf"});
        let props = json!({"caption":{"value":"AБ"},"size":{"value":32}});
        assert!(load(&assets, &object, &props, "scene.json", [320, 180], &mut 0).is_err());
        std::fs::remove_file(fixture.0.join("font.ttf")).unwrap();
        // A load keeps the first answer for a name, so this is the next one.
        let assets = Assets::open(&fixture.0, Some(&shared), crate::Limits::default()).unwrap();
        let image = load(&assets, &object, &props, "scene.json", [320, 180], &mut 0).unwrap();
        assert_eq!(
            image.source.as_texture().unwrap(),
            &rasterize_text("AБ", FONT, EM_PX_AT_32_POINTS, assets.limits)
                .unwrap()
                .image
        );
        let mut changed_props = props.clone();
        changed_props["caption"]["value"] = json!("AA");
        changed_props["size"]["value"] = json!(48);
        let changed = load(
            &assets,
            &object,
            &changed_props,
            "scene.json",
            [320, 180],
            &mut 0,
        )
        .unwrap();
        assert_ne!(
            changed.source.as_texture(),
            image.source.as_texture(),
            "text and pointsize effective properties drive fresh masks"
        );
        let mut forbidden = object.clone();
        forbidden["font"] = json!("../font.ttf");
        assert!(
            load(
                &assets,
                &forbidden,
                &props,
                "scene.json",
                [320, 180],
                &mut 0
            )
            .is_err()
        );
        let mut limited =
            Assets::open(&fixture.0, Some(&shared), crate::Limits::default()).unwrap();
        limited.limits.scene_decoded_bytes = 3;
        let mut charged = 0;
        assert!(
            load(
                &limited,
                &object,
                &props,
                "scene.json",
                [320, 180],
                &mut charged
            )
            .is_err()
        );
        assert_eq!(charged, 0, "failed output must not charge scene budget");
        let mut full = assets.limits.scene_decoded_bytes;
        assert!(
            load(
                &assets,
                &object,
                &props,
                "scene.json",
                [320, 180],
                &mut full
            )
            .is_err()
        );
    }

    #[test]
    fn scene_hook_preserves_text_image_order_and_skips_invisible_font_reads() {
        let fixture = Fixture::new();
        fixture.image_assets();
        fixture.scene(json!([
            {"text":"A","font":"font.ttf","color":[1,0,0]},
            {"image":"models/image.json","size":[2,2]},
            {"visible":false,"text":"hidden","font":"missing.ttf"},
            {"text":{"user":"caption"},"font":"font.ttf","pointsize":{"user":"size"},"color":[0,1,0]}
        ]));
        let scene = crate::load_scene(&fixture.0, None).unwrap();
        assert_eq!(scene.images.len(), 3);
        assert_eq!(scene.images[0].color, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(
            &scene.images[1].source.as_texture().unwrap().rgba[..4],
            &[11, 22, 33, 255]
        );
        assert_eq!(scene.images[2].color, [0.0, 1.0, 0.0, 1.0]);
        assert_eq!(
            scene.images[2].source.as_texture().unwrap(),
            &rasterize_text("AБ", FONT, EM_PX_AT_32_POINTS, crate::Limits::default())
                .unwrap()
                .image
        );
        fixture
            .scene(json!([{"particle":"particles/test.json"},{"text":"A","font":"missing.ttf"}]));
        let error = crate::load_scene(&fixture.0, None).unwrap_err();
        assert!(
            matches!(error, ContentError::Invalid { .. }),
            "ordered text still requires a real font: {error}"
        );
        fixture.scene(json!([
            {"particle":"particles/test.json"},
            {"text":"A","font":"font.ttf"}
        ]));
        let ordered = crate::load_scene(&fixture.0, None).unwrap();
        assert_eq!(ordered.particles.len(), 1);
        assert_eq!(ordered.images.len(), 1);
        assert_eq!(
            ordered.draw_order.as_deref(),
            Some(
                &[
                    crate::SceneDraw::Particles { start: 0, len: 1 },
                    crate::SceneDraw::Image(0)
                ][..]
            ),
            "the accepted explicit draw-order dispatcher preserves particle then text"
        );
    }

    #[test]
    fn default_layout_ignores_inactive_maxima_and_serialized_size_exactly() {
        let fixture = Fixture::new();
        let assets = fixture.assets();
        let plain = json!({"text":" j ","font":"font.ttf","origin":[100,90,0],
            "scale":[1.7,2.3,1],"angles":[0,0,0.37]});
        let mut metadata = plain.clone();
        metadata["maxwidth"] = json!({"script":"must not execute"});
        metadata["maxrows"] = json!("invalid but inactive");
        metadata["size"] = json!({"script":"unknown serialized metadata"});
        metadata["spacing"] = Value::Null;
        metadata["blockalign"] = Value::Null;
        let expected = load(
            &assets,
            &plain,
            &json!({}),
            "scene.json",
            [320, 180],
            &mut 0,
        )
        .unwrap();
        let actual = load(
            &assets,
            &metadata,
            &json!({}),
            "scene.json",
            [320, 180],
            &mut 0,
        )
        .unwrap();
        assert_eq!(actual.source.as_texture(), expected.source.as_texture());
        assert_eq!(actual.origin, expected.origin);
        let raster = rasterize_text(" j ", FONT, EM_PX_AT_32_POINTS, assets.limits).unwrap();
        let offset =
            raster.ink_origin[0] as f32 + raster.image.width as f32 * 0.5 - raster.advance[0] * 0.5;
        let angle = 0.37f32;
        let (sin, cos) = angle.sin_cos();
        assert_eq!(
            actual.origin,
            [100. + cos * offset * 1.7, 90. + sin * offset * 1.7, 0.]
        );
        let padded = json!({"text":" j ","font":"font.ttf","padding":1.2});
        let actual = load(
            &assets,
            &padded,
            &json!({}),
            "scene.json",
            [320, 180],
            &mut 0,
        )
        .unwrap();
        let expected =
            rasterize_text_padded(" j ", FONT, EM_PX_AT_32_POINTS, 2, assets.limits).unwrap();
        assert_eq!(actual.source.as_texture(), Some(&expected.image));
        let hard_break = json!({"text":"A\n\nB","font":"font.ttf"});
        let actual = load(
            &assets,
            &hard_break,
            &json!({}),
            "scene.json",
            [320, 180],
            &mut 0,
        )
        .unwrap();
        let expected = rasterize_text_layout(
            "A\n\nB",
            FONT,
            EM_PX_AT_32_POINTS,
            TextLayout::default(),
            assets.limits,
        )
        .unwrap();
        assert_eq!(expected.lines.len(), 3);
        assert_eq!(actual.source.as_texture(), Some(&expected.image));
    }

    #[test]
    fn paragraph_anchor_flips_y_before_asymmetric_scale_and_rotation() {
        let fixture = Fixture::new();
        let assets = fixture.assets();
        let props = json!({"width":{"value":60},"rows":{"value":2},"pad":{"value":1.2}});
        let object = json!({"text":"wide word more words","font":"font.ttf",
            "limitwidth":true,"maxwidth":{"user":"width"},"limitrows":true,"maxrows":{"user":"rows"},
            "padding":{"user":"pad"},"horizontalalign":"right","verticalalign":"top",
            "origin":[100,90,0],"scale":[2,3,1],"angles":[0,0,std::f32::consts::FRAC_PI_2]});
        let raster = rasterize_text_layout(
            "wide word more words",
            FONT,
            EM_PX_AT_32_POINTS,
            TextLayout {
                max_width: Some(60.),
                max_rows: Some(2),
                padding: 1.2,
                horizontal: TextHorizontalAlign::Right,
                vertical: TextVerticalAlign::Top,
            },
            assets.limits,
        )
        .unwrap();
        assert_eq!(raster.lines.len(), 2);
        assert!(raster.truncated);
        assert!(raster.center_offset[0].abs() > 1. && raster.center_offset[1].abs() > 1.);
        let mut budget = 0;
        let image = load(
            &assets,
            &object,
            &props,
            "scene.json",
            [320, 180],
            &mut budget,
        )
        .unwrap();
        // Quarter turn: x=-worldY*scaleY, y=worldX*scaleX. The opposite
        // y convention differs by many pixels, so a mirrored anchor cannot pass.
        let expected = [
            100. + 3. * raster.center_offset[1],
            90. + 2. * raster.center_offset[0],
        ];
        assert!((image.origin[0] - expected[0]).abs() < 0.001);
        assert!((image.origin[1] - expected[1]).abs() < 0.001);
        assert!((image.origin[0] - (100. - 3. * raster.center_offset[1])).abs() > 8.);
        assert_eq!(image.source.as_texture(), Some(&raster.image));
        assert_eq!(budget, raster.image.rgba.len());
        // The public dispatcher must consume the same layout and preserve its image.
        let mut concrete = json!({"text":"wide word more words","font":"font.ttf","limitwidth":true,
            "maxwidth":60,"limitrows":true,"maxrows":2,"padding":1.2,
            "horizontalalign":"right","verticalalign":"top","origin":[100,90,0],
            "scale":[2,3,1],"angles":[0,0,std::f32::consts::FRAC_PI_2]});
        concrete["size"] = json!([999, 999]);
        fixture.scene(json!([concrete]));
        let scene = crate::load_scene(&fixture.0, None).unwrap();
        assert_eq!(scene.images[0].source.as_texture(), Some(&raster.image));
        assert_eq!(scene.images[0].origin, image.origin);
    }

    #[test]
    fn enabled_invalid_layout_controls_refuse_before_font_io_without_charge() {
        let fixture = Fixture::new();
        let assets = fixture.assets();
        for patch in [
            json!({"limitwidth":true}),
            json!({"limitwidth":true,"maxwidth":0}),
            json!({"limitwidth":true,"maxwidth":65537}),
            json!({"limitwidth":17}),
            json!({"limitrows":true,"maxrows":0}),
            json!({"limitrows":true,"maxrows":1.5}),
            json!({"limitrows":true,"maxrows":4097}),
            json!({"padding":-0.1}),
            json!({"padding":2048}),
            json!({"padding":"1 2 3"}),
            json!({"padding":"-1 -1"}),
            json!({"spacing":"0"}),
        ] {
            let mut object = json!({"text":"A","font":"missing.ttf"});
            object
                .as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            let mut budget = 7;
            let error = load(
                &assets,
                &object,
                &json!({}),
                "scene.json",
                [320, 180],
                &mut budget,
            )
            .unwrap_err();
            assert!(
                matches!(error,ContentError::Invalid{ref asset,..} if asset=="scene.json" || asset=="text"),
                "{patch}: {error}"
            );
            assert_eq!(budget, 7, "{patch}: failed controls must not charge");
        }
    }

    #[test]
    fn unsupported_layout_and_scripts_refuse_before_font_loading() {
        let fixture = Fixture::new();
        let assets = fixture.assets();
        for (field, value) in [
            ("horizontalalign", json!("justify")),
            ("verticalalign", json!("baseline")),
            ("spacing", json!(1)),
            ("spacing", json!("0.00000 2.00000")),
            ("spacing", json!([1, 0])),
            ("padding", json!([1, 0])),
            ("padding", json!("32 16")),
            ("angles", json!([1, 0, 0])),
            ("text", json!({"value":"A","script":"return 1;"})),
            ("pointsize", json!({"value":32,"script":"return 32;"})),
            ("maxwidth", json!({"value":60,"script":"return 60;"})),
            ("maxrows", json!({"value":2,"script":"return 2;"})),
        ] {
            let mut object = json!({"text":"A","font":"missing.ttf"});
            object[field] = value;
            if field == "maxwidth" {
                object["limitwidth"] = json!(true);
            }
            if field == "maxrows" {
                object["limitrows"] = json!(true);
            }
            assert!(
                matches!(
                    load(
                        &assets,
                        &object,
                        &json!({}),
                        "scene.json",
                        [320, 180],
                        &mut 0
                    ),
                    Err(ContentError::Unsupported { .. })
                ),
                "unsupported field {field} must not read font"
            );
        }
    }

    #[test]
    fn vector_padding_and_zero_spacing_match_scalar_text() {
        // Newer scenes serialize `padding` and `spacing` as "x y" pairs
        // (3431767464); an isotropic pair and zero spacing are the scalar layout.
        let fixture = Fixture::new();
        let assets = fixture.assets();
        for (base, extra) in [
            (
                json!({"text":"Ab","font":"font.ttf","padding":32}),
                json!({"padding":"32.00000 32.00000","spacing":"0.00000 0.00000"}),
            ),
            (
                json!({"text":"Song Title","font":"font.ttf","padding":32,
                    "horizontalalign":"left","verticalalign":"top",
                    "limitwidth":true,"maxwidth":200,"limitrows":true,"maxrows":2}),
                json!({"padding":[32, 32],"spacing":[0, 0]}),
            ),
        ] {
            let mut paired = base.clone();
            paired
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let load_one = |object: &Value| {
                load(
                    &assets,
                    object,
                    &json!({}),
                    "scene.json",
                    [320, 180],
                    &mut 0,
                )
                .unwrap()
            };
            let expected = load_one(&base);
            let actual = load_one(&paired);
            assert_eq!(actual.source.as_texture(), expected.source.as_texture());
            assert_eq!(actual.origin, expected.origin);
            assert_eq!(actual.size, expected.size);
        }
    }

    #[test]
    fn false_blockalign_single_line_blockalign_and_flat_perspective_match_plain_text() {
        let fixture = Fixture::new();
        let assets = fixture.assets();
        let plain = json!({"text":"Ab","font":"font.ttf","origin":[100,90,0],
            "scale":[1.5,1.5,1],"angles":[0,0,0.2],"horizontalalign":"center"});
        let expected = load(
            &assets,
            &plain,
            &json!({}),
            "scene.json",
            [320, 180],
            &mut 0,
        )
        .unwrap();
        for (field, value) in [
            ("blockalign", json!(false)),
            ("blockalign", json!(true)),
            ("perspective", json!(true)),
            ("perspective", json!(false)),
        ] {
            let mut object = plain.clone();
            object[field] = value;
            let actual = load(
                &assets,
                &object,
                &json!({}),
                "scene.json",
                [320, 180],
                &mut 0,
            )
            .unwrap();
            assert_eq!(
                actual.source.as_texture(),
                expected.source.as_texture(),
                "{field}"
            );
            assert_eq!(actual.origin, expected.origin, "{field}");
        }
        // Multi-line false block alignment keeps ordinary per-line paragraph layout.
        let mut lines = plain.clone();
        lines["text"] = json!("Ab\nc");
        let paragraph = load(
            &assets,
            &lines,
            &json!({}),
            "scene.json",
            [320, 180],
            &mut 0,
        )
        .unwrap();
        lines["blockalign"] = json!(false);
        let unaligned = load(
            &assets,
            &lines,
            &json!({}),
            "scene.json",
            [320, 180],
            &mut 0,
        )
        .unwrap();
        assert_eq!(unaligned.source.as_texture(), paragraph.source.as_texture());
    }

    #[test]
    fn multiline_blockalign_depth_perspective_and_malformed_flags_refuse_before_font() {
        let fixture = Fixture::new();
        let assets = fixture.assets();
        let refusals = [
            json!({"text":"A\nB","font":"missing.ttf","blockalign":true}),
            json!({"text":"A","font":"missing.ttf","perspective":true,"origin":[1,2,5]}),
        ];
        for object in refusals {
            let error = load(
                &assets,
                &object,
                &json!({}),
                "scene.json",
                [320, 180],
                &mut 0,
            )
            .unwrap_err();
            assert!(matches!(error, ContentError::Unsupported { .. }), "{error}");
        }
        for (field, value) in [("blockalign", json!("center")), ("perspective", json!(1))] {
            let mut object = json!({"text":"A","font":"missing.ttf"});
            object[field] = value;
            let error = load(
                &assets,
                &object,
                &json!({}),
                "scene.json",
                [320, 180],
                &mut 0,
            )
            .unwrap_err();
            assert!(
                matches!(error, ContentError::Invalid { .. }),
                "{field}: {error}"
            );
        }
    }

    #[test]
    fn overshooting_alpha_saturates_and_negative_alpha_is_invalid() {
        let fixture = Fixture::new();
        let assets = fixture.assets();
        for (alpha, expected) in [(3.0, 1.0), (1.0, 1.0), (0.25, 0.25)] {
            let object = json!({"text":"A","font":"font.ttf","alpha":alpha});
            let image = load(
                &assets,
                &object,
                &json!({}),
                "scene.json",
                [320, 180],
                &mut 0,
            )
            .unwrap();
            assert_eq!(image.color[3], expected);
        }
        let object = json!({"text":"A","font":"missing.ttf","alpha":-0.5});
        let error = load(
            &assets,
            &object,
            &json!({}),
            "scene.json",
            [320, 180],
            &mut 0,
        )
        .unwrap_err();
        assert!(matches!(error, ContentError::Invalid { .. }), "{error}");
    }

    #[test]
    fn placing_pixels_requires_the_caller_to_have_sized_the_canvas() {
        let raster = crate::DecodedImage {
            width: 2,
            height: 1,
            rgba: vec![1, 2, 3, 4, 5, 6, 7, 8],
        };
        let placed = place_in_canvas(&raster, [4, 2], [1, 1]).unwrap();
        assert_eq!([placed.width, placed.height], [4, 2]);
        let mut expected = vec![0; 32];
        expected[20..28].copy_from_slice(&raster.rgba);
        assert_eq!(placed.rgba, expected);
        assert!(place_in_canvas(&raster, [4, 2], [3, 0]).is_none());
        assert!(place_in_canvas(&raster, [4, 2], [-1, 0]).is_none());
        assert!(place_in_canvas(&raster, [4, 2], [0, 2]).is_none());
    }

    #[test]
    fn clock_at_32_points_uses_a_raster_sized_canvas() {
        let fixture = Fixture::new();
        let assets = fixture.assets();
        let object = json!({"text":"-12:34-","font":"font.ttf","pointsize":32,"padding":12});
        let props = json!({});
        let mut budget = 0;
        let mut image = load(
            &assets,
            &object,
            &props,
            "scene.json",
            [320, 180],
            &mut budget,
        )
        .unwrap();
        let raster = image.source.extent();
        let raster_area = raster[0] * raster[1];
        live_canvas(
            &mut image,
            &object,
            &props,
            "scene.json",
            assets.limits,
            &mut budget,
        )
        .unwrap();
        let [width, height] = image.source.extent();
        assert_eq!(
            image.source.extent(),
            [image.size[0] as u32, image.size[1] as u32]
        );
        let margin = EM_PX_AT_32_POINTS.ceil() as u32;
        assert!(height - raster[1] >= 2 * margin);
        assert_eq!([width, height], [raster[0] + 268, raster[1] + 268]);
        // A short line with roughly 490×125 padded pixels grows to about
        // 758×393, just under 5× the raster and 30% of the old canvas.
        let old_area =
            (raster[0] + 2 * (8.0 * EM_PX_AT_32_POINTS).ceil() as u32) * (raster[1] + 2 * margin);
        assert!(
            width * height <= raster_area * 5,
            "DejaVu Sans clock canvas exceeds 5× its padded raster"
        );
        assert!(width * height * 10 <= old_area * 3);

        let mut next = object.clone();
        next["text"] = json!("-11:11-");
        let next = load(&assets, &next, &props, "scene.json", [320, 180], &mut 0).unwrap();
        let [w, h] = next.source.extent();
        let dx = (next.origin[0] - image.origin[0]).abs();
        assert!(w as f32 + dx * 2. <= width as f32);
        assert!(h <= height);
    }

    #[test]
    fn transferred_authored_chain_matches_direct_load_at_new_extent() {
        use crate::shader::{
            compiler, frontend,
            model::{CompileRequest, CompileResponse},
            worker,
        };
        use std::time::{Duration, Instant};

        struct TestCompiler;
        impl worker::ShaderCompileHost for TestCompiler {
            fn transact(
                &self,
                request: &CompileRequest,
                _: Instant,
                _: &dyn Fn() -> bool,
            ) -> Result<CompileResponse, worker::ShaderHostError> {
                Ok(match request {
                    CompileRequest::Prepare(source) => {
                        CompileResponse::Prepared(frontend::prepare(source))
                    }
                    CompileRequest::Compare(_) => {
                        panic!("text needs no native shader comparison")
                    }
                    CompileRequest::Compile { pipeline, policies } => CompileResponse::Compiled(
                        compiler::compile_with_sampling(pipeline, policies),
                    ),
                })
            }
        }

        let fixture = Fixture::new();
        for path in ["effects", "materials", "shaders"] {
            std::fs::create_dir(fixture.0.join(path)).unwrap();
        }
        let write = |name: &str, bytes: &[u8]| std::fs::write(fixture.0.join(name), bytes).unwrap();
        write(
            "materials/probe.json",
            br#"{"passes":[{"shader":"probe"}]}"#,
        );
        write(
            "shaders/probe.vert",
            br#"
            attribute vec3 a_Position; attribute vec2 a_TexCoord;
            uniform mat4 g_ModelViewProjectionMatrix;
            uniform mat4 g_ModelViewProjectionMatrixInverse;
            varying vec2 uv;
            void main(){
                gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);
                uv=a_TexCoord+vec2(g_ModelViewProjectionMatrixInverse[0][0]*0.0001,0.0);
            }"#,
        );
        write("shaders/probe.frag", br#"
            uniform sampler2D g_Texture0;
            uniform vec4 g_Texture0Resolution;
            varying vec2 uv;
            void main(){gl_FragColor=texSample2D(g_Texture0,uv+vec2(1.0/g_Texture0Resolution.x,0.0));}"#);
        write(
            "effects/single.json",
            br#"{"passes":[{"material":"materials/probe.json"}]}"#,
        );
        write("effects/local.json", br#"{
            "fbos":[{"name":"A","scale":2.5},{"name":"history","scale":2.5,"unique":true}],
            "passes":[
                {"material":"materials/feedback.json","target":"A","bind":[{"name":"previous","index":0},{"name":"history","index":1}]},
                {"command":"copy","source":"A","target":"history"},
                {"material":"materials/probe.json","bind":[{"name":"A","index":0}]}
            ]}"#);
        write(
            "materials/feedback.json",
            br#"{"passes":[{"shader":"feedback"}]}"#,
        );
        std::fs::copy(
            fixture.0.join("shaders/probe.vert"),
            fixture.0.join("shaders/feedback.vert"),
        )
        .unwrap();
        write(
            "shaders/feedback.frag",
            br#"
            uniform sampler2D g_Texture0;
            uniform sampler2D g_Texture1;
            uniform vec4 g_Texture0Resolution;
            uniform vec4 g_Texture1Resolution;
            varying vec2 uv;
            void main(){
                vec4 a=texSample2D(g_Texture0,uv+vec2(1.0/g_Texture0Resolution.x,0.0));
                vec4 b=texSample2D(g_Texture1,uv+vec2(0.0,1.0/g_Texture1Resolution.y));
                gl_FragColor=(a+b)*0.5;
            }"#,
        );
        let load = |string| {
            fixture.scene(json!([{
                "text":string,"font":"font.ttf","pointsize":32,"padding":8,
                "effects":[
                    {"file":"effects/single.json","passes":[{}]},
                    {"file":"effects/local.json","passes":[{},{}]}
                ]
            }]));
            let resolved =
                crate::resolve_project(&fixture.0, &std::collections::BTreeMap::new()).unwrap();
            let options = crate::SceneLoadOptions {
                shader_host: &TestCompiler,
                deadline: Instant::now() + Duration::from_secs(30),
                cancel: &|| false,
            };
            super::super::load_scene_with_options(&fixture.0, None, resolved.project(), &options)
                .unwrap()
                .images
                .remove(0)
        };
        let mut original = load("I");
        let direct = load("W E D N E S D A Y");
        assert_ne!(original.source.extent(), direct.source.extent());
        assert_eq!(original.effects.len(), 4);
        crate::shader::pass::resize_text_effects(&mut original.effects, direct.source.extent())
            .unwrap();
        assert_eq!(original.effects.len(), direct.effects.len());
        for (moved, expected) in original.effects.iter().zip(&direct.effects) {
            let (moved, expected) = match (moved, expected) {
                (
                    crate::ImageEffect::AuthoredPass(moved),
                    crate::ImageEffect::AuthoredPass(expected),
                ) => (moved, expected),
                (crate::ImageEffect::LocalCopy(moved), crate::ImageEffect::LocalCopy(expected)) => {
                    assert_eq!(moved, expected);
                    continue;
                }
                _ => panic!("different effect kinds"),
            };
            assert_eq!(moved.context, expected.context);
            assert_eq!(moved.output_extent, expected.output_extent);
            assert_eq!(moved.output_scale, expected.output_scale);
            assert_eq!(moved.geometry, expected.geometry);
            assert_eq!(moved.uniforms, expected.uniforms);
            assert_eq!(
                format!("{:?}", moved.textures),
                format!("{:?}", expected.textures)
            );
            let json =
                |value: &crate::shader::model::PipelineInput| serde_json::to_value(value).unwrap();
            assert_eq!(json(&moved.pipeline), json(&expected.pipeline));
            let stages = |program: &crate::shader::model::CompiledProgram| {
                serde_json::to_value((&program.route, &program.vertex, &program.fragment)).unwrap()
            };
            assert_eq!(stages(&moved.program), stages(&expected.program));
        }
    }

    #[test]
    fn live_canvas_keeps_the_centre_and_charges_the_budget() {
        let mut image = SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            size: [3.0, 2.0],
            source: crate::ImageSource::Texture(crate::DecodedImage {
                width: 3,
                height: 2,
                rgba: vec![255; 24],
            }),
            origin: [10.0, 20.0, 0.0],
            parallax_depth: [0.0; 2],
            perspective: false,
            scale: [1.0; 3],
            angles: [0.0; 3],
            color: [1.0; 4],
            blend_mode: BlendMode::Translucent,
            color_blend_mode: None,
            effects: Vec::new(),
            puppet: None,
            mesh: None,
        };
        let mut budget = 24;
        let object = json!({"pointsize": 2});
        live_canvas(
            &mut image,
            &object,
            &json!({}),
            "scene.json",
            crate::Limits::default(),
            &mut budget,
        )
        .unwrap();
        // Ceil(300/72 × 2) = 9 px per side on both axes.
        let width = 3 + 2 * 9;
        let height = 2 + 2 * 9;
        assert_eq!(image.size, [width as f32, height as f32]);
        assert_eq!(image.origin, [10.0, 20.0, 0.0]);
        assert_eq!(budget, width * height * 4);
        let crate::ImageSource::Texture(canvas) = &image.source else {
            panic!("texture");
        };
        let lit: Vec<usize> = (0..width * height)
            .filter(|i| canvas.rgba[i * 4] == 255)
            .collect();
        assert_eq!(lit, vec![198, 199, 200, 219, 220, 221]);
    }

    /// Regression (decision `text/non-string-value-no-crash`): a text bound to a label property (`type:
    /// "text"`, placeholder value `false`) failed the whole scene with "text
    /// must resolve to a UTF-8 string". It now draws the scene string with
    /// one warning; a number draws as its JSON text.
    #[test]
    fn non_string_text_value_draws_fallback_with_one_warning() {
        let fixture = Fixture::new();
        let assets = fixture.assets();
        let props = json!({
            "heading":{"type":"text","text":"<h4>Settings</h4>","value":false},
            "count":{"type":"slider","value":42}
        });
        let load_text = |object: Value| {
            crate::collect_warnings(|| {
                load(&assets, &object, &props, "scene.json", [320, 180], &mut 0)
            })
        };
        let empty = load_text(json!({"text":"","font":"font.ttf"})).0.unwrap();
        let (label, warnings) =
            load_text(json!({"text":{"user":"heading","value":""},"font":"font.ttf"}));
        assert_eq!(
            label.unwrap().source.as_texture(),
            empty.source.as_texture()
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].message.contains("\"heading\"")
                && warnings[0].message.contains("a boolean")
                && warnings[0].message.contains("empty text"),
            "{warnings:?}"
        );
        let scene_text = load_text(json!({"text":"AБ","font":"font.ttf"})).0.unwrap();
        let (fallback, warnings) =
            load_text(json!({"text":{"user":"heading","value":"AБ"},"font":"font.ttf"}));
        assert_eq!(
            fallback.unwrap().source.as_texture(),
            scene_text.source.as_texture()
        );
        assert!(
            warnings[0].message.contains("the scene text"),
            "{warnings:?}"
        );
        let (null, warnings) = load_text(json!({"text":null,"font":"font.ttf"}));
        assert_eq!(null.unwrap().source.as_texture(), empty.source.as_texture());
        assert!(warnings[0].message.contains("no value"), "{warnings:?}");
        let digits = load_text(json!({"text":"42","font":"font.ttf"})).0.unwrap();
        let (number, warnings) = load_text(json!({"text":{"user":"count"},"font":"font.ttf"}));
        assert_eq!(
            number.unwrap().source.as_texture(),
            digits.source.as_texture()
        );
        assert!(warnings.is_empty(), "{warnings:?}");
    }
}
