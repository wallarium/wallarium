//! Independent CPU calculations for the two admitted shader bodies.
//!
//! Images have top-left row order and linear UNORM components. Sampling is
//! explicit: no image decoder, shader compiler, or renderer is used here.

use std::{error::Error, fmt};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Filter {
    Nearest,
    Linear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Wrap {
    Clamp,
    Repeat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleProfile {
    pub filter: Filter,
    pub wrap_u: Wrap,
    pub wrap_v: Wrap,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct EdgeParams {
    /// Actual vertex g_DetectionSize / g_Texture0Resolution.zw.
    pub texel_step: [f32; 2],
    pub threshold: f32,
    pub multiply: f32,
    pub blend_alpha: f32,
    pub background: [f32; 3],
    pub edge: [f32; 3],
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WaterParams {
    pub time: f32,
    pub speed: f32,
    pub scale: f32,
    pub strength: f32,
    pub perspective: f32,
}

/// Actual vertex-stage outputs interpolated at a pixel center by the caller.
/// Supplying these explicitly prevents the oracle from inventing a vertex shader.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WaterVarying {
    pub source_uv: [f32; 2],
    pub mask_uv: [f32; 2],
    pub direction: [f32; 2],
}

/// Test vertex policy matching the verified PKG water vertex equations.
/// `base_y` is +1 for the canonical body and -1 for the legacy body.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WaterVertexPolicy {
    pub angle_radians: f32,
    pub base_y: f32,
    pub texture1_resolution: [f32; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FullscreenVertex {
    pub position: [f32; 3],
    pub tex_coord: [f32; 2],
}

/// Top-left UV convention with identity MVP and a triangle-list fullscreen quad.
pub fn fullscreen_vertices() -> [FullscreenVertex; 6] {
    [
        FullscreenVertex {
            position: [-1.0, 1.0, 0.0],
            tex_coord: [0.0, 0.0],
        },
        FullscreenVertex {
            position: [-1.0, -1.0, 0.0],
            tex_coord: [0.0, 1.0],
        },
        FullscreenVertex {
            position: [1.0, -1.0, 0.0],
            tex_coord: [1.0, 1.0],
        },
        FullscreenVertex {
            position: [-1.0, 1.0, 0.0],
            tex_coord: [0.0, 0.0],
        },
        FullscreenVertex {
            position: [1.0, -1.0, 0.0],
            tex_coord: [1.0, 1.0],
        },
        FullscreenVertex {
            position: [1.0, 1.0, 0.0],
            tex_coord: [1.0, 0.0],
        },
    ]
}

pub fn water_vertex_varyings(
    width: u32,
    height: u32,
    policy: WaterVertexPolicy,
) -> Result<Vec<WaterVarying>, OracleError> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 65536 {
        return Err(OracleError(
            "water varying extent exceeds probe profile".into(),
        ));
    }
    finite(&[policy.angle_radians, policy.base_y])?;
    finite(&policy.texture1_resolution)?;
    if (policy.base_y != -1.0 && policy.base_y != 1.0)
        || policy.texture1_resolution.iter().any(|v| *v <= 0.0)
    {
        return Err(OracleError(
            "water vertex base direction or texture resolution is invalid".into(),
        ));
    }
    let (sin, cos) = policy.angle_radians.sin_cos();
    let direction = [-policy.base_y * sin, policy.base_y * cos];
    let resolution = policy.texture1_resolution;
    let scale = [resolution[2] / resolution[0], resolution[3] / resolution[1]];
    finite(&scale)?;
    Ok((0..height)
        .flat_map(|y| {
            (0..width).map(move |x| {
                let source_uv = [
                    (x as f32 + 0.5) / width as f32,
                    (y as f32 + 0.5) / height as f32,
                ];
                WaterVarying {
                    source_uv,
                    mask_uv: [source_uv[0] * scale[0], source_uv[1] * scale[1]],
                    direction,
                }
            })
        })
        .collect())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FixtureOracle {
    Edge {
        params: EdgeParams,
    },
    Water {
        params: WaterParams,
        vertex: WaterVertexPolicy,
        varyings: Vec<WaterVarying>,
    },
}

/// Complete first-party CPU packet to serialize and hash before any GPU result.
/// The caller attaches actual program/closure identity in the outer manifest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OracleFixture {
    pub label: String,
    pub vertices: [FullscreenVertex; 6],
    pub source: RgbaImage,
    pub mask: Option<RgbaImage>,
    pub background: RgbaImage,
    pub source_profile: SampleProfile,
    pub mask_profile: Option<SampleProfile>,
    pub mip_count: u32,
    pub lod: u32,
    pub oracle: FixtureOracle,
    pub raw_expected: RgbaImage,
    pub composite_expected: RgbaImage,
}

pub fn edge_fixture(
    label: String,
    source: RgbaImage,
    background: RgbaImage,
    params: EdgeParams,
    profile: SampleProfile,
) -> Result<OracleFixture, OracleError> {
    let raw_expected = edge_reference(&source, params, profile)?;
    let composite_expected = source_over(&raw_expected, &background)?;
    Ok(OracleFixture {
        label,
        vertices: fullscreen_vertices(),
        source,
        mask: None,
        background,
        source_profile: profile,
        mask_profile: None,
        mip_count: 1,
        lod: 0,
        oracle: FixtureOracle::Edge { params },
        raw_expected,
        composite_expected,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WaterFixtureParams {
    pub shader: WaterParams,
    pub vertex: WaterVertexPolicy,
    pub source_profile: SampleProfile,
    pub mask_profile: SampleProfile,
}

pub fn water_fixture(
    label: String,
    source: RgbaImage,
    mask: RgbaImage,
    background: RgbaImage,
    params: WaterFixtureParams,
) -> Result<OracleFixture, OracleError> {
    let output = [source.width, source.height];
    water_fixture_at(label, source, mask, background, params, output)
}

/// Exchange the two actual images, preserving output geometry and all uniforms.
/// Slot zero is the original 7x5 mask; slot one is the original full-size source.
pub fn water_swapped_fixture(
    label: String,
    original_source: RgbaImage,
    original_mask: RgbaImage,
    background: RgbaImage,
    params: WaterFixtureParams,
) -> Result<OracleFixture, OracleError> {
    let output = [background.width, background.height];
    if output != [original_source.width, original_source.height] {
        return Err(OracleError(
            "swapped fixture output must retain original source extent".into(),
        ));
    }
    water_fixture_at(
        label,
        original_mask,
        original_source,
        background,
        params,
        output,
    )
}

fn water_fixture_at(
    label: String,
    source: RgbaImage,
    mask: RgbaImage,
    background: RgbaImage,
    params: WaterFixtureParams,
    output: [u32; 2],
) -> Result<OracleFixture, OracleError> {
    let varyings = water_vertex_varyings(output[0], output[1], params.vertex)?;
    let raw_expected = water_reference_at(
        &source,
        &mask,
        params.shader,
        [params.source_profile, params.mask_profile],
        output,
        &varyings,
    )?;
    let composite_expected = source_over(&raw_expected, &background)?;
    Ok(OracleFixture {
        label,
        vertices: fullscreen_vertices(),
        source,
        mask: Some(mask),
        background,
        source_profile: params.source_profile,
        mask_profile: Some(params.mask_profile),
        mip_count: 1,
        lod: 0,
        oracle: FixtureOracle::Water {
            params: params.shader,
            vertex: params.vertex,
            varyings,
        },
        raw_expected,
        composite_expected,
    })
}

/// Deterministic asymmetric, non-power-of-two RGBA8 data with alpha 0/64/128/255.
pub fn diagnostic_image(width: u32, height: u32) -> Result<RgbaImage, OracleError> {
    if width == 0 || height == 0 || width > 2048 || height > 2048 {
        return Err(OracleError(
            "diagnostic extent exceeds fixture profile".into(),
        ));
    }
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            rgba.extend([
                ((x * 29 + y * 17 + 11) % 256) as u8,
                ((x * 7 + y * 43 + 67) % 256) as u8,
                ((x * 53 + y * 3 + 139) % 256) as u8,
                [0, 64, 128, 255][((x + y * 3) % 4) as usize],
            ]);
        }
    }
    Ok(RgbaImage {
        width,
        height,
        rgba,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub struct OracleError(pub String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AlphaAdmission {
    SameBound,
    Exact,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelAdmission {
    pub max_rgba_error: u8,
    pub alpha: AlphaAdmission,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelMismatch {
    pub x: u32,
    pub y: u32,
    pub actual: [u8; 4],
    pub expected: [u8; 4],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelComparison {
    pub admission: PixelAdmission,
    pub max_abs: [u8; 4],
    pub mismatching_channels: u64,
    pub first_mismatch: Option<PixelMismatch>,
}

/// Compare every channel of every pixel; no mean-error or excluded border path.
pub fn compare_images(
    actual: &RgbaImage,
    expected: &RgbaImage,
    admission: PixelAdmission,
) -> Result<PixelComparison, OracleError> {
    actual.validate()?;
    expected.validate()?;
    if (actual.width, actual.height) != (expected.width, expected.height) {
        return Err(OracleError("comparison extents differ".into()));
    }
    let mut result = PixelComparison {
        admission,
        max_abs: [0; 4],
        mismatching_channels: 0,
        first_mismatch: None,
    };
    for (index, (a, e)) in actual
        .rgba
        .chunks_exact(4)
        .zip(expected.rgba.chunks_exact(4))
        .enumerate()
    {
        let mut mismatch = false;
        for channel in 0..4 {
            let difference = a[channel].abs_diff(e[channel]);
            result.max_abs[channel] = result.max_abs[channel].max(difference);
            let bound = if channel == 3 && admission.alpha == AlphaAdmission::Exact {
                0
            } else {
                admission.max_rgba_error
            };
            if difference > bound {
                result.mismatching_channels += 1;
                mismatch = true;
            }
        }
        if mismatch && result.first_mismatch.is_none() {
            result.first_mismatch = Some(PixelMismatch {
                x: index as u32 % actual.width,
                y: index as u32 / actual.width,
                actual: [a[0], a[1], a[2], a[3]],
                expected: [e[0], e[1], e[2], e[3]],
            });
        }
    }
    Ok(result)
}

impl fmt::Display for OracleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for OracleError {}

impl RgbaImage {
    pub fn validate(&self) -> Result<(), OracleError> {
        let len = u64::from(self.width) * u64::from(self.height) * 4;
        if self.width == 0 || self.height == 0 || len > 64 * 1024 * 1024 {
            return Err(OracleError("image extent exceeds oracle profile".into()));
        }
        if u64::try_from(self.rgba.len()).ok() != Some(len) {
            return Err(OracleError("RGBA bytes do not match image extent".into()));
        }
        Ok(())
    }
}

fn coordinate(value: i64, extent: u32, wrap: Wrap) -> usize {
    let extent = i64::from(extent);
    match wrap {
        Wrap::Clamp => value.clamp(0, extent - 1) as usize,
        Wrap::Repeat => value.rem_euclid(extent) as usize,
    }
}

fn texel(image: &RgbaImage, x: i64, y: i64, profile: SampleProfile) -> [f32; 4] {
    let x = coordinate(x, image.width, profile.wrap_u);
    let y = coordinate(y, image.height, profile.wrap_v);
    let offset = (y * image.width as usize + x) * 4;
    std::array::from_fn(|channel| f32::from(image.rgba[offset + channel]) / 255.0)
}

/// Sample validated RGBA8 data with normalized coordinates and one mip level.
fn sample(image: &RgbaImage, uv: [f32; 2], profile: SampleProfile) -> [f32; 4] {
    let x = uv[0] * image.width as f32;
    let y = uv[1] * image.height as f32;
    match profile.filter {
        Filter::Nearest => texel(image, x.floor() as i64, y.floor() as i64, profile),
        Filter::Linear => {
            let x = x - 0.5;
            let y = y - 0.5;
            let left = x.floor();
            let top = y.floor();
            let fx = x - left;
            let fy = y - top;
            let a = texel(image, left as i64, top as i64, profile);
            let b = texel(image, left as i64 + 1, top as i64, profile);
            let c = texel(image, left as i64, top as i64 + 1, profile);
            let d = texel(image, left as i64 + 1, top as i64 + 1, profile);
            std::array::from_fn(|i| {
                let upper = a[i] + (b[i] - a[i]) * fx;
                let lower = c[i] + (d[i] - c[i]) * fx;
                upper + (lower - upper) * fy
            })
        }
    }
}

fn encode(color: [f32; 4], output: &mut Vec<u8>) {
    output.extend(color.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8));
}

fn finite(values: &[f32]) -> Result<(), OracleError> {
    if values.iter().all(|v| v.is_finite()) {
        Ok(())
    } else {
        Err(OracleError("non-finite oracle parameter".into()))
    }
}

/// BLENDMODE=0 of the admitted edge body, with explicit Sobel offsets.
/// The Sxy indices use x first and y second; output preserves center alpha.
pub fn edge_reference(
    source: &RgbaImage,
    params: EdgeParams,
    profile: SampleProfile,
) -> Result<RgbaImage, OracleError> {
    source.validate()?;
    finite(&[params.threshold, params.multiply, params.blend_alpha])?;
    finite(&params.texel_step)?;
    finite(&params.background)?;
    finite(&params.edge)?;
    let mut rgba = Vec::with_capacity(source.rgba.len());
    for y in 0..source.height {
        for x in 0..source.width {
            let center = [
                (x as f32 + 0.5) / source.width as f32,
                (y as f32 + 0.5) / source.height as f32,
            ];
            let s = |dx: i32, dy: i32| {
                sample(
                    source,
                    [
                        center[0] + dx as f32 * params.texel_step[0],
                        center[1] + dy as f32 * params.texel_step[1],
                    ],
                    profile,
                )
            };
            let s00 = s(-1, -1);
            let s01 = s(-1, 0);
            let s02 = s(-1, 1);
            let s10 = s(0, -1);
            let s12 = s(0, 1);
            let s20 = s(1, -1);
            let s21 = s(1, 0);
            let s22 = s(1, 1);
            let c = sample(source, center, profile);
            let weights = [0.11, 0.59, 0.3];
            let mut gx = 0.0;
            let mut gy = 0.0;
            for i in 0..3 {
                gx += (s20[i] - s00[i] + 2.0 * (s21[i] - s01[i]) + s22[i] - s02[i]) * weights[i];
                gy += (s00[i] - s02[i] + 2.0 * (s10[i] - s12[i]) + s20[i] - s22[i]) * weights[i];
            }
            let q = ((gx.abs() + gy.abs() - params.threshold) * params.multiply).clamp(0.0, 1.0);
            let mut result = c;
            for i in 0..3 {
                let b = params.background[i] + (params.edge[i] - params.background[i]) * q;
                result[i] = c[i] + (b - c[i]) * params.blend_alpha;
            }
            encode(result, &mut rgba);
        }
    }
    Ok(RgbaImage {
        width: source.width,
        height: source.height,
        rgba,
    })
}

/// The admitted water body: a mask fetch followed by a displaced source fetch.
pub fn water_reference(
    source: &RgbaImage,
    mask: &RgbaImage,
    params: WaterParams,
    source_profile: SampleProfile,
    mask_profile: SampleProfile,
    varyings: &[WaterVarying],
) -> Result<RgbaImage, OracleError> {
    water_reference_at(
        source,
        mask,
        params,
        [source_profile, mask_profile],
        [source.width, source.height],
        varyings,
    )
}

/// Sample into an independent output extent, including genuine swapped slots.
pub fn water_reference_at(
    source: &RgbaImage,
    mask: &RgbaImage,
    params: WaterParams,
    profiles: [SampleProfile; 2],
    output: [u32; 2],
    varyings: &[WaterVarying],
) -> Result<RgbaImage, OracleError> {
    source.validate()?;
    mask.validate()?;
    finite(&[
        params.time,
        params.speed,
        params.scale,
        params.strength,
        params.perspective,
    ])?;
    let pixels = u64::from(output[0]) * u64::from(output[1]);
    if output[0] == 0 || output[1] == 0 || pixels > 65536 || varyings.len() as u64 != pixels {
        return Err(OracleError(
            "water varying count does not match output extent".into(),
        ));
    }
    let [source_profile, mask_profile] = profiles;
    let mut rgba = Vec::with_capacity(pixels as usize * 4);
    for varying in varyings {
        finite(&varying.source_uv)?;
        finite(&varying.mask_uv)?;
        finite(&varying.direction)?;
        let u = varying.source_uv;
        let d = varying.direction;
        let mask_value = sample(mask, varying.mask_uv, mask_profile)[0];
        let p = ((u[0] - 0.5) * d[0] + (u[1] - 0.5) * d[1]).abs();
        let phase = params.time * params.speed
            + (u[0] * d[0] + u[1] * d[1]) * (params.scale + params.perspective * p);
        let displacement =
            phase.sin() * (params.strength * params.strength + params.perspective * p) * mask_value;
        let displaced = [u[0] + displacement * d[1], u[1] - displacement * d[0]];
        finite(&displaced)?;
        encode(sample(source, displaced, source_profile), &mut rgba);
    }
    Ok(RgbaImage {
        width: output[0],
        height: output[1],
        rgba,
    })
}

/// Independent straight-alpha source-over composition after an RGBA8 raw pass.
pub fn source_over(source: &RgbaImage, background: &RgbaImage) -> Result<RgbaImage, OracleError> {
    source.validate()?;
    background.validate()?;
    if (source.width, source.height) != (background.width, background.height) {
        return Err(OracleError("composite extents differ".into()));
    }
    let mut rgba = Vec::with_capacity(source.rgba.len());
    for (s, b) in source
        .rgba
        .chunks_exact(4)
        .zip(background.rgba.chunks_exact(4))
    {
        let a = f32::from(s[3]) / 255.0;
        let mut color = [0.0; 4];
        for i in 0..3 {
            color[i] = (f32::from(s[i]) * a + f32::from(b[i]) * (1.0 - a)) / 255.0;
        }
        color[3] = a + f32::from(b[3]) / 255.0 * (1.0 - a);
        encode(color, &mut rgba);
    }
    Ok(RgbaImage {
        width: source.width,
        height: source.height,
        rgba,
    })
}
