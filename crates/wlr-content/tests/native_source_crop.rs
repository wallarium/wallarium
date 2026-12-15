//! Native source metadata survives before the renderer applies the initial crop.
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
use wlr_content::{ContentError, ImageSource, TextureAddress, load_scene};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-native-source-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let f = Self(root);
        for n in ["models", "materials", "shaders"] {
            std::fs::create_dir(f.0.join(n)).unwrap();
        }
        f.write("project.json", br#"{"type":"scene","file":"scene.json"}"#);
        f.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":32,"height":16}},"objects":[{"image":"models/image.json","color":[0.4,0.2,0.6],"alpha":0.25}]}"#);
        f.write(
            "models/image.json",
            br#"{"material":"materials/image.json"}"#,
        );
        f.write("materials/image.json",br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["image"]}]}"#);
        f.write(
            "shaders/genericimage2.vert",
            include_bytes!("../src/shader/reference/genericimage2.vert"),
        );
        f.write(
            "shaders/genericimage2.frag",
            include_bytes!("../src/shader/reference/genericimage2.frag"),
        );
        f
    }
    fn write(&self, name: &str, data: &[u8]) {
        std::fs::write(self.0.join(name), data).unwrap();
    }
    fn texture(&self, storage: [u32; 2], logical: [u32; 2], level0: [u32; 2]) {
        let mut bytes = b"TEXV0005\0TEXI0001\0".to_vec();
        for n in [0, 2, storage[0], storage[1], logical[0], logical[1], 0] {
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        bytes.extend_from_slice(b"TEXB0001\0");
        for n in [1u32, 2] {
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        for extent in [level0, [2, 2]] {
            let count = extent[0] * extent[1] * 4;
            for n in [extent[0], extent[1], count] {
                bytes.extend_from_slice(&n.to_le_bytes());
            }
            bytes.extend_from_slice(&vec![17; count as usize]);
        }
        self.write("materials/image.tex", &bytes);
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn native_padding_retains_actual_storage_logical_extent_and_only_uploaded_mip_zero() {
    let f = Fixture::new();
    f.texture([4, 4], [3, 2], [4, 4]);
    let scene = load_scene(&f.0, None).unwrap();
    let image = &scene.images[0];
    assert_eq!(image.size, [3., 2.]);
    assert_eq!(image.source.extent(), [4, 4]);
    assert_eq!(image.color, [0.4, 0.2, 0.6, 0.25]);
    let ImageSource::TextureWithInfo { image: level, copy } = &image.source else {
        panic!("nonunity source needs exactly one initial crop")
    };
    assert_eq!(level.bytes.len(), 64);
    assert!(image.source.as_texture().is_none());
    assert_eq!(copy.info.storage, [4, 4]);
    assert_eq!(copy.info.logical, [3, 2]);
    assert_eq!(copy.info.mip_extents, [[4, 4]]);
    assert!(
        copy.additional_mips.is_empty(),
        "native mip-zero path must not decode additional authored mips"
    );
    assert_eq!(copy.info.sampling.address, TextureAddress::ClampToEdge);
}

#[test]
fn unity_sources_keep_legacy_variant_without_an_extra_copy_target() {
    let f = Fixture::new();
    f.texture([4, 4], [4, 4], [4, 4]);
    let scene = load_scene(&f.0, None).unwrap();
    assert!(matches!(scene.images[0].source, ImageSource::Texture(_)));
    assert_eq!(scene.images[0].size, [4., 4.]);
}

#[test]
fn invalid_logical_or_decoded_storage_refuses_before_renderer_allocation() {
    let f = Fixture::new();
    for (logical, level0, reason) in [
        ([5, 2], [4, 4], "logical extent exceeds decoded storage"),
        (
            [3, 2],
            [3, 4],
            "mip-zero storage disagrees with decoded extent",
        ),
    ] {
        f.texture([4, 4], logical, level0);
        let result = load_scene(&f.0, None);
        // The scene loader appends the decoded-budget context to every texture
        // refusal (texture::with_scene_budget_context); the cause stays first.
        let expected = format!("{reason} (scene used: 0, scene cap: ");
        assert!(
            matches!(&result,Err(ContentError::Invalid{asset,reason:actual}) if asset=="materials/image.tex" && actual.starts_with(&expected)),
            "{reason}: {result:?}"
        );
    }
}
