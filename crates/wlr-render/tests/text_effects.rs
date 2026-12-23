//! GPU proof: a text raster passes through an authored image effect.
#![cfg(target_os = "linux")]
#[path = "../../wlr-content/tests/support/text_effects.rs"]
mod support;
use std::{path::PathBuf, time::Duration};
use support::{Fixture, HEIGHT, WIDTH, check_green};
use wlr_render::{Gpu, SceneRenderer};

#[test]
fn green_control_rejects_unchanged_and_shifted_frames() {
    let pixels = (WIDTH * HEIGHT) as usize;
    let mut plain = vec![0u8; pixels * 4];
    for pixel in plain.as_chunks_mut::<4>().0.iter_mut().take(100) {
        *pixel = [255, 255, 255, 255];
    }
    let green: Vec<u8> = plain
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [0, p[1], 0, p[3]])
        .collect();
    assert_eq!(check_green(&plain, &green), Ok(100));
    assert!(check_green(&plain, &plain).is_err(), "no effect must fail");
    let mut shifted = green.clone();
    shifted.rotate_right(4);
    assert!(
        check_green(&plain, &shifted).is_err(),
        "moved glyphs must fail"
    );
    assert!(check_green(&vec![0; pixels * 4], &vec![0; pixels * 4]).is_err());
}

#[test]
#[ignore = "requires Vulkan GPU and WLR_SHADER_WORKER (built wlr-shader-worker); ENV only"]
fn authored_effect_recolors_text_without_moving_it() -> Result<(), String> {
    let worker = PathBuf::from(
        std::env::var_os("WLR_SHADER_WORKER").ok_or("WLR_SHADER_WORKER must name the worker")?,
    );
    let with = Fixture::new("gpu-with", true);
    let without = Fixture::new("gpu-without", false);
    let green_scene = with
        .load(&wlr_shader_worker::ShaderWorkerLauncher::new(&worker))
        .map_err(|e| e.to_string())?;
    let plain_scene = without
        .load(&wlr_shader_worker::ShaderWorkerLauncher::new(&worker))
        .map_err(|e| e.to_string())?;
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|e| e.to_string())?;
    let capture = |scene: &wlr_content::Scene| -> Result<Vec<u8>, String> {
        let mut renderer = SceneRenderer::new(&gpu, scene, wgpu::TextureFormat::Rgba8Unorm)
            .map_err(|e| e.to_string())?;
        renderer
            .capture(&gpu, [WIDTH, HEIGHT], Duration::ZERO, 0)
            .map_err(|e| e.to_string())
    };
    let plain = capture(&plain_scene)?;
    let green = capture(&green_scene)?;
    if let Some(directory) = std::env::var_os("WLR_TEXT_EFFECT_OUTPUT_DIR") {
        let directory = PathBuf::from(directory);
        std::fs::write(directory.join("plain.rgba"), &plain).map_err(|e| e.to_string())?;
        std::fs::write(directory.join("green.rgba"), &green).map_err(|e| e.to_string())?;
    }
    let glyph = check_green(&plain, &green)?;
    eprintln!("text effect GPU proof: {glyph} opaque glyph pixels recolored in place");
    Ok(())
}

/// The text raster as loaded, mirrored left to right: same extent, other pixels.
fn mirrored_raster(scene: &wlr_content::Scene) -> Result<wlr_content::DecodedImage, String> {
    let [image] = scene.images.as_slice() else {
        return Err("one text layer".into());
    };
    let (extent, pixels) = match &image.source {
        wlr_content::ImageSource::Texture(raster) => ([raster.width, raster.height], &raster.rgba),
        wlr_content::ImageSource::TextureWithInfo { image, .. } => {
            ([image.width, image.height], &image.bytes)
        }
        _ => return Err("text raster source".into()),
    };
    let row = extent[0] as usize * 4;
    let mut rgba = Vec::with_capacity(pixels.len());
    for line in pixels.chunks_exact(row) {
        for pixel in line.as_chunks::<4>().0.iter().rev() {
            rgba.extend_from_slice(pixel);
        }
    }
    Ok(wlr_content::DecodedImage {
        width: extent[0],
        height: extent[1],
        rgba,
    })
}

#[test]
#[ignore = "requires Vulkan GPU and WLR_SHADER_WORKER (built wlr-shader-worker); ENV only"]
fn replaced_text_raster_passes_through_the_prepared_effect_chain() -> Result<(), String> {
    let worker = PathBuf::from(
        std::env::var_os("WLR_SHADER_WORKER").ok_or("WLR_SHADER_WORKER must name the worker")?,
    );
    let with = Fixture::new("gpu-live-with", true);
    let without = Fixture::new("gpu-live-without", false);
    let green_scene = with
        .load(&wlr_shader_worker::ShaderWorkerLauncher::new(&worker))
        .map_err(|e| e.to_string())?;
    let plain_scene = without
        .load(&wlr_shader_worker::ShaderWorkerLauncher::new(&worker))
        .map_err(|e| e.to_string())?;
    let mirrored = mirrored_raster(&plain_scene)?;
    if mirrored_raster(&green_scene)?.rgba != mirrored.rgba {
        return Err("both scenes must load the same raster".into());
    }
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|e| e.to_string())?;
    let new = |scene: &wlr_content::Scene| {
        SceneRenderer::new(&gpu, scene, wgpu::TextureFormat::Rgba8Unorm).map_err(|e| e.to_string())
    };
    let capture = |renderer: &mut SceneRenderer| {
        renderer
            .capture(&gpu, [WIDTH, HEIGHT], Duration::ZERO, 0)
            .map_err(|e| e.to_string())
    };
    let mut green = new(&green_scene)?;
    let mut plain = new(&plain_scene)?;
    let before = capture(&mut green)?;
    // Another extent than the prepared chain source is refused unchanged.
    let wrong = wlr_content::DecodedImage {
        width: mirrored.width + 1,
        height: mirrored.height,
        rgba: vec![255; (mirrored.width as usize + 1) * mirrored.height as usize * 4],
    };
    if green.replace_image_texture(&gpu, 0, &wrong).is_ok() {
        return Err("a chain source of another extent must be refused".into());
    }
    if capture(&mut green)? != before {
        return Err("a refused replacement changed the frame".into());
    }
    green
        .replace_image_texture(&gpu, 0, &mirrored)
        .map_err(|e| e.to_string())?;
    plain
        .replace_image_texture(&gpu, 0, &mirrored)
        .map_err(|e| e.to_string())?;
    let after = capture(&mut green)?;
    if after == before {
        return Err("the replaced raster did not reach the frame".into());
    }
    let glyph = check_green(&capture(&mut plain)?, &after)?;
    eprintln!("live text effect GPU proof: {glyph} glyph pixels of the new raster recolored");
    Ok(())
}
