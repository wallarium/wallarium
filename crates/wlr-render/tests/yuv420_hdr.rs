//! HDR (BT.2100 PQ and HLG) through the GPU 4:2:0 conversion on an SDR output.
//!
//! `hdr_patches_match_the_f64_formulas` checks uniform patches against an
//! independent f64 implementation of the published formulas in this file (ITU-R
//! BT.2100-2, BT.2390-11 EETF, BT.2408 reference white, BT.709 primaries,
//! IEC 61966-2-1); it shares no code with the conversion under test.
//! `hdr_clips_match_libplacebo` compares the tone curve with FFmpeg's libplacebo
//! filter, an independent implementation, by CIEDE2000 on neutral `testsrc2`
//! clips. Colour is not compared there: libplacebo maps colour in IPT with a
//! lightness-preserving gamut clip and interpolates chroma, where this
//! conversion scales by max(R, G, B), clips RGB and replicates chroma (decision
//! `video/hdr-tone-mapping-bt2390`); colour is checked by the f64 oracle.
use std::{path::Path, process::Command, time::Duration};

use wlr_content::{CpuYuv420FrameView, Yuv420Color, Yuv420Format, YuvRange};
use wlr_render::{FrameRenderer, Gpu};

/// BT.2020 luma coefficients (ITU-R BT.2020-2 Table 4).
const KR: f64 = 0.2627;
const KB: f64 = 0.0593;
const KG: f64 = 1. - KR - KB;

/// SMPTE ST 2084 constants.
const M1: f64 = 2610. / 16384.;
const M2: f64 = 2523. / 4096. * 128.;
const C1: f64 = 3424. / 4096.;
const C2: f64 = 2413. / 4096. * 32.;
const C3: f64 = 2392. / 4096. * 32.;

/// Display light of a PQ signal, cd/m².
fn pq_eotf(signal: f64) -> f64 {
    let p = signal.powf(1. / M2);
    10000. * ((p - C1).max(0.) / (C2 - C3 * p)).powf(1. / M1)
}

/// PQ signal of display light in cd/m².
fn pq_inverse(nits: f64) -> f64 {
    let y = (nits / 10000.).powf(M1);
    ((C1 + C2 * y) / (1. + C3 * y)).powf(M2)
}

/// HLG inverse OETF (ITU-R BT.2100-2 Table 5).
fn hlg_scene(signal: f64) -> f64 {
    let a: f64 = 0.17883277;
    let b = 1. - 4. * a;
    let c = 0.5 - a * (4. * a).ln();
    if signal <= 0.5 {
        signal * signal / 3.
    } else {
        (((signal - c) / a).exp() + b) / 12.
    }
}

/// BT.2408 reference white, the SDR 1.0, cd/m².
const SDR_WHITE: f64 = 203.;
/// HLG nominal peak and its system gamma (ITU-R BT.2100-2 Table 5).
const HLG_PEAK: f64 = 1000.;
const HLG_GAMMA: f64 = 1.2;

/// ITU-R BT.2390-11 section 5.4 EETF in cd/m² from `[0, peak]` to `[0, SDR_WHITE]`,
/// both blacks at signal 0; light above the peak is clipped to it.
fn eetf(nits: f64, peak: f64) -> f64 {
    let source = pq_inverse(peak);
    let e1 = (pq_inverse(nits) / source).min(1.);
    let max_lum = pq_inverse(SDR_WHITE) / source;
    let ks = 1.5 * max_lum - 0.5;
    // At or below the reference white the knee is at or past the peak: identity.
    let e2 = if ks >= 1. || e1 < ks {
        e1
    } else {
        let t = (e1 - ks) / (1. - ks);
        (2. * t.powi(3) - 3. * t * t + 1.) * ks
            + (t.powi(3) - 2. * t * t + t) * (1. - ks)
            + (-2. * t.powi(3) + 3. * t * t) * max_lum
    };
    pq_eotf(e2 * source)
}

type Matrix = [[f64; 3]; 3];

fn inverse(m: &Matrix) -> Matrix {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    std::array::from_fn(|r| {
        std::array::from_fn(|c| {
            // Cofactor of (c, r) over the determinant.
            let rows: Vec<usize> = (0..3).filter(|i| *i != c).collect();
            let cols: Vec<usize> = (0..3).filter(|i| *i != r).collect();
            let minor = m[rows[0]][cols[0]] * m[rows[1]][cols[1]]
                - m[rows[0]][cols[1]] * m[rows[1]][cols[0]];
            let sign = if (r + c) % 2 == 0 { 1. } else { -1. };
            sign * minor / det
        })
    })
}

fn product(a: &Matrix, b: &Matrix) -> Matrix {
    std::array::from_fn(|r| std::array::from_fn(|c| (0..3).map(|k| a[r][k] * b[k][c]).sum()))
}

/// Linear RGB to CIE XYZ for primaries `[[x, y]; 3]` and the D65 white point.
fn rgb_to_xyz(primaries: [[f64; 2]; 3]) -> Matrix {
    let column = |[x, y]: [f64; 2]| [x / y, 1., (1. - x - y) / y];
    let [r, g, b] = primaries.map(column);
    let m = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
    let white = column([0.3127, 0.3290]);
    let inv = inverse(&m);
    let s: [f64; 3] = std::array::from_fn(|i| (0..3).map(|k| inv[i][k] * white[k]).sum());
    std::array::from_fn(|r| std::array::from_fn(|c| m[r][c] * s[c]))
}

/// Linear BT.2020 to linear BT.709 RGB.
fn bt2020_to_bt709() -> Matrix {
    let bt709 = [[0.64, 0.33], [0.30, 0.60], [0.15, 0.06]];
    let bt2020 = [[0.708, 0.292], [0.170, 0.797], [0.131, 0.046]];
    product(&inverse(&rgb_to_xyz(bt709)), &rgb_to_xyz(bt2020))
}

/// IEC 61966-2-1 encoding.
fn srgb(v: f64) -> f64 {
    if v <= 0.0031308 {
        12.92 * v
    } else {
        1.055 * v.powf(1. / 2.4) - 0.055
    }
}

#[derive(Debug, Clone, Copy)]
enum Signal {
    Pq { peak: f64 },
    Hlg,
}

/// 10-bit code spans: (luma black, luma span, chroma span).
fn spans(range: YuvRange) -> (f64, f64, f64) {
    match range {
        YuvRange::Limited => (64., 876., 896.),
        YuvRange::Full => (0., 1023., 1023.),
    }
}

/// Expected 8-bit encoded sRGB of one 10-bit Y'CbCr sample.
fn expected(signal: Signal, range: YuvRange, [y, cb, cr]: [u16; 3]) -> [u8; 3] {
    let (black, y_span, c_span) = spans(range);
    let luma = (f64::from(y) - black) / y_span;
    let (cb, cr) = (
        (f64::from(cb) - 512.) / c_span,
        (f64::from(cr) - 512.) / c_span,
    );
    let r = luma + 2. * (1. - KR) * cr;
    let b = luma + 2. * (1. - KB) * cb;
    let g = (luma - KR * r - KB * b) / KG;
    let encoded = [r, g, b].map(|v| v.clamp(0., 1.));
    let light = match signal {
        Signal::Pq { .. } => encoded.map(pq_eotf),
        Signal::Hlg => {
            let scene = encoded.map(hlg_scene);
            let ys = KR * scene[0] + KG * scene[1] + KB * scene[2];
            scene.map(|e| {
                if ys <= 0. {
                    0.
                } else {
                    HLG_PEAK * ys.powf(HLG_GAMMA - 1.) * e
                }
            })
        }
    };
    let peak = match signal {
        Signal::Pq { peak } => peak,
        Signal::Hlg => HLG_PEAK,
    };
    let max = light[0].max(light[1]).max(light[2]);
    let sdr = if max <= 0. {
        [0.; 3]
    } else {
        let scale = eetf(max, peak) / max / SDR_WHITE;
        light.map(|v| v * scale)
    };
    let m = bt2020_to_bt709();
    std::array::from_fn(|i| {
        let v = (m[i][0] * sdr[0] + m[i][1] * sdr[1] + m[i][2] * sdr[2]).clamp(0., 1.);
        (srgb(v) * 255.).round() as u8
    })
}

/// 10-bit Y'CbCr codes of non-linear BT.2020 R'G'B'.
fn codes(range: YuvRange, [r, g, b]: [f64; 3]) -> [u16; 3] {
    let (black, y_span, c_span) = spans(range);
    let y = KR * r + KG * g + KB * b;
    let cb = (b - y) / (2. * (1. - KB));
    let cr = (r - y) / (2. * (1. - KR));
    [black + y_span * y, 512. + c_span * cb, 512. + c_span * cr]
        .map(|v| v.round().clamp(0., 1023.) as u16)
}

/// Patches as 2x2 blocks, `COLUMNS` per row: P010 planes and the extent.
const COLUMNS: usize = 16;
fn p010(patches: &[[u16; 3]]) -> (Vec<u8>, Vec<u8>, [u32; 2]) {
    let rows = patches.len().div_ceil(COLUMNS);
    let (width, height) = (2 * COLUMNS, 2 * rows);
    let mut y = vec![0u8; width * height * 2];
    let mut uv = vec![0u8; width * rows * 2];
    let grey = [64, 512, 512];
    for row in 0..rows {
        for column in 0..COLUMNS {
            let [luma, cb, cr] = *patches.get(row * COLUMNS + column).unwrap_or(&grey);
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let at = ((2 * row + dy) * width + 2 * column + dx) * 2;
                y[at..at + 2].copy_from_slice(&(luma << 6).to_le_bytes());
            }
            let at = (row * width + 2 * column) * 2;
            uv[at..at + 2].copy_from_slice(&(cb << 6).to_le_bytes());
            uv[at + 2..at + 4].copy_from_slice(&(cr << 6).to_le_bytes());
        }
    }
    (y, uv, [width as u32, height as u32])
}

fn convert(
    gpu: &Gpu,
    renderer: &mut FrameRenderer,
    color: Yuv420Color,
    y: &[u8],
    uv: &[u8],
    [width, height]: [u32; 2],
    frame: u64,
) -> Vec<u8> {
    renderer
        .upload_yuv420(
            gpu,
            CpuYuv420FrameView {
                y,
                uv,
                width,
                height,
                y_stride: width as usize * 2,
                uv_stride: width as usize * 2,
                timestamp: Duration::from_millis(40 * frame),
                format: Yuv420Format::P010,
                color,
            },
        )
        .expect("upload P010");
    renderer.capture(gpu, [width, height]).expect("capture")
}

fn pq_patches() -> Vec<[u16; 3]> {
    let mut rgb = Vec::new();
    for nits in [0., 1., 100., 203., 1000., 4000., 10000.] {
        let e = pq_inverse(nits);
        rgb.push([e; 3]);
    }
    for nits in [100., 1000., 4000.] {
        let e = pq_inverse(nits);
        rgb.extend([[e, 0., 0.], [0., e, 0.], [0., 0., e]]);
    }
    // A mixed colour around reference white and a bright one past 1000 cd/m².
    rgb.push([pq_inverse(300.), pq_inverse(150.), pq_inverse(60.)]);
    rgb.push([pq_inverse(2500.), pq_inverse(1800.), pq_inverse(400.)]);
    rgb.into_iter()
        .map(|rgb| codes(YuvRange::Limited, rgb))
        .collect()
}

fn hlg_patches(range: YuvRange) -> Vec<[u16; 3]> {
    let mut patches: Vec<[u16; 3]> = (0..=1023)
        .step_by(31)
        .chain([1023])
        .map(|y| [y, 512, 512])
        .collect();
    for e in [0.5, 0.75, 1.] {
        for rgb in [[e, 0., 0.], [0., e, 0.], [0., 0., e]] {
            patches.push(codes(range, rgb));
        }
    }
    patches.push(codes(range, [0.75, 0.6, 0.4]));
    patches
}

#[test]
fn oracle_follows_reference_points() {
    // PQ: 100 cd/m² is signal 0.5081 (ITU-R BT.2100-2 / BT.2408-7 Table 1).
    assert!((pq_inverse(100.) - 0.5081).abs() < 1e-4);
    assert!((pq_eotf(pq_inverse(1000.)) - 1000.).abs() < 1e-6);
    // HLG: signal 0.5 is scene light 1/12; 75 % HLG white is 203 cd/m² at 1000 cd/m²
    // (BT.2408-7 Table 1, gamma 1.2: 1000 * 0.2653^1.2).
    assert!((hlg_scene(0.5) - 1. / 12.).abs() < 1e-9);
    assert!((HLG_PEAK * hlg_scene(0.75).powf(HLG_GAMMA) - 203.).abs() < 1.);
    // EETF: identity below the knee, the peak lands on the target.
    assert!((eetf(1., 1000.) - 1.).abs() < 1e-9);
    assert!((eetf(1000., 1000.) - SDR_WHITE).abs() < 1e-6);
    assert!((eetf(4000., 4000.) - SDR_WHITE).abs() < 1e-6);
    assert!((eetf(150., 150.) - 150.).abs() < 1e-6);
    assert!((eetf(203., 203.) - SDR_WHITE).abs() < 1e-6);
    // Linear BT.2020 to BT.709 (ITU-R BT.2087-0 section 2).
    let m = bt2020_to_bt709();
    for (actual, expected) in m.as_flattened().iter().zip([
        1.6605, -0.5876, -0.0728, -0.1246, 1.1329, -0.0083, -0.0182, -0.1006, 1.1187,
    ]) {
        assert!((actual - expected).abs() < 1e-4, "{m:?}");
    }
    // Black stays black; reference white maps below the SDR peak.
    assert_eq!(
        expected(
            Signal::Pq { peak: 1000. },
            YuvRange::Limited,
            codes(YuvRange::Limited, [0.; 3])
        ),
        [0; 3]
    );
}

#[test]
#[ignore = "requires Vulkan with 16-bit normalized textures"]
fn hdr_patches_match_the_f64_formulas() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    assert!(
        gpu.yuv420_p010(),
        "the GPU lacks 16-bit normalized textures"
    );
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut cases = Vec::new();
    // 203 puts the knee exactly at the peak, 150 past it: the identity with the
    // clip at the peak.
    for peak in [150_u16, 203, 1000, 4000] {
        cases.push((
            format!("PQ peak {peak}"),
            Signal::Pq {
                peak: f64::from(peak),
            },
            Yuv420Color::Pq {
                range: YuvRange::Limited,
                source_peak: peak,
            },
            YuvRange::Limited,
            pq_patches(),
        ));
    }
    for range in [YuvRange::Limited, YuvRange::Full] {
        cases.push((
            format!("HLG {range:?}"),
            Signal::Hlg,
            Yuv420Color::Hlg { range },
            range,
            hlg_patches(range),
        ));
    }
    let mut failures = Vec::new();
    println!("case | patches | max difference");
    for (frame, (name, signal, color, range, patches)) in cases.into_iter().enumerate() {
        let (y, uv, extent) = p010(&patches);
        let rgba = convert(&gpu, &mut renderer, color, &y, &uv, extent, frame as u64);
        let width = extent[0] as usize;
        let mut max = 0;
        for (index, patch) in patches.iter().enumerate() {
            let want = expected(signal, range, *patch);
            let (row, column) = (index / COLUMNS, index % COLUMNS);
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let at = ((2 * row + dy) * width + 2 * column + dx) * 4;
                let pixel = &rgba[at..at + 4];
                assert_eq!(pixel[3], 255, "{name}: opaque");
                for channel in 0..3 {
                    let difference = pixel[channel].abs_diff(want[channel]);
                    max = max.max(difference);
                    if difference > 1 && failures.len() < 16 {
                        failures.push(format!(
                            "{name} patch {index} {patch:?}: GPU {:?}, expected {want:?}",
                            &pixel[..3]
                        ));
                    }
                }
            }
        }
        println!("{name} | {} | {max}", patches.len());
    }
    assert!(
        failures.is_empty(),
        "differences above 1:\n{}",
        failures.join("\n")
    );
}

const FFMPEG: &str = "/usr/bin/ffmpeg";
const EXTENT: [u32; 2] = [320, 180];
const FRAMES: usize = 3;

fn ffmpeg(args: &[&str]) {
    let output = Command::new(FFMPEG)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error"])
        .args(args)
        .output()
        .expect("run FFmpeg");
    assert!(
        output.status.success(),
        "FFmpeg {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// One comparison clip: the luma of `testsrc2` as neutral non-linear BT.2020
/// R'G'B' scaled to the signal of the peak, tagged and encoded by libx265 with
/// HDR10 SEI.
struct Clip {
    name: &'static str,
    trc: &'static str,
    /// MaxCLL and mastering peak of PQ, cd/m²; `None` for HLG.
    peak: Option<u16>,
    color: Yuv420Color,
}

impl Clip {
    fn encode(&self, path: &Path) {
        let scale = self.peak.map_or(1., |peak| pq_inverse(f64::from(peak)));
        let filter = format!(
            "format=gray,format=rgb24,lutrgb=r=val*{scale}:g=val*{scale}:b=val*{scale},setparams=range=tv:color_primaries=bt2020:color_trc={}:colorspace=bt2020nc,format=yuv420p10le",
            self.trc
        );
        let mut params = format!(
            "colorprim=bt2020:transfer={}:colormatrix=bt2020nc:range=limited:log-level=error",
            self.trc
        );
        // Mastering black 0.0001 cd/m²: libplacebo reads an absent (zero) black
        // as unknown and assumes 1000:1, which for HLG lifts the BT.2100 black
        // level term; this conversion assumes the zero black of BT.2100.
        // HLG states its nominal 1000 cd/m² display, which this conversion assumes.
        let mastering = self.peak.map_or(HLG_PEAK as u32, u32::from);
        params += &format!(
            ":master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L({},1)",
            mastering * 10000
        );
        if let Some(peak) = self.peak {
            params += &format!(":hdr10=1:max-cll={peak},400");
        }
        let source = format!("testsrc2=size={}x{}:rate=5", EXTENT[0], EXTENT[1]);
        let frames = FRAMES.to_string();
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            &source,
            "-vf",
            &filter,
            "-frames:v",
            &frames,
            "-c:v",
            "libx265",
            "-x265-params",
            &params,
            "-y",
            path.to_str().expect("UTF-8 temporary path"),
        ]);
    }
}

/// The libplacebo reference: BT.2390 from the static metadata to SDR BT.709
/// sRGB with RGB clipping, as the card's command, plus `tonemapping_param=0.5`
/// (the BT.2390 knee `KS = 1.5 maxLum - 0.5`; libplacebo's default offset 1.0
/// starts the knee lower) and without libplacebo's own contrast recovery and
/// dithering, which BT.2390 and this conversion do not have.
const LIBPLACEBO: &str = "libplacebo=tonemapping=bt.2390:tonemapping_param=0.5:peak_detect=0:gamut_mode=clip:contrast_recovery=0:dithering=-1:colorspace=bt709:color_primaries=bt709:color_trc=iec61966-2-1:range=pc:format=rgb24";

fn decode(clip: &Path, filter: &str, pix_fmt: &str, out: &Path) -> Vec<u8> {
    ffmpeg(&[
        "-i",
        clip.to_str().expect("UTF-8 temporary path"),
        "-vf",
        filter,
        "-f",
        "rawvideo",
        "-pix_fmt",
        pix_fmt,
        "-y",
        out.to_str().expect("UTF-8 temporary path"),
    ]);
    std::fs::read(out).expect("read decoded frames")
}

/// CIE L*a*b* (D65) of an 8-bit encoded sRGB pixel.
fn lab(pixel: &[u8]) -> [f64; 3] {
    let linear = |v: u8| {
        let v = f64::from(v) / 255.;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let rgb = [linear(pixel[0]), linear(pixel[1]), linear(pixel[2])];
    let m = rgb_to_xyz([[0.64, 0.33], [0.30, 0.60], [0.15, 0.06]]);
    let xyz: [f64; 3] = std::array::from_fn(|i| (0..3).map(|k| m[i][k] * rgb[k]).sum());
    let white = [0.3127 / 0.3290, 1., (1. - 0.3127 - 0.3290) / 0.3290];
    let f = |t: f64| {
        let delta: f64 = 6. / 29.;
        if t > delta.powi(3) {
            t.cbrt()
        } else {
            t / (3. * delta * delta) + 4. / 29.
        }
    };
    let [fx, fy, fz] = std::array::from_fn(|i| f(xyz[i] / white[i]));
    [116. * fy - 16., 500. * (fx - fy), 200. * (fy - fz)]
}

/// CIEDE2000 colour difference (Sharma, Wu, Dalal 2005), kL = kC = kH = 1.
fn delta_e2000([l1, a1, b1]: [f64; 3], [l2, a2, b2]: [f64; 3]) -> f64 {
    let c_bar = (a1.hypot(b1) + a2.hypot(b2)) / 2.;
    let g = 0.5 * (1. - (c_bar.powi(7) / (c_bar.powi(7) + 25f64.powi(7))).sqrt());
    let (a1, a2) = ((1. + g) * a1, (1. + g) * a2);
    let (c1, c2) = (a1.hypot(b1), a2.hypot(b2));
    let hue = |a: f64, b: f64| {
        if a == 0. && b == 0. {
            0.
        } else {
            b.atan2(a).to_degrees().rem_euclid(360.)
        }
    };
    let (h1, h2) = (hue(a1, b1), hue(a2, b2));
    let dl = l2 - l1;
    let dc = c2 - c1;
    let dh = if c1 * c2 == 0. {
        0.
    } else if (h2 - h1).abs() <= 180. {
        h2 - h1
    } else if h2 - h1 > 180. {
        h2 - h1 - 360.
    } else {
        h2 - h1 + 360.
    };
    let dh = 2. * (c1 * c2).sqrt() * (dh / 2.).to_radians().sin();
    let l_bar = (l1 + l2) / 2.;
    let c_bar = (c1 + c2) / 2.;
    let h_bar = if c1 * c2 == 0. {
        h1 + h2
    } else if (h1 - h2).abs() <= 180. {
        (h1 + h2) / 2.
    } else if h1 + h2 < 360. {
        (h1 + h2 + 360.) / 2.
    } else {
        (h1 + h2 - 360.) / 2.
    };
    let t = 1. - 0.17 * (h_bar - 30.).to_radians().cos()
        + 0.24 * (2. * h_bar).to_radians().cos()
        + 0.32 * (3. * h_bar + 6.).to_radians().cos()
        - 0.20 * (4. * h_bar - 63.).to_radians().cos();
    let d_theta = 30. * (-((h_bar - 275.) / 25.).powi(2)).exp();
    let rc = 2. * (c_bar.powi(7) / (c_bar.powi(7) + 25f64.powi(7))).sqrt();
    let sl = 1. + 0.015 * (l_bar - 50.).powi(2) / (20. + (l_bar - 50.).powi(2)).sqrt();
    let sc = 1. + 0.045 * c_bar;
    let sh = 1. + 0.015 * c_bar * t;
    let rt = -(2. * d_theta).to_radians().sin() * rc;
    ((dl / sl).powi(2) + (dc / sc).powi(2) + (dh / sh).powi(2) + rt * (dc / sc) * (dh / sh)).sqrt()
}

#[test]
fn delta_e2000_matches_published_pairs() {
    // Sharma, Wu, Dalal (2005) Table 1, pairs 1, 7, 17 and 25.
    for (first, second, want) in [
        ([50., 2.6772, -79.7751], [50., 0., -82.7485], 2.0425),
        ([50., 0., 0.], [50., -1., 2.], 2.3669),
        ([50., 2.5, 0.], [73., 25., -18.], 27.1492),
        (
            [60.2574, -34.0099, 36.2677],
            [60.4626, -34.1751, 39.4387],
            1.2644,
        ),
    ] {
        let actual = delta_e2000(first, second);
        assert!(
            (actual - want).abs() < 1e-4,
            "{first:?} {second:?}: {actual}"
        );
    }
}

/// Median and 99th percentile of `values`.
fn percentiles(values: &mut [f64]) -> (f64, f64) {
    values.sort_by(f64::total_cmp);
    let at = |q: f64| values[((values.len() - 1) as f64 * q).round() as usize];
    (at(0.5), at(0.99))
}

/// Destination of the compared frames as PNG when set (`HDR_COMPARE_DIR`).
fn keep_png(dir: &Option<std::path::PathBuf>, name: &str, rgb24: &[u8]) {
    let Some(dir) = dir else { return };
    let raw = dir.join(format!("{name}.rgb"));
    std::fs::write(&raw, rgb24).expect("write frame");
    let size = format!("{}x{}", EXTENT[0], EXTENT[1]);
    ffmpeg(&[
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-s",
        &size,
        "-i",
        raw.to_str().expect("UTF-8 path"),
        "-frames:v",
        "1",
        "-y",
        dir.join(format!("{name}.png"))
            .to_str()
            .expect("UTF-8 path"),
    ]);
    std::fs::remove_file(raw).expect("remove raw frame");
}

#[test]
#[ignore = "requires Vulkan with 16-bit normalized textures and /usr/bin/ffmpeg with libx265 and libplacebo"]
fn hdr_clips_match_libplacebo() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    assert!(
        gpu.yuv420_p010(),
        "the GPU lacks 16-bit normalized textures"
    );
    let dir = tempfile::Builder::new()
        .prefix(&format!("wlr-yuv420-hdr-{}-", std::process::id()))
        .tempdir()
        .expect("temporary directory");
    let keep = std::env::var_os("HDR_COMPARE_DIR").map(std::path::PathBuf::from);
    let pq = |peak| Yuv420Color::Pq {
        range: YuvRange::Limited,
        source_peak: peak,
    };
    let hlg = Yuv420Color::Hlg {
        range: YuvRange::Limited,
    };
    let clips = [
        Clip {
            name: "pq-1000",
            trc: "smpte2084",
            peak: Some(1000),
            color: pq(1000),
        },
        Clip {
            name: "pq-4000",
            trc: "smpte2084",
            peak: Some(4000),
            color: pq(4000),
        },
        Clip {
            name: "hlg",
            trc: "arib-std-b67",
            peak: None,
            color: hlg,
        },
    ];
    let [width, height] = EXTENT;
    let pixels = width as usize * height as usize;
    let mut failures = Vec::new();
    println!("clip | median dE2000 | p99 dE2000 | max dE2000");
    for clip in clips {
        let name = clip.name;
        let path = dir.path().join(format!("{name}.mkv"));
        clip.encode(&path);
        let planes = decode(
            &path,
            "format=p010le",
            "p010le",
            &dir.path().join(format!("{name}.yuv")),
        );
        let reference = decode(
            &path,
            LIBPLACEBO,
            "rgb24",
            &dir.path().join(format!("{name}.rgb")),
        );
        let frame_bytes = pixels * 3;
        assert_eq!(planes.len(), frame_bytes * FRAMES, "{name}");
        assert_eq!(reference.len(), frame_bytes * FRAMES, "{name}");
        let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let mut differences = Vec::with_capacity(pixels * FRAMES);
        for (frame, (yuv, expected)) in planes
            .chunks_exact(frame_bytes)
            .zip(reference.chunks_exact(frame_bytes))
            .enumerate()
        {
            let (y, uv) = yuv.split_at(pixels * 2);
            let rgba = convert(&gpu, &mut renderer, clip.color, y, uv, EXTENT, frame as u64);
            let actual: Vec<u8> = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
                .collect();
            if frame == 0 {
                keep_png(&keep, &format!("{name}-gpu"), &actual);
                keep_png(&keep, &format!("{name}-libplacebo"), expected);
            }
            differences.extend(
                actual
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .zip(expected.as_chunks::<3>().0)
                    .map(|(ours, theirs)| delta_e2000(lab(ours), lab(theirs))),
            );
        }
        let (median, p99) = percentiles(&mut differences);
        let max = differences.last().copied().unwrap_or(0.);
        println!("{name} | {median:.3} | {p99:.3} | {max:.3}");
        if median > 2. || p99 > 6. {
            failures.push(format!("{name}: median {median:.3}, p99 {p99:.3}"));
        }
    }
    assert!(
        failures.is_empty(),
        "above median 2 / p99 6:\n{}",
        failures.join("\n")
    );
}
