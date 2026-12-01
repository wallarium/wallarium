//! Fixed LDR global postprocess, after completed scene composition and before
//! output placement. All allocations are prepared once and reserved by the caller.

use bytemuck::{Pod, Zeroable};
use wlr_content::BloomSettings;

use super::{Gpu, RenderError, gpu_timing::Timing, preparation::buffer_init};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const MAX_TEXELS: u64 = 32_000_000;
const TIMING_LABELS: [&str; 5] = [
    "bloom_extract",
    "bloom_blur_x",
    "bloom_blur_y",
    "bloom_combine",
    "bloom_present",
];

fn invalid(reason: &str) -> RenderError {
    RenderError::Input(format!("global bloom: {reason}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Extents {
    scene: [u32; 2],
    quarter: [u32; 2],
    eighth: [u32; 2],
}

fn extents(scene: [u32; 2], settings: BloomSettings) -> Result<Extents, RenderError> {
    if scene.contains(&0)
        || scene.iter().any(|&side| side > 8192)
        || u64::from(scene[0]) * u64::from(scene[1]) > MAX_TEXELS
    {
        return Err(invalid("scene extent exceeds finite renderer profile"));
    }
    if !settings.strength.is_finite()
        || !(0.0..=64.0).contains(&settings.strength)
        || !settings.threshold.is_finite()
        || !(0.0..=1.0).contains(&settings.threshold)
    {
        return Err(invalid(
            "strength must be finite0..64 and threshold finite0..1",
        ));
    }
    Ok(Extents {
        scene,
        // Preserve upstream integer floor for ordinary dimensions; admit tiny
        // scenes with a real one-texel target instead of an invalid zero FBO.
        quarter: scene.map(|side| (side / 4).max(1)),
        eighth: scene.map(|side| (side / 8).max(1)),
    })
}

#[derive(Debug)]
struct Target {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
}

impl Target {
    fn new(gpu: &Gpu, extent: [u32; 2], label: &'static str) -> Self {
        let _trace = wlr_content::load_trace::span(wlr_content::load_trace::Phase::GpuTexture);
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: extent[0],
                height: extent[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        Self {
            _texture: texture,
            view,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Params {
    value: [f32; 4],
}

/// Owns the fixed bloom intermediates and a composition target when needed.
#[derive(Debug)]
pub(super) struct Bloom {
    composition: Option<Target>,
    // The stage readback tests inspect either source through the same handle.
    #[cfg(all(test, target_os = "linux"))]
    scene: Target,
    quarter: Target,
    eighth: Target,
    blurred: Target,
    combined: Target,
    pipelines: [wgpu::RenderPipeline; 5],
    groups: [wgpu::BindGroup; 5],
    _params: wgpu::Buffer,
    cover: wgpu::Buffer,
    _sampler: wgpu::Sampler,
}

impl Bloom {
    /// Known owned texel and uniform bytes, added to the whole prepared scene
    /// budget BEFORE allocating any GPU object. This is not a driver VRAM quota.
    pub(super) fn reservation(
        scene: [u32; 2],
        settings: BloomSettings,
        has_snapshot: bool,
    ) -> Result<u64, RenderError> {
        let size = extents(scene, settings)?;
        let texels = |extent: [u32; 2]| u64::from(extent[0]) * u64::from(extent[1]);
        texels(size.scene)
            .checked_mul(if has_snapshot { 1 } else { 2 })
            .and_then(|n| n.checked_add(texels(size.quarter)))
            .and_then(|n| n.checked_add(texels(size.eighth) * 2))
            .and_then(|n| n.checked_mul(4))
            .and_then(|n| n.checked_add(32))
            .ok_or_else(|| invalid("resource reservation overflow"))
    }

    pub(super) fn new(
        gpu: &Gpu,
        scene: [u32; 2],
        settings: BloomSettings,
        output_format: wgpu::TextureFormat,
        snapshot: Option<&wgpu::TextureView>,
    ) -> Result<Self, RenderError> {
        Self::reservation(scene, settings, snapshot.is_some())?;
        let sizes = extents(scene, settings)?;
        crate::preparation::checked(gpu, "global bloom", || {
            Self::prepare(gpu, sizes, settings, output_format, snapshot)
        })
    }

    fn prepare(
        gpu: &Gpu,
        sizes: Extents,
        settings: BloomSettings,
        output_format: wgpu::TextureFormat,
        snapshot: Option<&wgpu::TextureView>,
    ) -> Result<Self, RenderError> {
        let composition = snapshot
            .is_none()
            .then(|| Target::new(gpu, sizes.scene, "bloom-completed-scene"));
        let scene = snapshot
            .or(composition.as_ref().map(|target| &target.view))
            .expect("bloom has either a scene snapshot or its own composition target");
        let quarter = Target::new(gpu, sizes.quarter, "bloom-extract-quarter");
        let eighth = Target::new(gpu, sizes.eighth, "bloom-blur-x-eighth");
        let blurred = Target::new(gpu, sizes.eighth, "bloom-blur-y-eighth");
        let combined = Target::new(gpu, sizes.scene, "bloom-combined-scene");
        let params = buffer_init(
            &gpu.device,
            &wgpu::util::BufferInitDescriptor {
                label: Some("bloom-fixed-params"),
                contents: bytemuck::bytes_of(&Params {
                    value: [
                        1.0 / sizes.scene[0] as f32,
                        1.0 / sizes.scene[1] as f32,
                        settings.strength,
                        settings.threshold,
                    ],
                }),
                usage: wgpu::BufferUsages::UNIFORM,
            },
        )?;
        let cover = buffer_init(
            &gpu.device,
            &wgpu::util::BufferInitDescriptor {
                label: Some("bloom-output-cover"),
                contents: bytemuck::bytes_of(&Params {
                    value: [1.0, 1.0, 0.0, 0.0],
                }),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            },
        )?;
        let sampler = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("bloom-linear-clamp-one-mip"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            lod_min_clamp: 0.0,
            lod_max_clamp: 0.0,
            ..Default::default()
        });
        let layout = gpu
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("bloom-fixed-layout"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: wgpu::BufferSize::new(16),
                        },
                        count: None,
                    },
                    image_entry(1),
                    image_entry(2),
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });
        let pipeline_layout = gpu
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("bloom-pipeline-layout"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
        let shader = gpu.create_scene_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("native-global-bloom"),
            source: wgpu::ShaderSource::Wgsl(include_str!("bloom.wgsl").into()),
        });
        let pipelines = ["extract", "blur_x", "blur_y", "combine", "present"].map(|entry| {
            let format = if entry == "present" {
                output_format
            } else {
                FORMAT
            };
            gpu.create_scene_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vertex"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        });
        let bind =
            |uniform: &wgpu::Buffer, source: &wgpu::TextureView, other: &wgpu::TextureView| {
                gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("bloom-fixed-inputs"),
                    layout: &layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: uniform.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(source),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::TextureView(other),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: wgpu::BindingResource::Sampler(&sampler),
                        },
                    ],
                })
            };
        let groups = [
            bind(&params, scene, scene),
            bind(&params, &quarter.view, &quarter.view),
            bind(&params, &eighth.view, &eighth.view),
            bind(&params, scene, &blurred.view),
            bind(&cover, &combined.view, &combined.view),
        ];
        Ok(Self {
            #[cfg(all(test, target_os = "linux"))]
            scene: Target {
                _texture: scene.texture().clone(),
                view: scene.clone(),
            },
            composition,
            quarter,
            eighth,
            blurred,
            combined,
            pipelines,
            groups,
            _params: params,
            cover,
            _sampler: sampler,
        })
    }

    pub(super) fn composition_view(&self) -> Option<&wgpu::TextureView> {
        self.composition.as_ref().map(|target| &target.view)
    }

    pub(super) fn timing_targets(&self) -> impl Iterator<Item = (&'static str, &wgpu::Texture)> {
        self.composition_view()
            .map(|view| ("bloom_scene", view.texture()))
            .into_iter()
            .chain([
                (TIMING_LABELS[0], self.quarter.view.texture()),
                (TIMING_LABELS[1], self.eighth.view.texture()),
                (TIMING_LABELS[2], self.blurred.view.texture()),
                (TIMING_LABELS[3], self.combined.view.texture()),
            ])
    }

    /// Processes the existing authored-size composition, retaining the quantized combine.
    pub(super) fn process<const TIMED: bool>(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        mut timing: Option<&mut Timing>,
    ) {
        for (index, target) in [
            &self.quarter.view,
            &self.eighth.view,
            &self.blurred.view,
            &self.combined.view,
        ]
        .into_iter()
        .enumerate()
        {
            self.pass::<TIMED>(encoder, target, index, timing.as_deref_mut());
        }
    }

    /// Applies exactly one placement after the existing scene-sized quantized
    /// combine; contain margins are black.
    pub(super) fn present<const TIMED: bool>(
        &self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        external: &wgpu::TextureView,
        placement: crate::placement::Transform,
        timing: Option<&mut Timing>,
    ) -> Result<(), RenderError> {
        let shift = placement.uv_shift();
        if placement
            .scale
            .iter()
            .any(|value| !value.is_finite() || *value <= 0.0)
            || shift.iter().any(|value| !value.is_finite())
        {
            return Err(invalid("output placement must be finite and positive"));
        }
        gpu.queue.write_buffer(
            &self.cover,
            0,
            bytemuck::bytes_of(&Params {
                value: [placement.scale[0], placement.scale[1], shift[0], shift[1]],
            }),
        );
        self.pass::<TIMED>(encoder, external, 4, timing);
        Ok(())
    }

    fn pass<const TIMED: bool>(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        index: usize,
        timing: Option<&mut Timing>,
    ) {
        let timestamp_writes = if TIMED {
            timing.and_then(|timing| timing.pass(TIMING_LABELS[index]))
        } else {
            None
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("global-bloom-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.pipelines[index]);
        pass.set_bind_group(0, &self.groups[index], &[]);
        pass.draw(0..6, 0..1);
    }
}

fn image_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

#[cfg(test)]
fn finish_scopes<T>(
    prepared: Result<T, RenderError>,
    error: Option<String>,
) -> Result<T, RenderError> {
    crate::preparation::finish(prepared, error.map(RenderError::Initialization))
}

/// Blur kernel of `bloom.wgsl` in f64, for the test references: a discrete
/// Gaussian with sigma = 7/3 texels sampled at offsets -6..=6, normalized to sum 1
/// and rounded to six decimals (sum 0.999998, deliberately not renormalized).
#[cfg(test)]
pub(crate) fn blur_taps() -> [f64; 13] {
    const SIGMA: f64 = 7.0 / 3.0;
    let raw: [f64; 13] = std::array::from_fn(|tap| {
        let offset = tap as f64 - 6.0;
        (-offset * offset / (2.0 * SIGMA * SIGMA)).exp()
    });
    let sum: f64 = raw.iter().sum();
    raw.map(|weight| (weight / sum * 1e6).round() / 1e6)
}

#[cfg(test)]
#[path = "bloom_tests.rs"]
mod tests;
