//! Shader parameters for `yuv420.wgsl`, derived exactly as FFmpeg n9.1
//! `vf_colorspace` derives its integer pipeline for the CPU graph
//! `colorspace=ispace=…:itrc=…:iprimaries=…:irange=…:all=bt709:trc=srgb:range=pc:format=yuv444p`.
//!
//! That graph always converts 4:2:0 to 4:4:4, so `yuv2yuv_fastmode` (and with it
//! `yuv2yuv_passthrough`) never applies (FFmpeg n9.1 libavfilter/vf_colorspace.c:587-593).
//! The output side (BT.709 full-range 8-bit `rgb2yuv` and the sRGB delinearisation)
//! is the same for every source and stays in the shader.
//!
//! HDR sources (BT.2100 PQ and HLG) have no CPU graph: the shader tone maps them
//! in float by ITU-R BT.2390 to the BT.2408 reference white and encodes sRGB
//! (decision `video/hdr-tone-mapping-bt2390`); this module supplies their
//! Y'CbCr coefficients, source peak and gamut matrix.
use bytemuck::{Pod, Zeroable};
use wlr_content::{Yuv420Color, Yuv420Format, YuvMatrix, YuvPrimaries, YuvRange, YuvTransfer};

/// Texture formats of the luma and the interleaved chroma plane of `format`, as
/// the shader samples them (CPU uploads and DMA-BUF imports alike).
pub(crate) const fn plane_formats(format: Yuv420Format) -> [wgpu::TextureFormat; 2] {
    match format {
        Yuv420Format::Nv12 => [wgpu::TextureFormat::R8Unorm, wgpu::TextureFormat::Rg8Unorm],
        Yuv420Format::P010 => [
            wgpu::TextureFormat::R16Unorm,
            wgpu::TextureFormat::Rg16Unorm,
        ],
    }
}

/// Uniform block of `yuv420.wgsl`; field order and types match its `Params`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub(crate) struct Yuv420Params {
    /// `yuv2rgb_coeffs[0][0]`, shared by all three rows.
    pub(crate) cy: i32,
    /// `yuv2rgb_coeffs[0][2]`: Cr into R.
    pub(crate) crv: i32,
    /// `yuv2rgb_coeffs[1][1]`: Cb into G.
    pub(crate) cgu: i32,
    /// `yuv2rgb_coeffs[1][2]`: Cr into G.
    pub(crate) cgv: i32,
    /// `yuv2rgb_coeffs[2][1]`: Cb into B.
    pub(crate) cbu: i32,
    /// `yuv_offset[0]`: luma black code.
    pub(crate) y_offset: i32,
    /// Chroma zero code, `128 << (depth - 8)`.
    pub(crate) uv_offset: i32,
    /// `yuv2rgb` right shift, `depth - 1`.
    pub(crate) shift: u32,
    /// Sample codes per unit of the plane textures.
    pub(crate) code_scale: f32,
    /// [`Curve`] of an SDR source.
    pub(crate) curve: u32,
    /// `lrgb2lrgb_coeffs` rows, 14-bit fixed point (identity for equal primaries).
    pub(crate) lrgb2lrgb: [i32; 9],
    /// 0 for SDR (the integer chain above); [`HDR_PQ`] or [`HDR_HLG`] for the float tone mapping.
    pub(crate) hdr: u32,
    /// Codes per unit of the luma and chroma samples after their offsets.
    pub(crate) y_range: f32,
    pub(crate) uv_range: f32,
    /// BT.2020 NCL Y'CbCr to R'G'B': Cr into R, Cb and Cr into G, Cb into B.
    pub(crate) ycc: [f32; 4],
    /// Peak display light of the source, 1 = 10000 cd/m².
    pub(crate) source_peak: f32,
    /// Linear BT.2020 to BT.709 RGB rows.
    pub(crate) gamut: [f32; 9],
}

/// `Yuv420Params::hdr` of a PQ source.
const HDR_PQ: u32 = 1;
/// `Yuv420Params::hdr` of an HLG source.
const HDR_HLG: u32 = 2;
/// Nominal peak display luminance of HLG, cd/m² (ITU-R BT.2100-2 Table 5, `L_W`).
const HLG_PEAK: f64 = 1000.;
/// Absolute luminance of PQ code 1.0, cd/m² (SMPTE ST 2084).
const PQ_MAX: f64 = 10000.;

/// Parameters for converting `format` samples interpreted by `color`.
pub(crate) fn params(color: Yuv420Color, format: Yuv420Format) -> Yuv420Params {
    let depth = format.bit_depth();
    let code_scale = match format {
        Yuv420Format::Nv12 => 255.,
        // P010 keeps the sample in the high bits of a 16-bit word.
        Yuv420Format::P010 => 65535. / f32::from(1_u16 << (16 - depth)),
    };
    let codes = range_codes(color.range(), depth);
    let common = Yuv420Params {
        y_offset: codes.offset,
        uv_offset: 128 << (depth - 8),
        code_scale,
        ..Yuv420Params::zeroed()
    };
    match color {
        Yuv420Color::Sdr {
            matrix,
            range,
            transfer: trc,
            primaries,
        } => sdr(common, matrix, range, trc, primaries, depth),
        Yuv420Color::Pq { source_peak, .. } => hdr(common, codes, HDR_PQ, f64::from(source_peak)),
        Yuv420Color::Hlg { .. } => hdr(common, codes, HDR_HLG, HLG_PEAK),
    }
}

/// The integer chain of `vf_colorspace` for an SDR source.
fn sdr(
    common: Yuv420Params,
    matrix: YuvMatrix,
    range: YuvRange,
    trc: YuvTransfer,
    primaries: YuvPrimaries,
    depth: u32,
) -> Yuv420Params {
    let c = yuv2rgb(matrix, range, depth);
    Yuv420Params {
        cy: c[0][0],
        crv: c[0][2],
        cgu: c[1][1],
        cgv: c[1][2],
        cbu: c[2][1],
        shift: depth - 1,
        curve: Curve::of(trc, primaries) as u32,
        lrgb2lrgb: lrgb2lrgb(primaries)
            .as_flattened()
            .try_into()
            .expect("3x3 matrix"),
        ..common
    }
}

/// How the shader applies the two lookup tables of `vf_colorspace`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum Curve {
    /// Both are skipped: primaries and transfer characteristics equal the
    /// output's (FFmpeg n9.1 libavfilter/vf_colorspace.c:555-556).
    Skipped = 0,
    /// Equal primaries: no matrix between the tables, one lookup applies both.
    Composed = 1,
    /// Linearise, convert the primaries, delinearise.
    ThroughLinear = 2,
}

impl Curve {
    fn of(trc: YuvTransfer, primaries: YuvPrimaries) -> Self {
        if primaries != YuvPrimaries::Bt709 {
            Self::ThroughLinear
        } else if transfer(trc) != SRGB {
            Self::Composed
        } else {
            Self::Skipped
        }
    }
}

/// Entries of one lookup table (`LUT_SIZE`, FFmpeg n9.1 libavfilter/vf_colorspace.c).
const TABLE: usize = 32768;
/// Side of the square texture that holds both tables, one row per 256 entries.
pub(crate) const CURVES_SIDE: u32 = 256;

/// Both lookup tables of `color` in 15-bit codes, `fill_gamma_table` (FFmpeg n9.1
/// libavfilter/vf_colorspace.c:209-251) with the tables of [`Curve::Composed`]
/// already composed. `None` when the shader does not read them.
pub(crate) fn curves(color: Yuv420Color) -> Option<Vec<i16>> {
    let Yuv420Color::Sdr {
        transfer: trc,
        primaries,
        ..
    } = color
    else {
        return None;
    };
    let table = |curve: fn(Transfer, f64) -> f64, trc: Transfer| -> Vec<i16> {
        (0..TABLE)
            .map(|index| {
                let value = curve(trc, (index as f64 - 2048.) / 28672.) * 28672.;
                lrint(value).clamp(i16::MIN.into(), i16::MAX.into()) as i16
            })
            .collect()
    };
    let linear = table(linearise, transfer(trc));
    let encoded = table(delinearise, SRGB);
    let first = match Curve::of(trc, primaries) {
        Curve::Skipped => return None,
        Curve::ThroughLinear => linear,
        Curve::Composed => linear
            .into_iter()
            .map(|code| encoded[(i32::from(code) + 2048).clamp(0, TABLE as i32 - 1) as usize])
            .collect(),
    };
    Some([first, encoded].concat())
}

fn linearise(trc: Transfer, value: f64) -> f64 {
    let Transfer {
        alpha,
        beta,
        gamma,
        delta,
    } = trc;
    let toe = beta * delta;
    if value <= -toe {
        -((1. - alpha - value) / alpha).powf(1. / gamma)
    } else if value < toe {
        value / delta
    } else {
        ((value + alpha - 1.) / alpha).powf(1. / gamma)
    }
}

fn delinearise(trc: Transfer, value: f64) -> f64 {
    let Transfer {
        alpha,
        beta,
        gamma,
        delta,
    } = trc;
    if value <= -beta {
        -alpha * (-value).powf(gamma) + (alpha - 1.)
    } else if value < beta {
        delta * value
    } else {
        alpha * value.powf(gamma) - (alpha - 1.)
    }
}

/// The float tone mapping of a BT.2100 source whose display light peaks at
/// `peak` cd/m².
fn hdr(common: Yuv420Params, codes: RangeCodes, mode: u32, peak: f64) -> Yuv420Params {
    let ycc = invert(&rgb2yuv(YuvMatrix::Bt2020Ncl));
    Yuv420Params {
        hdr: mode,
        y_range: codes.y_range as f32,
        uv_range: codes.uv_range as f32,
        // Rows R, G, B; columns Y, Cb, Cr (`rgb2yuv` rows Y, U, V).
        ycc: [ycc[0][2], ycc[1][1], ycc[1][2], ycc[2][1]].map(|value| value as f32),
        source_peak: (peak / PQ_MAX) as f32,
        gamut: rgb2rgb(YuvPrimaries::Bt2020)
            .as_flattened()
            .iter()
            .map(|value| *value as f32)
            .collect::<Vec<_>>()
            .try_into()
            .expect("3x3 matrix"),
        ..common
    }
}

/// `struct TransferCharacteristics`, FFmpeg n9.1 libavfilter/vf_colorspace.c:115-117.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Transfer {
    alpha: f64,
    beta: f64,
    gamma: f64,
    delta: f64,
}

/// The output transfer `trc=srgb` (`AVCOL_TRC_IEC61966_2_1`).
const SRGB: Transfer = Transfer {
    alpha: 1.055,
    beta: 0.0031308,
    gamma: 1.0 / 2.4,
    delta: 12.92,
};

/// `transfer_characteristics`, FFmpeg n9.1 libavfilter/vf_colorspace.c:178-189.
fn transfer(trc: YuvTransfer) -> Transfer {
    let bt709 = Transfer {
        alpha: 1.099,
        beta: 0.018,
        gamma: 0.45,
        delta: 4.5,
    };
    match trc {
        YuvTransfer::Bt709 | YuvTransfer::Smpte170m | YuvTransfer::Bt2020_10 => bt709,
        YuvTransfer::Gamma28 => Transfer {
            alpha: 1.0,
            beta: 0.0,
            gamma: 1.0 / 2.8,
            delta: 0.0,
        },
        YuvTransfer::Srgb => SRGB,
        YuvTransfer::Bt2020_12 => Transfer {
            alpha: 1.0993,
            beta: 0.0181,
            gamma: 0.45,
            delta: 4.5,
        },
    }
}

type Matrix = [[f64; 3]; 3];

/// `AVR(d)` of FFmpeg n9.1 libavutil/csp.c:38: every constant is `n / 100000`.
fn avr(n: i32) -> f64 {
    f64::from(n) / 100_000.
}

/// `luma_coefficients` (cr, cg, cb), FFmpeg n9.1 libavutil/csp.c:46-56.
fn luma(matrix: YuvMatrix) -> [f64; 3] {
    match matrix {
        YuvMatrix::Bt601 => [avr(29_900), avr(58_700), avr(11_400)],
        YuvMatrix::Bt709 => [avr(21_260), avr(71_520), avr(7_220)],
        YuvMatrix::Bt2020Ncl => [avr(26_270), avr(67_800), avr(5_930)],
    }
}

/// `color_primaries` red, green and blue `[x, y]`, FFmpeg n9.1
/// libavutil/csp.c:76-88. Every listed set has the D65 white point, so
/// `lrgb2lrgb` never adapts the white point (vf_colorspace.c:496-504).
fn chromaticities(primaries: YuvPrimaries) -> [[f64; 2]; 3] {
    let xy = |x, y| [avr(x), avr(y)];
    match primaries {
        YuvPrimaries::Bt709 => [xy(64_000, 33_000), xy(30_000, 60_000), xy(15_000, 6_000)],
        YuvPrimaries::Bt470bg => [xy(64_000, 33_000), xy(29_000, 60_000), xy(15_000, 6_000)],
        YuvPrimaries::Smpte170m => [xy(63_000, 34_000), xy(31_000, 59_500), xy(15_500, 7_000)],
        YuvPrimaries::Bt2020 => [xy(70_800, 29_200), xy(17_000, 79_700), xy(13_100, 4_600)],
    }
}

/// `WP_D65`, FFmpeg n9.1 libavutil/csp.c:71.
const D65: [i32; 2] = [31_270, 32_900];

/// `ff_matrix_invert_3x3`, FFmpeg n9.1 libavfilter/colorspace.c:27-52.
fn invert(m: &Matrix) -> Matrix {
    let [[m00, m01, m02], [m10, m11, m12], [m20, m21, m22]] = *m;
    let mut out = [
        [
            m11 * m22 - m21 * m12,
            -(m01 * m22 - m21 * m02),
            m01 * m12 - m11 * m02,
        ],
        [
            -(m10 * m22 - m20 * m12),
            m00 * m22 - m20 * m02,
            -(m00 * m12 - m10 * m02),
        ],
        [
            m10 * m21 - m20 * m11,
            -(m00 * m21 - m20 * m01),
            m00 * m11 - m10 * m01,
        ],
    ];
    let det = 1.0 / (m00 * out[0][0] + m10 * out[0][1] + m20 * out[0][2]);
    for value in out.as_flattened_mut() {
        *value *= det;
    }
    out
}

/// `ff_matrix_mul_3x3(dst, src1, src2)`, FFmpeg n9.1 libavfilter/colorspace.c:54-64.
fn multiply(src1: &Matrix, src2: &Matrix) -> Matrix {
    std::array::from_fn(|m| {
        std::array::from_fn(|n| {
            src2[m][0] * src1[0][n] + src2[m][1] * src1[1][n] + src2[m][2] * src1[2][n]
        })
    })
}

/// `ff_fill_rgb2xyz_table`, FFmpeg n9.1 libavfilter/colorspace.c:79-110.
fn rgb2xyz(primaries: YuvPrimaries) -> Matrix {
    let [[xr, yr], [xg, yg], [xb, yb]] = chromaticities(primaries);
    let [xw, yw] = D65.map(avr);
    let mut m = [
        [xr / yr, xg / yg, xb / yb],
        [1.0, 1.0, 1.0],
        [
            (1.0 - xr - yr) / yr,
            (1.0 - xg - yg) / yg,
            (1.0 - xb - yb) / yb,
        ],
    ];
    let i = invert(&m);
    let zw = 1.0 - xw - yw;
    let scale: [f64; 3] = std::array::from_fn(|k| i[k][0] * xw + i[k][1] * yw + i[k][2] * zw);
    for row in &mut m {
        for (value, s) in row.iter_mut().zip(scale) {
            *value *= s;
        }
    }
    m
}

/// `ff_fill_rgb2yuv_table`, FFmpeg n9.1 libavfilter/colorspace.c:125-151.
fn rgb2yuv(matrix: YuvMatrix) -> Matrix {
    let [cr, cg, cb] = luma(matrix);
    let bscale = 0.5 / (cb - 1.0);
    let rscale = 0.5 / (cr - 1.0);
    [
        [cr, cg, cb],
        [bscale * cr, bscale * cg, 0.5],
        [0.5, rscale * cg, rscale * cb],
    ]
}

/// `lrint` under the default round-to-nearest-even mode.
fn lrint(value: f64) -> i32 {
    value.round_ties_even() as i32
}

/// Luma black code and the code spans of luma and chroma: `get_range_off`,
/// FFmpeg n9.1 libavfilter/vf_colorspace.c:385-413.
#[derive(Debug, Clone, Copy)]
struct RangeCodes {
    offset: i32,
    y_range: i32,
    uv_range: i32,
}

fn range_codes(range: YuvRange, depth: u32) -> RangeCodes {
    match range {
        YuvRange::Limited => RangeCodes {
            offset: 16 << (depth - 8),
            y_range: 219 << (depth - 8),
            uv_range: 224 << (depth - 8),
        },
        YuvRange::Full => {
            let full = (256 << (depth - 8)) - 1;
            RangeCodes {
                offset: 0,
                y_range: full,
                uv_range: full,
            }
        }
    }
}

/// `yuv2rgb_coeffs`, FFmpeg n9.1 libavfilter/vf_colorspace.c:595-620.
fn yuv2rgb(matrix: YuvMatrix, range: YuvRange, depth: u32) -> [[i32; 3]; 3] {
    let codes = range_codes(range, depth);
    let inverse = invert(&rgb2yuv(matrix));
    let bits = f64::from(1 << (depth - 1));
    std::array::from_fn(|n| {
        std::array::from_fn(|m| {
            let in_range = if m == 0 {
                codes.y_range
            } else {
                codes.uv_range
            };
            lrint(28672. * bits * inverse[n][m] / f64::from(in_range))
        })
    })
}

/// Linear RGB of `primaries` to linear BT.709 RGB (`rgb2rgb`, FFmpeg n9.1
/// libavfilter/vf_colorspace.c:495-508).
fn rgb2rgb(primaries: YuvPrimaries) -> Matrix {
    let xyz2rgb = invert(&rgb2xyz(YuvPrimaries::Bt709));
    multiply(&rgb2xyz(primaries), &xyz2rgb)
}

/// `lrgb2lrgb_coeffs` to the BT.709 output primaries, FFmpeg n9.1
/// libavfilter/vf_colorspace.c:485-513. Equal primaries pass through, which the
/// identity matrix reproduces exactly: `(16384 * v + 8192) >> 14 == v`.
fn lrgb2lrgb(primaries: YuvPrimaries) -> [[i32; 3]; 3] {
    if primaries == YuvPrimaries::Bt709 {
        return [[16384, 0, 0], [0, 16384, 0], [0, 0, 16384]];
    }
    rgb2rgb(primaries).map(|row| row.map(|value| lrint(16384.0 * value)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn color(
        matrix: YuvMatrix,
        range: YuvRange,
        transfer: YuvTransfer,
        primaries: YuvPrimaries,
    ) -> Yuv420Color {
        Yuv420Color::Sdr {
            matrix,
            range,
            transfer,
            primaries,
        }
    }

    fn yuv2rgb_literals(params: &Yuv420Params) -> [i32; 7] {
        [
            params.cy,
            params.crv,
            params.cgu,
            params.cgv,
            params.cbu,
            params.y_offset,
            params.uv_offset,
        ]
    }

    #[test]
    fn bt709_limited_8bit_equals_the_former_shader_literals() {
        let params = params(Yuv420Color::BT709_LIMITED, Yuv420Format::Nv12);
        assert_eq!(
            yuv2rgb_literals(&params),
            [16758, 25802, -3069, -7670, 30402, 16, 128]
        );
        assert_eq!((params.shift, params.code_scale), (7, 255.));
        assert_eq!(params.curve, Curve::Composed as u32);
        assert_eq!(params.lrgb2lrgb, [16384, 0, 0, 0, 16384, 0, 0, 0, 16384]);
    }

    // Literals: `lrint(28672 * bits * yuv2rgb[n][m] / in_rng)` with
    // bits = 1 << (depth - 1), FFmpeg n9.1 libavfilter/vf_colorspace.c:614, and
    // `get_range_off`, vf_colorspace.c:399-407.
    #[test]
    fn bt709_limited_10bit_scales_offsets_and_keeps_coefficients() {
        let params = params(Yuv420Color::BT709_LIMITED, Yuv420Format::P010);
        assert_eq!(
            yuv2rgb_literals(&params),
            [16758, 25802, -3069, -7670, 30402, 64, 512]
        );
        assert_eq!((params.shift, params.code_scale), (9, 65535. / 64.));
    }

    #[test]
    fn bt601_full_8bit_uses_full_code_range() {
        let params = params(
            color(
                YuvMatrix::Bt601,
                YuvRange::Full,
                YuvTransfer::Smpte170m,
                YuvPrimaries::Smpte170m,
            ),
            Yuv420Format::Nv12,
        );
        assert_eq!(
            yuv2rgb_literals(&params),
            [14392, 20178, -4953, -10278, 25503, 0, 128]
        );
    }

    #[test]
    fn bt2020_limited_10bit_matrix_and_primaries() {
        let params = params(
            color(
                YuvMatrix::Bt2020Ncl,
                YuvRange::Limited,
                YuvTransfer::Bt2020_10,
                YuvPrimaries::Bt2020,
            ),
            Yuv420Format::P010,
        );
        assert_eq!(
            yuv2rgb_literals(&params),
            [16758, 24160, -2696, -9361, 30825, 64, 512]
        );
        // `lrint(16384.0 * rgb2rgb[m][n])`, FFmpeg n9.1 libavfilter/vf_colorspace.c:509.
        assert_eq!(
            params.lrgb2lrgb,
            [27205, -9628, -1194, -2041, 18561, -137, -297, -1648, 18329]
        );
        assert_eq!(params.curve, Curve::ThroughLinear as u32);
    }

    #[test]
    fn sd_primaries_convert_to_bt709() {
        assert_eq!(
            lrgb2lrgb(YuvPrimaries::Smpte170m),
            [[15393, 822, 168], [291, 15824, 269], [-27, -72, 16482]]
        );
        assert_eq!(
            lrgb2lrgb(YuvPrimaries::Bt470bg),
            [[17106, -722, 0], [0, 16384, 0], [0, 193, 16191]]
        );
    }

    #[test]
    fn srgb_bt709_skips_lookup_tables_and_other_srgb_does_not() {
        let srgb = color(
            YuvMatrix::Bt709,
            YuvRange::Limited,
            YuvTransfer::Srgb,
            YuvPrimaries::Bt709,
        );
        assert_eq!(
            params(srgb, Yuv420Format::Nv12).curve,
            Curve::Skipped as u32
        );
        assert_eq!(curves(srgb), None);
        let wide = color(
            YuvMatrix::Bt709,
            YuvRange::Limited,
            YuvTransfer::Srgb,
            YuvPrimaries::Bt2020,
        );
        assert_eq!(
            params(wide, Yuv420Format::Nv12).curve,
            Curve::ThroughLinear as u32
        );
    }

    #[test]
    fn tables_follow_the_transfer_functions() {
        let entry = |tables: &[i16], table: usize, code: i32| {
            tables[table * TABLE + usize::try_from(code + 2048).unwrap()]
        };
        // BT.709: the linear toe ends at 0.081; 0.5 decodes to 0.2596, which sRGB encodes as 0.5467.
        let composed = curves(Yuv420Color::BT709_LIMITED).unwrap();
        assert_eq!(composed.len(), 2 * TABLE);
        assert_eq!(entry(&composed, 0, 0), 0);
        assert_eq!(entry(&composed, 0, 28672), 28672);
        assert!((entry(&composed, 0, 14336) - 15674).abs() < 12);
        // A pure gamma has an empty toe.
        let gamma = curves(color(
            YuvMatrix::Bt601,
            YuvRange::Limited,
            YuvTransfer::Gamma28,
            YuvPrimaries::Bt470bg,
        ))
        .unwrap();
        assert_eq!(entry(&gamma, 0, 0), 0);
        assert_eq!(
            entry(&gamma, 0, 14336),
            lrint(28672. * 0.5_f64.powf(2.8)) as i16
        );
        assert_eq!(entry(&gamma, 1, 28672), 28672);
    }

    #[test]
    fn hdr_selects_the_float_branch_with_bt2020_ncl_and_the_source_peak() {
        let close = |actual: &[f32], expected: &[f32]| {
            for (a, e) in actual.iter().zip(expected) {
                assert!((a - e).abs() < 1e-4, "{actual:?} != {expected:?}");
            }
        };
        let pq = params(
            Yuv420Color::Pq {
                range: YuvRange::Limited,
                source_peak: 4000,
            },
            Yuv420Format::P010,
        );
        assert_eq!(pq.hdr, HDR_PQ);
        assert_eq!((pq.y_offset, pq.uv_offset), (64, 512));
        assert_eq!((pq.y_range, pq.uv_range), (876., 896.));
        assert_eq!(pq.code_scale, 65535. / 64.);
        assert_eq!(pq.source_peak, 0.4);
        // BT.2020 NCL inverse (ITU-R BT.2020-2 Table 4): R = Y' + 2(1 - Kr) Cr,
        // B = Y' + 2(1 - Kb) Cb, G from Y' = Kr R + Kg G + Kb B.
        let (kr, kb) = (0.2627_f32, 0.0593_f32);
        let kg = 1. - kr - kb;
        close(
            &pq.ycc,
            &[
                2. * (1. - kr),
                -2. * kb * (1. - kb) / kg,
                -2. * kr * (1. - kr) / kg,
                2. * (1. - kb),
            ],
        );
        // Linear BT.2020 to BT.709 (ITU-R BT.2087-0, section 2).
        close(
            &pq.gamut,
            &[
                1.6605, -0.5876, -0.0728, -0.1246, 1.1329, -0.0083, -0.0182, -0.1006, 1.1187,
            ],
        );
        assert_eq!(pq.curve, Curve::Skipped as u32);

        let hlg = params(
            Yuv420Color::Hlg {
                range: YuvRange::Full,
            },
            Yuv420Format::P010,
        );
        assert_eq!(hlg.hdr, HDR_HLG);
        assert_eq!((hlg.y_offset, hlg.y_range, hlg.uv_range), (0, 1023., 1023.));
        assert_eq!(hlg.source_peak, 0.1);
        assert_eq!(
            params(Yuv420Color::BT709_LIMITED, Yuv420Format::P010).hdr,
            0
        );
    }

    #[test]
    fn output_rgb2yuv_literals_follow_the_same_derivation() {
        // The shader's fixed BT.709 full-range 8-bit output: `lrint(bits * out_rng *
        // rgb2yuv[n][m] / 28672)` with bits = 1 << 21, FFmpeg n9.1
        // libavfilter/vf_colorspace.c:645.
        let rgb2yuv = rgb2yuv(YuvMatrix::Bt709);
        let coefficients =
            rgb2yuv.map(|row| row.map(|value| lrint(f64::from(1 << 21) * 255. * value / 28672.)));
        assert_eq!(
            coefficients,
            [
                [3965, 13340, 1347],
                [-2137, -7189, 9326],
                [9326, -8471, -855]
            ]
        );
    }
}
