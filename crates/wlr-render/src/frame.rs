use bytemuck::{Pod, Zeroable};
use wlr_content::{
    AlphaMode, CpuFrameView, CpuYuv420FrameView, PixelFormat, Yuv420Color, Yuv420Format,
};

use crate::{Gpu, ImageTarget, RenderError, preparation::buffer_init, shared_scene::Publication};

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct FrameParams {
    crop: [f32; 2],
    shift: [f32; 2],
}

#[derive(Debug)]
struct Input {
    target: ImageTarget,
    format: PixelFormat,
    size: [u32; 2],
    bind: wgpu::BindGroup,
}

/// What the outputs show: packed pixels the renderer owns, or 4:2:0 planes
/// converted while they are placed.
#[derive(Debug)]
enum Shown {
    Packed(Input),
    Planes(ShownPlanes),
}

impl Shown {
    fn packed(&self) -> Option<&Input> {
        match self {
            Self::Packed(input) => Some(input),
            Self::Planes(_) => None,
        }
    }
}

#[derive(Debug)]
struct ShownPlanes {
    size: [u32; 2],
    bind: wgpu::BindGroup,
    /// The producer's surface; every submission that samples it holds it too.
    /// `None` for planes the renderer owns (CPU uploads).
    #[cfg(target_os = "linux")]
    surface: Option<crate::dmabuf::SurfaceLease>,
}

/// Reuses an uploaded media texture and presents placed encoded SDR frames.
#[derive(Debug)]
pub struct FrameRenderer {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    uniform: wgpu::Buffer,
    sampler: wgpu::Sampler,
    shown: Option<Shown>,
    converted: Vec<u8>,
    yuv420: Option<Yuv420Input>,
    cpu_yuv420: Option<CpuYuv420Planes>,
    #[cfg(target_os = "linux")]
    dmabuf: crate::dmabuf::DmabufInput,
    output_format: wgpu::TextureFormat,
    /// Identity of this renderer's uploads, like a scene producer's: a
    /// recreated renderer never aliases a retired one's publications.
    producer: u64,
    /// Successful uploads so far; the revision of [`Self::publication`].
    uploads: u64,
    /// The current upload, `None` before the first one and after a failed one
    /// (its pixels may be partial).
    publication: Option<Publication>,
    /// How frames are placed on outputs; cover by default.
    placement: crate::Placement,
}
impl FrameRenderer {
    /// Prepares presentation without borrowing or starting a media backend.
    ///
    /// # Errors
    /// Rejects output formats that would reinterpret or implicitly encode SDR colors.
    pub fn new(gpu: &Gpu, output_format: wgpu::TextureFormat) -> Result<Self, RenderError> {
        super::capture_is_bgra(output_format)?;
        crate::preparation::checked(gpu, "CPU frame", || Self::prepare(gpu, output_format))
    }

    fn prepare(gpu: &Gpu, output_format: wgpu::TextureFormat) -> Result<Self, RenderError> {
        let shader = gpu.create_shader_module("CPU frame shader", include_str!("frame.wgsl"));
        let layout = gpu
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("CPU frame layout"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });
        let pipeline_layout = gpu
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("CPU frame pipeline layout"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
        let pipeline = crate::scene_pipeline(gpu, &shader, &pipeline_layout, output_format, None);
        let uniform = buffer_init(
            &gpu.device,
            &wgpu::util::BufferInitDescriptor {
                label: Some("CPU frame params"),
                contents: bytemuck::bytes_of(&FrameParams {
                    crop: [1.; 2],
                    shift: [0.; 2],
                }),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            },
        )?;
        let sampler = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("CPU frame sampling"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Ok(Self {
            pipeline,
            layout,
            uniform,
            sampler,
            shown: None,
            converted: Vec::new(),
            yuv420: None,
            cpu_yuv420: None,
            #[cfg(target_os = "linux")]
            dmabuf: crate::dmabuf::DmabufInput::new(&gpu.device),
            output_format,
            producer: crate::shared_scene::producer_identity()?,
            uploads: 0,
            publication: None,
            placement: crate::Placement::default(),
        })
    }

    /// The current upload as a publication: one decoded frame that any number
    /// of outputs may compose ([`Self::compose`]) without uploading it again.
    /// Changes with every successful upload; `None` before the first and after
    /// a failed one.
    pub fn publication(&self) -> Option<Publication> {
        self.publication
    }

    /// Records the end of an upload attempt: a success becomes the current
    /// publication, a failure retires it (the texture may be partial).
    fn published<T>(&mut self, result: Result<T, RenderError>) -> Result<T, RenderError> {
        match &result {
            Ok(_) => {
                self.uploads = self.uploads.checked_add(1).ok_or_else(|| {
                    RenderError::Input("CPU frame upload counter overflow".into())
                })?;
                self.publication = Some(Publication::frame(self.producer, self.uploads));
            }
            Err(_) => self.publication = None,
        }
        result
    }

    fn published_cpu<T>(&mut self, result: Result<T, RenderError>) -> Result<T, RenderError> {
        let result = self.published(result);
        #[cfg(target_os = "linux")]
        if result.is_ok() {
            self.dmabuf.clear_imports();
        }
        result
    }

    /// Composes `publication` into `output` at the output's own extent, with
    /// the same placement as [`Self::render`]. Several outputs of different
    /// sizes compose one upload; nothing is uploaded or decoded again.
    ///
    /// # Errors
    /// [`RenderError::StalePublication`] when `publication` is not the current
    /// upload; an output of another format or an extent outside the budget.
    pub fn compose(
        &self,
        gpu: &Gpu,
        output: &wgpu::Texture,
        publication: Publication,
    ) -> Result<(), RenderError> {
        if self.publication != Some(publication) {
            return Err(RenderError::StalePublication {
                requested: publication,
                current: self.publication,
            });
        }
        if output.format() != self.output_format
            || output.dimension() != wgpu::TextureDimension::D2
            || output.sample_count() != 1
            || !output
                .usage()
                .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
        {
            return Err(RenderError::Input(
                "CPU frame output requires a single-sample D2 render attachment of the renderer format"
                    .into(),
            ));
        }
        let view = output.create_view(&wgpu::TextureViewDescriptor::default());
        self.render(gpu, &view, [output.width(), output.height()])
    }

    /// Copies validated visible rows; the borrowed decoder buffer may be released afterward.
    ///
    /// Same-size/same-format uploads retain the existing texture and bind group.
    /// Straight-alpha RGB is premultiplied in encoded space before linear sampling;
    /// the conversion reuses a bounded buffer and never reads row padding.
    ///
    /// # Errors
    /// Rejects malformed or excessive input before allocation or GPU upload.
    pub fn upload(&mut self, gpu: &Gpu, frame: CpuFrameView<'_>) -> Result<(), RenderError> {
        self.upload_region(gpu, frame, None).map(drop)
    }

    /// Like [`FrameRenderer::upload`], but when `region` is given and the existing
    /// texture keeps its extent and format, writes only that `[x, y, width, height]`
    /// rectangle of `frame`. The caller guarantees that the texture already holds
    /// `frame` outside the region. A new texture, or straight alpha, uploads the
    /// whole frame. Returns the number of source pixel bytes written.
    ///
    /// # Errors
    /// Rejects malformed frames and regions outside the frame before any GPU upload.
    pub fn upload_region(
        &mut self,
        gpu: &Gpu,
        frame: CpuFrameView<'_>,
        region: Option<[u32; 4]>,
    ) -> Result<u64, RenderError> {
        let result = self.write_region(gpu, frame, region);
        self.published_cpu(result)
    }

    /// Copies a full opaque BGRA8 Web frame into the presentation canvas.
    ///
    /// Returns the number of pixel bytes copied. The caller may recycle the
    /// slot after success if subsequent writes use the same queue.
    ///
    /// # Errors
    /// Rejects a mismatched source, an unsupported extent or a GPU copy failure.
    #[cfg(target_os = "linux")]
    pub fn present_web_texture(
        &mut self,
        gpu: &Gpu,
        texture: &wgpu::Texture,
        extent: [u32; 2],
    ) -> Result<u64, RenderError> {
        let [width, height] = extent;
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let result = crate::preparation::checked(gpu, "Web canvas copy", || {
            if texture.size() != size
                || texture.dimension() != wgpu::TextureDimension::D2
                || texture.sample_count() != 1
                || texture.format() != wgpu::TextureFormat::Bgra8Unorm
                || !texture.usage().contains(wgpu::TextureUsages::COPY_SRC)
            {
                return Err(RenderError::Input(
                    "Web canvas requires a matching single-sample BGRA8 D2 copy source".into(),
                ));
            }
            let input = self.ensure_input(gpu, extent, PixelFormat::Bgra8)?;
            let mut encoder = gpu.device.create_command_encoder(&Default::default());
            encoder.copy_texture_to_texture(
                texture.as_image_copy(),
                input.target.texture.as_image_copy(),
                size,
            );
            gpu.queue.submit([encoder.finish()]);
            Ok(u64::from(width) * u64::from(height) * 4)
        });
        self.published(result)
    }

    fn write_region(
        &mut self,
        gpu: &Gpu,
        frame: CpuFrameView<'_>,
        region: Option<[u32; 4]>,
    ) -> Result<u64, RenderError> {
        frame
            .validate()
            .map_err(|e| RenderError::Input(e.to_string()))?;
        let size = [frame.width, frame.height];
        if let Some([x, y, width, height]) = region
            && (width == 0
                || height == 0
                || x.checked_add(width).is_none_or(|end| end > frame.width)
                || y.checked_add(height).is_none_or(|end| end > frame.height))
        {
            return Err(RenderError::Input(format!(
                "CPU frame region {x},{y} {width}x{height} outside {}x{}",
                frame.width, frame.height
            )));
        }
        let reused = self
            .shown
            .as_ref()
            .and_then(Shown::packed)
            .is_some_and(|input| input.size == size && input.format == frame.format);
        self.ensure_input(gpu, size, frame.format)?;
        if let Some([x, y, width, height]) = region
            && reused
            && frame.alpha != AlphaMode::Straight
        {
            let input = self.packed();
            gpu.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &input.target.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                frame.pixels,
                // wgpu stages only `width` texels of each row; Queue::write_texture needs
                // no 256-byte alignment of the offset or of the source row pitch.
                wgpu::TexelCopyBufferLayout {
                    offset: y as u64 * frame.stride as u64 + u64::from(x) * 4,
                    bytes_per_row: Some(frame.stride as u32),
                    rows_per_image: Some(height),
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
            return Ok(u64::from(width) * u64::from(height) * 4);
        }
        let (pixels, stride) = if frame.alpha == AlphaMode::Straight {
            let row = frame.width as usize * 4;
            self.converted.resize(row * frame.height as usize, 0);
            for y in 0..frame.height as usize {
                let source = &frame.pixels[y * frame.stride..y * frame.stride + row];
                let target = &mut self.converted[y * row..(y + 1) * row];
                for (input, output) in source
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(target.as_chunks_mut::<4>().0)
                {
                    // Premultiply encoded channels before filtering, so transparent RGB
                    // cannot bleed into neighboring opaque pixels during scaling.
                    for channel in 0..3 {
                        output[channel] =
                            ((u16::from(input[channel]) * u16::from(input[3]) + 127) / 255) as u8;
                    }
                    output[3] = input[3];
                }
            }
            (self.converted.as_slice(), frame.width * 4)
        } else {
            (frame.pixels, frame.stride as u32)
        };
        let input = self.packed();
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &input.target.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: Some(frame.height),
            },
            wgpu::Extent3d {
                width: frame.width,
                height: frame.height,
                depth_or_array_layers: 1,
            },
        );
        Ok(u64::from(frame.width) * u64::from(frame.height) * 4)
    }

    fn ensure_input(
        &mut self,
        gpu: &Gpu,
        size: [u32; 2],
        format: PixelFormat,
    ) -> Result<&Input, RenderError> {
        if self
            .shown
            .as_ref()
            .and_then(Shown::packed)
            .is_none_or(|input| input.size != size || input.format != format)
        {
            let texture_format = match format {
                PixelFormat::Rgba8 => wgpu::TextureFormat::Rgba8Unorm,
                PixelFormat::Bgra8 => wgpu::TextureFormat::Bgra8Unorm,
            };
            let candidate = crate::preparation::checked(gpu, "CPU frame input", || {
                let target = ImageTarget::new(gpu, size[0], size[1], texture_format)?;
                let bind = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("CPU frame bind"),
                    layout: &self.layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: self.uniform.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(&target.view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::Sampler(&self.sampler),
                        },
                    ],
                });
                Ok(Input {
                    target,
                    format,
                    size,
                    bind,
                })
            })?;
            self.shown = Some(Shown::Packed(candidate));
        }
        Ok(self.packed())
    }

    /// The packed pixels a just finished [`Self::ensure_input`] prepared.
    fn packed(&self) -> &Input {
        self.shown
            .as_ref()
            .and_then(Shown::packed)
            .expect("ensure_input prepared packed pixels")
    }

    /// Shows an explicitly tagged opaque 4:2:0 frame as encoded sRGB: the planes
    /// are filtered and converted while they are placed on an output. Upload
    /// borrows end before return. Same-size textures/pipeline are reused; a
    /// colour change rewrites only the conversion parameters.
    /// # Errors
    /// Invalid planes, P010 on a device without 16-bit normalized textures, or
    /// GPU preparation/validation failure; no implicit CPU retry.
    pub fn upload_yuv420(
        &mut self,
        gpu: &Gpu,
        frame: CpuYuv420FrameView<'_>,
    ) -> Result<(), RenderError> {
        let result = self.write_yuv420(gpu, frame);
        self.published_cpu(result)
    }

    fn write_yuv420(
        &mut self,
        gpu: &Gpu,
        frame: CpuYuv420FrameView<'_>,
    ) -> Result<(), RenderError> {
        frame
            .validate()
            .map_err(|e| RenderError::Input(e.to_string()))?;
        if frame.format == Yuv420Format::P010 && !gpu.yuv420_p010() {
            return Err(RenderError::Input(
                "P010 frames require 16-bit normalized textures, which this GPU lacks".into(),
            ));
        }
        let size = [frame.width, frame.height];
        let input = Yuv420Input::prepared(
            &mut self.yuv420,
            gpu,
            frame.color,
            frame.format,
            self.output_format,
        )?;
        if self
            .cpu_yuv420
            .as_ref()
            .is_none_or(|planes| planes.size != size || planes.format != frame.format)
        {
            self.cpu_yuv420 = Some(crate::preparation::checked(
                gpu,
                "YUV 4:2:0 planes",
                || {
                    CpuYuv420Planes::new(gpu, size, frame.format, |planes| {
                        input.bind(gpu, planes, &self.uniform, &self.sampler)
                    })
                },
            )?);
        }
        let planes = self.cpu_yuv420.as_ref().expect("prepared 4:2:0 CPU planes");
        for (target, bytes, stride, w, h) in [
            (
                &planes.y,
                frame.y,
                frame.y_stride,
                frame.width,
                frame.height,
            ),
            (
                &planes.uv,
                frame.uv,
                frame.uv_stride,
                frame.width / 2,
                frame.height / 2,
            ),
        ] {
            gpu.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &target.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride as u32),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
        }
        let shown = ShownPlanes {
            size,
            bind: planes.bind.clone(),
            #[cfg(target_os = "linux")]
            surface: None,
        };
        self.show_planes(gpu, shown, frame.color, frame.format);
        Ok(())
    }

    /// Imports a completed DRM PRIME NV12 or P010 frame. The lease in `keep` is
    /// released when the frame is no longer shown and the GPU has finished
    /// sampling both planes.
    ///
    /// # Errors
    /// Returns a layout, Vulkan import or GPU preparation error before replacing
    /// the current publication, or an exhausted publication counter. P010 on a
    /// device without 16-bit normalized textures is an import error.
    ///
    /// # Safety
    /// The planes must be initialized DMA-BUFs with the exact 4:2:0 layouts
    /// exported by the producer. The producer must have finished writing and
    /// must keep both planes valid and read-only for Vulkan until `keep` drops.
    /// The producer and renderer must support read-only interop through the
    /// imported image's first layout transition. Use the GPU that owns this renderer.
    #[cfg(target_os = "linux")]
    #[allow(
        unsafe_code,
        reason = "passes the producer's DMA-BUF lease to the Vulkan boundary"
    )]
    pub unsafe fn upload_yuv420_dmabuf(
        &mut self,
        gpu: &Gpu,
        frame: crate::DmabufYuv420<'_>,
        keep: Box<dyn Send>,
    ) -> Result<(), RenderError> {
        // SAFETY: The caller supplied the producer's completed planes and
        // retains their surface through the lease passed to this method.
        let pair = unsafe { self.dmabuf.import_pair(gpu, frame)? };
        let input = Yuv420Input::prepared(
            &mut self.yuv420,
            gpu,
            frame.color,
            frame.format,
            self.output_format,
        )?;
        let bind = self.dmabuf.bind(pair, &input.layout, |y, uv| {
            crate::preparation::checked(gpu, "YUV 4:2:0 DMA-BUF bind", || {
                Ok(input.bind(gpu, [y, uv], &self.uniform, &self.sampler))
            })
        })?;
        // Every fallible stage precedes the replacement of what is shown, so a
        // rejected frame leaves a previous publication available to compose.
        let shown = ShownPlanes {
            size: frame.extent,
            bind,
            surface: Some(crate::dmabuf::SurfaceLease::new(keep)),
        };
        self.show_planes(gpu, shown, frame.color, frame.format);
        self.published(Ok(()))
    }

    /// Services DMA-BUF lease completions even when no new frame is uploaded.
    #[cfg(target_os = "linux")]
    pub fn poll_dmabuf(&mut self) {
        self.dmabuf.poll();
    }

    /// Makes `planes` the shown frame together with the parameters of its colour:
    /// nothing can fail between them, so a rejected frame leaves both as they were.
    fn show_planes(
        &mut self,
        gpu: &Gpu,
        planes: ShownPlanes,
        color: Yuv420Color,
        format: Yuv420Format,
    ) {
        self.yuv420
            .as_mut()
            .expect("the planes were bound to the prepared 4:2:0 pipeline")
            .select(gpu, color, format);
        self.shown = Some(Shown::Planes(planes));
    }

    /// Places later frames on outputs by `placement` (cover by default).
    pub fn set_placement(&mut self, placement: crate::Placement) {
        self.placement = placement;
    }

    /// Draws the last uploaded frame by the placement (cover: aspect kept,
    /// cropped; contain: aspect kept, black margins; stretch: whole frame).
    ///
    /// # Errors
    /// Reports missing input and output sizes outside the renderer budget.
    pub fn render(
        &self,
        gpu: &Gpu,
        view: &wgpu::TextureView,
        size: [u32; 2],
    ) -> Result<(), RenderError> {
        let shown = self
            .shown
            .as_ref()
            .ok_or_else(|| RenderError::Input("no CPU frame uploaded".into()))?;
        if size.contains(&0) || size.iter().any(|side| *side > 8192) {
            return Err(RenderError::Input(
                "CPU frame output extent outside 1..8192".into(),
            ));
        }
        let frame = match shown {
            Shown::Packed(input) => input.size,
            Shown::Planes(planes) => planes.size,
        };
        let (crop, shift) = self.placement.frame_window(frame, size);
        let params = FrameParams { crop, shift };
        gpu.queue
            .write_buffer(&self.uniform, 0, bytemuck::bytes_of(&params));
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass =
                crate::begin_pass(&mut encoder, view, wgpu::LoadOp::Clear(wgpu::Color::BLACK));
            match shown {
                Shown::Packed(input) => {
                    pass.set_pipeline(&self.pipeline);
                    pass.set_bind_group(0, &input.bind, &[]);
                }
                Shown::Planes(planes) => {
                    let input = self.yuv420.as_ref().expect("prepared 4:2:0 pipeline");
                    pass.set_pipeline(&input.pipeline);
                    pass.set_bind_group(0, &planes.bind, &[]);
                }
            }
            pass.draw(0..3, 0..1);
        }
        gpu.queue.submit([encoder.finish()]);
        #[cfg(target_os = "linux")]
        if let Shown::Planes(ShownPlanes {
            surface: Some(surface),
            ..
        }) = shown
        {
            surface.clone().release_after_submitted(&gpu.queue);
        }
        Ok(())
    }

    /// Renders to RGBA8 pixels without a window or compositor.
    ///
    /// # Errors
    /// Reports invalid size, missing uploaded input or failed GPU readback.
    pub fn capture(&self, gpu: &Gpu, size: [u32; 2]) -> Result<Vec<u8>, RenderError> {
        let target = crate::preparation::checked(gpu, "CPU frame capture target", || {
            ImageTarget::new(gpu, size[0], size[1], self.output_format)
        })?;
        self.render(gpu, &target.view, size)?;
        let mut pixels = crate::readback(gpu, &target, size)?;
        if self.output_format == wgpu::TextureFormat::Bgra8Unorm {
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Ok(pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Vulkan"]
    fn cpu_uploads_clear_dmabuf_imports() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
        let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Bgra8Unorm).unwrap();
        Yuv420Input::prepared(
            &mut renderer.yuv420,
            &gpu,
            Yuv420Color::BT709_LIMITED,
            Yuv420Format::Nv12,
            renderer.output_format,
        )
        .unwrap();
        let seed = |renderer: &mut FrameRenderer| {
            let input = renderer.yuv420.as_ref().unwrap();
            renderer
                .dmabuf
                .seed_import_cache(&gpu, &input.layout, |y, uv| {
                    input.bind(&gpu, [y, uv], &renderer.uniform, &renderer.sampler)
                });
            assert_eq!(renderer.dmabuf.import_cache_size(), (2, 1));
        };

        seed(&mut renderer);
        renderer
            .upload(
                &gpu,
                CpuFrameView {
                    pixels: &[255; 16],
                    width: 2,
                    height: 2,
                    stride: 8,
                    timestamp: std::time::Duration::ZERO,
                    format: PixelFormat::Rgba8,
                    alpha: AlphaMode::Opaque,
                    color: wlr_content::ColorSpace::Srgb,
                },
            )
            .unwrap();
        assert_eq!(renderer.dmabuf.import_cache_size(), (0, 0), "CPU RGBA");

        seed(&mut renderer);
        renderer
            .upload_yuv420(
                &gpu,
                CpuYuv420FrameView {
                    y: &[16; 4],
                    uv: &[128; 2],
                    width: 2,
                    height: 2,
                    y_stride: 2,
                    uv_stride: 2,
                    timestamp: std::time::Duration::ZERO,
                    format: Yuv420Format::Nv12,
                    color: Yuv420Color::BT709_LIMITED,
                },
            )
            .unwrap();
        assert_eq!(renderer.dmabuf.import_cache_size(), (0, 0), "CPU NV12");
    }

    #[test]
    #[ignore = "requires Vulkan; resource reuse and BGRA output contract"]
    fn same_layout_reuses_texture_and_bgra_capture_returns_rgba() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
        let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Bgra8Unorm).unwrap();
        let frame = CpuFrameView {
            pixels: &[17, 31, 57, 255],
            width: 1,
            height: 1,
            stride: 4,
            timestamp: std::time::Duration::ZERO,
            format: PixelFormat::Rgba8,
            alpha: AlphaMode::Opaque,
            color: wlr_content::ColorSpace::Srgb,
        };
        renderer.upload(&gpu, frame).unwrap();
        // Retain only a GPU handle to assert identity, not a copy of frame pixels.
        let original = renderer.packed().target.texture.clone();
        renderer
            .upload(
                &gpu,
                CpuFrameView {
                    pixels: &[3, 5, 7, 255],
                    ..frame
                },
            )
            .unwrap();
        assert_eq!(
            renderer.packed().target.texture,
            original,
            "same layout must reuse upload storage"
        );
        assert_eq!(renderer.capture(&gpu, [1, 1]).unwrap(), [3, 5, 7, 255]);
        renderer
            .upload(
                &gpu,
                CpuFrameView {
                    pixels: &[0; 8],
                    width: 2,
                    stride: 8,
                    ..frame
                },
            )
            .unwrap();
        assert_ne!(
            renderer.packed().target.texture,
            original,
            "extent change must replace storage"
        );
    }

    fn texel(seed: u32, x: u32, y: u32) -> [u8; 4] {
        let v = seed.wrapping_mul(2_654_435_761) ^ x.wrapping_mul(97) ^ y.wrapping_mul(131);
        [
            v as u8,
            (v >> 8) as u8,
            (v >> 16) as u8,
            (v >> 24) as u8 | 1,
        ]
    }

    #[test]
    #[ignore = "requires Vulkan; partial upload equals full upload bit for bit"]
    fn region_uploads_equal_full_upload_bit_for_bit() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
        // Odd extent and odd regions: rows are 4*67 = 268 bytes, never 256-aligned,
        // and region offsets start mid-row.
        let [width, height] = [67u32, 29];
        let mut canvas: Vec<u8> = (0..height)
            .flat_map(|y| (0..width).flat_map(move |x| texel(1, x, y)))
            .collect();
        fn bgra(pixels: &[u8], width: u32, height: u32) -> CpuFrameView<'_> {
            CpuFrameView {
                pixels,
                width,
                height,
                stride: width as usize * 4,
                timestamp: std::time::Duration::ZERO,
                format: PixelFormat::Bgra8,
                alpha: AlphaMode::Opaque,
                color: wlr_content::ColorSpace::Srgb,
            }
        }
        let mut partial = FrameRenderer::new(&gpu, wgpu::TextureFormat::Bgra8Unorm).unwrap();
        // A region on a new texture is ignored: the base must be a full upload.
        assert_eq!(
            partial
                .upload_region(&gpu, bgra(&canvas, width, height), Some([3, 3, 1, 1]))
                .unwrap(),
            u64::from(width * height * 4)
        );
        let mut bytes = 0;
        for (seed, [x, y, w, h]) in [
            [0, 0, 1, 1],
            [66, 28, 1, 1],
            [5, 7, 13, 3],
            [1, 0, 66, 29],
            [17, 11, 31, 17],
            [0, 14, 67, 1],
            [40, 0, 1, 29],
        ]
        .into_iter()
        .enumerate()
        {
            for row in y..y + h {
                for column in x..x + w {
                    let at = ((row * width + column) * 4) as usize;
                    canvas[at..at + 4].copy_from_slice(&texel(seed as u32 + 2, column, row));
                }
            }
            bytes += partial
                .upload_region(&gpu, bgra(&canvas, width, height), Some([x, y, w, h]))
                .unwrap();
        }
        assert!(bytes < u64::from(width * height * 4) * 7);
        let mut full = FrameRenderer::new(&gpu, wgpu::TextureFormat::Bgra8Unorm).unwrap();
        full.upload(&gpu, bgra(&canvas, width, height)).unwrap();
        let read = |renderer: &FrameRenderer| {
            let target = &renderer.packed().target;
            crate::readback(&gpu, target, [width, height]).unwrap()
        };
        let expected = read(&full);
        assert_eq!(expected, canvas, "full upload stores source bytes");
        assert_eq!(read(&partial), expected, "partial chain equals full upload");
        assert!(
            partial
                .upload_region(&gpu, bgra(&canvas, width, height), Some([60, 0, 8, 1]))
                .is_err(),
            "region outside the frame"
        );
    }
}

/// The single 4:2:0 pipeline and its colour parameters.
#[derive(Debug)]
struct Yuv420Input {
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
    uniform: wgpu::Buffer,
    /// Both lookup tables of an SDR colour (`yuv420::curves`).
    curves: wgpu::Texture,
    /// The colour and format whose parameters `uniform` and `curves` hold.
    selected: (Yuv420Color, Yuv420Format),
}
impl Yuv420Input {
    /// The pipeline in `slot`, built on the first 4:2:0 frame. An existing one
    /// keeps the parameters of the shown frame until [`Self::select`].
    fn prepared<'a>(
        slot: &'a mut Option<Self>,
        gpu: &Gpu,
        color: Yuv420Color,
        format: Yuv420Format,
        output_format: wgpu::TextureFormat,
    ) -> Result<&'a Self, RenderError> {
        let input = match slot.take() {
            Some(input) => input,
            None => crate::preparation::checked(gpu, "YUV 4:2:0 frame", || {
                Self::new(gpu, color, format, output_format)
            })?,
        };
        Ok(slot.insert(input))
    }

    fn new(
        gpu: &Gpu,
        color: Yuv420Color,
        format: Yuv420Format,
        output_format: wgpu::TextureFormat,
    ) -> Result<Self, RenderError> {
        let uniform_entry = |binding, visibility| wgpu::BindGroupLayoutEntry {
            binding,
            visibility,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let plane = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = gpu
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("YUV 4:2:0 planes"),
                entries: &[
                    plane(0),
                    plane(1),
                    uniform_entry(2, wgpu::ShaderStages::FRAGMENT),
                    uniform_entry(3, wgpu::ShaderStages::VERTEX),
                    wgpu::BindGroupLayoutEntry {
                        binding: 4,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 5,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Sint,
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                ],
            });
        let pipeline_layout = gpu
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("YUV 4:2:0 conversion"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
        let shader =
            gpu.create_shader_module("YUV 4:2:0 to encoded sRGB", include_str!("yuv420.wgsl"));
        let pipeline = crate::scene_pipeline(gpu, &shader, &pipeline_layout, output_format, None);
        let uniform = buffer_init(
            &gpu.device,
            &wgpu::util::BufferInitDescriptor {
                label: Some("YUV 4:2:0 colour"),
                contents: bytemuck::bytes_of(&crate::yuv420::params(color, format)),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            },
        )?;
        let curves = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("YUV 4:2:0 curves"),
            size: wgpu::Extent3d {
                width: crate::yuv420::CURVES_SIDE,
                height: crate::yuv420::CURVES_SIDE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R16Sint,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let input = Self {
            layout,
            pipeline,
            uniform,
            curves,
            selected: (color, format),
        };
        input.write_curves(gpu);
        Ok(input)
    }

    fn write_curves(&self, gpu: &Gpu) {
        if let Some(tables) = crate::yuv420::curves(self.selected.0) {
            gpu.queue.write_texture(
                self.curves.as_image_copy(),
                bytemuck::cast_slice(&tables),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(2 * crate::yuv420::CURVES_SIDE),
                    rows_per_image: None,
                },
                self.curves.size(),
            );
        }
    }

    /// Queues new parameters before the next conversion when the colour or
    /// format differs from the current ones.
    fn select(&mut self, gpu: &Gpu, color: Yuv420Color, format: Yuv420Format) {
        if self.selected != (color, format) {
            gpu.queue.write_buffer(
                &self.uniform,
                0,
                bytemuck::bytes_of(&crate::yuv420::params(color, format)),
            );
            self.selected = (color, format);
            self.write_curves(gpu);
        }
    }

    /// The planes of one frame with the placement and sampling shared by all frames.
    fn bind(
        &self,
        gpu: &Gpu,
        [y, uv]: [&wgpu::TextureView; 2],
        placement: &wgpu::Buffer,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("YUV 4:2:0 planes"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(y),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(uv),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: placement.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(
                        &self.curves.create_view(&Default::default()),
                    ),
                },
            ],
        })
    }
}

#[derive(Debug)]
struct CpuYuv420Planes {
    size: [u32; 2],
    format: Yuv420Format,
    y: ImageTarget,
    uv: ImageTarget,
    bind: wgpu::BindGroup,
}

impl CpuYuv420Planes {
    fn new(
        gpu: &Gpu,
        size: [u32; 2],
        format: Yuv420Format,
        bind: impl FnOnce([&wgpu::TextureView; 2]) -> wgpu::BindGroup,
    ) -> Result<Self, RenderError> {
        let [luma, chroma] = crate::yuv420::plane_formats(format);
        // 16-bit normalized formats need not be renderable: upload-only planes.
        let y = ImageTarget::upload_only(gpu, size[0], size[1], luma)?;
        let uv = ImageTarget::upload_only(gpu, size[0] / 2, size[1] / 2, chroma)?;
        let bind = bind([&y.view, &uv.view]);
        Ok(Self {
            size,
            format,
            y,
            uv,
            bind,
        })
    }
}
