use std::{
    sync::{
        Barrier,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use wlr_content::{BlendMode, DecodedImage, ImageSource, Scene, SceneImage};

use super::*;
use crate::{Gpu, SceneRenderer};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// A store in memory; `written` lists the keys in the order of writes, `loads`
/// counts the reads.
#[derive(Default)]
struct Memory {
    entries: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
    written: Mutex<Vec<Vec<u8>>>,
    loads: AtomicUsize,
    load_time: Duration,
}

#[allow(unsafe_code, reason = "states the store contract for the test store")]
// SAFETY: the entries are what `store` was given, or bytes without the header of
// wgpu, which wgpu refuses before the driver sees them.
unsafe impl PipelineStore for Memory {
    fn load(&self, shaders: &[u8]) -> Option<Vec<u8>> {
        self.loads.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(self.load_time);
        self.entries.lock().unwrap().get(shaders).cloned()
    }

    fn store(&self, shaders: &[u8], compiled: &[u8]) {
        self.entries
            .lock()
            .unwrap()
            .insert(shaders.to_vec(), compiled.to_vec());
        self.written.lock().unwrap().push(shaders.to_vec());
    }
}

impl Memory {
    fn take_written(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.written.lock().unwrap())
    }
}

/// A GPU over `store`, as a process of its own would open it; `None` (with a
/// note) where no adapter has pipeline caches.
fn gpu(store: &Arc<Memory>) -> Option<Gpu> {
    let gpu = match Gpu::new(Gpu::instance(), None) {
        Ok(gpu) => gpu,
        Err(error) => {
            eprintln!("skipping pipeline store test: {error}");
            return None;
        }
    };
    let store: Arc<dyn PipelineStore> = Arc::<Memory>::clone(store);
    let gpu = gpu.with_pipeline_store(|| Some(store));
    if gpu.pipelines.is_none() {
        eprintln!("skipping pipeline store test: the adapter has no pipeline caches");
        return None;
    }
    Some(gpu)
}

fn scene(color: [u8; 4]) -> Scene {
    Scene {
        draw_order: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        width: 8,
        height: 8,
        clear_color: [0.25, 0.5, 0.75, 1.0],
        images: vec![SceneImage {
            initially_visible: true,
            parallax_depth: [0.; 2],
            perspective: false,
            source: ImageSource::Texture(DecodedImage {
                width: 1,
                height: 1,
                rgba: color.to_vec(),
            }),
            origin: [3.0, 4.0, 0.0],
            size: [5.0, 3.0],
            scale: [1.0; 3],
            angles: [0.0, 0.0, 0.3],
            color: [1.0; 4],
            blend_mode: BlendMode::Translucent,
            color_blend_mode: None,
            effects: Vec::new(),
            puppet: None,
            mesh: None,
        }],
        particles: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: None,
    }
}

/// Shows `scene` on a GPU of its own: builds, captures, stores, ends.
fn show(store: &Arc<Memory>, scene: &Scene) -> Option<Vec<u8>> {
    let gpu = gpu(store)?;
    let mut renderer = SceneRenderer::new(&gpu, scene, FORMAT).unwrap();
    let pixels = renderer.capture(&gpu, [16, 16], Duration::ZERO, 0).unwrap();
    gpu.store_pipelines();
    // Dropping the GPU waits for the writer.
    Some(pixels)
}

#[test]
fn another_scene_reuses_the_stored_pipelines_and_the_picture_is_the_same() {
    let store = Arc::new(Memory::default());
    let Some(compiled) = show(&store, &scene([200, 40, 10, 128])) else {
        return;
    };
    let first = store.take_written();
    assert!(!first.is_empty(), "a first show stores what it compiled");
    assert_eq!(first.len(), store.entries.lock().unwrap().len());

    assert_eq!(
        show(&store, &scene([200, 40, 10, 128])).unwrap(),
        compiled,
        "stored pipelines draw the same picture"
    );
    let other = show(&store, &scene([10, 220, 90, 255])).unwrap();
    assert_ne!(other, compiled);
    assert_eq!(
        store.take_written(),
        Vec::<Vec<u8>>::new(),
        "nothing was compiled again"
    );
}

#[test]
fn data_wgpu_refuses_is_compiled_and_replaced() {
    let store = Arc::new(Memory::default());
    let scene = scene([200, 40, 10, 128]);
    let Some(compiled) = show(&store, &scene) else {
        return;
    };
    let written = store.take_written();
    for data in store.entries.lock().unwrap().values_mut() {
        *data = b"not pipeline data".to_vec();
    }
    assert_eq!(show(&store, &scene).unwrap(), compiled);
    assert_eq!(store.take_written(), written, "every entry was replaced");
}

#[test]
fn pipelines_are_stored_while_the_process_lives_and_only_once() {
    let store = Arc::new(Memory::default());
    let Some(gpu) = gpu(&store) else {
        return;
    };
    let _renderer = SceneRenderer::new(&gpu, &scene([1, 2, 3, 255]), FORMAT).unwrap();
    assert!(store.take_written().is_empty(), "loading writes nothing");
    gpu.store_pipelines();
    let caches = gpu.pipelines.as_ref().unwrap();
    // The writer ends by itself: a parked process keeps no thread waiting.
    for writer in caches.writers.lock().unwrap().drain(..) {
        writer.join().unwrap();
    }
    assert!(!store.take_written().is_empty());
    gpu.store_pipelines();
    assert!(
        caches.writers.lock().unwrap().is_empty(),
        "nothing new was built, no thread starts"
    );
}

#[test]
fn an_entry_is_not_stored_while_a_pipeline_is_built_through_it() {
    let store = Arc::new(Memory::default());
    let Some(gpu) = gpu(&store) else {
        return;
    };
    let caches = gpu.pipelines.as_ref().unwrap();
    let first = caches.begin(&gpu.device, b"shaders");
    assert_eq!(caches.begin(&gpu.device, b"shaders"), first, "one cache");
    caches.end(b"shaders");
    gpu.store_pipelines();
    assert!(caches.writers.lock().unwrap().is_empty(), "one is building");
    caches.end(b"shaders");
    gpu.store_pipelines();
    drop(gpu);
    assert_eq!(store.take_written(), [b"shaders".to_vec()]);
}

#[test]
fn threads_that_need_one_entry_at_once_read_it_once() {
    let store = Arc::new(Memory {
        load_time: Duration::from_millis(100),
        ..Memory::default()
    });
    let Some(gpu) = gpu(&store) else {
        return;
    };
    let caches = gpu.pipelines.as_ref().unwrap();
    let start = Barrier::new(4);
    let opened = std::thread::scope(|scope| {
        [(); 4]
            .map(|()| {
                scope.spawn(|| {
                    start.wait();
                    caches.begin(&gpu.device, b"shaders")
                })
            })
            .map(|thread| thread.join().unwrap())
    });
    assert!(opened.iter().all(|cache| *cache == opened[0]), "one cache");
    assert_eq!(store.loads.load(Ordering::Relaxed), 1);
}
