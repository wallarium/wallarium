//! Shader parameters for `yuv420.wgsl`, derived exactly as FFmpeg n9.1
//! `vf_colorspace` derives its integer pipeline for the CPU graph
//! `colorspace=ispace=…:itrc=…:iprimaries=…:irange=…:all=bt709:trc=srgb:range=pc:format=yuv444p`.
//!
//! That graph always converts 4:2:0 to 4:4:4, so `yuv2yuv_fastmode` (and with it
//! `yuv2yuv_passthrough`) never applies (FFmpeg n9.1 libavfilter/vf_colorspace.c:587-593).
//! The output side (BT.709 full-range 8-bit `rgb2yuv` and the sRGB delinearisation)
//! is the same for every source and stays in the shader.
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
    /// Largest stored code of the plane texture format (unorm scale).
    pub(crate) code_max: f32,
    /// Right shift from the stored code to the sample code.
    pub(crate) code_shift: u32,
    /// 1 when the source is linearised, converted and delinearised; 0 when
    /// `rgb2rgb_passthrough` skips both lookup tables.
    pub(crate) linearize: u32,
    /// Linearisation of the source transfer characteristics: `alpha`.
    pub(crate) alpha: f32,
    /// `beta * delta`: the encoded edge of the linear toe.
    pub(crate) toe: f32,
    /// `1 / gamma`.
    pub(crate) inv_gamma: f32,
    /// `1 / delta`; 0 for a pure gamma, whose toe is empty.
    pub(crate) inv_delta: f32,
    /// `lrgb2lrgb_coeffs` rows, 14-bit fixed point (identity for equal primaries).
    pub(crate) lrgb2lrgb: [i32; 9],
}

/// Parameters for converting `format` samples interpreted by `color`.
pub(crate) fn params(color: Yuv420Color, format: Yuv420Format) -> Yuv420Params {
    let depth = format.bit_depth();
    let (code_max, code_shift) = match format {
        Yuv420Format::Nv12 => (255., 0),
        // P010 keeps the sample in the high bits of a 16-bit word.
        Yuv420Format::P010 => (65535., 16 - depth),
    };
    let YuvToRgb {
        coefficients: c,
        offset,
    } = yuv2rgb(color.matrix, color.range, depth);
    let input = transfer(color.transfer);
    // FFmpeg n9.1 libavfilter/vf_colorspace.c:555-556: both lookup tables are
    // skipped when the primaries and the transfer characteristics equal the output's.
    let linearize = color.primaries != YuvPrimaries::Bt709 || input != SRGB;
    Yuv420Params {
        cy: c[0][0],
        crv: c[0][2],
        cgu: c[1][1],
        cgv: c[1][2],
        cbu: c[2][1],
        y_offset: offset,
        uv_offset: 128 << (depth - 8),
        shift: depth - 1,
        code_max,
        code_shift,
        linearize: u32::from(linearize),
        alpha: input.alpha as f32,
        toe: (input.beta * input.delta) as f32,
        inv_gamma: (1. / input.gamma) as f32,
        inv_delta: if input.delta == 0. {
            0.
        } else {
            (1. / input.delta) as f32
        },
        lrgb2lrgb: lrgb2lrgb(color.primaries)
            .as_flattened()
            .try_into()
            .expect("3x3 matrix"),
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

struct YuvToRgb {
    coefficients: [[i32; 3]; 3],
    offset: i32,
}

/// `yuv2rgb_coeffs` and `yuv_offset[0]`: `get_range_off` (FFmpeg n9.1
/// libavfilter/vf_colorspace.c:385-413) and vf_colorspace.c:595-620.
fn yuv2rgb(matrix: YuvMatrix, range: YuvRange, depth: u32) -> YuvToRgb {
    let (offset, y_range, uv_range) = match range {
        YuvRange::Limited => (16 << (depth - 8), 219 << (depth - 8), 224 << (depth - 8)),
        YuvRange::Full => {
            let full = (256 << (depth - 8)) - 1;
            (0, full, full)
        }
    };
    let inverse = invert(&rgb2yuv(matrix));
    let bits = f64::from(1 << (depth - 1));
    let coefficients = std::array::from_fn(|n| {
        std::array::from_fn(|m| {
            let in_range = if m == 0 { y_range } else { uv_range };
            lrint(28672. * bits * inverse[n][m] / f64::from(in_range))
        })
    });
    YuvToRgb {
        coefficients,
        offset,
    }
}

/// `lrgb2lrgb_coeffs` to the BT.709 output primaries, FFmpeg n9.1
/// libavfilter/vf_colorspace.c:485-513. Equal primaries pass through, which the
/// identity matrix reproduces exactly: `(16384 * v + 8192) >> 14 == v`.
fn lrgb2lrgb(primaries: YuvPrimaries) -> [[i32; 3]; 3] {
    if primaries == YuvPrimaries::Bt709 {
        return [[16384, 0, 0], [0, 16384, 0], [0, 0, 16384]];
    }
    let xyz2rgb = invert(&rgb2xyz(YuvPrimaries::Bt709));
    let rgb2rgb = multiply(&rgb2xyz(primaries), &xyz2rgb);
    rgb2rgb.map(|row| row.map(|value| lrint(16384.0 * value)))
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
        Yuv420Color {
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
        assert_eq!(
            (params.shift, params.code_max, params.code_shift),
            (7, 255., 0)
        );
        assert_eq!(params.linearize, 1);
        assert_eq!((params.alpha, params.toe), (1.099, 0.081));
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
        assert_eq!(
            (params.shift, params.code_max, params.code_shift),
            (9, 65535., 6)
        );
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
        assert_eq!(params.linearize, 1);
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
        assert_eq!(params(srgb, Yuv420Format::Nv12).linearize, 0);
        let wide = Yuv420Color {
            primaries: YuvPrimaries::Bt2020,
            ..srgb
        };
        assert_eq!(params(wide, Yuv420Format::Nv12).linearize, 1);
    }

    #[test]
    fn pure_gamma_has_an_empty_toe() {
        let params = params(
            color(
                YuvMatrix::Bt601,
                YuvRange::Limited,
                YuvTransfer::Gamma28,
                YuvPrimaries::Bt470bg,
            ),
            Yuv420Format::Nv12,
        );
        assert_eq!((params.alpha, params.toe, params.inv_delta), (1., 0., 0.));
        assert_eq!(params.inv_gamma, 2.8);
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
