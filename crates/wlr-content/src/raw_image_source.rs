//! Shared immutable imported pixels with explicit per-binding sampler policy.
use crate::{DecodedAnimation, DecodedImage, RawImage, TextureSampling};
use std::{sync::Arc, time::Duration};

/// Owned imported frames shared by a Scene and independently prepared outputs.
///
/// Cloning shares immutable pixel storage, never pixels or mutable playback state.
/// Each renderer owns its frame index and GPU texture. Sampling is explicit per
/// binding; this wrapper invents no TEX flags, defaults or upstream raw policy.
/// Construction wraps ownership only: consumers validate public image dimensions,
/// every frame's exact RGBA length and retained count before GPU allocation.
#[derive(Debug)]
pub struct RawImageSource {
    image: Arc<RawImage>,
    sampling: TextureSampling,
}
impl RawImageSource {
    /// Consumes decoded pixels and requires the caller's explicit binding policy.
    pub fn new(image: RawImage, sampling: TextureSampling) -> Self {
        Self {
            image: Arc::new(image),
            sampling,
        }
    }
    /// Returns a new binding to the same immutable pixels with an explicit policy.
    pub fn with_sampling(&self, sampling: TextureSampling) -> Self {
        Self {
            image: Arc::clone(&self.image),
            sampling,
        }
    }
    /// Returns this binding's sampler policy without inferred TEX flags.
    pub fn sampling(&self) -> TextureSampling {
        self.sampling
    }
    /// Returns the actual one-mip canvas extent, also its logical extent.
    pub fn extent(&self) -> [u32; 2] {
        self.image.extent()
    }
    /// Returns all retained frame bytes, not only the currently selected frame.
    pub fn decoded_bytes(&self) -> usize {
        self.image.decoded_bytes()
    }
    /// Returns the retained surface count for independent consumer validation.
    pub fn frame_count(&self) -> usize {
        self.image.frame_count()
    }
    /// Selects an index from a pause-aware active clock without mutating playback.
    pub fn frame_index(&self, time: Duration) -> usize {
        self.image.frame_index(time)
    }
    /// Borrows the selected full canvas without copying or advancing a decoder.
    pub fn frame_at(&self, time: Duration) -> &DecodedImage {
        self.image.frame_at(time)
    }
    /// Borrows every retained surface for validation before resource allocation.
    pub fn frames(&self) -> impl Iterator<Item = &DecodedImage> {
        let (single, animation) = match self.image.as_ref() {
            RawImage::Static(image) => (Some(image), None),
            RawImage::Animated(animation) => (None, Some(animation)),
        };
        single
            .into_iter()
            .chain(animation.into_iter().flat_map(DecodedAnimation::frames))
    }
}
impl Clone for RawImageSource {
    /// Retains immutable pixels for another output; no pixel allocation or clone.
    fn clone(&self) -> Self {
        self.with_sampling(self.sampling)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TextureAddress, TextureFilter};
    fn policy(address: TextureAddress, filter: TextureFilter) -> TextureSampling {
        TextureSampling {
            address,
            mag: filter,
            min: filter,
            mip: filter,
        }
    }
    #[test]
    fn cloned_outputs_and_distinct_samplers_share_pixels_without_mutable_playback() {
        let repeat = policy(TextureAddress::Repeat, TextureFilter::Nearest);
        let clamp = policy(TextureAddress::ClampToEdge, TextureFilter::Linear);
        let source = RawImageSource::new(
            RawImage::Static(DecodedImage {
                width: 2,
                height: 1,
                rgba: vec![1, 2, 3, 4, 5, 6, 7, 8],
            }),
            repeat,
        );
        let second = source.clone();
        let alternate = source.with_sampling(clamp);
        assert!(std::ptr::eq(
            source.frame_at(Duration::ZERO),
            second.frame_at(Duration::from_secs(9))
        ));
        assert!(std::ptr::eq(
            source.frame_at(Duration::ZERO),
            alternate.frame_at(Duration::ZERO)
        ));
        assert_eq!(source.sampling(), repeat);
        assert_eq!(alternate.sampling(), clamp);
        drop(source);
        assert_eq!(
            second.frame_at(Duration::ZERO).rgba,
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(alternate.extent(), [2, 1]);
        assert_eq!(alternate.decoded_bytes(), 8);
        assert_eq!(alternate.frame_count(), 1);
        assert_eq!(alternate.frames().count(), 1);
        assert_eq!(alternate.frame_index(Duration::MAX), 0);
    }
    #[test]
    fn animated_bindings_retain_all_frames_and_read_active_time_independently() {
        let mut encoded = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut encoded);
            let frames = [[255, 0, 0, 255], [0, 0, 255, 255]].map(|pixel| {
                image::Frame::new(image::RgbaImage::from_pixel(1, 1, image::Rgba(pixel)))
            });
            encoder.encode_frames(frames).unwrap();
        }
        let raw = crate::decode_raw_image(
            &encoded,
            "synthetic.gif",
            crate::Limits::default(),
            &mut || Ok(()),
        )
        .unwrap();
        let source =
            RawImageSource::new(raw, policy(TextureAddress::Repeat, TextureFilter::Linear));
        let other = source.clone();
        assert_eq!(source.frame_count(), 2);
        assert_eq!(source.decoded_bytes(), 8);
        assert_eq!(
            source.frames().map(|frame| frame.rgba.len()).sum::<usize>(),
            8
        );
        assert_eq!(source.frame_at(Duration::ZERO).rgba, [255, 0, 0, 255]);
        assert_eq!(
            other.frame_at(Duration::from_millis(10)).rgba,
            [0, 0, 255, 255]
        );
        assert_eq!(
            source.frame_at(Duration::ZERO).rgba,
            [255, 0, 0, 255],
            "sampling another output never advances this source"
        );
        assert!(std::ptr::eq(
            source.frames().nth(1).unwrap(),
            other.frames().nth(1).unwrap()
        ));
    }
}
