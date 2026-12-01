//! Explicit mirror rendering with exact GPU copies and independent output acknowledgements.
//!
//! This module shares an already selected scene state, not independent sessions.
//! The host must opt into mirroring one renderer, clock, camera, properties and
//! input state. Equal project paths do not establish that contract. Scripts and
//! Web sessions without an explicit mirror policy remain separate. Every output
//! must use the same device, physical extent and exact format; other geometry
//! needs a separate render. The host still owns acquisition, pacing and present.
//! Different output refresh rates do not prevent sharing: each output requests
//! the latest publication when its own callback and presentation cap permit it.

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use crate::{Gpu, ImageTarget, RenderError, SceneRenderer};

mod output_demand;
pub use output_demand::{OutputDemand, Presentation};
#[cfg(test)]
mod tests;

// A recreated producer must not collide with a retired producer's revision one.
static NEXT_PRODUCER: AtomicU64 = AtomicU64::new(1);

/// Identifies one successful render within a unique producer lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Publication {
    producer: u64,
    revision: u64,
}

impl Publication {
    /// Returns producer lifetime and render revision for actual-work diagnostics.
    /// This changes per render; it is neither configuration identity nor present proof.
    pub fn render_sample(self) -> [u64; 2] {
        [self.producer, self.revision]
    }
    pub(crate) fn frame(producer: u64, revision: u64) -> Self {
        Self { producer, revision }
    }
}

/// Target-lifetime work counts, excluding GPU completion, compositor present and scanout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Statistics {
    /// Successful calls into the scene renderer, independent of output count.
    pub renders: u64,
    /// Successful queue submissions containing output texture copies.
    pub copy_submissions: u64,
    /// Destination texture copies across those submissions.
    pub copied_outputs: u64,
}

/// Retains one exact output image; no per-output scene or effect resources are created.
#[derive(Debug)]
pub struct SharedSceneTarget<'gpu> {
    gpu: &'gpu Gpu,
    renderer: &'gpu mut SceneRenderer,
    pub(super) image: ImageTarget,
    producer: u64,
    publication: Option<Publication>,
    statistics: Statistics,
}

impl<'gpu> SharedSceneTarget<'gpu> {
    /// Allocates a bounded output for explicit mirroring of the supplied renderer.
    ///
    /// The renderer and all eventual destination textures must belong to `gpu`.
    /// This is a device-local primitive; it cannot copy across adapters or processes.
    ///
    /// # Errors
    /// Rejects unsupported output formats, excessive extents/storage and exhausted IDs.
    pub fn new(
        gpu: &'gpu Gpu,
        renderer: &'gpu mut SceneRenderer,
        size: [u32; 2],
    ) -> Result<Self, RenderError> {
        if !matches!(
            renderer.output_format,
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm
        ) {
            return Err(invalid(
                "shared scene fan-out requires encoded RGBA/BGRA8 UNORM output",
            ));
        }
        Self::allocate(gpu, renderer, size)
    }

    fn allocate(
        gpu: &'gpu Gpu,
        renderer: &'gpu mut SceneRenderer,
        size: [u32; 2],
    ) -> Result<Self, RenderError> {
        let output_bytes = (u64::from(size[0]) * u64::from(size[1]))
            .checked_mul(4)
            .ok_or_else(|| invalid("shared output storage size overflow"))?;
        if renderer.prepared_bytes.saturating_add(output_bytes) > crate::SCENE_GPU_PROFILE_BYTES {
            return Err(invalid(&format!(
                "scene plus shared output exceeds {} MiB GPU profile",
                crate::SCENE_GPU_PROFILE_MIB
            )));
        }
        let producer = producer_identity()?;
        let image = crate::preparation::checked(gpu, "shared scene target", || {
            ImageTarget::new_scene(gpu, size[0], size[1], renderer.output_format)
        })?;
        Ok(Self {
            gpu,
            renderer,
            image,
            producer,
            publication: None,
            statistics: Statistics::default(),
        })
    }

    /// Renders once and borrows the retained image until its frame lease is released.
    ///
    /// The mutable target borrow prevents rendering over a leased publication.
    /// No clock tick, script callback or state update occurs during fan-out copies.
    ///
    /// # Errors
    /// Reports format mismatch, counter exhaustion and the scene renderer's errors.
    /// A failed render retires the previous publication because its pixels may be partial.
    pub fn render(
        &mut self,
        time: Duration,
        epoch_millis: u64,
    ) -> Result<SharedSceneFrame<'_, 'gpu>, RenderError> {
        if self.renderer.output_format != self.image.texture.format() {
            return Err(invalid("shared scene renderer format differs from target"));
        }
        let output_bytes =
            u64::from(self.image.texture.width()) * u64::from(self.image.texture.height()) * 4;
        if self.renderer.prepared_bytes.saturating_add(output_bytes)
            > crate::SCENE_GPU_PROFILE_BYTES
        {
            return Err(invalid(&format!(
                "scene plus shared output exceeds {} MiB GPU profile",
                crate::SCENE_GPU_PROFILE_MIB
            )));
        }
        let revision = self
            .statistics
            .renders
            .checked_add(1)
            .ok_or_else(|| invalid("shared scene render counter overflow"))?;
        self.publication = None;
        self.renderer
            .render(self.gpu, &self.image.texture, time, epoch_millis)?;
        self.statistics.renders = revision;
        self.publication = Some(Publication {
            producer: self.producer,
            revision,
        });
        Ok(SharedSceneFrame { target: self })
    }

    /// Borrows the latest successful publication for a later output callback.
    pub fn retained(&mut self) -> Option<SharedSceneFrame<'_, 'gpu>> {
        self.publication.map(|_| SharedSceneFrame { target: self })
    }

    /// Retires the image and starts a new producer generation before state changes.
    ///
    /// Every successful subsequent render needs a fresh output acknowledgement.
    /// The next render checks format and storage again, even if the renderer was replaced.
    ///
    /// # Errors
    /// Rejects exhaustion of the process-local producer identity space.
    pub fn renderer_mut(&mut self) -> Result<&mut SceneRenderer, RenderError> {
        let producer = producer_identity()?;
        self.publication = None;
        self.producer = producer;
        Ok(self.renderer)
    }

    /// Returns render and copy counts across every producer generation of this target.
    pub fn statistics(&self) -> Statistics {
        self.statistics
    }
}

/// A linear lease preventing overwriting the image while consumers schedule copies.
#[derive(Debug)]
pub struct SharedSceneFrame<'target, 'gpu> {
    pub(super) target: &'target mut SharedSceneTarget<'gpu>,
}

impl SharedSceneFrame<'_, '_> {
    /// Returns the identity shared by every copy of this exact rendered image.
    pub fn publication(&self) -> Publication {
        self.target
            .publication
            .expect("frame lease requires a successful publication")
    }

    /// Copies the retained image exactly to all supplied outputs in one submission.
    ///
    /// Destinations must be live textures from the producer's device. All texture
    /// metadata is checked before any copies are encoded. Copies do not acknowledge
    /// output presentation; consume its [`Presentation`] only after queue.present.
    /// Empty output sets perform no queue submission. No scaling, filtering, CPU
    /// readback, color conversion or new scene rendering happens here.
    ///
    /// # Errors
    /// Rejects incompatible formats, extents, usages, dimensions, samples or mips,
    /// and counter exhaustion. Device ownership is validated by wgpu.
    pub fn copy_to(&mut self, outputs: &[&wgpu::Texture]) -> Result<(), RenderError> {
        let source = &self.target.image.texture;
        for output in outputs {
            validate_destination(source, output)?;
        }
        if outputs.is_empty() {
            return Ok(());
        }
        let submissions = self
            .target
            .statistics
            .copy_submissions
            .checked_add(1)
            .ok_or_else(|| invalid("shared scene copy submission counter overflow"))?;
        let copied = self
            .target
            .statistics
            .copied_outputs
            .checked_add(outputs.len() as u64)
            .ok_or_else(|| invalid("shared scene output copy counter overflow"))?;
        let mut encoder =
            self.target
                .gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("shared-scene-fanout"),
                });
        for output in outputs {
            encoder.copy_texture_to_texture(
                source.as_image_copy(),
                output.as_image_copy(),
                source.size(),
            );
        }
        self.target.gpu.queue.submit([encoder.finish()]);
        self.target.statistics.copy_submissions = submissions;
        self.target.statistics.copied_outputs = copied;
        Ok(())
    }
}

fn invalid(reason: &str) -> RenderError {
    RenderError::Input(reason.into())
}

pub(crate) fn producer_identity() -> Result<u64, RenderError> {
    NEXT_PRODUCER
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| invalid("shared scene producer identity overflow"))
}

fn validate_destination(source: &wgpu::Texture, output: &wgpu::Texture) -> Result<(), RenderError> {
    if output.format() != source.format()
        || output.size() != source.size()
        || output.dimension() != wgpu::TextureDimension::D2
        || output.sample_count() != 1
        || output.mip_level_count() != 1
        || !output.usage().contains(wgpu::TextureUsages::COPY_DST)
        || output == source
    {
        return Err(invalid(
            "shared scene output requires distinct same-extent/format single-sample D2 COPY_DST texture",
        ));
    }
    Ok(())
}
