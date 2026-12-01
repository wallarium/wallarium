//! L/A literals are fixed before loading. No hardware anisotropy numerical oracle.
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use wlr_content::{
    ImageEffect, PassContext, PassTexture, Scene, SceneLoadOptions, TextureAddress, TextureFilter,
    load_project, load_scene_with_options,
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    L,
    A,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Producer,
    Linear1,
    Local8,
}
#[derive(Clone, Copy, Debug)]
pub struct Case {
    pub family: Family,
    pub mode: Mode,
}
impl Case {
    pub fn label(self) -> String {
        format!("{:?}-{:?}", self.family, self.mode)
    }
    pub fn source_side(self) -> u32 {
        match self.family {
            Family::L => 8,
            Family::A => 64,
        }
    }
    pub fn output_side(self) -> u32 {
        if self.mode == Mode::Producer {
            self.source_side()
        } else {
            match self.family {
                Family::L => 2,
                Family::A => 4,
            }
        }
    }
    pub fn pattern(self) -> Vec<u8> {
        let s = self.source_side();
        let mut p = Vec::with_capacity((s * s * 4) as usize);
        for y in 0..s {
            for x in 0..s {
                p.extend_from_slice(&match self.family {
                    Family::L => [
                        16 + 16 * x as u8,
                        24 + 16 * y as u8,
                        32 + 8 * x as u8 + 8 * y as u8,
                        255,
                    ],
                    Family::A => [
                        if x % 2 == 0 { 0 } else { 240 },
                        16 + 64 * (x % 4) as u8,
                        if y % 2 == 0 { 32 } else { 224 },
                        255,
                    ],
                });
            }
        }
        p
    }
    pub fn expected(self) -> Vec<u8> {
        if self.mode == Mode::Producer {
            return self.pattern();
        }
        match self.family {
            Family::L => [
                [36, 60, 60, 255],
                [44, 64, 66, 255],
                [40, 68, 66, 255],
                [48, 72, 72, 255],
            ]
            .concat(),
            Family::A => [
                [0, 16, 32, 255],
                [60, 32, 128, 255],
                [120, 48, 224, 255],
                [180, 64, 128, 255],
            ]
            .into_iter()
            .flat_map(|p| p.repeat(4))
            .collect(),
        }
    }
}
pub fn cases() -> Vec<Case> {
    [Family::L, Family::A]
        .into_iter()
        .flat_map(|family| {
            [Mode::Producer, Mode::Linear1, Mode::Local8]
                .into_iter()
                .map(move |mode| Case { family, mode })
        })
        .collect()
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
pub fn directory(p: &Path) -> Result<(), String> {
    DirBuilder::new()
        .mode(0o700)
        .create(p)
        .map_err(|e| e.to_string())
}
pub fn write_new(p: &Path, b: &[u8]) -> Result<(), String> {
    if b.len() > 1 << 20 {
        return Err("evidence output exceeds1MiB".into());
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(p)
        .map_err(|e| e.to_string())?;
    f.write_all(b)
        .and_then(|()| f.sync_all())
        .map_err(|e| e.to_string())
}
fn tex(side: u32, pixels: &[u8]) -> Vec<u8> {
    assert_eq!(pixels.len(), (side * side * 4) as usize);
    let mut b = b"TEXV0005\0TEXI0001\0".to_vec();
    for v in [0u32, 2, side, side, side, side, 0] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(b"TEXB0001\0");
    for v in [1u32, 1, side, side, pixels.len() as u32] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(pixels);
    b
}
pub struct Fixture {
    pub root: PathBuf,
    pub case: Case,
}
impl Fixture {
    pub fn at(root: PathBuf, case: Case) -> Result<Self, String> {
        directory(&root)?;
        let f = Self { root, case };
        let s = case.source_side();
        let out = case.output_side();
        let base = s;
        f.write("project.json", br#"{"type":"scene","file":"scene.json"}"#)?;
        f.write(
            "models/source.json",
            format!(
                "{{\"material\":\"materials/source.json\",\"width\":{base},\"height\":{base}}}"
            )
            .as_bytes(),
        )?;
        f.write(
            "materials/source.json",
            br#"{"passes":[{"shader":"genericimage2","textures":["source"]}]}"#,
        )?;
        f.write(
            "shaders/genericimage2.vert",
            include_bytes!("../fixtures/genericimage2.vert"),
        )?;
        f.write(
            "shaders/genericimage2.frag",
            include_bytes!("../fixtures/genericimage2.frag"),
        )?;
        f.write("materials/source.tex", &tex(base, &case.pattern()))?;
        let vert=b"attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 probe_uv;void main(){probe_uv=a_TexCoord;gl_Position=vec4(a_Position,1.0);}";
        f.write("shaders/copy.vert", vert)?;
        f.write("shaders/affine.vert", vert)?;
        f.write("shaders/copy.frag",b"uniform sampler2D g_Texture0;varying vec2 probe_uv;void main(){gl_FragColor=texSample2D(g_Texture0,probe_uv);}")?;
        let coordinates = match case.family {
            Family::L => "vec2 t=vec2(1.25+0.5*p.x+0.25*p.y,2.25+0.25*p.x+0.5*p.y);",
            Family::A => "vec2 t=vec2(8.0+8.0*p.x+0.25*p.y,8.0+0.5*p.y);",
        };
        f.write("shaders/affine.frag",format!("uniform sampler2D g_Texture0;varying vec2 probe_uv;void main(){{vec2 p=probe_uv*{out}.0-vec2(0.5);{coordinates}gl_FragColor=texSample2D(g_Texture0,(t+vec2(0.5))/{s}.0);}}").as_bytes())?;
        f.write(
            "materials/copy.json",
            br#"{"passes":[{"shader":"copy","blending":"normal"}]}"#,
        )?;
        f.write(
            "materials/affine-local.json",
            br#"{"passes":[{"shader":"affine","blending":"normal"}]}"#,
        )?;
        let graph=match case.mode {
            Mode::Linear1=>format!("{{\"fbos\":[{{\"name\":\"C\",\"scale\":{},\"format\":\"rgba8888\"}}],\"passes\":[{{\"material\":\"materials/affine-local.json\",\"target\":\"C\",\"bind\":[{{\"name\":\"previous\",\"index\":0}}]}}]}}",s/out),
            Mode::Producer=>"{\"fbos\":[{\"name\":\"P\",\"scale\":1,\"format\":\"rgba8888\"}],\"passes\":[{\"material\":\"materials/copy.json\",\"target\":\"P\",\"bind\":[{\"name\":\"previous\",\"index\":0}]}]}".to_string(),
            Mode::Local8=>format!("{{\"fbos\":[{{\"name\":\"P\",\"scale\":1,\"format\":\"rgba8888\"}},{{\"name\":\"C\",\"scale\":{},\"format\":\"rgba8888\"}}],\"passes\":[{{\"material\":\"materials/copy.json\",\"target\":\"P\",\"bind\":[{{\"name\":\"previous\",\"index\":0}}]}},{{\"material\":\"materials/affine-local.json\",\"target\":\"C\",\"bind\":[{{\"name\":\"P\",\"index\":0}}]}}]}}",s/out),
        };
        f.write("effects/probe/effect.json", graph.as_bytes())?;
        let effects = if case.mode == Mode::Linear1 {
            f.write(
                "effects/ordinary/effect.json",
                br#"{"passes":[{"material":"materials/copy.json"}]}"#,
            )?;
            r#"{"file":"effects/ordinary/effect.json","passes":[{}]},{"file":"effects/probe/effect.json","passes":[{}]}"#.to_string()
        } else {
            format!(
                r#"{{"file":"effects/probe/effect.json","passes":[{}]}}"#,
                if case.mode == Mode::Local8 {
                    "{},{}"
                } else {
                    "{}"
                }
            )
        };
        f.write("scene.json",format!("{{\"general\":{{\"orthogonalprojection\":{{\"width\":{base},\"height\":{base}}}}},\"objects\":[{{\"image\":\"models/source.json\",\"size\":[{base},{base}],\"effects\":[{effects}]}}]}}").as_bytes())?;
        Ok(f)
    }
    fn write(&self, name: &str, b: &[u8]) -> Result<(), String> {
        let p = self.root.join(name);
        fs::create_dir_all(p.parent().unwrap()).map_err(|e| e.to_string())?;
        write_new(&p, b)
    }
    pub fn load(
        &self,
        worker: &(dyn wlr_content::shader::worker::ShaderCompileHost + Sync),
        deadline: Instant,
    ) -> Result<Scene, wlr_content::ContentError> {
        let p = load_project(&self.root)?;
        load_scene_with_options(
            &self.root,
            None,
            &p,
            &SceneLoadOptions {
                shader_host: worker,
                deadline,
                cancel: &(|| false),
            },
        )
    }
}
pub fn verify_scene(case: Case, scene: &Scene) -> String {
    let effects = &scene.images[0].effects;
    assert_eq!(
        effects.len(),
        if case.mode == Mode::Producer { 1 } else { 2 }
    );
    let mut plan = String::new();
    for (i, e) in effects.iter().enumerate() {
        let ImageEffect::AuthoredPass(p) = e else {
            panic!("authored effect required")
        };
        assert_eq!(
            p.output_extent,
            if case.mode == Mode::Producer || i == 0 {
                [case.source_side(); 2]
            } else {
                [case.output_side(); 2]
            }
        );
        if case.mode == Mode::Linear1 && i == 0 {
            assert!(matches!(p.context, PassContext::Effect));
            let Some(PassTexture::CurrentImage(sampling)) = p.textures.get(&0) else {
                panic!("ordinary identity must sample actual previous target")
            };
            assert_eq!(
                [sampling.mag, sampling.min, sampling.mip],
                [TextureFilter::Linear; 3]
            );
            assert_eq!(sampling.address, TextureAddress::ClampToEdge);
        } else {
            let PassContext::LocalEffect(l) = p.context else {
                panic!("actual local draw required")
            };
            let draw = if case.mode == Mode::Linear1 {
                0
            } else {
                i as u32
            };
            assert_eq!(l.draw, draw);
            let Some(PassTexture::LocalTarget {
                id,
                extent,
                sampling,
                anisotropy,
            }) = p.textures.get(&0)
            else {
                panic!("versioned local read required")
            };
            assert_eq!(id.scope, l.scope);
            assert_eq!(id.version, draw);
            assert_eq!(*extent, [case.source_side(); 2]);
            assert_eq!(
                *anisotropy,
                if case.mode == Mode::Local8 && i == 1 {
                    8
                } else {
                    1
                }
            );
            assert_eq!(
                [sampling.mag, sampling.min, sampling.mip],
                [TextureFilter::Linear; 3]
            );
            assert_eq!(sampling.address, TextureAddress::ClampToEdge);
        }
        plan.push_str(&format!(
            "draw={i} context={:?} textures={:?}\n",
            p.context, p.textures
        ));
    }
    plan
}
pub fn environment() -> Result<(PathBuf, PathBuf), String> {
    let worker = std::env::var_os("WLR_SHADER_WORKER")
        .map(PathBuf::from)
        .ok_or("WLR_SHADER_WORKER required")?;
    if !worker.is_absolute() {
        return Err(
            "worker must be absolute; ENV holds trusted worker procfd for entire selector".into(),
        );
    }
    Ok((worker, output_environment()?))
}
/// Evidence directory for CPU-only runs that need no worker capability.
pub fn output_environment() -> Result<PathBuf, String> {
    let output = std::env::var_os("WLR_MULTIPASS_SAMPLING_OUT")
        .map(PathBuf::from)
        .ok_or("WLR_MULTIPASS_SAMPLING_OUT required")?;
    if !output.is_absolute() {
        return Err("output must be absolute".into());
    }
    Ok(output)
}
pub fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(120)
}
pub fn check(d: Instant) -> Result<(), String> {
    if Instant::now() >= d {
        Err("sampling proof120s deadline".into())
    } else {
        Ok(())
    }
}
