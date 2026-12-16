//! Final compositing of skinned puppet and static image meshes.
//!
//! The layer's local pass chain renders the flat image as before; only the last
//! draw into the scene uses the puppet mesh instead of the quad (as Wallpaper
//! Engine draws the puppet in the final pass). Skinning runs on the CPU once per
//! production: corpus meshes have hundreds of vertices and a handful of bones,
//! so a vertex upload of a few kilobytes is cheaper and simpler than a bone
//! uniform array and a second bind-group layout (decision `scene/cpu-skinning`). The composite
//! uniform, live layer state, parallax and shake are shared with the quad path.

use std::time::Duration;

use wlr_content::{ImageMesh, ImagePuppet, PoseScratch, SceneImage};

use crate::{Gpu, RenderError, preparation::buffer_init};

/// Local XY per vertex, two f32.
const POSITION_BYTES: u64 = 8;
const UV_BYTES: u64 = 8;
const INDEX_BYTES: u64 = 2;

#[derive(Debug)]
pub(crate) struct MeshDraw {
    positions: wgpu::Buffer,
    uvs: wgpu::Buffer,
    indices: wgpu::Buffer,
    index_count: u32,
    pose: Option<PuppetPose>,
}

#[derive(Debug)]
struct PuppetPose {
    puppet: ImagePuppet,
    inverse_size: [f32; 2],
    scratch: PoseScratch,
    skinned: Vec<[f32; 2]>,
    upload: Vec<[f32; 2]>,
    posed_at: Duration,
    animated: bool,
}

/// Validates the layer's geometry and returns its retained GPU buffer bytes.
pub(crate) fn reservation(image: &SceneImage, max_buffer_size: u64) -> Result<u64, RenderError> {
    let (vertices, indices) = match (&image.puppet, &image.mesh) {
        (Some(_), Some(_)) => {
            return Err(RenderError::Input(
                "image cannot have both a puppet and a static mesh".into(),
            ));
        }
        (Some(puppet), None) => {
            let model = puppet.model();
            (
                model.vertices().len() as u64,
                model.triangles().len() as u64 * 3,
            )
        }
        (None, Some(mesh)) => {
            validate_static_mesh(mesh, image.size)?;
            (mesh.local.len() as u64, mesh.indices.len() as u64)
        }
        (None, None) => return Ok(0),
    };
    let index_bytes = (indices * INDEX_BYTES).next_multiple_of(4);
    if vertices * POSITION_BYTES > max_buffer_size
        || vertices * UV_BYTES > max_buffer_size
        || index_bytes > max_buffer_size
    {
        return Err(RenderError::Input(
            "image mesh exceeds device buffer limit".into(),
        ));
    }
    vertices
        .checked_mul(POSITION_BYTES + UV_BYTES)
        .and_then(|bytes| bytes.checked_add(index_bytes))
        .ok_or_else(|| RenderError::Input("image mesh reservation overflow".into()))
}

fn validate_static_mesh(mesh: &ImageMesh, size: [f32; 2]) -> Result<(), RenderError> {
    if size.iter().any(|size| !size.is_finite() || *size <= 0.0)
        || mesh.local.is_empty()
        || mesh.local.len() > usize::from(u16::MAX) + 1
        || mesh.local.len() != mesh.uv.len()
        || mesh
            .local
            .iter()
            .flatten()
            .any(|v| !(-0.5..=0.5).contains(v))
        || mesh.uv.iter().flatten().any(|v| !(0.0..=1.0).contains(v))
        || mesh.indices.is_empty()
        || !mesh.indices.len().is_multiple_of(3)
        || u32::try_from(mesh.indices.len()).is_err()
        || mesh
            .indices
            .iter()
            .any(|&index| usize::from(index) >= mesh.local.len())
    {
        return Err(RenderError::Input("invalid static image mesh".into()));
    }
    Ok(())
}

impl MeshDraw {
    pub(crate) fn new(gpu: &Gpu, image: &SceneImage) -> Result<Option<Self>, RenderError> {
        if let Some(puppet) = &image.puppet {
            return Self::new_puppet(gpu, puppet, image.size).map(Some);
        }
        image
            .mesh
            .as_ref()
            .map(|mesh| Self::new_static(gpu, mesh))
            .transpose()
    }

    fn new_static(gpu: &Gpu, mesh: &ImageMesh) -> Result<Self, RenderError> {
        let index_count = u32::try_from(mesh.indices.len())
            .map_err(|_| RenderError::Input("static mesh index count overflow".into()))?;
        Ok(Self {
            positions: upload(
                gpu,
                "mesh-positions",
                bytemuck::cast_slice(&mesh.local),
                wgpu::BufferUsages::VERTEX,
            )?,
            uvs: upload(
                gpu,
                "mesh-uvs",
                bytemuck::cast_slice(&mesh.uv),
                wgpu::BufferUsages::VERTEX,
            )?,
            indices: upload(
                gpu,
                "mesh-indices",
                bytemuck::cast_slice(&mesh.indices),
                wgpu::BufferUsages::INDEX,
            )?,
            index_count,
            pose: None,
        })
    }

    /// Uploads the mesh posed at time zero. `size` is the authored image size
    /// that the composite scales normalized positions by.
    fn new_puppet(gpu: &Gpu, puppet: &ImagePuppet, size: [f32; 2]) -> Result<Self, RenderError> {
        if !(size[0] > 0.0 && size[1] > 0.0 && size.iter().all(|v| v.is_finite())) {
            return Err(RenderError::Input(
                "puppet image size must be positive".into(),
            ));
        }
        let model = puppet.model();
        let index_count = u32::try_from(model.triangles().len() * 3)
            .map_err(|_| RenderError::Input("puppet index count overflow".into()))?;
        let positions = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("puppet-positions"),
            size: (model.vertices().len() as u64 * POSITION_BYTES).max(POSITION_BYTES),
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut pose = PuppetPose {
            puppet: puppet.clone(),
            inverse_size: [1.0 / size[0], 1.0 / size[1]],
            scratch: PoseScratch::default(),
            skinned: Vec::with_capacity(model.vertices().len()),
            upload: Vec::with_capacity(model.vertices().len()),
            posed_at: Duration::ZERO,
            animated: puppet.is_animated(),
        };
        pose.write(gpu, &positions, Duration::ZERO);
        Ok(Self {
            positions,
            uvs: buffer_init(
                &gpu.device,
                &wgpu::util::BufferInitDescriptor {
                    label: Some("puppet-uvs"),
                    contents: bytemuck::cast_slice(
                        &model
                            .vertices()
                            .iter()
                            .map(|vertex| vertex.uv)
                            .collect::<Vec<_>>(),
                    ),
                    usage: wgpu::BufferUsages::VERTEX,
                },
            )?,
            indices: buffer_init(
                &gpu.device,
                &wgpu::util::BufferInitDescriptor {
                    label: Some("puppet-indices"),
                    contents: bytemuck::cast_slice(model.triangles()),
                    usage: wgpu::BufferUsages::INDEX,
                },
            )?,
            index_count,
            pose: Some(pose),
        })
    }

    /// Whether the pose changes with scene time.
    pub(crate) fn is_animated(&self) -> bool {
        self.pose.as_ref().is_some_and(|pose| pose.animated)
    }

    /// Re-skins for this production's time; a still puppet keeps its upload.
    pub(crate) fn update(&mut self, gpu: &Gpu, time: Duration) {
        if let Some(pose) = &mut self.pose
            && pose.animated
            && time != pose.posed_at
        {
            pose.write(gpu, &self.positions, time);
        }
    }

    /// Draws the mesh with the composite's pipeline and bind group already set.
    pub(crate) fn draw(&self, pass: &mut wgpu::RenderPass<'_>) {
        if self.index_count == 0 {
            return;
        }
        pass.set_vertex_buffer(0, self.positions.slice(..));
        pass.set_vertex_buffer(1, self.uvs.slice(..));
        pass.set_index_buffer(self.indices.slice(..), wgpu::IndexFormat::Uint16);
        pass.draw_indexed(0..self.index_count, 0, 0..1);
    }
}

impl PuppetPose {
    fn write(&mut self, gpu: &Gpu, positions: &wgpu::Buffer, time: Duration) {
        self.puppet
            .skin(time.as_secs_f64(), &mut self.scratch, &mut self.skinned);
        let [sx, sy] = self.inverse_size;
        self.upload.clear();
        self.upload
            .extend(self.skinned.iter().map(|&[x, y]| [x * sx, y * sy]));
        if !self.upload.is_empty() {
            gpu.queue
                .write_buffer(positions, 0, bytemuck::cast_slice(&self.upload));
        }
        self.posed_at = time;
    }
}

fn upload(
    gpu: &Gpu,
    label: &str,
    contents: &[u8],
    usage: wgpu::BufferUsages,
) -> Result<wgpu::Buffer, RenderError> {
    buffer_init(
        &gpu.device,
        &wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents,
            usage,
        },
    )
}

/// Opaque, translucent and additive composite pipelines for indexed meshes,
/// indexed like the quad composite pipelines.
pub(crate) fn pipelines(
    gpu: &Gpu,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    format: wgpu::TextureFormat,
    write_mask: wgpu::ColorWrites,
) -> Vec<wgpu::RenderPipeline> {
    [
        None,
        Some(wgpu::BlendState::ALPHA_BLENDING),
        Some(crate::additive_blend()),
    ]
    .into_iter()
    .map(|blend| {
        let attributes = |location| {
            [wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x2,
                offset: 0,
                shader_location: location,
            }]
        };
        let position = attributes(0);
        let uv = attributes(1);
        gpu.create_scene_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("scene-puppet-composite"),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("puppet_vertex"),
                compilation_options: Default::default(),
                buffers: &[
                    Some(wgpu::VertexBufferLayout {
                        array_stride: POSITION_BYTES,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &position,
                    }),
                    Some(wgpu::VertexBufferLayout {
                        array_stride: UV_BYTES,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &uv,
                    }),
                ],
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend,
                    write_mask,
                })],
            }),
            multiview_mask: None,
            cache: None,
        })
    })
    .collect()
}

#[cfg(test)]
mod static_mesh_tests {
    use std::time::Duration;

    use wlr_content::{BlendMode, DecodedImage, ImageMesh, ImageSource, Scene, SceneImage};

    use super::{Gpu, reservation};
    use crate::SceneRenderer;

    fn image() -> SceneImage {
        SceneImage {
            initially_visible: true,
            source: ImageSource::Texture(DecodedImage {
                width: 1,
                height: 1,
                rgba: vec![255, 0, 0, 255],
            }),
            origin: [32.0, 32.0, 0.0],
            size: [32.0; 2],
            parallax_depth: [0.0; 2],
            perspective: false,
            scale: [1.0; 3],
            angles: [0.0; 3],
            color: [1.0; 4],
            blend_mode: BlendMode::Additive,
            color_blend_mode: None,
            effects: Vec::new(),
            puppet: None,
            mesh: Some(ImageMesh {
                local: vec![[-0.5, 0.5], [0.5, 0.5], [-0.5, -0.5]],
                uv: vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
                indices: vec![0, 2, 1],
            }),
        }
    }

    #[test]
    fn validates_mesh_streams_and_reserves_aligned_gpu_bytes() {
        let mut image = image();
        // Three XY pairs, three UV pairs and three u16 indices padded to eight bytes.
        assert_eq!(reservation(&image, 64).unwrap(), 56);
        assert!(reservation(&image, 23).is_err());

        let mesh = image.mesh.as_mut().unwrap();
        mesh.indices[0] = 3;
        assert!(reservation(&image, 64).is_err());
        let mesh = image.mesh.as_mut().unwrap();
        mesh.indices[0] = 0;
        mesh.uv.pop();
        assert!(reservation(&image, 64).is_err());

        let mesh = image.mesh.as_mut().unwrap();
        mesh.uv.push([0.0, 1.0]);
        mesh.local[0][0] = -0.6;
        assert!(reservation(&image, 64).is_err());
    }

    #[test]
    #[ignore = "explicit Vulkan offscreen gate; run through central runner"]
    fn static_triangle_composites_only_its_mesh_with_additive_blending_gpu() {
        let gpu = Gpu::new(Gpu::instance(), None).unwrap();
        let scene = Scene {
            width: 64,
            height: 64,
            clear_color: [0.0, 1.0, 0.0, 1.0],
            images: vec![image()],
            draw_order: None,
            particles: Vec::new(),
            particle_atlases: Vec::new(),
            sounds: Vec::new(),
            property_animations: Vec::new(),
            property_modules: Vec::new(),
            bloom: None,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
        };
        let mut renderer =
            SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        assert!(!renderer.has_animated_images());
        let pixels = renderer.capture(&gpu, [64, 64], Duration::ZERO, 0).unwrap();
        let pixel = |x: usize, y: usize| {
            let at = (y * 64 + x) * 4;
            &pixels[at..at + 4]
        };
        assert_eq!(pixel(22, 22), [255, 255, 0, 255], "inside the triangle");
        assert_eq!(
            pixel(41, 41),
            [0, 255, 0, 255],
            "inside the layer quad only"
        );
    }
}
