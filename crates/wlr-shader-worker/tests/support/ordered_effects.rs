//! Shared first-party fixtures and independent literal oracles. Native Tint source
//! stays external: the real loader's pinned identity checks are never bypassed.
use std::{
    collections::BTreeMap,
    fs::{DirBuilder, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use wlr_content::{
    AuthoredPass, DecodedImage, ImageEffect, ImageSource, PassTexture, Scene, SceneLoadOptions,
    SourceCopy, TextureAddress, TextureFilter, TextureInfo, TextureSampling,
    load_scene_from_resolved_with_options, resolve_project,
};

pub const EXTENT: [u32; 2] = [7, 5];
const STORAGE: [u32; 2] = [11, 9];
const PAD: [u8; 4] = [251, 3, 241, 255];
const SOURCE: [[u8; 4]; 3] = [
    [63, 127, 191, 255],
    [191, 63, 127, 255],
    [127, 191, 63, 255],
];
const NATIVE_FIRST: [[u8; 4]; 3] = [
    [223, 141, 57, 255],
    [191, 109, 121, 255],
    [159, 173, 89, 255],
];
const AUTHORED_FIRST: [[u8; 4]; 3] = [
    [54, 122, 188, 255],
    [86, 106, 172, 255],
    [70, 138, 156, 255],
];
const WRONG_NATIVE_FIRST: [[u8; 4]; 3] = [
    [121, 141, 159, 255],
    [89, 109, 223, 255],
    [57, 173, 191, 255],
];
const WRONG_AUTHORED_FIRST: [[u8; 4]; 3] =
    [[54, 96, 137, 255], [86, 80, 121, 255], [70, 112, 105, 255]];
const RESET_NATIVE_FIRST: [[u8; 4]; 3] = [
    [191, 127, 63, 255],
    [127, 63, 191, 255],
    [63, 191, 127, 255],
];
const RESET_AUTHORED_FIRST: [[u8; 4]; 3] = [
    [57, 141, 223, 255],
    [121, 109, 191, 255],
    [89, 173, 159, 255],
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    NativeFirst,
    AuthoredFirst,
}
impl Order {
    fn label(self) -> &'static str {
        match self {
            Self::NativeFirst => "native-first",
            Self::AuthoredFirst => "authored-first",
        }
    }
}
fn pixels(table: &[[u8; 4]; 3]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for y in 0..5 {
        for x in 0..7 {
            bytes.extend(table[((x + 2 * y) % 3) as usize]);
        }
    }
    bytes
}
pub fn expected(order: Order) -> Vec<u8> {
    pixels(match order {
        Order::NativeFirst => &NATIVE_FIRST,
        Order::AuthoredFirst => &AUTHORED_FIRST,
    })
}
pub fn difference(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0)
}

// The positive oracle is ONLY the literal tables above. This independent f64
// reference produces predeclared wrong-UV witnesses, never fitted expectations.
fn sample(bytes: &[u8], size: [u32; 2], uv: [f64; 2]) -> [u8; 4] {
    let p = std::array::from_fn::<_, 2, _>(|i| uv[i] * f64::from(size[i]) - 0.5);
    let floor = p.map(|v| v.floor() as i32);
    let f = p.map(|v| v - v.floor());
    let mut out = [0.; 4];
    for (dx, dy, w) in [
        (0, 0, (1. - f[0]) * (1. - f[1])),
        (1, 0, f[0] * (1. - f[1])),
        (0, 1, (1. - f[0]) * f[1]),
        (1, 1, f[0] * f[1]),
    ] {
        let x = (floor[0] + dx).clamp(0, size[0] as i32 - 1) as u32;
        let y = (floor[1] + dy).clamp(0, size[1] as i32 - 1) as u32;
        let offset = ((y * size[0] + x) * 4) as usize;
        for (c, channel) in out.iter_mut().enumerate() {
            *channel += f64::from(bytes[offset + c]) * w;
        }
    }
    out.map(|v| v.round() as u8)
}
fn tint(p: [u8; 4]) -> [u8; 4] {
    [
        ((f64::from(p[0]) + 51.) / 2.).round() as u8,
        ((f64::from(p[1]) + 155.) / 2.).round() as u8,
        ((f64::from(p[2]) + 255.) / 2.).round() as u8,
        255,
    ]
}
fn authored(p: [u8; 4], order: Order) -> [u8; 4] {
    match order {
        Order::NativeFirst => [p[2], p[1], p[0], 255],
        Order::AuthoredFirst => {
            let mut result = p.map(|v| ((f64::from(v) + 51.) / 2.).round() as u8);
            result[3] = 255;
            result
        }
    }
}
fn padded_bytes() -> Vec<u8> {
    let logical = pixels(&SOURCE);
    let mut bytes = PAD.repeat((STORAGE[0] * STORAGE[1]) as usize);
    for y in 0..5 {
        let src = (y * 7 * 4) as usize;
        let dst = (y * 11 * 4) as usize;
        bytes[dst..dst + 28].copy_from_slice(&logical[src..src + 28]);
    }
    bytes
}
pub fn negative_buffers(order: Order) -> Vec<(&'static str, Vec<u8>)> {
    let reverse = pixels(match order {
        Order::NativeFirst => &WRONG_NATIVE_FIRST,
        Order::AuthoredFirst => &WRONG_AUTHORED_FIRST,
    });
    let reset = pixels(match order {
        Order::NativeFirst => &RESET_NATIVE_FIRST,
        Order::AuthoredFirst => &RESET_AUTHORED_FIRST,
    });
    let source = pixels(&SOURCE);
    let padded = padded_bytes();
    let mut full_uv = Vec::new();
    let mut double_crop = Vec::new();
    let native_intermediate: Vec<u8> = source
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| tint(*p))
        .collect();
    for y in 0..5 {
        for x in 0..7 {
            let uv = [(f64::from(x) + 0.5) / 7., (f64::from(y) + 0.5) / 5.];
            let wrong = sample(&padded, STORAGE, uv);
            full_uv.extend(match order {
                Order::NativeFirst => authored(tint(wrong), order),
                Order::AuthoredFirst => tint(authored(wrong, order)),
            });
            let wrong_uv = [uv[0] * 7. / 11., uv[1] * 5. / 9.];
            double_crop.extend(match order {
                Order::NativeFirst => {
                    authored(sample(&native_intermediate, EXTENT, wrong_uv), order)
                }
                Order::AuthoredFirst => tint(authored(sample(&source, EXTENT, wrong_uv), order)),
            });
        }
    }
    vec![
        ("reversed-order", reverse),
        ("reset-original", reset),
        ("full-padded-uv", full_uv),
        ("wrong-current-resolution-double-crop", double_crop),
    ]
}
pub fn validate_literal_controls() -> Result<(), String> {
    for order in [Order::NativeFirst, Order::AuthoredFirst] {
        let reference = expected(order);
        if reference.len() != 140 || !reference.as_chunks::<4>().0.iter().all(|p| p[3] == 255) {
            return Err("literal extent/alpha".into());
        }
        for (label, wrong) in negative_buffers(order) {
            if difference(&reference, &wrong) < 8 {
                return Err(format!("vacuous {order:?} {label}"));
            }
        }
    }
    Ok(())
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

pub struct Case {
    pub label: String,
    pub scene: Scene,
    pub expected: Vec<u8>,
}
pub struct Suite {
    pub root: PathBuf,
    pub deadline: Instant,
    pub cases: Vec<Case>,
    worker: Pin,
    native: [Pin; 2],
}
impl Suite {
    pub fn verify(&self) -> Result<(), String> {
        self.worker.verify()?;
        for pin in &self.native {
            pin.verify()?;
        }
        Ok(())
    }
}
fn gif() -> Vec<u8> {
    let mut data = b"GIF89a\x07\0\x05\0\xf2\0\0".to_vec();
    for p in [
        [0, 0, 0],
        [63, 127, 191],
        [191, 63, 127],
        [127, 191, 63],
        [251, 3, 241],
        [255, 255, 255],
        [0, 0, 0],
        [0, 0, 0],
    ] {
        data.extend(p);
    }
    data.extend_from_slice(b"\x21\xf9\x04\x04\x0a\0\0\0\x2c\0\0\0\0\x07\0\x05\0\0\x03");
    let mut codes = Vec::new();
    for y in 0..5 {
        for x in 0..7 {
            codes.extend([8u8, 1 + ((x + 2 * y) % 3) as u8]);
        }
    }
    codes.push(9);
    let mut packed = Vec::new();
    for pair in codes.chunks(2) {
        packed.push(pair[0] | (pair.get(1).copied().unwrap_or(0) << 4));
    }
    data.push(packed.len() as u8);
    data.extend(packed);
    data.extend([0, 0x3b]);
    data
}
const VERTEX:&[u8]=b"attribute vec3 a_Position;\nattribute vec2 a_TexCoord;\nvarying vec2 uv;\nvoid main(){uv=a_TexCoord;gl_Position=vec4(a_Position,1.0);}\n";
fn fixture(
    root: &Path,
    label: &str,
    order: Order,
    legacy: bool,
) -> Result<(PathBuf, PathBuf), String> {
    let dir = root.join(label);
    directory(&dir)?;
    let base = dir.join("base");
    let preset = dir.join("preset");
    directory(&base)?;
    directory(&preset)?;
    for dir in ["models", "materials", "shaders", "effects"] {
        directory(&base.join(dir))?;
    }
    directory(&base.join("effects/tint"))?;
    directory(&preset.join("files"))?;
    write(&base.join("project.json"),br#"{"type":"scene","file":"scene.json","general":{"properties":{"picture":{"type":"scenetexture","value":""}}}}"#)?;
    write(
        &preset.join("project.json"),
        br#"{"dependency":"base","preset":{"picture":"files/pattern.bin"}}"#,
    )?;
    write(&preset.join("files/pattern.bin"), &gif())?;
    write(
        &base.join("models/image.json"),
        br#"{"material":"materials/image.json","width":7,"height":5}"#,
    )?;
    write(&base.join("materials/image.json"),br#"{"passes":[{"shader":"genericimage2","textures":["missing-unused-TEX"],"usertextures":["picture"]}]}"#)?;
    write(
        &base.join("shaders/genericimage2.vert"),
        include_bytes!("../../../wlr-content/tests/fixtures/genericimage2.vert"),
    )?;
    write(
        &base.join("shaders/genericimage2.frag"),
        include_bytes!("../../../wlr-content/tests/fixtures/genericimage2.frag"),
    )?;
    write(
        &base.join("effects/tint/effect.json"),
        br#"{"passes":[{"material":"materials/tint.json"}]}"#,
    )?;
    write(&base.join("materials/tint.json"),br#"{"passes":[{"shader":"effects/tint","blending":"normal","depthtest":"disabled","depthwrite":"disabled","cullmode":"nocull"}]}"#)?;
    write(
        &base.join("effects/renamed.json"),
        br#"{"passes":[{"material":"materials/renamed.json"}]}"#,
    )?;
    write(&base.join("materials/renamed.json"),br#"{"passes":[{"shader":"unregistered_order_program","blending":"normal","depthtest":"disabled","depthwrite":"disabled","cullmode":"nocull"}]}"#)?;
    write(
        &base.join("shaders/unregistered_order_program.vert"),
        VERTEX,
    )?;
    let metadata = if legacy {
        " // {\"default\":\"999 999 999 999\"}"
    } else {
        ""
    };
    let body = match order {
        Order::NativeFirst => "vec4(c.bgr,c.a)",
        Order::AuthoredFirst => "vec4(c.rgb*0.5+vec3(0.1),c.a)",
    };
    let fragment = format!(
        "uniform sampler2D g_Texture0;\nuniform vec4 g_Texture0Resolution;{metadata}\nvarying vec2 uv;\nvoid main(){{vec4 c=texSample2D(g_Texture0,uv*g_Texture0Resolution.zw/g_Texture0Resolution.xy);gl_FragColor={body};}}\n"
    );
    write(
        &base.join("shaders/unregistered_order_program.frag"),
        fragment.as_bytes(),
    )?;
    let disabled = r#"{"file":"effects/tint/effect.json","visible":false,"passes":[{"combos":{"BLENDMODE":0},"constantshadervalues":{"color":"0 1 0","alpha":1}}]}"#;
    let native = r#"{"file":"effects/tint/effect.json","passes":[{"combos":{"BLENDMODE":0},"constantshadervalues":{"color":"0.2 0.60784313725490196 1","alpha":0.5}}]}"#;
    let authored = r#"{"file":"effects/renamed.json","passes":[{}]}"#;
    let effects = match order {
        Order::NativeFirst => format!("{disabled},{native},{authored}"),
        Order::AuthoredFirst => format!("{authored},{disabled},{native}"),
    };
    write(&base.join("scene.json"),format!("{{\"general\":{{\"orthogonalprojection\":{{\"width\":7,\"height\":5}}}},\"objects\":[{{\"image\":\"models/image.json\",\"origin\":[3.5,2.5,0],\"size\":[7,5],\"effects\":[{effects}]}}]}}").as_bytes())?;
    Ok((base, preset))
}
fn pass(scene: &Scene) -> Result<&AuthoredPass, String> {
    scene.images[0]
        .effects
        .iter()
        .find_map(|e| match e {
            ImageEffect::AuthoredPass(p) => Some(&**p),
            _ => None,
        })
        .ok_or_else(|| "missing authored pass".into())
}
fn validate(scene: &Scene, order: Order, legacy: bool) -> Result<[f32; 4], String> {
    if scene.images.len() != 1 || scene.images[0].effects.len() != 3 {
        return Err("loader changed image/effect count".into());
    }
    let effects = &scene.images[0].effects;
    let expected = match order {
        Order::NativeFirst => [0u8, 1, 2],
        Order::AuthoredFirst => [2, 0, 1],
    };
    for (effect, kind) in effects.iter().zip(expected) {
        match (effect, kind) {
            (ImageEffect::Tint(t), 0) if !t.enabled => {}
            (ImageEffect::Tint(t), 1)
                if t.enabled
                    && t.alpha == 0.5
                    && t.blend_mode == 0
                    && t.color == [0.2, 155.0 / 255.0, 1.0] => {}
            (ImageEffect::AuthoredPass(_), 2) => {}
            _ => return Err("public JSON order/disabled Tint changed".into()),
        }
    }
    let ImageSource::Raw(raw) = &scene.images[0].source else {
        return Err("actual import is not Raw".into());
    };
    let sampling = TextureSampling {
        address: TextureAddress::Repeat,
        mag: TextureFilter::Linear,
        min: TextureFilter::Linear,
        mip: TextureFilter::Linear,
    };
    if raw.extent() != EXTENT
        || raw.sampling() != sampling
        || raw.frame_at(Duration::ZERO).rgba != pixels(&SOURCE)
    {
        return Err("decoded first-party GIF canvas mismatch".into());
    }
    let pass = pass(scene)?;
    if pass.source_copy.is_some()
        || pass.output_extent != EXTENT
        || !matches!(pass.textures.get(&0), Some(PassTexture::CurrentImage(actual)) if *actual == sampling)
    {
        return Err("Raw current target reset or wrong extent/domain".into());
    }
    let mut observed = None;
    for block in &pass.pipeline.uniform_blocks {
        for field in &block.fields {
            if field.name == "g_Texture0Resolution" {
                let uniform = pass
                    .uniforms
                    .iter()
                    .find(|u| u.binding == block.binding)
                    .ok_or("missing packed resolution block")?;
                let start = field.offset as usize;
                let bytes = uniform
                    .bytes
                    .get(start..start + 16)
                    .ok_or("resolution range")?;
                let value = std::array::from_fn::<_, 4, _>(|i| {
                    f32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
                });
                observed = Some(value);
            }
        }
    }
    let expected = if legacy { [999.; 4] } else { [7., 5., 7., 5.] };
    if observed != Some(expected) {
        return Err(format!(
            "wrong current-target resolution {observed:?}, expected{expected:?}"
        ));
    }
    observed.ok_or_else(|| "missing active resolution field".into())
}
fn padded(scene: &mut Scene) -> Result<(), String> {
    let sampling = TextureSampling {
        address: TextureAddress::ClampToEdge,
        mag: TextureFilter::Linear,
        min: TextureFilter::Linear,
        mip: TextureFilter::Linear,
    };
    let image = &mut scene.images[0];
    image.source = ImageSource::Texture(DecodedImage {
        width: 11,
        height: 9,
        rgba: padded_bytes(),
    });
    for effect in &mut image.effects {
        if let ImageEffect::AuthoredPass(pass) = effect {
            // Exact late-attached source metadata shape used by the TEX loader. It
            // is hoisted before native-first draws, never executed at this position.
            pass.source_copy = Some(SourceCopy {
                texels: wlr_content::TexelLayout::Rgba8,
                info: TextureInfo {
                    storage: STORAGE,
                    logical: EXTENT,
                    flags: 2,
                    sampling,
                    mip_extents: vec![STORAGE],
                },
                additional_mips: Vec::new(),
            });
            let resource = pass.textures.get_mut(&0).ok_or("missing Current0")?;
            if !matches!(resource, PassTexture::CurrentImage(_)) {
                return Err("padded counterpart lost Current0".into());
            }
            *resource = PassTexture::CurrentImage(sampling);
        }
    }
    Ok(())
}
pub fn prepare() -> Result<Suite, String> {
    let start = Instant::now();
    let prep = start + Duration::from_secs(90);
    let deadline = start + Duration::from_secs(120);
    let root = required("WLR_ORDER_EVIDENCE")?;
    directory(&root)?;
    let worker = Pin::open(required("WLR_SHADER_WORKER")?, true)?;
    let shared = required("WLR_ORDER_SHARED_ASSETS")?;
    if !shared.is_absolute() {
        return Err("shared-assets capability must be exact absolute path".into());
    }
    let native = [
        Pin::open(shared.join("shaders/effects/tint.vert"), false)?,
        Pin::open(shared.join("shaders/effects/tint.frag"), false)?,
    ];
    let mut bindings = String::from(
        "SHA256 values must be externally verified before launch; in-process stamps check held/path identity. Native Tint production hash checks stay enabled. No sibling/PATH search.\n",
    );
    for key in [
        "WLR_ORDER_SOURCE_SHA256",
        "WLR_ORDER_TEST_ELF_SHA256",
        "WLR_ORDER_WORKER_SHA256",
        "WLR_ORDER_TINT_VERTEX_SHA256",
        "WLR_ORDER_TINT_FRAGMENT_SHA256",
    ] {
        bindings.push_str(&format!("{key}={}\n", declared_sha(key)?));
    }
    bindings.push_str(&format!(
        "worker={} {:?}\nshared={}\nvertex={:?}\nfragment={:?}\n",
        worker.path.display(),
        worker.stamp,
        shared.display(),
        native[0].stamp,
        native[1].stamp
    ));
    write(&root.join("binding.txt"), bindings.as_bytes())?;
    validate_literal_controls()?;
    for order in [Order::NativeFirst, Order::AuthoredFirst] {
        write(
            &root.join(format!("{}.expected.rgba", order.label())),
            &expected(order),
        )?;
        for (label, wrong) in negative_buffers(order) {
            write(
                &root.join(format!("{}.{label}.wrong.rgba", order.label())),
                &wrong,
            )?;
        }
    }
    let mut suite = Suite {
        root,
        deadline,
        cases: Vec::new(),
        worker,
        native,
    };
    for (label, order, legacy, padding) in [
        ("raw-native-first", Order::NativeFirst, false, false),
        ("raw-authored-first", Order::AuthoredFirst, false, false),
        ("padded-native-first", Order::NativeFirst, false, true),
        ("padded-authored-first", Order::AuthoredFirst, false, true),
        ("legacy-default999", Order::NativeFirst, true, false),
    ] {
        check(prep)?;
        suite.verify()?;
        let (base, preset) = fixture(&suite.root, label, order, legacy)?;
        let resolved = resolve_project(&preset, &BTreeMap::from([("base".into(), base)]))
            .map_err(|e| e.to_string())?;
        let options = SceneLoadOptions {
            shader_host: &wlr_shader_worker::ShaderWorkerLauncher::new(&suite.worker.path),
            deadline: prep,
            cancel: &|| false,
        };
        let mut scene = load_scene_from_resolved_with_options(&resolved, Some(&shared), &options)
            .map_err(|e| e.to_string())?;
        suite.verify()?;
        let resolution = validate(&scene, order, legacy)?;
        if padding {
            padded(&mut scene)?;
        }
        write(&suite.root.join(format!("{label}.prepared.txt")),format!("JSON_order={order:?} disabled_tint_retained=true legacy_resolution_default={legacy} padded_TYPED_counterpart={padding} extent7x5 actual_packed_Current0_resolution={resolution:?} all_prepare_before_GPU=true\n").as_bytes())?;
        suite.cases.push(Case {
            label: label.into(),
            scene,
            expected: expected(order),
        });
    }
    write(&suite.root.join("prepared.txt"),b"observed_public_Scene_loads=5 authored_programs=5 expected_one_shot_worker_requests=10 (structural, not process telemetry)\nRaw_time_replay=REUSE_immutable_raw_images_proof_aede1bf1_not_executed_here App_pause=NOT_CLAIMED\npadded_cases=typed_source_metadata_counterparts_not_TEX_codec_tests\n")?;
    suite.verify()?;
    Ok(suite)
}
