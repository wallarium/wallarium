//! First-party pulse source controls; CPU compilation is not a pixel oracle.
#[path = "support/shader_host.rs"]
mod shader_host;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wlr_content::{
    AudioChannel, AudioResolution, AudioSpectrumUniform, AuthoredPass, ContentError, ImageEffect,
    PassTexture, Scene, SceneLoadOptions,
};

// Deliberately renamed shader. Routing must use the explicit instance contract,
// while compilation must consume the supplied source, not a native pulse formula.
const VERTEX: &str = r#"
// [COMBO] {"material":"audio","combo":"AUDIOPROCESSING","default":2}
attribute vec3 a_Position;
attribute vec2 a_TexCoord;
uniform mat4 g_ModelViewProjectionMatrix;
varying vec2 uv;
#if AUDIOPROCESSING
uniform float g_AudioSpectrum16Left[16];
float audioResponse() { float response=0.0; for(int i=0;i<16;i++){response+=g_AudioSpectrum16Left[i];} return response; }
#endif
void main() {
    gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);
    uv=a_TexCoord;
#if AUDIOPROCESSING
    gl_Position.x+=audioResponse();
#endif
}
"#;

// Selected version's non-audio equation, with first-party names and the active
// BLENDMODE=9 expression expanded from common_blending.h: mix(A,min(A+B,1),p).
// Noise motion, pow and final saturation intentionally match the supplied version.
const FRAGMENT: &str = r#"
uniform sampler2D g_Texture0;
uniform sampler2D g_Texture1; // {"default":"pulse-noise"}
#if MASK == 1
uniform sampler2D g_Texture2; // {"default":"pulse-mask"}
#endif
uniform float g_Time;
uniform float speed; // {"material":"speed","default":1.49}
uniform float phase; // {"material":"phase","default":1.13}
uniform float amount; // {"material":"amount","default":1.0}
uniform vec2 bounds; // {"material":"bounds","default":"0.5 1"}
uniform float noiseSpeed; // {"material":"noisespeed","default":0.09}
uniform float noiseAmount; // {"material":"noiseamount","default":0.46}
uniform float power; // {"material":"power","default":0.77}
uniform vec3 lowTint; // {"material":"tintlow","default":"1 0 0"}
uniform vec3 highTint; // {"material":"tinthigh","default":"0.99215686 0.58431373 0.96470588"}
varying vec2 uv;
void main() {
    vec4 sourceSample=texSample2D(g_Texture0,uv);
    vec4 albedo=sourceSample;
    float pulse=smoothstep(bounds.x,bounds.y,sin(g_Time*speed+phase)*0.5+0.5)*amount;
    float noise=texSample2D(g_Texture1,vec2(g_Time,g_Time*0.333)*noiseSpeed).r*noiseAmount;
    pulse=pow(pulse+noise,power);
    vec3 A=albedo.rgb*lowTint;
    vec3 B=albedo.rgb*highTint;
    albedo.rgb=mix(A,min(A+B,vec3(1.0)),pulse);
#if MASK == 1
    albedo=mix(sourceSample,albedo,texSample2D(g_Texture2,uv).r);
#endif
    gl_FragColor=saturate(albedo);
}
"#;

// First-party audio probe in the shape of the WE pulse family: spectrum arrays
// passed by value, a uniform-bounded `<=` band loop and combo-gated uniforms.
const AUDIO_VERTEX: &str = r#"
// [COMBO] {"material":"audio","combo":"AUDIOPROCESSING","default":0}
attribute vec3 a_Position;
attribute vec2 a_TexCoord;
uniform mat4 g_ModelViewProjectionMatrix;
varying vec2 uv;
#if AUDIOPROCESSING
varying float v_Level;
uniform float g_AudioSpectrum16Left[16];
uniform float g_AudioSpectrum16Right[16];
uniform float g_BandLow; // {"material":"bandlow","default":0,"int":true}
uniform float g_BandHigh; // {"material":"bandhigh","default":3,"int":true}
uniform float g_Gain; // {"material":"gain","default":1}
float bandAverage(float left[16], float right[16]) {
    float total = 0.0;
    for (int band = int(g_BandLow); band <= int(g_BandHigh); ++band) {
        total += left[band] + right[band];
    }
    return total / ((g_BandHigh - g_BandLow + 1.0) * 2.0);
}
#endif
void main() {
    gl_Position = mul(vec4(a_Position, 1.0), g_ModelViewProjectionMatrix);
    uv = a_TexCoord;
#if AUDIOPROCESSING
    v_Level = bandAverage(g_AudioSpectrum16Left, g_AudioSpectrum16Right) * g_Gain;
#endif
}
"#;

// The noise sampler stays declared but is unread with audio on, as in WE pulse.
const AUDIO_FRAGMENT: &str = r#"
uniform sampler2D g_Texture0;
uniform sampler2D g_Texture1; // {"default":"pulse-noise"}
varying vec2 uv;
#if AUDIOPROCESSING
varying float v_Level;
#endif
void main() {
    vec4 color = texSample2D(g_Texture0, uv);
#if AUDIOPROCESSING
    color.rgb += vec3(v_Level, v_Level, v_Level);
#else
    color.rgb += texSample2D(g_Texture1, uv).rgb;
#endif
    gl_FragColor = color;
}
"#;

struct Fixture(PathBuf);

impl Fixture {
    fn new(mask: i32) -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-authored-pulse-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for directory in ["shaders", "materials", "models", "effects/pulse"] {
            std::fs::create_dir_all(root.join(directory)).unwrap();
        }
        let fixture = Self(root);
        fixture.json("project.json", json!({"type":"scene","file":"scene.json"}));
        fixture.scene(json!({"AUDIOPROCESSING":0,"MASK":mask}), json!({}));
        fixture.json(
            "models/source.json",
            json!({"material":"materials/source.json"}),
        );
        fixture.json(
            "materials/source.json",
            json!({"passes":[{"shader":"genericimage2","textures":["source"]}]}),
        );
        fixture.write(
            "shaders/genericimage2.vert",
            include_bytes!("../src/shader/reference/genericimage2.vert"),
        );
        fixture.write(
            "shaders/genericimage2.frag",
            include_bytes!("../src/shader/reference/genericimage2.frag"),
        );
        fixture.json(
            "effects/pulse/effect.json",
            json!({"passes":[{"material":"materials/probe.json"}]}),
        );
        fixture.json("materials/probe.json", json!({"passes":[{"shader":"renamed-pulse-probe","combos":{"AUDIOPROCESSING":1},"textures":[null,"pulse-noise"]}]}));
        fixture.write("shaders/renamed-pulse-probe.vert", VERTEX.as_bytes());
        fixture.write("shaders/renamed-pulse-probe.frag", FRAGMENT.as_bytes());
        // Logical 2x2 content in a padded 4x2 source: authored planning must keep
        // the original metadata for the source-copy normalization.
        fixture.texture("source", 4, 2, 2, 2);
        fixture.texture("pulse-noise", 2, 2, 2, 2);
        fixture.texture("pulse-mask", 2, 2, 2, 2);
        fixture
    }

    /// Replaces the pulse graph with the first-party spectrum probe.
    fn audio_probe(&self) {
        self.json(
            "effects/pulse/effect.json",
            json!({"passes":[{"material":"materials/audio-probe.json"}]}),
        );
        self.json(
            "materials/audio-probe.json",
            json!({"passes":[{"shader":"audio-probe","textures":[null,"pulse-noise"]}]}),
        );
        self.write("shaders/audio-probe.vert", AUDIO_VERTEX.as_bytes());
        self.write("shaders/audio-probe.frag", AUDIO_FRAGMENT.as_bytes());
    }

    fn scene(&self, combos: Value, constants: Value) {
        self.json("scene.json", json!({"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/source.json","size":"2 2","effects":[{"file":"effects/pulse/effect.json","passes":[{"combos":combos,"constantshadervalues":constants}]}]}]}));
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }

    fn json(&self, name: &str, value: Value) {
        self.write(name, &serde_json::to_vec(&value).unwrap());
    }

    fn texture(&self, name: &str, width: u32, height: u32, logical_w: u32, logical_h: u32) {
        let mut texture = b"TEXV0005\0TEXI0001\0".to_vec();
        for n in [0, 2, width, height, logical_w, logical_h, 0] {
            texture.extend_from_slice(&n.to_le_bytes());
        }
        texture.extend_from_slice(b"TEXB0001\0");
        for n in [1, 1, width, height, width * height * 4] {
            texture.extend_from_slice(&n.to_le_bytes());
        }
        // Asymmetric red values support a later fixed-time GPU motion oracle.
        for i in 0..width * height {
            texture.extend_from_slice(&[(17 + i * 29) as u8, 80, 160, 255]);
        }
        self.write(&format!("materials/{name}.tex"), &texture);
    }

    fn load(&self) -> Result<Scene, ContentError> {
        let metadata = wlr_content::load_project(&self.0)?;
        wlr_content::load_scene_with_options(
            &self.0,
            None,
            &metadata,
            &SceneLoadOptions {
                shader_host: &shader_host::InProcess,
                deadline: Instant::now() + Duration::from_secs(30),
                cancel: &(|| false),
            },
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pulse(scene: &Scene) -> &AuthoredPass {
    let [ImageEffect::AuthoredPass(pass)] = scene.images[0].effects.as_slice() else {
        panic!("explicit non-audio instance must retain one authored pass")
    };
    pass
}

#[test]
fn explicit_zero_uses_supplied_source_and_preserves_padded_source_copy() {
    for mask in [0, 1] {
        let fixture = Fixture::new(mask);
        if mask == 0 {
            std::fs::remove_file(fixture.0.join("materials/pulse-mask.tex")).unwrap();
        }
        let scene = fixture.load().unwrap();
        let pass = pulse(&scene);
        assert_eq!(pass.output_extent, [2, 2]);
        let wlr_content::ImageSource::TextureWithInfo { copy, .. } = &scene.images[0].source else {
            panic!("the layer source owns its copy metadata")
        };
        assert_eq!(copy.info.storage, [4, 2]);
        assert_eq!(copy.info.logical, [2, 2]);
        assert_eq!(pass.pipeline.combos["AUDIOPROCESSING"], 0);
        assert_eq!(pass.pipeline.combos["MASK"], mask);
        assert_eq!(pass.pipeline.samplers.len(), if mask == 0 { 2 } else { 3 });
        assert!(matches!(&pass.textures[&0], PassTexture::CurrentImage(_)));
        assert!(pass.textures[&1].asset_texture().is_some());
        assert_eq!(pass.textures.contains_key(&2), mask == 1);
        assert!(
            pass.uniforms
                .iter()
                .any(|block| !block.time_offsets.is_empty())
        );
        assert!(!pass.pipeline.vertex.contains("audioResponse"));
        assert!(!pass.pipeline.vertex.contains("g_AudioSpectrum"));
        assert!(pass.pipeline.closure.iter().any(|stamp| {
            stamp.path == "shaders/renamed-pulse-probe.frag"
                && stamp.sha256 == format!("{:x}", Sha256::digest(FRAGMENT.as_bytes()))
        }));
        assert!(!pass.program.fragment.wgsl.is_empty());
    }
}

#[test]
fn final_case_folded_override_wins_over_material_and_source_defaults() {
    let fixture = Fixture::new(0);
    fixture.scene(
        json!({"AUDIOPROCESSING":1,"audioprocessing":0,"MASK":0}),
        json!({}),
    );
    assert_eq!(
        pulse(&fixture.load().unwrap()).pipeline.combos["AUDIOPROCESSING"],
        0
    );
}

#[test]
fn authored_program_changes_when_supplied_noise_equation_changes() {
    let fixture = Fixture::new(0);
    let original = fixture.load().unwrap();
    let changed = FRAGMENT.replace("g_Time*0.333", "g_Time*0.125");
    assert_ne!(changed, FRAGMENT);
    fixture.write("shaders/renamed-pulse-probe.frag", changed.as_bytes());
    let modified = fixture.load().unwrap();
    assert_ne!(
        pulse(&original).pipeline.source_sha256,
        pulse(&modified).pipeline.source_sha256
    );
    assert_ne!(
        pulse(&original).program.fragment.wgsl,
        pulse(&modified).program.fragment.wgsl
    );
}

#[test]
fn property_animation_pulse_respects_audio_variant_and_effect_visibility() {
    let fixture = Fixture::new(0);
    fixture.audio_probe();
    let fragment = AUDIO_FRAGMENT
        .replace(
            "varying vec2 uv;",
            r#"varying vec2 uv;
uniform float pulseAmount; // {"material":"amount","default":1}
uniform float pulseNoise; // {"material":"noiseamount","default":0}"#,
        )
        .replace(
            "color.rgb += texSample2D(g_Texture1, uv).rgb;",
            "color.rgb = color.rgb * pulseAmount + texSample2D(g_Texture1, uv).rgb * pulseNoise;",
        );
    fixture.write("shaders/audio-probe.frag", fragment.as_bytes());
    let curve = json!({
        "value": 0,
        "animation": {
            "c0": [{"frame": 0, "value": 0}, {"frame": 1, "value": 1}],
            "options": {"fps": 1, "length": 1, "mode": "single"}
        }
    });
    let effect = |audio, visible| {
        json!({
            "file": "effects/pulse/effect.json",
            "visible": visible,
            "passes": [{
                "combos": {"AUDIOPROCESSING": audio},
                "constantshadervalues": {"amount": curve, "noiseamount": curve}
            }]
        })
    };
    fixture.json(
        "scene.json",
        json!({
            "general": {"orthogonalprojection": {"width": 2, "height": 2}},
            "objects": [
                {
                    "image": "models/source.json", "size": "2 2",
                    "effects": [
                        effect(0, json!(true)),
                        effect(3, json!(true)),
                        effect(0, json!({"user": {"condition": "1", "name": "animation"}, "value": true}))
                    ]
                },
                {
                    "name": "Hidden Pulse layer",
                    "image": "models/source.json", "size": "2 2",
                    "visible": {"user": {"condition": "2", "name": "variant"}, "value": false},
                    "effects": [
                        effect(0, json!({"user": {"condition": "1", "name": "variant"}, "value": true}))
                    ]
                }
            ]
        }),
    );
    for enabled in [false, true] {
        fixture.json(
            "project.json",
            json!({"type":"scene","file":"scene.json","general":{"properties":{
                "animation": {"type":"bool", "value": enabled},
                "variant": {"type":"combo", "value":"1", "options":[{"label":"Visible","value":"1"},{"label":"Hidden","value":"2"}]}
            }}}),
        );
        let (scene, warnings) = wlr_content::collect_warnings(|| fixture.load().unwrap());
        assert_eq!(scene.images.len(), 1);
        assert_eq!(scene.images[0].effects.len(), if enabled { 3 } else { 2 });
        assert_eq!(
            scene.property_animation_count(),
            if enabled { 4 } else { 2 }
        );
        assert_eq!(warnings.len(), if enabled { 4 } else { 6 }, "{warnings:?}");
        for key in ["amount", "noiseamount"] {
            assert_eq!(
                warnings
                    .iter()
                    .filter(|warning| {
                        warning
                            .message
                            .contains(&format!("constantshadervalues.{key}:"))
                            && warning
                                .message
                                .contains("selected shader variant does not read")
                    })
                    .count(),
                1,
                "{warnings:?}"
            );
            assert_eq!(
                warnings
                    .iter()
                    .filter(|warning| {
                        warning.asset == "Hidden Pulse layer"
                            && warning
                                .message
                                .contains(&format!("constantshadervalues.{key}: layer is hidden"))
                    })
                    .count(),
                1,
                "{warnings:?}"
            );
            if !enabled {
                assert_eq!(
                    warnings
                        .iter()
                        .filter(|warning| {
                            warning.message.contains(&format!(
                                "effects[2].passes[0].constantshadervalues.{key}:"
                            )) && warning.message.contains("visibility condition is false")
                        })
                        .count(),
                    1,
                    "{warnings:?}"
                );
            }
        }
    }
}

#[test]
fn modified_audio_pulse_routes_to_supplied_source_before_native_execution() {
    let fixture = Fixture::new(0);
    // A modified stage at the native path fails source identity during route
    // planning, so the supplied program compiles instead of a native refusal.
    std::fs::create_dir_all(fixture.0.join("shaders/effects")).unwrap();
    fixture.write("shaders/effects/pulse.vert", VERTEX.as_bytes());
    fixture.scene(json!({"AUDIOPROCESSING":1,"MASK":0}), json!({}));
    let scene = fixture.load().unwrap();
    let pass = pulse(&scene);
    assert_eq!(pass.pipeline.combos["AUDIOPROCESSING"], 1);
    assert!(scene.reads_audio_spectrum());
    let spectrum: Vec<_> = pass
        .uniforms
        .iter()
        .flat_map(|block| &block.audio_spectrum)
        .collect();
    assert_eq!(spectrum.len(), 1);
    assert_eq!(spectrum[0].channel, AudioChannel::Left);
}

#[test]
fn spectrum_probe_binds_both_channels_as_silent_engine_arrays() {
    let fixture = Fixture::new(0);
    fixture.audio_probe();
    fixture.scene(
        json!({"AUDIOPROCESSING":3}),
        json!({"bandlow":1,"bandhigh":2,"gain":0.5}),
    );
    let scene = fixture.load().unwrap();
    let pass = pulse(&scene);
    assert!(scene.reads_audio_spectrum());
    // The declared noise sampler is unread with audio on: no binding, no error.
    assert!(!pass.textures.contains_key(&1));
    let vertex = pass
        .uniforms
        .iter()
        .find(|block| block.binding == 0)
        .expect("vertex block");
    let mut channels: Vec<_> = vertex
        .audio_spectrum
        .iter()
        .map(|audio| (audio.channel, audio.offset))
        .collect();
    channels.sort_by_key(|(_, offset)| *offset);
    assert_eq!(channels.len(), 2);
    assert_eq!(channels[0].0, AudioChannel::Left);
    assert_eq!(channels[1].0, AudioChannel::Right);
    for (_, offset) in &channels {
        let start = *offset as usize;
        let span = &vertex.bytes[start..start + 16 * 16];
        assert!(
            span.iter().all(|byte| *byte == 0),
            "silence is all-zero bands"
        );
    }
    // Dynamic `<=` band loop stays a guarded runtime loop in the final program.
    assert!(pass.program.vertex.wgsl.contains("loop"));
    assert!(pass.program.vertex.wgsl.contains("_we_loop_guard"));
}

#[test]
fn combo_dead_constants_and_scripts_are_inert_and_live_scripts_get_a_host_slot() {
    let fixture = Fixture::new(0);
    fixture.audio_probe();
    // AUDIOPROCESSING=0 compiles out every audio uniform: their authored values
    // and an attached script cannot be observed, as in the editor.
    fixture.scene(
        json!({"AUDIOPROCESSING":0}),
        json!({"gain":2,"bandhigh":{"value":4,"script":"export function update(v){return v;}"}}),
    );
    let scene = fixture.load().unwrap();
    assert!(!scene.reads_audio_spectrum());
    assert!(
        pulse(&scene)
            .uniforms
            .iter()
            .all(|block| block.audio_spectrum.is_empty())
    );
    fixture.scene(
        json!({"AUDIOPROCESSING":1}),
        json!({"gain":{"value":1,"script":"export function update(v){return v;}"}}),
    );
    // A live scripted uniform loads with its authored value and a slot the
    // live script host writes; only that host may run the scene (decision `scenescript/constant-script-scene-program`).
    let scene = fixture.load().unwrap();
    let scripted: Vec<_> = pulse(&scene)
        .uniforms
        .iter()
        .flat_map(|block| &block.scripted)
        .collect();
    assert!(!scripted.is_empty());
    assert!(scripted.iter().all(|s| s.key == "gain"
        && s.components == 1
        && matches!(
            s.owner,
            wlr_content::ScriptOwner::Effect { effect: 0, pass: 0 }
        )));
    assert_eq!(
        scene.script_constant().map(|s| s.key.as_str()),
        Some("gain")
    );
    // A key no uniform of the closure declares remains a strict error.
    fixture.scene(json!({"AUDIOPROCESSING":0}), json!({"unknownkey":1}));
    let error = fixture.load().unwrap_err().to_string();
    assert!(error.contains("unbound_constant: unknownkey"), "{error}");
}

#[test]
fn graph_and_dead_audio_script_remain_explicit_refusals() {
    let fixture = Fixture::new(0);
    fixture.json(
        "effects/pulse/effect.json",
        json!({"passes":[{"material":"materials/probe.json","target":"unexpected"}]}),
    );
    let error = fixture.load().unwrap_err();
    assert!(
        matches!(&error, ContentError::Unsupported { asset, feature }
            if asset == "effects/pulse/effect.json"
                && feature == "input: local_target_unknown: unexpected"),
        "{error}"
    );
    fixture.json(
        "effects/pulse/effect.json",
        json!({"passes":[{"material":"materials/probe.json"}]}),
    );
    fixture.scene(
        json!({"AUDIOPROCESSING":0,"MASK":0}),
        json!({"audioexponent":{"value":1,"script":"return 1;"}}),
    );
    let error = fixture.load().unwrap_err().to_string();
    assert!(error.contains("constant_script"), "{error}");
}

/// Probe with configurable `(name bands, array length)` per channel.
fn wide_probe(fixture: &Fixture, left: (u32, u32), right: (u32, u32)) {
    fixture.audio_probe();
    let vertex = AUDIO_VERTEX
        .replace(
            "g_AudioSpectrum16Left[16]",
            &format!("g_AudioSpectrum{}Left[{}]", left.0, left.1),
        )
        .replace(
            "g_AudioSpectrum16Right[16]",
            &format!("g_AudioSpectrum{}Right[{}]", right.0, right.1),
        )
        .replace(
            "float left[16], float right[16]",
            &format!("float left[{}], float right[{}]", left.1, right.1),
        )
        .replace(
            "bandAverage(g_AudioSpectrum16Left, g_AudioSpectrum16Right)",
            &format!(
                "bandAverage(g_AudioSpectrum{}Left, g_AudioSpectrum{}Right)",
                left.0, right.0
            ),
        );
    fixture.write("shaders/audio-probe.vert", vertex.as_bytes());
    fixture.scene(
        json!({"AUDIOPROCESSING":3}),
        json!({"bandlow":1,"bandhigh":30}),
    );
}

#[test]
fn wide_spectra_bind_as_std140_arrays_of_their_own_resolution() {
    let fixture = Fixture::new(0);
    wide_probe(&fixture, (32, 32), (64, 64));
    let scene = fixture.load().unwrap();
    assert!(scene.reads_audio_spectrum());
    let pass = pulse(&scene);
    let vertex = pass
        .uniforms
        .iter()
        .find(|block| block.binding == 0)
        .expect("vertex block");
    let mut spans = vertex.audio_spectrum.clone();
    spans.sort_by_key(|audio| audio.offset);
    assert_eq!(spans.len(), 2);
    let left = spans
        .iter()
        .find(|audio| audio.channel == AudioChannel::Left)
        .unwrap();
    let right = spans
        .iter()
        .find(|audio| audio.channel == AudioChannel::Right)
        .unwrap();
    assert_eq!(left.resolution, AudioResolution::Bands32);
    assert_eq!(right.resolution, AudioResolution::Bands64);
    // std140 float[N]: one 16-byte slot per band.
    assert_eq!(left.bytes(), 32 * 16);
    assert_eq!(right.bytes(), 64 * 16);
    assert_eq!(right.bytes(), AudioSpectrumUniform::MAX_BYTES);
    for audio in &spans {
        assert_eq!(audio.offset % AudioSpectrumUniform::STRIDE, 0);
        let start = audio.offset as usize;
        let span = &vertex.bytes[start..start + audio.bytes() as usize];
        assert!(span.iter().all(|byte| *byte == 0), "silence is all-zero");
    }
    assert!(spans[0].offset + spans[0].bytes() <= spans[1].offset);
}

#[test]
fn spectrum_with_foreign_band_count_or_length_is_refused() {
    for (left, right, reason) in [
        ((48, 48), (16, 16), "only 16, 32 and 64 bands"),
        (
            (32, 16),
            (16, 16),
            "wrong-type builtin g_AudioSpectrum32Left",
        ),
    ] {
        let fixture = Fixture::new(0);
        wide_probe(&fixture, left, right);
        let error = fixture.load().unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
    }
}

/// Decision `audio/reactivity-static-file-check`: the static analysis follows the instance combo that gates
/// the spectrum, like the loader, so a non-audio pulse is not reactive.
#[test]
fn static_audio_reactivity_follows_the_gating_combo_like_the_loader() {
    let fixture = Fixture::new(0);
    fixture.audio_probe();
    let resolved = || wlr_content::resolve_project(&fixture.0, &Default::default()).unwrap();
    for (combo, reactive) in [(0, false), (1, true), (3, true)] {
        fixture.scene(json!({"AUDIOPROCESSING":combo}), json!({}));
        assert_eq!(
            fixture.load().unwrap().reads_audio_spectrum(),
            reactive,
            "loader, combo {combo}"
        );
        assert_eq!(
            wlr_content::audio_reactivity(&resolved(), None)
                .unwrap()
                .is_reactive(),
            reactive,
            "static, combo {combo}"
        );
    }
    // Without an instance combo the shader's `[COMBO]` default (0) applies.
    fixture.json(
        "scene.json",
        json!({"general":{"orthogonalprojection":{"width":2,"height":2}},
            "objects":[{"image":"models/source.json","size":"2 2",
                "effects":[{"file":"effects/pulse/effect.json","passes":[{}]}]}]}),
    );
    assert!(!fixture.load().unwrap().reads_audio_spectrum());
    assert!(
        !wlr_content::audio_reactivity(&resolved(), None)
            .unwrap()
            .is_reactive()
    );
}
