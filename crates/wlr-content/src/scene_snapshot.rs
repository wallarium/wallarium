//! Bounded scene-order reads, never a registry of caller-chosen framebuffer names.
use crate::{
    ContentError, ImageSource, PassTexture, Scene, TextureAddress, TextureFilter, TextureSampling,
    invalid, unsupported,
};

/// Source-order composition command. Particle children occupy one contiguous range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SceneDraw {
    Image(usize),
    Particles {
        start: usize,
        len: usize,
    },
    /// Image composed into the transparent group target of composition image
    /// `group` instead of the scene. Members precede their group's own draw.
    GroupMember {
        group: usize,
        image: usize,
    },
}

/// Immutable prefix immediately before one scene draw, at projection resolution.
/// The supported port contract is one RGBA8 level with linear edge-clamped reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SceneSnapshotRead {
    pub before_draw: usize,
    pub extent: [u32; 2],
    pub sampling: TextureSampling,
    /// A composition layer reading the prefix under its own quad (its base
    /// carries a screen-space MVP the renderer moves with the camera); false
    /// for the canonical fullscreen whole-frame read.
    pub layer_quad: bool,
    /// A lit base's reflection read (`_rt_MipMappedFrameBuffer`, slot ≠ 0):
    /// the renderer resamples the prefix under the layer's own quad into a
    /// layer-sized target with rows bottom-up, so the shader's screen
    /// coordinates (derived from its layer-local clip position) address it.
    pub layer_reflection: bool,
    /// A composition layer without `copybackground`: the read is its own
    /// group target (cleared transparent, then its [`SceneDraw::GroupMember`]
    /// images), not the scene prefix. Same extent and projection as the prefix.
    pub group: bool,
}
impl SceneSnapshotRead {
    pub(crate) fn new(before_draw: usize, extent: [u32; 2]) -> Self {
        Self {
            before_draw,
            extent,
            sampling: Self::sampling_policy(),
            layer_quad: false,
            layer_reflection: false,
            group: false,
        }
    }
    /// Explicit supported offscreen policy, not an inferred Windows WE default.
    pub const fn sampling_policy() -> TextureSampling {
        TextureSampling {
            address: TextureAddress::ClampToEdge,
            mag: TextureFilter::Linear,
            min: TextureFilter::Linear,
            mip: TextureFilter::Linear,
        }
    }
    /// Checks the fixed supported storage/sampling contract before allocation.
    pub fn validate(self) -> Result<(), ContentError> {
        if self.extent.contains(&0)
            || self.extent.iter().any(|v| *v > 8192)
            || self.sampling != Self::sampling_policy()
        {
            return Err(unsupported(
                "scene snapshot",
                "requires 1..8192 projection extent and single-level linear clamp policy",
            ));
        }
        Ok(())
    }
}
/// Completed effect-chain output of another image (`_rt_imageLayerComposite_<id>_a|b`).
/// The producer has a lower image index, never reads the scene prefix and is
/// produced once per frame before any consumer; it may be drawn or offscreen-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerOutputRead {
    /// Index of the producing image in `Scene::images`.
    pub image: usize,
    /// Actual extent of the producer's final target.
    pub extent: [u32; 2],
    /// Producer's FBO policy (its original TEX flags, or the NoFlags fallback).
    pub sampling: TextureSampling,
}

impl Scene {
    /// Validates the authored order, then omits composition groups whose base
    /// can only write transparency. Image indices and script bindings are retained.
    pub fn render_draw_order(&self) -> Result<Vec<SceneDraw>, ContentError> {
        let mut order = self.validated_draw_order()?;
        let groups_with_members: std::collections::BTreeSet<_> = order
            .iter()
            .filter_map(|draw| match *draw {
                SceneDraw::GroupMember { group, .. } => Some(group),
                _ => None,
            })
            .collect();
        order.retain(|draw| {
            let SceneDraw::Image(index) = *draw else {
                return true;
            };
            groups_with_members.contains(&index) || !empty_group_is_identity(&self.images[index])
        });
        Ok(order)
    }

    /// Images whose final output is read by another image, in index order.
    /// Graph scenes produce them before any scene-prefix composition starts.
    pub fn layer_output_producers(&self) -> Vec<bool> {
        let mut producers = vec![false; self.images.len()];
        for image in &self.images {
            for read in image_passes(image).flat_map(|pass| pass.textures.values()) {
                if let PassTexture::LayerOutput(read) = read
                    && let Some(flag) = producers.get_mut(read.image)
                {
                    *flag = true;
                }
            }
        }
        producers
    }

    /// Validates exact coverage and returns executable source order. Legacy manual
    /// scenes may omit an order; they cannot acquire snapshot-read authority.
    pub fn validated_draw_order(&self) -> Result<Vec<SceneDraw>, ContentError> {
        let order = match &self.draw_order {
            Some(order) if order.len() <= 4096 => order.clone(),
            None if self.images.len() <= 4096 => (0..self.images.len())
                .map(SceneDraw::Image)
                .chain(
                    (!self.particles.is_empty()).then_some(SceneDraw::Particles {
                        start: 0,
                        len: self.particles.len(),
                    }),
                )
                .collect(),
            _ => return Err(invalid("scene", "more than 4096 draw commands")),
        };
        let opaque_clear = self.clear_color[3] == 1.0;
        for image in &self.images {
            if image.effects.iter().any(|effect| matches!(effect, crate::ImageEffect::AuthoredPass(pass) if pass.textures.values().any(|t| matches!(t,PassTexture::SceneSnapshot(_))))) {
                return Err(invalid("scene snapshot","snapshot authority is restricted to the base pass"));
            }
            if image.copies_background() && (self.draw_order.is_none() || !opaque_clear) {
                return Err(unsupported(
                    "text copybackground",
                    "explicit source order and opaque clear required",
                ));
            }
            if let Some(mode) = image.color_blend_mode {
                if !(1..=32).contains(&mode) {
                    return Err(unsupported(
                        "colorBlendMode",
                        format!("invalid layer mode {mode}"),
                    ));
                }
                if !opaque_clear {
                    return Err(unsupported(
                        "scene",
                        "colorBlendMode requires an opaque clear",
                    ));
                }
            }
        }
        // Bloom post-processes the completed composition, so a prefix read is
        // unaffected by it. The prefix is composed once with the production
        // camera (renderer), so every parallax shift is already in it: image
        // reads move with their quad, and particle refraction samples at the
        // fragment's own screen position, i.e. what lies under the shifted
        // particle (decisions `shaders/refraction-cameraparallax-prefix`, `particles/production-camera-for-all`).
        // Particle refraction reads the same opaque logical prefix, once before
        // each independently owned system. Scan authored templates, never weighted
        // runtime slots; bound before growing traversal storage for direct DTOs.
        let mut stack = Vec::new();
        let mut discovered = 0usize;
        if self.particles.len() > 64 {
            return Err(invalid("scene snapshot", "particle templates exceed64"));
        }
        for system in &self.particles {
            stack.push((system, 0usize));
            discovered += 1;
        }
        let mut particle_snapshot = false;
        while let Some((system, depth)) = stack.pop() {
            if depth > 8 || system.event_children.len() > 64 {
                return Err(invalid(
                    "scene snapshot",
                    "particle snapshot tree exceeds bounds",
                ));
            }
            particle_snapshot |= system.refraction.is_some();
            for record in &system.event_children {
                discovered = discovered
                    .checked_add(record.systems.len())
                    .filter(|n| *n <= 64)
                    .ok_or_else(|| invalid("scene snapshot", "particle templates exceed64"))?;
                for child in &record.systems {
                    stack.push((child, depth + 1));
                }
            }
        }
        if particle_snapshot && (self.draw_order.is_none() || !opaque_clear) {
            return Err(unsupported(
                "particle scene snapshot",
                "explicit source order and opaque clear required",
            ));
        }
        let mut images = vec![false; self.images.len()];
        let mut particles = vec![false; self.particles.len()];
        // Group image index -> whether its own draw was already seen.
        let mut groups = std::collections::BTreeMap::new();
        for (ordinal, draw) in order.iter().enumerate() {
            match *draw {
                SceneDraw::GroupMember { group, image } => {
                    let seen = images
                        .get_mut(image)
                        .ok_or_else(|| invalid("scene", "image draw index outside scene"))?;
                    if std::mem::replace(seen, true) {
                        return Err(invalid("scene", "duplicate image draw"));
                    }
                    if self.images[image].color_blend_mode.is_some() {
                        return Err(unsupported(
                            "scene",
                            "colorBlendMode on a composition group member",
                        ));
                    }
                    if !self.images.get(group).is_some_and(is_group) {
                        return Err(invalid(
                            "composition group",
                            "member names an image that is not a composition group",
                        ));
                    }
                    if *groups.entry(group).or_insert(false) {
                        return Err(invalid("composition group", "member drawn after its group"));
                    }
                    if self.images[image].copies_background()
                        || image_passes(&self.images[image])
                            .flat_map(|pass| pass.textures.values())
                            .any(|t| matches!(t, PassTexture::SceneSnapshot(_)))
                    {
                        return Err(unsupported(
                            "composition group",
                            "member reading the scene prefix or a nested group",
                        ));
                    }
                }
                SceneDraw::Image(index) => {
                    if self.images.get(index).is_some_and(is_group) {
                        groups.insert(index, true);
                    }
                    let seen = images
                        .get_mut(index)
                        .ok_or_else(|| invalid("scene", "image draw index outside scene"))?;
                    if std::mem::replace(seen, true) {
                        return Err(invalid("scene", "duplicate image draw"));
                    }
                    if let ImageSource::AuthoredBase(pass) = &self.images[index].source {
                        for (&slot, texture) in &pass.textures {
                            if let PassTexture::SceneSnapshot(read) = texture {
                                read.validate()?;
                                // The prefix itself is base slot 0 `_rt_FullFrameBuffer`;
                                // a lit reflection read is any other slot naming
                                // `_rt_MipMappedFrameBuffer`.
                                let (want_slot, want_asset) = if read.layer_reflection {
                                    (slot != 0, "_rt_MipMappedFrameBuffer")
                                } else {
                                    (slot == 0, "_rt_FullFrameBuffer")
                                };
                                if self.draw_order.is_none()
                                    || !want_slot
                                    || read.layer_quad && read.layer_reflection
                                    || read.before_draw != ordinal
                                    || read.extent != [self.width, self.height]
                                    || pass
                                        .pipeline
                                        .samplers
                                        .iter()
                                        .find(|sampler| sampler.slot == slot)
                                        .and_then(|sampler| sampler.asset.as_deref())
                                        != Some(want_asset)
                                {
                                    return Err(invalid(
                                        "scene snapshot",
                                        "read must be base slot0 (or a lit reflection slot) at its own source-order boundary",
                                    ));
                                }
                                if !opaque_clear {
                                    return Err(unsupported(
                                        "scene snapshot",
                                        "opaque clear required",
                                    ));
                                }
                            }
                        }
                    }
                }
                SceneDraw::Particles { start, len } => {
                    let end = start
                        .checked_add(len)
                        .ok_or_else(|| invalid("scene", "particle draw range overflow"))?;
                    let range = particles
                        .get_mut(start..end)
                        .filter(|_| len > 0)
                        .ok_or_else(|| invalid("scene", "particle draw range outside scene"))?;
                    for seen in range {
                        if std::mem::replace(seen, true) {
                            return Err(invalid("scene", "duplicate particle draw"));
                        }
                    }
                }
            }
        }
        let producers = self.validate_layer_outputs()?;
        if images
            .iter()
            .zip(&self.images)
            .any(|(seen, image)| !seen && image.color_blend_mode.is_some())
        {
            return Err(unsupported("colorBlendMode", "layer has no scene draw"));
        }
        if images
            .iter()
            .zip(&producers)
            .any(|(seen, producer)| !seen && !producer)
            || particles.iter().any(|seen| !seen)
        {
            return Err(invalid("scene", "draw order omits a visible layer"));
        }
        Ok(order)
    }

    /// Cross-image reads form a forward-only graph: a producer has a lower index
    /// (so index order is a valid production order), owns no scene-prefix read
    /// and is not itself a cross-image consumer of a later image.
    fn validate_layer_outputs(&self) -> Result<Vec<bool>, ContentError> {
        let producers = self.layer_output_producers();
        for (index, image) in self.images.iter().enumerate() {
            for pass in image_passes(image) {
                for (&slot, texture) in &pass.textures {
                    let PassTexture::LayerOutput(read) = texture else {
                        continue;
                    };
                    let producer = self.images.get(read.image).ok_or_else(|| {
                        invalid("layer output", "read names an image outside the scene")
                    })?;
                    if read.image >= index
                        || slot == 0
                        || read.extent.contains(&0)
                        || read.extent.iter().any(|side| *side > 8192)
                    {
                        return Err(invalid(
                            "layer output",
                            "read must be a nonzero slot of a later image with a 1..8192 extent",
                        ));
                    }
                    if producer.copies_background()
                        || image_passes(producer)
                            .flat_map(|pass| pass.textures.values())
                            .any(|t| matches!(t, PassTexture::SceneSnapshot(_)))
                    {
                        return Err(unsupported(
                            "layer output",
                            "producer reading the scene prefix cannot be produced before composition",
                        ));
                    }
                }
            }
        }
        Ok(producers)
    }
}

impl crate::SceneImage {
    /// Whether the effect chain starts from the scene behind the layer.
    #[must_use]
    pub fn copies_background(&self) -> bool {
        matches!(
            self.effects.first(),
            Some(crate::ImageEffect::CopyBackground)
        )
    }
}

/// Whether the image is a composition layer reading its own group target.
fn is_group(image: &crate::SceneImage) -> bool {
    matches!(&image.source, ImageSource::AuthoredBase(pass)
        if matches!(pass.textures.get(&0), Some(PassTexture::SceneSnapshot(read)) if read.group))
}

fn empty_group_is_identity(image: &crate::SceneImage) -> bool {
    use crate::{BlendMode, ImageEffect};

    let ImageSource::AuthoredBase(pass) = &image.source else {
        return false;
    };
    matches!(
        pass.textures.get(&0),
        Some(PassTexture::SceneSnapshot(read)) if read.group && read.layer_quad
    ) && pass.textures.len() == 1
        && pass.media_thumbnails.is_empty()
        && matches!(
            image.blend_mode,
            BlendMode::Translucent | BlendMode::Additive
        )
        && image.color_blend_mode.is_none()
        && image
            .effects
            .iter()
            .all(|effect| matches!(effect, ImageEffect::Tint(tint) if !tint.enabled))
        && pass
            .uniforms
            .iter()
            .all(|uniform| uniform.scripted.is_empty())
        && samples_transparent_group(&pass.program.fragment.wgsl)
}

/// A group binding alone says nothing about the shader's output. A direct
/// sample (including a swizzle) from slot zero stays zero over the empty target.
fn samples_transparent_group(wgsl: &str) -> bool {
    use naga::{Expression as E, Statement as S};

    if wgsl.len() > 8 * 1024 * 1024 {
        return false;
    }

    fn writes_only_samples(
        module: &naga::Module,
        function: &naga::Function,
        block: &naga::Block,
        output: naga::Handle<naga::GlobalVariable>,
        sampled: &mut bool,
        remaining: &mut usize,
        depth: usize,
    ) -> bool {
        if depth >= 8 || block.len() > *remaining {
            return false;
        }
        *remaining -= block.len();
        block.iter().all(|statement| match *statement {
            S::Emit(_) | S::Return { .. } => true,
            S::Block(ref block) => {
                writes_only_samples(module, function, block, output, sampled, remaining, depth + 1)
            }
            S::Call { function, ref arguments, .. } if arguments.is_empty() => {
                let callee = &module.functions[function];
                writes_only_samples(module, callee, &callee.body, output, sampled, remaining, depth + 1)
            }
            S::Store { pointer, value } => match function.expressions[pointer] {
                E::GlobalVariable(global) if global == output => {
                    let sample = match function.expressions[value] {
                        E::Swizzle { vector, .. } => vector,
                        _ => value,
                    };
                    let E::ImageSample { image, gather: None, depth_ref: None, .. } =
                        function.expressions[sample]
                    else {
                        return false;
                    };
                    let E::GlobalVariable(image) = function.expressions[image] else {
                        return false;
                    };
                    *sampled = true;
                    module.global_variables[image].binding
                        == Some(naga::ResourceBinding { group: 0, binding: 2 })
                }
                E::GlobalVariable(_) | E::LocalVariable(_) => true,
                E::AccessIndex { base, .. }
                    if matches!(function.expressions[base], E::GlobalVariable(global) if global == output) =>
                {
                    // The stock composition shader can explicitly clear alpha.
                    matches!(function.expressions[value], E::Literal(naga::Literal::F32(0.0)))
                }
                _ => false,
            },
            _ => false,
        })
    }

    let Ok(module) = naga::front::wgsl::parse_str(wgsl) else {
        return false;
    };
    let [entry] = module.entry_points.as_slice() else {
        return false;
    };
    let function = &entry.function;
    // Naga wraps the GLSL fragment and returns its location-zero output.
    let Some(S::Return { value: Some(value) }) = function.body.last() else {
        return false;
    };
    let color = match &function.expressions[*value] {
        E::Compose { components, .. } => match components.as_slice() {
            [color] => *color,
            _ => return false,
        },
        _ => *value,
    };
    let E::Load { pointer } = function.expressions[color] else {
        return false;
    };
    let E::GlobalVariable(output) = function.expressions[pointer] else {
        return false;
    };
    let mut sampled = false;
    let mut remaining = 128;
    module.global_variables[output].init.is_none()
        && writes_only_samples(
            &module,
            function,
            &function.body,
            output,
            &mut sampled,
            &mut remaining,
            0,
        )
        && sampled
}

/// Every authored pass of one image: its base material and authored effects.
fn image_passes(image: &crate::SceneImage) -> impl Iterator<Item = &crate::AuthoredPass> {
    let base = match &image.source {
        ImageSource::AuthoredBase(pass) => Some(pass.as_ref()),
        _ => None,
    };
    base.into_iter()
        .chain(image.effects.iter().filter_map(|effect| match effect {
            crate::ImageEffect::AuthoredPass(pass) => Some(pass.as_ref()),
            _ => None,
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shader::{
        model::{CompileRequest, CompileResponse},
        worker::{ShaderCompileHost, ShaderHostError, serve},
    };
    use serde_json::json;
    use std::{
        fs,
        path::PathBuf,
        time::{Duration, Instant, SystemTime},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn write(&self, path: &str, contents: &str) {
            fs::write(self.0.join(path), contents).unwrap();
        }

        fn load(&self, data: &serde_json::Value) -> crate::LiveScene {
            self.write("scene.json", &data.to_string());
            let resolved =
                crate::resolve_project(&self.0, &std::collections::BTreeMap::new()).unwrap();
            let script = crate::SceneScriptPlan::read(&resolved, None)
                .unwrap()
                .unwrap();
            assert_eq!(script.setup(0).layers[1].name, "Empty group");
            script
                .load_live(
                    &resolved,
                    None,
                    &script.authored_outcome(),
                    crate::SceneCpuBudget::default(),
                    Some(&crate::SceneLoadOptions {
                        shader_host: &ShaderHost,
                        deadline: Instant::now() + Duration::from_secs(30),
                        cancel: &(|| false),
                    }),
                )
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct ShaderHost;

    impl ShaderCompileHost for ShaderHost {
        fn transact(
            &self,
            request: &CompileRequest,
            _: Instant,
            _: &dyn Fn() -> bool,
        ) -> Result<CompileResponse, ShaderHostError> {
            let request = serde_json::to_value(request).unwrap();
            Ok(serve(serde_json::from_value(request).unwrap()))
        }
    }

    fn empty_group_fixture() -> (Fixture, serde_json::Value) {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(
            std::env::temp_dir().join(format!("wlr-empty-group-{}-{nonce}", std::process::id())),
        );
        for directory in ["models", "materials", "shaders"] {
            fs::create_dir_all(fixture.0.join(directory)).unwrap();
        }
        let write = |path: &str, contents: &str| fixture.write(path, contents);
        write("project.json", r#"{"type":"scene","file":"scene.json"}"#);
        write(
            "models/background.json",
            r#"{"material":"materials/background.json","width":4,"height":4}"#,
        );
        write(
            "models/group.json",
            r#"{"material":"materials/group.json","passthrough":true}"#,
        );
        write(
            "materials/background.json",
            r#"{"passes":[{"shader":"background","textures":[]}]}"#,
        );
        write(
            "materials/group.json",
            r#"{"passes":[{"shader":"group","blending":"translucent","textures":["_rt_FullFrameBuffer"]}]}"#,
        );
        let vertex = "attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=vec4(a_Position,1.0);uv=a_TexCoord;}";
        write(
            "shaders/background.vert",
            "attribute vec3 a_Position;void main(){gl_Position=vec4(a_Position,1.0);}",
        );
        write(
            "shaders/background.frag",
            "void main(){gl_FragColor=vec4(1.0);}",
        );
        write("shaders/group.vert", vertex);
        write(
            "shaders/group.frag",
            "uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv).bgra;}",
        );
        let scene_json = json!({
            "general": {"orthogonalprojection": {"width": 4, "height": 4}},
            "objects": [
                {"id": 1, "image": "models/background.json"},
                {"id": 2, "name": "Empty group", "image": "models/group.json", "size": "2 2",
                 "visible": {"value": true, "script": "export function update(v){return v}"}}
            ]
        });
        (fixture, scene_json)
    }

    #[test]
    fn empty_composition_group_keeps_its_script_layer_without_a_draw() {
        let (fixture, mut scene_json) = empty_group_fixture();
        let mut empty = fixture.load(&scene_json);
        assert_eq!(empty.layers.image(1), Some(1));
        assert_eq!(empty.layers.image_size(1), Some([2.; 2]));
        assert!(is_group(&empty.scene.images[1]));
        assert_eq!(
            empty.scene.render_draw_order().unwrap(),
            [SceneDraw::Image(0)]
        );
        empty.scene.images[1].blend_mode = crate::BlendMode::Additive;
        assert_eq!(
            empty.scene.render_draw_order().unwrap(),
            [SceneDraw::Image(0)]
        );
        empty.scene.images[1].blend_mode = crate::BlendMode::Opaque;
        assert_eq!(
            empty.scene.render_draw_order().unwrap(),
            [SceneDraw::Image(0), SceneDraw::Image(1)]
        );

        scene_json["objects"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id": 3, "parent": 2, "image": "models/background.json"}));
        let populated = fixture.load(&scene_json);
        assert!(is_group(&populated.scene.images[1]));
        assert_eq!(
            populated.scene.render_draw_order().unwrap(),
            [
                SceneDraw::Image(0),
                SceneDraw::GroupMember { group: 1, image: 2 },
                SceneDraw::Image(1),
            ],
        );

        // A custom base may read the same empty target and still emit colour.
        scene_json["objects"].as_array_mut().unwrap().truncate(2);
        fixture.write(
            "shaders/group.frag",
            "uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv)+vec4(1.0);}",
        );
        assert_eq!(
            fixture.load(&scene_json).scene.render_draw_order().unwrap(),
            [SceneDraw::Image(0), SceneDraw::Image(1)],
        );
    }

    #[test]
    fn empty_composition_group_with_media_thumbnail_keeps_its_draw() {
        let (fixture, scene_json) = empty_group_fixture();
        fixture.write(
            "materials/group.json",
            r#"{"passes":[{"shader":"group","blending":"translucent","textures":["_rt_FullFrameBuffer"],"usertextures":[{"name":"$mediaThumbnail","type":"system"}]}]}"#,
        );
        let scene = fixture.load(&scene_json).scene;
        let ImageSource::AuthoredBase(pass) = &scene.images[1].source else {
            panic!("composition layer is an authored base");
        };
        assert!(is_group(&scene.images[1]));
        assert_eq!(
            pass.media_thumbnails[&0],
            crate::MediaThumbnailKind::Current
        );
        assert_eq!(
            scene.render_draw_order().unwrap(),
            [SceneDraw::Image(0), SceneDraw::Image(1)],
        );
    }
}
