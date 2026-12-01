use super::*;
use crate::shader::{
    model::{CompileRequest, CompileResponse},
    worker::{ShaderCompileHost, ShaderHostError, serve},
};
use crate::texture::{
    DecodeError, decode_layer_source_page, decode_mask, decode_material_page,
    decode_material_texture, decode_texture, decode_texture_source,
};
use crate::{TextureAddress, TextureFilter};
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant, SystemTime},
};

const RED: [u8; 8] = [0x00, 0xf8, 0, 0, 0, 0, 0, 0];
const GREEN: [u8; 8] = [0xe0, 0x07, 0, 0, 0, 0, 0, 0];
const BLUE: [u8; 8] = [0x1f, 0x00, 0, 0, 0, 0, 0, 0];
const WHITE: [u8; 8] = [0xff, 0xff, 0, 0, 0, 0, 0, 0];
const BC1_TRANSPARENT: [u8; 8] = [0x1f, 0x00, 0x00, 0xf8, 0xe4, 0xe4, 0xe4, 0xe4];
const BC2_EXPLICIT_ALPHA: [u8; 16] = [
    0x10, 0x32, 0x54, 0x76, 0x98, 0xba, 0xdc, 0xfe, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
];
const BC3_INTERPOLATED_ALPHA: [u8; 16] = [
    255, 0, 0x88, 0xc6, 0xfa, 0x88, 0xc6, 0xfa, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
];

fn pixels(bytes: &[u8], size: [u32; 2], format: Format) -> Vec<[u8; 4]> {
    decode(
        bytes,
        size[0],
        size[1],
        format,
        "literal.bc",
        Limits::default(),
    )
    .unwrap()
    .rgba
    .as_chunks::<4>()
    .0
    .to_vec()
}

#[test]
fn bc1_four_colors_use_little_endian_selectors_and_endpoint_order() {
    let block = [0x00, 0xf8, 0x1f, 0x00, 0xe4, 0xe4, 0xe4, 0xe4];
    let row = [
        [255, 0, 0, 255],
        [0, 0, 255, 255],
        [170, 0, 85, 255],
        [85, 0, 170, 255],
    ];
    assert_eq!(pixels(&block, [4, 4], Format::Bc1), row.repeat(4));
}

#[test]
fn bc1_low_and_equal_endpoints_use_black_transparent_selector_three() {
    let block = BC1_TRANSPARENT;
    let row = [
        [0, 0, 255, 255],
        [255, 0, 0, 255],
        [127, 0, 127, 255],
        [0, 0, 0, 0],
    ];
    assert_eq!(pixels(&block, [4, 4], Format::Bc1), row.repeat(4));
    assert_eq!(material_pixels(7, Format::Bc1, &block), row.repeat(4));
    let equal = [0xe0, 0x07, 0xe0, 0x07, 0xff, 0xff, 0xff, 0xff];
    assert_eq!(pixels(&equal, [4, 4], Format::Bc1), [[0; 4]; 16]);
}

#[test]
fn rgb565_expands_all_component_bits_instead_of_swapping_channels() {
    let block = [0x10, 0x84, 0, 0, 0, 0, 0, 0];
    assert_eq!(pixels(&block, [1, 1], Format::Bc1), [[132, 130, 132, 255]]);
    assert_eq!(pixels(&GREEN, [1, 1], Format::Bc1), [[0, 255, 0, 255]]);
}

#[test]
fn bc2_explicit_nibbles_keep_four_color_mode_with_reversed_endpoints() {
    let block = BC2_EXPLICIT_ALPHA;
    let got = pixels(&block, [4, 4], Format::Bc2);
    assert_eq!(material_pixels(6, Format::Bc2, &block), got);
    let alpha = [
        0, 17, 34, 51, 68, 85, 102, 119, 136, 153, 170, 187, 204, 221, 238, 255,
    ];
    for (pixel, alpha) in got.iter().zip(alpha) {
        assert_eq!(*pixel, [170, 170, 170, alpha]);
    }
}

#[test]
fn bc3_eight_alpha_mode_and_cross_byte_selectors() {
    let block = BC3_INTERPOLATED_ALPHA;
    let alpha = [255, 0, 218, 182, 145, 109, 72, 36];
    let got = pixels(&block, [4, 4], Format::Bc3);
    assert_eq!(material_pixels(4, Format::Bc3, &block), got);
    for (pixel, alpha) in got.iter().zip(alpha.repeat(2)) {
        assert_eq!(*pixel, [170, 170, 170, alpha]);
    }
}

#[test]
fn bc3_six_alpha_mode_has_explicit_zero_and_one() {
    let block = [
        0, 255, 0x88, 0xc6, 0xfa, 0x88, 0xc6, 0xfa, 0x00, 0xf8, 0, 0, 0, 0, 0, 0,
    ];
    let alpha = [0, 255, 51, 102, 153, 204, 0, 255];
    for (pixel, alpha) in pixels(&block, [4, 4], Format::Bc3)
        .iter()
        .zip(alpha.repeat(2))
    {
        assert_eq!(*pixel, [255, 0, 0, alpha]);
    }
}

#[test]
fn bc3_equal_alpha_endpoints_still_reserve_transparent_and_opaque_codes() {
    let block = [
        42, 42, 0x88, 0xc6, 0xfa, 0x88, 0xc6, 0xfa, 0xe0, 0x07, 0, 0, 0, 0, 0, 0,
    ];
    let alpha = [42, 42, 42, 42, 42, 42, 0, 255];
    for (pixel, alpha) in pixels(&block, [4, 4], Format::Bc3)
        .iter()
        .zip(alpha.repeat(2))
    {
        assert_eq!(*pixel, [0, 255, 0, alpha]);
    }
}

#[test]
fn bc_red_level_matches_rgba_red_on_reference_blocks_and_odd_edges() {
    let odd_edges = [BC1_TRANSPARENT, GREEN, BLUE, WHITE].concat();
    for (layout, extent, bytes) in [
        (TexelLayout::Bc1, [4, 4], BC1_TRANSPARENT.as_slice()),
        (TexelLayout::Bc1, [5, 5], odd_edges.as_slice()),
        (TexelLayout::Bc2, [3, 3], BC2_EXPLICIT_ALPHA.as_slice()),
        (TexelLayout::Bc3, [3, 3], BC3_INTERPOLATED_ALPHA.as_slice()),
    ] {
        let rgba = layout.rgba_level(extent, bytes).unwrap();
        let red: Vec<_> = rgba.as_chunks::<4>().0.iter().map(|rgba| rgba[0]).collect();
        assert_eq!(
            layout.red_level(extent, bytes).unwrap(),
            red,
            "{layout:?} {extent:?}"
        );
        assert_eq!(layout.red_level(extent, &bytes[..bytes.len() - 1]), None);
        let mut extra = bytes.to_vec();
        extra.push(0);
        assert_eq!(layout.red_level(extent, &extra), None);
    }
}

#[test]
fn odd_edges_keep_row_major_blocks_and_discard_only_outside_texels() {
    let blocks = [RED, GREEN, BLUE, WHITE].concat();
    let got = pixels(&blocks, [5, 5], Format::Bc1);
    assert_eq!(got.len(), 25);
    for y in 0..5 {
        for x in 0..5 {
            let expected = match (x < 4, y < 4) {
                (true, true) => [255, 0, 0, 255],
                (false, true) => [0, 255, 0, 255],
                (true, false) => [0, 0, 255, 255],
                (false, false) => [255; 4],
            };
            assert_eq!(got[y * 5 + x], expected);
        }
    }
    assert_eq!(pixels(&RED, [1, 2], Format::Bc1), [[255, 0, 0, 255]; 2]);
    assert_eq!(pixels(&GREEN, [3, 1], Format::Bc1), [[0, 255, 0, 255]; 3]);
}

#[test]
fn all_formats_require_exact_block_bytes_even_for_one_texel() {
    for format in [Format::Bc1, Format::Bc2, Format::Bc3] {
        for length in [0, format.block_bytes() - 1, format.block_bytes() + 1] {
            let error = decode(
                &vec![0; length],
                1,
                1,
                format,
                "length.bc",
                Limits::default(),
            )
            .unwrap_err();
            assert!(error.to_string().contains("BC mip expected"));
        }
        assert!(
            decode(
                &vec![0; format.block_bytes()],
                1,
                1,
                format,
                "one.bc",
                Limits::default()
            )
            .is_ok()
        );
        assert!(
            decode(
                &vec![0; format.block_bytes()],
                5,
                1,
                format,
                "edge.bc",
                Limits::default()
            )
            .is_err()
        );
    }
}

#[test]
fn dimensions_output_budget_and_arithmetic_overflow_refuse_before_allocation() {
    for size in [[0, 1], [1, 0], [u32::MAX, u32::MAX]] {
        assert!(
            decode(
                &[],
                size[0],
                size[1],
                Format::Bc3,
                "bounds.bc",
                Limits::default()
            )
            .is_err()
        );
    }
    let tight = Limits {
        decoded_bytes: 3,
        ..Limits::default()
    };
    assert!(
        decode(&RED, 1, 1, Format::Bc1, "budget.bc", tight)
            .unwrap_err()
            .to_string()
            .contains("decoded image exceeds")
    );
    let side = Limits {
        texture_side: 3,
        ..Limits::default()
    };
    assert!(decode(&RED, 4, 1, Format::Bc1, "side.bc", side).is_err());
    let extreme = Limits {
        texture_side: u32::MAX,
        decoded_bytes: usize::MAX,
        ..Limits::default()
    };
    assert!(decode(&[], u32::MAX, u32::MAX, Format::Bc3, "overflow.bc", extreme).is_err());
    assert_eq!(encoded_len(u32::MAX, u32::MAX, Format::Bc3), None);
}

// First-party container writer only: payload bytes and expected pixels are
// literal independent blocks above, never generated by the production decoder.
fn tex(
    format: u32,
    flags: u32,
    storage: [u32; 2],
    logical: [u32; 2],
    mips: &[([u32; 2], Vec<u8>)],
    lz4: bool,
) -> Vec<u8> {
    let mut out = b"TEXV0005\0TEXI0001\0".to_vec();
    for value in [
        format, flags, storage[0], storage[1], logical[0], logical[1], 0,
    ] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out.extend_from_slice(b"TEXB0003\0");
    for value in [1, u32::MAX, mips.len() as u32] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    for (size, bytes) in mips {
        let payload = if lz4 {
            lz4_flex::block::compress(bytes)
        } else {
            bytes.to_vec()
        };
        for value in [
            size[0],
            size[1],
            u32::from(lz4),
            if lz4 { bytes.len() as u32 } else { 0 },
            payload.len() as u32,
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&payload);
    }
    out
}

fn material_pixels(id: u32, format: Format, block: &[u8]) -> Vec<[u8; 4]> {
    let data = tex(id, 0, [4, 4], [4, 4], &[([4, 4], block.to_vec())], false);
    let page = decode_material_page(&data, "alpha.tex", Limits::default(), None).unwrap();
    assert_eq!(page.texels, format.layout());
    page.rgba_level(0).unwrap().as_chunks::<4>().0.to_vec()
}

struct SceneFixture(PathBuf);

impl Drop for SceneFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl SceneFixture {
    fn new(scene: &[u8]) -> Self {
        let root = Self(std::env::temp_dir().join(format!(
            "wlr-bc-scene-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
        for dir in ["models", "materials", "shaders"] {
            fs::create_dir_all(root.0.join(dir)).unwrap();
        }
        for (name, bytes) in [
            (
                "project.json",
                br#"{"type":"scene","title":"BC scene","file":"scene.json"}"#.as_slice(),
            ),
            ("scene.json", scene),
            ("models/layer.json", br#"{"material":"materials/layer.json"}"#),
            (
                "materials/layer.json",
                br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["layer"]}]}"#,
            ),
            ("shaders/genericimage2.vert", include_bytes!("../tests/fixtures/genericimage2.vert")),
            ("shaders/genericimage2.frag", include_bytes!("../tests/fixtures/genericimage2.frag")),
        ] {
            root.write(name, bytes);
        }
        root
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        fs::write(self.0.join(name), bytes).unwrap();
    }
}

#[test]
fn padded_bc3_scene_charges_stored_blocks() {
    let root = SceneFixture::new(
        br#"{"general":{"orthogonalprojection":{"width":1024,"height":1023}},"objects":[{"image":"models/layer.json"}]}"#,
    );
    // The public policy takes whole MiB. Logical blocks fit in 1 MiB,
    // storage blocks need slightly more, and mip zero in RGBA needs over 4 MiB.
    let storage = [1028, 1024];
    let logical = [1024, 1023];
    let block = [255, 0, 0, 0, 0, 0, 0, 0, 0x00, 0xf8, 0, 0, 0, 0, 0, 0];
    let stored_bytes = 257 * 256 * 16;
    let data = tex(
        4,
        2,
        storage,
        logical,
        &[(storage, block.repeat(257 * 256))],
        false,
    );
    root.write("materials/layer.tex", &data);
    let project = crate::load_project(&root.0).unwrap();
    let load = |mib| {
        crate::load_scene_from_project_with_budget(
            &root.0,
            None,
            &project,
            crate::SceneCpuBudget::from_mib(mib).unwrap(),
            None,
        )
    };
    let scene = load(2).unwrap();
    assert_eq!(scene.images.len(), 1);
    assert!(scene.images[0].effects.is_empty());
    let crate::ImageSource::TextureWithInfo { image, copy } = &scene.images[0].source else {
        panic!("BC mip zero must carry its layout");
    };
    assert_eq!(copy.texels, TexelLayout::Bc3);
    assert_eq!(image.bytes.len(), stored_bytes);
    assert!(scene.images[0].source.as_texture().is_none());
    assert_eq!(copy.info.logical, logical);
    assert_eq!(copy.info.storage, storage);
    assert!(matches!(
        load(1),
        Err(ContentError::Invalid { asset, reason })
            if asset == "materials/layer.tex"
                && reason.contains(&format!("requested BC3 bytes: {stored_bytes}"))
                && reason.contains("scene cap: 1048576")
    ));

    let extent = [8, 8];
    let unpadded = tex(4, 2, extent, extent, &[(extent, block.repeat(4))], false);
    root.write("materials/layer.tex", &unpadded);
    let scene = load(1).unwrap();
    let crate::ImageSource::TextureWithInfo { image, copy } = &scene.images[0].source else {
        panic!("unpadded BC mip zero must carry its layout");
    };
    assert_eq!(copy.texels, TexelLayout::Bc3);
    assert_eq!(copy.info.logical, extent);
    assert_eq!(copy.info.storage, extent);
    assert_eq!(image.bytes.len(), 64);
    assert!(scene.images[0].source.as_texture().is_none());
}

/// Checks native BC and authored RGBA8 sources from the same BC TEX
/// (решение `render/bc-textures-native-upload`).
#[test]
fn texture_accessor_exposes_only_rgba8_in_mixed_bc_scene() {
    struct InProcess;
    impl ShaderCompileHost for InProcess {
        fn transact(
            &self,
            request: &CompileRequest,
            _: Instant,
            _: &dyn Fn() -> bool,
        ) -> Result<CompileResponse, ShaderHostError> {
            // Compile the first-party fixture shader without spawning a worker.
            let bytes = serde_json::to_vec(request).unwrap();
            Ok(serve(serde_json::from_slice(&bytes).unwrap()))
        }
    }

    let root = SceneFixture::new(
        br#"{
            "general":{"orthogonalprojection":{"width":4,"height":4}},
            "objects":[
                {"id":1,"image":"models/layer.json"},
                {"id":2,"image":"models/layer.json",
                 "effects":[{"file":"effect.json","passes":[{}]}]}
            ]
        }"#,
    );
    let extent = [4, 4];
    root.write(
        "materials/layer.tex",
        &tex(
            7,
            2,
            extent,
            extent,
            &[(extent, RED.to_vec()), ([2, 2], GREEN.to_vec())],
            false,
        ),
    );
    root.write(
        "effect.json",
        br#"{"passes":[{"material":"materials/effect.json"}]}"#,
    );
    root.write(
        "materials/effect.json",
        br#"{"passes":[{"shader":"bc-copy","textures":[null]}]}"#,
    );
    root.write(
        "shaders/bc-copy.vert",
        b"attribute vec3 a_Position; attribute vec2 a_TexCoord; uniform mat4 g_ModelViewProjectionMatrix; varying vec2 uv; void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}",
    );
    root.write(
        "shaders/bc-copy.frag",
        b"uniform sampler2D g_Texture0; varying vec2 uv; void main(){gl_FragColor=texSample2D(g_Texture0,uv);}",
    );

    let project = crate::load_project(&root.0).unwrap();
    let options = crate::SceneLoadOptions {
        shader_host: &InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let scene = crate::load_scene_with_options(&root.0, None, &project, &options).unwrap();
    let [native, authored] = scene.images.as_slice() else {
        panic!("expected a native layer and an authored layer");
    };
    let crate::ImageSource::TextureWithInfo { image, copy } = &native.source else {
        panic!("expected native BC mip zero");
    };
    assert_eq!([image.width, image.height], extent);
    assert_eq!(image.bytes, RED);
    assert_eq!(copy.texels, TexelLayout::Bc1);
    assert_eq!(copy.info.mip_extents, [extent]);
    assert!(copy.additional_mips.is_empty());
    assert!(native.source.as_texture().is_none());

    let image = authored
        .source
        .as_texture()
        .expect("authored RGBA8 mip zero");
    assert_eq!([image.width, image.height], extent);
    assert_eq!(image.rgba, [255, 0, 0, 255].repeat(16));
    let [crate::ImageEffect::AuthoredPass(pass)] = authored.effects.as_slice() else {
        panic!("expected one authored effect");
    };
    let copy = pass.source_copy.as_ref().expect("authored copy metadata");
    assert_eq!(copy.texels, TexelLayout::Rgba8);
    assert_eq!(copy.info.mip_extents, [extent]);
    assert!(copy.additional_mips.is_empty());
}

#[test]
fn tex_format_mapping_preserves_logical_storage_crop_and_sampler_metadata() {
    let bc2 = [vec![255; 8], RED.to_vec()].concat();
    let bc3 = [vec![255, 0, 0, 0, 0, 0, 0, 0], RED.to_vec()].concat();
    for (format, layout, bytes) in [
        (7, TexelLayout::Bc1, RED.to_vec()),
        (6, TexelLayout::Bc2, bc2),
        (4, TexelLayout::Bc3, bc3),
    ] {
        let mip = ([4, 4], bytes);
        let data = tex(format, 3, [4, 4], [3, 2], std::slice::from_ref(&mip), false);
        let limits = Limits::default();
        let material = decode_material_texture(&data, "mapping.tex", limits).unwrap();
        assert_eq!(material.texels, TexelLayout::Rgba8);
        assert_eq!(material.info.logical, [3, 2]);
        assert_eq!(material.info.storage, [4, 4]);
        assert_eq!(material.info.flags, 3);
        assert_eq!(material.info.sampling.address, TextureAddress::ClampToEdge);
        assert_eq!(material.info.sampling.mag, TextureFilter::Nearest);
        assert_eq!(material.mips[0].bytes, [255, 0, 0, 255].repeat(16));
        let first = decode_texture(&data, "mapping.tex", limits).unwrap();
        assert_eq!([first.width, first.height], [4, 4]);
        assert_eq!(first.rgba, material.mips[0].bytes);
        let mask = decode_mask(&data, "mapping.tex", limits).unwrap();
        assert_eq!([mask.width, mask.height], [3, 2]);
        assert_eq!(mask.rgba, [255, 0, 0, 255].repeat(6));
        let native = decode_texture_source(&data, "native.tex", limits, None).unwrap();
        assert_eq!(native.info.logical, [3, 2]);
        assert_eq!(native.info.storage, [4, 4]);
        // The native profile now preserves the exact encoded blocks.
        assert_eq!(native.texels, layout);
        assert_eq!([native.mips[0].width, native.mips[0].height], [4, 4]);
        assert_eq!(native.mips[0].bytes, mip.1);
        assert_eq!(
            native.rgba_level(0).unwrap().as_ref(),
            first.rgba.as_slice()
        );
    }
}

#[test]
fn bc1_material_charges_blocks_and_authored_layer_charges_rgba_mip_zero() {
    let mips = [
        ([8, 8], [RED, GREEN, BLUE, WHITE].concat()),
        ([4, 4], RED.to_vec()),
        ([2, 2], GREEN.to_vec()),
        ([1, 1], BLUE.to_vec()),
    ];
    let data = tex(7, 524_288, [8, 8], [8, 8], &mips, false);
    let limits = Limits {
        decoded_bytes: 56,
        ..Limits::default()
    };
    let page = decode_material_page(&data, "mips.tex", limits, None).unwrap();
    assert_eq!(page.texels, TexelLayout::Bc1);
    assert_eq!(page.info.mip_extents, [[8, 8], [4, 4], [2, 2], [1, 1]]);
    assert_eq!(
        page.mips
            .iter()
            .map(|mip| mip.bytes.len())
            .collect::<Vec<_>>(),
        [32, 8, 8, 8]
    );
    let expanded = decode_material_texture(&data, "mips.tex", Limits::default()).unwrap();
    for (i, mip) in expanded.mips.iter().enumerate() {
        assert_eq!(page.rgba_level(i).unwrap().as_ref(), mip.bytes.as_slice());
    }
    // An authored layer enters the scene as Texture(DecodedImage), which holds RGBA8.
    let layer_limits = Limits {
        decoded_bytes: 256,
        ..limits
    };
    let source = decode_layer_source_page(&data, "layer.tex", layer_limits, None).unwrap();
    assert_eq!(source.texels, TexelLayout::Rgba8);
    assert_eq!(source.info.mip_extents, [[8, 8]]);
    assert_eq!(source.mips[0].bytes, expanded.mips[0].bytes);
    let error = decode_layer_source_page(
        &data,
        "layer.tex",
        Limits {
            decoded_bytes: 255,
            ..layer_limits
        },
        None,
    )
    .unwrap_err();
    assert!(error.to_string().contains("requested RGBA bytes: 256"));
    assert!(
        decode_material_page(
            &data,
            "mips.tex",
            Limits {
                decoded_bytes: 55,
                ..limits
            },
            None,
        )
        .unwrap_err()
        .to_string()
        .contains("all decoded mips exceed")
    );
}

#[test]
fn stored_bc_levels_require_exact_raw_and_lz4_lengths() {
    let limits = Limits::default();
    let mip = ([4, 4], GREEN.to_vec());
    for lz4 in [false, true] {
        let data = tex(7, 0, [4, 4], [4, 4], std::slice::from_ref(&mip), lz4);
        let page = decode_material_page(&data, "blocks.tex", limits, None).unwrap();
        assert_eq!(page.texels, TexelLayout::Bc1);
        assert_eq!(page.mips[0].bytes, GREEN);

        let mut short = tex(7, 0, [4, 4], [4, 4], &[([4, 4], GREEN[..7].to_vec())], lz4);
        assert!(matches!(
            decode_material_page(&short, "short.tex", limits, None),
            Err(DecodeError::Content(ContentError::Invalid { .. }))
        ));
        if lz4 {
            // A correct declaration still cannot admit a short LZ4 output.
            short[79..83].copy_from_slice(&8u32.to_le_bytes());
            assert!(matches!(
                decode_material_page(&short, "wrong-size.tex", limits, None),
                Err(DecodeError::Content(ContentError::Invalid { .. }))
            ));
        }
    }
}

#[test]
fn small_mips_use_complete_blocks_but_charge_only_actual_rgba_extent() {
    let data = tex(
        7,
        2,
        [4, 4],
        [4, 4],
        &[
            ([4, 4], RED.to_vec()),
            ([2, 2], GREEN.to_vec()),
            ([1, 1], BLUE.to_vec()),
        ],
        false,
    );
    let limits = Limits {
        decoded_bytes: 84,
        ..Limits::default()
    };
    let material = super::super::decode_material_texture(&data, "mips.tex", limits).unwrap();
    assert_eq!(material.info.mip_extents, [[4, 4], [2, 2], [1, 1]]);
    assert_eq!(material.mips[0].bytes, [255, 0, 0, 255].repeat(16));
    assert_eq!(material.mips[1].bytes, [0, 255, 0, 255].repeat(4));
    assert_eq!(material.mips[2].bytes, [0, 0, 255, 255]);
    let tight = Limits {
        decoded_bytes: 80,
        ..limits
    };
    assert!(
        super::super::decode_material_texture(&data, "sum.tex", tight)
            .unwrap_err()
            .to_string()
            .contains("all decoded mips exceed")
    );
    assert!(super::super::decode_texture(&data, "first.tex", tight).is_ok());
}

#[test]
fn lz4_wrapped_blocks_decode_through_existing_container_path() {
    let data = tex(7, 2, [4, 4], [4, 4], &[([4, 4], GREEN.to_vec())], true);
    let first = super::super::decode_texture(&data, "compressed.tex", Limits::default()).unwrap();
    assert_eq!(first.rgba, [0, 255, 0, 255].repeat(16));
}

#[test]
fn malformed_blocks_container_animation_and_unknown_formats_stay_errors() {
    let mut short = tex(4, 2, [1, 1], [1, 1], &[([1, 1], vec![0; 15])], false);
    assert!(super::super::decode_texture(&short, "short.tex", Limits::default()).is_err());
    short.pop();
    assert!(super::super::decode_texture(&short, "truncated.tex", Limits::default()).is_err());
    let animated = tex(7, 4, [4, 4], [4, 4], &[([4, 4], RED.to_vec())], false);
    assert!(matches!(
        super::super::decode_texture(&animated, "animated.tex", Limits::default()),
        Err(ContentError::Unsupported { .. })
    ));
    let unknown = tex(5, 2, [4, 4], [4, 4], &[([4, 4], RED.to_vec())], false);
    assert!(matches!(
        super::super::decode_texture(&unknown, "unknown.tex", Limits::default()),
        Err(ContentError::Unsupported { .. })
    ));
    let mut wrong_container = tex(7, 2, [4, 4], [4, 4], &[([4, 4], RED.to_vec())], false);
    wrong_container[46..55].copy_from_slice(b"TEXB0004\0");
    assert!(matches!(
        super::super::decode_texture(&wrong_container, "container.tex", Limits::default()),
        Err(ContentError::Unsupported { .. })
    ));
}
