//! Decoded embedded images kept on disk between processes (decision
//! `perf/decoded-texture-cache`).
//!
//! [`ImageCache`] answers the loader and its prefetch helpers. The key is the
//! encoded image under the identity of the decoder, its limits and the extent
//! the texture declares. The body is the raw pixels: reading and hashing them is
//! faster than unpacking a compressed body.
//!
//! A miss costs the load the lookup, and the encoded image is set aside. After
//! a shown frame ([`ImageCache::store_waiting`]) the writer decodes it again and
//! stores the pixels: copying a 4K image's pixels during the load takes the load
//! longer. A wallpaper that never showed a frame stores nothing.

use std::sync::Mutex;

use wlr_content::{
    DecodedImages, EncodedImage,
    load_trace::{self, Phase},
};
use wlr_host_env::scene_cache::{CacheKey, CacheKind};

use crate::cache_store::{CacheStore, Found};

/// Memory of the encoded images set aside. One that does not fit is not
/// stored: a later miss.
const WAITING_BYTES: usize = 64 << 20;

/// The cache of decoded images of the process that shows scenes.
pub(crate) struct ImageCache {
    store: CacheStore,
    /// Missed images, stored after the next shown frame.
    waiting: Mutex<Vec<(CacheKey, EncodedImage)>>,
}

impl ImageCache {
    /// The user's cache directory; `None` when the cache is off or cannot be
    /// opened (journaled to stderr).
    pub(crate) fn open_user() -> Option<Self> {
        CacheStore::open_user(CacheKind::DecodedTextures).map(Self::new)
    }

    fn new(store: CacheStore) -> Self {
        Self {
            store,
            waiting: Mutex::default(),
        }
    }

    /// Hands the images missed since the last call to the writer. Call it after
    /// a present; costs a lock when nothing was missed.
    pub(crate) fn store_waiting(&self) {
        for (key, image) in std::mem::take(&mut *self.waiting()) {
            // An image the load could not decode is not stored either.
            self.store.put(key, image.bytes().len(), move || {
                image.decode("TEX mip zero").ok()
            });
        }
    }

    fn set_aside(&self, key: CacheKey, image: &EncodedImage) {
        let mut waiting = self.waiting();
        let held: usize = waiting.iter().map(|(_, image)| image.bytes().len()).sum();
        if held + image.bytes().len() <= WAITING_BYTES {
            waiting.push((key, image.clone()));
        }
    }

    fn waiting(&self) -> std::sync::MutexGuard<'_, Vec<(CacheKey, EncodedImage)>> {
        self.waiting
            .lock()
            .expect("no code panics while it holds the waiting images")
    }
}

impl DecodedImages for ImageCache {
    fn stored(&self, image: &EncodedImage) -> Option<Vec<u8>> {
        let _trace = load_trace::span(Phase::TextureCacheRead);
        let key = self.store.key(&image.decoder(), image.bytes());
        let expected = image.pixel_bytes();
        match self.store.get(&key) {
            Found::Hit(pixels) if pixels.len() == expected => {
                load_trace::count(Phase::TextureCacheHit);
                return Some(pixels);
            }
            Found::Hit(pixels) => {
                let found = pixels.len();
                self.store
                    .reject(&format!("{found} pixel bytes, expected {expected}"));
                load_trace::count(Phase::TextureCacheReject);
            }
            Found::Miss => load_trace::count(Phase::TextureCacheMiss),
            Found::Rejected => load_trace::count(Phase::TextureCacheReject),
        }
        self.set_aside(key, image);
        None
    }
}

#[cfg(test)]
#[path = "../tests/image_cache/store.rs"]
mod tests;
