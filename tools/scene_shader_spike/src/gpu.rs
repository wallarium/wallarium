//! Bounded offscreen WGSL probe. Calling this module requires the operator's GPU GO.
//! All draw inputs are explicit; shader labels never select GPU behavior.

use std::{
    collections::BTreeMap,
    sync::mpsc,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use wgpu::util::DeviceExt;

use crate::{
    model::{CompiledProgram, ReflectedBinding, SpikeError, Stage},
    oracle::{Filter, RgbaImage, SampleProfile, Wrap},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VertexScalar {
    Float,
    Int,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VertexAttribute {
    pub location: u32,
    pub components: u8,
    pub scalar: VertexScalar,
    pub offset: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProbeInput {
    pub width: u32,
    pub height: u32,
    pub vertex_bytes: Vec<u8>,
    pub vertex_stride: u64,
    pub vertex_count: u32,
    pub attributes: Vec<VertexAttribute>,
    /// Exact stage-block bytes at linked bindings; no built-ins are fabricated.
    pub uniform_bytes: BTreeMap<u32, Vec<u8>>,
    /// Actual sparse sampler slots, each with its own explicit sampling policy.
    pub textures: BTreeMap<u32, (RgbaImage, SampleProfile)>,
    /// If present, a separate pass composites the captured raw RGBA8 image over it.
    pub background: Option<RgbaImage>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AdapterMetadata {
    pub name: String,
    pub vendor: u32,
    pub device: u32,
    pub backend: String,
    pub device_type: String,
    pub driver: String,
    pub driver_info: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProbeResult {
    pub raw: RgbaImage,
    pub composite: Option<RgbaImage>,
    pub adapter: AdapterMetadata,
    /// Includes device creation, pipeline creation, upload, draw and readback.
    pub elapsed_micros: u64,
}

fn error(feature: &str, detail: impl Into<String>) -> SpikeError {
    SpikeError::new("gpu", feature, detail)
}

fn vertex_format(attribute: VertexAttribute) -> Result<wgpu::VertexFormat, SpikeError> {
    Ok(match (attribute.scalar, attribute.components) {
        (VertexScalar::Float, 1) => wgpu::VertexFormat::Float32,
        (VertexScalar::Float, 2) => wgpu::VertexFormat::Float32x2,
        (VertexScalar::Float, 3) => wgpu::VertexFormat::Float32x3,
        (VertexScalar::Float, 4) => wgpu::VertexFormat::Float32x4,
        (VertexScalar::Int, 1) => wgpu::VertexFormat::Sint32,
        (VertexScalar::Int, 2) => wgpu::VertexFormat::Sint32x2,
        (VertexScalar::Int, 3) => wgpu::VertexFormat::Sint32x3,
        (VertexScalar::Int, 4) => wgpu::VertexFormat::Sint32x4,
        _ => {
            return Err(error(
                "vertex_format",
                "only scalar/vec2/vec3/vec4 f32/i32 attributes are admitted",
            ));
        }
    })
}

fn attribute_type(attribute: VertexAttribute) -> String {
    match (attribute.scalar, attribute.components) {
        (VertexScalar::Float, 1) => "float".into(),
        (VertexScalar::Int, 1) => "int".into(),
        (VertexScalar::Float, n) => format!("vec{n}"),
        (VertexScalar::Int, n) => format!("ivec{n}"),
    }
}

fn validate_input(program: &CompiledProgram, input: &ProbeInput) -> Result<(), SpikeError> {
    if input.width == 0 || input.height == 0 || input.width > 256 || input.height > 256 {
        return Err(error(
            "extent",
            "output must be within 1..=256 on both axes for this first probe profile",
        ));
    }
    if input.vertex_count == 0 || input.vertex_count > 4096 || !input.vertex_count.is_multiple_of(3)
    {
        return Err(error(
            "vertices",
            "triangle-list vertex count must be 3..=4096 and divisible by 3",
        ));
    }
    if input.attributes.len() > 16 || input.vertex_stride > 256 {
        return Err(error("vertices", "vertex layout exceeds probe limits"));
    }
    let expected_bytes = input
        .vertex_stride
        .checked_mul(u64::from(input.vertex_count))
        .ok_or_else(|| error("vertices", "vertex byte count overflow"))?;
    if input.vertex_bytes.len() as u64 != expected_bytes {
        return Err(error(
            "vertices",
            "vertex bytes do not match count and stride",
        ));
    }
    let mut attributes = BTreeMap::new();
    for attribute in &input.attributes {
        vertex_format(*attribute)?;
        let end = attribute
            .offset
            .checked_add(u64::from(attribute.components) * 4)
            .ok_or_else(|| error("vertices", "attribute offset overflow"))?;
        if end > input.vertex_stride
            || !attribute.offset.is_multiple_of(4)
            || attributes.insert(attribute.location, attribute).is_some()
        {
            return Err(error(
                "vertices",
                "attribute range, alignment or duplicate location is invalid",
            ));
        }
    }
    for location in &program.vertex.inputs {
        let attribute = attributes.get(&location.location).ok_or_else(|| {
            error(
                "vertices",
                format!("missing vertex input at location {}", location.location),
            )
        })?;
        if attribute_type(**attribute) != location.ty {
            return Err(error(
                "vertices",
                format!("location {} requires {}", location.location, location.ty),
            ));
        }
    }
    let mut texture_bytes = 0usize;
    if input.textures.len() > 16 || input.uniform_bytes.len() > 2 {
        return Err(error(
            "resource_limit",
            "too many texture slots or uniform blocks",
        ));
    }
    for (slot, (image, _)) in &input.textures {
        image
            .validate()
            .map_err(|e| error("texture", e.to_string()))?;
        if *slot > 31 || image.width > 2048 || image.height > 2048 {
            return Err(error(
                "texture",
                "texture slot or extent exceeds probe profile",
            ));
        }
        texture_bytes += image.rgba.len();
    }
    if texture_bytes > 32 * 1024 * 1024 {
        return Err(error(
            "resource_limit",
            "texture bytes exceed 32 MiB probe profile",
        ));
    }
    for bytes in input.uniform_bytes.values() {
        if bytes.is_empty() || bytes.len() > 65536 || !bytes.len().is_multiple_of(16) {
            return Err(error(
                "uniform",
                "uniform byte length must be 16-byte aligned and within 16..=65536",
            ));
        }
    }
    for (binding, _) in reflected_bindings(program)? {
        match binding.kind.as_str() {
            "uniform" => {
                let bytes = input.uniform_bytes.get(&binding.binding).ok_or_else(|| {
                    error("missing_uniform", format!("binding {}", binding.binding))
                })?;
                if (bytes.len() as u64) < binding.min_size.unwrap_or(0) {
                    return Err(error(
                        "uniform_size",
                        format!("binding {}", binding.binding),
                    ));
                }
            }
            "texture_2d_float" | "sampler_filtering" => {
                let base = if binding.kind == "texture_2d_float" {
                    2
                } else {
                    3
                };
                let offset = binding
                    .binding
                    .checked_sub(base)
                    .filter(|offset| offset.is_multiple_of(2))
                    .ok_or_else(|| {
                        error(
                            "binding_profile",
                            "texture/sampler does not follow linked slot numbering",
                        )
                    })?;
                if !input.textures.contains_key(&(offset / 2)) {
                    return Err(error("missing_texture", format!("slot {}", offset / 2)));
                }
            }
            other => return Err(error("resource_type", other)),
        }
    }
    if let Some(background) = &input.background {
        background
            .validate()
            .map_err(|e| error("background", e.to_string()))?;
        if (background.width, background.height) != (input.width, input.height) {
            return Err(error(
                "background",
                "background extent must equal output extent",
            ));
        }
    }
    Ok(())
}

struct Texture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

fn extent(width: u32, height: u32) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}

fn texture(device: &wgpu::Device, width: u32, height: u32) -> Texture {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("shader-spike-rgba8-linear"),
        size: extent(width, height),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = texture.create_view(&Default::default());
    Texture { texture, view }
}

fn upload(queue: &wgpu::Queue, target: &Texture, image: &RgbaImage) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &target.texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &image.rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(image.width * 4),
            rows_per_image: Some(image.height),
        },
        extent(image.width, image.height),
    );
}

fn address(wrap: Wrap) -> wgpu::AddressMode {
    match wrap {
        Wrap::Clamp => wgpu::AddressMode::ClampToEdge,
        Wrap::Repeat => wgpu::AddressMode::Repeat,
    }
}

fn sampler(device: &wgpu::Device, profile: SampleProfile) -> wgpu::Sampler {
    let filter = match profile.filter {
        Filter::Nearest => wgpu::FilterMode::Nearest,
        Filter::Linear => wgpu::FilterMode::Linear,
    };
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("explicit-spike-sampler"),
        address_mode_u: address(profile.wrap_u),
        address_mode_v: address(profile.wrap_v),
        mag_filter: filter,
        min_filter: filter,
        ..Default::default()
    })
}

fn reflected_bindings(
    program: &CompiledProgram,
) -> Result<Vec<(&ReflectedBinding, wgpu::ShaderStages)>, SpikeError> {
    let mut bindings: BTreeMap<u32, (&ReflectedBinding, wgpu::ShaderStages)> = BTreeMap::new();
    for stage in [&program.vertex, &program.fragment] {
        let visibility = match stage.stage {
            Stage::Vertex => wgpu::ShaderStages::VERTEX,
            Stage::Fragment => wgpu::ShaderStages::FRAGMENT,
        };
        for binding in stage.bindings.iter().filter(|binding| binding.active) {
            if binding.group != 0 || binding.binding > 65 {
                return Err(error(
                    "binding_profile",
                    "only group zero and bindings 0..=65 are admitted",
                ));
            }
            if let Some((previous, stages)) = bindings.get_mut(&binding.binding) {
                if previous.kind != binding.kind
                    || previous.min_size != binding.min_size
                    || previous.members != binding.members
                {
                    return Err(error(
                        "binding_profile",
                        "shared reflected binding has incompatible stage types",
                    ));
                }
                *stages |= visibility;
            } else {
                bindings.insert(binding.binding, (binding, visibility));
            }
        }
    }
    Ok(bindings.into_values().collect())
}

fn pipeline(
    device: &wgpu::Device,
    program: &CompiledProgram,
    layout: &wgpu::PipelineLayout,
    attributes: &[wgpu::VertexAttribute],
    stride: u64,
) -> wgpu::RenderPipeline {
    let vertex = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("spike-vertex-wgsl"),
        source: wgpu::ShaderSource::Wgsl(program.vertex.wgsl.as_str().into()),
    });
    let fragment = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("spike-fragment-wgsl"),
        source: wgpu::ShaderSource::Wgsl(program.fragment.wgsl.as_str().into()),
    });
    let vertex_layout = [Some(wgpu::VertexBufferLayout {
        array_stride: stride,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes,
    })];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("actual-authored-spike"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: &vertex,
            entry_point: Some(&program.vertex.entry_point),
            compilation_options: Default::default(),
            buffers: if attributes.is_empty() {
                &[]
            } else {
                &vertex_layout
            },
        },
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &fragment,
            entry_point: Some(&program.fragment.entry_point),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: wgpu::TextureFormat::Rgba8Unorm,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn readback(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    target: &Texture,
    width: u32,
    height: u32,
) -> Result<RgbaImage, SpikeError> {
    let stride = (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
        * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("spike-readback"),
        size: u64::from(stride) * u64::from(height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &target.texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: Some(height),
            },
        },
        extent(width, height),
    );
    let submission = queue.submit([encoder.finish()]);
    let (tx, rx) = mpsc::sync_channel(1);
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
    device
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(Duration::from_secs(10)),
        })
        .map_err(|e| error("readback_poll", e.to_string()))?;
    rx.recv_timeout(Duration::from_secs(1))
        .map_err(|e| error("readback_callback", e.to_string()))?
        .map_err(|e| error("readback_map", e.to_string()))?;
    let view = buffer
        .slice(..)
        .get_mapped_range()
        .map_err(|e| error("readback_range", e.to_string()))?;
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for row in view.chunks_exact(stride as usize) {
        rgba.extend_from_slice(&row[..width as usize * 4]);
    }
    drop(view);
    buffer.unmap();
    Ok(RgbaImage {
        width,
        height,
        rgba,
    })
}

const COMPOSITE: &str = r#"
@group(0) @binding(0) var raw: texture_2d<f32>;
@vertex fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let positions = array<vec2<f32>, 3>(vec2<f32>(-1.0,-1.0), vec2<f32>(3.0,-1.0), vec2<f32>(-1.0,3.0));
    return vec4<f32>(positions[index],0.0,1.0);
}
@fragment fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    return textureLoad(raw, vec2<i32>(position.xy), 0);
}
"#;

fn composite(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    raw: &Texture,
    background: &RgbaImage,
) -> Texture {
    let output = texture(device, background.width, background.height);
    upload(queue, &output, background);
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("raw-pass-composite"),
        source: wgpu::ShaderSource::Wgsl(COMPOSITE.into()),
    });
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("raw-pass-composite"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        }],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(&raw.view),
        }],
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("source-over-raw-pass"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vertex"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fragment"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: wgpu::TextureFormat::Rgba8Unorm,
                blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &output.view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.draw(0..3, 0..1);
    }
    queue.submit([encoder.finish()]);
    output
}

fn draw(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    program: &CompiledProgram,
    input: &ProbeInput,
) -> Result<(RgbaImage, Option<RgbaImage>), SpikeError> {
    let reflected = reflected_bindings(program)?;
    let textures: BTreeMap<_, _> = input
        .textures
        .iter()
        .map(|(slot, (image, profile))| {
            let target = texture(device, image.width, image.height);
            upload(queue, &target, image);
            (*slot, (target, sampler(device, *profile)))
        })
        .collect();
    let uniforms: BTreeMap<_, _> = input
        .uniform_bytes
        .iter()
        .map(|(binding, bytes)| {
            (
                *binding,
                device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("explicit-stage-uniforms"),
                    contents: bytes,
                    usage: wgpu::BufferUsages::UNIFORM,
                }),
            )
        })
        .collect();
    let mut entries = Vec::new();
    let mut resources = Vec::new();
    for (binding, visibility) in reflected {
        let ty = match binding.kind.as_str() {
            "uniform" => {
                let bytes = input.uniform_bytes.get(&binding.binding).ok_or_else(|| {
                    error("missing_uniform", format!("binding {}", binding.binding))
                })?;
                if (bytes.len() as u64) < binding.min_size.unwrap_or(0) {
                    return Err(error(
                        "uniform_size",
                        format!("binding {}", binding.binding),
                    ));
                }
                let buffer = uniforms
                    .get(&binding.binding)
                    .ok_or_else(|| error("missing_uniform", "uploaded buffer missing"))?;
                resources.push(wgpu::BindGroupEntry {
                    binding: binding.binding,
                    resource: buffer.as_entire_binding(),
                });
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: binding.min_size.and_then(wgpu::BufferSize::new),
                }
            }
            "texture_2d_float" => {
                if binding.binding < 2 || !binding.binding.is_multiple_of(2) {
                    return Err(error(
                        "texture_binding",
                        "texture binding does not follow the linked slot profile",
                    ));
                }
                let slot = (binding.binding - 2) / 2;
                let (target, _) = textures
                    .get(&slot)
                    .ok_or_else(|| error("missing_texture", format!("slot {slot}")))?;
                resources.push(wgpu::BindGroupEntry {
                    binding: binding.binding,
                    resource: wgpu::BindingResource::TextureView(&target.view),
                });
                wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                }
            }
            "sampler_filtering" => {
                if binding.binding < 3 || binding.binding.is_multiple_of(2) {
                    return Err(error(
                        "sampler_binding",
                        "sampler binding does not follow the linked slot profile",
                    ));
                }
                let slot = (binding.binding - 3) / 2;
                let (_, sampler) = textures
                    .get(&slot)
                    .ok_or_else(|| error("missing_sampler", format!("slot {slot}")))?;
                resources.push(wgpu::BindGroupEntry {
                    binding: binding.binding,
                    resource: wgpu::BindingResource::Sampler(sampler),
                });
                wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)
            }
            other => return Err(error("resource_type", other)),
        };
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: binding.binding,
            visibility,
            ty,
            count: None,
        });
    }
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("linked-actual-layout"),
        entries: &entries,
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &layout,
        entries: &resources,
    });
    let attributes = input
        .attributes
        .iter()
        .map(|attribute| {
            Ok(wgpu::VertexAttribute {
                format: vertex_format(*attribute)?,
                offset: attribute.offset,
                shader_location: attribute.location,
            })
        })
        .collect::<Result<Vec<_>, SpikeError>>()?;
    let pipeline = pipeline(
        device,
        program,
        &pipeline_layout,
        &attributes,
        input.vertex_stride,
    );
    let vertices = (!input.vertex_bytes.is_empty()).then(|| {
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("actual-vertex-inputs"),
            contents: &input.vertex_bytes,
            usage: wgpu::BufferUsages::VERTEX,
        })
    });
    let output = texture(device, input.width, input.height);
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("actual-authored-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &output.view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind, &[]);
        if let Some(vertices) = &vertices {
            pass.set_vertex_buffer(0, vertices.slice(..));
        }
        pass.draw(0..input.vertex_count, 0..1);
    }
    queue.submit([encoder.finish()]);
    let raw = readback(device, queue, &output, input.width, input.height)?;
    let final_image = if let Some(background) = &input.background {
        let target = composite(device, queue, &output, background);
        Some(readback(device, queue, &target, input.width, input.height)?)
    } else {
        None
    };
    Ok((raw, final_image))
}

/// CPU-only admission; never creates a wgpu instance or invokes a driver.
pub fn admit_probe(program: &CompiledProgram, input: &ProbeInput) -> Result<(), SpikeError> {
    validate_input(program, input)?;
    crate::compiler::admit_gpu(program)
}

pub fn probe(program: &CompiledProgram, input: &ProbeInput) -> Result<ProbeResult, SpikeError> {
    admit_probe(program, input)?;
    let started = Instant::now();
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        force_fallback_adapter: false,
        ..Default::default()
    }))
    .map_err(|e| error("adapter", e.to_string()))?;
    let info = adapter.get_info();
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("isolated-shader-spike"),
        ..Default::default()
    }))
    .map_err(|e| error("device", e.to_string()))?;
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let result = draw(&device, &queue, program, input);
    if let Some(captured) = pollster::block_on(validation.pop()) {
        return Err(error("validation", captured.to_string()));
    }
    let (raw, composite) = result?;
    Ok(ProbeResult {
        raw,
        composite,
        adapter: AdapterMetadata {
            name: info.name,
            vendor: info.vendor,
            device: info.device,
            backend: format!("{:?}", info.backend),
            device_type: format!("{:?}", info.device_type),
            driver: info.driver,
            driver_info: info.driver_info,
        },
        elapsed_micros: u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
    })
}
