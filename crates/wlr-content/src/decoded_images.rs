//! Decoded PNG/JPEG images kept between loads by the host.
//!
//! The host installs its store for the loading thread with [`keep_decoded_images`].
//! Every embedded image passes through [`pixels`], on the loader and on the prefetch
//! helpers alike, so both read and fill the same entries.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::sync::Arc;

use crate::{ContentError, Limits};

/// What produces the pixels. A change of any decoder that affects the output
/// needs a new value; a test holds the versions to `Cargo.lock`.
const DECODER: &str = "rgba8/1 image 0.25.10 png 0.18.1 zune-jpeg 0.5.15";

/// Smaller images decode within a few milliseconds on a helper.
const MIN_PIXEL_BYTES: usize = 1 << 20;
/// Reading and verifying stored pixels takes as long as writing out the pixels of
/// a PNG; only inflating its data is saved. A PNG packed tighter than this has too
/// little of it.
const MAX_PNG_RATIO: usize = 16;

thread_local! {
    static ACTIVE: RefCell<Option<Arc<dyn DecodedImages>>> = const { RefCell::new(None) };
}

/// A PNG or JPEG embedded in a texture, with everything that shapes its pixels.
#[derive(Clone)]
pub struct EncodedImage {
    /// Shared, so a store can set the image aside without copying it.
    pub(crate) bytes: Arc<Vec<u8>>,
    /// The format id of the texture: 2 is JPEG, otherwise PNG.
    pub(crate) kind: u32,
    /// The extent the texture declares.
    pub(crate) extent: [u32; 2],
    /// These decide whether the decoder admits the image at all.
    pub(crate) limits: Limits,
    /// Length of the decoded pixels.
    pub(crate) pixel_bytes: usize,
}

impl EncodedImage {
    /// The encoded image itself.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Length of the decoded RGBA pixels.
    #[must_use]
    pub fn pixel_bytes(&self) -> usize {
        self.pixel_bytes
    }

    /// Names everything besides [`bytes`](Self::bytes) that shapes the pixels.
    #[must_use]
    pub fn decoder(&self) -> Vec<u8> {
        let [width, height] = self.extent;
        let mut decoder = DECODER.as_bytes().to_vec();
        for word in [self.kind, width, height, self.limits.texture_side] {
            decoder.extend_from_slice(&word.to_le_bytes());
        }
        decoder.extend_from_slice(&(self.limits.decoded_bytes as u64).to_le_bytes());
        decoder
    }

    /// Decodes the pixels, exactly [`pixel_bytes`](Self::pixel_bytes) of them.
    ///
    /// # Errors
    /// The image is malformed, exceeds the limits or has another extent.
    pub fn decode(&self, asset: &str) -> Result<Vec<u8>, ContentError> {
        crate::texture::decode_pixels(&self.bytes, self.kind, self.extent, asset, self.limits)
    }
}

/// A store of decoded pixels that outlives one load.
pub trait DecodedImages: Send + Sync {
    /// The pixels stored for `image`, exactly as many as it has. A failing
    /// store answers as if it held nothing.
    fn stored(&self, image: &EncodedImage) -> Option<Vec<u8>>;

    /// Keeps the `pixels` just decoded from `image`, which was not stored.
    fn decoded(&self, image: &EncodedImage, pixels: &[u8]);
}

/// Uses `images` for the scenes this thread loads until the guard is dropped.
#[must_use = "the store is used only while the guard lives"]
pub fn keep_decoded_images(images: Option<Arc<dyn DecodedImages>>) -> DecodedImagesGuard {
    DecodedImagesGuard {
        previous: ACTIVE.replace(images),
        thread: PhantomData,
    }
}

/// Restores the previous store of the thread on drop.
pub struct DecodedImagesGuard {
    previous: Option<Arc<dyn DecodedImages>>,
    /// The guard belongs to the thread whose store it restores.
    thread: PhantomData<*const ()>,
}

impl Drop for DecodedImagesGuard {
    fn drop(&mut self) {
        ACTIVE.set(self.previous.take());
    }
}

/// The store of the loads on this thread.
pub(crate) fn active() -> Option<Arc<dyn DecodedImages>> {
    ACTIVE.with_borrow(Clone::clone)
}

/// The pixels of `image`: from `images` when reading them is cheaper than
/// decoding, otherwise decoded.
pub(crate) fn pixels(
    images: Option<&dyn DecodedImages>,
    image: &EncodedImage,
    asset: &str,
) -> Result<Vec<u8>, ContentError> {
    let Some(images) =
        images.filter(|_| is_worth_keeping(image.kind, image.bytes.len(), image.pixel_bytes))
    else {
        return image.decode(asset);
    };
    if let Some(pixels) = images.stored(image) {
        return Ok(pixels);
    }
    let pixels = image.decode(asset)?;
    images.decoded(image, &pixels);
    Ok(pixels)
}

fn is_worth_keeping(kind: u32, encoded: usize, len: usize) -> bool {
    const JPEG: u32 = 2;
    len >= MIN_PIXEL_BYTES && (kind == JPEG || encoded >= len / MAX_PNG_RATIO)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_decoder_identity_names_the_locked_versions() {
        let lock = include_str!("../../../Cargo.lock");
        let mut words = DECODER.split(' ').skip(1);
        let mut named = 0;
        while let (Some(name), Some(version)) = (words.next(), words.next()) {
            let package = format!("name = \"{name}\"\nversion = \"{version}\"\n");
            assert!(lock.contains(&package), "{name} is not {version}");
            named += 1;
        }
        assert_eq!(named, 3);
    }

    #[test]
    fn images_that_decode_as_fast_as_they_are_read_are_not_kept() {
        const FULL_HD: usize = 1920 * 1080 * 4;
        assert!(is_worth_keeping(2, 556_380, FULL_HD));
        assert!(is_worth_keeping(13, 4_095_738, 3440 * 1440 * 4));
        assert!(!is_worth_keeping(13, 147_956, FULL_HD), "a mask");
        assert!(!is_worth_keeping(2, 60_000, 256 * 256 * 4), "a small image");
    }
}
