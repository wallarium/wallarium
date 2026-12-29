//! First-party bounded particle atlas authoring and independent numeric anchors.
//!
//! No Steam bytes, file I/O, active clock, random generator or production parser.
//! Consumers own temporary roots and shader authority. No 64 cropped RGBA copies.

use std::time::Duration;

use serde_json::{Value, json};

pub const TEXTURE_NAME: &str = "atlas/sheet";
pub const TEXTURE_ASSET: &str = "materials/atlas/sheet.tex";
pub const SIDECAR_ASSET: &str = "materials/atlas/sheet.tex-json";
pub const FRAME_COUNT: u32 = 64;
pub const LOGICAL_EXTENT: [u32; 2] = [4, 2];
pub const CYCLE: Duration = Duration::from_secs(1);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Texs2R8Zero,
    Texs3R8,
    Texs3Rg88,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Eight columns/rows of 4x2 cells, on a 32x16 physical page.
    WideCells,
    /// Eight columns/rows of physical 2x4 cells, each positive90-degree region.
    RotatedCells90,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MipFact {
    pub extent: [u32; 2],
    pub source_bytes: usize,
    pub stored_bytes: usize,
    pub compression: u32,
    pub payload_offset: usize,
}

#[derive(Debug)]
pub struct AuthoredAsset {
    pub name: &'static str,
    pub bytes: Vec<u8>,
}

/// One owned encoded page plus metadata; a salt is a fixture source discriminator.
/// Two callers can author the same relative names with different bytes and retain
/// them in distinct source roots. The production resolver, not this salt, owns IDs.
#[derive(Debug)]
pub struct AtlasFixture {
    pub variant: Variant,
    pub layout: Layout,
    pub source_salt: u8,
    tex: Vec<u8>,
    sidecar: Vec<u8>,
    suffix_offset: usize,
    mips: Vec<MipFact>,
}

impl Variant {
    fn format(self) -> u32 {
        if self == Self::Texs3Rg88 { 8 } else { 9 }
    }
    fn channels(self) -> usize {
        if self == Self::Texs3Rg88 { 2 } else { 1 }
    }
}

impl Layout {
    pub fn page_extent(self) -> [u32; 2] {
        match self {
            Self::WideCells => [32, 16],
            Self::RotatedCells90 => [16, 32],
        }
    }

    /// Independent authored physical-pixel transform, before page normalization.
    pub fn frame_geometry(self, frame: u32) -> ([f32; 2], [f32; 2], [f32; 2]) {
        assert!(frame < FRAME_COUNT);
        let column = frame % 8;
        let row = frame / 8;
        match self {
            Self::WideCells => ([column as f32 * 4., row as f32 * 2.], [4., 0.], [0., 2.]),
            Self::RotatedCells90 => (
                [(column + 1) as f32 * 2., row as f32 * 4.],
                [0., 4.],
                [-2., 0.],
            ),
        }
    }

    /// Expected normalized page UV for a logical point. Texel-center inputs are
    /// `(x+.5)/4,(y+.5)/2`; edges refer to affine boundaries, not texel centers.
    pub fn expected_uv(self, frame: u32, logical_uv: [f32; 2]) -> [f32; 2] {
        let (origin, x, y) = self.frame_geometry(frame);
        let extent = self.page_extent();
        [
            (origin[0] + x[0] * logical_uv[0] + y[0] * logical_uv[1]) / extent[0] as f32,
            (origin[1] + x[1] * logical_uv[0] + y[1] * logical_uv[1]) / extent[1] as f32,
        ]
    }
}

/// Literal stored channels at a logical base-level texel, not decoded RGBA.
/// All64 frames have distinct first-corner mask values; opposite corners differ.
pub fn stored_texel(frame: u32, x: u32, y: u32, source_salt: u8) -> [u8; 2] {
    assert!(frame < FRAME_COUNT && x < 4 && y < 2);
    let mask = 32 + (frame * 3 + u32::from(source_salt) * 17 + x * 19 + y * 53) % 192;
    let luma = 16 + (frame * 5 + u32::from(source_salt) * 23 + x * 31 + y * 47) % 224;
    [luma as u8, mask as u8]
}

/// Expected particle-local format conversion. Not the global TEX pixel decoder:
/// globalR8 remains red storage; this shader interprets R8 as white with R alpha.
pub fn converted_texel(variant: Variant, frame: u32, x: u32, y: u32, salt: u8) -> [u8; 4] {
    let [luma, mask] = stored_texel(frame, x, y, salt);
    if variant == Variant::Texs3Rg88 {
        [luma, luma, luma, mask]
    } else {
        [255, 255, 255, mask]
    }
}

impl AtlasFixture {
    pub fn new(variant: Variant, layout: Layout, source_salt: u8) -> Self {
        let page = layout.page_extent();
        let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
        for value in [variant.format(), 4, page[0], page[1], page[0], page[1], 0] {
            tex.extend(value.to_le_bytes());
        }
        tex.extend(if variant == Variant::Texs2R8Zero {
            b"TEXB0002\0"
        } else {
            b"TEXB0003\0"
        });
        tex.extend(1u32.to_le_bytes()); // One owned atlas page, not64 images.
        if variant != Variant::Texs2R8Zero {
            tex.extend(u32::MAX.to_le_bytes()); // Raw planes, no embedded PNG/JPEG.
        }
        tex.extend(6u32.to_le_bytes());
        let mut mips = Vec::with_capacity(6);
        for level in 0..6 {
            let extent = [(page[0] >> level).max(1), (page[1] >> level).max(1)];
            let pixels = mip_pixels(variant, layout, extent, level, source_salt);
            let compression = u32::from(level < 3);
            let source_bytes = pixels.len();
            let stored = if compression == 1 {
                lz4_flex::block::compress(&pixels)
            } else {
                pixels
            };
            for value in [
                extent[0],
                extent[1],
                compression,
                source_bytes as u32,
                stored.len() as u32,
            ] {
                tex.extend(value.to_le_bytes());
            }
            let payload_offset = tex.len();
            tex.extend(&stored);
            mips.push(MipFact {
                extent,
                source_bytes,
                stored_bytes: stored.len(),
                compression,
                payload_offset,
            });
        }
        let suffix_offset = tex.len();
        tex.extend(if variant == Variant::Texs2R8Zero {
            b"TEXS0002\0"
        } else {
            b"TEXS0003\0"
        });
        tex.extend(FRAME_COUNT.to_le_bytes());
        if variant != Variant::Texs2R8Zero {
            for size in LOGICAL_EXTENT {
                tex.extend(size.to_le_bytes());
            }
        }
        for frame in 0..FRAME_COUNT {
            tex.extend(0u32.to_le_bytes()); // Every region references the same page.
            let duration: f32 = if variant == Variant::Texs2R8Zero {
                0.
            } else {
                1. / 64.
            };
            let (origin, x, y) = layout.frame_geometry(frame);
            // Exact stored order: origin, axis X (x, y), axis Y (x, y).
            for value in [duration, origin[0], origin[1], x[0], x[1], y[0], y[1]] {
                tex.extend(value.to_le_bytes());
            }
        }
        let sidecar = serde_json::to_vec(&json!({"spritesheetsequences":[{
            "frames":64,"width":4,"height":2,"duration":1
        }]}))
        .expect("literal fixture JSON is serializable");
        Self {
            variant,
            layout,
            source_salt,
            tex,
            sidecar,
            suffix_offset,
            mips,
        }
    }

    pub fn tex(&self) -> &[u8] {
        &self.tex
    }
    pub fn suffix(&self) -> &[u8] {
        &self.tex[self.suffix_offset..]
    }
    pub fn suffix_offset(&self) -> usize {
        self.suffix_offset
    }
    pub fn sidecar(&self) -> &[u8] {
        &self.sidecar
    }
    pub fn mips(&self) -> &[MipFact] {
        &self.mips
    }
    /// The decoded RGBA page/mip payload charged once by the Scene, not per system.
    pub fn rgba_page_charge(&self) -> usize {
        self.mips
            .iter()
            .map(|mip| mip.extent[0] as usize * mip.extent[1] as usize * 4)
            .sum()
    }

    /// Consumes encoded fixture ownership into a bounded source namespace. No
    /// pixel buffer clones; different fixture roots deliberately reuse all names.
    /// Caller supplies its existing first-party verified shader fixture authority.
    pub fn into_scene_assets(self, system_count: usize) -> Vec<AuthoredAsset> {
        assert!((1..=55).contains(&system_count));
        let objects: Vec<Value> = (0..system_count)
            .map(|index| {
                json!({
                    "id":index+1,"particle":"particles/atlas.json","origin":"32 32 0"
                })
            })
            .collect();
        let project = json!({"type":"scene","file":"scene.json","title":"Authored particle atlas"});
        let scene = json!({"general":{"orthogonalprojection":{"width":64,"height":64},
            "clearcolor":"0 0 0"},"objects":objects});
        let node = json!({"flags":0,"maxcount":4,"material":"materials/atlas.json",
            "animationmode":null,"sequencemultiplier":null,"starttime":0,
            "emitter":[{"name":"sphererandom","rate":4,"distancemin":0,"distancemax":0}],
            "initializer":[{"name":"lifetimerandom","min":2,"max":2},
                {"name":"sizerandom","min":16,"max":16},
                {"name":"alpharandom","min":0.25,"max":0.25}],"operator":[],
            "renderer":[{"name":"sprite"}]});
        let material = json!({"passes":[{"shader":"genericparticle","blending":"additive",
            "cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled",
            "textures":[TEXTURE_NAME]}]});
        let serialize = |name, value| AuthoredAsset {
            name,
            bytes: serde_json::to_vec(&value).expect("literal fixture JSON"),
        };
        vec![
            AuthoredAsset {
                name: TEXTURE_ASSET,
                bytes: self.tex,
            },
            AuthoredAsset {
                name: SIDECAR_ASSET,
                bytes: self.sidecar,
            },
            serialize("project.json", project),
            serialize("scene.json", scene),
            serialize("particles/atlas.json", node),
            serialize("materials/atlas.json", material),
        ]
    }
}

fn mip_pixels(variant: Variant, layout: Layout, extent: [u32; 2], level: u32, salt: u8) -> Vec<u8> {
    let mut pixels =
        Vec::with_capacity(extent[0] as usize * extent[1] as usize * variant.channels());
    for py in 0..extent[1] {
        for px in 0..extent[0] {
            let [luma, mask] = if level == 0 {
                let (frame, x, y) = match layout {
                    Layout::WideCells => ((py / 2) * 8 + px / 4, px % 4, py % 2),
                    Layout::RotatedCells90 => ((py / 4) * 8 + px / 2, py % 4, 1 - px % 2),
                };
                stored_texel(frame, x, y, salt)
            } else {
                // Authored mip literals, not a claim about candidate downsampling.
                [
                    ((7 + level * 29 + px * 11 + py * 13 + u32::from(salt)) % 256) as u8,
                    ((19 + level * 31 + px * 7 + py * 17 + u32::from(salt)) % 256) as u8,
                ]
            };
            if variant.channels() == 1 {
                pixels.push(mask);
            } else {
                pixels.extend([luma, mask]);
            }
        }
    }
    pixels
}

/// Independent uniform1s/64region age arithmetic, no mutable animation state.
pub fn expected_frame_index(age: Duration) -> usize {
    ((age.as_nanos() % 1_000_000_000) * 64 / 1_000_000_000) as usize
}

pub fn expected_particle_index(active: Duration, birth: Duration) -> Option<usize> {
    active.checked_sub(birth).map(expected_frame_index)
}

/// Raw fragment result after format interpretation and particle color, BEFORE
/// any attachment blend. Texture samples are normalized encoded asset channels.
pub fn expected_fragment(converted: [u8; 4], particle: [f64; 4]) -> [f64; 4] {
    std::array::from_fn(|channel| f64::from(converted[channel]) / 255. * particle[channel])
}

/// Isolated scene attachment arithmetic only: preexisting additive_blend uses
/// SrcAlpha/One forRGB and OVER foralpha. Not final cover/compositor/readback.
/// Formula applies at a controlled texel center/baseLOD, with no cross-frame blend.
pub fn expected_attachment(fragment: [f64; 4], previous: [f64; 4]) -> [f64; 4] {
    [
        (fragment[0] * fragment[3] + previous[0]).clamp(0., 1.),
        (fragment[1] * fragment[3] + previous[1]).clamp(0., 1.),
        (fragment[2] * fragment[3] + previous[2]).clamp(0., 1.),
        (fragment[3] + previous[3] * (1. - fragment[3])).clamp(0., 1.),
    ]
}

/// Expected RGBA8Unorm quantization of this isolated attachment, not sRGB output.
pub fn attachment_bytes(value: [f64; 4]) -> [u8; 4] {
    value.map(|channel| (channel.clamp(0., 1.) * 255.).round() as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atlas_fixture_authored_headers_mips_zero_and_positive_suffixes() {
        for variant in [Variant::Texs2R8Zero, Variant::Texs3R8, Variant::Texs3Rg88] {
            let fixture = AtlasFixture::new(variant, Layout::WideCells, 0);
            assert_eq!(&fixture.tex()[..18], b"TEXV0005\0TEXI0001\0");
            assert_eq!(
                u32::from_le_bytes(fixture.tex()[22..26].try_into().unwrap()),
                4
            );
            assert_eq!(fixture.variant, variant);
            assert_eq!(fixture.layout, Layout::WideCells);
            assert_eq!(fixture.source_salt, 0);
            assert_eq!(
                fixture.tex().len() - fixture.suffix_offset(),
                fixture.suffix().len()
            );
            let sidecar: Value = serde_json::from_slice(fixture.sidecar()).unwrap();
            assert_eq!(
                sidecar["spritesheetsequences"][0],
                json!({"frames":64,"width":4,"height":2,"duration":1})
            );
            assert_eq!(CYCLE, Duration::from_secs(1));
            assert_eq!(fixture.mips().len(), 6);
            assert_eq!(fixture.rgba_page_charge(), 2732);
            assert_eq!(fixture.mips()[0].extent, [32, 16]);
            assert_eq!(fixture.mips()[5].extent, [1, 1]);
            let mip = fixture.mips()[0];
            let stored = &fixture.tex()[mip.payload_offset..mip.payload_offset + mip.stored_bytes];
            let raw = lz4_flex::block::decompress(stored, mip.source_bytes).unwrap();
            if variant == Variant::Texs3Rg88 {
                assert_eq!(&raw[..2], &[16, 32]);
            } else {
                assert_eq!(raw[0], 32);
            }
            for (level, mip) in fixture.mips().iter().enumerate() {
                let stored =
                    &fixture.tex()[mip.payload_offset..mip.payload_offset + mip.stored_bytes];
                let raw = if mip.compression == 1 {
                    lz4_flex::block::decompress(stored, mip.source_bytes).unwrap()
                } else {
                    stored.to_vec()
                };
                assert_eq!(raw.len(), mip.source_bytes);
                let mask = [32, 50, 81, 112, 143, 174][level];
                if variant == Variant::Texs3Rg88 {
                    assert_eq!(&raw[..2], &[[16, 36, 65, 94, 123, 152][level], mask]);
                } else {
                    assert_eq!(raw[0], mask);
                }
            }
            let suffix = fixture.suffix();
            assert_eq!(
                &suffix[..9],
                if variant == Variant::Texs2R8Zero {
                    b"TEXS0002\0"
                } else {
                    b"TEXS0003\0"
                }
            );
            let first = if variant == Variant::Texs2R8Zero {
                13
            } else {
                21
            };
            assert_eq!(
                f32::from_le_bytes(suffix[first + 4..first + 8].try_into().unwrap()),
                if variant == Variant::Texs2R8Zero {
                    0.
                } else {
                    1. / 64.
                }
            );
        }
    }

    #[test]
    fn atlas_fixture_literal_channels_wrong_raw_format_firstframe_and_global_phase_differ() {
        assert_eq!(
            converted_texel(Variant::Texs3R8, 0, 0, 0, 0),
            [255, 255, 255, 32]
        );
        assert_eq!(
            converted_texel(Variant::Texs3Rg88, 0, 0, 0, 0),
            [16, 16, 16, 32]
        );
        assert_eq!(
            converted_texel(Variant::Texs3R8, 32, 0, 0, 0),
            [255, 255, 255, 128]
        );
        assert_eq!(
            converted_texel(Variant::Texs3R8, 16, 0, 0, 0),
            [255, 255, 255, 80]
        );
        let difference = |a: [u8; 4], b: [u8; 4]| {
            a.into_iter()
                .zip(b)
                .map(|(x, y)| x.abs_diff(y))
                .max()
                .unwrap()
        };
        assert!(difference([255, 255, 255, 32], [32, 0, 0, 255]) >= 8);
        assert!(difference([16, 16, 16, 32], [16, 32, 0, 255]) >= 8);
        assert!(difference([255, 255, 255, 128], [255, 255, 255, 32]) >= 8);
        assert!(difference([255, 255, 255, 128], [255, 255, 255, 80]) >= 8);
        assert_eq!(
            [0, 1, 16, 32, 48, 63].map(|frame| stored_texel(frame, 0, 0, 0)[1]),
            [32, 35, 80, 128, 176, 221]
        );
        assert!(difference([255, 255, 255, 176], [255, 255, 255, 128]) >= 8);
        // Logical corners are independently fixed source values, not parser output.
        assert_eq!(stored_texel(0, 3, 1, 0), [156, 142]);
    }

    #[test]
    fn atlas_fixture_all_boundary_ages_births_rewind_and_rotated_texel_centers() {
        for index in 0..64u64 {
            assert_eq!(
                expected_frame_index(Duration::from_nanos(index * 15_625_000)),
                index as usize
            );
            assert_eq!(
                expected_frame_index(Duration::from_nanos(index * 15_625_000 + 15_624_999)),
                index as usize
            );
        }
        assert_eq!(expected_frame_index(Duration::from_secs(1)), 0);
        assert_eq!(
            expected_particle_index(Duration::from_millis(500), Duration::ZERO),
            Some(32)
        );
        assert_eq!(
            expected_particle_index(Duration::from_millis(500), Duration::from_millis(250)),
            Some(16)
        );
        assert_eq!(
            expected_particle_index(Duration::from_millis(750), Duration::ZERO),
            Some(48)
        );
        assert_eq!(
            expected_particle_index(Duration::from_millis(750), Duration::from_millis(250)),
            Some(32)
        );
        assert_eq!(
            expected_particle_index(Duration::ZERO, Duration::from_millis(250)),
            None
        );
        assert_eq!(expected_frame_index(Duration::ZERO), 0);
        assert_eq!(
            Layout::WideCells.expected_uv(9, [0.125, 0.25]),
            [4.5 / 32., 2.5 / 16.]
        );
        assert_eq!(
            Layout::RotatedCells90.frame_geometry(9),
            ([4., 4.], [0., 4.], [-2., 0.])
        );
        assert_eq!(
            Layout::RotatedCells90.expected_uv(9, [0.125, 0.25]),
            [3.5 / 16., 4.5 / 32.]
        );
        let rotated = AtlasFixture::new(Variant::Texs3R8, Layout::RotatedCells90, 0);
        let mip = rotated.mips()[0];
        let raw = lz4_flex::block::decompress(
            &rotated.tex()[mip.payload_offset..mip.payload_offset + mip.stored_bytes],
            mip.source_bytes,
        )
        .unwrap();
        assert_eq!(raw[4 * 16 + 3], 59); // Frame9 logical top-left:32+9*3.
        assert_eq!(LOGICAL_EXTENT[1] as f32 / LOGICAL_EXTENT[0] as f32, 0.5);
    }

    #[test]
    fn atlas_fixture_55systems_one_owned_asset_same_names_distinct_source_bytes() {
        let a = AtlasFixture::new(Variant::Texs3R8, Layout::WideCells, 0).into_scene_assets(55);
        let b = AtlasFixture::new(Variant::Texs3R8, Layout::WideCells, 1).into_scene_assets(1);
        assert_eq!(a.iter().filter(|v| v.name == TEXTURE_ASSET).count(), 1);
        let scene: Value =
            serde_json::from_slice(&a.iter().find(|v| v.name == "scene.json").unwrap().bytes)
                .unwrap();
        assert_eq!(scene["objects"].as_array().unwrap().len(), 55);
        let node: Value = serde_json::from_slice(
            &a.iter()
                .find(|v| v.name == "particles/atlas.json")
                .unwrap()
                .bytes,
        )
        .unwrap();
        assert!(
            node["initializer"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item == &json!({"name":"alpharandom","min":0.25,"max":0.25}))
        );
        assert_eq!(a[0].name, b[0].name);
        assert_ne!(a[0].bytes, b[0].bytes);
        assert_eq!(a[1].bytes, b[1].bytes); // Sameauthor metadata, different sourcepixels.
    }

    #[test]
    fn atlas_fixture_raw_fragment_and_isolated_attachment_have_separate_anchors() {
        let fragment = expected_fragment([255, 255, 255, 128], [1., 0.5, 0.25, 1.]);
        assert_eq!(fragment, [1., 0.5, 0.25, 128. / 255.]);
        let previous = [16. / 255., 32. / 255., 48. / 255., 1.];
        assert_eq!(
            attachment_bytes(expected_attachment(fragment, previous)),
            [144, 96, 80, 255]
        );
        let half_alpha = expected_fragment([255, 255, 255, 128], [1., 0.5, 0.25, 0.5]);
        assert_eq!(half_alpha, [1., 0.5, 0.25, 64. / 255.]);
        assert_eq!(
            attachment_bytes(expected_attachment(half_alpha, previous)),
            [80, 64, 64, 255]
        );
        let raw_wrong = expected_fragment([128, 0, 0, 255], [1., 0.5, 0.25, 1.]);
        assert_eq!(
            attachment_bytes(expected_attachment(raw_wrong, previous)),
            [144, 32, 48, 255]
        );
        // Four controlled particle phases remain unsaturated with the scene's
        // fixed authored alpha. Not a claim about default emitter birth instants.
        let mut correct = [0., 0., 0., 1.];
        let mut global_phase_wrong = correct;
        for mask in [176, 128, 80, 32] {
            correct = expected_attachment(
                expected_fragment([255, 255, 255, mask], [1., 1., 1., 0.25]),
                correct,
            );
            global_phase_wrong = expected_attachment(
                expected_fragment([255, 255, 255, 176], [1., 1., 1., 0.25]),
                global_phase_wrong,
            );
        }
        assert_eq!(attachment_bytes(correct), [104, 104, 104, 255]);
        assert_eq!(attachment_bytes(global_phase_wrong), [176, 176, 176, 255]);
        let luma = expected_fragment([176, 176, 176, 128], [0.5, 1., 0.25, 1.]);
        assert_eq!(
            attachment_bytes(expected_attachment(luma, [0., 0., 0., 1.])),
            [44, 88, 22, 255]
        );
    }
}
