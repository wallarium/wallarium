//! Once-per-renderer atlas metadata snapshot and once-per-page GPU ownership.
use crate::{Gpu, ImageTarget, RenderError};
use bytemuck::{Pod, Zeroable};
use std::time::Duration;
use wlr_content::{ParticleAtlasFormat, PreparedAtlas};

/// Where a frame lies on its page, as the shader reads it.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub(super) struct FrameUv {
    pub origin: [f32; 2],
    pub basis_x: [f32; 2],
    pub basis_y: [f32; 2],
}
impl FrameUv {
    /// A sprite without an atlas is its own only frame.
    pub(super) const WHOLE: Self = Self {
        origin: [0.; 2],
        basis_x: [1., 0.],
        basis_y: [0., 1.],
    };
}
/// The selected frame and its successor by their numbers in the atlas.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct FrameSample {
    pub current: u16,
    pub next: u16,
    /// Zero when the successor cannot be sampled from the current page.
    pub blend: f32,
}
impl FrameSample {
    pub(super) const fn single(current: u16) -> Self {
        Self {
            current,
            next: current,
            blend: 0.,
        }
    }
}
#[derive(Debug)]
pub(super) struct Playback {
    frames: Vec<FrameUv>,
    /// Page of every frame.
    pages: Vec<u32>,
}
impl Playback {
    fn new(source: &PreparedAtlas) -> Result<Self, RenderError> {
        validate(source)?;
        let metadata = source.metadata();
        let frames = metadata.frames().iter().map(|frame| {
            let page = frame.page_index() as usize;
            let extent = source.pages()[page].info.storage.map(|n| n as f32);
            let uv = FrameUv {
                origin: std::array::from_fn(|i| frame.origin()[i] / extent[i]),
                basis_x: std::array::from_fn(|i| frame.basis_x()[i] / extent[i]),
                basis_y: std::array::from_fn(|i| frame.basis_y()[i] / extent[i]),
            };
            (page as u32, uv)
        });
        Self::from_frames(frames, metadata.cycle_duration())
    }

    fn from_frames(
        regions: impl ExactSizeIterator<Item = (u32, FrameUv)>,
        authored_cycle: Duration,
    ) -> Result<Self, RenderError> {
        if authored_cycle.is_zero() || authored_cycle > Duration::from_secs(86_400) {
            return Err(RenderError::Input(
                "invalid bounded particle atlas duration".into(),
            ));
        }
        // SceneRenderer::new borrows Scene and owns the resulting GPU lifetime.
        // One bounded value snapshot per atlas is intentional; no page pixels or
        // per-system metadata are cloned and no shared mutability is introduced.
        let (mut frames, mut pages) = (Vec::new(), Vec::new());
        frames
            .try_reserve_exact(regions.len())
            .and_then(|()| pages.try_reserve_exact(regions.len()))
            .map_err(|_| RenderError::Input("atlas playback metadata allocation".into()))?;
        for (page, uv) in regions {
            frames.push(uv);
            pages.push(page);
        }
        Ok(Self { frames, pages })
    }
    #[cfg(test)]
    pub(super) fn for_test(count: usize) -> Self {
        Self {
            pages: vec![0; count],
            frames: (0..count)
                .map(|index| FrameUv {
                    origin: [index as f32 / count as f32, 0.],
                    basis_x: [1. / count as f32, 0.],
                    basis_y: [0., 1.],
                })
                .collect(),
        }
    }
    /// Runs of neighbours that show frames of one page: its number and the end of
    /// the run.
    pub(super) fn runs(&self, frames: impl Iterator<Item = u16>) -> Vec<(u32, u32)> {
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for (at, frame) in (1..).zip(frames) {
            let page = self.pages[usize::from(frame)];
            match runs.last_mut() {
                Some((last, end)) if *last == page => *end = at,
                _ => runs.push((page, at)),
            }
        }
        runs
    }
    /// `randomframe`: one fixed frame per particle from a unit draw in `[0, 1)`.
    pub(super) fn frame_random(&self, unit: f32) -> FrameSample {
        let index = (unit * self.frames.len() as f32) as usize;
        FrameSample::single(index.min(self.frames.len() - 1) as u16)
    }
    pub(super) fn frame_sequence(
        &self,
        age: Duration,
        lifetime: f32,
        multiplier: f32,
        frame_blend: bool,
    ) -> FrameSample {
        if multiplier == 0. {
            return FrameSample::single(0);
        }
        // Work in f64 nanoseconds so live ages retain their full Duration
        // precision and even a subnormal f32 lifetime stays positive.
        // Reduce before division to preserve the wrap at exact cycle boundaries.
        let lifetime_ns = f64::from(lifetime) * 1_000_000_000.;
        let scaled_age = age.as_nanos() as f64 * f64::from(multiplier);
        let phase = (scaled_age % lifetime_ns) / lifetime_ns;
        let position = phase * self.frames.len() as f64;
        let last = self.frames.len() - 1;
        let index = (position as usize).min(last);
        let next = (index + 1).min(last);
        // A draw binds one page, so it cannot sample a next frame on another.
        let blend = if frame_blend && self.pages[index] == self.pages[next] {
            position.fract() as f32
        } else {
            0.
        };
        FrameSample {
            current: index as u16,
            next: next as u16,
            blend,
        }
    }
}
#[derive(Debug)]
pub(super) struct Page {
    pub target: ImageTarget,
    pub sampler: wgpu::Sampler,
}
#[derive(Debug)]
pub(super) struct Draw {
    pub playback: Playback,
    /// The frames for the vertex shader.
    pub frames: wgpu::Buffer,
    pub pages: Vec<Page>,
}
impl Draw {
    pub(super) fn new(gpu: &Gpu, source: &PreparedAtlas) -> Result<Self, RenderError> {
        let playback = Playback::new(source)?;
        let mut pages = Vec::new();
        pages
            .try_reserve_exact(source.pages().len())
            .map_err(|_| RenderError::Input("atlas GPU page owner allocation".into()))?;
        for page in source.pages() {
            pages.push(Page {
                target: crate::authored::upload_material(gpu, page)?,
                sampler: crate::authored::new_sampler(gpu, page.info.sampling)?,
            });
        }
        Ok(Self {
            frames: frames_buffer(gpu, &playback.frames)?,
            playback,
            pages,
        })
    }
    pub(super) fn source_upload_count(&self) -> Option<u64> {
        self.pages.iter().try_fold(0u64, |n, page| {
            n.checked_add(page.target.source_uploads.snapshot()?)
        })
    }
}
pub(super) fn frames_buffer(gpu: &Gpu, frames: &[FrameUv]) -> Result<wgpu::Buffer, RenderError> {
    crate::preparation::buffer_init(
        &gpu.device,
        &wgpu::util::BufferInitDescriptor {
            label: Some("particle-frames"),
            contents: bytemuck::cast_slice(frames),
            usage: wgpu::BufferUsages::STORAGE,
        },
    )
}
pub(super) fn format_code(format: ParticleAtlasFormat) -> u32 {
    match format {
        ParticleAtlasFormat::R8 => 1,
        ParticleAtlasFormat::Rg88 => 2,
        ParticleAtlasFormat::Rgba8888 => 0,
    }
}
pub(super) fn validate(source: &PreparedAtlas) -> Result<u64, RenderError> {
    let metadata = source.metadata();
    if source.pages().is_empty()
        || source.pages().len() > 4096
        || metadata.frame_count() == 0
        || metadata.frame_count() > 4096
        || metadata.logical_extent().contains(&0)
    {
        return Err(RenderError::Input(
            "invalid bounded particle atlas metadata".into(),
        ));
    }
    let mut bytes = 0u64;
    for page in source.pages() {
        let amount = crate::authored::rgba_material_bytes(page)?;
        bytes = bytes
            .checked_add(amount)
            .ok_or_else(|| RenderError::Input("atlas page reservation overflow".into()))?;
    }
    for frame in metadata.frames() {
        let page = source
            .pages()
            .get(frame.page_index() as usize)
            .ok_or_else(|| RenderError::Input("atlas frame references absent page".into()))?;
        // The leaf validated orthogonal geometry. Recheck finiteness and that all
        // four corners lie within one page of the page (the sampler's address
        // mode covers authored overshoot) at this prepared-resource boundary.
        for x in [0., 1.] {
            for y in [0., 1.] {
                for (axis, &storage) in page.info.storage.iter().enumerate() {
                    let point = frame.origin()[axis]
                        + x * frame.basis_x()[axis]
                        + y * frame.basis_y()[axis];
                    let storage = storage as f32;
                    if !point.is_finite() || point < -storage || point > 2. * storage {
                        return Err(RenderError::Input(
                            "atlas UV corner outside uploaded page".into(),
                        ));
                    }
                }
            }
        }
    }
    // Prepared metadata ownership is included conservatively in the whole-scene
    //512MiB reservation; this is not a claim of exact driver/allocator RSS.
    let metadata_bytes = metadata
        .frame_count()
        // Kept here and in the buffer of the shader.
        .checked_mul(2 * std::mem::size_of::<FrameUv>() + std::mem::size_of::<u32>())
        .and_then(|n| n.checked_add(std::mem::size_of::<Playback>()))
        .ok_or_else(|| RenderError::Input("atlas metadata reservation overflow".into()))?;
    bytes
        .checked_add(metadata_bytes as u64)
        .ok_or_else(|| RenderError::Input("atlas total reservation overflow".into()))
}

#[cfg(test)]
#[path = "particle_atlas_tests.rs"]
mod tests;
