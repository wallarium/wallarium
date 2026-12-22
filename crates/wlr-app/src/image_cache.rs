//! Decoded embedded images kept on disk between processes (decision
//! `perf/decoded-texture-cache`).
//!
//! [`ImageCache`] answers the loader and its prefetch helpers. The key is the
//! encoded image under the identity of the decoder, its limits and the extent
//! the texture declares. The body is the raw pixels: reading and hashing them is
//! faster than unpacking a compressed body.

use wlr_content::{
    DecodedImages, EncodedImage,
    load_trace::{self, Phase},
};
use wlr_host_env::scene_cache::CacheKind;

use crate::cache_store::{CacheStore, Found};

/// The cache of decoded images of the process that shows scenes.
pub(crate) struct ImageCache {
    store: CacheStore,
}

impl ImageCache {
    /// The user's cache directory; `None` when the cache is off or cannot be
    /// opened (journaled to stderr).
    pub(crate) fn open_user() -> Option<Self> {
        CacheStore::open_user(CacheKind::DecodedTextures).map(Self::new)
    }

    fn new(store: CacheStore) -> Self {
        Self { store }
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
        None
    }

    fn decoded(&self, image: &EncodedImage, pixels: &[u8]) {
        let pixels = pixels.to_vec();
        self.store.put(
            self.store.key(&image.decoder(), image.bytes()),
            pixels.len(),
            move || Some(pixels),
        );
    }
}

#[cfg(test)]
#[path = "../tests/image_cache/store.rs"]
mod tests;
