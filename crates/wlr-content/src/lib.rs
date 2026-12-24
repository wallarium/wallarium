//! Bounded Wallpaper Engine content loading, independent of graphics and desktop services.

use std::sync::Arc;

mod scene_cpu_budget;
pub use scene_cpu_budget::{SCENE_CPU_DEFAULT_MIB, SCENE_CPU_MAX_MIB, SceneCpuBudget};
mod scene_snapshot;
pub use scene_snapshot::{LayerOutputRead, SceneDraw, SceneSnapshotRead};
mod property_animation;
pub use property_animation::{
    ImageAnimations, ImageProperty, ImagePropertyAnimation, ImagePropertyAnimations,
    PropertyAnimation,
};
mod assets;
mod audio_reactivity;
pub use audio_reactivity::{AudioReactivity, AudioReader, audio_reactivity};
mod decoded_images;
pub use decoded_images::{DecodedImages, DecodedImagesGuard, EncodedImage, keep_decoded_images};
mod frame;
mod frame_store;
mod fs_beneath;
mod lighting;
pub mod load_trace;
mod material;
mod particle_atlas;
mod preset;
mod project;
mod properties;
mod properties_schema;
mod scene_property_live;
pub use scene_property_live::{
    ImagePropertyUpdate, ScenePropertyBindings, ScenePropertyPlan, ScenePropertyRoute,
};
mod property;
mod puppet;
#[cfg(feature = "test-support")]
pub use puppet::writer as test_support;
pub use puppet::{
    ImagePuppet, PlayMode, PoseScratch, PuppetAnimation, PuppetLayer, PuppetModel, PuppetParse,
    PuppetVertex, parse_puppet,
};
mod raw_image;
mod raw_image_source;
mod scene;
mod scene_script;
pub use scene_script::{
    ConstantBinding, ImageLayerState, LayerChange, LiveLayerUpdate, LiveLayers, LiveScene,
    SceneScriptPlan, mentions_cursor,
};
mod scene_text;
mod skipped;
pub use skipped::SkippedFeature;
mod sound_layer;
pub use scene_text::{SceneFontAliases, SceneTextPlan, SceneTextProgram, SceneTextProperty};
pub mod shader;
mod text;
mod texture;
mod texture_animation;
mod unity;
mod video_texture;
mod warning;
pub use particle_atlas::{
    AtlasId, ParticleAtlasFormat, ParticleTexture, PreparedAtlas, PreparedStaticTexture,
};
pub use texture_animation::{AtlasFrame, AtlasMetadata, TimingSource};
pub use video_texture::{
    MAX_SCENE_VIDEO_TEXTURES, SCENE_VIDEO_BYTES, SceneVideoTexture, VideoTextureBinding,
    VideoTextureId,
};
pub use warning::{ContentWarning, collect_warnings, warn as report_warning};

pub use assets::{OwnedMediaRange, PACKAGE_NAMES};
pub use frame::{
    AlphaMode, ColorSpace, CpuFrameView, CpuYuv420FrameView, PixelFormat, Yuv420Color,
    Yuv420Format, YuvMatrix, YuvPrimaries, YuvRange, YuvTransfer,
};
pub use frame_store::{AnimationRepeat, FrameStore};
pub use lighting::{
    LayerFrame, LayerMatrices, LightCounts, LightField, LightKind, LightUniform, SceneLight,
    SceneLighting,
};
pub use material::{
    AnimatedUniform, AudioChannel, AudioResolution, AudioSpectrum, AudioSpectrumUniform,
    AuthoredPass, HostUniform, HostUniformKind, LocalHistoryId, LocalPass, LocalTargetCopy,
    LocalTargetId, MaterialLevel, MaterialTexture, MediaThumbnailKind, PassAttribute, PassContext,
    PassGeometry, PassTexture, PreparedMaterialTexture, PreparedUniform, SceneLoadOptions,
    ScriptOwner, ScriptedUniform, SourceCopy, TexelLayout, TextureAddress, TextureFilter,
    TextureInfo, TextureSampling,
};
pub use preset::{ImportOrigin, ResolvedProject, resolve_project, resolve_project_with_preset};
pub use project::{Project, ProjectKind, load_project, open_project_file};
pub use properties::{PropertyDefinition, PropertySnapshot};
pub use properties_schema::{
    AppliedNote, ApplyOutcome, ComboOption, ComboValue, PropertyKind, PropertyRejection,
    PropertySchema, PropertyValue, RejectionCode, ValueSource,
};
pub use property::{PropertyIdentity, PropertyModule, Vec3Slot, Vec3Target};
pub use raw_image::{RawImage, decode_raw_image};
pub use raw_image_source::RawImageSource;
pub use scene::{
    load_scene, load_scene_from_project, load_scene_from_project_with_budget,
    load_scene_from_resolved, load_scene_from_resolved_indexed,
    load_scene_from_resolved_with_budget, load_scene_from_resolved_with_options,
    load_scene_sound_layers_from_project, load_scene_sound_tracks_from_project, load_scene_sounds,
    load_scene_sounds_from_project, load_scene_with_options, scene_reads_pointer,
    set_system_font_roots,
};
pub use sound_layer::{SoundCommand, SoundDeferral, SoundLayer, sound_commands};
pub use text::{
    TextHorizontalAlign, TextLayout, TextLayoutRaster, TextLineMetrics, TextRaster,
    TextVerticalAlign, quantize_text_padding, rasterize_text, rasterize_text_layout,
    rasterize_text_padded,
};
pub use texture::prefetch::with_scene_texture_prefetch_hits;
pub use texture::{
    TEXTURE_STORAGE_HEADER_BYTES, TextureStorage, decode_texture, read_texture_storage,
};

/// An input or capability failure with the responsible relative asset name.
#[derive(Debug, thiserror::Error)]
pub enum ContentError {
    /// Preparation observed the host's cooperative cancellation request.
    #[error("{asset}: preparation cancelled")]
    Cancelled {
        /// Relative asset name at the cancellation checkpoint.
        asset: String,
    },
    /// A file could not be opened or read.
    #[error("{asset}: {source}")]
    Io {
        /// Relative asset name.
        asset: String,
        /// Operating system failure.
        #[source]
        source: std::io::Error,
    },
    /// Input violates a format invariant or resource budget.
    #[error("{asset}: invalid content: {reason}")]
    Invalid {
        /// Relative asset name.
        asset: String,
        /// Failed invariant, including field or byte offset when available.
        reason: String,
    },
    /// The host could not confirm that isolated compiler work stopped within its retirement deadline.
    #[error("{asset}: shader worker cleanup unconfirmed: {reason}")]
    ShaderWorkerCleanupUnconfirmed {
        asset: String,
        reason: String,
        /// Owns the unreconciled child until the host completes recovery.
        cleanup: Box<dyn shader::worker::ShaderWorkerCleanup>,
        /// Original scene load failure to return once retirement is confirmed, if present.
        load_error: Option<Box<ContentError>>,
    },
    /// The input requests a capability that is not implemented.
    #[error("{asset}: unsupported capability: {feature}")]
    Unsupported {
        /// Relative asset name.
        asset: String,
        /// Requested capability.
        feature: String,
    },
}

impl ContentError {
    pub(crate) fn asset(&self) -> &str {
        match self {
            Self::Cancelled { asset }
            | Self::Io { asset, .. }
            | Self::Invalid { asset, .. }
            | Self::ShaderWorkerCleanupUnconfirmed { asset, .. }
            | Self::Unsupported { asset, .. } => asset,
        }
    }
}

pub(crate) fn invalid(asset: &str, reason: impl Into<String>) -> ContentError {
    ContentError::Invalid {
        asset: asset.to_owned(),
        reason: reason.into(),
    }
}
pub(crate) fn unsupported(asset: &str, feature: impl Into<String>) -> ContentError {
    ContentError::Unsupported {
        asset: asset.to_owned(),
        feature: feature.into(),
    }
}

/// Maximum dimensions and byte budgets used before allocation or decoding.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Largest individual asset.
    pub asset_bytes: usize,
    /// Largest JSON document.
    pub json_bytes: usize,
    /// Largest texture side.
    pub texture_side: u32,
    /// Largest decoded texture buffer.
    pub decoded_bytes: usize,
    /// Sum of decoded CPU image buffers in one scene.
    pub scene_decoded_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            asset_bytes: 64 << 20,
            json_bytes: 4 << 20,
            texture_side: 16_384,
            decoded_bytes: 128 << 20,
            scene_decoded_bytes: 512 << 20,
        }
    }
}

/// One RGBA8 image level in encoded asset colors and top-to-bottom row order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// Straight-alpha RGBA8 pixels, four bytes per pixel.
    pub rgba: Vec<u8>,
}

/// Maximum number of prepared image layers, including script-created layers
/// (decision `scene/image-layers-max-512`).
pub const MAX_SCENE_IMAGES: usize = 512;

/// A CPU scene definition; images are stored before their LayerOutput consumers.
#[derive(Debug)]
pub struct Scene {
    /// Orthographic scene width.
    pub width: u32,
    /// Orthographic scene height.
    pub height: u32,
    /// Clear color, RGBA in encoded color space.
    pub clear_color: [f32; 4],
    /// Image layers and their effects. The loader appends optional hidden
    /// images after the initially visible images and their producers.
    pub images: Vec<SceneImage>,
    /// Timeline bindings sorted by image index, with at most one entry per image.
    pub property_animations: Vec<ImageAnimations>,
    /// Explicit source order; None retains legacy manually constructed order.
    pub draw_order: Option<Vec<SceneDraw>>,
    /// Additive sprite systems rendered after image layers.
    pub particles: Vec<ParticleSystem>,
    /// Source-qualified particle atlas pages/metadata, owned and charged once.
    pub particle_atlases: Vec<PreparedAtlas>,
    /// Authored sound objects; devices remain the live host's responsibility.
    pub sounds: Vec<SceneSound>,
    /// Owned pending property descriptions; parsing does not execute their source.
    pub property_modules: Vec<PropertyModule>,
    /// Optional LDR bloom over the completed scene before final output cover/crop.
    pub bloom: Option<BloomSettings>,
    /// Optional stateful image/static-text camera parallax.
    pub parallax: Option<CameraParallax>,
    /// Optional deterministic orthographic camera shake (port policy, not Windows parity).
    pub shake: Option<CameraShake>,
    /// Authored camera zoom about the scene centre, applied before output placement
    /// (decision `scene/camera-zoom-scene-centre`); one when the scene has none.
    pub camera_zoom: CameraZoom,
}

/// Static camera zoom about the scene centre: finite and in `[1, 16]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraZoom(f32);

impl CameraZoom {
    /// No zoom: the whole scene is visible.
    pub const ONE: Self = Self(1.0);

    /// Accepts a finite zoom in `[1, 16]`.
    pub fn new(zoom: f32) -> Option<Self> {
        (1.0..=16.0).contains(&zoom).then_some(Self(zoom))
    }

    /// Scale factor of the visible scene window; its extent is `1 / zoom` per axis.
    pub fn get(self) -> f32 {
        self.0
    }
}

/// Bounded port camera-shake controls; disabled settings are not resolved.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraShake {
    /// Maximum displacement per axis in authored scene pixels, in `[0, 64]`.
    pub amplitude: f32,
    /// Harmonic mixture in `[0, 1]`; zero is smooth fundamental motion.
    pub roughness: f32,
    /// Fundamental X rate in cycles per active second, in `[0, 64]`.
    pub speed: f32,
}

/// Bounded authored camera settings, resolved once before renderer preparation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraParallax {
    /// Finite target amount in `[0, 64]`; authored default is one.
    pub amount: f32,
    /// Finite one-pole rate in `[0, 64]`, not a time constant; default is zero.
    /// Zero selects immediate response on a positive active-time interval.
    pub delay: f32,
    /// Finite signed pointer influence in `[-64, 64]`; negative reverses motion.
    /// The authored default is one.
    pub mouse_influence: f32,
}

/// Global LDR postprocess parameters; disabled scenes allocate no bloom resources.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BloomSettings {
    /// Finite extraction strength in `[0, 64]`; the pinned parser default is zero.
    pub strength: f32,
    /// Finite maximum-channel cutoff in `[0, 1]`; the pinned parser default is zero.
    pub threshold: f32,
}

/// Supported fixed-function image blending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlendMode {
    /// Replace destination pixels.
    Opaque,
    /// Straight-alpha source-over.
    Translucent,
    /// Source-alpha weighted addition.
    Additive,
}

/// One image layer in bottom-left scene coordinates, with center origin and radian angles.
#[derive(Debug)]
pub struct SceneImage {
    /// Owned decoded pixels or a CPU-prepared authored base material.
    pub source: ImageSource,
    /// Whether the image's quad is visible before the first live update.
    pub initially_visible: bool,
    /// Center position in scene coordinates.
    pub origin: [f32; 3],
    /// Origin of the layer's topmost parent, or its own before its alignment or
    /// text offset. Camera parallax measures the layer's position here.
    pub pivot: [f32; 2],
    /// Per-axis camera depth of the topmost parent in `[-64, 64]`; zero keeps
    /// that world axis stationary.
    pub parallax_depth: [f32; 2],
    /// Drawn by the perspective camera in the z = 0 plane. It projects as
    /// orthographic and stays fixed under camera shake (decision `scene/perspective-planar-as-ortho`).
    pub perspective: bool,
    /// Full unscaled quad size.
    pub size: [f32; 2],
    /// Per-axis scale.
    pub scale: [f32; 3],
    /// Euler angles in radians.
    pub angles: [f32; 3],
    /// Vertex color multiplier.
    pub color: [f32; 4],
    /// Final compositing mode.
    pub blend_mode: BlendMode,
    /// Nonzero Wallpaper Engine `ApplyBlending` mode for the scene composite.
    /// `None` uses the material's ordinary blend mode. With a mode set, an
    /// authored base defers object RGB and opacity to this composite.
    pub color_blend_mode: Option<u32>,
    /// Ordered image postprocessing operations.
    pub effects: Vec<ImageEffect>,
    /// Skinned puppet mesh replacing the quad at final compositing; effects
    /// still run on the flat layer first.
    pub puppet: Option<ImagePuppet>,
    /// Static mesh for final compositing. Mutually exclusive with the skinned puppet.
    pub mesh: Option<ImageMesh>,
}

/// Indexed triangles over a flat image's final effect output.
#[derive(Debug)]
pub struct ImageMesh {
    /// Center-relative XY in fractions of the layer size, Y up, each axis in `[-0.5, 0.5]`.
    pub local: Vec<[f32; 2]>,
    /// Per-vertex UV in `[0, 1]`, with V increasing down the texture.
    pub uv: Vec<[f32; 2]>,
    /// Consecutive triples of indices into both vertex streams.
    pub indices: Vec<u16>,
}

/// The first source of an image's ordered local pass chain; no placeholder texture.
#[derive(Debug)]
pub enum ImageSource {
    /// Decoded RGBA8 source level.
    Texture(DecodedImage),
    /// One-mip imported canvas, sampled using the host's active animation clock.
    Raw(RawImageSource),
    /// Native TEX mip zero in `copy.texels` layout with its logical extent
    /// and sampling policy. Sources with matching extents and no extra mips
    /// can feed the layer directly.
    TextureWithInfo {
        image: MaterialLevel,
        copy: SourceCopy,
    },
    /// Local raw-RGBA base target; authored builtins supply object color and final
    /// compositing uses identity color with the image's deferred base blend.
    AuthoredBase(Box<AuthoredPass>),
    /// One-mip canvas of the binding's logical extent whose frames the host
    /// decodes from the scene video out of process and hands to the renderer.
    Video(VideoTextureBinding),
}

impl ImageSource {
    /// Returns the source's actual mip-zero or authored output extent.
    pub fn extent(&self) -> [u32; 2] {
        match self {
            Self::Texture(texture) => [texture.width, texture.height],
            Self::TextureWithInfo { image, .. } => [image.width, image.height],
            Self::Raw(source) => source.extent(),
            Self::AuthoredBase(pass) => pass.output_extent,
            Self::Video(binding) => binding.extent(),
        }
    }

    /// Borrows the decoded RGBA8 image from the `Texture` variant.
    pub fn as_texture(&self) -> Option<&DecodedImage> {
        match self {
            Self::Texture(texture) => Some(texture),
            Self::TextureWithInfo { .. }
            | Self::Raw(_)
            | Self::AuthoredBase(_)
            | Self::Video(_) => None,
        }
    }
}

/// Ordered native or explicitly worker-prepared authored image passes.
#[derive(Debug, Clone)]
pub enum ImageEffect {
    /// First effect of a text layer with `copybackground`: the glyphs drawn in
    /// the layer's colour over the scene behind the layer, keeping only the
    /// glyph coverage in alpha (decision `text/copy-background-before-effects`).
    /// The colour is spent here; the final composite does not tint again.
    CopyBackground,
    /// Ordered typed history copy; does not consume a material override.
    LocalCopy(LocalTargetCopy),
    /// Owned linked authored program, boxed to keep every native effect small.
    AuthoredPass(Box<AuthoredPass>),
    /// Animated threshold, radial cast, separable blur, and combine.
    Godrays(Godrays),
    /// A color blend, optionally addressed by a typed property slot.
    Tint(Tint),
    /// Masked pulse driven by the authored stereo audio response.
    AudioPulse(AudioPulse),
    /// Two scrolling normal maps displace the authored masked water region.
    WaterRipple(WaterRipple),
}

impl ImageEffect {
    /// Whether this effect reads the engine audio spectrum each frame.
    pub fn reads_audio_spectrum(&self) -> bool {
        match self {
            Self::AudioPulse(_) => true,
            Self::AuthoredPass(pass) => pass_reads_audio(pass),
            Self::CopyBackground
            | Self::LocalCopy(_)
            | Self::Godrays(_)
            | Self::Tint(_)
            | Self::WaterRipple(_) => false,
        }
    }
}

/// Whether an authored pass has a spectrum uniform the renderer writes.
fn pass_reads_audio(pass: &AuthoredPass) -> bool {
    pass.uniforms
        .iter()
        .any(|uniform| !uniform.audio_spectrum.is_empty())
}

impl Scene {
    /// Number of image properties and authored constants with validated timelines.
    pub fn property_animation_count(&self) -> usize {
        let layer_properties: usize = self
            .property_animations
            .iter()
            .map(|binding| binding.animations.properties.len())
            .sum();
        layer_properties
            + self
                .authored_passes()
                .map(|pass| {
                    pass.uniforms
                        .iter()
                        .flat_map(|uniform| &uniform.animated)
                        .map(|field| field.key.as_str())
                        .collect::<std::collections::BTreeSet<_>>()
                        .len()
                })
                .sum::<usize>()
    }

    /// First material constant whose uniform a SceneScript drives
    /// (`constant_script`); only the live script host can write it.
    pub fn script_constant(&self) -> Option<&ScriptedUniform> {
        self.authored_passes()
            .flat_map(|pass| &pass.uniforms)
            .flat_map(|uniform| &uniform.scripted)
            .next()
    }

    fn authored_passes(&self) -> impl Iterator<Item = &AuthoredPass> {
        self.images.iter().flat_map(|image| {
            let base = match &image.source {
                ImageSource::AuthoredBase(pass) => Some(pass.as_ref()),
                _ => None,
            };
            base.into_iter()
                .chain(image.effects.iter().filter_map(|effect| match effect {
                    ImageEffect::AuthoredPass(pass) => Some(pass.as_ref()),
                    _ => None,
                }))
        })
    }

    /// The distinct video textures the images bind, as image sources or
    /// authored pass textures, in ascending id order.
    pub fn video_textures(&self) -> Vec<Arc<SceneVideoTexture>> {
        let sources = self.images.iter().filter_map(|image| match &image.source {
            ImageSource::Video(binding) => Some(binding),
            _ => None,
        });
        let passes = self
            .authored_passes()
            .flat_map(|pass| pass.textures.values())
            .filter_map(|texture| match texture {
                PassTexture::Video(binding) => Some(binding),
                _ => None,
            });
        sources
            .chain(passes)
            .map(|binding| (binding.id(), &binding.texture))
            .collect::<std::collections::BTreeMap<_, _>>()
            .into_values()
            .cloned()
            .collect()
    }

    /// Whether a prepared material can display the given media thumbnail.
    pub fn uses_media_thumbnail(&self, kind: MediaThumbnailKind) -> bool {
        self.authored_passes()
            .any(|pass| pass.media_thumbnails.values().any(|&slot| slot == kind))
    }

    /// Whether any prepared part consumes the engine audio spectrum: an
    /// image's authored base material or effect, or a particle system (or
    /// an event child) whose emission follows the sound. The renderer feeds
    /// the spectrum to all of them; hosts without an audio source supply
    /// silence (all-zero bands). Scripts are not part of the scene: a
    /// SceneScript reads the spectrum through `engine.registerAudioBuffers`
    /// (see [`crate::SceneScriptPlan::reads_audio_buffers`]).
    pub fn reads_audio_spectrum(&self) -> bool {
        fn particle(system: &ParticleSystem) -> bool {
            system.audio_emission.is_some()
                || system.operators_read_audio()
                || system
                    .event_children
                    .iter()
                    .flat_map(|child| &child.systems)
                    .any(particle)
        }
        self.images.iter().any(|image| {
            matches!(&image.source, ImageSource::AuthoredBase(pass) if pass_reads_audio(pass))
                || image.effects.iter().any(ImageEffect::reads_audio_spectrum)
        }) || self.particles.iter().any(particle)
    }
}

/// Parameters for the supported godrays effect.
#[derive(Debug, Clone)]
pub struct Godrays {
    /// Optional authored red-channel source mask.
    pub mask: Option<Arc<DecodedImage>>,
    /// Fixed UV cast vector for directional rays; absent selects radial center.
    pub direction: Option<[f32; 2]>,
    /// Repeating cloud noise texture.
    pub noise: Arc<DecodedImage>,
    /// Mixing amount for cloud noise.
    pub noise_amount: f32,
    /// Repeating UV scale.
    pub noise_scale: f32,
    /// Alpha smoothstep half-width.
    pub noise_smoothness: f32,
    /// Scroll speed in scene seconds.
    pub noise_speed: f32,
    /// Luminance threshold.
    pub threshold: f32,
    /// Ray center in texture UV coordinates.
    pub center: [f32; 2],
    /// RGB multiplier for rays.
    pub color: [f32; 3],
    /// Ray intensity.
    pub intensity: f32,
    /// Relative radial sample distance.
    pub length: f32,
    /// Gaussian texel spacing.
    pub blur_scale: [f32; 2],
    /// Radial sample count, 30 or 50.
    pub samples: u32,
    /// Gaussian kernel selector, 0=13, 1=7, 2=3 taps.
    pub kernel: u32,
    /// Wallpaper Engine combine mode, currently screen (7).
    pub blend_mode: u32,
}

/// An active Tint mask with shared immutable pixels.
#[derive(Debug, Clone)]
pub enum TintMaskSource {
    /// Actual uploaded TEX levels, logical extent and sampler flags.
    Asset(Arc<MaterialTexture>),
    /// One-mip imported canvas with explicit sampling and active-clock frames.
    Raw(RawImageSource),
}

/// The two known shader versions differ only in their active mask weighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TintMaskAmount {
    /// Old package source: the sampled mask replaces the authored alpha.
    ReplaceAlpha,
    /// Current shared source: the sampled mask multiplies the authored alpha.
    MultiplyAlpha,
}

/// Prepared active slot-one resource and its source-identified weighting.
#[derive(Debug, Clone)]
pub struct TintMask {
    /// Owned mask pixels and sampling; never an implicit previous target.
    pub source: TintMaskSource,
    /// Selected only after the known vertex/fragment identity checks.
    pub amount: TintMaskAmount,
}

/// Tint values, optionally addressed by a host-owned property module.
#[derive(Debug, Clone)]
pub struct Tint {
    /// None for MASK0 or a disabled effect; no auxiliary resource is retained.
    pub mask: Option<TintMask>,
    /// Blend opacity.
    pub alpha: f32,
    /// Effective initial RGB; renderer receives committed replacements from the host.
    pub color: [f32; 3],
    /// Opaque content slot; never a prepared GPU-pass index.
    pub slot: Option<Vec3Slot>,
    /// Resolved visibility property.
    pub enabled: bool,
    /// Wallpaper Engine `ApplyBlending` mode, one of [`Tint::BLEND_MODES`].
    pub blend_mode: u32,
}

impl Tint {
    /// All `common_blending.h` modes, including native Tint's normal mode 0.
    pub const BLEND_MODES: &[u32] = &[
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
        25, 26, 27, 28, 29, 30, 31, 32,
    ];
}

/// How a sprite renderer turns each quad (`renderer.orientation`, decision
/// `particles/sprite-orientation`). `world` is the renderer's Worldspace
/// (`renderer.flags` bit 0): the sprites no longer turn with the system.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParticleOrientation {
    /// `screen` (default): facing the viewer, turned in the screen plane as
    /// the system is.
    Screen { world: bool },
    /// `upright` about this axis of the system: the sprite's up is the axis,
    /// its right is the view right made orthogonal to it.
    Upright { axis: [f32; 3] },
    /// `upright` with Worldspace, which has no axis: the scene's up.
    UprightInScene,
    /// `fixed`: the sprite's normal is `axis`; its up is the view up made
    /// orthogonal to it.
    Fixed { axis: [f32; 3], world: bool },
}

/// Right, up and forward (towards the viewer) unit vectors of a sprite.
pub type SpriteBasis = [[f32; 3]; 3];

impl ParticleOrientation {
    /// The basis `upright` and `fixed` define, in the scene (`true`) or in the
    /// system's own frame; `None` for `screen`, which depends on the system.
    #[must_use]
    pub fn basis(self) -> Option<(SpriteBasis, bool)> {
        fn unit(v: [f32; 3]) -> Option<[f32; 3]> {
            let length = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
            (length.is_finite() && length > 1e-6).then(|| v.map(|c| c / length))
        }
        fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
            [
                a[1] * b[2] - a[2] * b[1],
                a[2] * b[0] - a[0] * b[2],
                a[0] * b[1] - a[1] * b[0],
            ]
        }
        fn reject(v: [f32; 3], n: [f32; 3]) -> [f32; 3] {
            let d = v[0] * n[0] + v[1] * n[1] + v[2] * n[2];
            [v[0] - d * n[0], v[1] - d * n[1], v[2] - d * n[2]]
        }
        const RIGHT: [f32; 3] = [1., 0., 0.];
        const UP: [f32; 3] = [0., 1., 0.];
        const FORWARD: [f32; 3] = [0., 0., 1.];
        let upright = |axis| {
            let up = unit(axis).unwrap_or(UP);
            let right = unit(reject(RIGHT, up))
                .or_else(|| unit(cross(up, FORWARD)))
                .unwrap_or(RIGHT);
            [right, up, cross(right, up)]
        };
        match self {
            Self::Screen { .. } => None,
            Self::Upright { axis } => Some((upright(axis), false)),
            Self::UprightInScene => Some((upright(UP), true)),
            Self::Fixed { axis, world } => {
                let forward = unit(axis).unwrap_or(FORWARD);
                let up = unit(reject(UP, forward))
                    .or_else(|| unit(cross(forward, RIGHT)))
                    .unwrap_or(UP);
                Some(([cross(up, forward), up, forward], world))
            }
        }
    }
}

/// Bounded sprite system with explicit additive or translucent materials.
#[derive(Debug)]
pub struct ParticleSystem {
    /// Explicit material sprite blend; no inferred premultiplication stage.
    pub blend: ParticleBlend,
    /// Optional screen refraction from a snapshot taken before this whole system.
    pub refraction: Option<ParticleRefraction>,
    /// Optional centered velocity-aligned SpriteTrail quad; no path history.
    pub trail: Option<ParticleTrail>,
    /// Optional rope/ropetrail ribbon instead of one sprite per particle.
    pub rope: Option<ParticleRope>,
    /// Sprite renderer orientation basis (decision `particles/sprite-orientation`).
    pub orientation: ParticleOrientation,
    /// Optional angular dynamics; absence leaves initial rotation fixed.
    pub angular_motion: Option<ParticleAngularMotion>,
    /// Projection and spawn distribution; false uses an orthographic annulus.
    pub perspective: bool,
    /// Initial local XYZ rotation ranges in radians.
    pub rotation_min: [f32; 3],
    /// Initial local XYZ rotation ranges in radians.
    pub rotation_max: [f32; 3],
    /// Static sprite pixels or an index in this Scene's particle atlas arena.
    pub texture: ParticleTexture,
    /// Composed local-to-centered-scene affine placement, including static ancestors.
    pub placement: ParticlePlacement,
    /// Perspective vertical field of view in radians.
    pub perspective_fov: f32,
    /// Positive near clipping plane.
    pub near_z: f32,
    /// Far clipping plane greater than the near plane.
    pub far_z: f32,
    /// Live slots: `maxcount`; above [`PARTICLE_MAX_CAPACITY`] it is
    /// reduced to the steady-state bound of the emission (`ceil(rate * max
    /// lifetime) + 2`, or the burst) and must then fit the limit.
    pub max_count: u32,
    /// Emissions per second of the system's own clock, after the instance count.
    pub rate: f32,
    /// Speed of the clock of the system and its event children: birth, life,
    /// motion and operators (decision `particles/instance-rate-is-playback`).
    pub playback_rate: f32,
    /// Finite instantaneous emission at event-child system creation; otherwise continuous.
    pub emission_burst: Option<u32>,
    /// Continuous rate scaled by the live audio response; silence emits nothing.
    pub audio_emission: Option<ParticleAudioResponse>,
    /// Authored-order natural-death children with independently owned finite lifetimes.
    pub event_children: Vec<ParticleEventChild>,
    /// Atlas playback speed only; zero freezes frame zero, default one.
    pub sequence_multiplier: f32,
    /// `animationmode: randomframe`: each particle keeps one seeded atlas frame.
    pub random_frame: bool,
    /// Smooth sequence frame transitions unless the system disables them.
    pub frame_blend: bool,
    /// Initial simulation age in seconds of the system's own clock.
    pub start_time: f32,
    /// Initial velocity multiplier.
    pub speed: f32,
    /// Instance size multiplier.
    pub size_multiplier: f32,
    /// Instance RGB multiplier.
    pub color_multiplier: [f32; 3],
    /// Local emitter center.
    pub emitter_origin: [f32; 3],
    /// Local emission volume before directions and origin are applied.
    pub emitter_shape: ParticleEmitterShape,
    /// Sphere emitter radial speed range; `[0, 0]` adds no velocity and no draw.
    pub emitter_speed: [f32; 2],
    /// Authored control points and the operators that attract particles to them.
    pub control_points: ParticleControlPoints,
    /// Optional spawn sequence between two control points; replaces the
    /// emitter volume and origin for the spawn position only.
    pub sequence: Option<ParticleSequence>,
    /// Optional biased alpha initializer; absence preserves alpha one and the RNG stream.
    pub alpha: Option<ParticleAlpha>,
    /// Optional single normalized-lifetime multiplier of initialized RGB.
    pub color_change: Option<ParticleColorChange>,
    /// Optional single normalized-lifetime cosine opacity envelope.
    pub alpha_oscillation: Option<ParticleAlphaOscillation>,
    /// Optional single initialized-opacity assignment over normalized lifetime.
    pub alpha_change: Option<ParticleAlphaChange>,
    /// Assignment order of the single fade/change and single opacity oscillator.
    pub alpha_composition: ParticleAlphaComposition,
    /// Single birth-size oscillator; sizechange mixing is not admitted.
    pub size_oscillation: Option<ParticleSizeOscillation>,
    /// Finite nonnegative leaf opacity factor; absence in content resolves to one.
    /// Applied exactly once after sampled alpha and lifetime fade, without RNG draws.
    /// Values above one are legal: the UNORM target clamps the shaded fragment.
    pub alpha_multiplier: f32,
    /// Per-axis sphere direction scaling.
    pub directions: [f32; 3],
    /// Per-axis hemisphere sign constraint.
    pub sign: [f32; 3],
    /// Lifetime range in seconds.
    pub lifetime: [f32; 2],
    /// Finite lifetime-initializer bias in `(0, 1_000_000]`; one keeps the uniform draw.
    pub lifetime_exponent: f32,
    /// Size range in scene units.
    pub size: [f32; 2],
    /// Finite size-initializer bias in `(0, 1_000_000]`; one preserves the legacy uniform draw.
    /// Applied at the existing size RNG position, without an additional random draw.
    pub size_exponent: f32,
    /// At most 64 authored size changes in order; empty preserves immutable birth size.
    /// Each operator assigns birth size times its ramp, so the last operator wins.
    pub size_changes: Vec<ParticleSizeChange>,
    /// Lower velocity endpoints; authored endpoints need not be ordered.
    pub velocity_min: [f32; 3],
    /// Optional birth-only curl-field velocity; explicit approximate port profile.
    pub turbulent_velocity: Option<ParticleTurbulentVelocity>,
    /// Optional continuous curl acceleration, using the deterministic port time grid.
    pub turbulence: Option<ParticleTurbulence>,
    /// Upper velocity endpoints.
    pub velocity_max: [f32; 3],
    /// First random RGB endpoint, normalized from 0..255.
    pub color_min: [f32; 3],
    /// Second random RGB endpoint.
    pub color_max: [f32; 3],
    /// Acceleration in local scene units.
    pub gravity: [f32; 3],
    /// Signed linear velocity decay per second; zero preserves legacy motion.
    pub linear_drag: f32,
    /// Oscillation frequency range.
    pub oscillation_frequency: [f32; 2],
    /// Oscillation initial phase range.
    pub oscillation_phase: [f32; 2],
    /// Oscillation amplitude range.
    pub oscillation_scale: [f32; 2],
    /// Per-axis oscillation mask.
    pub oscillation_mask: [f32; 3],
    /// Fraction of lifetime used for fade-in.
    pub fade_in: f32,
    /// Lifetime fraction at which fade-out starts; one disables fade-out.
    pub fade_out: f32,
}

/// Bounded ordinary sprite material modes, independent of simulation/atlas timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParticleBlend {
    /// Existing straight-RGB additive law and OVER alpha are unchanged.
    Additive,
    /// Straight RGB source-over with conventional OVER alpha (port policy).
    Translucent,
}

/// Docs-based port policy: cosine envelope endpoints multiply initialized alpha.
/// Frequency is cycles per effective lifetime; phase is authored radians, without
/// an added turn. Random scale/operator blending/Windows parity are not inferred.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleAlphaOscillation {
    pub frequency: [f32; 2],
    pub scale: [f32; 2],
    pub phase: [f32; 2],
}
impl ParticleAlphaOscillation {
    /// Shared loader/renderer admission for directly constructed untrusted DTOs.
    pub fn is_valid(self) -> bool {
        self.frequency
            .iter()
            .all(|value| value.is_finite() && (0. ..=1024.).contains(value))
            && self.frequency[0] <= self.frequency[1]
            && self
                .scale
                .iter()
                .all(|value| value.is_finite() && (0. ..=1.).contains(value))
            && self.scale[0] <= self.scale[1]
            && self
                .phase
                .iter()
                .all(|value| value.is_finite() && value.abs() <= 1_000_000.)
            && self.phase[0] <= self.phase[1]
    }
}

/// Supported assignment order; reverse fade deliberately overwrites oscillation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParticleAlphaComposition {
    FadeThenOscillation,
    OscillationThenFade,
    ChangeThenOscillation,
    OscillationThenChange,
}

/// Linear normalized-lifetime envelope assigned from initialized alpha, without RNG.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleAlphaChange {
    pub time: [f32; 2],
    pub value: [f32; 2],
}
impl ParticleAlphaChange {
    pub fn is_valid(self) -> bool {
        self.time
            .into_iter()
            .chain(self.value)
            .all(|v| v.is_finite() && (0. ..=1.).contains(&v))
            && self.time[0] <= self.time[1]
    }
}

/// Refraction of `genericparticle`: XY from the normal's AG, displacement mask from R.
#[derive(Debug)]
pub struct ParticleRefraction {
    pub normal: ParticleNormal,
    /// Normalized-screen UV displacement, multiplied by mask and particle alpha.
    pub amount: f32,
}

/// Spectrum channels that drive a particle system (`audioprocessingmode` 1/2/3,
/// the `audioprocessingoptions` combo of `pulse`). Stereo is the mean of both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParticleAudioChannels {
    Left,
    Right,
    Stereo,
}

/// How loud the selected bands of one channel are together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParticleAudioLevel {
    /// The loudest of them, as emitters listen.
    Loudest,
    /// Their mean, as `effects/pulse` listens.
    Mean,
}

impl ParticleAudioLevel {
    fn of(self, bands: &[f32]) -> f32 {
        match self {
            Self::Loudest => bands.iter().copied().fold(0., f32::max),
            Self::Mean => bands.iter().sum::<f32>() / bands.len() as f32,
        }
    }
}

/// Emitter rate or operator strength scaled by the sound (decision
/// `particles/sound-emitter-loudest-band`): the level of the selected 16-band
/// spectrum bands (inclusive), then `smoothstep(bounds)`, then
/// `saturate(pow(·, exponent))`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleAudioResponse {
    pub channels: ParticleAudioChannels,
    /// First and last band, `0 <= first <= last <= 15`.
    pub bands: [u32; 2],
    pub level: ParticleAudioLevel,
    /// Strictly increasing smoothstep edges.
    pub bounds: [f32; 2],
    pub exponent: f32,
}
impl ParticleAudioResponse {
    /// Shared loader/renderer admission for directly constructed DTOs.
    pub fn is_valid(self) -> bool {
        self.bands[0] <= self.bands[1]
            && self.bands[1] < 16
            && self
                .bounds
                .iter()
                .all(|v| v.is_finite() && v.abs() <= 1_000.)
            && self.bounds[0] < self.bounds[1]
            && self.exponent.is_finite()
            && (0. ..=64.).contains(&self.exponent)
    }

    /// Response in `0..=1` for one `[left, right]` 16-band spectrum frame.
    pub fn response(self, spectrum: &[[f32; 16]; 2]) -> f32 {
        let bands = self.bands[0] as usize..=self.bands[1] as usize;
        let [left, right] = spectrum.map(|channel| self.level.of(&channel[bands.clone()]));
        let level = match self.channels {
            ParticleAudioChannels::Left => left,
            ParticleAudioChannels::Right => right,
            ParticleAudioChannels::Stereo => (left + right) / 2.,
        };
        let t = ((level - self.bounds[0]) / (self.bounds[1] - self.bounds[0])).clamp(0., 1.);
        let eased = t * t * (3. - 2. * t);
        let response = eased.powf(self.exponent);
        if response.is_finite() {
            response.clamp(0., 1.)
        } else {
            0.
        }
    }
}

/// A static normal map expanded to RGBA8 with X in alpha, Y in green and the
/// displacement mask in red.
#[derive(Debug)]
pub struct ParticleNormalMap {
    pub texture: MaterialTexture,
    pub encoding: NormalEncoding,
}

/// How the engine's `DecompressNormalWithMask` centres the stored X, which
/// depends on the TEX format of the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormalEncoding {
    Uncompressed,
    /// ETC, BC1-BC3: X is biased so that the block-compressed grey decodes near zero.
    BlockCompressed,
}

impl NormalEncoding {
    /// Subtracted from twice the stored X.
    #[must_use]
    pub fn x_bias(self) -> f32 {
        match self {
            Self::Uncompressed => 1.,
            Self::BlockCompressed => 0.965,
        }
    }
}

/// Refraction normal source, sampled at the sprite's own texture coordinates.
#[derive(Debug)]
pub enum ParticleNormal {
    /// Static map. A material without a normal slot gets a 1x1 map with a zero
    /// displacement mask (decision `particles/refraction-atlas-no-normal`).
    Texture(ParticleNormalMap),
    /// Atlas with the albedo atlas's exact pages and frame grid, so every frame
    /// UV addresses the matching normal frame (decision `particles/refraction-atlas-no-normal`).
    Atlas(AtlasId),
}

/// Ribbon renderers, drawn as textured segments along a polyline of particles.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParticleRope {
    /// `rope`: one ribbon through all living particles in birth order, with
    /// `subdivision` Catmull-Rom steps per pair (0 and 1 draw straight pairs).
    Chain { subdivision: u32 },
    /// `ropetrail`: per particle, a ribbon through its own positions over the
    /// last `length` seconds of its life, sampled at `segments` steps.
    Trail { length: f32, segments: u32 },
}
impl ParticleRope {
    /// Upper bound of drawn segments per system; bounds GPU instance memory.
    pub const MAX_SEGMENTS: u64 = 65_536;
    /// Maximum Catmull-Rom subdivision of one chain pair.
    pub const MAX_SUBDIVISION: u32 = 16;
    /// Maximum history samples of one trail.
    pub const MAX_TRAIL_SEGMENTS: u32 = 32;

    /// Segment instances needed for `capacity` particles.
    pub fn segments(self, capacity: u32) -> u64 {
        match self {
            Self::Chain { subdivision } => {
                u64::from(capacity.saturating_sub(1)).max(1) * u64::from(subdivision.max(1))
            }
            Self::Trail { segments, .. } => u64::from(capacity) * u64::from(segments),
        }
    }
}

/// `mapsequencebetweencontrolpoints`: the n-th admitted particle spawns at
/// step `n mod count` (or a mirrored ping-pong) of the segment between two
/// control points; positions are in emitter-origin units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleSequence {
    pub start: [f32; 3],
    pub end: [f32; 3],
    /// Steps on the segment, in `2..=1024`.
    pub count: u32,
    /// `limitbehavior: mirror` walks back and forth instead of restarting.
    pub mirror: bool,
}
impl ParticleSequence {
    /// Fraction along the segment of the particle admitted as `index` (0-based).
    pub fn fraction(self, index: u64) -> f32 {
        let last = u64::from(self.count.max(2) - 1);
        let step = if self.mirror {
            let phase = index % (2 * last);
            if phase <= last {
                phase
            } else {
                2 * last - phase
            }
        } else {
            index % (last + 1)
        };
        step as f32 / last as f32
    }
}

/// Number of addressable control points of one particle system.
pub const PARTICLE_CONTROL_POINTS: usize = 8;

/// Upper bound of [`ParticleSystem::max_count`] after the live-capacity
/// reduction (and of an event child's burst); larger systems are refused as
/// unsupported, not invalid. Shared by the loader and the renderer.
pub const PARTICLE_MAX_CAPACITY: u32 = 32_768;

/// Upper bound of [`ParticleSystem::rate`] (effective emissions per second);
/// a larger finite rate is unsupported, a negative or non-finite one invalid.
pub const PARTICLE_MAX_RATE: f32 = 100_000.;

/// Upper bound of [`ParticleSystem::playback_rate`]: the fixed simulation steps
/// of one frame grow with it.
pub const PARTICLE_MAX_PLAYBACK_RATE: f32 = 64.;

/// Upper bound of the authored prewarm in seconds of the scene clock.
pub const PARTICLE_MAX_PREWARM: f32 = 120.;

/// Upper bound of the summed [`ParticleSystem::max_count`] of a scene's
/// top-level systems (layers and their static children): with
/// [`PARTICLE_MAX_CAPACITY`] raised, this keeps a scene's live slots, instance
/// memory and per-frame simulation work where the old 16 × 16384 profile was.
pub const PARTICLE_MAX_SCENE_SLOTS: u64 = 262_144;

/// Upper bound of the expanded event graph's particle slots (every concurrent
/// child slot times its capacity, plus the top-level systems).
pub const PARTICLE_MAX_EVENT_SLOTS: u64 = 1_048_576;

/// Resolved control point definitions and their authored attraction operators.
#[derive(Debug, Default)]
pub struct ParticleControlPoints {
    /// Absent authored entries are zero local points.
    pub points: [ParticleControlPoint; PARTICLE_CONTROL_POINTS],
    /// Attraction operators in authored order.
    pub attractions: Vec<ParticleControlPointAttract>,
    /// Vortex operators in authored order.
    pub vortices: Vec<ParticleVortex>,
}

/// `vortex` operator: spins particles about an axis through a control point.
/// Within `distance[0]` the tangential acceleration is `speed[0]`, beyond
/// `distance[1]` it is `speed[1]`, and it blends linearly in between.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleVortex {
    /// Centre in emitter-origin units (Y up).
    pub center: [f32; 3],
    /// Unit axis (Y up); a positive speed turns counterclockwise about it.
    pub axis: [f32; 3],
    /// Measure the distance from the axis instead of from the centre.
    pub infinite_axis: bool,
    pub distance: [f32; 2],
    pub speed: [f32; 2],
    /// Strength follows the sound; without sound the vortex does not turn.
    pub audio: Option<ParticleAudioResponse>,
}

impl ParticleVortex {
    /// Checks the numeric bounds of the operator.
    #[must_use]
    pub fn is_valid(self) -> bool {
        let bounded = |values: &[f32]| {
            values
                .iter()
                .all(|value| value.is_finite() && value.abs() <= 1_000_000.)
        };
        let length: f32 = self.axis.iter().map(|value| value * value).sum();
        bounded(&self.center)
            && bounded(&self.speed)
            && bounded(&self.distance)
            && self.distance[0] >= 0.
            && self.distance[1] >= 0.
            && (length - 1.).abs() < 1e-3
            && self.audio.is_none_or(ParticleAudioResponse::is_valid)
    }
}

impl ParticleSystem {
    /// Whether an operator of this system follows the sound.
    #[must_use]
    pub fn operators_read_audio(&self) -> bool {
        self.turbulence.is_some_and(|field| field.audio.is_some())
            || self
                .control_points
                .vortices
                .iter()
                .any(|vortex| vortex.audio.is_some())
    }
}

/// One authored control point, resolved once per layer (offsets, flags, overrides).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ParticleControlPoint {
    /// Authored offset in emitter-origin units (local) or scene units (worldspace or pointer).
    pub offset: [f32; 3],
    /// Follows the pointer when flag bit 1 or `locktopointer` is set.
    /// [`crate::scene_reads_pointer`] counts this point so the scene runs
    /// outside Shared and receives pointer input when enabled (decision `shared/auto-topology`).
    /// The point becomes available to attraction at the first pointer observation
    /// (decision `particles/locktopointer-control-point`).
    pub follows_pointer: bool,
    /// Flag bit 2 treats a static point's offset as a scene pixel position.
    pub worldspace: bool,
}

/// Continuous radial force centered on a pointer-linked control point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleControlPointAttract {
    /// Index into the system's eight control points.
    pub control_point: usize,
    /// Offset from the point in local simulation axes (Y up).
    pub origin: [f32; 3],
    /// Signed acceleration. Positive values attract, and negative values repel.
    pub scale: f32,
    /// Distance at which the force, strongest at the point, has faded to nothing.
    pub threshold: f32,
    /// Whether this operator precedes the first authored `movement` operator.
    /// False applies the force after movement, including when none was authored.
    pub before_movement: bool,
}

impl ParticleControlPointAttract {
    /// Checks the index and numeric bounds of the operator.
    pub fn is_valid(self) -> bool {
        self.control_point < PARTICLE_CONTROL_POINTS
            && self
                .origin
                .into_iter()
                .all(|value| value.is_finite() && value.abs() <= 1_000_000.)
            && (-1_000_000. ..=1_000_000.).contains(&self.scale)
            && (0. ..=1_000_000.).contains(&self.threshold)
    }
}

/// Scalar stretch profile, applied to longitudinal sprite size only.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleTrail {
    pub length: f32,
    pub min_length: f32,
    pub max_length: f32,
}
impl ParticleTrail {
    pub fn is_valid(self) -> bool {
        [self.length, self.min_length, self.max_length]
            .into_iter()
            .all(|v| v.is_finite() && (0. ..=1_000_000.).contains(&v))
            && self.min_length <= self.max_length
    }
}

/// Bounded continuous field; distinct from the birth-only velocity initializer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleTurbulence {
    pub speed: [f32; 2],
    pub phase: [f32; 2],
    pub scale: f32,
    pub time_scale: f32,
    pub mask: [f32; 3],
    /// Strength follows the sound; without sound the field does not act.
    pub audio: Option<ParticleAudioResponse>,
}
impl ParticleTurbulence {
    pub fn is_valid(self) -> bool {
        self.speed
            .into_iter()
            .all(|v| v.is_finite() && (0. ..=1_000_000.).contains(&v))
            && self.speed[0] <= self.speed[1]
            && self
                .phase
                .into_iter()
                .all(|v| v.is_finite() && v.abs() <= 1024.)
            && self.phase[0] <= self.phase[1]
            && self.scale.is_finite()
            && (0. ..=1_000_000.).contains(&self.scale)
            && self.time_scale.is_finite()
            && self.time_scale.abs() <= 1_000_000.
            && self
                .mask
                .into_iter()
                .all(|v| v.is_finite() && (0. ..=1.).contains(&v))
            && self.audio.is_none_or(ParticleAudioResponse::is_valid)
    }
}

/// Lifetime-normalized multiplier of immutable initialized size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleSizeOscillation {
    pub frequency: [f32; 2],
    pub scale: [f32; 2],
    pub phase: [f32; 2],
}
impl ParticleSizeOscillation {
    pub fn is_valid(self) -> bool {
        self.frequency
            .iter()
            .all(|v| v.is_finite() && (0. ..=1024.).contains(v))
            && self.frequency[0] <= self.frequency[1]
            && self
                .scale
                .iter()
                .all(|v| v.is_finite() && (0. ..=1_000_000.).contains(v))
            && self.scale[0] <= self.scale[1]
            && self
                .phase
                .iter()
                .all(|v| v.is_finite() && v.abs() <= 1_000_000.)
            && self.phase[0] <= self.phase[1]
    }
}

/// Parent particle event that spawns an event child system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParticleEventTrigger {
    /// `eventdeath`: at the exact natural end of the parent's lifetime.
    Death,
    /// `eventspawn`: at the parent's birth, at its birth position.
    Spawn,
    /// `eventfollow`: at the parent's birth; the child system then moves with
    /// the living parent and stays at its final position after its death.
    Follow,
}

/// One event child record; max_count counts concurrent child SYSTEMS.
/// Systems retain static DFS order and their composed authored placement.
#[derive(Debug)]
pub struct ParticleEventChild {
    pub trigger: ParticleEventTrigger,
    pub probability: f32,
    pub max_count: u32,
    pub systems: Vec<ParticleSystem>,
}

/// Birth-only approximate Perlin curl-field velocity, not exact WE trajectories.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleTurbulentVelocity {
    pub speed: [f32; 2],
    pub scale: f32,
    pub offset: f32,
    pub forward: [f32; 3],
    pub right: [f32; 3],
    pub time_scale: f32,
    pub phase: [f32; 2],
}
impl ParticleTurbulentVelocity {
    pub fn is_valid(self) -> bool {
        self.speed
            .iter()
            .all(|v| v.is_finite() && (0. ..=1_000_000.).contains(v))
            && self.speed[0] <= self.speed[1]
            && self.scale.is_finite()
            && (0. ..=2.).contains(&self.scale)
            && self.offset.is_finite()
            && self.offset.abs() <= 1_000_000.
            && self.time_scale.is_finite()
            && self.time_scale.abs() <= 1_000_000.
            && self.phase.iter().all(|v| v.is_finite() && v.abs() <= 1024.)
            && self.phase[0] <= self.phase[1]
            && [&self.forward, &self.right].into_iter().all(|axis| {
                axis.iter().all(|v| v.is_finite() && v.abs() <= 1_000_000.)
                    && axis.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() > 1e-8
            })
    }
}

/// Componentwise linear multiplier of initialized RGB over normalized lifetime.
/// Equal time endpoints select the start value at equality, end strictly after.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleColorChange {
    pub start_time: f32,
    pub end_time: f32,
    pub start_value: [f32; 3],
    pub end_value: [f32; 3],
}
impl ParticleColorChange {
    pub fn is_valid(self) -> bool {
        self.start_time.is_finite()
            && self.end_time.is_finite()
            && (0. ..=1.).contains(&self.start_time)
            && (self.start_time..=1.).contains(&self.end_time)
            && self
                .start_value
                .iter()
                .chain(&self.end_value)
                .all(|value| value.is_finite() && (0. ..=1.).contains(value))
    }
}

/// One clamped linear scale assignment over normalized particle lifetime.
///
/// Scale endpoints are finite and in `[0, 1_000_000]`. Time endpoints obey
/// `0 <= start_time <= end_time <= 1`; equal times use the start value at equality
/// and the end value immediately afterward. A zero scale does not kill a particle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleSizeChange {
    /// Normalized start time; the authored default is zero.
    pub start_time: f32,
    /// Normalized end time; the authored default is one.
    pub end_time: f32,
    /// Start scale in `[0, 1_000_000]`; the authored default is one.
    pub start_value: f32,
    /// End scale in `[0, 1_000_000]`; the authored default is zero.
    pub end_value: f32,
}

/// Constant local angular dynamics evaluated analytically at each particle's age.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleAngularMotion {
    /// First angular velocity endpoint in radians per second before instance speed.
    pub velocity_min: [f32; 3],
    /// Second angular velocity endpoint; endpoints need not be ordered.
    pub velocity_max: [f32; 3],
    /// Angular acceleration in radians per second squared before instance speed.
    pub acceleration: [f32; 3],
    /// Signed angular velocity decay per second, independent of instance speed.
    pub drag: f32,
}

/// Composed column-major affine placement from particle-local to centered scene coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticlePlacement {
    /// General Worldspace freezes the affine spawn basis; separate from renderer orientation.
    pub worldspace: bool,
    /// Top-level layer camera depth, inherited unchanged by its templates.
    /// Camera translation applies only to rendering, never particle simulation.
    pub parallax_depth: [f32; 2],
    /// Top-level layer origin, as in [`SceneImage::pivot`], inherited unchanged
    /// by its templates: camera parallax moves the layer as a whole.
    pub pivot: [f32; 2],
    /// Affine model matrix; its fourth row is `[0, 0, 0, 1]`.
    pub model: [[f32; 4]; 4],
}

impl ParticlePlacement {
    /// Maps a scene pixel point (top left, Y down) to the placement's local Y-up axes.
    ///
    /// The placement must be finite. Degenerate placements return `None`.
    pub fn scene_point_to_local(&self, point: [f64; 3], size: [u32; 2]) -> Option<[f64; 3]> {
        self.centered_point_to_local([
            point[0] - f64::from(size[0]) * 0.5,
            f64::from(size[1]) * 0.5 - point[1],
            point[2],
        ])
    }

    /// Inverts the affine model for a centered point expressed in the model's output axes.
    ///
    /// The placement must be finite. Degenerate placements return `None`.
    pub fn centered_point_to_local(&self, point: [f64; 3]) -> Option<[f64; 3]> {
        let m = self.model;
        let d: [f64; 3] = std::array::from_fn(|row| point[row] - f64::from(m[3][row]));
        let column = |c: usize| -> [f64; 3] { std::array::from_fn(|row| f64::from(m[c][row])) };
        let (a, b, c) = (column(0), column(1), column(2));
        let cross = |u: [f64; 3], v: [f64; 3]| {
            [
                u[1] * v[2] - u[2] * v[1],
                u[2] * v[0] - u[0] * v[2],
                u[0] * v[1] - u[1] * v[0],
            ]
        };
        let dot = |u: [f64; 3], v: [f64; 3]| u[0] * v[0] + u[1] * v[1] + u[2] * v[2];
        let determinant = dot(a, cross(b, c));
        if determinant.abs() < 1e-12 {
            return None;
        }
        Some([
            dot(d, cross(b, c)) / determinant,
            dot(d, cross(c, a)) / determinant,
            dot(d, cross(a, b)) / determinant,
        ])
    }
}

/// Local spawn shape with nonnegative distance endpoints in scene units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParticleEmitterShape {
    /// Spherical shell or orthographic annulus, selected by the projection flag.
    Sphere { distance: [f32; 2] },
    /// Independent signed distance magnitudes for each Cartesian axis.
    Box {
        distance_min: [f32; 3],
        distance_max: [f32; 3],
    },
}

/// Authored alpha distribution with endpoint order preserved before exponent bias.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleAlpha {
    /// First alpha endpoint in `[0, 1]`.
    pub min: f32,
    /// Second alpha endpoint in `[0, 1]`.
    pub max: f32,
    /// Strictly positive finite exponent applied to a uniform sample.
    pub exponent: f32,
}

/// Authored pulse effect using a bounded sixteen-band stereo spectrum.
#[derive(Debug, Clone)]
pub struct AudioPulse {
    /// Logical/storage UV scale of the mask, finite in `(0, 1]` per axis.
    pub mask_uv_scale: [f32; 2],
    /// Optional red-channel opacity mask.
    pub mask: Option<Arc<DecodedImage>>,
    /// Channel selector: one left, two right, three average.
    pub channel: u32,
    /// Inclusive frequency range within sixteen bands.
    pub frequencies: [usize; 2],
    /// Smoothstep audio bounds.
    pub bounds: [f32; 2],
    /// Exponent applied after smoothstep.
    pub exponent: f32,
    /// Response multiplier.
    pub amount: f32,
    /// Wallpaper Engine color blend selector.
    pub blend_mode: u32,
    /// Low and high color multipliers.
    pub tints: [[f32; 3]; 2],
    /// Whether audio modulates alpha.
    pub pulse_alpha: bool,
    /// Whether audio modulates RGB.
    pub pulse_color: bool,
}

/// Playback mode of an authored sound object (`playbackmode`; absent is
/// `Single`). These three are every mode of the local corpus (decision `audio/sound-layer-model`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SoundPlaybackMode {
    /// The tracks play in authored order and the list repeats; one track repeats.
    Loop,
    /// The tracks play once in authored order.
    Single,
    /// One randomly chosen stream plays, then a random `min_time..=max_time`
    /// delay passes before the next choice. The only multi-stream mode.
    Random,
}
/// One owned, bounded encoded audio range resolved through the scene namespace.
#[derive(Debug)]
pub struct SceneSoundAsset {
    /// Relative authored identity, retained for diagnostics.
    pub name: String,
    /// Owned encoded range, at most 128 MiB; payload reads belong to preparation.
    ///
    /// The selected scene admits at most 256 MiB across eight ranges, including
    /// start-silent sounds. No raw archive descriptor or payload clone is exposed.
    pub source: OwnedMediaRange,
}
/// A visible sound object the scene sound player plays from load,
/// independently owned from its visual layers. Its model is a
/// [`SoundLayer`] with the same `id`.
#[derive(Debug)]
pub struct SceneSound {
    /// Authored object id (`SoundLayer::id`).
    pub id: u64,
    /// Encoded streams in authored order.
    pub assets: Vec<SceneSoundAsset>,
    /// Authored linear gain, multiplied by the explicit host volume.
    pub volume: f32,
    /// Repetition policy for each stream.
    pub playback_mode: SoundPlaybackMode,
    /// Prevents autoplay; unsupported scripts cannot later trigger playback.
    pub start_silent: bool,
    /// Authored minimum delay between random tracks; unused by loop/single.
    pub min_time: f32,
    /// Authored maximum delay between random tracks; unused by loop/single.
    pub max_time: f32,
}

/// Authored water ripple effect without the optional specular variant.
#[derive(Debug, Clone)]
pub struct WaterRipple {
    /// Red-channel displacement mask.
    pub mask: Arc<DecodedImage>,
    /// Repeating RGB normal map.
    pub normal: Arc<DecodedImage>,
    /// Squared animation-speed control.
    pub animation_speed: f32,
    /// UV tiling scale.
    pub scale: f32,
    /// Squared scrolling-speed control.
    pub scroll_speed: f32,
    /// Scroll angle in radians.
    pub direction: f32,
    /// Vertical tiling ratio.
    pub ratio: f32,
    /// Squared displacement-strength control.
    pub strength: f32,
}

#[cfg(test)]
mod limits_tests {
    use super::Limits;

    #[test]
    fn stored_package_default_does_not_expand_payload_or_decoded_budgets() {
        let limits = Limits::default();
        assert_eq!(limits.asset_bytes, 64 << 20);
        assert_eq!(limits.json_bytes, 4 << 20);
        assert_eq!(limits.texture_side, 16_384);
        assert_eq!(limits.decoded_bytes, 128 << 20);
        assert_eq!(limits.scene_decoded_bytes, 512 << 20);
    }
}
