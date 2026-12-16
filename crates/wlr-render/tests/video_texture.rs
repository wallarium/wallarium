//! Host-decoded frames of a scene video (MP4 in TEX) reach native and authored
//! layers through `SceneRenderer::set_video_frame`; the renderer never shows an
//! empty canvas (decision `text/video-in-tex-out-of-process`).
#[path = "../../wlr-content/tests/support/shader_host.rs"]
mod shader_host;

use std::path::Path;
use std::time::{Duration, Instant};

use wlr_content::{
    AlphaMode, ColorSpace, CpuFrameView, PixelFormat, Scene, SceneLoadOptions, VideoTextureId,
};
use wlr_render::{Gpu, SceneRenderer};

const SHADER_VERT: &[u8] = b"attribute vec3 a_Position;attribute vec2 a_TexCoord;uniform mat4 g_ModelViewProjectionMatrix;varying vec2 uv;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}";
const SHADER_FRAG: &[u8] =
    b"uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}";

/// Corpus layout (3122339805): TEXB0003, one raw 2x2 mip holding bytes that
/// open with an MP4 `ftyp` box; flags clamp + nearest + video. The renderer
/// never reads the stream: the host decodes it.
fn video_tex() -> Vec<u8> {
    let mut payload = 16u32.to_be_bytes().to_vec();
    payload.extend_from_slice(b"ftypisom\0\0\x02\0");
    let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
    let words = |tex: &mut Vec<u8>, words: &[u32]| {
        for word in words {
            tex.extend_from_slice(&word.to_le_bytes());
        }
    };
    words(&mut tex, &[0, 0x23, 2, 2, 2, 2, 0]);
    tex.extend_from_slice(b"TEXB0003\0");
    words(
        &mut tex,
        &[1, u32::MAX, 1, 2, 2, 0, 0, payload.len() as u32],
    );
    tex.extend_from_slice(&payload);
    tex
}

/// A 4x2 scene: the left half is a native `genericimage2` layer, the right half
/// a `genericimage3` authored base with one identity effect, both over one TEX.
fn load(root: &Path) -> Scene {
    for dir in ["models", "materials", "shaders"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let files: [(&str, &[u8]); 11] = [
        ("project.json", br#"{"type":"scene","file":"scene.json"}"#),
        (
            "scene.json",
            br#"{"general":{"orthogonalprojection":{"width":4,"height":2}},"objects":[
                {"image":"models/native.json","origin":"1 1 0","size":"2 2"},
                {"image":"models/authored.json","origin":"3 1 0","size":"2 2",
                 "effects":[{"file":"effect.json","passes":[{}]}]}]}"#,
        ),
        (
            "models/native.json",
            br#"{"material":"materials/native.json"}"#,
        ),
        (
            "materials/native.json",
            br#"{"passes":[{"shader":"genericimage2","blending":"normal","textures":["clip"]}]}"#,
        ),
        (
            "models/authored.json",
            br#"{"material":"materials/authored.json"}"#,
        ),
        (
            "materials/authored.json",
            br#"{"passes":[{"shader":"genericimage3","blending":"normal","textures":["clip"]}]}"#,
        ),
        (
            "effect.json",
            br#"{"passes":[{"material":"materials/effect.json"}]}"#,
        ),
        (
            "materials/effect.json",
            br#"{"passes":[{"shader":"genericimage3"}]}"#,
        ),
        ("shaders/genericimage3.vert", SHADER_VERT),
        ("shaders/genericimage3.frag", SHADER_FRAG),
        ("materials/clip.tex", &video_tex()),
    ];
    for (name, bytes) in files {
        std::fs::write(root.join(name), bytes).unwrap();
    }
    let reference =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../wlr-content/src/shader/reference");
    for name in ["genericimage2.vert", "genericimage2.frag"] {
        std::fs::copy(reference.join(name), root.join("shaders").join(name)).unwrap();
    }
    let metadata = wlr_content::load_project(root).unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(60),
        cancel: &(|| false),
    };
    wlr_content::load_scene_with_options(root, None, &metadata, &options).unwrap()
}

/// Asymmetric 2x2 RGBA rows behind `pad` bytes of row padding each.
fn padded(rows: [[[u8; 4]; 2]; 2], pad: usize) -> Vec<u8> {
    rows.iter()
        .flat_map(|row| {
            row.iter()
                .flatten()
                .copied()
                .chain(std::iter::repeat_n(0xAA, pad))
        })
        .collect()
}

fn frame(pixels: &[u8], width: u32, height: u32, stride: usize) -> CpuFrameView<'_> {
    CpuFrameView {
        pixels,
        width,
        height,
        stride,
        timestamp: Duration::ZERO,
        format: PixelFormat::Rgba8,
        alpha: AlphaMode::Opaque,
        color: ColorSpace::Srgb,
    }
}

/// Both layers show the frame at its native size: each capture row is the
/// frame row twice (native half, authored half).
fn expected(rows: [[[u8; 4]; 2]; 2]) -> Vec<u8> {
    rows.iter()
        .flat_map(|row| row.iter().chain(row.iter()).flatten().copied())
        .collect()
}

#[test]
#[ignore = "requires a Vulkan GPU; run explicitly as the image gate"]
fn host_frames_reach_native_and_authored_video_layers() {
    let dir = tempfile::TempDir::new().unwrap();
    let scene = load(dir.path());
    let [video] = scene.video_textures().try_into().expect("one shared video");
    let id = video.id;
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan hardware required for image gate");
    let mut renderer = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
        .expect("video scene renderer");
    assert_eq!(renderer.video_textures(), [id]);
    assert!(renderer.has_animated_images(), "host playback animates");
    for image in 0..2 {
        assert!(
            renderer
                .set_texture_animation(image, Some(Duration::ZERO))
                .is_err(),
            "image {image}: a video has no script-owned position"
        );
    }

    let no_frame = format!("video texture {id} has no frame");
    let error = renderer
        .capture(&gpu, [4, 2], Duration::ZERO, 0)
        .unwrap_err();
    assert!(error.to_string().contains(&no_frame), "{error}");

    let a = [
        [[255, 0, 0, 255], [0, 255, 0, 255]],
        [[0, 0, 255, 255], [17, 31, 57, 255]],
    ];
    let b = [
        [[2, 128, 254, 255], [255, 255, 0, 255]],
        [[255, 0, 255, 255], [0, 255, 255, 255]],
    ];
    let frame_a = padded(a, 8);
    let wrong_size = vec![0; 4 * 2 * 4];
    let refusals = [
        (
            id,
            frame(&wrong_size, 4, 2, 16),
            "differs from its 2x2 extent",
        ),
        (
            VideoTextureId(id.0 + 1),
            frame(&frame_a, 2, 2, 16),
            "not shown",
        ),
        (
            id,
            CpuFrameView {
                alpha: AlphaMode::Premultiplied,
                ..frame(&frame_a, 2, 2, 16)
            },
            "not straight sRGB RGBA8",
        ),
        (
            id,
            CpuFrameView {
                format: PixelFormat::Bgra8,
                ..frame(&frame_a, 2, 2, 16)
            },
            "not straight sRGB RGBA8",
        ),
    ];
    for (target, refused, reason) in refusals {
        let error = renderer.set_video_frame(&gpu, target, refused).unwrap_err();
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }
    let error = renderer
        .capture(&gpu, [4, 2], Duration::ZERO, 0)
        .unwrap_err();
    assert!(
        error.to_string().contains(&no_frame),
        "refused frames write nothing: {error}"
    );

    renderer
        .set_video_frame(&gpu, id, frame(&frame_a, 2, 2, 16))
        .unwrap();
    let actual = renderer.capture(&gpu, [4, 2], Duration::ZERO, 0).unwrap();
    assert_eq!(actual, expected(a), "frame A, padded rows");

    let frame_b = padded(b, 0);
    renderer
        .set_video_frame(&gpu, id, frame(&frame_b, 2, 2, 8))
        .unwrap();
    let actual = renderer
        .capture(&gpu, [4, 2], Duration::from_millis(40), 0)
        .unwrap();
    assert_eq!(actual, expected(b), "frame B replaces A in both layers");
}
