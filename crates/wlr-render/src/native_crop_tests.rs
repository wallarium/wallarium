//! First-party padding regression. Literal logical rows are independent of the
//! renderer copy shader; no camera, quad or final composite UV correction is used.
use super::*;
use wlr_content::{
    ImageSource, MaterialLevel, SourceCopy, TextureAddress, TextureFilter, TextureInfo,
    TextureSampling,
};

const LOGICAL: [u32; 2] = [7, 5];
const STORAGE: [u32; 2] = [11, 9];
const PADDING: [u8; 4] = [251, 3, 241, 255];

fn logical_pixel(x: u32, y: u32) -> [u8; 4] {
    [
        21 + 20 * x as u8,
        31 + 20 * y as u8,
        40 + 10 * (x + y) as u8,
        255,
    ]
}
fn expected(tint: bool) -> Vec<u8> {
    let mut pixels = Vec::new();
    for y in 0..LOGICAL[1] {
        for x in 0..LOGICAL[0] {
            let [r, g, b, a] = logical_pixel(x, y);
            pixels.extend(if tint {
                [
                    (r + 51) / 2,
                    ((u16::from(g) + 153) / 2) as u8,
                    (b + 102) / 2,
                    a,
                ]
            } else {
                [r, g, b, a]
            });
        }
    }
    pixels
}
fn info(storage: [u32; 2]) -> TextureInfo {
    TextureInfo {
        storage,
        logical: LOGICAL,
        flags: 2,
        sampling: TextureSampling {
            address: TextureAddress::ClampToEdge,
            mag: TextureFilter::Linear,
            min: TextureFilter::Linear,
            mip: TextureFilter::Linear,
        },
        mip_extents: vec![storage],
    }
}
fn source(storage: [u32; 2]) -> ImageSource {
    let mut rgba = PADDING.repeat((storage[0] * storage[1]) as usize);
    for y in 0..LOGICAL[1] {
        for x in 0..LOGICAL[0] {
            let offset = ((y * storage[0] + x) * 4) as usize;
            rgba[offset..offset + 4].copy_from_slice(&logical_pixel(x, y));
        }
    }
    ImageSource::TextureWithInfo {
        image: MaterialLevel {
            width: storage[0],
            height: storage[1],
            bytes: rgba,
        },
        copy: SourceCopy {
            texels: wlr_content::TexelLayout::Rgba8,
            info: info(storage),
            additional_mips: Vec::new(),
        },
    }
}
fn scene(storage: [u32; 2], tint: bool) -> Scene {
    let source = if storage == LOGICAL {
        ImageSource::Texture(DecodedImage {
            width: 7,
            height: 5,
            rgba: expected(false),
        })
    } else {
        source(storage)
    };
    Scene {
        draw_order: None,
        width: LOGICAL[0],
        height: LOGICAL[1],
        clear_color: [0.; 4],
        images: vec![wlr_content::SceneImage {
            initially_visible: true,
            source,
            origin: [3.5, 2.5, 0.],
            parallax_depth: [0.; 2],
            perspective: false,
            size: [7., 5.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: if tint {
                vec![ImageEffect::Tint(wlr_content::Tint {
                    mask: None,
                    alpha: 0.5,
                    color: [0.2, 0.6, 0.4],
                    slot: None,
                    enabled: true,
                    blend_mode: 0,
                })]
            } else {
                Vec::new()
            },
            puppet: None,
            mesh: None,
        }],
        particles: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: None,
        parallax: None,
        shake: None,
    }
}
fn difference(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .map(|(&x, &y)| x.abs_diff(y))
        .max()
        .unwrap_or(0)
}

// Independent f64 clamp/bilinear reference used only for wrong-UV witnesses.
// The positive oracle remains the literal logical rows above.
fn wrong_sample(storage: [u32; 2], uv: [f64; 2]) -> [u8; 4] {
    let p = std::array::from_fn::<_, 2, _>(|i| uv[i] * f64::from(storage[i]) - 0.5);
    let base = p.map(|v| v.floor() as i32);
    let fraction = p.map(|v| v - v.floor());
    let mut rgba = [0.; 4];
    for (dx, dy, weight) in [
        (0, 0, (1. - fraction[0]) * (1. - fraction[1])),
        (1, 0, fraction[0] * (1. - fraction[1])),
        (0, 1, (1. - fraction[0]) * fraction[1]),
        (1, 1, fraction[0] * fraction[1]),
    ] {
        let x = (base[0] + dx).clamp(0, storage[0] as i32 - 1) as u32;
        let y = (base[1] + dy).clamp(0, storage[1] as i32 - 1) as u32;
        let color = if x < 7 && y < 5 {
            logical_pixel(x, y)
        } else {
            PADDING
        };
        for c in 0..4 {
            rgba[c] += f64::from(color[c]) * weight;
        }
    }
    rgba.map(|v| v.round() as u8)
}

#[test]
fn logical_rows_and_predeclared_full_uv_double_crop_negatives_are_distinct() {
    let reference = expected(false);
    assert_eq!(&reference[..4], &[21, 31, 40, 255]);
    assert_eq!(&reference[reference.len() - 4..], &[141, 111, 140, 255]);
    let mut full_uv = Vec::new();
    let mut double_crop = Vec::new();
    for y in 0..LOGICAL[1] {
        for x in 0..LOGICAL[0] {
            let uv = [(f64::from(x) + 0.5) / 7., (f64::from(y) + 0.5) / 5.];
            full_uv.extend(wrong_sample(STORAGE, uv));
            // A second crop on an already logical-sized target is also wrong.
            double_crop.extend(wrong_sample(LOGICAL, [uv[0] * 7. / 11., uv[1] * 5. / 9.]));
        }
    }
    assert!(difference(&reference, &full_uv) >= 8);
    assert!(difference(&reference, &double_crop) >= 8);
    assert!(difference(&reference, &expected(true)) >= 8);
}

#[test]
fn native_source_copy_reserves_logical_target_and_rejects_invalid_metadata_before_driver() {
    let mut scene = scene(STORAGE, true);
    let layer = &mut scene.images[0];
    let copy = authored::initial_copy(layer)
        .unwrap()
        .expect("native source metadata");
    assert_eq!(copy.info.logical, LOGICAL);
    let ImageSource::TextureWithInfo { image, copy } = &mut layer.source else {
        unreachable!()
    };
    assert_eq!(
        authored::source_bytes(authored::material_level(image), copy, false).unwrap(),
        11 * 9 * 4
    );
    assert_eq!(authored::copy_bytes(copy).unwrap(), 7 * 5 * 4 + 16);
    copy.info.logical = [12, 5];
    assert!(authored::source_bytes(authored::material_level(image), copy, false).is_err());
    copy.info.logical = LOGICAL;
    image.bytes.pop();
    assert!(authored::source_bytes(authored::material_level(image), copy, false).is_err());
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires explicit Root GPU appointment and external timeout/RSS guard"]
fn native_padded_source_is_normalized_before_zero_or_one_native_effect() -> Result<(), String> {
    use std::fs::{DirBuilder, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::path::PathBuf;
    let root = PathBuf::from(
        std::env::var_os("WLR_NATIVE_CROP_EVIDENCE")
            .ok_or("WLR_NATIVE_CROP_EVIDENCE required; no skip-success")?,
    );
    DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .map_err(|e| e.to_string())?;
    let write = |name: &str, bytes: &[u8]| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(root.join(name))
            .map_err(|e| e.to_string())?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| e.to_string())
    };
    // Freeze independent expectations before creating a GPU or observing a pixel.
    write("plain.expected.rgba", &expected(false))?;
    write("tint.expected.rgba", &expected(true))?;
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|e| e.to_string())?;
    write(
        "adapter.txt",
        format!("{:#?}\n", gpu.adapter.get_info()).as_bytes(),
    )?;
    for (name, storage, tint) in [
        ("padded", STORAGE, false),
        ("padded-tint", STORAGE, true),
        ("equal", LOGICAL, false),
        ("equal-tint", LOGICAL, true),
    ] {
        let fixture = scene(storage, tint);
        let mut renderer = SceneRenderer::new(&gpu, &fixture, wgpu::TextureFormat::Rgba8Unorm)
            .map_err(|e| e.to_string())?;
        let actual = renderer
            .capture(&gpu, LOGICAL, Duration::ZERO, 0)
            .map_err(|e| e.to_string())?;
        let reference = expected(tint);
        let max = difference(&actual, &reference);
        write(&format!("{name}.actual.rgba"), &actual)?;
        let mut metrics = format!(
            "extent=7x5 storage={}x{} tint={tint} max_all_rgba_lsb={max} admission=1 exact_alpha=255\n",
            storage[0], storage[1]
        );
        // Immutable initial normalization completes during construction, not each frame.
        let expected_passes = usize::from(tint);
        let pass_count = renderer.images[0].passes.len();
        let logical_targets = renderer.images[0].passes.iter().all(|pass| {
            let output = match pass {
                PreparedPass::Native(p) => p.output,
                PreparedPass::Authored(p) => p.output,
                PreparedPass::Copy { .. } => return false,
            };
            let target = &renderer.targets[output].texture;
            [target.width(), target.height()] == LOGICAL
        });
        metrics.push_str(&format!("all_pass_targets_logical={logical_targets} pass_count={pass_count} expected_pass_count={expected_passes}\n"));
        write(&format!("{name}.metrics.txt"), metrics.as_bytes())?;
        if !logical_targets
            || pass_count != expected_passes
            || max > 1
            || actual.as_chunks::<4>().0.iter().any(|p| p[3] != 255)
        {
            return Err(format!(
                "{name}: logical target/pixel admission failed; evidence retained"
            ));
        }
    }
    Ok(())
}
