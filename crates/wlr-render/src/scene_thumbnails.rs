//! Lazily uploaded covers shared by the scene's authored passes.
use wlr_content::{MediaThumbnailKind, SceneImage};

use crate::{Gpu, RenderError, SourceUploadCounter};

const MAX_SIDE: u32 = 256;
const MAX_BYTES: u64 = MAX_SIDE as u64 * MAX_SIDE as u64 * 4;

/// Borrowed straight-alpha RGBA8 cover. An ID identifies immutable pixels and extent.
#[derive(Clone, Copy, Debug)]
pub struct MediaThumbnail<'a> {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

impl MediaThumbnail<'_> {
    fn validate(self) -> Result<(), RenderError> {
        if !(1..=MAX_SIDE).contains(&self.width)
            || !(1..=MAX_SIDE).contains(&self.height)
            || self.rgba.len() != (self.width * self.height * 4) as usize
        {
            return Err(RenderError::Input(
                "media thumbnail requires a 1..=256 pixel RGBA8 extent and matching bytes".into(),
            ));
        }
        Ok(())
    }
}

pub(super) fn index(kind: MediaThumbnailKind) -> usize {
    match kind {
        MediaThumbnailKind::Current => 0,
        MediaThumbnailKind::Previous => 1,
    }
}

#[derive(Debug)]
struct Texture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    id: u64,
}

#[derive(Debug)]
struct Slot {
    used: bool,
    active: bool,
    cover: Option<Texture>,
}

impl Slot {
    fn id(&self) -> Option<u64> {
        self.cover
            .as_ref()
            .filter(|_| self.active)
            .map(|cover| cover.id)
    }

    /// Returns whether bindings must change. An inactive slot retains its last upload.
    fn set(
        &mut self,
        device: &wgpu::Device,
        queue: &crate::GpuQueue,
        uploads: &SourceUploadCounter,
        image: Option<MediaThumbnail<'_>>,
    ) -> bool {
        let was_active = std::mem::replace(&mut self.active, image.is_some());
        let Some(image) = image else {
            return was_active;
        };
        let size = wgpu::Extent3d {
            width: image.width,
            height: image.height,
            depth_or_array_layers: 1,
        };
        let resized = self
            .cover
            .as_ref()
            .is_none_or(|cover| cover.texture.size() != size);
        if resized {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("scene-media-thumbnail"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = texture.create_view(&Default::default());
            self.cover = Some(Texture {
                texture,
                view,
                id: image.id,
            });
        }
        if let Some(cover) = &mut self.cover
            && (resized || cover.id != image.id)
        {
            queue.write_texture(
                cover.texture.as_image_copy(),
                image.rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(image.width * 4),
                    rows_per_image: Some(image.height),
                },
                size,
            );
            cover.id = image.id;
            uploads.record();
        }
        resized || !was_active
    }
}

#[derive(Debug)]
pub(super) struct Thumbnails {
    pub(super) device: wgpu::Device,
    pub(super) queue: crate::GpuQueue,
    slots: [Slot; 2],
    pub(super) uploads: SourceUploadCounter,
}

impl Thumbnails {
    pub(super) fn new(gpu: &Gpu, images: &[SceneImage]) -> Option<Self> {
        let mut used = [false; 2];
        for pass in images.iter().flat_map(crate::image_authored_passes) {
            for &kind in pass.media_thumbnails.values() {
                used[index(kind)] = true;
            }
        }
        used.contains(&true).then(|| Self {
            device: gpu.device.clone(),
            queue: gpu.queue.clone(),
            slots: used.map(|used| Slot {
                used,
                active: false,
                cover: None,
            }),
            uploads: SourceUploadCounter::default(),
        })
    }

    pub(super) fn reserved_bytes(&self) -> u64 {
        // Reserve the replacement's peak as the old view stays bound until rebinding.
        self.slots.iter().filter(|slot| slot.used).count() as u64 * 2 * MAX_BYTES
    }

    pub(super) fn update(
        &mut self,
        images: [Option<MediaThumbnail<'_>>; 2],
    ) -> Result<([bool; 2], [bool; 2]), RenderError> {
        let changed = std::array::from_fn(|i| {
            self.slots[i].used && self.slots[i].id() != images[i].map(|image| image.id)
        });
        for (changed, image) in changed.into_iter().zip(images) {
            if changed && let Some(image) = image {
                image.validate()?;
            }
        }
        let rebind = std::array::from_fn(|i| {
            changed[i] && self.slots[i].set(&self.device, &self.queue, &self.uploads, images[i])
        });
        Ok((changed, rebind))
    }

    pub(super) fn view(&self, kind: MediaThumbnailKind) -> Option<&wgpu::TextureView> {
        let slot = &self.slots[index(kind)];
        slot.cover
            .as_ref()
            .filter(|_| slot.active)
            .map(|cover| &cover.view)
    }
}
