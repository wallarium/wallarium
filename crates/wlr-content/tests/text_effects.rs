//! Text layers enter the same ordered effect chain as decoded image layers.
#[path = "support/shader_host.rs"]
mod shader_host;
#[path = "support/text_effects.rs"]
mod support;

use support::Fixture;
use wlr_content::{ContentError, ImageEffect, ImageSource, TextureAddress};

fn worker() -> &'static shader_host::InProcess {
    &shader_host::InProcess
}

#[test]
fn authored_effect_reads_the_glyph_raster_as_its_initial_source() {
    let with = Fixture::new("cpu-with", true);
    let without = Fixture::new("cpu-without", false);
    let scene = with.load(worker()).unwrap();
    let plain = without.load(worker()).unwrap();
    let [image] = scene.images.as_slice() else {
        panic!("one text layer");
    };
    let [reference] = plain.images.as_slice() else {
        panic!("one text layer");
    };
    assert!(reference.effects.is_empty());
    // The effect changes nothing about the raster or its placement.
    let (
        ImageSource::TextureWithInfo {
            image: raster,
            copy,
        },
        ImageSource::Texture(expected),
    ) = (&image.source, &reference.source)
    else {
        panic!("only the source of an effect chain carries sampling metadata");
    };
    assert_eq!(raster.bytes, expected.rgba);
    assert_eq!(copy.texels, wlr_content::TexelLayout::Rgba8);
    assert_eq!(image.origin, reference.origin);
    assert_eq!(image.size, reference.size);
    let [ImageEffect::AuthoredPass(pass)] = image.effects.as_slice() else {
        panic!("one authored pass: {:?}", image.effects.len());
    };
    let extent = [raster.width, raster.height];
    assert_eq!(pass.output_extent, extent);
    assert_eq!(copy.info.logical, extent);
    assert_eq!(copy.info.storage, extent);
    assert_eq!(copy.info.sampling.address, TextureAddress::ClampToEdge);
}

#[test]
fn authored_text_effect_without_a_shader_worker_is_unsupported() {
    let with = Fixture::new("cpu-noworker", true);
    assert!(matches!(
        wlr_content::load_scene(&with.0, None),
        Err(ContentError::Unsupported { feature, .. }) if feature == "image effect"
    ));
}
