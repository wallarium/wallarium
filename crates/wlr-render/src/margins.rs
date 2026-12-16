//! Black margins of a contain placement on an output.
//!
//! The scene composes into the whole output as before (its layers may spill
//! past the scene edges, a zoomed scene past the camera window); this pass then
//! paints the output pixels outside the camera window opaque black through
//! scissor rectangles, after the bloom present too. A pipeline without bindings
//! whose fragment is a constant: nothing to upload per frame.
use crate::{Gpu, placement::ScenePlacement};

const SHADER: &str = "
@vertex fn vertex(@builtin(vertex_index) id: u32) -> @builtin(position) vec4<f32> {
    let points = array<vec2<f32>, 3>(vec2(-1., -1.), vec2(3., -1.), vec2(-1., 3.));
    return vec4(points[id], 0., 1.);
}
@fragment fn fragment() -> @location(0) vec4<f32> { return vec4(0., 0., 0., 1.); }
";

#[derive(Debug)]
pub(crate) struct Margins {
    pipeline: wgpu::RenderPipeline,
}

impl Margins {
    pub(crate) fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        let module = gpu.create_scene_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("placement-margins"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let layout = gpu
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("placement-margins"),
                bind_group_layouts: &[],
                immediate_size: 0,
            });
        let pipeline = crate::scene_pipeline(gpu, &module, &layout, format, None);
        Self { pipeline }
    }

    /// Paints the output outside the camera window black; no pass when the
    /// window covers the output.
    pub(crate) fn paint(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        scene: ScenePlacement,
    ) {
        let rects = scene.margins();
        if rects.is_empty() {
            return;
        }
        let mut pass = crate::begin_pass(encoder, view, wgpu::LoadOp::Load);
        pass.set_pipeline(&self.pipeline);
        for [x, y, width, height] in rects {
            pass.set_scissor_rect(x, y, width, height);
            pass.draw(0..3, 0..1);
        }
    }
}
