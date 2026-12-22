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
pub(crate) fn project(kind: u32) -> tempfile::TempDir {
    project_padded(kind, &[0])
}

/// A scene with a picture for each of `paddings`, the zero bytes that follow the
/// encoded image: decoders ignore them, the size of the payload counts them.
fn project_padded(kind: u32, paddings: &[usize]) -> tempfile::TempDir {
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
    let mut objects = Vec::new();
    for index in 0..paddings.len() {
        objects.push(serde_json::json!({"image": format!("models/{index}.json"), "size": "2 2"}));
        write(
            &format!("models/{index}.json"),
            format!(r#"{{"material":"materials/{index}.json"}}"#).as_bytes(),
        );
        write(
            &format!("materials/{index}.json"),
            format!(r#"{{"passes":[{{"shader":"genericimage2","textures":["{index}"]}}]}}"#)
                .as_bytes(),
        );
    }
    let scene = serde_json::json!({
        "general": {"orthogonalprojection": {"width": 2, "height": 2}},
        "objects": objects,
    });
    write("scene.json", scene.to_string().as_bytes());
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
    for (index, padding) in paddings.iter().enumerate() {
        let mut encoded = encoded.get_ref().clone();
        encoded.resize(encoded.len() + padding, 0);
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
        write(&format!("materials/{index}.tex"), &texture);
    }
    root
}

/// The cache under `base`; a journal line fails the test.
pub(crate) fn quiet_cache(base: &Path) -> ImageCache {
    let cache = DiskCache::open_at(base, CacheKind::DecodedTextures).unwrap();
    ImageCache::new(CacheStore::open(cache, Arc::new(|line| panic!("{line}"))).unwrap())
}

/// The scene of `root`, its images from `images`.
pub(crate) fn load_scene(
    root: &Path,
    images: Option<Arc<dyn DecodedImages>>,
    helpers: usize,
) -> wlr_content::Scene {
    let metadata = wlr_content::load_project(root).unwrap();
    let options = SceneLoadOptions {
        shader_host: &NoShaders,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let _images = keep_decoded_images(images);
    with_scene_shader_prefetch_threads(helpers, || {
        wlr_content::load_scene_with_options(root, None, &metadata, &options)
    })
    .unwrap()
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
    let scene = load_scene(
        root,
        images
            .clone()
            .map(|images| images as Arc<dyn DecodedImages>),
        helpers,
    );
    let decoded = images.map_or(0, |images| {
        if then == Then::ShowFrame {
            images.cache.store_waiting();
            // The writer takes results in order: after this one all are on disk.
            let store = &images.cache.store;
            let (done, written) = std::sync::mpsc::channel();
            store.put(store.key(b"", b"last"), 0, move || {
                done.send(()).unwrap();
                None
            });
            written.recv().unwrap();
        }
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

/// Keeps the images a load asks for.
#[derive(Default)]
struct Asked(Mutex<Vec<EncodedImage>>);

impl DecodedImages for Asked {
    fn stored(&self, image: &EncodedImage) -> Option<Vec<u8>> {
        self.0.lock().unwrap().push(image.clone());
        None
    }
}

/// The images of a scene with a picture for each of `paddings`.
fn images(paddings: &[usize]) -> Vec<EncodedImage> {
    let asked = Arc::new(Asked::default());
    let root = project_padded(2, paddings);
    load_scene(root.path(), Some(asked.clone()), 0);
    let images = std::mem::take(&mut *asked.0.lock().unwrap());
    assert_eq!(images.len(), paddings.len());
    images
}

#[test]
fn images_set_aside_are_distinct_and_bounded() {
    let base = tempfile::tempdir().unwrap();
    let cache = quiet_cache(base.path());
    // Two of the large ones exceed the bound; a small one still fits.
    let large = WAITING_BYTES / 2 + 1;
    let images = images(&[large, large + 1, 0]);
    for image in images.iter().chain(&images) {
        assert_eq!(cache.stored(image), None);
    }
    let waiting: Vec<_> = cache
        .waiting()
        .iter()
        .map(|(_, image)| image.bytes().len())
        .collect();
    assert_eq!(
        waiting,
        [images[0].bytes().len(), images[2].bytes().len()],
        "each once, within the bound"
    );
}

#[test]
fn a_cache_that_goes_leaves_the_images_not_begun() {
    let base = tempfile::tempdir().unwrap();
    let cache = quiet_cache(base.path());
    let (release, released) = std::sync::mpsc::channel::<()>();
    // The image being stored when the process stops.
    cache.store.put(cache.store.key(b"", b"begun"), 0, move || {
        released.recv().unwrap();
        Some(b"begun".to_vec())
    });
    for image in images(&[0, 1]) {
        assert_eq!(cache.stored(&image), None);
    }
    cache.store_waiting();
    let closing = Arc::clone(&cache.closing);
    let stopping = std::thread::spawn(move || drop(cache));
    while !closing.load(Ordering::Relaxed) {
        std::thread::yield_now();
    }
    release.send(()).unwrap();
    stopping.join().unwrap();
    let begun = std::fs::read(entry(base.path())).unwrap();
    assert!(begun.ends_with(b"begun"));
}
