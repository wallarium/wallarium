use super::*;
use crate::{TextureAddress, TextureFilter};

const NO_INTERPOLATION: u32 = 1;
const CLAMP_UVS: u32 = 2;

/// The smallest payload that opens with an MP4 `ftyp` box.
fn mp4() -> Vec<u8> {
    let mut bytes = 16u32.to_be_bytes().to_vec();
    bytes.extend_from_slice(b"ftypisom");
    bytes.extend_from_slice(&[0, 0, 2, 0]);
    bytes.extend_from_slice(b"mdat-bytes");
    bytes
}

/// Layout of a video TEX as the corpus stores it (3122339805): TEXB0003,
/// one image, raw FreeImage id, one uncompressed mip of the storage extent.
struct Tex {
    flags: u32,
    storage: [u32; 2],
    logical: [u32; 2],
    container: &'static [u8; 9],
    images: u32,
    /// TEXB0003/4 FreeImage id; TEXB0004 also writes `marker`.
    embedded: u32,
    marker: u32,
    mips: u32,
    mip: [u32; 2],
    compression: u32,
    declared: u32,
    /// Declared payload length; `None` writes the actual length.
    length: Option<u32>,
    payload: Vec<u8>,
}

impl Default for Tex {
    fn default() -> Self {
        Self {
            flags: FLAG_VIDEO | CLAMP_UVS | NO_INTERPOLATION,
            storage: [64, 32],
            logical: [60, 30],
            container: b"TEXB0003\0",
            images: 1,
            embedded: u32::MAX,
            marker: 0,
            mips: 1,
            mip: [64, 32],
            compression: 0,
            declared: 0,
            length: None,
            payload: mp4(),
        }
    }
}

impl Tex {
    fn bytes(&self) -> Vec<u8> {
        let mut out = b"TEXV0005\0TEXI0001\0".to_vec();
        let words = |out: &mut Vec<u8>, words: &[u32]| {
            for word in words {
                out.extend_from_slice(&word.to_le_bytes());
            }
        };
        let [sw, sh] = self.storage;
        let [lw, lh] = self.logical;
        words(&mut out, &[0, self.flags, sw, sh, lw, lh, 0]);
        out.extend_from_slice(self.container);
        words(&mut out, &[self.images]);
        match self.container {
            b"TEXB0003\0" => words(&mut out, &[self.embedded]),
            b"TEXB0004\0" => words(&mut out, &[self.embedded, self.marker]),
            _ => {}
        }
        let length = self.length.unwrap_or(self.payload.len() as u32);
        words(
            &mut out,
            &[
                self.mips,
                self.mip[0],
                self.mip[1],
                self.compression,
                self.declared,
                length,
            ],
        );
        out.extend_from_slice(&self.payload);
        out
    }
}

fn payload(tex: &Tex) -> Result<Option<VideoPayload>, ContentError> {
    video_payload(&tex.bytes(), "v.tex", Limits::default())
}

/// WebP and MP4 have one FreeImage id in a TEX; the bytes tell them apart.
#[test]
fn a_webp_picture_in_a_tex_is_refused_as_webp_in_every_slot() {
    let webp = Tex {
        flags: CLAMP_UVS,
        container: b"TEXB0004\0",
        embedded: 35,
        payload:
            b"RIFF\x1a\0\0\0WEBPVP8L\x0d\0\0\0\x2f\0\0\0\x10\x07\x10\x11\x11\x88\x88\xfe\x07\0"
                .to_vec(),
        ..Tex::default()
    };
    let slot_zero = payload(&webp).unwrap_err();
    let elsewhere = super::super::decode_texture(&webp.bytes(), "v.tex", Limits::default());
    for error in [slot_zero, elsewhere.unwrap_err()] {
        assert!(matches!(error, ContentError::Unsupported { .. }), "{error}");
        let error = error.to_string();
        assert!(
            error.contains("WebP") && !error.contains("video"),
            "{error}"
        );
    }
    let mp4 = Tex {
        payload: mp4(),
        ..webp
    };
    assert!(
        payload(&mp4).unwrap().is_some(),
        "the same id with MP4 bytes"
    );
}

#[test]
fn texture_video_payload_locates_the_mp4_stream_extents_and_sampling() {
    let tex = Tex::default();
    let data = tex.bytes();
    let found = video_payload(&data, "v.tex", Limits::default())
        .unwrap()
        .expect("video TEX");
    assert_eq!(&data[found.offset..found.offset + found.len], mp4());
    assert_eq!(found.offset + found.len, data.len());
    assert_eq!(found.logical, [60, 30]);
    assert_eq!(found.storage, [64, 32]);
    assert_eq!(
        found.sampling,
        TextureSampling {
            address: TextureAddress::ClampToEdge,
            mag: TextureFilter::Nearest,
            min: TextureFilter::Nearest,
            mip: TextureFilter::Nearest,
        }
    );
    // The video flag selects the container profile; it is not a sampler bit.
    let repeat = payload(&Tex {
        flags: FLAG_VIDEO,
        ..Tex::default()
    })
    .unwrap()
    .unwrap();
    assert_eq!(repeat.sampling.address, TextureAddress::Repeat);
    assert_eq!(repeat.sampling.mag, TextureFilter::Linear);
}

#[test]
fn texture_video_texb0004_marker_or_fif_mp4_declares_video() {
    for (embedded, marker) in [(u32::MAX, 1), (35, 0)] {
        let tex = Tex {
            flags: CLAMP_UVS,
            container: b"TEXB0004\0",
            embedded,
            marker,
            ..Tex::default()
        };
        let found = payload(&tex).unwrap().expect("TEXB0004 video");
        assert_eq!(found.len, mp4().len());
    }
}

#[test]
fn texture_video_ordinary_tex_is_not_video() {
    let tex = Tex {
        flags: CLAMP_UVS,
        payload: vec![0; 64 * 32 * 4],
        ..Tex::default()
    };
    assert_eq!(payload(&tex).unwrap(), None);
    let texb4 = Tex {
        container: b"TEXB0004\0",
        ..tex
    };
    assert_eq!(payload(&texb4).unwrap(), None);
}

#[test]
fn texture_video_layouts_outside_one_raw_mp4_mip_are_refused() {
    let unsupported_cases = [
        (
            "images",
            "video texture with 2 images",
            Tex {
                images: 2,
                ..Tex::default()
            },
        ),
        (
            "mips",
            "video texture with 2 mips",
            Tex {
                mips: 2,
                ..Tex::default()
            },
        ),
        (
            "LZ4",
            "LZ4-compressed video texture",
            Tex {
                compression: 1,
                ..Tex::default()
            },
        ),
        (
            "spritesheet flag",
            "TEX sampler/resource flags 0x24",
            Tex {
                flags: FLAG_VIDEO | 4,
                ..Tex::default()
            },
        ),
    ];
    for (case, expected, tex) in unsupported_cases {
        let error = payload(&tex).unwrap_err();
        assert!(
            matches!(&error, ContentError::Unsupported { feature, .. } if feature.contains(expected)),
            "{case}: {error}"
        );
    }
    let oversized = u32::try_from(Limits::default().asset_bytes + 1).unwrap();
    let invalid_cases = [
        (
            "declared",
            "declares 4 decompressed bytes",
            Tex {
                declared: 4,
                ..Tex::default()
            },
        ),
        (
            "mip extent",
            "video mip 32x32 disagrees with storage 64x32",
            Tex {
                mip: [32, 32],
                ..Tex::default()
            },
        ),
        (
            "logical",
            "logical extent exceeds storage",
            Tex {
                logical: [65, 32],
                ..Tex::default()
            },
        ),
        (
            "empty",
            "empty MP4 payload",
            Tex {
                payload: Vec::new(),
                ..Tex::default()
            },
        ),
        (
            "past end",
            "truncated at byte",
            Tex {
                length: Some(mp4().len() as u32 + 1),
                ..Tex::default()
            },
        ),
        (
            "limit",
            "video payload exceeds byte limit",
            Tex {
                length: Some(oversized),
                ..Tex::default()
            },
        ),
        (
            "not MP4",
            "does not begin with an MP4 ftyp box",
            Tex {
                payload: b"\0\0\0\x10moovisom0000".to_vec(),
                ..Tex::default()
            },
        ),
        (
            "trailing",
            "unexpected trailing TEX bytes",
            Tex {
                length: Some(mp4().len() as u32 - 1),
                ..Tex::default()
            },
        ),
    ];
    for (case, expected, tex) in invalid_cases {
        let error = payload(&tex).unwrap_err();
        assert!(
            matches!(&error, ContentError::Invalid { reason, .. } if reason.contains(expected)),
            "{case}: {error}"
        );
    }
}

#[test]
fn texture_video_pixel_decoders_refuse_video_and_logical_extent_reads_it() {
    let data = Tex::default().bytes();
    let error = crate::texture::decode_texture(&data, "v.tex", Limits::default()).unwrap_err();
    assert!(
        matches!(&error, ContentError::Unsupported { feature, .. } if feature == crate::texture::VIDEO_SLOT_ZERO_ONLY),
        "{error}"
    );
    assert_eq!(
        crate::texture::logical_extent(&data, "v.tex", Limits::default()).unwrap(),
        [60, 30]
    );
}
