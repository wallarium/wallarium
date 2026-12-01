//! First-party native-mask proof; closed stage bytes remain appointed external inputs.
use std::{
    collections::BTreeMap,
    fs::{DirBuilder, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use wlr_content::{
    ImageEffect, Scene, SceneLoadOptions, TintMaskAmount, TintMaskSource,
    load_scene_from_resolved_with_options, resolve_project,
};

const SOURCE: [u8; 4] = [32, 96, 160, 64];
const RAW_OLD: [[u8; 4]; 6] = [
    [32, 96, 160, 255],
    [80, 80, 136, 255],
    [177, 48, 88, 255],
    [224, 32, 64, 255],
    [80, 80, 136, 255],
    [177, 48, 88, 255],
];
const RAW_STEAM: [[u8; 4]; 6] = [
    [32, 96, 160, 255],
    [56, 88, 148, 255],
    [104, 72, 124, 255],
    [128, 64, 112, 255],
    [56, 88, 148, 255],
    [104, 72, 124, 255],
];
const UNMASKED: [u8; 4] = [128, 64, 112, 255];
const GIF0: [[u8; 4]; 4] = [
    [56, 88, 148, 255],
    [56, 88, 148, 255],
    [104, 72, 124, 255],
    [104, 72, 124, 255],
];
const GIF1: [[u8; 4]; 4] = [
    [104, 72, 124, 255],
    [104, 72, 124, 255],
    [56, 88, 148, 255],
    [56, 88, 148, 255],
];
const NEAREST: [[u8; 4]; 4] = [[32, 96, 160, 255], [32, 96, 160, 255], UNMASKED, UNMASKED];
fn bytes(pixels: &[[u8; 4]]) -> Vec<u8> {
    pixels.iter().flatten().copied().collect()
}
fn difference_rgb(a: &[u8], b: &[u8]) -> u8 {
    a.iter()
        .zip(b)
        .enumerate()
        .filter(|(i, _)| i % 4 != 3)
        .map(|(_, (&a, &b))| a.abs_diff(b))
        .max()
        .unwrap_or(0)
}
// Rational independent reference, not renderer/native WGSL code. Fixtures use
// positive integer byte numerators so nearest conversion is unambiguous here.
fn rational(mask: u32, steam: bool) -> [u8; 4] {
    let denominator = if steam { 510i64 } else { 255i64 };
    let mut result = [0; 4];
    for (i, tint) in [224i64, 32, 64].into_iter().enumerate() {
        let source = i64::from(SOURCE[i]);
        let numerator = source * denominator + (tint - source) * i64::from(mask);
        result[i] = ((numerator + denominator / 2) / denominator) as u8;
    }
    result[3] = 255;
    result
}
pub fn literals() -> Result<(), String> {
    for (index, mask) in [0, 64, 192, 255, 64, 192].into_iter().enumerate() {
        if rational(mask, false) != RAW_OLD[index] || rational(mask, true) != RAW_STEAM[index] {
            return Err("literal rational mismatch".into());
        }
    }
    for (label, a, b) in [
        ("wrong mask version", bytes(&RAW_OLD), bytes(&RAW_STEAM)),
        ("wrong sampler", bytes(&GIF0), bytes(&NEAREST)),
        (
            "force LOD0",
            vec![104, 72, 124, 255],
            vec![32, 96, 160, 255],
        ),
        // Wrong final layer alpha is applied twice: weight1/4, A=.25+.6*.75.
        (
            "double alpha composite",
            vec![53, 82, 125, 204],
            vec![52, 79, 114, 179],
        ),
    ] {
        if difference_rgb(&a, &b) < 8 {
            return Err(format!("vacuous negative {label}"));
        }
    }
    for (raw, expected) in [
        (rational(64, false), [65, 78, 119, 204]),
        (rational(64, true), [53, 82, 125, 204]),
    ] {
        let clear = [50u16, 76, 102];
        let result = [
            ((u16::from(raw[0]) + clear[0]) / 2) as u8,
            ((u16::from(raw[1]) + clear[1]) / 2) as u8,
            ((u16::from(raw[2]) + clear[2]) / 2) as u8,
            204,
        ];
        if result != expected {
            return Err("independent RGBA8 destination composite literal mismatch".into());
        }
    }
    // a0: old MASK1 still uses the mask, actual MASK1 bypasses. a1:
    // both versions match. m0 bypasses and m1 selects old C / actual MIX.
    let boundaries = [
        (
            "alpha0 old vs actual",
            [80, 80, 136, 255],
            [32, 96, 160, 255],
        ),
        ("mask1 old vs actual", [224, 32, 64, 255], UNMASKED),
    ];
    for (label, a, b) in boundaries {
        if difference_rgb(&a, &b) < 8 {
            return Err(format!("vacuous {label}"));
        }
    }
    for (label, wrong) in wrong_crops() {
        if difference_rgb(&bytes(&RAW_STEAM), &wrong) < 8 {
            return Err(format!("vacuous {label}"));
        }
    }
    Ok(())
}
fn wrong_crops() -> Vec<(&'static str, Vec<u8>)> {
    let mask = mask_pixels();
    [
        ("missing-UV-crop", [1., 1.]),
        ("double-UV-crop", [0.75f64 * 0.75, (2. / 3.) * (2. / 3.)]),
    ]
    .into_iter()
    .map(|(label, scale)| {
        let mut wrong = Vec::new();
        for y in 0..2 {
            for x in 0..3 {
                let sx = (((f64::from(x) + 0.5) / 3. * scale[0] * 4.).floor() as usize).min(3);
                let sy = (((f64::from(y) + 0.5) / 2. * scale[1] * 3.).floor() as usize).min(2);
                wrong.extend(rational(u32::from(mask[(sy * 4 + sx) * 4]), true));
            }
        }
        (label, wrong)
    })
    .collect()
}
pub fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| e.to_string())
}
fn directory(path: &Path) -> Result<(), String> {
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|e| format!("{}: {e}", path.display()))
}
fn required(name: &str) -> Result<PathBuf, String> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .ok_or_else(|| format!("{name} required; no skip-success"))
}
pub fn check(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err("absolute deadline exceeded between operations; not driver interruption".into())
    } else {
        Ok(())
    }
}
#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
}
impl Stamp {
    fn read(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.mtime(),
            mtime_ns: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_ns: meta.ctime_nsec(),
        }
    }
}
struct Pin {
    path: PathBuf,
    file: File,
    stamp: Stamp,
}
impl Pin {
    fn open(path: PathBuf, executable: bool) -> Result<Self, String> {
        if !path.is_absolute() {
            return Err("appointed capability path must be absolute".into());
        }
        let file = File::open(&path).map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || (executable && meta.permissions().mode() & 0o111 == 0) {
            return Err("appointed input not a regular executable/data file".into());
        }
        Ok(Self {
            path,
            file,
            stamp: Stamp::read(&meta),
        })
    }
    fn verify(&self) -> Result<(), String> {
        if self.stamp != Stamp::read(&self.file.metadata().map_err(|e| e.to_string())?)
            || self.stamp != Stamp::read(&std::fs::metadata(&self.path).map_err(|e| e.to_string())?)
        {
            return Err("appointed worker/native shader identity changed".into());
        }
        Ok(())
    }
}
fn declared_sha(name: &str) -> Result<String, String> {
    let value =
        std::env::var(name).map_err(|_| format!("{name} external SHA256 binding required"))?;
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid {name}"));
    }
    Ok(value)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Version {
    Old,
    Steam,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Unmasked,
    Spatial,
    Composite,
    Mips,
    Raw,
    Nearest,
}
pub struct Step {
    pub time: Duration,
    pub expected: Vec<u8>,
    pub uploads: u64,
}
pub struct Case {
    pub label: String,
    pub scene: Scene,
    pub size: [u32; 2],
    pub steps: Vec<Step>,
    pub animated: bool,
}
pub struct Suite {
    pub root: PathBuf,
    pub deadline: Instant,
    pub cases: Vec<Case>,
    pins: Vec<Pin>,
}
impl Suite {
    pub fn verify(&self) -> Result<(), String> {
        for p in &self.pins {
            p.verify()?;
        }
        Ok(())
    }
}

fn tex(logical: [u32; 2], flags: u32, levels: &[([u32; 2], Vec<u8>)]) -> Vec<u8> {
    let storage = levels[0].0;
    let mut out = b"TEXV0005\0TEXI0001\0".to_vec();
    for value in [0, flags, storage[0], storage[1], logical[0], logical[1], 0] {
        out.extend(value.to_le_bytes());
    }
    out.extend(b"TEXB0001\0");
    out.extend(1u32.to_le_bytes());
    out.extend((levels.len() as u32).to_le_bytes());
    for (size, pixels) in levels {
        for value in [size[0], size[1], pixels.len() as u32] {
            out.extend(value.to_le_bytes());
        }
        out.extend(pixels);
    }
    out
}
fn mask_pixels() -> Vec<u8> {
    [0, 64, 192, 17, 255, 64, 192, 17, 17, 17, 17, 17]
        .into_iter()
        .flat_map(|r| [r, 0, 0, 255])
        .collect()
}
fn gif() -> Vec<u8> {
    let mut out = b"GIF89a\x02\0\x01\0\x80\0\0\0\0\0\xff\xff\xff".to_vec();
    out.extend(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\0\0\0");
    for row in [[0u8, 1], [1u8, 0]] {
        out.extend(b"\x21\xf9\x04\x04\x0a\0\0\0\x2c\0\0\0\0\x02\0\x01\0\0\x02");
        let mut accumulator = 0u32;
        let mut bits = 0;
        let mut packed = Vec::new();
        for code in [4, row[0], 4, row[1], 5] {
            accumulator |= u32::from(code) << bits;
            bits += 3;
            while bits >= 8 {
                packed.push(accumulator as u8);
                accumulator >>= 8;
                bits -= 8;
            }
        }
        if bits != 0 {
            packed.push(accumulator as u8);
        }
        out.push(packed.len() as u8);
        out.extend(packed);
        out.push(0);
    }
    out.push(0x3b);
    out
}
struct Fixture {
    base: PathBuf,
    preset: PathBuf,
}
fn fixture(root: &Path, label: &str, size: [u32; 2], kind: Kind) -> Result<Fixture, String> {
    let root = root.join(label);
    directory(&root)?;
    let base = root.join("base");
    let preset = root.join("preset");
    directory(&base)?;
    directory(&preset)?;
    for path in ["models", "materials", "shaders", "effects"] {
        directory(&base.join(path))?;
    }
    directory(&base.join("materials/util"))?;
    directory(&base.join("effects/tint"))?;
    directory(&preset.join("files"))?;
    write(&base.join("project.json"),br#"{"type":"scene","file":"scene.json","general":{"properties":{"mask":{"type":"scenetexture","value":""}}}}"#)?;
    let preset_json = if kind == Kind::Raw {
        br#"{"dependency":"base","preset":{"mask":"files/mask.bin"}}"#.as_slice()
    } else {
        br#"{"dependency":"base","preset":{}}"#.as_slice()
    };
    write(&preset.join("project.json"), preset_json)?;
    write(&preset.join("files/mask.bin"), &gif())?;
    write(
        &base.join("models/image.json"),
        br#"{"material":"materials/image.json"}"#,
    )?;
    let blending = if kind == Kind::Composite {
        "translucent"
    } else {
        "normal"
    };
    write(&base.join("materials/image.json"),format!(r#"{{"passes":[{{"shader":"genericimage2","textures":["base"],"blending":"{blending}"}}]}}"#).as_bytes())?;
    write(
        &base.join("shaders/genericimage2.vert"),
        include_bytes!("../../../wlr-content/tests/fixtures/genericimage2.vert"),
    )?;
    write(
        &base.join("shaders/genericimage2.frag"),
        include_bytes!("../../../wlr-content/tests/fixtures/genericimage2.frag"),
    )?;
    write(
        &base.join("materials/base.tex"),
        &tex(
            size,
            3,
            &[(size, SOURCE.repeat((size[0] * size[1]) as usize))],
        ),
    )?;
    write(
        &base.join("effects/tint/effect.json"),
        br#"{"passes":[{"material":"materials/tint.json"}]}"#,
    )?;
    let bindings = match kind {
        Kind::Raw => r#", "usertextures":[null,"mask"]"#,
        Kind::Unmasked => r#", "textures":[null,"never-read-inactive"]"#,
        _ => r#", "textures":[null,"mask"]"#,
    };
    write(&base.join("materials/tint.json"),format!(r#"{{"passes":[{{"shader":"effects/tint","blending":"normal","depthtest":"disabled","depthwrite":"disabled","cullmode":"nocull"{bindings}}}]}}"#).as_bytes())?;
    let mask = match kind {
        Kind::Spatial => tex([3, 2], 3, &[([4, 3], mask_pixels())]),
        Kind::Mips => tex(
            [4, 4],
            3,
            &[
                ([4, 4], [0, 0, 0, 255].repeat(16)),
                ([2, 2], [64, 0, 0, 255].repeat(4)),
                ([1, 1], vec![192, 0, 0, 255]),
            ],
        ),
        Kind::Nearest => tex([2, 1], 3, &[([2, 1], vec![0, 0, 0, 255, 255, 0, 0, 255])]),
        _ => tex([1, 1], 3, &[([1, 1], vec![64, 0, 0, 255])]),
    };
    write(&base.join("materials/mask.tex"), &mask)?;
    write(
        &base.join("materials/util/white.tex"),
        &tex([1, 1], 3, &[([1, 1], vec![255; 4])]),
    )?;
    let mask = if kind == Kind::Unmasked { 0 } else { 1 };
    let alpha = if kind == Kind::Composite { 0.5 } else { 1. };
    write(&base.join("scene.json"),format!(r#"{{"general":{{"orthogonalprojection":{{"width":{},"height":{}}}}},"objects":[{{"image":"models/image.json","origin":[{},{},0],"size":[{},{}],"alpha":{alpha},"effects":[{{"file":"effects/tint/effect.json","passes":[{{"combos":{{"BLENDMODE":0,"MASK":{mask}}},"constantshadervalues":{{"color":"0.8784313725490196 0.12549019607843137 0.25098039215686274","alpha":0.5}}}}]}}]}}]}}"#,size[0],size[1],f64::from(size[0])/2.,f64::from(size[1])/2.,size[0],size[1]).as_bytes())?;
    Ok(Fixture { base, preset })
}
fn load(
    fixture: &Fixture,
    shared: &Path,
    worker: &Path,
    deadline: Instant,
) -> Result<Scene, String> {
    check(deadline)?;
    let project = resolve_project(
        &fixture.preset,
        &BTreeMap::from([("base".into(), fixture.base.clone())]),
    )
    .map_err(|e| e.to_string())?;
    load_scene_from_resolved_with_options(
        &project,
        Some(shared),
        &SceneLoadOptions {
            shader_host: &wlr_shader_worker::ShaderWorkerLauncher::new(worker),
            deadline,
            cancel: &|| false,
        },
    )
    .map_err(|e| e.to_string())
}
fn rewrite(path: &Path, from: &str, to: &str) -> Result<(), String> {
    let value = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    if !value.contains(from) {
        return Err(format!("fixture rewrite did not match: {from}"));
    }
    std::fs::write(path, value.replace(from, to)).map_err(|e| e.to_string())
}
fn reject(
    root: &Path,
    label: &str,
    shared: &Path,
    worker: &Path,
    deadline: Instant,
    mutate: impl FnOnce(&Fixture) -> Result<(), String>,
    needle: &str,
) -> Result<(), String> {
    let fixture = fixture(root, label, [1, 1], Kind::Composite)?;
    mutate(&fixture)?;
    let result = load(&fixture, shared, worker, deadline);
    let error = match result {
        Ok(_) => return Err(format!("negative admitted {label}")),
        Err(error) => error,
    };
    write(
        &root.join(format!("{label}.rejection.txt")),
        error.as_bytes(),
    )?;
    if !error.contains(needle) {
        return Err(format!("wrong refusal {label}: {error}"));
    }
    Ok(())
}
fn validate(scene: &Scene, version: Version, kind: Kind) -> Result<(), String> {
    let Some(ImageEffect::Tint(tint)) = scene.images.first().and_then(|i| i.effects.first()) else {
        return Err("missing public Tint".into());
    };
    let expected = if version == Version::Old {
        TintMaskAmount::ReplaceAlpha
    } else {
        TintMaskAmount::MultiplyAlpha
    };
    if kind == Kind::Unmasked {
        if tint.mask.is_some() {
            return Err("inactive mask retained".into());
        }
    } else {
        let mask = tint.mask.as_ref().ok_or("missing active mask")?;
        if mask.amount != expected {
            return Err("wrong source-selected formula".into());
        }
        match (&mask.source, kind) {
            (TintMaskSource::Raw(source), Kind::Raw)
                if source.frame_count() == 2 && source.extent() == [2, 1] => {}
            (TintMaskSource::Asset(texture), Kind::Mips) if texture.mips.len() == 3 => {}
            (TintMaskSource::Asset(texture), Kind::Spatial)
                if texture.info.logical == [3, 2] && texture.info.storage == [4, 3] => {}
            (TintMaskSource::Asset(_), Kind::Composite | Kind::Nearest) => {}
            _ => return Err("wrong typed mask metadata".into()),
        }
    }
    Ok(())
}

pub fn prepare() -> Result<Suite, String> {
    let start = Instant::now();
    let prep = start + Duration::from_secs(90);
    let deadline = start + Duration::from_secs(120);
    let root = required("WLR_TINT_EVIDENCE")?;
    directory(&root)?;
    let worker = Pin::open(required("WLR_SHADER_WORKER")?, true)?;
    let old = required("WLR_TINT_OLD_ASSETS")?;
    let steam = required("WLR_TINT_STEAM_ASSETS")?;
    let mut pins = vec![worker];
    for shared in [&old, &steam] {
        if !shared.is_absolute() {
            return Err("shared root must be exact absolute capability".into());
        }
        pins.push(Pin::open(shared.join("shaders/effects/tint.vert"), false)?);
        pins.push(Pin::open(shared.join("shaders/effects/tint.frag"), false)?);
    }
    let mut binding = String::from(
        "External SHA verification required; in-process held/path stamps verify unchanged identity. No sibling/PATH selection; native source guards enabled.\n",
    );
    for key in [
        "WLR_TINT_SOURCE_SHA256",
        "WLR_TINT_TEST_ELF_SHA256",
        "WLR_TINT_WORKER_SHA256",
        "WLR_TINT_VERTEX_SHA256",
        "WLR_TINT_OLD_FRAGMENT_SHA256",
        "WLR_TINT_STEAM_FRAGMENT_SHA256",
    ] {
        let value = declared_sha(key)?;
        let expected = match key {
            "WLR_TINT_VERTEX_SHA256" => {
                Some("62b2f5853fc565d706c1b6c789981385254f8195e0e1579c3d737796b41ddf2a")
            }
            "WLR_TINT_OLD_FRAGMENT_SHA256" => {
                Some("98f97e9e9ed0c22e2216ccdfb50012274f7e9c944a9ea014eaddc45d606ea63a")
            }
            "WLR_TINT_STEAM_FRAGMENT_SHA256" => {
                Some("02b9397cec32de6f0d8caa2e1af7c07510752d474bd64048c9d78f55926973f1")
            }
            _ => None,
        };
        if expected.is_some_and(|known| known != value) {
            return Err(format!("wrong declared capability {key}"));
        }
        binding.push_str(&format!("{key}={value}\n"));
    }
    for pin in &pins {
        binding.push_str(&format!("{} {:?}\n", pin.path.display(), pin.stamp));
        pin.verify()?;
    }
    write(&root.join("binding.txt"), binding.as_bytes())?;
    literals()?;
    write(&root.join("version-negative.old.rgba"), &bytes(&RAW_OLD))?;
    write(
        &root.join("version-negative.steam.rgba"),
        &bytes(&RAW_STEAM),
    )?;
    write(
        &root.join("sampler-negative.repeat-linear.rgba"),
        &bytes(&GIF0),
    )?;
    write(
        &root.join("sampler-negative.clamp-nearest.rgba"),
        &bytes(&NEAREST),
    )?;
    write(
        &root.join("mip-negative.forcedLOD0.rgba"),
        &[32, 96, 160, 255],
    )?;
    for (label, wrong) in wrong_crops() {
        write(&root.join(format!("{label}.wrong.rgba")), &wrong)?;
    }
    write(
        &root.join("composite-double-alpha.wrong.rgba"),
        &[52, 79, 114, 179],
    )?;
    let worker_path = &pins[0].path;
    let mut cases = Vec::new();
    for (label, version, kind, size) in [
        ("old-unmasked", Version::Old, Kind::Unmasked, [1, 1]),
        ("steam-unmasked", Version::Steam, Kind::Unmasked, [1, 1]),
        ("old-padded-mask", Version::Old, Kind::Spatial, [3, 2]),
        ("steam-padded-mask", Version::Steam, Kind::Spatial, [3, 2]),
        (
            "old-typed-clear-composite",
            Version::Old,
            Kind::Composite,
            [1, 1],
        ),
        (
            "steam-typed-clear-composite",
            Version::Steam,
            Kind::Composite,
            [1, 1],
        ),
        ("steam-mask-mips", Version::Steam, Kind::Mips, [1, 1]),
        ("steam-raw-mask-clock", Version::Steam, Kind::Raw, [4, 1]),
        ("steam-clamp-nearest", Version::Steam, Kind::Nearest, [4, 1]),
    ] {
        check(prep)?;
        for pin in &pins {
            pin.verify()?;
        }
        let fixture = fixture(&root, label, size, kind)?;
        let shared = if version == Version::Old {
            &old
        } else {
            &steam
        };
        let mut scene = load(&fixture, shared, worker_path, prep)?;
        validate(&scene, version, kind)?;
        if kind == Kind::Composite {
            // JSON loader intentionally supplies alpha1. This ONLY changes the
            // typed public clear value for the labeled alpha integration case.
            scene.clear_color = [50. / 255., 76. / 255., 102. / 255., 0.6];
        }
        let steps = if kind == Kind::Raw {
            [
                (0, bytes(&GIF0), 2),
                (125, bytes(&GIF1), 3),
                (125, bytes(&GIF1), 3),
                (0, bytes(&GIF0), 4),
            ]
            .into_iter()
            .map(|(time, expected, uploads)| Step {
                time: Duration::from_millis(time),
                expected,
                uploads,
            })
            .collect()
        } else {
            let expected = match kind {
                Kind::Unmasked => UNMASKED.to_vec(),
                Kind::Spatial => bytes(if version == Version::Old {
                    &RAW_OLD
                } else {
                    &RAW_STEAM
                }),
                Kind::Composite => {
                    if version == Version::Old {
                        vec![65, 78, 119, 204]
                    } else {
                        vec![53, 82, 125, 204]
                    }
                }
                Kind::Mips => vec![104, 72, 124, 255],
                Kind::Nearest => bytes(&NEAREST),
                Kind::Raw => unreachable!(),
            };
            vec![Step {
                time: Duration::ZERO,
                expected,
                uploads: if kind == Kind::Unmasked {
                    1
                } else if kind == Kind::Mips {
                    4
                } else {
                    2
                },
            }]
        };
        for (index, step) in steps.iter().enumerate() {
            write(
                &root.join(format!("{label}-{index}.expected.rgba")),
                &step.expected,
            )?;
        }
        cases.push(Case {
            label: label.into(),
            scene,
            size,
            steps,
            animated: kind == Kind::Raw,
        });
    }
    // No worker is executed by these native-only fixtures. Exact trusted worker
    // pin is still supplied to the public loader; mixed authored proof remains
    // a separate unchanged5-load/10-request appointment.
    reject(
        &root,
        "unknown-combo",
        &steam,
        worker_path,
        prep,
        |f| rewrite(&f.base.join("scene.json"), "\"MASK\":1", "\"UNKNOWN\":0"),
        "tint combo UNKNOWN",
    )?;
    reject(
        &root,
        "bad-mask-combo",
        &steam,
        worker_path,
        prep,
        |f| rewrite(&f.base.join("scene.json"), "\"MASK\":1", "\"MASK\":2"),
        "MASK must",
    )?;
    reject(
        &root,
        "bad-blend-combo",
        &steam,
        worker_path,
        prep,
        |f| {
            rewrite(
                &f.base.join("scene.json"),
                "\"BLENDMODE\":0",
                "\"BLENDMODE\":33",
            )
        },
        "tint blend mode",
    )?;
    reject(
        &root,
        "missing-active-mask",
        &steam,
        worker_path,
        prep,
        |f| {
            rewrite(
                &f.base.join("materials/tint.json"),
                ", \"textures\":[null,\"mask\"]",
                "",
            )
        },
        "no binding or default",
    )?;
    reject(
        &root,
        "slot-zero-override",
        &steam,
        worker_path,
        prep,
        |f| {
            rewrite(
                &f.base.join("materials/tint.json"),
                "[null,\"mask\"]",
                "[\"mask\"]",
            )
        },
        "only auxiliary texture slot one",
    )?;
    reject(
        &root,
        "slot-two-override",
        &steam,
        worker_path,
        prep,
        |f| {
            rewrite(
                &f.base.join("materials/tint.json"),
                "[null,\"mask\"]",
                "[null,null,\"mask\"]",
            )
        },
        "only auxiliary texture slot one",
    )?;
    reject(
        &root,
        "framebuffer-mask",
        &steam,
        worker_path,
        prep,
        |f| {
            rewrite(
                &f.base.join("materials/tint.json"),
                "[null,\"mask\"]",
                "[null,\"_rt_custom\"]",
            )
        },
        "framebuffer alias",
    )?;
    reject(
        &root,
        "custom-library-override",
        &steam,
        worker_path,
        prep,
        |f| {
            write(
                &f.base.join("shaders/common_blending.h"),
                b"#define BlendNormal(A,B) A\n",
            )
        },
        "dependency override",
    )?;
    for (label, extension) in [("unknown-fragment", "frag"), ("unknown-vertex", "vert")] {
        reject(
            &root,
            label,
            &steam,
            worker_path,
            prep,
            |f| {
                directory(&f.base.join("shaders/effects"))?;
                let source = steam.join(format!("shaders/effects/tint.{extension}"));
                let metadata = std::fs::metadata(&source).map_err(|e| e.to_string())?;
                if metadata.len() > 4096 {
                    return Err("native stage exceeds bounded mutation slice".into());
                }
                let mut value = std::fs::read(source).map_err(|e| e.to_string())?;
                value.extend(b"\n// firstparty deliberate unknown-source mutation\n");
                write(
                    &f.base.join(format!("shaders/effects/tint.{extension}")),
                    &value,
                )
            },
            "modified shader has no native implementation",
        )?;
    }
    reject(
        &root,
        "malformed-mask-bytes",
        &steam,
        worker_path,
        prep,
        |f| std::fs::write(f.base.join("materials/mask.tex"), b"bad").map_err(|e| e.to_string()),
        "invalid content",
    )?;
    reject(
        &root,
        "oversized-mask-before-allocation",
        &steam,
        worker_path,
        prep,
        |f| {
            let mut value = tex([16385, 1], 3, &[([16385, 1], vec![0; 4])]);
            // Header, not a large allocation: decoder must reject its dimensions.
            value.truncate(64);
            std::fs::write(f.base.join("materials/mask.tex"), value).map_err(|e| e.to_string())
        },
        "exceed limits",
    )?;
    reject(
        &root,
        "package-library-override",
        &steam,
        worker_path,
        prep,
        |f| {
            let name = b"shaders/common_blending.h";
            let payload = b"#define BlendNormal(A,B) A\n";
            let mut package = 8u32.to_le_bytes().to_vec();
            package.extend(b"PKGV0003");
            package.extend(1u32.to_le_bytes());
            package.extend((name.len() as u32).to_le_bytes());
            package.extend(name);
            package.extend(0u32.to_le_bytes());
            package.extend((payload.len() as u32).to_le_bytes());
            package.extend(payload);
            write(&f.base.join("scene.pkg"), &package)
        },
        "dependency override",
    )?;
    reject(
        &root,
        "decoded-budget-before-allocation",
        &steam,
        worker_path,
        prep,
        |f| {
            let value = tex([8000, 8000], 3, &[([8000, 8000], vec![0; 4])]);
            std::fs::write(f.base.join("materials/mask.tex"), value).map_err(|e| e.to_string())
        },
        "decoded image exceeds byte limit",
    )?;
    reject(
        &root,
        "mask-alias",
        &steam,
        worker_path,
        prep,
        |f| {
            rewrite(
                &f.base.join("materials/tint.json"),
                "[null,\"mask\"]",
                "[null,\"_alias_previous\"]",
            )
        },
        "framebuffer alias",
    )?;
    reject(
        &root,
        "instance-state-override",
        &steam,
        worker_path,
        prep,
        |f| {
            rewrite(
                &f.base.join("scene.json"),
                "\"passes\":[{\"combos\":",
                "\"passes\":[{\"blending\":\"additive\",\"combos\":",
            )
        },
        "instance blending override",
    )?;
    // Positive inactive/disabled paths point to an absent asset, so accidentally
    // decoding/retaining it fails. No duplicate render-case/capture is added.
    let disabled = fixture(&root, "disabled-no-mask-io", [1, 1], Kind::Composite)?;
    rewrite(
        &disabled.base.join("materials/tint.json"),
        "[null,\"mask\"]",
        "[null,\"missing-active-if-enabled\"]",
    )?;
    rewrite(
        &disabled.base.join("scene.json"),
        "\"file\":\"effects/tint/effect.json\"",
        "\"file\":\"effects/tint/effect.json\",\"visible\":false",
    )?;
    let disabled = load(&disabled, &steam, worker_path, prep)?;
    if !matches!(&disabled.images[0].effects[0],ImageEffect::Tint(t) if !t.enabled&&t.mask.is_none())
    {
        return Err("disabled mask retained".into());
    }
    let old_default = fixture(&root, "old-default-white", [1, 1], Kind::Composite)?;
    rewrite(
        &old_default.base.join("materials/tint.json"),
        ", \"textures\":[null,\"mask\"]",
        "",
    )?;
    let old_default = load(&old_default, &old, worker_path, prep)?;
    if !matches!(&old_default.images[0].effects[0],ImageEffect::Tint(t) if matches!(t.mask.as_ref().map(|m|&m.source),Some(TintMaskSource::Asset(_))))
    {
        return Err("old default not resolved".into());
    }
    // Explicit MASK0 overrides a material MASK1; material alpha/color are replaced
    // only where the instance supplies them, without changing slot authority.
    let inference = fixture(&root, "inferred-mask-precedence", [1, 1], Kind::Composite)?;
    rewrite(&inference.base.join("scene.json"), ",\"MASK\":1", "")?;
    validate(
        &load(&inference, &steam, worker_path, prep)?,
        Version::Steam,
        Kind::Composite,
    )?;
    let override_fixture = fixture(
        &root,
        "instance-slot-one-overrides-material",
        [1, 1],
        Kind::Composite,
    )?;
    write(
        &override_fixture.base.join("materials/other.tex"),
        &tex([1, 1], 3, &[([1, 1], vec![192, 0, 0, 255])]),
    )?;
    rewrite(
        &override_fixture.base.join("scene.json"),
        "\"passes\":[{\"combos\":",
        "\"passes\":[{\"textures\":[null,\"other\"],\"combos\":",
    )?;
    let overridden = load(&override_fixture, &steam, worker_path, prep)?;
    if !matches!(&overridden.images[0].effects[0],ImageEffect::Tint(t) if matches!(t.mask.as_ref().map(|m|&m.source),Some(TintMaskSource::Asset(tex)) if tex.mips[0].bytes[0]==192))
    {
        return Err("instance mask precedence lost".into());
    }
    let empty = fixture(
        &root,
        "empty-import-retains-material-mask",
        [1, 1],
        Kind::Composite,
    )?;
    rewrite(
        &empty.base.join("scene.json"),
        "\"passes\":[{\"combos\":",
        "\"passes\":[{\"usertextures\":[null,\"mask\"],\"combos\":",
    )?;
    validate(
        &load(&empty, &steam, worker_path, prep)?,
        Version::Steam,
        Kind::Composite,
    )?;
    let explicit_zero = fixture(
        &root,
        "instance-zero-over-material-one",
        [1, 1],
        Kind::Unmasked,
    )?;
    rewrite(
        &explicit_zero.base.join("materials/tint.json"),
        "\"shader\":\"effects/tint\"",
        "\"combos\":{\"MASK\":1},\"shader\":\"effects/tint\"",
    )?;
    validate(
        &load(&explicit_zero, &steam, worker_path, prep)?,
        Version::Steam,
        Kind::Unmasked,
    )?;
    let cancelled = fixture(&root, "cancel-and-deadline", [1, 1], Kind::Composite)?;
    let resolved = resolve_project(
        &cancelled.preset,
        &BTreeMap::from([("base".into(), cancelled.base.clone())]),
    )
    .map_err(|e| e.to_string())?;
    for (label, cancel, deadline) in [("cancel", true, prep), ("deadline", false, Instant::now())] {
        let result = load_scene_from_resolved_with_options(
            &resolved,
            Some(&steam),
            &SceneLoadOptions {
                shader_host: &wlr_shader_worker::ShaderWorkerLauncher::new(worker_path),
                deadline,
                cancel: &|| cancel,
            },
        );
        let error = match result {
            Ok(_) => return Err(format!("{label} ignored")),
            Err(error) => error.to_string(),
        };
        write(
            &root.join(format!("{label}.rejection.txt")),
            error.as_bytes(),
        )?;
        if !error.contains(label) {
            return Err(format!("wrong {label} error: {error}"));
        }
    }
    for pin in &pins {
        pin.verify()?;
    }
    write(&root.join("prepared.txt"),b"native-only public preparations9 GPUcases/12captures +CPU negative/precedence cases; expected_shader_worker_requests=0; existingmixed5loads10requestsunchanged; literalpositives/negativesfrozenbeforeGPU; typedclearalphaonly2compositecases; noApppause/Windowsclaim\n")?;
    Ok(Suite {
        root,
        deadline,
        cases,
        pins,
    })
}
