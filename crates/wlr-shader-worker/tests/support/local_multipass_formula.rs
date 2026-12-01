//! Independent equations and first-party resources around pinned original shaders.
use std::{
    fs::{self, DirBuilder, Metadata, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use wlr_content::{
    AuthoredPass, ContentError, ImageEffect, PassContext, PassTexture, Scene, SceneLoadOptions,
    TextureAddress, TextureFilter, load_project, load_scene_with_options,
};
pub const ORACLE: &str = "296305834dfbd7cfad0b0c94343de382969f514a38bdbe05737c03d2eaf9e62d";
pub const OPERATIONS: &str = "108dd176cae2e43dd8a09510bea1f3a5a0a528610864cfb7501e646375e9efc3";
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Old,
    New,
    Blur,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observer {
    Rgb,
    Alpha,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Formula {
    Downsample,
    Cast {
        edges: u32,
        samples: u32,
    },
    Gaussian {
        kernel: u32,
        xy: bool,
        scale07: bool,
    },
    BlurCombine,
    ShineCombine,
}
#[derive(Debug)]
pub struct Case {
    pub label: String,
    pub variant: Variant,
    pub formula: Formula,
    pub observer: Observer,
    pub local8_observation: bool,
}
impl Case {
    pub fn extent(&self) -> [u32; 2] {
        if matches!(self.formula, Formula::Gaussian { .. }) {
            [17, 17]
        } else {
            [2, 2]
        }
    }
    pub fn times(&self) -> &'static [Duration] {
        const DOWNSAMPLE_TIMES: [Duration; 2] = [Duration::ZERO, Duration::from_secs(2)];
        if self.formula == Formula::Downsample {
            &DOWNSAMPLE_TIMES
        } else {
            &[Duration::ZERO]
        }
    }
    pub fn original_materials(&self) -> Vec<&'static str> {
        match self.formula {
            Formula::Downsample => vec!["materials/effects/shine_downsample2.json"],
            Formula::Cast { .. } => vec!["materials/effects/shine_cast.json"],
            Formula::Gaussian { xy: true, .. } => vec![
                "materials/effects/shine_gaussian_x.json",
                "materials/effects/shine_gaussian_y.json",
            ],
            Formula::Gaussian { .. } => vec!["materials/effects/shine_gaussian_x.json"],
            Formula::BlurCombine => vec!["materials/effects/blur_combine.json"],
            Formula::ShineCombine => vec!["materials/effects/shine_combine.json"],
        }
    }
    pub fn expected(&self, time: Duration) -> Vec<u8> {
        let raw = match self.formula {
            Formula::Downsample => {
                let a = if time == Duration::ZERO {
                    [27, 51, 27, 51]
                } else {
                    assert_eq!(time, Duration::from_secs(2));
                    [47, 61, 47, 61]
                };
                a.into_iter().flat_map(|a| [102, 153, 204, a]).collect()
            }
            Formula::Cast {
                edges: 2,
                samples: 0,
            } => [15, 30, 45, 48].repeat(4),
            Formula::Cast {
                edges: 4,
                samples: 1,
            } => [30, 60, 90, 96].repeat(4),
            Formula::Cast { .. } => panic!("undeclared original wholecast profile"),
            Formula::Gaussian {
                kernel,
                xy,
                scale07,
            } => {
                let input = impulse();
                let x = convolve(
                    &input,
                    kernel,
                    self.variant == Variant::New,
                    false,
                    if scale07 { 0.7 } else { 1.0 },
                );
                assert!(x.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255));
                if xy {
                    let y = convolve(&x, kernel, self.variant == Variant::New, true, 1.0);
                    assert!(y.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255));
                    y
                } else {
                    x
                }
            }
            Formula::BlurCombine => [80, 88, 104, 160].repeat(4),
            Formula::ShineCombine => [114, 153, 236, 255].repeat(4),
        };
        raw.as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| match self.observer {
                Observer::Rgb => [p[0], p[1], p[2], 255],
                Observer::Alpha => [p[3], p[3], p[3], 255],
            })
            .collect()
    }
    pub fn expected_sha256(&self, time: Duration) -> &'static str {
        expected_pin(&self.label, time)
    }
    pub fn override_json(&self) -> String {
        match self.formula{
  Formula::Downsample=>"{\"textures\":[null,\"formula_mask\",\"formula_noise\"],\"combos\":{\"NOISE\":1},\"constantshadervalues\":{\"noiseamount\":1,\"raythreshold\":0.31,\"noisespeed\":0.2,\"noisescale\":1}}".into(),
  Formula::Cast{edges,samples}=>format!("{{\"combos\":{{\"EDGES\":{edges},\"SAMPLES\":{samples}}},\"constantshadervalues\":{{\"raylength\":0.1,\"rayintensity\":0.25,\"direction\":0,\"speed\":0,\"color\":\"1 1 1\"}}}}"),
  Formula::Gaussian{kernel,scale07,..}=>format!("{{\"combos\":{{\"KERNEL\":{kernel}}},\"constantshadervalues\":{{\"{}\":\"{scale} {scale}\"}}}}",if self.variant==Variant::New{"scale"}else{"blurscale"},scale=if scale07{"0.7"}else{"1"}),
  Formula::BlurCombine=>"{\"textures\":[null,\"formula_mask\",\"formula_previous\"],\"combos\":{\"COMPOSITE\":0,\"BLENDMODE\":0,\"COMPOSITEMONO\":0}}".into(),
  Formula::ShineCombine=>if self.variant==Variant::New{"{\"textures\":[null,\"formula_previous\"],\"combos\":{\"BLENDMODE\":9,\"COPYBG\":0}}".into()}else{"{\"textures\":[null,\"formula_previous\"],\"combos\":{\"BLENDMODE\":9}}".into()}}
    }
}
pub fn cases() -> Vec<Case> {
    let mut out = Vec::new();
    for (variant, name) in [(Variant::Old, "old"), (Variant::New, "new")] {
        for observer in [Observer::Rgb, Observer::Alpha] {
            let suffix = if observer == Observer::Rgb {
                "rgb"
            } else {
                "alpha"
            };
            out.push(Case {
                label: format!("d2-{name}-{suffix}"),
                variant,
                formula: Formula::Downsample,
                observer,
                local8_observation: false,
            });
            for (edges, samples) in [(2, 0), (4, 1)] {
                out.push(Case {
                    label: format!(
                        "ce-{name}-e{edges}-n{}-{suffix}",
                        if samples == 0 { 4 } else { 8 }
                    ),
                    variant,
                    formula: Formula::Cast { edges, samples },
                    observer,
                    local8_observation: false,
                });
            }
        }
        for kernel in 0..3 {
            for xy in [false, true] {
                out.push(Case {
                    label: format!("g-{name}-k{kernel}-{}", if xy { "xy" } else { "x" }),
                    variant,
                    formula: Formula::Gaussian {
                        kernel,
                        xy,
                        scale07: false,
                    },
                    observer: Observer::Rgb,
                    local8_observation: false,
                });
            }
        }
        out.push(Case {
            label: format!("g-{name}-k1-scale07-x"),
            variant,
            formula: Formula::Gaussian {
                kernel: 1,
                xy: false,
                scale07: true,
            },
            observer: Observer::Rgb,
            local8_observation: false,
        });
        out.push(Case {
            label: format!("s-{name}-rgb"),
            variant,
            formula: Formula::ShineCombine,
            observer: Observer::Rgb,
            local8_observation: false,
        });
    }
    for observer in [Observer::Rgb, Observer::Alpha] {
        out.push(Case {
            label: format!(
                "b-blur-{}",
                if observer == Observer::Rgb {
                    "rgb"
                } else {
                    "alpha"
                }
            ),
            variant: Variant::Blur,
            formula: Formula::BlurCombine,
            observer,
            local8_observation: false,
        });
    }
    for (variant, name) in [(Variant::Old, "old"), (Variant::New, "new")] {
        out.push(Case {
            label: format!("observation-local8-d2-{name}-alpha"),
            variant,
            formula: Formula::Downsample,
            observer: Observer::Alpha,
            local8_observation: true,
        });
    }
    out.sort_by_key(|case| {
        if case.local8_observation {
            5
        } else {
            match case.formula {
                Formula::Downsample => 0,
                Formula::Cast { .. } => 1,
                Formula::Gaussian { .. } => 2,
                _ => 3,
            }
        }
    });
    out
}
pub fn impulse() -> Vec<u8> {
    let mut p = [0, 0, 0, 255].repeat(17 * 17);
    p[(8 * 17 + 8) * 4..(8 * 17 + 8) * 4 + 4].copy_from_slice(&[252, 252, 252, 255]);
    p
}
/// Gaussian kernels, derived rather than tabulated:
/// - `sampled(sigma, r)`: w(i) = exp(-i^2 / (2 sigma^2)) at integer offsets -r..=r;
/// - `integrated(sigma, r)`: w(i) = integral of exp(-x^2 / (2 sigma^2)) over
///   [i - 1/2, i + 1/2] (the Gaussian averaged over each texel), Simpson's rule;
///
/// both normalized to sum 1. Kernels 0/1 of the old variant are sampled(7/3, 6) and
/// integrated(2, 3), stored to six decimals. The new variant uses integrated(2, r)
/// at full precision and merges two neighbouring taps a, b into one bilinear fetch
/// at offset (a w_a + b w_b) / (w_a + w_b) with weight w_a + w_b.
fn gaussian(radius: i32, weight: impl Fn(f64) -> f64) -> Vec<(f64, f64)> {
    let raw: Vec<(f64, f64)> = (-radius..=radius)
        .map(|i| (f64::from(i), weight(f64::from(i))))
        .collect();
    let sum: f64 = raw.iter().map(|&(_, w)| w).sum();
    raw.into_iter().map(|(i, w)| (i, w / sum)).collect()
}
fn sampled(sigma: f64, radius: i32) -> Vec<(f64, f64)> {
    gaussian(radius, |x| (-x * x / (2. * sigma * sigma)).exp())
}
fn integrated(sigma: f64, radius: i32) -> Vec<(f64, f64)> {
    const STEPS: i32 = 256;
    let density = |x: f64| (-x * x / (2. * sigma * sigma)).exp();
    gaussian(radius, |center| {
        let h = 1. / f64::from(STEPS);
        let at = |k: i32| density(center - 0.5 + f64::from(k) * h);
        let inner: f64 = (1..STEPS)
            .map(|k| {
                let coefficient = if k % 2 == 1 { 4. } else { 2. };
                coefficient * at(k)
            })
            .sum();
        (at(0) + inner + at(STEPS)) * h / 3.
    })
}
fn six_decimals(kernel: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    kernel
        .into_iter()
        .map(|(i, w)| (i, (w * 1e6).round() / 1e6))
        .collect()
}
/// One bilinear fetch for the integer taps `pair` of `kernel`.
fn merged(kernel: &[(f64, f64)], pair: &[i32]) -> (f64, f64) {
    let taps: Vec<(f64, f64)> = pair
        .iter()
        .map(|&i| {
            *kernel
                .iter()
                .find(|&&(offset, _)| offset == f64::from(i))
                .expect("tap inside the kernel")
        })
        .collect();
    let weight: f64 = taps.iter().map(|&(_, w)| w).sum();
    let offset = taps.iter().map(|&(i, w)| i * w).sum::<f64>() / weight;
    (offset, weight)
}
fn taps(kernel: u32, new: bool) -> Vec<(f64, f64)> {
    match (kernel, new) {
        (0, false) => six_decimals(sampled(7. / 3., 6)),
        (1, false) => six_decimals(integrated(2., 3)),
        (0, true) => {
            let wide = integrated(2., 6);
            [
                &[0][..],
                &[1, 2],
                &[-1, -2],
                &[3, 4],
                &[-3, -4],
                &[5, 6],
                &[-5, -6],
            ]
            .into_iter()
            .map(|pair| merged(&wide, pair))
            .collect()
        }
        (1, true) => {
            let narrow = integrated(2., 3);
            [&[2, 3][..], &[0, 1], &[-1, -2], &[-3]]
                .into_iter()
                .map(|pair| merged(&narrow, pair))
                .collect()
        }
        (2, _) => vec![(-1., 0.25), (0., 0.5), (1., 0.25)],
        _ => panic!("unknown kernel"),
    }
}
fn quantize(x: f64) -> u8 {
    (x.clamp(0., 255.) + 0.5).floor() as u8
}
/// Independent byte-unit linear-clamp convolution; every pass stores Q on ALL RGBA.
fn convolve(input: &[u8], kernel: u32, new: bool, vertical: bool, scale: f64) -> Vec<u8> {
    let taps = taps(kernel, new);
    let mut out = vec![0; 17 * 17 * 4];
    for y in 0..17 {
        for x in 0..17 {
            for c in 0..4 {
                let mut sum = 0.;
                for &(offset, w) in &taps {
                    let p = (if vertical { y } else { x }) as f64 + offset * scale;
                    let low = p.floor();
                    let f = p - low;
                    let a = low.clamp(0., 16.) as usize;
                    let b = (low + 1.).clamp(0., 16.) as usize;
                    let index = |v| {
                        if vertical {
                            (v * 17 + x) * 4 + c
                        } else {
                            (y * 17 + v) * 4 + c
                        }
                    };
                    sum += (f64::from(input[index(a)]) * (1. - f) + f64::from(input[index(b)]) * f)
                        * w;
                }
                out[(y * 17 + x) * 4 + c] = quantize(sum);
            }
        }
    }
    out
}
#[derive(Debug)]
pub struct Environment {
    pub worker: PathBuf,
    pub shared: PathBuf,
    old: PathBuf,
    new: PathBuf,
    blur: PathBuf,
}
impl Environment {
    pub fn read() -> Result<Self, String> {
        fn path(name: &str) -> Result<PathBuf, String> {
            let p =
                PathBuf::from(std::env::var_os(name).ok_or_else(|| format!("{name} required"))?);
            if !p.is_absolute() {
                return Err(format!("{name} must be absolute"));
            }
            Ok(p)
        }
        Ok(Self {
            worker: path("WLR_SHADER_WORKER")?,
            shared: path("WLR_FORMULA_SHARED_ASSETS")?,
            old: path("WLR_FORMULA_OLD_PACKAGE")?,
            new: path("WLR_FORMULA_NEW_PACKAGE")?,
            blur: path("WLR_FORMULA_BLUR_PACKAGE")?,
        })
    }
    fn package(&self, variant: Variant) -> &Path {
        match variant {
            Variant::Old => &self.old,
            Variant::New => &self.new,
            Variant::Blur => &self.blur,
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
impl Stamp {
    fn new(m: &Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
            len: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }
}
#[derive(Debug)]
pub struct Fixture {
    pub root: PathBuf,
    stamp: Stamp,
    staged: bool,
}
impl Fixture {
    pub fn at(root: PathBuf, case: &Case, env: &Environment) -> Result<Self, String> {
        directory(&root)?;
        let package = env.package(case.variant);
        let m = fs::symlink_metadata(package).map_err(|e| e.to_string())?;
        if !m.is_file() || m.len() > 512 << 20 {
            return Err("selected package must be regular and <=512MiB".into());
        }
        fs::hard_link(package, root.join("scene.pkg"))
            .map_err(|e| format!("exact package hardlink: {e}"))?;
        let linked = fs::metadata(root.join("scene.pkg")).map_err(|e| e.to_string())?;
        if linked.dev() != m.dev() || linked.ino() != m.ino() {
            return Err("package inode identity mismatch".into());
        }
        let this = Self {
            root,
            stamp: Stamp::new(&linked),
            staged: false,
        };
        this.write(
            "project.json",
            br#"{"type":"scene","file":"formula-scene.json"}"#,
        )?;
        this.write(
            "models/formula_source.json",
            br#"{"material":"materials/formula_source.json"}"#,
        )?;
        this.write("materials/formula_source.json",br#"{"passes":[{"shader":"genericimage2","blending":"normal","textures":["formula_source"]}]}"#)?;
        this.write(
            "shaders/genericimage2.vert",
            include_bytes!("../../../wlr-content/tests/fixtures/genericimage2.vert"),
        )?;
        this.write(
            "shaders/genericimage2.frag",
            include_bytes!("../../../wlr-content/tests/fixtures/genericimage2.frag"),
        )?;
        let extent = case.extent();
        let source = match case.formula {
            Formula::Downsample => [102, 153, 204, 255].repeat(4),
            Formula::Cast { .. } => [20, 40, 60, 64].repeat(4),
            Formula::Gaussian { .. } => impulse(),
            Formula::BlurCombine => [224, 160, 32, 64].repeat(4),
            Formula::ShineCombine => [128, 64, 128, 100].repeat(4),
        };
        this.write("materials/formula_source.tex", &tex(extent, &source))?;
        this.write(
            "materials/formula_mask.tex",
            &tex(
                [2, 2],
                &if case.formula == Formula::BlurCombine {
                    [64, 255, 0, 0].repeat(4)
                } else {
                    [255, 0, 0, 0].repeat(4)
                },
            ),
        )?;
        let noise = (0..16)
            .flat_map(|_| (0..16).flat_map(|x| [64 + 12 * x, 0, 0, 255]))
            .collect::<Vec<u8>>();
        this.write("materials/formula_noise.tex", &tex([16, 16], &noise))?;
        this.write(
            "materials/formula_previous.tex",
            &tex(
                [2, 2],
                &if case.formula == Formula::BlurCombine {
                    [32, 64, 128, 192].repeat(4)
                } else {
                    [64, 128, 224, 200].repeat(4)
                },
            ),
        )?;
        this.write("shaders/formula_opaque_observer.vert",b"attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 formula_uv;void main(){formula_uv=a_TexCoord;gl_Position=vec4(a_Position,1.0);}")?;
        this.write("shaders/formula_opaque_observer.frag",if case.observer==Observer::Rgb{b"uniform sampler2D g_Texture0;varying vec2 formula_uv;void main(){gl_FragColor=vec4(texSample2D(g_Texture0,formula_uv).rgb,1.0);}"}else{b"uniform sampler2D g_Texture0;varying vec2 formula_uv;void main(){float a=texSample2D(g_Texture0,formula_uv).a;gl_FragColor=vec4(a,a,a,1.0);}"})?;
        this.write(
            "materials/formula_opaque_observer.json",
            br#"{"passes":[{"shader":"formula_opaque_observer","blending":"normal"}]}"#,
        )?;
        let materials = case.original_materials();
        let mut effects = Vec::new();
        if case.local8_observation {
            this.write("effects/formula0/effect.json",format!("{{\"fbos\":[{{\"name\":\"FORMULA_D2\",\"scale\":1,\"format\":\"rgba8888\"}}],\"passes\":[{{\"material\":\"{}\",\"target\":\"FORMULA_D2\"}},{{\"material\":\"materials/formula_opaque_observer.json\",\"bind\":[{{\"name\":\"FORMULA_D2\",\"index\":0}}]}}]}}",materials[0]).as_bytes())?;
            effects.push(format!(
                "{{\"file\":\"effects/formula0/effect.json\",\"passes\":[{},{{}}]}}",
                case.override_json()
            ));
        } else {
            for (i, material) in materials.iter().enumerate() {
                this.write(
                    &format!("effects/formula{i}/effect.json"),
                    format!("{{\"passes\":[{{\"material\":\"{material}\"}}]}}").as_bytes(),
                )?;
                effects.push(format!(
                    "{{\"file\":\"effects/formula{i}/effect.json\",\"passes\":[{}]}}",
                    case.override_json()
                ));
            }
            let i = materials.len();
            this.write(
                &format!("effects/formula{i}/effect.json"),
                br#"{"passes":[{"material":"materials/formula_opaque_observer.json"}]}"#,
            )?;
            effects.push(format!(
                "{{\"file\":\"effects/formula{i}/effect.json\",\"passes\":[{{}}]}}"
            ));
        }
        this.write("formula-scene.json",format!("{{\"general\":{{\"orthogonalprojection\":{{\"width\":{},\"height\":{}}}}},\"objects\":[{{\"image\":\"models/formula_source.json\",\"size\":[{},{}],\"effects\":[{}]}}]}}",extent[0],extent[1],extent[0],extent[1],effects.join(",")).as_bytes())?;
        Ok(this)
    }
    fn write(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
        let p = self.root.join(name);
        fs::create_dir_all(p.parent().unwrap()).map_err(|e| e.to_string())?;
        fs::write(p, bytes).map_err(|e| e.to_string())
    }
    pub fn finish_staging(&mut self) -> Result<(), String> {
        let now =
            Stamp::new(&fs::metadata(self.root.join("scene.pkg")).map_err(|e| e.to_string())?);
        if now.device != self.stamp.device
            || now.inode != self.stamp.inode
            || now.len != self.stamp.len
            || now.modified != self.stamp.modified
        {
            return Err("package changed during own hardlink staging".into());
        }
        self.stamp = now;
        self.staged = true;
        Ok(())
    }
    pub fn verify(&self) -> Result<(), String> {
        if !self.staged {
            return Err("package hardlink staging not finalized".into());
        }
        let m = fs::metadata(self.root.join("scene.pkg")).map_err(|e| e.to_string())?;
        if Stamp::new(&m) != self.stamp {
            return Err("selected package changed".into());
        }
        Ok(())
    }
    pub fn load(&self, env: &Environment, deadline: Instant) -> Result<Scene, ContentError> {
        let metadata = load_project(&self.root)?;
        load_scene_with_options(
            &self.root,
            Some(&env.shared),
            &metadata,
            &SceneLoadOptions {
                shader_host: &wlr_shader_worker::ShaderWorkerLauncher::new(&env.worker),
                deadline,
                cancel: &(|| false),
            },
        )
    }
}
pub fn tex(extent: [u32; 2], rgba: &[u8]) -> Vec<u8> {
    assert_eq!(rgba.len(), extent[0] as usize * extent[1] as usize * 4);
    let mut b = b"TEXV0005\0TEXI0001\0".to_vec();
    for n in [0u32, 2, extent[0], extent[1], extent[0], extent[1], 0] {
        b.extend_from_slice(&n.to_le_bytes());
    }
    b.extend_from_slice(b"TEXB0001\0");
    for n in [
        1u32,
        1,
        extent[0],
        extent[1],
        u32::try_from(rgba.len()).unwrap(),
    ] {
        b.extend_from_slice(&n.to_le_bytes());
    }
    b.extend_from_slice(rgba);
    b
}
pub fn directory(path: &Path) -> Result<(), String> {
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|e| e.to_string())
}
pub fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| e.to_string())?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(|e| e.to_string())
}
pub fn check(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err("formula proof deadline".into())
    } else {
        Ok(())
    }
}
pub fn difference(a: &[u8], b: &[u8]) -> u8 {
    if a.len() != b.len() {
        255
    } else {
        a.iter()
            .zip(b)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0)
    }
}
pub fn passes(scene: &Scene) -> Vec<&AuthoredPass> {
    scene.images[0]
        .effects
        .iter()
        .map(|e| match e {
            ImageEffect::AuthoredPass(p) => p.as_ref(),
            _ => panic!("formula fixtures contain authored effects only"),
        })
        .collect()
}
fn linear_clamp(s: wlr_content::TextureSampling) {
    assert_eq!(s.address, TextureAddress::ClampToEdge);
    assert_eq!([s.mag, s.min, s.mip], [TextureFilter::Linear; 3]);
}
/// Exact roles in the two-draw D2 observation: original ingress then producer v1.
/// This is also the guard exercised by the negative metadata control.
pub fn verify_local8_role(
    context: PassContext,
    slot0: Option<&PassTexture>,
    output_extent: [u32; 2],
    draw: u32,
) -> Result<(), String> {
    let PassContext::LocalEffect(local) = context else {
        return Err("local8 observation requires LocalEffect".into());
    };
    if draw > 1
        || local.scope != 0
        || local.draw != draw
        || local.ingress_extent != [2, 2]
        || output_extent != [2, 2]
    {
        return Err("local8 observation requires scope0 draw0/1 and 2x2 ingress/output".into());
    }
    let expected_sampling = wlr_content::TextureSampling {
        address: TextureAddress::ClampToEdge,
        mag: TextureFilter::Linear,
        min: TextureFilter::Linear,
        mip: TextureFilter::Linear,
    };
    if local.output_sampling != expected_sampling {
        return Err("local8 output requires original LinearClamp policy".into());
    }
    let expected_anisotropy = if draw == 0 { 1 } else { 8 };
    let Some(PassTexture::LocalTarget {
        id,
        extent,
        sampling,
        anisotropy,
    }) = slot0
    else {
        return Err("local8 slot0 must read an exact local version".into());
    };
    if id.scope != 0
        || id.version != draw
        || *extent != [2, 2]
        || *sampling != expected_sampling
        || *anisotropy != expected_anisotropy
    {
        return Err(format!(
            "local8 draw{draw} slot0 must read scope0/v{draw}/aniso{expected_anisotropy}, extent2x2 LinearClamp"
        ));
    }
    Ok(())
}
pub fn verify_scene(case: &Case, scene: &Scene) -> Result<String, String> {
    let passes = passes(scene);
    let originals = case.original_materials();
    assert_eq!(passes.len(), originals.len() + 1);
    let mut plan = String::new();
    for (i, p) in passes.iter().enumerate() {
        if case.local8_observation {
            verify_local8_role(p.context, p.textures.get(&0), p.output_extent, i as u32)?;
        } else {
            assert_eq!(
                p.context,
                PassContext::Effect,
                "controlled1 must remain separate ordinary effects"
            );
            for t in p.textures.values() {
                match t {
                    PassTexture::CurrentImage(s) => linear_clamp(*s),
                    asset @ (PassTexture::Asset(_) | PassTexture::SharedAsset(_)) => {
                        let a = asset.asset_texture().expect("matched TEX asset");
                        linear_clamp(a.info.sampling);
                        assert_eq!(a.mips.len(), 1);
                        assert_eq!(a.info.storage, a.info.logical);
                    }
                    _ => panic!("controlled1 unexpected resource variant"),
                }
            }
        }
        for t in p.textures.values() {
            if let Some(a) = t.asset_texture() {
                linear_clamp(a.info.sampling);
                assert_eq!(a.mips.len(), 1);
                assert_eq!(a.info.storage, a.info.logical);
            }
        }
        if i < originals.len() {
            verify_closure(case, p, originals[i])?;
            check_overrides(case, p);
        } else {
            verify_observer(case, p)?;
        }
        plan.push_str(&format!("pass{i} context={:?} output={:?} source_copy={:?} normalized_input_sha256={} combos={:?} discovered={:?} closure={:?}\nuniform_bytes={:?}\n",p.context,p.output_extent,p.source_copy.as_ref().map(|s|(&s.info.storage,&s.info.logical)),p.pipeline.source_sha256,p.pipeline.combos,p.pipeline.discovered_combos,p.pipeline.closure,p.uniforms));
        for (slot, t) in &p.textures {
            match t{PassTexture::CurrentImage(s)=>plan.push_str(&format!("slot{slot} Current hardware ingress sampler1 {s:?}\n")),asset @ (PassTexture::Asset(_) | PassTexture::SharedAsset(_))=>plan.push_str(&format!("slot{slot} Asset sampler1 info={:?}\n",asset.asset_texture().expect("matched TEX asset").info)),PassTexture::LocalTarget{id,extent,sampling,anisotropy}=>plan.push_str(&format!("slot{slot} Local {id:?} extent={extent:?} policy={sampling:?} anisotropy={anisotropy}\n")),PassTexture::SceneSnapshot(_)=>return Err("unexpected scene snapshot in original-only Formula witness".into()),PassTexture::LocalHistory{..}=>return Err("unexpected persistent history resource".into()),PassTexture::Raw(_)=>return Err("unexpected imported resource".into()),PassTexture::LayerOutput(_)=>return Err("unexpected cross-layer read".into())}
        }
    }
    Ok(plan)
}
// Only selected original package/shared source identities. No program dispatch registry.
#[derive(Debug)]
pub struct Pin {
    pub path: &'static str,
    pub sha: &'static str,
    pub bytes: usize,
    pub origin: &'static str,
}
fn pin(path: &'static str, sha: &'static str, bytes: usize, origin: &'static str) -> Pin {
    Pin {
        path,
        sha,
        bytes,
        origin,
    }
}
pub fn source_pins(case: &Case, material: &str) -> Vec<Pin> {
    let mut pins = vec![];
    let (shader, msha) = if material.ends_with("shine_downsample2.json") {
        (
            "shine_downsample2",
            "ed244ce840aef8008dd34a7bc747cac16592be630a62077a738338a52abb95e8",
        )
    } else if material.ends_with("shine_cast.json") {
        (
            "shine_cast",
            "b739660f1079f61dc0fd939bb0c88226cce186e1946d535484c27c7204e9c59d",
        )
    } else if material.ends_with("shine_gaussian_x.json") {
        (
            "shine_gaussian",
            "ec0f14450f3dda36f96e92c409092c5a7626815600983eac07cf794efc72c647",
        )
    } else if material.ends_with("shine_gaussian_y.json") {
        (
            "shine_gaussian",
            "f1e234edb1fec55a489bca6a60beb09c835959f93e62ef771c33daaa485824ca",
        )
    } else if material.ends_with("blur_combine.json") {
        (
            "blur_combine",
            "7b2514d3de53a7a3b28f69df57ae1a25d1f8210462d47dce348666a33f7f3d19",
        )
    } else if material.ends_with("shine_combine.json") {
        (
            "shine_combine",
            "ee38edb642651f3c6dab5592e7eaf615138a921f8aca80c233f9083aaff6f102",
        )
    } else {
        panic!("unselected original material")
    };
    let material_path = match material {
        "materials/effects/shine_downsample2.json" => "materials/effects/shine_downsample2.json",
        "materials/effects/shine_cast.json" => "materials/effects/shine_cast.json",
        "materials/effects/shine_gaussian_x.json" => "materials/effects/shine_gaussian_x.json",
        "materials/effects/shine_gaussian_y.json" => "materials/effects/shine_gaussian_y.json",
        "materials/effects/blur_combine.json" => "materials/effects/blur_combine.json",
        "materials/effects/shine_combine.json" => "materials/effects/shine_combine.json",
        _ => unreachable!(),
    };
    let material_len = match shader {
        "shine_downsample2" => 174,
        "shine_cast" => 167,
        "shine_gaussian" => {
            if material.ends_with("_y.json") {
                211
            } else {
                171
            }
        }
        "blur_combine" => 169,
        _ => 170,
    };
    pins.push(pin(material_path, msha, material_len, "package"));
    let new = case.variant == Variant::New;
    let (v, vsha, vlen, f, fsha, flen) = match shader {
        "shine_downsample2" => (
            "shaders/effects/shine_downsample2.vert",
            "4b2a12f89ffbddad5f6bd6e3d3d805194f353005b0d45a6fe6f65eb9666e0e76",
            1094,
            "shaders/effects/shine_downsample2.frag",
            if new {
                "c3e97ff70b0691eec217dc9b5c98f5121fe1f1268fbe8f9c5e396ac6ae423cea"
            } else {
                "060fd79b87cb77cf53291d3499e5918b3f30b856f8cbf96bd1fecfb0f22ef7db"
            },
            if new { 1342 } else { 1421 },
        ),
        "shine_cast" => (
            "shaders/effects/shine_cast.vert",
            "d166db33610fdb7ed95ff203bbfebad24c80ec9f31dd6bddcaca9fccb9ef907a",
            2149,
            "shaders/effects/shine_cast.frag",
            if new {
                "65b2c756f936ca17d085433cdb463fb557f94cfcf26baa1bcaa3a00db3ee6e1b"
            } else {
                "2aa48867f7a1399e81adec25f0a22bc0f8421842baac70157a413f4d6d36ab5b"
            },
            if new { 2941 } else { 2947 },
        ),
        "shine_gaussian" => (
            "shaders/effects/shine_gaussian.vert",
            if new {
                "eb4429d6729cac9ecaca72bcf29b83241ce99e9863331aac2723c3042508b044"
            } else {
                "2dd9ea4aa249da323c04da933cc170ecdd68ae60a94ab55dfc5e95c24e6c007e"
            },
            if new { 681 } else { 2644 },
            "shaders/effects/shine_gaussian.frag",
            if new {
                "04cada859c40c84f2952d1deb6ac5535ac8dde6ec56861dd8af33b02a145f116"
            } else {
                "ad060b8decd09d2eea9ab733b4e55d7ad51e9b617618fc06069a2ac3b2b0df63"
            },
            if new { 369 } else { 1758 },
        ),
        "blur_combine" => (
            "shaders/effects/blur_combine.vert",
            "208d5f52d8ad1d5bac439ad1c653e75fc9dc062ac6bb7f8ff87c1d18827c5dad",
            452,
            "shaders/effects/blur_combine.frag",
            "275f444994e344ef003fba1cdd98519d6b5a2777089a34adab3dff7228febf10",
            1436,
        ),
        _ => (
            "shaders/effects/shine_combine.vert",
            if new {
                "cd0636f15ff19225b5cbf10af006f9fe43d99c9b782baeb1dbfe62c507816fad"
            } else {
                "411d41b5b01173fdf4eca49d1280a8e468afb1b9c49f7e1128abde81cc50f0f7"
            },
            if new { 705 } else { 438 },
            "shaders/effects/shine_combine.frag",
            if new {
                "c4bf993a2176152b0482b04818b2f6d02f2f52018e1c160463b540ede9c0cd1b"
            } else {
                "6e5f78c5befcb092db0866e9c4b879ec25238ba57d3fa3e7f571934bee8221af"
            },
            if new { 1044 } else { 691 },
        ),
    };
    pins.push(pin(v, vsha, vlen, "package"));
    pins.push(pin(f, fsha, flen, "package"));
    if matches!(shader, "shine_cast" | "blur_combine") {
        pins.push(pin(
            "shaders/common.h",
            "acf56edaeca256e6d40b4fc29ababe1f9742197300c418589137911bc8f82ed1",
            945,
            "shared",
        ));
    }
    if shader == "shine_gaussian" && new {
        pins.push(pin(
            "shaders/common_blur.h",
            "b594e72584c3f9d2dff8ecb74cf71ac8e5b3e0ab7e57f9fd0dd1d964269cbc2e",
            4397,
            "shared",
        ));
    }
    if shader == "blur_combine" {
        pins.push(pin(
            "shaders/common_composite.h",
            "da0b438aa2129f932291511ca922e9c9605d36081ef0d1e8d7c33a1f3bc33f7f",
            1486,
            "shared",
        ));
    }
    if matches!(shader, "blur_combine" | "shine_combine") {
        pins.push(pin(
            "shaders/common_blending.h",
            "f1cf5473991614784a7feafbd34c65b83a27851bfe9d763ca9c8c3fcbb2dcc6b",
            9255,
            "shared",
        ));
    }
    pins
}
// First-party observer identity is independent of the original package pins.
// Only the selected RGB/Alpha body is admitted, with its exact project origin.
fn observer_pins(observer: Observer) -> Vec<Pin> {
    vec![
        pin(
            "materials/formula_opaque_observer.json",
            "9f604525c5b656e1e8d2812ff77b76af867356dc753733d66489ca16adacdd2b",
            69,
            "project",
        ),
        pin(
            "shaders/formula_opaque_observer.vert",
            "526bcd630a0621a6ea9a0127fbfc01d36de9aff176e2e1c0c9dc14626385a162",
            144,
            "project",
        ),
        match observer {
            Observer::Rgb => pin(
                "shaders/formula_opaque_observer.frag",
                "fca86a194e23cc619351ab92eae68bfcef6001f2fe27147301387e948e54250c",
                128,
                "project",
            ),
            Observer::Alpha => pin(
                "shaders/formula_opaque_observer.frag",
                "c5873ec0e87f9ea830386b3854ba5551038311f2ad0378a7568ec28bfb0ec71c",
                140,
                "project",
            ),
        },
    ]
}
fn verify_closure(case: &Case, pass: &AuthoredPass, material: &str) -> Result<(), String> {
    let mut pins = source_pins(case, material);
    if case.local8_observation {
        // Each local draw owns the complete immutable graph closure, including
        // its known observer sibling. Ordinary effect closures remain separate.
        pins.extend(observer_pins(case.observer));
    }
    verify_pinned_closure(pass, &pins)
}
fn verify_pinned_closure(pass: &AuthoredPass, pins: &[Pin]) -> Result<(), String> {
    for pin in pins {
        let actual = pass
            .pipeline
            .closure
            .iter()
            .find(|source| source.path == pin.path)
            .ok_or_else(|| format!("missing original/observer closure {}", pin.path))?;
        if actual.sha256 != pin.sha || actual.bytes != pin.bytes || actual.origin != pin.origin {
            return Err(format!(
                "original/observer closure mismatch {}: {actual:?}",
                pin.path
            ));
        }
    }
    for actual in &pass.pipeline.closure {
        if let Some(pin) = pins.iter().find(|pin| pin.path == actual.path) {
            if actual.sha256 != pin.sha || actual.bytes != pin.bytes || actual.origin != pin.origin
            {
                return Err(format!(
                    "original/observer closure mismatch {}: {actual:?}",
                    pin.path
                ));
            }
        } else if actual.path.starts_with("shaders/") {
            return Err(format!("unpinned shader/include {}", actual.path));
        }
    }
    Ok(())
}
fn verify_observer(case: &Case, pass: &AuthoredPass) -> Result<(), String> {
    let mut pins = observer_pins(case.observer);
    if case.local8_observation {
        for material in case.original_materials() {
            pins.extend(source_pins(case, material));
        }
    }
    verify_pinned_closure(pass, &pins)?;
    assert_eq!(
        pass.output_extent,
        case.extent(),
        "observer must preserve extent"
    );
    assert!(
        pass.source_copy.is_none(),
        "observer must consume the preceding pass"
    );
    assert!(pass.pipeline.uniform_blocks.is_empty());
    assert!(pass.uniforms.is_empty());
    assert_eq!(pass.pipeline.samplers.len(), 1);
    let sampler = &pass.pipeline.samplers[0];
    assert_eq!(sampler.slot, 0);
    assert_eq!(
        sampler.stages,
        [wlr_content::shader::model::Stage::Fragment]
    );
    assert_eq!(
        sampler.asset.as_deref(),
        if case.local8_observation {
            Some("FORMULA_D2")
        } else {
            None
        }
    );
    assert_eq!(pass.textures.len(), 1);
    if case.local8_observation {
        verify_local8_role(pass.context, pass.textures.get(&0), pass.output_extent, 1)?;
    } else {
        assert!(
            matches!(pass.textures.get(&0), Some(PassTexture::CurrentImage(_))),
            "observer must read the preceding image at slot0"
        );
    }
    Ok(())
}
// EXPECTED_PIN_TABLE
fn expected_pin(label: &str, time: Duration) -> &'static str {
    match (label, time.as_secs()) {
        ("d2-old-rgb", 0) => "552747e70a53957673e3c1049c004a77d0ec302c3de824c5cf5d6bba13ec7c9e",
        ("d2-old-rgb", 2) => "552747e70a53957673e3c1049c004a77d0ec302c3de824c5cf5d6bba13ec7c9e",
        ("ce-old-e2-n4-rgb", 0) => {
            "b900e06c58eb06004f88dc8f2ec34b7da544e0e00afb598b29991f4801b08cce"
        }
        ("ce-old-e4-n8-rgb", 0) => {
            "d01a5d5d8bdc1180c928aee499d90f599c84c8ecdcd3ca4acbb380f493f682d2"
        }
        ("d2-old-alpha", 0) => "032e130c54f719e6e7f96d73469ef6aea52aec002ad895ced595bee997b3d9ea",
        ("d2-old-alpha", 2) => "6a9a888ab774a82f1727f55f729366a2bc144e04bef5711a807d49ab7954e04c",
        ("ce-old-e2-n4-alpha", 0) => {
            "625c2d450249bee1ce06d23fab54a42d815c5aa5fc48cdc8a62c184a50feaae1"
        }
        ("ce-old-e4-n8-alpha", 0) => {
            "415c4ef609f2d22f818b7cde2c4d9d4a7b6c09ba49fa256f87da7bff1a863c0b"
        }
        ("g-old-k0-x", 0) => "2bebc17fdbed0cc82858afeb2e28d48dade8582b597ebf52e4aee2ccbecfe3cc",
        ("g-old-k0-xy", 0) => "22dd728cad84397bdbb375bfeeffa889070db7c2f48aa75cb2b4fe4585b34048",
        ("g-old-k1-x", 0) => "d7face8ed575dd73e73d1a2fd28c5db9ef0cdf92ce42983f0ab56b91f2c45ac6",
        ("g-old-k1-xy", 0) => "73997fabf05a43965017429f249f120846766da4d4d7c5365c15577dc5a691f8",
        ("g-old-k2-x", 0) => "a6f56be19cfaf54bb875b85269e872e9eefa4c3b9341cad66fee79372b71938e",
        ("g-old-k2-xy", 0) => "8a4c0b273c676e98a9de6e49a8710c36ad7b6f9c4dc678b2ffe29a310804114c",
        ("g-old-k1-scale07-x", 0) => {
            "9e20e6f584769f4f01a5b8328deda2c1ba6ad90d758d5df760afb6d0b4a7acf4"
        }
        ("s-old-rgb", 0) => "9cedd6933f47447d9c3f0620a768c40515730b78194add3501935c067e41ce98",
        ("d2-new-rgb", 0) => "552747e70a53957673e3c1049c004a77d0ec302c3de824c5cf5d6bba13ec7c9e",
        ("d2-new-rgb", 2) => "552747e70a53957673e3c1049c004a77d0ec302c3de824c5cf5d6bba13ec7c9e",
        ("ce-new-e2-n4-rgb", 0) => {
            "b900e06c58eb06004f88dc8f2ec34b7da544e0e00afb598b29991f4801b08cce"
        }
        ("ce-new-e4-n8-rgb", 0) => {
            "d01a5d5d8bdc1180c928aee499d90f599c84c8ecdcd3ca4acbb380f493f682d2"
        }
        ("d2-new-alpha", 0) => "032e130c54f719e6e7f96d73469ef6aea52aec002ad895ced595bee997b3d9ea",
        ("d2-new-alpha", 2) => "6a9a888ab774a82f1727f55f729366a2bc144e04bef5711a807d49ab7954e04c",
        ("ce-new-e2-n4-alpha", 0) => {
            "625c2d450249bee1ce06d23fab54a42d815c5aa5fc48cdc8a62c184a50feaae1"
        }
        ("ce-new-e4-n8-alpha", 0) => {
            "415c4ef609f2d22f818b7cde2c4d9d4a7b6c09ba49fa256f87da7bff1a863c0b"
        }
        ("g-new-k0-x", 0) => "4b8707fe1c269c819f1ac20182d37d839fdfddda918f1eb6b4dcd65c7da970ce",
        ("g-new-k0-xy", 0) => "09ebc4dc2948ebeee72c57eab1103adea468c251cb9027387197ce19e6918541",
        ("g-new-k1-x", 0) => "d7face8ed575dd73e73d1a2fd28c5db9ef0cdf92ce42983f0ab56b91f2c45ac6",
        ("g-new-k1-xy", 0) => "73997fabf05a43965017429f249f120846766da4d4d7c5365c15577dc5a691f8",
        ("g-new-k2-x", 0) => "a6f56be19cfaf54bb875b85269e872e9eefa4c3b9341cad66fee79372b71938e",
        ("g-new-k2-xy", 0) => "8a4c0b273c676e98a9de6e49a8710c36ad7b6f9c4dc678b2ffe29a310804114c",
        ("g-new-k1-scale07-x", 0) => {
            "710720120583f82487598a870c6e087acbf3563e299dce4b0be88925128a57d2"
        }
        ("s-new-rgb", 0) => "9cedd6933f47447d9c3f0620a768c40515730b78194add3501935c067e41ce98",
        ("b-blur-rgb", 0) => "8c8fab952a6cf9643763dad4db1fa69082f3fb427211387f9ec9926d941c8e51",
        ("b-blur-alpha", 0) => "e442ebe2ba474af5e5c2f3975c8b80604ffa3f34d0d30c28dbbb90b3e0c0bdd8",
        ("observation-local8-d2-old-alpha", 0) => {
            "032e130c54f719e6e7f96d73469ef6aea52aec002ad895ced595bee997b3d9ea"
        }
        ("observation-local8-d2-old-alpha", 2) => {
            "6a9a888ab774a82f1727f55f729366a2bc144e04bef5711a807d49ab7954e04c"
        }
        ("observation-local8-d2-new-alpha", 0) => {
            "032e130c54f719e6e7f96d73469ef6aea52aec002ad895ced595bee997b3d9ea"
        }
        ("observation-local8-d2-new-alpha", 2) => {
            "6a9a888ab774a82f1727f55f729366a2bc144e04bef5711a807d49ab7954e04c"
        }
        _ => panic!("unregistered formula literal/time"),
    }
}

pub fn field(pass: &AuthoredPass, name: &str) -> Vec<f32> {
    for block in &pass.pipeline.uniform_blocks {
        if let Some(f) = block.fields.iter().find(|f| f.name == name) {
            let bytes = &pass
                .uniforms
                .iter()
                .find(|u| u.binding == block.binding)
                .expect("prepared block")
                .bytes;
            let n = match f.ty {
                wlr_content::shader::model::ValueType::Float => 1,
                wlr_content::shader::model::ValueType::Vec2 => 2,
                wlr_content::shader::model::ValueType::Vec3 => 3,
                wlr_content::shader::model::ValueType::Vec4 => 4,
                _ => panic!("unexpected witness type"),
            };
            let start = f.offset as usize;
            return (0..n)
                .map(|i| {
                    f32::from_le_bytes(bytes[start + 4 * i..start + 4 * i + 4].try_into().unwrap())
                })
                .collect();
        }
    }
    panic!("missing uniform {name}")
}
fn check_overrides(case: &Case, p: &AuthoredPass) {
    let extent = case.extent();
    for block in &p.pipeline.uniform_blocks {
        let stage = match block.stage {
            wlr_content::shader::model::Stage::Vertex => &p.program.vertex,
            wlr_content::shader::model::Stage::Fragment => &p.program.fragment,
        };
        for (index, field) in block
            .fields
            .iter()
            .enumerate()
            .filter(|(_, field)| field.name == "g_Texture0Resolution")
        {
            let mut bindings = stage
                .bindings
                .iter()
                .filter(|binding| binding.group == 0 && binding.binding == block.binding);
            let binding = bindings.next().expect("resolution reflected block");
            assert!(
                bindings.next().is_none(),
                "unique resolution reflected block"
            );
            assert_eq!(binding.members.len(), block.fields.len());
            let member = &binding.members[index];
            assert_eq!(
                (&member.name, member.offset, member.ty.as_str()),
                (&field.name, field.offset, "vec4")
            );
            assert_eq!(field.ty, wlr_content::shader::model::ValueType::Vec4);
            assert_eq!(field.array_len, 1);
            let mut uploads = p
                .uniforms
                .iter()
                .filter(|upload| upload.binding == block.binding);
            let upload = uploads.next().expect("resolution upload block");
            assert!(uploads.next().is_none(), "unique resolution upload block");
            assert_eq!(upload.bytes.len(), block.byte_len as usize);
            let start = field.offset as usize;
            let raw = upload
                .bytes
                .get(start..start + 16)
                .expect("resolution span in upload");
            if member.active {
                // Keep the original active semantic witness, per stage: an
                // inactive vertex declaration cannot mask a live fragment read.
                let actual: Vec<f32> = raw
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|value| f32::from_le_bytes(*value))
                    .collect();
                assert_eq!(
                    actual,
                    [
                        extent[0] as f32,
                        extent[1] as f32,
                        extent[0] as f32,
                        extent[1] as f32
                    ],
                    "{} {:?} active resolution",
                    case.label,
                    block.stage
                );
            } else {
                // Proven unread layout remains allocated. Authored values are
                // still validated/packed; only fields without a value zero-fill.
                let expected = match &field.value {
                    None => vec![0; 16],
                    Some(wlr_content::shader::model::ConstantValue::Floats(values)) => {
                        assert_eq!(values.len(), 4);
                        assert!(values.iter().all(|value| value.is_finite()));
                        values
                            .iter()
                            .flat_map(|value| value.to_le_bytes())
                            .collect()
                    }
                    other => panic!("invalid resolution authored value {other:?}"),
                };
                assert_eq!(
                    raw, expected,
                    "{} {:?} unread resolution",
                    case.label, block.stage
                );
            }
        }
    }
    // Check the fixture's schema/material binding before reading upload values.
    // This catches an ignored instance map even when some source defaults happen
    // to equal the requested override (both ordinary and local8 preparations).
    let overrides: serde_json::Value = serde_json::from_str(&case.override_json()).unwrap();
    assert!(
        overrides.get("constants").is_none(),
        "fixture must use the instance schema"
    );
    let constants = overrides
        .get("constantshadervalues")
        .and_then(serde_json::Value::as_object);
    let expected_count = match case.formula {
        Formula::Downsample => 4,
        Formula::Cast { .. } => 5,
        Formula::Gaussian { .. } => 1,
        Formula::BlurCombine | Formula::ShineCombine => 0,
    };
    assert_eq!(constants.map_or(0, |values| values.len()), expected_count);
    if let Some(constants) = constants {
        for (key, requested) in constants {
            let expected = if let Some(vector) = requested.as_str() {
                wlr_content::shader::model::ConstantValue::Floats(
                    vector
                        .split_whitespace()
                        .map(|value| value.parse::<f32>().unwrap())
                        .collect(),
                )
            } else {
                wlr_content::shader::model::ConstantValue::Float(requested.as_f64().unwrap() as f32)
            };
            let mut bound = 0;
            for block in &p.pipeline.uniform_blocks {
                for field in block
                    .fields
                    .iter()
                    .filter(|field| field.material.as_deref() == Some(key.as_str()))
                {
                    bound += 1;
                    assert_eq!(
                        field.value.as_ref(),
                        Some(&expected),
                        "{} {:?} {} instance override {key}",
                        case.label,
                        block.stage,
                        field.name
                    );
                }
            }
            assert!(bound > 0, "{} unbound fixture override {key}", case.label);
        }
    }
    match case.formula {
        Formula::Downsample => {
            for (name, value) in [
                ("g_NoiseAmount", 1.),
                ("g_Threshold", 0.31),
                ("g_NoiseSpeed", 0.2),
                ("g_NoiseScale", 1.),
            ] {
                assert_eq!(field(p, name), [value]);
            }
            assert_eq!(p.pipeline.combos.get("NOISE"), Some(&1));
            if case.variant == Variant::New {
                assert_eq!(p.pipeline.discovered_combos.get("MASK"), Some(&1));
            }
            let Some(noise) = p.textures.get(&2).expect("noise slot2").asset_texture() else {
                panic!("original D2 noise must be actual Asset")
            };
            assert_eq!(noise.info.storage, [16, 16]);
        }
        Formula::Cast { edges, samples } => {
            assert_eq!(p.pipeline.combos.get("EDGES"), Some(&(edges as i32)));
            assert_eq!(p.pipeline.combos.get("SAMPLES"), Some(&(samples as i32)));
            for (n, v) in [
                ("g_Length", 0.1),
                ("g_Intensity", 0.25),
                ("g_Direction", 0.),
                ("g_Speed", 0.),
            ] {
                assert_eq!(field(p, n), [v]);
            }
            assert_eq!(field(p, "g_ColorRays"), [1., 1., 1.]);
        }
        Formula::Gaussian {
            kernel, scale07, ..
        } => {
            assert_eq!(p.pipeline.combos.get("KERNEL"), Some(&(kernel as i32)));
            assert_eq!(field(p, "g_Scale"), [if scale07 { 0.7 } else { 1. }; 2]);
        }
        Formula::BlurCombine => {
            assert_eq!(p.pipeline.combos.get("COMPOSITE"), Some(&0));
            assert_eq!(p.pipeline.combos.get("COMPOSITEMONO"), Some(&0));
        }
        Formula::ShineCombine => {
            assert_eq!(p.pipeline.combos.get("BLENDMODE"), Some(&9));
            if case.variant == Variant::New {
                assert_eq!(p.pipeline.combos.get("COPYBG"), Some(&0));
            }
        }
    }
}
#[derive(Debug)]
pub struct Prepared {
    pub case: Case,
    pub scene: Scene,
    pub fixture: Fixture,
}
#[derive(Debug)]
pub struct Suite {
    pub root: PathBuf,
    pub prepared: Vec<Prepared>,
    pub deadline: Instant,
}
pub fn prepare() -> Result<Suite, String> {
    let root = PathBuf::from(
        std::env::var_os("WLR_MULTIPASS_FORMULA_OUT")
            .ok_or("fresh absolute WLR_MULTIPASS_FORMULA_OUT required")?,
    );
    if !root.is_absolute() {
        return Err("formula evidence directory must be absolute".into());
    }
    directory(&root)?;
    let env = Environment::read()?;
    let deadline = Instant::now() + Duration::from_secs(100);
    write_new(&root.join("oracle-pin.txt"),format!("oracle={ORACLE}\noperations={OPERATIONS}\ncontrolled=30scenes/34captures linear1 boundRGB1 observerAlpha255exact\nproductionLocal8=2scenes/4retainedcaptures NON_GATED_VENDOR_QUALITY_UNKNOWN\nD1_algebra_only C4_C8_helper_wrappers_NOT_COVERED transformed_L_A_NOT_COVERED\n").as_bytes())?;
    let mut inputs = Vec::new();
    for case in cases() {
        check(deadline)?;
        let fixture = Fixture::at(root.join(&case.label), &case, &env)?;
        for &time in case.times() {
            write_new(
                &fixture
                    .root
                    .join(format!("expected-reference-{}.rgba", time.as_secs())),
                &case.expected(time),
            )?;
            write_new(
                &fixture
                    .root
                    .join(format!("expected-reference-{}.sha256", time.as_secs())),
                format!("{}\n", case.expected_sha256(time)).as_bytes(),
            )?;
        }
        let pin_text = case
            .original_materials()
            .iter()
            .map(|m| format!("{:#?}", source_pins(&case, m)))
            .chain(std::iter::once(format!(
                "first-party observer: {:#?}",
                observer_pins(case.observer)
            )))
            .collect::<Vec<_>>()
            .join("\n");
        write_new(&fixture.root.join("source-pins.txt"), pin_text.as_bytes())?;
        inputs.push((case, fixture));
    }
    // All hardlinks are created before final stamps: our own additional links can
    // update ctime without changing package bytes. No links are added after this.
    for (_, f) in &mut inputs {
        f.finish_staging()?;
    }
    let mut prepared = Vec::new();
    for (case, fixture) in inputs {
        check(deadline)?;
        fixture.verify()?;
        let scene = match fixture.load(&env, deadline) {
            Ok(s) => s,
            Err(e) => {
                write_new(
                    &fixture.root.join("load-error.txt"),
                    e.to_string().as_bytes(),
                )?;
                return Err(format!("{}: {e}", case.label));
            }
        };
        fixture.verify()?;
        let plan = match verify_scene(&case, &scene) {
            Ok(plan) => plan,
            Err(error) => {
                write_new(
                    &fixture.root.join("source-binding-error.txt"),
                    error.as_bytes(),
                )?;
                return Err(error);
            }
        };
        write_new(&fixture.root.join("prepared-bindings.txt"), plan.as_bytes())?;
        prepared.push(Prepared {
            case,
            scene,
            fixture,
        });
    }
    Ok(Suite {
        root,
        prepared,
        deadline,
    })
}
