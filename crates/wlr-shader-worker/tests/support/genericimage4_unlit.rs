//! Independent fixed literals and first-party inputs around the ORIGINAL shared unlit shader.
use std::{
    fs::{self, DirBuilder, Metadata, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use wlr_content::{
    AuthoredPass, ImageEffect, ImageSource, PassContext, PassTexture, Scene, SceneLoadOptions,
    TextureAddress, TextureFilter, load_project, load_scene_with_options,
};
pub const CARD: &str = "f59f26c85a5eb78c4e3af0a412c655a141cf3e4ec253ba33e98274a749f75979";
pub const INPUT: [u8; 16] = [
    80, 120, 160, 128, 100, 140, 180, 160, 120, 160, 200, 192, 140, 180, 220, 224,
];
pub const RAW: [u8; 16] = [
    40, 90, 40, 64, 50, 105, 45, 80, 60, 120, 50, 96, 70, 135, 55, 112,
];
pub const FINAL: [u8; 16] = [
    34, 71, 82, 255, 38, 77, 80, 255, 43, 85, 79, 255, 49, 95, 78, 255,
];
pub const WRONG_EXTRA_OPACITY: [u8; 16] = [
    33, 66, 92, 255, 33, 67, 92, 255, 35, 69, 92, 255, 36, 72, 91, 255,
];
pub const COLOR4: [f32; 4] = [0.5, 0.75, 0.25, 0.5];
pub const TIMES: [Duration; 2] = [Duration::ZERO, Duration::from_secs(2)];
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Final,
    Rgb,
    Alpha,
    PackingAlpha,
}
#[derive(Debug, Clone, Copy)]
pub struct Case {
    pub label: &'static str,
    pub opacity: f32,
    pub view: View,
}
pub fn cases() -> [Case; 8] {
    [
        Case {
            label: "original-final-opacity025",
            opacity: 0.25,
            view: View::Final,
        },
        Case {
            label: "original-rgb-opacity025",
            opacity: 0.25,
            view: View::Rgb,
        },
        Case {
            label: "original-alpha-opacity025",
            opacity: 0.25,
            view: View::Alpha,
        },
        Case {
            label: "original-final-opacity075",
            opacity: 0.75,
            view: View::Final,
        },
        Case {
            label: "original-rgb-opacity075",
            opacity: 0.75,
            view: View::Rgb,
        },
        Case {
            label: "original-alpha-opacity075",
            opacity: 0.75,
            view: View::Alpha,
        },
        Case {
            label: "firstparty-packing-alpha025",
            opacity: 0.25,
            view: View::PackingAlpha,
        },
        Case {
            label: "firstparty-packing-alpha075",
            opacity: 0.75,
            view: View::PackingAlpha,
        },
    ]
}
impl Case {
    pub fn original(self) -> bool {
        self.view != View::PackingAlpha
    }
    pub fn expected(self) -> [u8; 16] {
        if self.view == View::Final {
            return FINAL;
        }
        let mut out = [0; 16];
        for (i, p) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *p = match self.view {
                View::Rgb => [RAW[i * 4], RAW[i * 4 + 1], RAW[i * 4 + 2], 255],
                View::Alpha => [RAW[i * 4 + 3]; 4],
                View::PackingAlpha => {
                    [if self.opacity == 0.25 {
                        [16, 20, 24, 28][i]
                    } else {
                        [48, 60, 72, 84][i]
                    }; 4]
                }
                View::Final => unreachable!(),
            };
            p[3] = 255;
        }
        out
    }
    pub fn expected_sha(self) -> &'static str {
        match self.view {
            View::Final => "f26c9ae4927acbd948be413206fc53b4904068ad12fd49b9f7588250db282c9a",
            View::Rgb => "7d4a5c887f120c3263415a56687d94876ab9fcd428e07eba4486cbee1457a10c",
            View::Alpha => "73b9dd39a2f9a608a442fd02bd808a5abdb4e17def723a040455e5179c4a0f31",
            View::PackingAlpha if self.opacity == 0.25 => {
                "9df42ae29d3a46d93875be8553d02e4be7004eddad0c591e19c45356fbde4bdc"
            }
            View::PackingAlpha => {
                "4900f6b5c290126f809fafd484b513203521ac080fe98689d531ba4325400fe9"
            }
        }
    }
}
pub fn difference(a: &[u8], b: &[u8]) -> u8 {
    if a.len() != b.len() {
        return 255;
    }
    a.iter()
        .zip(b)
        .map(|(x, y)| x.abs_diff(*y))
        .max()
        .unwrap_or(0)
}
#[derive(Debug)]
pub struct Pin {
    pub path: &'static str,
    pub bytes: usize,
    pub sha: &'static str,
}
pub const PINS: [Pin; 7] = [
    Pin {
        path: "shaders/genericimage4.frag",
        bytes: 8312,
        sha: "6b5344953054ae853ff8a7942f716dd9eb67f61cc1526bd8b6bc67df92c76e1f",
    },
    Pin {
        path: "shaders/genericimage4.vert",
        bytes: 6994,
        sha: "7cc66038ea106b213ae2b9103d0b3c6646e3b4d08f9821afbb24aa32f6186672",
    },
    Pin {
        path: "shaders/common_vertex.h",
        bytes: 875,
        sha: "cd4a005c0726603d613f97c8ebf9ff0a10d80f4f183de255f70bdecdb2d17ef9",
    },
    Pin {
        path: "shaders/common_pbr_2.h",
        bytes: 13547,
        sha: "c6c7cc0a57e8621c00b940aaacdcfffa7eaf7d2b84af6a8feb4a9ed597772634",
    },
    Pin {
        path: "shaders/common_blending.h",
        bytes: 9255,
        sha: "f1cf5473991614784a7feafbd34c65b83a27851bfe9d763ca9c8c3fcbb2dcc6b",
    },
    Pin {
        path: "shaders/common_fog.h",
        bytes: 1528,
        sha: "a10116adc59b2232e24e06f9c01079393901c45cf47d45ecd17baa2583146201",
    },
    Pin {
        path: "shaders/common.h",
        bytes: 945,
        sha: "acf56edaeca256e6d40b4fc29ababe1f9742197300c418589137911bc8f82ed1",
    },
];
#[derive(Debug, PartialEq, Eq)]
pub struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}
impl Stamp {
    fn at(m: &Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        }
    }
}
pub struct Environment {
    pub worker: PathBuf,
    pub shared: PathBuf,
    stamps: Vec<(PathBuf, Stamp)>,
}
impl Environment {
    fn read() -> Result<Self, String> {
        let worker = absolute_env("WLR_SHADER_WORKER")?;
        let shared = absolute_env("WLR_GENERIC4_SHARED_ASSETS")?;
        let mut stamps = Vec::new();
        // Stat only the seven selected text files here; the worker closure hashes actual bytes.
        // Exact path/origin/SHA/size is asserted immediately after load, before any GPU.
        for p in &PINS {
            let path = shared.join(p.path);
            let before = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if !before.is_file() || before.len() != p.bytes as u64 || before.len() > 32768 {
                return Err(format!("original source shape {}", p.path));
            }
            stamps.push((path, Stamp::at(&before)));
        }
        Ok(Self {
            worker,
            shared,
            stamps,
        })
    }
    pub fn verify(&self) -> Result<(), String> {
        for (p, s) in &self.stamps {
            if &Stamp::at(&fs::symlink_metadata(p).map_err(|e| e.to_string())?) != s {
                return Err("original shared source stamp changed".into());
            }
        }
        Ok(())
    }
}
fn absolute_env(name: &str) -> Result<PathBuf, String> {
    let p = PathBuf::from(std::env::var_os(name).ok_or_else(|| format!("{name} required"))?);
    if !p.is_absolute() {
        return Err(format!("{name} must be absolute"));
    }
    Ok(p)
}
pub fn check(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err("Generic4 proof deadline".into())
    } else {
        Ok(())
    }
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
fn directory(p: &Path) -> Result<(), String> {
    DirBuilder::new()
        .mode(0o700)
        .create(p)
        .map_err(|e| e.to_string())
}
fn tex() -> Vec<u8> {
    let mut b = b"TEXV0005\0TEXI0001\0".to_vec();
    for n in [0u32, 3, 2, 2, 2, 2, 0] {
        b.extend_from_slice(&n.to_le_bytes());
    }
    b.extend_from_slice(b"TEXB0001\0");
    for n in [1u32, 1, 2, 2, 16] {
        b.extend_from_slice(&n.to_le_bytes());
    }
    b.extend_from_slice(&INPUT);
    b
}
pub struct Fixture {
    pub root: PathBuf,
    files: Vec<(PathBuf, Stamp, Vec<u8>)>,
}
impl Fixture {
    fn write(&mut self, name: &str, bytes: &[u8]) -> Result<(), String> {
        let p = self.root.join(name);
        let parent = p.parent().unwrap();
        if !parent.exists() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        write_new(&p, bytes)?;
        let m = fs::symlink_metadata(&p).map_err(|e| e.to_string())?; // Small first-party expected bytes intentionally owned for exact mutation checks.
        self.files.push((p, Stamp::at(&m), bytes.to_vec()));
        Ok(())
    }
    fn stage(root: PathBuf, case: Case) -> Result<Self, String> {
        directory(&root)?;
        let mut f = Self {
            root,
            files: Vec::new(),
        };
        f.write(
            "project.json",
            br#"{"type":"scene","file":"unlit-scene.json"}"#,
        )?;
        f.write(
            "models/unlit-proof.json",
            br#"{"material":"materials/unlit-proof.json","width":2,"height":2}"#,
        )?;
        let shader = if case.original() {
            "genericimage4"
        } else {
            "proof_separate_packing"
        };
        f.write("materials/unlit-proof.json",format!(r#"{{"passes":[{{"shader":"{shader}","blending":"translucent","depthtest":"disabled","depthwrite":"disabled","cullmode":"nocull","textures":["unlit-proof"]}}]}}"#).as_bytes())?;
        f.write("materials/unlit-proof.tex", &tex())?;
        if !case.original() {
            f.write("shaders/proof_separate_packing.vert",b"uniform mat4 g_ModelViewProjectionMatrix;\nattribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 proof_uv;void main(){proof_uv=a_TexCoord;gl_Position=g_ModelViewProjectionMatrix*vec4(a_Position,1.0);}")?;
            f.write("shaders/proof_separate_packing.frag",b"uniform sampler2D g_Texture0;\nuniform vec4 g_Color4;\nuniform float g_Alpha;\nvarying vec2 proof_uv;void main(){vec4 c=texSample2D(g_Texture0,proof_uv)*g_Color4;gl_FragColor=vec4(c.rgb,c.a*g_Alpha);}")?;
        }
        let effects = if case.view == View::Final {
            String::new()
        } else {
            f.write("shaders/proof_opaque_observer.vert",b"attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 proof_uv;void main(){proof_uv=a_TexCoord;gl_Position=vec4(a_Position,1.0);}")?;
            f.write("shaders/proof_opaque_observer.frag",if case.view==View::Rgb{b"uniform sampler2D g_Texture0;varying vec2 proof_uv;void main(){gl_FragColor=vec4(texSample2D(g_Texture0,proof_uv).rgb,1.0);}"}else{b"uniform sampler2D g_Texture0;varying vec2 proof_uv;void main(){float a=texSample2D(g_Texture0,proof_uv).a;gl_FragColor=vec4(a,a,a,1.0);}"})?;
            f.write(
                "materials/proof_opaque_observer.json",
                br#"{"passes":[{"shader":"proof_opaque_observer","blending":"normal"}]}"#,
            )?;
            f.write(
                "effects/proof_opaque_observer.json",
                br#"{"passes":[{"material":"materials/proof_opaque_observer.json"}]}"#,
            )?;
            r#", "effects":[{"file":"effects/proof_opaque_observer.json","passes":[{}]}]"#.into()
        };
        f.write("unlit-scene.json",format!(r#"{{"general":{{"clearcolor":[0.12549019607843137,0.25098039215686274,0.3764705882352941],"orthogonalprojection":{{"width":2,"height":2}}}},"objects":[{{"image":"models/unlit-proof.json","size":[2,2],"color":[0.5,0.75,0.25,0.5],"alpha":{}{effects}}}]}}"#,case.opacity).as_bytes())?;
        Ok(f)
    }
    pub fn verify(&self) -> Result<(), String> {
        for (p, s, expected) in &self.files {
            if &Stamp::at(&fs::symlink_metadata(p).map_err(|e| e.to_string())?) != s {
                return Err("firstparty fixture stamp changed".into());
            }
            if fs::read(p).map_err(|e| e.to_string())? != *expected {
                return Err("firstparty bytes changed".into());
            }
        }
        Ok(())
    }
    fn input_pins(&self) -> String {
        self.files
            .iter()
            .map(|(p, _, bytes)| {
                format!(
                    "{} bytes={} hex={}\n",
                    p.strip_prefix(&self.root).unwrap().display(),
                    bytes.len(),
                    bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
                )
            })
            .collect()
    }
}
pub fn base(scene: &Scene) -> Result<&AuthoredPass, String> {
    if scene.images.len() != 1 {
        return Err("exactly one image".into());
    }
    match &scene.images[0].source {
        ImageSource::AuthoredBase(p) => Ok(p),
        _ => Err("expected real authored base, no placeholder".into()),
    }
}
pub fn field(pass: &AuthoredPass, name: &str) -> Result<Vec<f32>, String> {
    for b in &pass.pipeline.uniform_blocks {
        if let Some(f) = b.fields.iter().find(|f| f.name == name) {
            let u = pass
                .uniforms
                .iter()
                .find(|u| u.binding == b.binding)
                .ok_or("missing packed block")?;
            let count = match f.ty {
                wlr_content::shader::model::ValueType::Float => 1,
                wlr_content::shader::model::ValueType::Vec3 => 3,
                wlr_content::shader::model::ValueType::Vec4 => 4,
                wlr_content::shader::model::ValueType::Mat4 => 16,
                _ => return Err("unexpected field witness arity".into()),
            };
            let start = f.offset as usize;
            return Ok(u
                .bytes
                .get(start..start + count * 4)
                .ok_or("field out of bounds")?
                .as_chunks::<4>()
                .0
                .iter()
                .map(|v| f32::from_le_bytes(*v))
                .collect());
        }
    }
    Err(format!("missing field {name}"))
}
/// Check provenance of variant selection, not just its effective numeric value.
pub fn verify_original_variant(
    explicit: &std::collections::BTreeMap<String, i32>,
    discovered: &std::collections::BTreeMap<String, i32>,
) -> Result<(), String> {
    if !explicit.is_empty() {
        return Err("original variant must have empty explicit combos; forced zero is not a discovered default".into());
    }
    for name in ["LIGHTING", "REFLECTION"] {
        if discovered.get(name) != Some(&0) {
            return Err(format!("original discovered default {name} must be zero"));
        }
    }
    Ok(())
}
pub fn verify_scene(case: Case, scene: &Scene) -> Result<String, String> {
    let p = base(scene)?;
    if scene.width != 2
        || scene.height != 2
        || scene.clear_color != [32.0 / 255.0, 64.0 / 255.0, 96.0 / 255.0, 1.0]
        || scene.images[0].color != [0.5, 0.75, 0.25, case.opacity]
        || scene.images[0].blend_mode != wlr_content::BlendMode::Translucent
    {
        return Err("public scene clear/object/deferred blend mismatch".into());
    }
    if p.context != PassContext::Base || p.output_extent != [2, 2] || p.source_copy.is_some() {
        return Err("base context/extent/copy changed".into());
    }
    if field(p, "g_Color4")? != COLOR4 {
        return Err("Color4 separate packing".into());
    }
    if !case.original() && field(p, "g_Alpha")? != [case.opacity] {
        return Err("explicit opacity packing".into());
    }
    if p.pipeline.samplers.len() != 1
        || p.pipeline.samplers[0].slot != 0
        || p.pipeline.samplers[0].texture_binding != 2
        || p.pipeline.samplers[0].sampler_binding != 3
    {
        return Err("exact active sampler0 plan required".into());
    }
    let t = p
        .textures
        .get(&0)
        .and_then(PassTexture::asset_texture)
        .ok_or("not actual synthetic Asset0")?;
    if p.textures.len() != 1
        || t.info.storage != [2, 2]
        || t.info.logical != [2, 2]
        || t.info.flags != 3
        || t.info.mip_extents != [[2, 2]]
        || t.mips.len() != 1
        || t.mips[0].width != 2
        || t.mips[0].height != 2
        || t.mips[0].bytes != INPUT
        || t.info.sampling.address != TextureAddress::ClampToEdge
        || [
            t.info.sampling.mag,
            t.info.sampling.min,
            t.info.sampling.mip,
        ] != [TextureFilter::Nearest; 3]
    {
        return Err("actual source sampler/extent/bytes mismatch".into());
    }
    if p.uniforms.iter().any(|u| !u.time_offsets.is_empty()) {
        return Err("static program unexpectedly has active clock writes".into());
    }
    if case.original() {
        verify_original_variant(&p.pipeline.combos, &p.pipeline.discovered_combos)?;
        for pin in &PINS {
            let a = p
                .pipeline
                .closure
                .iter()
                .find(|s| s.path == pin.path)
                .ok_or_else(|| format!("missing original include {}", pin.path))?;
            if a.sha256 != pin.sha || a.bytes != pin.bytes || a.origin != "shared" {
                return Err(format!("original closure {} drift", pin.path));
            }
        }
        for s in &p.pipeline.closure {
            if s.path.starts_with("shaders/") && !PINS.iter().any(|pin| pin.path == s.path) {
                return Err(format!("unexpected original stage/include {}", s.path));
            }
        }
        for name in ["g_ModelMatrix", "g_EyePosition"] {
            let mut seen = false;
            for s in [&p.program.vertex, &p.program.fragment] {
                for b in &s.bindings {
                    for m in &b.members {
                        if m.name == name {
                            seen = true;
                            if m.active {
                                return Err(format!("dead field {name} unexpectedly active"));
                            }
                        }
                    }
                }
            }
            if !seen {
                return Err(format!("layout discarded dead field {name}"));
            }
            if field(p, name)?.iter().any(|value| *value != 0.0) {
                return Err(format!(
                    "proven dead field {name} must retain unread zero bytes"
                ));
            }
        }
        if [&p.program.vertex, &p.program.fragment]
            .iter()
            .flat_map(|stage| &stage.bindings)
            .flat_map(|binding| &binding.members)
            .any(|member| member.name == "g_Alpha" && member.active)
        {
            return Err("original opacity unexpectedly marked read".into());
        }
        if !p
            .program
            .fragment
            .bindings
            .iter()
            .flat_map(|b| &b.members)
            .any(|m| m.name == "g_Color4" && m.active)
        {
            return Err("original active color field missing".into());
        }
    }
    let observers = usize::from(case.view != View::Final);
    if scene.images[0].effects.len() != observers {
        return Err("unexpected effect count".into());
    }
    if let Some(ImageEffect::AuthoredPass(observer)) = scene.images[0].effects.first() {
        if observer.context != PassContext::Effect
            || observer.output_extent != [2, 2]
            || observer.source_copy.is_some()
            || observer.textures.len() != 1
        {
            return Err("observer changed pass route".into());
        }
        let Some(PassTexture::CurrentImage(s)) = observer.textures.get(&0) else {
            return Err("opaque observer must read current original raw target".into());
        };
        if s.address != TextureAddress::ClampToEdge
            || s.mag != TextureFilter::Nearest
            || s.min != TextureFilter::Nearest
            || s.mip != TextureFilter::Nearest
        {
            return Err("observer must preserve exact nearest-centre source policy".into());
        }
    } else if observers != 0 {
        return Err("missing authored opaque observer".into());
    }
    Ok(format!(
        "case={} original_shader={} opacity={}\nbase={p:#?}\neffects={:#?}\n",
        case.label,
        case.original(),
        case.opacity,
        scene.images[0].effects
    ))
}
pub struct Prepared {
    pub case: Case,
    pub scene: Scene,
    pub fixture: Fixture,
}
pub struct Suite {
    pub root: PathBuf,
    pub env: Environment,
    pub deadline: Instant,
    pub prepared: Vec<Prepared>,
}
pub fn prepare() -> Result<Suite, String> {
    let root = absolute_env("WLR_GENERIC4_PROOF_OUT")?;
    directory(&root)?;
    let deadline = Instant::now() + Duration::from_secs(100);
    // Every fixed expected, source pin and exact firstparty input-byte record precedes first load.
    write_new(&root.join("oracle-card.txt"),format!("{CARD}\noriginal_raw={RAW:?}\noriginal_final={FINAL:?}\ncolor4={COLOR4:?}\nsource_pins={PINS:#?}\ncontrol=firstparty-packing-is-NOT-original-shader\n").as_bytes())?;
    let mut staged = Vec::new();
    for case in cases() {
        check(deadline)?;
        let f = Fixture::stage(root.join(case.label), case)?;
        write_new(&f.root.join("expected.rgba"), &case.expected())?;
        write_new(
            &f.root.join("expected.sha256"),
            format!("{}\n", case.expected_sha()).as_bytes(),
        )?;
        write_new(&f.root.join("input-pins.txt"), f.input_pins().as_bytes())?;
        staged.push((case, f));
    }
    let env = Environment::read()?;
    let mut prepared = Vec::new();
    for (case, fixture) in staged {
        check(deadline)?;
        env.verify()?;
        fixture.verify()?;
        let project = load_project(&fixture.root).map_err(|e| e.to_string())?;
        let scene = match load_scene_with_options(
            &fixture.root,
            Some(&env.shared),
            &project,
            &SceneLoadOptions {
                shader_host: &wlr_shader_worker::ShaderWorkerLauncher::new(&env.worker),
                deadline,
                cancel: &(|| false),
            },
        ) {
            Ok(s) => s,
            Err(e) => {
                write_new(
                    &fixture.root.join("load-error.txt"),
                    format!("{e:?}\n").as_bytes(),
                )?;
                return Err(format!("{} load failed: {e}", case.label));
            }
        };
        env.verify()?;
        fixture.verify()?;
        let plan = verify_scene(case, &scene)?;
        write_new(&fixture.root.join("prepared-plan.txt"), plan.as_bytes())?;
        prepared.push(Prepared {
            case,
            scene,
            fixture,
        });
    }
    Ok(Suite {
        root,
        env,
        deadline,
        prepared,
    })
}
