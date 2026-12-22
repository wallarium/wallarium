//! Compiled pipelines kept between processes, one entry per shader pair.
//!
//! The driver compiles a pipeline for tens of milliseconds, and its own disk
//! cache may be written only when the process ends. So pipelines are built
//! through [`wgpu::PipelineCache`]s filled from the [`PipelineStore`], and the
//! compiled data goes back to the store right after a frame was shown
//! ([`Gpu::store_pipelines`](crate::Gpu::store_pipelines)).
//!
//! An entry holds the pipelines of one vertex and one fragment shader on one
//! device. Scenes share the engine's own shaders, so a scene never shown before
//! finds most of its pipelines. Pipelines that differ only in state (blending,
//! target format, layout) share an entry and with it the compiled shaders; the
//! driver matches the whole pipeline inside the data, so an entry never gives a
//! wrong one. An entry read from the store is written back with what was added.
//! Two processes adding to one entry at the same moment keep the later write;
//! what the other added is compiled and added again when next needed.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    thread::JoinHandle,
};

use wlr_content::load_trace::{self, Phase};

/// Where compiled pipelines are kept between processes. The renderer does not
/// know the place; a store that fails answers as if it held nothing.
///
/// # Safety
/// [`load`](Self::load) returns exactly the bytes an earlier
/// [`store`](Self::store) was given for the same `shaders`, or `None`: the
/// driver parses them without checking them.
#[allow(
    unsafe_code,
    reason = "an implementor vouches for bytes the driver parses unchecked"
)]
pub unsafe trait PipelineStore: Send + Sync {
    /// The compiled data stored for `shaders`, its integrity verified.
    fn load(&self, shaders: &[u8]) -> Option<Vec<u8>>;
    /// Stores the compiled data of `shaders`. Called on a thread of its own;
    /// may block.
    fn store(&self, shaders: &[u8], compiled: &[u8]);
}

/// A shader module with the source that identifies it.
#[derive(Clone, Debug)]
pub(crate) struct ShaderModule {
    pub(crate) module: wgpu::ShaderModule,
    pub(crate) source: Cow<'static, str>,
}

/// One entry point of a module.
#[derive(Clone, Copy)]
pub(crate) struct EntryPoint<'a> {
    pub(crate) module: &'a ShaderModule,
    pub(crate) entry: &'a str,
}

/// What varies between the renderer's pipelines: all draw triangle lists into
/// one colour target without depth or multisampling.
pub(crate) struct Pipeline<'a> {
    pub(crate) label: &'a str,
    pub(crate) layout: &'a wgpu::PipelineLayout,
    pub(crate) vertex: EntryPoint<'a>,
    pub(crate) buffers: &'a [Option<wgpu::VertexBufferLayout<'a>>],
    pub(crate) fragment: EntryPoint<'a>,
    pub(crate) target: wgpu::ColorTargetState,
}

impl Pipeline<'_> {
    pub(crate) fn create(
        &self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
    ) -> wgpu::RenderPipeline {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(self.label),
            layout: Some(self.layout),
            vertex: wgpu::VertexState {
                module: &self.vertex.module.module,
                entry_point: Some(self.vertex.entry),
                compilation_options: Default::default(),
                buffers: self.buffers,
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &self.fragment.module.module,
                entry_point: Some(self.fragment.entry),
                compilation_options: Default::default(),
                targets: &[Some(self.target.clone())],
            }),
            multiview_mask: None,
            cache,
        })
    }

    /// The bytes naming this pipeline's shaders on `device`; every part is
    /// delimited.
    fn shaders(&self, device: &str) -> Vec<u8> {
        let parts = [
            device,
            self.vertex.entry,
            self.vertex.module.source.as_ref(),
            self.fragment.entry,
            self.fragment.module.source.as_ref(),
        ];
        let mut shaders = Vec::new();
        for part in parts {
            shaders.extend((part.len() as u64).to_le_bytes());
            shaders.extend(part.as_bytes());
        }
        shaders
    }
}

/// The cache of a shader pair.
struct Opened {
    cache: wgpu::PipelineCache,
    /// What the store held for it.
    stored: Option<Vec<u8>>,
}

/// A shader pair used since the last [`PipelineCaches::store_used`].
#[derive(Default)]
struct Used {
    /// Set by the first thread that needs it; the others wait for it.
    opened: Arc<OnceLock<Opened>>,
    /// Pipelines the driver is building through it now.
    building: usize,
}

/// The pipeline caches of one device over its store.
pub(crate) struct PipelineCaches {
    store: Arc<dyn PipelineStore>,
    /// Adapter and driver version: another driver cannot read the data.
    device: String,
    used: Mutex<BTreeMap<Vec<u8>, Used>>,
    /// Threads writing to the store; joined on drop, so none uses the device
    /// while the process tears the driver down.
    writers: Mutex<Vec<JoinHandle<()>>>,
}

impl PipelineCaches {
    /// `None` when `device` has no pipeline caches (only Vulkan does) or `open`
    /// gives no store; `open` is called only for a device that has them.
    pub(crate) fn new(
        adapter: &wgpu::AdapterInfo,
        device: &wgpu::Device,
        open: impl FnOnce() -> Option<Arc<dyn PipelineStore>>,
    ) -> Option<Self> {
        if !device.features().contains(wgpu::Features::PIPELINE_CACHE) {
            return None;
        }
        let key = wgpu::util::pipeline_cache_key(adapter)?;
        Some(Self {
            store: open()?,
            device: format!("{key} {}", adapter.driver_info),
            used: Mutex::default(),
            writers: Mutex::default(),
        })
    }

    /// Builds `pipeline` through the cache of its shaders.
    pub(crate) fn create(
        &self,
        device: &wgpu::Device,
        pipeline: &Pipeline<'_>,
    ) -> wgpu::RenderPipeline {
        let shaders = pipeline.shaders(&self.device);
        let cache = self.begin(device, &shaders);
        let built = pipeline.create(device, Some(&cache));
        self.end(&shaders);
        built
    }

    /// The cache to build a pipeline of `shaders` through; it is not stored
    /// before the matching [`Self::end`].
    fn begin(&self, device: &wgpu::Device, shaders: &[u8]) -> wgpu::PipelineCache {
        let opened = {
            let mut used = self.used();
            let used = used.entry(shaders.to_vec()).or_default();
            used.building += 1;
            Arc::clone(&used.opened)
        };
        // The store and the driver answer outside the lock: only threads that
        // need this entry wait.
        let opened = opened.get_or_init(|| {
            let stored = self.store.load(shaders);
            load_trace::count(if stored.is_some() {
                Phase::GpuPipelineCacheHit
            } else {
                Phase::GpuPipelineCacheMiss
            });
            Opened {
                cache: open(device, stored.as_deref()),
                stored,
            }
        });
        opened.cache.clone()
    }

    /// A pipeline begun with `shaders` is built.
    fn end(&self, shaders: &[u8]) {
        self.used()
            .get_mut(shaders)
            .expect("an entry stays while a pipeline is built through it")
            .building -= 1;
    }

    fn used(&self) -> MutexGuard<'_, BTreeMap<Vec<u8>, Used>> {
        self.used.lock().expect("pipeline caches poisoned")
    }

    /// Hands the caches used since the last call to a thread that stores those
    /// the driver added to, then ends. An entry with a pipeline still being built
    /// waits for a later call. Nothing built: does nothing.
    pub(crate) fn store_used(&self) {
        let used: BTreeMap<_, _> = self
            .used()
            .extract_if(.., |_, used| used.building == 0)
            .collect();
        if used.is_empty() {
            return;
        }
        let store = Arc::clone(&self.store);
        let writer = std::thread::Builder::new()
            .name("pipeline-store".into())
            .spawn(move || {
                for (shaders, used) in used {
                    let Opened { cache, stored } = used
                        .opened
                        .get()
                        .expect("an entry was opened before its pipelines were built");
                    if let Some(compiled) = cache.get_data()
                        && stored.as_ref() != Some(&compiled)
                    {
                        store.store(&shaders, &compiled);
                    }
                }
            });
        match writer {
            Ok(writer) => {
                let mut writers = self.writers.lock().expect("pipeline writers poisoned");
                writers.retain(|writer| !writer.is_finished());
                writers.push(writer);
            }
            Err(error) => eprintln!("GPU: compiled pipelines not stored: writer thread: {error}"),
        }
    }
}

impl fmt::Debug for PipelineCaches {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipelineCaches")
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}

impl Drop for PipelineCaches {
    fn drop(&mut self) {
        let writers = self
            .writers
            .get_mut()
            .expect("no code panics while it holds the writers");
        for writer in writers.drain(..) {
            // A panic was reported by the hook on the writer thread; what it
            // did not store is compiled again next time.
            drop(writer.join());
        }
    }
}

/// A cache holding `stored`, or an empty one when there is none or wgpu refuses
/// its header.
#[allow(
    unsafe_code,
    reason = "wgpu passes stored pipeline data to the driver unchecked"
)]
fn open(device: &wgpu::Device, stored: Option<&[u8]>) -> wgpu::PipelineCache {
    // SAFETY: `stored` is what `PipelineCache::get_data` returned earlier: the
    // contract of `PipelineStore::load`, to which only `store_used` gives data.
    // Data of another device or driver is not found: the key names the adapter's
    // vendor and device and the driver version. Beyond that wgpu checks only its
    // own header: `fallback` turns a damaged or outdated one into an empty
    // cache, while one of another adapter would be a device error. The
    // `pipelineCacheUUID` inside is checked by the driver, not by wgpu.
    unsafe {
        device.create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
            label: Some("stored-pipelines"),
            data: stored,
            fallback: true,
        })
    }
}

#[cfg(test)]
#[path = "pipeline_cache_tests.rs"]
mod tests;
