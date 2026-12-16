//! Scene video textures: the distinct MP4 streams stored in video TEX assets
//! and the per-use bindings that sample them.

use std::sync::Arc;

use crate::{OwnedMediaRange, TextureSampling};

/// Most distinct video textures one scene registers (decision `text/video-in-tex-out-of-process`).
pub const MAX_SCENE_VIDEO_TEXTURES: usize = 4;
/// Most encoded MP4 bytes across the distinct video textures of one scene.
pub const SCENE_VIDEO_BYTES: u64 = 256 << 20;

/// Scene-local identity of a video texture; the loader numbers distinct
/// videos from zero in registration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VideoTextureId(pub u32);

impl std::fmt::Display for VideoTextureId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// One distinct MP4 stream stored in a video TEX. The scene owns no decoded
/// frames: the host decodes the range and feeds frames of `extent` to the renderer.
#[derive(Debug)]
pub struct SceneVideoTexture {
    /// Scene-local identity shared by every binding of this TEX.
    pub id: VideoTextureId,
    /// Relative TEX asset path, retained for diagnostics.
    pub name: String,
    /// Owned bounded range of the MP4 stream inside the TEX.
    pub source: OwnedMediaRange,
    /// Logical (original image) extent: the frame and canvas size.
    pub extent: [u32; 2],
    /// Allocated TEX extent recorded beside the stream.
    pub storage: [u32; 2],
}

/// One use of a scene video: a shared stream with this binding's sampler policy.
#[derive(Debug, Clone)]
pub struct VideoTextureBinding {
    /// The registered stream, shared by every binding of the same TEX.
    pub texture: Arc<SceneVideoTexture>,
    /// Sampler policy from the TEX flags.
    pub sampling: TextureSampling,
}

impl VideoTextureBinding {
    /// Identity of the bound stream.
    pub fn id(&self) -> VideoTextureId {
        self.texture.id
    }

    /// Frame and canvas extent of the bound stream.
    pub fn extent(&self) -> [u32; 2] {
        self.texture.extent
    }
}
