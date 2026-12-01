//! Separate first-party Base proof. All sources, expected bytes and wrong variants
//! are fixed before device creation; this does not replay actual flat/flag assets.

use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wlr_content::{ImageEffect, ImageSource, PassContext, PassTexture, Scene, SceneLoadOptions};

use super::{Gpu, PreparedPass, SceneRenderer, readback};

const MAX_LSB: u8 = 1;
const NEGATIVE_LSB: u8 = 8;
// Explicit clear-target transport, rather than an unquantized .3 destination.
const CLEAR: [u8; 4] = [51, 77, 102, 153];
const PALETTE: [[u8; 4]; 32] = [
    [211, 13, 71, 255],
    [17, 193, 53, 255],
    [31, 67, 229, 255],
    [179, 43, 113, 255],
    [73, 211, 29, 255],
    [137, 97, 191, 255],
    [253, 251, 3, 255],
    [7, 241, 239, 255],
    [91, 7, 173, 255],
    [5, 113, 239, 255],
    [137, 181, 23, 255],
    [47, 227, 157, 255],
    [197, 37, 83, 255],
    [61, 149, 211, 255],
    [239, 11, 247, 255],
    [29, 251, 13, 255],
    [251, 3, 241, 255],
    [3, 251, 241, 255],
    [241, 241, 3, 255],
    [251, 127, 3, 255],
    [127, 3, 251, 255],
    [3, 127, 251, 255],
    [251, 3, 127, 255],
    [3, 251, 127, 255],
    [223, 19, 233, 255],
    [19, 233, 223, 255],
    [233, 223, 19, 255],
    [223, 109, 19, 255],
    [109, 19, 223, 255],
    [19, 109, 223, 255],
    [223, 19, 109, 255],
    [19, 223, 109, 255],
];

#[derive(Clone, Copy, Debug)]
enum Kind {
    Procedural,
    CroppedRotated,
    Routed,
    VertexTime,
}

#[derive(Clone, Copy)]
struct Profile {
    name: &'static str,
    kind: Kind,
    scene: [u32; 2],
    extent: [u32; 2],
    color: [f32; 4],
}

const PROFILES: [Profile; 4] = [
    Profile {
        name: "renamed-nonlinear-procedural",
        kind: Kind::Procedural,
        scene: [8, 6],
        extent: [6, 4],
        color: [0.4, 0.6, 0.8, 0.25],
    },
    Profile {
        name: "distinct-asset-zero-crop-pixel-position-rotation",
        kind: Kind::CroppedRotated,
        scene: [20, 14],
        extent: [6, 2],
        color: [0.4, 0.6, 0.8, 0.25],
    },
    Profile {
        name: "base-typed-native-current-effect-routing",
        kind: Kind::Routed,
        scene: [8, 6],
        extent: [6, 4],
        color: [0.5, 1.0, 0.25, 0.25],
    },
    Profile {
        name: "vertex-time-flag-style-uv",
        kind: Kind::VertexTime,
        scene: [14, 8],
        extent: [8, 2],
        color: [0.4, 0.6, 0.8, 0.25],
    },
];

#[derive(Clone, Copy, Debug)]
enum Wrong {
    DefaultHost,
    DoubleTint,
    Premultiply,
    SrcAlphaFinal,
    FullUv,
    ClipBasePosition,
    NoRotation,
    OriginalInsteadOfCurrent,
    NoVertexTime,
}

impl Profile {
    fn times(self) -> &'static [u64] {
        if matches!(self.kind, Kind::VertexTime) {
            &[0, 1]
        } else {
            &[0]
        }
    }
    fn wrong(self, time: u64) -> Vec<Wrong> {
        match self.kind {
            Kind::Procedural => vec![
                Wrong::DefaultHost,
                Wrong::DoubleTint,
                Wrong::Premultiply,
                Wrong::SrcAlphaFinal,
            ],
            Kind::CroppedRotated => vec![
                Wrong::FullUv,
                Wrong::ClipBasePosition,
                Wrong::NoRotation,
                Wrong::DoubleTint,
            ],
            Kind::Routed => vec![Wrong::OriginalInsteadOfCurrent, Wrong::DoubleTint],
            Kind::VertexTime if time == 1 => vec![Wrong::NoVertexTime, Wrong::DoubleTint],
            Kind::VertexTime => vec![Wrong::DoubleTint],
        }
    }
}

fn encode(value: f64) -> u8 {
    (value.clamp(0., 1.) * 255.).round() as u8
}

fn raw(profile: Profile, time: u64, wrong: Option<Wrong>) -> Vec<u8> {
    let [width, height] = profile.extent;
    let mut result = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let mut color = match profile.kind {
                Kind::Procedural => {
                    if matches!(wrong, Some(Wrong::DefaultHost)) {
                        [179, 179, 179, 191]
                    } else {
                        [115, 140, 166, 64]
                    }
                }
                Kind::CroppedRotated => {
                    let u = (f64::from(x) + 0.5) / f64::from(width);
                    let v = (f64::from(y) + 0.5) / f64::from(height);
                    let uv = match wrong {
                        Some(Wrong::FullUv) => [u * 0.875, v * 0.75],
                        Some(Wrong::ClipBasePosition) => [u * 0.5 - 0.0625, v * 0.5 + 0.125],
                        _ => [u * 0.75, v * 0.5],
                    };
                    let sx = (uv[0] * 8.).floor().clamp(0., 7.) as usize;
                    let sy = (uv[1] * 4.).floor().clamp(0., 3.) as usize;
                    PALETTE[sy * 8 + sx]
                }
                Kind::Routed => {
                    if matches!(wrong, Some(Wrong::OriginalInsteadOfCurrent)) {
                        [51, 51, 51, 255]
                    } else {
                        [51, 102, 32, 255]
                    }
                }
                Kind::VertexTime => {
                    // Literal nearest indices from actual pixel-center coordinates:
                    // 8*(a_TexCoord.x*.7 - t*.25); minimum non-boundary gap .05 texel.
                    const T0: [usize; 8] = [0, 1, 1, 2, 3, 3, 4, 5];
                    const T1: [usize; 8] = [0, 0, 0, 0, 1, 1, 2, 3];
                    let index = if time == 0 || matches!(wrong, Some(Wrong::NoVertexTime)) {
                        T0[x as usize]
                    } else {
                        T1[x as usize]
                    };
                    // v=.21*a_TexCoord.y => source-row coordinates .105/.315,
                    // both strictly inside row zero, even with f32 interpolation.
                    PALETTE[index]
                }
            };
            if matches!(wrong, Some(Wrong::Premultiply)) {
                let alpha_byte = f64::from(color[3]);
                for byte in &mut color[..3] {
                    *byte = encode(f64::from(*byte) / 255. * alpha_byte / 255.);
                }
            }
            if matches!(wrong, Some(Wrong::DoubleTint)) {
                for (byte, multiplier) in color.iter_mut().zip(profile.color) {
                    *byte = encode(f64::from(*byte) / 255. * f64::from(multiplier));
                }
            }
            result.extend_from_slice(&color);
        }
    }
    result
}

fn final_pixels(profile: Profile, pixels: &[u8], wrong: Option<Wrong>) -> Vec<u8> {
    let [width, height] = profile.scene;
    let [qw, qh] = profile.extent.map(f64::from);
    let mut result = Vec::new();
    for y in 0..height {
        for x in 0..width {
            // Independent output-center -> bottom-left world -> inverse quad.
            let dx = f64::from(x) + 0.5 - f64::from(width) * 0.5;
            let dy = f64::from(height) * 0.5 - (f64::from(y) + 0.5);
            let rotated = matches!(profile.kind, Kind::CroppedRotated)
                && !matches!(wrong, Some(Wrong::NoRotation));
            let (lx, ly) = if rotated { (dy, -dx) } else { (dx, dy) };
            let u = lx / qw + 0.5;
            let v = 0.5 - ly / qh;
            let color = if !(0. ..1.).contains(&u) || !(0. ..1.).contains(&v) {
                CLEAR
            } else {
                let sx = (u * qw).floor() as usize;
                let sy = (v * qh).floor() as usize;
                let start = (sy * profile.extent[0] as usize + sx) * 4;
                let source: [u8; 4] = pixels[start..start + 4]
                    .try_into()
                    .expect("reference bounds follow quad extent");
                if matches!(profile.kind, Kind::Procedural) {
                    let alpha = f64::from(source[3]) / 255.;
                    std::array::from_fn(|channel| {
                        encode(if channel == 3 {
                            let source_alpha = if matches!(wrong, Some(Wrong::SrcAlphaFinal)) {
                                alpha * alpha
                            } else {
                                alpha
                            };
                            source_alpha + f64::from(CLEAR[3]) / 255. * (1. - alpha)
                        } else {
                            f64::from(source[channel]) / 255. * alpha
                                + f64::from(CLEAR[channel]) / 255. * (1. - alpha)
                        })
                    })
                } else {
                    source
                }
            };
            result.extend_from_slice(&color);
        }
    }
    result
}

fn maximum(actual: &[u8], expected: &[u8]) -> Result<[u8; 4], String> {
    if actual.len() != expected.len() || actual.is_empty() || !actual.len().is_multiple_of(4) {
        return Err("RGBA extent mismatch".into());
    }
    let mut max = [0u8; 4];
    for (index, (&a, &b)) in actual.iter().zip(expected).enumerate() {
        max[index % 4] = max[index % 4].max(a.abs_diff(b));
    }
    Ok(max)
}

fn negative_separation(max: [u8; 4], wrong: Wrong) -> bool {
    if matches!(wrong, Wrong::SrcAlphaFinal) {
        max[3] >= NEGATIVE_LSB
    } else {
        max[..3].iter().copied().max().unwrap_or(0) >= NEGATIVE_LSB
    }
}

fn accepted(max: [u8; 4]) -> bool {
    max.into_iter().all(|error| error <= MAX_LSB)
}

#[test]
fn base_reference_literals_and_wrong_domain_masks_are_frozen_and_nonvacuous() {
    let profile = PROFILES[0];
    let expected = raw(profile, 0, None);
    assert_eq!(&expected[..4], &[115, 140, 166, 64]);
    let output = final_pixels(profile, &expected, None);
    let center = ((profile.scene[1] / 2 * profile.scene[0] + profile.scene[0] / 2) * 4) as usize;
    assert_eq!(&output[center..center + 4], &[67, 93, 118, 179]);
    for profile in PROFILES {
        for &time in profile.times() {
            let pixels = raw(profile, time, None);
            let output = final_pixels(profile, &pixels, None);
            for wrong in profile.wrong(time) {
                let changed = raw(profile, time, Some(wrong));
                let changed = final_pixels(profile, &changed, Some(wrong));
                let max = maximum(&changed, &output).unwrap();
                assert!(
                    negative_separation(max, wrong),
                    "{} {time} {wrong:?}: {max:?}",
                    profile.name
                );
                assert!(!accepted(max));
            }
        }
    }
}

#[test]
fn vertex_time_nearest_indices_have_predeclared_f32_boundary_gaps() {
    let expected = [[0u32, 1, 1, 2, 3, 3, 4, 5], [0u32, 0, 0, 0, 1, 1, 2, 3]];
    for (time, indices) in expected.into_iter().enumerate() {
        for (x, expected) in indices.into_iter().enumerate() {
            let center = (x as f32 + 0.5) / 8.0;
            let texel = (center * 0.7 - time as f32 * 0.25) * 8.0;
            assert_eq!(texel.floor().clamp(0.0, 7.0) as u32, expected);
            if texel > 0.0 {
                let gap = texel.fract().min(1.0 - texel.fract());
                assert!(gap >= 0.049, "x={x},time={time},gap={gap}");
            }
        }
    }
    for y in 0..2 {
        let center = (y as f32 + 0.5) / 2.0;
        let texel = center * 0.3 * 0.7 * 2.0;
        assert_eq!(texel.floor() as u32, 0);
        assert!(texel > 0.1 && texel < 0.32);
    }
}

fn directory(path: &Path) -> Result<(), String> {
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|error| format!("create fresh private directory {}: {error}", path.display()))
}
fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| format!("create {}: {error}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("write {}: {error}", path.display()))
}
fn environment(name: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(
        std::env::var_os(name)
            .ok_or_else(|| format!("{name} is required; missing inputs are not success"))?,
    );
    if !path.is_absolute() {
        return Err(format!("{name} must be absolute"));
    }
    Ok(path)
}
fn check_deadline(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err("internal90s guard expired between operations; no driver-interrupt claim".into())
    } else {
        Ok(())
    }
}

const VERTEX: &str = "uniform mat4 g_ModelViewProjectionMatrix;attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}";

fn tex(profile: Profile) -> Vec<u8> {
    let (storage, logical) = if matches!(profile.kind, Kind::CroppedRotated) {
        ([8u32, 4], [6u32, 2])
    } else {
        ([8, 2], [8, 2])
    };
    let mut bytes = b"TEXV0005\0TEXI0001\0".to_vec();
    for value in [0, 3, storage[0], storage[1], logical[0], logical[1], 0] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes.extend_from_slice(b"TEXB0001\0");
    for value in [1, 1, storage[0], storage[1], storage[0] * storage[1] * 4] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    for color in PALETTE.iter().take((storage[0] * storage[1]) as usize) {
        bytes.extend_from_slice(color);
    }
    bytes
}

fn files(profile: Profile) -> Vec<(String, Vec<u8>)> {
    let [w, h] = profile.extent;
    let vertex: String;
    let fragment;
    let textures;
    match profile.kind {
        Kind::Procedural => {
            vertex = "uniform mat4 g_ModelViewProjectionMatrix;attribute vec3 a_Position;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);}".into();
            fragment = "uniform mediump vec3 g_Color; // {\"default\":\"0.9 0.9 0.9\"}\nuniform float g_Alpha; // {\"default\":1}\nvoid main(){gl_FragColor=vec4(0.5*g_Color+vec3(0.25),g_Alpha<0.5?0.25:0.75);}";
            textures = "";
        }
        Kind::CroppedRotated => {
            vertex = "uniform mat4 g_ModelViewProjectionMatrix;attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=0.5*(a_TexCoord+vec2(a_Position.x/6.0*0.75,(1.0-a_Position.y/2.0)*0.5));}".into();
            fragment = "uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}";
            textures = ",\"textures\":[\"colored\"]";
        }
        Kind::Routed => {
            vertex = "uniform mat4 g_ModelViewProjectionMatrix;attribute vec3 a_Position;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);}".into();
            fragment = "void main(){gl_FragColor=vec4(0.8,0.2,0.4,1.0);}";
            textures = "";
        }
        Kind::VertexTime => {
            vertex = "uniform mat4 g_ModelViewProjectionMatrix;\nuniform float g_Time;\nuniform float g_WaveSpeed; // {\"material\":\"Speed\",\"default\":0.25}\nattribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord*vec2(1.0,0.3)*0.7;uv.x-=g_Time*g_WaveSpeed;}".into();
            fragment = "uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}";
            textures = ",\"textures\":[\"colored\"]";
        }
    }
    let blend = if matches!(profile.kind, Kind::Procedural) {
        "translucent"
    } else {
        "normal"
    };
    let angle = if matches!(profile.kind, Kind::CroppedRotated) {
        std::f64::consts::FRAC_PI_2
    } else {
        0.
    };
    let effects = if matches!(profile.kind, Kind::Routed) {
        ",\"effects\":[{\"file\":\"effect.json\",\"passes\":[{}]}]"
    } else {
        ""
    };
    let scene = format!(
        r#"{{"general":{{"orthogonalprojection":{{"width":{},"height":{}}}}},"objects":[{{"image":"models/base.json","size":"{w} {h}","origin":"{} {} 0","angles":"0 0 {angle}","color":"{} {} {}","alpha":{}{effects}}}]}}"#,
        profile.scene[0],
        profile.scene[1],
        profile.scene[0] as f64 * 0.5,
        profile.scene[1] as f64 * 0.5,
        profile.color[0],
        profile.color[1],
        profile.color[2],
        profile.color[3]
    );
    let mut result = vec![
        ("project.json".into(),br#"{"type":"scene","title":"First-party authored base proof","file":"scene.json"}"#.to_vec()),
        ("scene.json".into(),scene.into_bytes()),
        ("models/base.json".into(),br#"{"material":"materials/base.json"}"#.to_vec()),
        ("materials/base.json".into(),format!(r#"{{"passes":[{{"shader":"renamed-unregistered-material","blending":"{blend}"{textures}}}]}}"#).into_bytes()),
        ("shaders/renamed-unregistered-material.vert".into(),vertex.into_bytes()),
        ("shaders/renamed-unregistered-material.frag".into(),fragment.as_bytes().to_vec()),
    ];
    if !textures.is_empty() {
        result.push(("materials/colored.tex".into(), tex(profile)));
    }
    if matches!(profile.kind, Kind::Routed) {
        result.extend([
            ("effect.json".into(),br#"{"passes":[{"material":"materials/routed.json"}]}"#.to_vec()),
            ("materials/routed.json".into(),br#"{"passes":[{"shader":"another-new-effect"}]}"#.to_vec()),
            ("shaders/another-new-effect.vert".into(),VERTEX.as_bytes().to_vec()),
            ("shaders/another-new-effect.frag".into(),b"uniform sampler2D g_Texture0;uniform vec3 g_Color;varying vec2 uv;void main(){vec4 c=texSample2D(g_Texture0,uv);gl_FragColor=vec4(c.bgr*g_Color,c.a);}".to_vec()),
        ]);
    }
    result
}

fn expected_files(profile: Profile) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut result = Vec::new();
    for &time in profile.times() {
        let pixels = raw(profile, time, None);
        let output = final_pixels(profile, &pixels, None);
        for wrong in profile.wrong(time) {
            let changed = raw(profile, time, Some(wrong));
            let changed = final_pixels(profile, &changed, Some(wrong));
            let max = maximum(&changed, &output)?;
            result.push((format!("t{time}-negative-{wrong:?}.rgba"), changed));
            result.push((format!("t{time}-negative-{wrong:?}.txt"),format!("pre_gpu_max_rgba={max:?}\nminimum_lsb={NEGATIVE_LSB};metric=RGB_except_SrcAlphaFinal_uses_alpha\npositive_predicate_rejected={}\n",!accepted(max)).into_bytes()));
            if accepted(max) || !negative_separation(max, wrong) {
                return Err(format!(
                    "{} {time} {wrong:?}: frozen negative lacks separation {max:?}",
                    profile.name
                ));
            }
        }
        result.push((format!("t{time}-expected-raw.rgba"), pixels));
        result.push((format!("t{time}-expected-final.rgba"), output));
    }
    Ok(result)
}

fn freeze(root: &Path) -> Result<(), String> {
    directory(root)?;
    write_new(&root.join("contract.txt"),format!("max_lsb_all_rgba={MAX_LSB}\nnegative_min_rgb_lsb={NEGATIVE_LSB};SrcAlphaFinal_only_min_alpha_lsb={NEGATIVE_LSB}\nclear_target_rgba8={CLEAR:?}\nScene_clear_color_alpha=.6_via_public_owned_Scene_field_beforeGpu\nBase_raw_straight_RGBA8_replace_then_final_mode_once\nprocedural_raw=[115,140,166,64];inside_final=[67,93,118,179]\nRouted_native_is_typed_fixture_insertion_after_public_loader_not_native_JSON_parser_proof\nvertex_Time_fixture=first_party_flag_style_UV_equation_not_actual_flag_fragment_golden\nCPU_oracles_never_call_production_transform_sampling_or_shader_helpers\nlimits=no_actual_project_or_desktop_count_or_performance_claim\n").as_bytes())?;
    for profile in PROFILES {
        let path = root.join(profile.name);
        directory(&path)?;
        for name in [
            "project",
            "project/materials",
            "project/models",
            "project/shaders",
        ] {
            directory(&path.join(name))?;
        }
        for (name, bytes) in files(profile) {
            write_new(&path.join("project").join(name), &bytes)?;
        }
        // Save each wrong image/metrics before a later check reports failure.
        for &time in profile.times() {
            let expected = final_pixels(profile, &raw(profile, time, None), None);
            write_new(
                &path.join(format!("t{time}-sensitivity-reference.rgba")),
                &expected,
            )?;
            for wrong in profile.wrong(time) {
                let changed = final_pixels(profile, &raw(profile, time, Some(wrong)), Some(wrong));
                let max = maximum(&changed, &expected)?;
                write_new(
                    &path.join(format!("t{time}-sensitivity-{wrong:?}.rgba")),
                    &changed,
                )?;
                write_new(
                    &path.join(format!("t{time}-sensitivity-{wrong:?}.txt")),
                    format!("max_rgba={max:?}\nminimum_lsb={NEGATIVE_LSB};metric=RGB_except_SrcAlphaFinal_uses_alpha\n").as_bytes(),
                )?;
                if accepted(max) || !negative_separation(max, wrong) {
                    return Err(format!(
                        "frozen CPU negative failed: {} {wrong:?}",
                        profile.name
                    ));
                }
            }
        }
        for (name, bytes) in expected_files(profile)? {
            write_new(&path.join(name), &bytes)?;
        }
    }
    Ok(())
}

fn verify_file(path: &Path, expected: &[u8]) -> Result<(), String> {
    let metadata =
        std::fs::metadata(path).map_err(|error| format!("stat {}: {error}", path.display()))?;
    if !metadata.is_file() || metadata.len() != expected.len() as u64 || metadata.len() > 1 << 20 {
        return Err(format!("frozen file extent mismatch: {}", path.display()));
    }
    let actual =
        std::fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    if actual != expected {
        return Err(format!("frozen file bytes changed: {}", path.display()));
    }
    Ok(())
}

fn load_all(root: &Path, worker: &Path, deadline: Instant) -> Result<Vec<Scene>, String> {
    let mut result = Vec::new();
    for profile in PROFILES {
        check_deadline(deadline)?;
        let path = root.join(profile.name);
        for (name, bytes) in files(profile) {
            verify_file(&path.join("project").join(name), &bytes)?;
        }
        for (name, bytes) in expected_files(profile)? {
            verify_file(&path.join(name), &bytes)?;
        }
        let project = path.join("project");
        let metadata = wlr_content::load_project(&project).map_err(|error| error.to_string())?;
        let mut scene = wlr_content::load_scene_with_options(
            &project,
            None,
            &metadata,
            &SceneLoadOptions {
                shader_host: &wlr_shader_worker::ShaderWorkerLauncher::new(worker),
                deadline,
                cancel: &|| false,
            },
        )
        .map_err(|error| error.to_string())?;
        // The public Scene supports RGBA clear; source JSON has an RGB clear only.
        scene.clear_color = CLEAR.map(|value| f32::from(value) / 255.);
        let [image] = scene.images.as_mut_slice() else {
            return Err("proof requires exactly one image".into());
        };
        let ImageSource::AuthoredBase(base) = &image.source else {
            return Err("public loader did not return READY AuthoredBase".into());
        };
        if base.context != PassContext::Base
            || base.output_extent != profile.extent
            || base.source_copy.is_some()
        {
            return Err("READY base domain/extent/reset mismatch".into());
        }
        match profile.kind {
            Kind::CroppedRotated | Kind::VertexTime => {
                let Some(asset) = base.textures.get(&0).and_then(PassTexture::asset_texture) else {
                    return Err("base lacks distinct-color owned Asset0".into());
                };
                let expected = if matches!(profile.kind, Kind::CroppedRotated) {
                    ([8, 4], [6, 2])
                } else {
                    ([8, 2], [8, 2])
                };
                if (asset.info.storage, asset.info.logical) != expected
                    || asset.mips.len() != 1
                    || asset.info.flags != 3
                {
                    return Err("base Asset0 metadata changed".into());
                }
            }
            _ if !base.textures.is_empty() => {
                return Err("procedural base acquired a dummy texture".into());
            }
            _ => {}
        }
        if matches!(profile.kind, Kind::Routed) {
            if !matches!(image.effects.as_slice(),[ImageEffect::AuthoredPass(pass)] if matches!(pass.textures.get(&0),Some(PassTexture::CurrentImage(_))))
            {
                return Err("following effect does not consume CurrentImage0".into());
            }
            // Public typed-native integration, deliberately separate from JSON
            // native shader fingerprint admission, which has its own tests.
            image.effects.insert(
                0,
                ImageEffect::Tint(wlr_content::Tint {
                    enabled: true,
                    alpha: 0.5,
                    color: [0.2, 0.6, 0.4],
                    blend_mode: 0,
                    slot: None,
                    mask: None,
                }),
            );
        }
        result.push(scene);
    }
    Ok(result)
}

fn scoped<T>(gpu: &Gpu, action: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let internal = gpu.device.push_error_scope(wgpu::ErrorFilter::Internal);
    let memory = gpu.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let result = action();
    let errors = [
        pollster::block_on(validation.pop()),
        pollster::block_on(memory.pop()),
        pollster::block_on(internal.pop()),
    ];
    if let Some(error) = errors.into_iter().flatten().next() {
        return Err(error.to_string());
    }
    result
}

fn run_gpu(fixtures: &Path, evidence: &Path, worker: &Path) -> Result<(), String> {
    directory(evidence)?;
    let deadline = Instant::now() + Duration::from_secs(90);
    write_new(&evidence.join("execution-envelope.txt"),format!("fixtures={}\ntrusted_worker_verbatim={}\nexternal_fresh_ELF_source_fixture_bindings_wall_RSS_and_Root_appointment_required\ninternal90s_is_between_operations_not_driver_interrupt\n",fixtures.display(),worker.display()).as_bytes())?;
    // All actual compiler children are retired by the public loader before Gpu.
    let scenes = load_all(fixtures, worker, deadline)?;
    write_new(
        &evidence.join("prepared.txt"),
        b"4 READY public Scene loads; exact generated fixture/expected bytes verified before Gpu\n",
    )?;
    let gpu = match Gpu::new(Gpu::instance(), None) {
        Ok(gpu) => gpu,
        Err(error) => {
            write_new(
                &evidence.join("gpu-init-error.txt"),
                error.to_string().as_bytes(),
            )?;
            return Err(error.to_string());
        }
    };
    write_new(
        &evidence.join("adapter.txt"),
        format!("{:?}\n", gpu.adapter.get_info()).as_bytes(),
    )?;
    for (profile, scene) in PROFILES.into_iter().zip(scenes) {
        check_deadline(deadline)?;
        let path = evidence.join(profile.name);
        directory(&path)?;
        let mut renderer = match scoped(&gpu, || {
            SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
                .map_err(|error| error.to_string())
        }) {
            Ok(renderer) => renderer,
            Err(error) => {
                write_new(&path.join("prepare-error.txt"), error.as_bytes())?;
                return Err(error);
            }
        };
        for &time in profile.times() {
            check_deadline(deadline)?;
            let mut actual_raw = Vec::new();
            let mut actual_final = Vec::new();
            let mut repeated = Vec::new();
            let result = scoped(&gpu, || {
                actual_final = renderer
                    .capture(&gpu, profile.scene, Duration::from_secs(time), 0)
                    .map_err(|error| error.to_string())?;
                let Some(PreparedPass::Authored(last)) = renderer.images[0].passes.last() else {
                    return Err("missing prepared authored final target".into());
                };
                actual_raw = readback(&gpu, &renderer.targets[last.output], profile.extent)
                    .map_err(|error| error.to_string())?;
                check_deadline(deadline)?;
                repeated = renderer
                    .capture(&gpu, profile.scene, Duration::from_secs(time), 0)
                    .map_err(|error| error.to_string())?;
                Ok(())
            });
            write_new(&path.join(format!("t{time}-actual-raw.rgba")), &actual_raw)?;
            write_new(
                &path.join(format!("t{time}-actual-final.rgba")),
                &actual_final,
            )?;
            write_new(&path.join(format!("t{time}-repeat-final.rgba")), &repeated)?;
            let expected_raw = raw(profile, time, None);
            let expected_final = final_pixels(profile, &expected_raw, None);
            let raw_max = maximum(&actual_raw, &expected_raw);
            let final_max = maximum(&actual_final, &expected_final);
            let exact_raw_alpha = actual_raw.len() == expected_raw.len()
                && actual_raw
                    .iter()
                    .skip(3)
                    .step_by(4)
                    .eq(expected_raw.iter().skip(3).step_by(4));
            let exact_repeat = actual_final == repeated;
            write_new(&path.join(format!("t{time}-metrics.txt")),format!("driver_error={:?}\nraw_max_rgba={raw_max:?}\nfinal_max_rgba={final_max:?}\nmax_lsb_all_rgba={MAX_LSB}\nraw_alpha_exact={exact_raw_alpha}\nrepeat_exact={exact_repeat}\n",result.as_ref().err()).as_bytes())?;
            result?;
            if !accepted(raw_max?) || !accepted(final_max?) || !exact_raw_alpha || !exact_repeat {
                return Err(format!(
                    "{} t{time}: positive comparison failed; evidence retained",
                    profile.name
                ));
            }
            for wrong in profile.wrong(time) {
                let changed = final_pixels(profile, &raw(profile, time, Some(wrong)), Some(wrong));
                let max = maximum(&actual_final, &changed)?;
                write_new(
                    &path.join(format!("t{time}-negative-{wrong:?}.txt")),
                    format!(
                        "actual_vs_frozen_wrong_max_rgba={max:?}\npositive_predicate_rejected={}\n",
                        !accepted(max)
                    )
                    .as_bytes(),
                )?;
                if accepted(max) {
                    return Err(format!(
                        "{} t{time}: wrong variant {wrong:?} was indistinguishable",
                        profile.name
                    ));
                }
            }
        }
    }
    write_new(&evidence.join("success.txt"),b"4 public-loader READY scenes; 5 timestamp frames raw/final PASS; exact raw alpha/repeats; frozen wrong variants rejected\n")
}

#[test]
#[ignore = "CPU-only explicit trusted worker and fresh private fixture directory required"]
fn freeze_authored_base_oracles_and_prepare_public_scenes_cpu_only() -> Result<(), String> {
    let fixtures = environment("WLR_BASE_FIXTURES")?;
    let worker = environment("WLR_SHADER_WORKER")?;
    freeze(&fixtures)?;
    let loaded = load_all(&fixtures, &worker, Instant::now() + Duration::from_secs(90))?;
    if loaded.len() != 4 {
        return Err("CPU preparation count mismatch".into());
    }
    write_new(&fixtures.join("cpu-success.txt"),b"CPU-only: 4 public Scene preparations; source, expected masks and negative >=8 frozen; no driver created\n")
}

#[test]
#[ignore = "Root-appointed bounded GPU proof; frozen CPU fixtures plus fresh evidence directory required"]
fn public_loader_authored_base_raw_final_routing_crop_rotation_and_vertex_time()
-> Result<(), String> {
    run_gpu(
        &environment("WLR_BASE_FIXTURES")?,
        &environment("WLR_BASE_EVIDENCE")?,
        &environment("WLR_SHADER_WORKER")?,
    )
}
