//! Compiled GPU pipelines on disk for the processes that show wallpapers
//! (decision `perf/gpu-pipeline-cache-per-shaders`).

use std::sync::Arc;

use wlr_host_env::scene_cache::CacheKind;
use wlr_render::{CompiledPipelines, PipelineStore};

use crate::cache_store::{CacheStore, Found};

/// The engine part of every key. wgpu's shader translation belongs to the
/// engine version: a new one compiles its pipelines anew.
const ENGINE: &[u8] = concat!("gpu-pipelines/1 ", env!("CARGO_PKG_VERSION")).as_bytes();

/// The [`CacheKind::GpuPipelines`] directory behind the renderer's store.
struct DiskPipelines(CacheStore);

/// How a display process gets its store. The entry point chooses it: the product
/// passes [`open_user`], a benchmark or a test gives none or one of its own, so
/// neither its results nor the user's cache depend on the other.
pub(crate) type OpenStore = fn() -> Option<Arc<dyn PipelineStore>>;

/// The user's pipeline store; `None` when the cache is off or cannot be opened.
pub(crate) fn open_user() -> Option<Arc<dyn PipelineStore>> {
    CacheStore::open_user(CacheKind::GpuPipelines).map(open)
}

/// The renderer's store over `store`, a [`CacheKind::GpuPipelines`] directory.
pub(crate) fn open(store: CacheStore) -> Arc<dyn PipelineStore> {
    Arc::new(DiskPipelines(store))
}

#[allow(
    unsafe_code,
    reason = "states the integrity contract of the pipeline store"
)]
// SAFETY: `CacheStore::get` answers a hit only for a body whose SHA-256, length and key match
// the header `put` wrote with it, in a directory only this user can write.
unsafe impl PipelineStore for DiskPipelines {
    fn load(&self, shaders: &[u8]) -> Option<Vec<u8>> {
        match self.0.get(&self.0.key(ENGINE, shaders)) {
            Found::Hit(compiled) => Some(compiled),
            Found::Miss | Found::Rejected => None,
        }
    }

    fn store(&self, shaders: &[u8], compiled: CompiledPipelines) {
        // Waiting, it holds a driver cache: about the size of its shaders.
        self.0
            .put(self.0.key(ENGINE, shaders), shaders.len(), compiled);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Mutex;

    use wlr_host_env::scene_cache::DiskCache;

    use super::*;

    fn store(root: &std::path::Path) -> (Arc<dyn PipelineStore>, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let journal = Arc::clone(&lines);
        let cache = DiskCache::open_at(root, CacheKind::GpuPipelines).expect("cache directory");
        let store = CacheStore::open(
            cache,
            Arc::new(move |line| journal.lock().unwrap().push(line.to_owned())),
        );
        (open(store.expect("writer thread")), lines)
    }

    #[test]
    fn compiled_data_is_read_back_by_another_process_under_its_shaders_only() {
        let root = tempfile::tempdir().unwrap();
        let (writer, lines) = store(root.path());
        writer.store(b"shaders", Box::new(|| Some(b"compiled".to_vec())));
        drop(writer); // Waits for the write.
        let (reader, _) = store(root.path());
        assert_eq!(reader.load(b"shaders").as_deref(), Some(&b"compiled"[..]));
        assert_eq!(reader.load(b"another"), None);
        assert!(lines.lock().unwrap().is_empty());
    }

    #[test]
    fn damaged_data_never_reaches_the_driver_and_is_reported() {
        let root = tempfile::tempdir().unwrap();
        let (writer, _) = store(root.path());
        writer.store(b"shaders", Box::new(|| Some(b"compiled".to_vec())));
        drop(writer);
        let (store, lines) = store(root.path());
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
