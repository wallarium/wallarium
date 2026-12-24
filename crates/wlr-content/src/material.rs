//! Owned, CPU-prepared authored passes. No compiler or driver work belongs in a frame.

use std::{borrow::Cow, collections::BTreeMap};
use std::{sync::Arc, time::Instant};

use crate::shader::model::{CompiledProgram, PipelineInput};
use crate::{ContentError, DecodedImage, RawImageSource, invalid};

/// Host-injected isolation and cancellation boundary for untrusted shader preparation.
pub struct SceneLoadOptions<'host> {
    /// Runs every compile phase under the host's isolation, including concurrent Prepare calls.
    pub shader_host: &'host (dyn crate::shader::worker::ShaderCompileHost + Sync),
    pub deadline: Instant,
    /// Reports cancellation from the loader or a prefetch worker. It is polled,
    /// possibly from several threads and again after it first returned true;
    /// whoever observes cancellation stops its own work.
    pub cancel: &'host (dyn Fn() -> bool + Sync),
}

impl std::fmt::Debug for SceneLoadOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SceneLoadOptions")
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureAddress {
    ClampToEdge,
    Repeat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureFilter {
    Nearest,
    Linear,
}

/// TEX flags mapped to the supported upstream sampler policy, without inferred defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureSampling {
    pub address: TextureAddress,
    pub mag: TextureFilter,
    pub min: TextureFilter,
    pub mip: TextureFilter,
}

/// Extents and sampling metadata for texture levels in encoded asset color space, top row first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextureInfo {
    /// Actual uploaded mip-zero extent; embedded image extent overrides padded TEX header.
    pub storage: [u32; 2],
    /// Authored content extent used by g_TextureNResolution.zw.
    pub logical: [u32; 2],
    pub flags: u32,
    pub sampling: TextureSampling,
    pub mip_extents: Vec<[u32; 2]>,
}

/// Storage layout shared by all levels of a texture.
///
/// BC variants store S3TC blocks in row-major order, with the top block row first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TexelLayout {
    /// Red, green, blue, and alpha.
    Rgba8,
    /// Red only. The other channels sample as `(0, 0, 1)`.
    R8,
    /// Red and green. Blue samples as zero and alpha as one.
    Rg8,
    /// BC1 (DXT1), 8 bytes per 4×4 block. Selector 3 is transparent when color0 <= color1.
    Bc1,
    /// BC2 (DXT3), 16 bytes per 4×4 block, with explicit 4-bit alpha.
    Bc2,
    /// BC3 (DXT5), 16 bytes per 4×4 block, with interpolated alpha and explicit
    /// transparent and opaque codes when alpha0 <= alpha1.
    Bc3,
}

impl TexelLayout {
    /// Exact stored byte count, rounding partial BC blocks up to full blocks.
    /// Returns `None` on overflow.
    pub fn level_bytes(self, [width, height]: [u32; 2]) -> Option<u64> {
        let (width, height, bytes) = match self {
            Self::Rgba8 => (width, height, 4),
            Self::R8 => (width, height, 1),
            Self::Rg8 => (width, height, 2),
            Self::Bc1 => (width.div_ceil(4), height.div_ceil(4), 8),
            Self::Bc2 | Self::Bc3 => (width.div_ceil(4), height.div_ceil(4), 16),
        };
        (u64::from(width) * u64::from(height)).checked_mul(bytes)
    }

    /// Returns whether this layout stores 4×4 compressed blocks.
    pub const fn is_block_compressed(self) -> bool {
        matches!(self, Self::Bc1 | Self::Bc2 | Self::Bc3)
    }

    /// Returns a level in RGBA8, borrowing bytes already in that layout.
    /// Returns `None` for a byte count mismatch or size overflow.
    pub fn rgba_level(self, extent: [u32; 2], pixels: &[u8]) -> Option<Cow<'_, [u8]>> {
        if u64::try_from(pixels.len()).ok()? != self.level_bytes(extent)? {
            return None;
        }
        let rgba_len = usize::try_from(Self::Rgba8.level_bytes(extent)?).ok()?;
        if rgba_len > isize::MAX as usize {
            return None;
        }
        Some(match self {
            Self::Rgba8 => Cow::Borrowed(pixels),
            Self::R8 => {
                let mut rgba = Vec::with_capacity(rgba_len);
                rgba.extend(pixels.iter().flat_map(|&r| [r, 0, 0, 255]));
                Cow::Owned(rgba)
            }
            Self::Rg8 => {
                let mut rgba = Vec::with_capacity(rgba_len);
                rgba.extend(
                    pixels
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .flat_map(|&[r, g]| [r, g, 0, 255]),
                );
                Cow::Owned(rgba)
            }
            Self::Bc1 | Self::Bc2 | Self::Bc3 => Cow::Owned(crate::texture::bc::expand_level::<4>(
                pixels, extent, self, rgba_len,
            )?),
        })
    }

    /// Returns one red byte per texel in row order, decoding BC blocks directly.
    /// Returns `None` for a byte count mismatch or size overflow.
    pub fn red_level(self, extent: [u32; 2], pixels: &[u8]) -> Option<Vec<u8>> {
        if u64::try_from(pixels.len()).ok()? != self.level_bytes(extent)? {
            return None;
        }
        let red_len = usize::try_from(Self::R8.level_bytes(extent)?).ok()?;
        if red_len > isize::MAX as usize {
            return None;
        }
        Some(match self {
            Self::Rgba8 => pixels
                .as_chunks::<4>()
                .0
                .iter()
                .map(|rgba| rgba[0])
                .collect(),
            Self::R8 => pixels.to_vec(),
            Self::Rg8 => pixels.as_chunks::<2>().0.iter().map(|rg| rg[0]).collect(),
            Self::Bc1 | Self::Bc2 | Self::Bc3 => {
                crate::texture::bc::expand_level::<1>(pixels, extent, self, red_len)?
            }
        })
    }
}

/// One texture mip level with tightly packed texel or block rows, top row first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterialLevel {
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// Bytes in the `texels` layout of the associated [`MaterialTexture`] or [`SourceCopy`].
    pub bytes: Vec<u8>,
}

impl From<DecodedImage> for MaterialLevel {
    fn from(image: DecodedImage) -> Self {
        Self {
            width: image.width,
            height: image.height,
            bytes: image.rgba,
        }
    }
}

impl MaterialLevel {
    /// Moves an already RGBA8 level into a decoded image.
    pub(crate) fn into_rgba(
        self,
        layout: TexelLayout,
        asset: &str,
    ) -> Result<DecodedImage, ContentError> {
        if layout != TexelLayout::Rgba8 {
            return Err(invalid(asset, "expected RGBA8 mip layout"));
        }
        if u64::try_from(self.bytes.len()).ok() != layout.level_bytes([self.width, self.height]) {
            return Err(invalid(asset, "RGBA8 mip length disagrees with its extent"));
        }
        Ok(DecodedImage {
            width: self.width,
            height: self.height,
            rgba: self.bytes,
        })
    }
}

/// Pixel data and sampling metadata for an immutable material upload.
#[derive(Debug, Clone)]
pub struct MaterialTexture {
    pub info: TextureInfo,
    /// Layout of every level's pixel bytes.
    pub texels: TexelLayout,
    /// Levels in upload order, starting at zero, with extents from `info.mip_extents`.
    pub mips: Vec<MaterialLevel>,
}

impl MaterialTexture {
    /// Returns a mip's RGBA8 bytes, borrowing them when already stored as RGBA8.
    /// Returns `None` if the level is absent, its byte length disagrees with its extent and layout,
    /// or its RGBA8 byte length overflows.
    pub fn rgba_level(&self, level: usize) -> Option<Cow<'_, [u8]>> {
        let mip = self.mips.get(level)?;
        self.texels.rgba_level([mip.width, mip.height], &mip.bytes)
    }

    pub(crate) fn take_first_rgba_mip(
        &mut self,
        asset: &str,
    ) -> Result<DecodedImage, ContentError> {
        if self.mips.is_empty() {
            return Err(invalid(asset, "missing decoded mip zero"));
        }
        self.mips.remove(0).into_rgba(self.texels, asset)
    }
}

/// Immutable full-mip texture shared by independently owned authored passes.
#[derive(Debug, Clone)]
pub struct PreparedMaterialTexture(std::sync::Arc<MaterialTexture>);
impl PreparedMaterialTexture {
    pub(crate) fn new(texture: MaterialTexture) -> Self {
        Self(std::sync::Arc::new(texture))
    }
    /// Borrow the same immutable metadata and pixel allocation without copying mips.
    pub fn texture(&self) -> &MaterialTexture {
        &self.0
    }
}

/// Source layout and logical extent for uploading level zero and cropping when needed.
/// Level zero itself remains in the image source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceCopy {
    pub info: TextureInfo,
    /// Layout of the level in the layer source.
    pub texels: TexelLayout,
}

#[derive(Debug, Clone)]
pub enum PassTexture {
    /// Host-authorized canonical scene prefix; never an arbitrary alias lookup.
    SceneSnapshot(crate::SceneSnapshotRead),
    /// Completed output of an earlier image; resolved from `_rt_imageLayerComposite_<id>`.
    LayerOutput(crate::LayerOutputRead),
    /// Previous pass target: full UV, storage=logical=actual input extent, one mip.
    /// Sampling inherits original image flags, as upstream image FBO creation does.
    CurrentImage(TextureSampling),
    /// Immutable preceding write within one image-local effect instance.
    /// Its one-mip logical/storage extent belongs to this read, not the output viewport.
    LocalTarget {
        id: LocalTargetId,
        extent: [u32; 2],
        sampling: TextureSampling,
        /// Exact sampler request of this version: existing ingress1, local linear8/nearest1.
        anisotropy: u16,
    },
    /// Persistent, transparently initialized image/effect-owned history.
    LocalHistory {
        id: LocalHistoryId,
        extent: [u32; 2],
        sampling: TextureSampling,
        anisotropy: u16,
    },
    Asset(MaterialTexture),
    SharedAsset(PreparedMaterialTexture),
    /// Named imported canvas: one mip, storage=logical, explicit binding sampling.
    Raw(RawImageSource),
    /// Slot-zero scene video: one-mip canvas of the binding extent whose frames
    /// the host supplies.
    Video(crate::VideoTextureBinding),
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreparedUniform {
    pub binding: u32,
    pub bytes: Vec<u8>,
    /// Verified scalar f32 byte offsets; renderer writes only these each frame.
    pub time_offsets: Vec<u32>,
    /// Engine spectrum arrays the renderer refreshes each frame. Silence is zero.
    pub audio_spectrum: Vec<AudioSpectrumUniform>,
    /// Scene-state builtins the renderer owns: packed with a neutral value here
    /// (centre pointer, identity matrix) and rewritten by the renderer.
    pub host_values: Vec<HostUniform>,
    /// Material constants driven by a SceneScript (`constant_script`): packed
    /// with the authored value; the live script host rewrites them.
    pub scripted: Vec<ScriptedUniform>,
    /// Material constants sampled against the scene clock.
    pub animated: Vec<AnimatedUniform>,
}

/// A packed float or vector whose components follow a material timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct AnimatedUniform {
    /// Byte offset aligned to the uniform's std140 type.
    pub offset: u32,
    /// Number of packed floats, from one through four.
    pub components: u8,
    /// Material constant key, shared by bindings of the same authored property.
    pub key: String,
    /// Curve in the uniform's units, shared across bindings of this constant.
    pub animation: Arc<crate::PropertyAnimation>,
}

/// Authored coordinates of the pass that owns a scripted constant, in the
/// object's own JSON (effects array index, pass index within the effect).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScriptOwner {
    /// The object's base material (single pass).
    Base,
    Effect {
        effect: u32,
        pass: u32,
    },
}

/// One uniform whose material key carries a SceneScript (`constant_script`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptedUniform {
    /// Byte offset; aligned to the value size (4, 8 or 16 for vec3/vec4).
    pub offset: u32,
    /// Scalar count of the declared uniform: 1 float, 2..=4 vecN.
    pub components: u8,
    /// Material constant key (`constantshadervalues` name).
    pub key: String,
    pub owner: ScriptOwner,
}

impl ScriptedUniform {
    /// Packed byte length of the value.
    pub const fn bytes(&self) -> u32 {
        self.components as u32 * 4
    }

    /// std140 alignment of the declared type.
    pub const fn alignment(&self) -> u32 {
        match self.components {
            1 => 4,
            2 => 8,
            _ => 16,
        }
    }
}

/// One renderer-owned builtin inside a prepared uniform block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostUniform {
    /// Byte offset of the value; std140, 16-byte aligned for a matrix.
    pub offset: u32,
    pub kind: HostUniformKind,
}

/// Scene state an authored shader may read besides time and audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostUniformKind {
    /// `vec2 g_ParallaxPosition`: the camera-smoothed pointer in scene UV,
    /// X right and Y up, centre `(0.5, 0.5)`.
    ParallaxPosition,
    /// `mat4 g_LayerModelMatrix`: column-major layer transform
    /// `T(origin)·Rz(angle)·S(scale)` in scene units, without quad size.
    LayerModelMatrix,
    /// `vec2 g_PointerPosition`: the last observed pointer in scene UV,
    /// X right and Y down (top-left origin), unsmoothed; `(0.5, 0.5)` until
    /// a pointer is observed.
    PointerPosition,
    /// `mat4 g_ModelMatrix` of a lit base: local pixels → scene coordinates
    /// ([`LayerMatrices::model`](crate::LayerMatrices)).
    ModelMatrix,
    /// `mat3 g_NormalModelMatrix` of a lit base (std140 columns of 16 bytes).
    NormalModelMatrix,
    /// `mat4 g_ViewProjectionMatrix` of a lit base: scene → the layer target's clip.
    ViewProjectionMatrix,
    /// Engine light uniform ([`SceneLighting::std140`](crate::SceneLighting)).
    Light(crate::LightUniform),
    /// `vec2 g_TexelSize`: one texel of the scene projection,
    /// `(1/width, 1/height)`, for every pass whatever its target size.
    TexelSize,
    /// `vec2 g_TexelSizeHalf`: half of [`Self::TexelSize`].
    TexelSizeHalf,
}

impl HostUniformKind {
    /// Packed byte length of the value.
    pub const fn bytes(self) -> u32 {
        match self {
            Self::ParallaxPosition
            | Self::PointerPosition
            | Self::TexelSize
            | Self::TexelSizeHalf => 8,
            Self::LayerModelMatrix | Self::ModelMatrix | Self::ViewProjectionMatrix => 64,
            Self::NormalModelMatrix => 48,
            Self::Light(light) => light.bytes(),
        }
    }
}

/// Band count of an engine spectrum array (`g_AudioSpectrum{16,32,64}*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AudioResolution {
    Bands16,
    Bands32,
    Bands64,
}

impl AudioResolution {
    /// Scalars per channel.
    pub const fn bands(self) -> usize {
        match self {
            Self::Bands16 => 16,
            Self::Bands32 => 32,
            Self::Bands64 => 64,
        }
    }

    /// Resolution for an authored band count; others are not engine spectra.
    pub const fn from_bands(bands: usize) -> Option<Self> {
        match bands {
            16 => Some(Self::Bands16),
            32 => Some(Self::Bands32),
            64 => Some(Self::Bands64),
            _ => None,
        }
    }
}

/// Stereo channel of an engine spectrum uniform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioChannel {
    Left,
    Right,
}

/// One `float g_AudioSpectrum{N}{Left,Right}[N]` std140 array: `N` scalars
/// with a sixteen-byte element stride starting at `offset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioSpectrumUniform {
    pub offset: u32,
    pub channel: AudioChannel,
    pub resolution: AudioResolution,
}

impl AudioSpectrumUniform {
    /// std140 element stride of a scalar array.
    pub const STRIDE: u32 = 16;
    /// Largest array span, for a 64-band array.
    pub const MAX_BYTES: u32 = Self::STRIDE * 64;

    /// Bytes covered by the array inside its uniform block.
    pub const fn bytes(self) -> u32 {
        Self::STRIDE * self.resolution.bands() as u32
    }
}

/// Engine stereo spectrum at all three resolutions, from one analysis window.
/// Values are finite and non-negative; all zeroes are silence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioSpectrum {
    /// `[left, right]` sixteen-band spectrum.
    pub bands16: [[f32; 16]; 2],
    /// `[left, right]` thirty-two-band spectrum.
    pub bands32: [[f32; 32]; 2],
    /// `[left, right]` sixty-four-band spectrum.
    pub bands64: [[f32; 64]; 2],
}

impl Default for AudioSpectrum {
    fn default() -> Self {
        Self::SILENT
    }
}

impl AudioSpectrum {
    /// Deterministic silence.
    pub const SILENT: Self = Self {
        bands16: [[0.; 16]; 2],
        bands32: [[0.; 32]; 2],
        bands64: [[0.; 64]; 2],
    };

    /// Sixteen-band stereo spectrum with silent 32/64-band resolutions.
    pub const fn from_bands16(left: [f32; 16], right: [f32; 16]) -> Self {
        let mut spectrum = Self::SILENT;
        spectrum.bands16 = [left, right];
        spectrum
    }

    /// One channel at one resolution.
    pub fn channel(&self, resolution: AudioResolution, channel: AudioChannel) -> &[f32] {
        let index = match channel {
            AudioChannel::Left => 0,
            AudioChannel::Right => 1,
        };
        match resolution {
            AudioResolution::Bands16 => &self.bands16[index],
            AudioResolution::Bands32 => &self.bands32[index],
            AudioResolution::Bands64 => &self.bands64[index],
        }
    }

    /// Every value of every resolution and channel.
    pub fn values(&self) -> impl Iterator<Item = f32> + '_ {
        self.bands16
            .iter()
            .flatten()
            .chain(self.bands32.iter().flatten())
            .chain(self.bands64.iter().flatten())
            .copied()
    }

    /// Every value of every resolution and channel, in the order of [`Self::values`].
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut f32> {
        self.bands16
            .iter_mut()
            .flatten()
            .chain(self.bands32.iter_mut().flatten())
            .chain(self.bands64.iter_mut().flatten())
    }

    /// Every value is finite and non-negative.
    pub fn is_valid(&self) -> bool {
        self.values().all(|value| value.is_finite() && value >= 0.)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PassAttribute {
    pub location: u32,
    pub components: u32,
    pub offset: u64,
}

/// Triangle-list local geometry, Z=0, with top-left UV=(0,0).
/// Base positions use local pixels and an orthographic MVP. An eligible effect
/// vertex stage uses centered source pixels and a scaling MVP. Other effect
/// positions use clip XY. The final object transform is applied separately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassGeometry {
    pub bytes: Vec<u8>,
    pub stride: u64,
    pub vertex_count: u32,
    pub attributes: Vec<PassAttribute>,
}

/// Image-local effect instance plus immutable write version. Version zero is
/// the captured incoming current target; draw operation N writes version N+1.
/// Copy operations consume an ordinal without inventing a scratch write version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LocalTargetId {
    pub scope: u32,
    pub version: u32,
}

/// Persistent target identity within one image-local effect; never a frame version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LocalHistoryId {
    pub scope: u32,
    pub target: u32,
}

/// A definition-authorized copy from an already produced scratch into history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTargetCopy {
    pub local: LocalPass,
    pub source: LocalTargetId,
    pub destination: LocalHistoryId,
    pub extent: [u32; 2],
}

/// One operation ordinal (draw or copy) in a bounded local effect, flattened into the existing ordered executor.
/// The first draw captures the preceding current target exactly once. Ingress
/// extent remains full-size even when that first draw writes a smaller target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalPass {
    pub scope: u32,
    pub draw: u32,
    pub ingress_extent: [u32; 2],
    /// Fixed original-TEX policy, or NoFlags LinearRepeat without an original TEX.
    pub output_sampling: TextureSampling,
    /// After a multipass graph, a single draw with no declared targets,
    /// history copy, draw target, or binds uses the geometry and MVP rules of
    /// [`PassContext::Effect`].
    pub pixel_quad: bool,
}

impl LocalPass {
    pub fn output(self) -> Option<LocalTargetId> {
        self.draw.checked_add(1).map(|version| LocalTargetId {
            scope: self.scope,
            version,
        })
    }
}

/// Resource/geometry domain of an authored pass, independent of shader identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassContext {
    /// Local pixel coordinates/orthographic MVP, asset slot zero or no samplers.
    Base,
    /// Preceding pass target at slot zero. Vertex stages reading the MVP use centered pixels.
    Effect,
    /// Explicit immutable local-target reads, with clip geometry unless eligible for a pixel quad.
    LocalEffect(LocalPass),
}

/// Media integration image that can replace a pass texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaThumbnailKind {
    Current,
    Previous,
}

/// Ready-to-upload linked pass. Intermediate targets use replacement blending,
/// depth disabled and no culling. A base material's original blend is deferred to
/// SceneImage.blend_mode at final compositing; unsupported states fail before construction.
#[derive(Debug, Clone)]
pub struct AuthoredPass {
    pub context: PassContext,
    /// The stock shared flat base gets an unbound zero object opacity.
    pub constant_zero_alpha: bool,
    pub pipeline: PipelineInput,
    pub program: CompiledProgram,
    pub uniforms: Vec<PreparedUniform>,
    pub textures: BTreeMap<u32, PassTexture>,
    /// Media slots and their kind. `textures` retains the fallback for each slot.
    pub media_thumbnails: BTreeMap<u32, MediaThumbnailKind>,
    pub geometry: PassGeometry,
    pub output_extent: [u32; 2],
    /// Authored divisor of the layer extent. A missing divisor is full size.
    pub output_scale: Option<f64>,
}

impl PassTexture {
    /// Unified borrowed view for inline fixtures and shared prepared TEX assets.
    pub fn asset_texture(&self) -> Option<&MaterialTexture> {
        match self {
            Self::Asset(texture) => Some(texture),
            Self::SharedAsset(texture) => Some(texture.texture()),
            _ => None,
        }
    }
}
