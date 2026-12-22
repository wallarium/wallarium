//! Decoded images through a real scene load and a real cache directory. CPU-only.
use super::*;
use std::{
    io::Cursor,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};
use wlr_content::{
    SceneLoadOptions, keep_decoded_images,
    shader::{
        model::{CompileRequest, CompileResponse},
        with_scene_shader_prefetch_threads,
        worker::{ShaderCompileHost, ShaderHostError},
    },
};
use wlr_host_env::scene_cache::DiskCache;

use crate::cache_store::Journal;

const SIDE: u32 = 640;
const PIXEL_BYTES: usize = SIDE as usize * SIDE as usize * 4;

/// The cache, counting the images the load had to decode.
struct Counting {
    cache: ImageCache,
    decoded: AtomicUsize,
}

impl DecodedImages for Counting {
    fn stored(&self, image: &EncodedImage) -> Option<Vec<u8>> {
        let pixels = self.cache.stored(image);
        let decoded = usize::from(pixels.is_none());
        self.decoded.fetch_add(decoded, Ordering::SeqCst);
        pixels
    }
}

/// What happens after the load.
#[derive(Clone, Copy, PartialEq)]
enum Then {
    ShowFrame,
    Leave,
}

/// The scenes here show the engine's own shaders, which need no worker.
struct NoShaders;

impl ShaderCompileHost for NoShaders {
    fn transact(
        &self,
        _: &CompileRequest,
        _: Instant,
        _: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        Err(ShaderHostError::Failed("no shader worker".into()))
    }
}

/// A scene of one embedded picture in the given format.
fn project(kind: u32) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let path = root.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    };
    write(
        "project.json",
        br#"{"type":"scene","title":"Kept images","file":"scene.json"}"#,
    );
    write(
        "scene.json",
        br#"{"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/source.json","size":"2 2"}]}"#,
    );
    write(
        "models/source.json",
        br#"{"material":"materials/source.json"}"#,
    );
    write(
        "materials/source.json",
        br#"{"passes":[{"shader":"genericimage2","textures":["source"]}]}"#,
    );
    // The engine's own shaders: the scene asks the host for nothing.
    write(
        "shaders/genericimage2.vert",
        include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.vert"),
    );
    write(
        "shaders/genericimage2.frag",
        include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.frag"),
    );
    // Noise: a PNG of it is about as large as its pixels.
    let picture = image::RgbImage::from_fn(SIDE, SIDE, |x, y| {
        let [a, b, c, _] = (x * 0x9e37 + y * 0x79b9)
            .wrapping_mul(0x85eb_ca6b)
            .to_le_bytes();
        image::Rgb([a, b, c])
    });
    let format = match kind {
        2 => image::ImageFormat::Jpeg,
        _ => image::ImageFormat::Png,
    };
    let mut encoded = Cursor::new(Vec::new());
    picture.write_to(&mut encoded, format).unwrap();
    let encoded = encoded.into_inner();
    let length = u32::try_from(encoded.len()).unwrap();
    let mut texture = b"TEXV0005\0TEXI0001\0".to_vec();
    for word in [0, 0, SIDE, SIDE, SIDE, SIDE, 0] {
        texture.extend_from_slice(&u32::to_le_bytes(word));
    }
    texture.extend_from_slice(b"TEXB0003\0");
    for word in [1, kind, 1, SIDE, SIDE, 0, length, length] {
        texture.extend_from_slice(&word.to_le_bytes());
    }
    texture.extend_from_slice(&encoded);
    write("materials/source.tex", &texture);
    root
}

/// Loads `root` with a store of its own over `base`, as a new process does.
/// Answers the scene, the images decoded and the journal.
fn load(
    root: &Path,
    base: Option<&Path>,
    helpers: usize,
    then: Then,
) -> (String, usize, Vec<String>) {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let journal: Journal = {
        let lines = Arc::clone(&lines);
        Arc::new(move |line| lines.lock().unwrap().push(line.to_owned()))
    };
    let images = base.map(|base| {
        Arc::new(Counting {
            cache: ImageCache::new(
                CacheStore::open(
                    DiskCache::open_at(base, CacheKind::DecodedTextures).unwrap(),
                    journal,
                )
                .unwrap(),
            ),
            decoded: AtomicUsize::new(0),
        })
    });
    let metadata = wlr_content::load_project(root).unwrap();
    let options = SceneLoadOptions {
        shader_host: &NoShaders,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let guard = keep_decoded_images(
        images
            .clone()
            .map(|images| images as Arc<dyn DecodedImages>),
    );
    let scene = with_scene_shader_prefetch_threads(helpers, || {
        wlr_content::load_scene_with_options(root, None, &metadata, &options)
    })
    .unwrap();
    drop(guard);
    let decoded = images.map_or(0, |images| {
        if then == Then::ShowFrame {
            images.cache.store_waiting();
        }
        // Dropping the cache joins its writer: everything is on disk.
        images.decoded.load(Ordering::SeqCst)
    });
    let lines = std::mem::take(&mut *lines.lock().unwrap());
    (format!("{scene:?}"), decoded, lines)
}

fn entry(base: &Path) -> PathBuf {
    let entries: Vec<_> = std::fs::read_dir(base.join("wallarium/scene-cache/decoded-textures"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [entry] = entries.as_slice() else {
        panic!("one image, one entry: {entries:?}")
    };
    entry.clone()
}

#[test]
fn the_second_load_reads_the_pixels_the_first_decoded() {
    for kind in [2, 13] {
        let root = project(kind);
        let base = tempfile::tempdir().unwrap();
        let (uncached, ..) = load(root.path(), None, 1, Then::Leave);
        assert_eq!(
            load(root.path(), Some(base.path()), 1, Then::ShowFrame),
            (uncached.clone(), 1, vec![])
        );
        // The loader alone and a prefetch helper share the entry.
        for helpers in [1, 0] {
            assert_eq!(
                load(root.path(), Some(base.path()), helpers, Then::ShowFrame),
                (uncached.clone(), 0, vec![]),
                "format {kind}, {helpers} helpers"
            );
        }
        entry(base.path());
    }
}

#[test]
fn a_damaged_entry_is_journaled_decoded_again_and_replaced() {
    let root = project(2);
    let base = tempfile::tempdir().unwrap();
    let (scene, ..) = load(root.path(), Some(base.path()), 1, Then::ShowFrame);
    let path = entry(base.path());
    let mut bytes = std::fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&path, bytes).unwrap();

    let reason = "scene cache: decoded-textures entry rejected: body hash mismatch";
    assert_eq!(
        load(root.path(), Some(base.path()), 1, Then::ShowFrame),
        (scene.clone(), 1, vec![reason.to_owned()])
    );
    assert_eq!(
        load(root.path(), Some(base.path()), 1, Then::ShowFrame),
        (scene, 0, vec![])
    );
}

#[test]
fn a_load_that_showed_no_frame_stores_nothing() {
    let root = project(2);
    let base = tempfile::tempdir().unwrap();
    let (scene, decoded, _) = load(root.path(), Some(base.path()), 1, Then::Leave);
    assert_eq!(decoded, 1);
    assert_eq!(
        load(root.path(), Some(base.path()), 1, Then::ShowFrame),
        (scene, 1, vec![])
    );
}

#[test]
fn an_intact_entry_of_another_length_is_not_an_image() {
    let root = project(2);
    let base = tempfile::tempdir().unwrap();
    let (scene, ..) = load(root.path(), Some(base.path()), 1, Then::ShowFrame);
    // An entry that passes every check of the store, a pixel short.
    let short: Vec<u8> = vec![7; PIXEL_BYTES - 4];
    let path = entry(base.path());
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.truncate(41); // Magic, version, kind and key.
    bytes.extend_from_slice(&(short.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&Sha256::digest(&short));
    bytes.extend_from_slice(&short);
    std::fs::write(&path, bytes).unwrap();

    let reason = format!(
        "scene cache: decoded-textures entry rejected: {} pixel bytes, expected {PIXEL_BYTES}",
        PIXEL_BYTES - 4
    );
    assert_eq!(
        load(root.path(), Some(base.path()), 1, Then::ShowFrame),
        (scene.clone(), 1, vec![reason])
    );
    assert_eq!(
        load(root.path(), Some(base.path()), 1, Then::ShowFrame),
        (scene, 0, vec![])
    );
}
