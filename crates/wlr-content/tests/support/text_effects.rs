//! Synthetic text layer with one first-party authored effect, shared by the
//! CPU loader test and the GPU capture proof. The effect moves glyph coverage
//! from red into green: white text must come out pure green, the clear color
//! must stay black, and the glyph support must not move.
#![allow(dead_code)]
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub const WIDTH: u32 = 128;
pub const HEIGHT: u32 = 64;
const FONT: &[u8] = include_bytes!("../../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf");

pub struct Fixture(pub PathBuf);

impl Fixture {
    /// `effect` false writes the same text object without its effects array.
    pub fn new(label: &str, effect: bool) -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-text-effects-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for directory in ["shaders", "materials"] {
            std::fs::create_dir_all(root.join(directory)).unwrap();
        }
        let fixture = Self(root);
        fixture.write(
            "project.json",
            br#"{"type":"scene","title":"Text effect","file":"scene.json"}"#,
        );
        let effects = if effect {
            r#","effects":[{"file":"green-effect.json","passes":[{}]}]"#
        } else {
            ""
        };
        fixture.write(
            "scene.json",
            format!(
                r#"{{"general":{{"orthogonalprojection":{{"width":{WIDTH},"height":{HEIGHT}}},"clearcolor":[0,0,0]}},"objects":[{{"id":5,"text":"AV","font":"font.ttf","pointsize":32,"padding":4,"origin":[64,32,0]{effects}}}]}}"#
            )
            .as_bytes(),
        );
        fixture.write("font.ttf", FONT);
        fixture.write(
            "green-effect.json",
            br#"{"passes":[{"material":"materials/green.json"}]}"#,
        );
        fixture.write(
            "materials/green.json",
            br#"{"passes":[{"shader":"green","textures":[null]}]}"#,
        );
        fixture.write("shaders/green.vert", b"attribute vec3 a_Position; attribute vec2 a_TexCoord; uniform mat4 g_ModelViewProjectionMatrix; varying vec2 uv; void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}");
        fixture.write("shaders/green.frag", b"uniform sampler2D g_Texture0; varying vec2 uv; void main(){vec4 c=texSample2D(g_Texture0,uv);gl_FragColor=vec4(0.0,c.r,0.0,c.a);}");
        fixture
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }

    pub fn load(
        &self,
        worker: &(dyn wlr_content::shader::worker::ShaderCompileHost + Sync),
    ) -> Result<wlr_content::Scene, wlr_content::ContentError> {
        let metadata = wlr_content::load_project(&self.0)?;
        let options = wlr_content::SceneLoadOptions {
            shader_host: worker,
            deadline: Instant::now() + Duration::from_secs(60),
            cancel: &(|| false),
        };
        wlr_content::load_scene_with_options(&self.0, None, &metadata, &options)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Compares an effect capture against the effect-free capture of the same text.
pub fn check_green(plain: &[u8], green: &[u8]) -> Result<usize, String> {
    let pixels = (WIDTH * HEIGHT) as usize;
    if plain.len() != pixels * 4 || green.len() != pixels * 4 {
        return Err("capture size".into());
    }
    let mut glyph = 0;
    for (index, (p, g)) in plain
        .as_chunks::<4>()
        .0
        .iter()
        .zip(green.as_chunks::<4>().0)
        .enumerate()
    {
        // Coverage is preserved in green; red and blue are removed.
        if g[0] > 1 || g[2] > 1 || g[1].abs_diff(p[1]) > 2 || p[0].abs_diff(p[1]) > 1 {
            return Err(format!("pixel {index}: plain {p:?} effect {g:?}"));
        }
        glyph += usize::from(p[1] > 200);
    }
    if glyph < 50 {
        return Err(format!("only {glyph} opaque glyph pixels: vacuous capture"));
    }
    Ok(glyph)
}
