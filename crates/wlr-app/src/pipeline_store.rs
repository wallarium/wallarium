//! Compiled GPU pipelines on disk for the processes that show wallpapers
//! (decision `perf/gpu-pipeline-cache-per-shaders`).

use std::sync::Arc;

use wlr_host_env::scene_cache::{CacheKind, DiskCache, Lookup};
use wlr_render::PipelineStore;

use crate::shader_cache::{self, Journal};

/// The engine part of every key. wgpu's shader translation belongs to the
/// engine version: a new one compiles its pipelines anew.
const ENGINE: &[u8] = concat!("gpu-pipelines/1 ", env!("CARGO_PKG_VERSION")).as_bytes();

/// The [`CacheKind::GpuPipelines`] directory behind the renderer's store.
struct DiskPipelines {
    cache: DiskCache,
    journal: Journal,
}

/// How a display process gets its store. The entry point chooses it: the product
/// passes [`open_user`], a benchmark or a test gives none or one of its own, so
/// neither its results nor the user's cache depend on the other.
pub(crate) type OpenStore = fn() -> Option<Arc<dyn PipelineStore>>;

/// The user's pipeline store; `None` when the cache is off or cannot be opened.
pub(crate) fn open_user() -> Option<Arc<dyn PipelineStore>> {
    let journal = shader_cache::stderr_journal();
    let cache = shader_cache::open_user(CacheKind::GpuPipelines, &journal)?;
    Some(open(cache, journal))
}

/// The renderer's store over `cache`, a [`CacheKind::GpuPipelines`] directory.
pub(crate) fn open(cache: DiskCache, journal: Journal) -> Arc<dyn PipelineStore> {
    Arc::new(DiskPipelines { cache, journal })
}

impl DiskPipelines {
    fn report(&self, what: &str, reason: &dyn std::fmt::Display) {
        (self.journal)(&format!("scene cache: gpu-pipelines {what}: {reason}"));
    }
}

#[allow(
    unsafe_code,
    reason = "states the integrity contract of the pipeline store"
)]
// SAFETY: `get` answers a hit only for a body whose SHA-256, length and key match
// the header `put` wrote with it, in a directory only this user can write.
unsafe impl PipelineStore for DiskPipelines {
    fn load(&self, shaders: &[u8]) -> Option<Vec<u8>> {
        match self.cache.get(&self.cache.key(ENGINE, shaders)) {
            Ok(Lookup::Hit(compiled)) => Some(compiled),
            Ok(Lookup::Miss) => None,
            Ok(Lookup::Rejected(rejection)) => {
                self.report("entry rejected", &rejection);
                None
            }
            Err(error) => {
                self.report("read failed", &error);
                None
            }
        }
    }

    fn store(&self, shaders: &[u8], compiled: &[u8]) {
        if let Err(error) = self.cache.put(&self.cache.key(ENGINE, shaders), compiled) {
            self.report("write failed", &error);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn store(root: &std::path::Path) -> (Arc<dyn PipelineStore>, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let journal = Arc::clone(&lines);
        let cache = DiskCache::open_at(root, CacheKind::GpuPipelines).expect("cache directory");
        let store = open(
            cache,
            Arc::new(move |line| journal.lock().unwrap().push(line.to_owned())),
        );
        (store, lines)
    }

    #[test]
    fn compiled_data_is_read_back_by_another_process_under_its_shaders_only() {
        let root = tempfile::tempdir().unwrap();
        let (writer, lines) = store(root.path());
        writer.store(b"shaders", b"compiled");
        let (reader, _) = store(root.path());
        assert_eq!(reader.load(b"shaders").as_deref(), Some(&b"compiled"[..]));
        assert_eq!(reader.load(b"another"), None);
        assert!(lines.lock().unwrap().is_empty());
    }

    #[test]
    fn damaged_data_never_reaches_the_driver_and_is_reported() {
        let root = tempfile::tempdir().unwrap();
        let (store, lines) = store(root.path());
        store.store(b"shaders", b"compiled");
        let entry = std::fs::read_dir(root.path().join("wallarium/scene-cache/gpu-pipelines"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut bytes = std::fs::read(&entry).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&entry, bytes).unwrap();
        assert_eq!(store.load(b"shaders"), None);
        assert_eq!(
            *lines.lock().unwrap(),
            ["scene cache: gpu-pipelines entry rejected: body hash mismatch"]
        );
    }
}
