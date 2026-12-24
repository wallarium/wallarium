//! Independent immutable fixture consumer; no GPU or compiler worker required.
use super::*;
use crate::{Limits, ParticleAtlasFormat};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
#[path = "../tests/support/particle_atlas.rs"]
mod fixture;
use fixture::{AtlasFixture, Layout, Variant};

struct Root(PathBuf);
impl Root {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "wlr-particle-atlas-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .expect("new private test input directory");
        Self(path)
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        let path = self.0.join(name);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().unwrap())
            .unwrap();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }
    fn atlas(&self, fixture: &AtlasFixture) {
        self.write(fixture::TEXTURE_ASSET, fixture.tex());
        self.write(fixture::SIDECAR_ASSET, fixture.sidecar());
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn decode(fixture: &AtlasFixture) -> PreparedAtlas {
    crate::texture::decode_particle_atlas(
        fixture.tex(),
        Some(fixture.sidecar()),
        "sheet.tex",
        Limits::default(),
        &mut || Ok(()),
    )
    .unwrap()
}
#[test]
fn all_three_containers_preserve_authored_mips_raw_channels_basis_and_exact_age_intervals() {
    for variant in [Variant::Texs2R8Zero, Variant::Texs3R8, Variant::Texs3Rg88] {
        for layout in [Layout::WideCells, Layout::RotatedCells90] {
            let input = AtlasFixture::new(variant, layout, 0);
            let atlas = decode(&input);
            assert_eq!(atlas.pages().len(), 1);
            assert_eq!(atlas.pages()[0].mips.len(), 6);
            assert_eq!(atlas.pages()[0].info.storage, layout.page_extent());
            assert_eq!(atlas.metadata().logical_extent(), [4, 2]);
            assert_eq!(atlas.metadata().cycle_duration(), Duration::from_secs(1));
            assert_eq!(atlas.metadata().frame_count(), 64);
            assert!(atlas.decoded_bytes() > input.rgba_page_charge());
            for index in 0..64 {
                let begin = index * 15_625_000;
                let frame = atlas.metadata().frame_at(Duration::from_nanos(begin));
                let (origin, x, y) = layout.frame_geometry(index as u32);
                assert_eq!(
                    (frame.origin(), frame.basis_x(), frame.basis_y()),
                    (origin, x, y)
                );
                let just_before = atlas
                    .metadata()
                    .frame_at(Duration::from_nanos(begin + 15_624_999));
                assert!(std::ptr::eq(frame, just_before));
            }
            assert!(std::ptr::eq(
                atlas.metadata().frame_at(Duration::from_secs(1)),
                &atlas.metadata().frames()[0]
            ));
            for (level, image) in atlas.pages()[0].mips.iter().enumerate() {
                assert_eq!([image.width, image.height], input.mips()[level].extent);
                let start = if level == 0 && layout == Layout::RotatedCells90 {
                    4
                } else {
                    0
                };
                let pixel = &image.bytes[start..start + 4];
                if atlas.format() == ParticleAtlasFormat::R8 {
                    assert_eq!(
                        pixel,
                        [[32, 50, 81, 112, 143, 174][level], 0, 0, 255],
                        "R8 global decoded channels stay raw"
                    );
                } else {
                    assert_eq!(
                        pixel,
                        [
                            [16, 36, 65, 94, 123, 152][level],
                            [32, 50, 81, 112, 143, 174][level],
                            0,
                            255
                        ],
                        "RG88 global channels are not particle-recolored"
                    );
                }
            }
        }
    }
}
#[test]
fn scene_registry_charges_one_atlas_for_fifty_five_systems_and_keeps_source_roots_distinct() {
    let root = Root::new();
    let input = AtlasFixture::new(Variant::Texs3R8, Layout::WideCells, 0);
    root.atlas(&input);
    let assets = Assets::open(&root.0, None, Limits::default()).unwrap();
    let mut registry = AtlasRegistry::default();
    let mut budget = 0;
    let mut first = None;
    for _ in 0..55 {
        let ParticleTexture::Atlas(id) = registry
            .load(&assets, fixture::TEXTURE_NAME, &mut budget, &mut || Ok(()))
            .unwrap()
        else {
            panic!("atlas fixture must produce ID")
        };
        assert!(first.is_none_or(|first| first == id));
        first = Some(id);
    }
    assert_eq!(registry.resources.len(), 1);
    assert_eq!(budget, registry.resources[0].decoded_bytes());
    let other = Root::new();
    let other_input = AtlasFixture::new(Variant::Texs3R8, Layout::WideCells, 1);
    other.atlas(&other_input);
    let mut another = AtlasRegistry::default();
    let other_assets = Assets::open(&other.0, None, Limits::default()).unwrap();
    let mut other_budget = 0;
    another
        .load(
            &other_assets,
            fixture::TEXTURE_NAME,
            &mut other_budget,
            &mut || Ok(()),
        )
        .unwrap();
    assert_ne!(
        registry.resources[0].pages()[0].mips[0].bytes,
        another.resources[0].pages()[0].mips[0].bytes
    );
    assert_ne!(
        registry.resources[0].pages()[0].mips[0].bytes.as_ptr(),
        another.resources[0].pages()[0].mips[0].bytes.as_ptr()
    );
    // Tight admission charges retained metadata as well as all page/mip pixels.
    let tight = Assets::open(
        &root.0,
        None,
        Limits {
            scene_decoded_bytes: budget - 1,
            ..Limits::default()
        },
    )
    .unwrap();
    let mut tight_budget = 0;
    assert!(
        AtlasRegistry::default()
            .load(
                &tight,
                fixture::TEXTURE_NAME,
                &mut tight_budget,
                &mut || Ok(())
            )
            .is_err()
    );
}
#[test]
fn malformed_timing_ranges_and_cancellation_never_become_first_frame_success() {
    let input = AtlasFixture::new(Variant::Texs2R8Zero, Layout::WideCells, 0);
    assert!(
        crate::texture::decode_particle_atlas(
            input.tex(),
            None,
            "missing-cycle",
            Limits::default(),
            &mut || Ok(())
        )
        .is_err()
    );
    assert!(
        crate::texture::decode_particle_atlas(
            input.tex(),
            Some(b"{"),
            "bad-sidecar",
            Limits::default(),
            &mut || Ok(())
        )
        .is_err()
    );
    for length in [
        0,
        18,
        26,
        42,
        55,
        input.suffix_offset(),
        input.tex().len() - 1,
    ] {
        assert!(
            crate::texture::decode_particle_atlas(
                &input.tex()[..length],
                Some(input.sidecar()),
                "truncated",
                Limits::default(),
                &mut || Ok(())
            )
            .is_err()
        );
    }
    let mut bad_declared = input.tex().to_vec();
    let mip = input.mips()[0];
    bad_declared[mip.payload_offset - 8..mip.payload_offset - 4]
        .copy_from_slice(&((mip.source_bytes + 1) as u32).to_le_bytes());
    assert!(
        crate::texture::decode_particle_atlas(
            &bad_declared,
            Some(input.sidecar()),
            "bad-declared",
            Limits::default(),
            &mut || Ok(())
        )
        .is_err()
    );
    let mut bad_page = input.tex().to_vec();
    let page_offset = input.suffix_offset() + 13;
    bad_page[page_offset..page_offset + 4].copy_from_slice(&1u32.to_le_bytes());
    assert!(
        crate::texture::decode_particle_atlas(
            &bad_page,
            Some(input.sidecar()),
            "bad-page",
            Limits::default(),
            &mut || Ok(())
        )
        .is_err()
    );
    for stop in [1, 4, 15, 40] {
        let mut checks = 0;
        let error = crate::texture::decode_particle_atlas(
            input.tex(),
            Some(input.sidecar()),
            "cancel",
            Limits::default(),
            &mut || {
                checks += 1;
                if checks == stop {
                    Err(invalid("cancel", "owned cancellation sentinel"))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("owned cancellation sentinel"));
    }
    let mut unknown = input.tex().to_vec();
    unknown[22..26].copy_from_slice(&(4u32 | 32).to_le_bytes());
    assert!(
        crate::texture::decode_particle_atlas(
            &unknown,
            Some(input.sidecar()),
            "video",
            Limits::default(),
            &mut || Ok(())
        )
        .unwrap_err()
        .to_string()
        .contains("flags")
    );
}

#[test]
fn alpha_priority_does_not_change_how_a_sheet_is_read() {
    for variant in [Variant::Texs3R8, Variant::Texs3Rg88] {
        let input = AtlasFixture::new(variant, Layout::WideCells, 0);
        let plain = decode(&input);
        let mut flagged = input.tex().to_vec();
        flagged[24] |= 0x08; // 0x80000
        let flagged = crate::texture::decode_particle_atlas(
            &flagged,
            Some(input.sidecar()),
            "sheet.tex",
            Limits::default(),
            &mut || Ok(()),
        )
        .unwrap();
        assert_eq!(flagged.format(), plain.format());
        assert_eq!(flagged.metadata().frames(), plain.metadata().frames());
        assert_eq!(flagged.pages()[0].mips, plain.pages()[0].mips);
    }
}

#[test]
fn a_static_sprite_reads_its_channels_by_format_whatever_its_flags() {
    let tex = |format: u32, flags: u32, pixels: &[u8]| {
        let mut out = b"TEXV0005\0TEXI0001\0".to_vec();
        for n in [format, flags, 2, 1, 2, 1, 0] {
            out.extend(n.to_le_bytes());
        }
        out.extend(b"TEXB0001\0");
        for n in [1, 1, 2, 1, pixels.len() as u32] {
            out.extend(n.to_le_bytes());
        }
        out.extend(pixels);
        out
    };
    let cases: [(u32, &[u8], [u8; 8]); 3] = [
        (9, &[17, 200], [255, 255, 255, 17, 255, 255, 255, 200]),
        (8, &[17, 200, 90, 30], [17, 17, 17, 200, 90, 90, 90, 30]),
        (0, &[1, 2, 3, 4, 5, 6, 7, 8], [1, 2, 3, 4, 5, 6, 7, 8]),
    ];
    for (format, pixels, expected) in cases {
        for flags in [2, 0x80002] {
            let root = Root::new();
            root.write("materials/sprite.tex", &tex(format, flags, pixels));
            let assets = Assets::open(&root.0, None, Limits::default()).unwrap();
            let mut budget = 0;
            let texture = AtlasRegistry::default()
                .load(&assets, "sprite", &mut budget, &mut || Ok(()))
                .unwrap();
            let ParticleTexture::SharedStatic(texture) = texture else {
                panic!("a static sprite");
            };
            assert_eq!(texture.image().rgba, expected, "format {format} {flags:#x}");
            assert_eq!(budget, expected.len());
        }
    }
}

/// One unpadded embedded image page (TEX storage is padded), as in Workshop
/// rain sheets: TEXB0003 with FreeImage id 13 (PNG).
fn embedded_atlas(embedded: u32, format: u32, page: [u32; 2]) -> (Vec<u8>, Vec<u8>) {
    let rgba: Vec<u8> = (0u8..6)
        .flat_map(|i| [i * 40, 255 - i * 40, 7, 200])
        .collect();
    let mut png = Vec::new();
    image::RgbaImage::from_raw(3, 2, rgba.clone())
        .unwrap()
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
    for value in [format, 4 | 2, 4, 2, 3, 2, 0] {
        tex.extend(value.to_le_bytes());
    }
    tex.extend(b"TEXB0003\0");
    for value in [1, embedded, 1, page[0], page[1], 0, 0, png.len() as u32] {
        tex.extend(value.to_le_bytes());
    }
    tex.extend(&png);
    tex.extend(b"TEXS0003\0");
    for value in [1u32, 3, 2, 0] {
        tex.extend(value.to_le_bytes());
    }
    for value in [1f32, 0., 0., 3., 0., 0., 2.] {
        tex.extend(value.to_le_bytes());
    }
    (tex, rgba)
}

#[test]
fn embedded_png_page_decodes_unpadded_and_other_media_profiles_refuse() {
    let (tex, rgba) = embedded_atlas(13, 0, [3, 2]);
    let atlas = crate::texture::decode_particle_atlas(
        &tex,
        None,
        "rain.tex",
        Limits::default(),
        &mut || Ok(()),
    )
    .unwrap();
    let page = &atlas.pages()[0];
    assert_eq!(page.info.storage, [3, 2]);
    assert_eq!(page.info.logical, [3, 2]);
    assert_eq!(page.mips[0].bytes, rgba);
    for (tex, needle) in [
        // Embedded R8 has no single channel meaning; other ids are not images.
        (embedded_atlas(13, 9, [3, 2]).0, "embedded media"),
        (embedded_atlas(35, 0, [3, 2]).0, "embedded media"),
        // The decoded page must be the logical (unpadded) extent.
        (embedded_atlas(13, 0, [4, 2]).0, "page extent"),
    ] {
        let error = crate::texture::decode_particle_atlas(
            &tex,
            None,
            "rain.tex",
            Limits::default(),
            &mut || Ok(()),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(needle), "{error}");
    }
}
