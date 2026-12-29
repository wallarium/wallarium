use std::io::Cursor;
use std::sync::Arc;

#[path = "texture_bc.rs"]
pub(super) mod bc;
#[path = "texture_gif.rs"]
mod gif;
#[path = "texture_prefetch.rs"]
pub(crate) mod prefetch;
#[path = "texture_video.rs"]
pub(crate) mod video;

pub(crate) use gif::{decode_animated_texture, spritesheet_frame_seconds};

use crate::assets::Reader;
use crate::decoded_images::{self, DecodedImages, EncodedImage};
use crate::load_trace::{self, Phase};
use crate::{ContentError, DecodedImage, Limits, MaterialLevel, TexelLayout, invalid, unsupported};

pub(crate) fn asset_path(name: &str) -> String {
    format!("materials/{name}.tex")
}

/// Decodes the first static TEX image with size and decompression budgets.
///
/// Supports raw RGBA8, R8/RG88, BC1/BC2/BC3 and embedded JPEG/PNG in TEXB0001..0004
/// (a non-video TEXB0004 uses the TEXB0003 layout).
/// Other formats return a capability error; every mip range is validated before decoding.
///
/// # Errors
/// Rejects truncated input, unsupported formats, dimensions, and oversized buffers.
pub fn decode_texture(
    data: &[u8],
    asset: &str,
    limits: Limits,
) -> Result<DecodedImage, ContentError> {
    let mut texture = decode(data, asset, limits, false)?;
    texture.take_first_rgba_mip(asset)
}

/// Decodes the static picture of a particle sprite. The engine's particle shader
/// reads one channel as the alpha of white and two as grey with alpha, whatever
/// the TEX flags say (`ConvertTexture0Format` in `common_fragment.h`).
///
/// # Errors
/// As [`decode_texture`].
pub(crate) fn decode_particle_image(
    data: &[u8],
    asset: &str,
    limits: Limits,
) -> Result<DecodedImage, ContentError> {
    let mut texture = decode_with(data, asset, limits, DecodeProfile::ParticleImage, None)
        .map_err(DecodeError::into_content)?;
    let texel: fn(&[u8]) -> [u8; 4] = match texture.texels {
        TexelLayout::R8 => |raw| [255, 255, 255, raw[0]],
        TexelLayout::Rg8 => |raw| [raw[0], raw[0], raw[0], raw[1]],
        _ => return texture.take_first_rgba_mip(asset),
    };
    let size = texture.texels.level_bytes([1, 1]).unwrap_or(1) as usize;
    let mip = texture
        .mips
        .first()
        .ok_or_else(|| invalid(asset, "missing decoded mip zero"))?;
    rgba_len(mip.width, mip.height, asset, limits)?;
    Ok(DecodedImage {
        width: mip.width,
        height: mip.height,
        rgba: mip.bytes.chunks_exact(size).flat_map(texel).collect(),
    })
}

/// Loads only mip zero with its storage, logical extent and sampling metadata.
/// Raw BC levels stay in their stored layout and are budgeted in block bytes.
/// # Errors
/// Applies ordinary TEX budgets and rejects storage disagreement or logical
/// content outside the actual decoded level before a copy target can be allocated.
pub(crate) fn decode_texture_source(
    data: &[u8],
    asset: &str,
    limits: Limits,
    checkpoint: Option<Checkpoint<'_>>,
) -> Result<crate::MaterialTexture, DecodeError> {
    let source = decode_with(data, asset, limits, DecodeProfile::NativeSource, checkpoint)?;
    let first = source
        .mips
        .first()
        .ok_or_else(|| invalid(asset, "missing decoded mip zero"))?;
    if [first.width, first.height] != source.info.storage {
        return Err(invalid(asset, "mip-zero storage disagrees with decoded extent").into());
    }
    if source.info.logical[0] > first.width || source.info.logical[1] > first.height {
        return Err(invalid(asset, "logical extent exceeds decoded storage").into());
    }
    Ok(source)
}

/// Decodes mip zero of an opacity mask cropped to its logical (authored image) extent.
///
/// Upstream binds the padded power-of-two storage and samples masks at
/// `uv * logical / storage` (`g_TextureNResolution.zw / .xy`). The native
/// effects sample masks at the layer UV directly, so the padding is removed
/// here; otherwise a 960x540 mask in 1024x1024 storage lands at 0.53 of its
/// height (Winter Comfy 2282120494: the water ripple on the cabin, not the pond).
///
/// A logical extent that does not fit the decoded level (embedded images are
/// stored unpadded) leaves the image unchanged, as [`decode_texture`] returns it.
///
/// # Errors
/// Applies the [`decode_texture`] validation and budgets.
pub(crate) fn decode_mask(
    data: &[u8],
    asset: &str,
    limits: Limits,
) -> Result<DecodedImage, ContentError> {
    let mut source = decode(data, asset, limits, false)?;
    let logical = source.info.logical;
    Ok(crop_to_logical(source.take_first_rgba_mip(asset)?, logical))
}

fn crop_to_logical(image: DecodedImage, logical: [u32; 2]) -> DecodedImage {
    if [image.width, image.height] == logical
        || logical.contains(&0)
        || logical[0] > image.width
        || logical[1] > image.height
    {
        return image;
    }
    let width = logical[0] as usize;
    let height = logical[1] as usize;
    let stride = image.width as usize * 4;
    let mut rgba = Vec::with_capacity(width * height * 4);
    for row in image.rgba.chunks_exact(stride).take(height) {
        rgba.extend_from_slice(&row[..width * 4]);
    }
    DecodedImage {
        width: width as u32,
        height: height as u32,
        rgba,
    }
}

/// Reads only the validated TEX header and returns its logical (original
/// image) extent, the size upstream gives a quad without one. A video TEX
/// answers with the logical extent of its validated MP4 layout.
/// # Errors
/// Rejects oversized input and malformed or unsupported headers.
pub(crate) fn logical_extent(
    data: &[u8],
    asset: &str,
    limits: Limits,
) -> Result<[u32; 2], ContentError> {
    if let Some(video) = video::video_payload(data, asset, limits)? {
        return Ok(video.logical);
    }
    let mut reader = Reader::new(data, asset);
    let (header, _) =
        read_header_with_layout(&mut reader, asset, limits, DecodeProfile::MaterialPage)?;
    Ok(header.logical)
}

/// Decodes all authored mips to RGBA8 and preserves TEX storage, logical and sampler metadata.
/// # Errors
/// Rejects unsupported sampler flags, malformed mip chains and aggregate decoded budgets.
pub fn decode_material_texture(
    data: &[u8],
    asset: &str,
    limits: Limits,
) -> Result<crate::MaterialTexture, ContentError> {
    decode(data, asset, limits, true)
}

/// TEX flag bits (upstream `TextureFlags`).
const FLAG_NO_INTERPOLATION: u32 = 1;
const FLAG_CLAMP_UVS: u32 = 2;
/// Spritesheet pages with a trailing TEXS frame table (upstream `IsGif`).
const FLAG_IS_GIF: u32 = 4;
/// MP4 payload in mip zero (upstream `TextureFlags_Video`).
pub(crate) const FLAG_VIDEO: u32 = 32;
const FLAG_ALPHA_PRIORITY: u32 = 524_288;
/// Editor import flag of a component-packed mask (decision `scene/tex-editor-flag-rgba8888`): seen only on
/// a four-channel RGBA8888 PBR mask (`PBRMASKS`, 2311315748). Like alpha
/// priority it sits beside the import options, but it is admitted only where
/// every channel is stored, so it cannot change channel expansion.
const FLAG_COMPONENT_MASK: u32 = 0x10_0000;
/// Spritesheet page bound; the corpus maximum is ten pages.
const MAX_GIF_PAGES: u32 = 64;
/// FreeImage id of WebP, reused by Wallpaper Engine for MP4 payloads (`FIF_MP4 = FIF_WEBP`).
const FIF_MP4: u32 = 35;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecodeProfile {
    StaticImage,
    NativeSource,
    FullRgba,
    MaterialPage,
    LayerSource,
    ParticleImage,
}

/// Validated fixed TEX header shared by every TEX profile.
#[derive(Debug, Clone, Copy)]
struct Header {
    format: u32,
    flags: u32,
    storage: [u32; 2],
    logical: [u32; 2],
    /// Effective mip-table layout 1..=3. A non-video TEXB0004 uses the TEXB0003
    /// layout exactly as upstream `TextureParser::parseContainer` does.
    version: u8,
    images: u32,
    /// FreeImage id of embedded mips, `u32::MAX` for raw pixel payloads.
    embedded: u32,
}

impl Header {
    fn is_gif(&self) -> bool {
        self.flags & FLAG_IS_GIF != 0
    }

    fn sampling(&self) -> crate::TextureSampling {
        sampling(self.flags)
    }
}

/// Sampler policy of the TEX flag bits.
pub(crate) fn sampling(flags: u32) -> crate::TextureSampling {
    let filter = if flags & FLAG_NO_INTERPOLATION != 0 {
        crate::TextureFilter::Nearest
    } else {
        crate::TextureFilter::Linear
    };
    crate::TextureSampling {
        address: if flags & FLAG_CLAMP_UVS != 0 {
            crate::TextureAddress::ClampToEdge
        } else {
            crate::TextureAddress::Repeat
        },
        mag: filter,
        min: filter,
        mip: filter,
    }
}

/// Bytes of the fixed TEX header that [`read_texture_storage`] reads: the
/// `TEXV`/`TEXI` magics and seven little-endian words.
pub const TEXTURE_STORAGE_HEADER_BYTES: usize = 2 * 9 + 7 * 4;

/// Storage facts of a TEX file from its fixed header, read without touching
/// the image container or any pixel payload. Only the allocated extent is
/// public: the size estimate outside this crate needs nothing else, and the
/// other header words are read by the decoder itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureStorage {
    /// TEX pixel format id (`TextureFormat` upstream).
    pub(crate) format: u32,
    /// TEX flag bits.
    pub(crate) flags: u32,
    /// Allocated (padded, power-of-two) width and height of mip zero.
    pub storage: [u32; 2],
    /// Original image width and height.
    pub(crate) logical: [u32; 2],
}

/// Reads the fixed TEX header from `prefix` (the first
/// [`TEXTURE_STORAGE_HEADER_BYTES`] of a file are enough; longer input is
/// ignored past the header) for a size estimate. This is the same parse that
/// begins every TEX decode. Decoding applies the pixel byte budget for the
/// selected texel layout.
///
/// # Errors
/// Rejects a truncated header, an unknown `TEXV`/`TEXI` version, and storage or
/// logical sides outside `1..=limits.texture_side`.
pub fn read_texture_storage(
    prefix: &[u8],
    asset: &str,
    limits: Limits,
) -> Result<TextureStorage, ContentError> {
    let mut reader = Reader::new(prefix, asset);
    let storage = read_storage_fields(&mut reader, asset, limits)?;
    reader.u32()?;
    Ok(storage)
}

/// The part of the fixed TEX header that determines dimensions and channel layout.
pub(crate) fn read_storage_fields(
    reader: &mut Reader<'_>,
    asset: &str,
    limits: Limits,
) -> Result<TextureStorage, ContentError> {
    reader.magic(b"TEXV0005\0")?;
    reader.magic(b"TEXI0001\0")?;
    let format = reader.u32()?;
    let flags = reader.u32()?;
    let storage = [reader.u32()?, reader.u32()?];
    let logical = [reader.u32()?, reader.u32()?];
    check_dimensions(storage[0], storage[1], asset, limits)?;
    check_dimensions(logical[0], logical[1], asset, limits)?;
    Ok(TextureStorage {
        format,
        flags,
        storage,
        logical,
    })
}

/// Refusal of a video TEX anywhere its pixels would have to be decoded.
pub(crate) const VIDEO_SLOT_ZERO_ONLY: &str =
    "video texture is supported only as an image material's slot 0";

/// Image-container fields that follow the fixed TEX header.
pub(crate) struct Container {
    /// Effective mip-table layout 1..=3. A TEXB0004 uses the TEXB0003 layout
    /// exactly as upstream `TextureParser::parseContainer` does.
    pub(crate) version: u8,
    pub(crate) images: u32,
    /// FreeImage id of embedded mips, `u32::MAX` for raw pixel payloads.
    pub(crate) embedded: u32,
    /// TEXB0004 marks an MP4 payload (marker 1 or FreeImage `FIF_MP4`).
    pub(crate) video: bool,
}

/// Reads the reserved word, the `TEXBxxxx` container magic, the image count
/// and the container's FreeImage fields that follow [`read_storage_fields`].
///
/// # Errors
/// Rejects truncated input, another container, and a WebP picture, which has
/// the FreeImage id of an MP4.
pub(crate) fn read_container(
    reader: &mut Reader<'_>,
    asset: &str,
) -> Result<Container, ContentError> {
    reader.u32()?;
    let container = reader.take(9)?;
    let images = reader.u32()?;
    let (version, embedded, video) = match container {
        b"TEXB0001\0" => (1, u32::MAX, false),
        b"TEXB0002\0" => (2, u32::MAX, false),
        b"TEXB0003\0" => (3, reader.u32()?, false),
        b"TEXB0004\0" => {
            let embedded = reader.u32()?;
            let mp4 = match reader.u32()? {
                0 => false,
                1 => true,
                other => {
                    return Err(invalid(asset, format!("TEXB0004 video marker {other}")));
                }
            };
            if embedded == FIF_MP4 && holds_webp(reader.clone()) {
                return Err(unsupported(asset, "WebP image inside a TEX"));
            }
            (3, embedded, mp4 || embedded == FIF_MP4)
        }
        _ => {
            return Err(unsupported(
                asset,
                "TEX image container (expected TEXB0001..0004)",
            ));
        }
    };
    Ok(Container {
        version,
        images,
        embedded,
        video,
    })
}

/// Whether the first mip after the container fields is a WebP file.
fn holds_webp(mut reader: Reader<'_>) -> bool {
    // Mip count, width, height, compression, decompressed and stored length.
    let fields = reader.take(6 * 4);
    fields
        .and_then(|_| reader.take(12))
        .is_ok_and(|start| image::guess_format(start).ok() == Some(image::ImageFormat::WebP))
}

/// Whether the header flags or the container declare an MP4 payload.
pub(crate) fn is_video(flags: u32, container: &Container) -> bool {
    container.video || flags & FLAG_VIDEO != 0
}

/// Reads `TEXV0005`/`TEXI0001`/`TEXBxxxx` through the image count and the
/// container's FreeImage fields. Video containers are refused here, before any
/// payload is touched.
fn read_header(
    reader: &mut Reader<'_>,
    asset: &str,
    limits: Limits,
) -> Result<Header, ContentError> {
    read_header_with_layout(reader, asset, limits, DecodeProfile::StaticImage)
        .map(|(header, _)| header)
}

fn read_header_with_layout(
    reader: &mut Reader<'_>,
    asset: &str,
    limits: Limits,
    profile: DecodeProfile,
) -> Result<(Header, TexelLayout), ContentError> {
    let TextureStorage {
        format,
        flags,
        storage,
        logical,
    } = read_storage_fields(reader, asset, limits)?;
    // Native UNORM channels give the same sampled values as RGBA expansion
    // (decision `render/texture-memory-native-channels`). Spritesheets still use RGBA.
    let native_channels = match profile {
        DecodeProfile::MaterialPage => flags & (FLAG_IS_GIF | FLAG_ALPHA_PRIORITY) == 0,
        DecodeProfile::ParticleImage => flags & FLAG_IS_GIF == 0,
        _ => false,
    };
    let mut texels = match (native_channels, format) {
        (true, 9) => TexelLayout::R8,
        (true, 8) => TexelLayout::Rg8,
        _ => TexelLayout::Rgba8,
    };
    if flags & FLAG_IS_GIF == 0
        && matches!(
            profile,
            DecodeProfile::NativeSource | DecodeProfile::LayerSource | DecodeProfile::MaterialPage
        )
        && let Some(format) = bc::Format::from_tex_id(format)
    {
        texels = format.layout();
    }
    if texels == TexelLayout::Rgba8 {
        rgba_len(logical[0], logical[1], asset, limits)?;
    }
    let container = read_container(reader, asset)?;
    if is_video(flags, &container) {
        return Err(unsupported(asset, VIDEO_SLOT_ZERO_ONLY));
    }
    let Container {
        version,
        images,
        embedded,
        ..
    } = container;
    if embedded != u32::MAX && embedded != 13 && embedded != 2 {
        return Err(unsupported(
            asset,
            format!("embedded image format {embedded}"),
        ));
    }
    if texels != TexelLayout::Rgba8 {
        if embedded != u32::MAX {
            texels = TexelLayout::Rgba8;
        }
        pixel_len(logical[0], logical[1], asset, limits, texels)?;
    }
    let header = Header {
        format,
        flags,
        storage,
        logical,
        version,
        images,
        embedded,
    };
    let max_images = if header.is_gif() { MAX_GIF_PAGES } else { 1 };
    if images == 0 || images > max_images {
        return Err(unsupported(asset, format!("{images} texture images")));
    }
    Ok((header, texels))
}

/// One mip-table entry whose payload has not been decompressed yet.
struct MipEntry<'source> {
    extent: [u32; 2],
    decoded_len: usize,
    compression: u32,
    declared_len: usize,
    payload: &'source [u8],
}

/// Reads one bounded mip-table entry; payload bytes are borrowed, not copied.
fn read_mip<'source>(
    reader: &mut Reader<'source>,
    version: u8,
    asset: &str,
    limits: Limits,
) -> Result<MipEntry<'source>, ContentError> {
    read_mip_with_layout(reader, version, asset, limits, TexelLayout::Rgba8)
}

fn read_mip_with_layout<'source>(
    reader: &mut Reader<'source>,
    version: u8,
    asset: &str,
    limits: Limits,
    texels: TexelLayout,
) -> Result<MipEntry<'source>, ContentError> {
    let extent = [reader.u32()?, reader.u32()?];
    let decoded_len = pixel_len(extent[0], extent[1], asset, limits, texels)?;
    let compression = if version >= 2 { reader.u32()? } else { 0 };
    let declared_len = if version >= 2 {
        reader.u32()? as usize
    } else {
        0
    };
    let length = reader.u32()? as usize;
    if length > limits.asset_bytes || declared_len > limits.decoded_bytes {
        return Err(invalid(asset, "mip bytes exceed limit"));
    }
    if compression > 1 {
        return Err(unsupported(asset, format!("compression {compression}")));
    }
    // Reject mismatched native payload sizes before any decompression allocation.
    if texels != TexelLayout::Rgba8 {
        let (kind, stored_len) = if compression == 1 {
            ("declared", declared_len)
        } else {
            ("raw", length)
        };
        if stored_len != decoded_len {
            let [width, height] = extent;
            return Err(invalid(
                asset,
                format!(
                    "{kind} {texels:?} mip length {stored_len} disagrees with {width}x{height} (expected {decoded_len} bytes)"
                ),
            ));
        }
    }
    Ok(MipEntry {
        extent,
        decoded_len,
        compression,
        declared_len,
        payload: reader.take(length)?,
    })
}

/// Returns whether bytes carry a spritesheet (`IsGif`) TEX, without decoding.
/// Malformed input answers `false`; the ordinary decoder then reports it.
pub(crate) fn is_animated(data: &[u8]) -> bool {
    data.len() >= 26
        && data.starts_with(b"TEXV0005\0TEXI0001\0")
        && u32::from_le_bytes([data[22], data[23], data[24], data[25]]) & FLAG_IS_GIF != 0
}

/// Material-slot decode retains all mips in their supported storage layout.
/// A spritesheet binds its first page as RGBA8.
/// # Errors
/// As [`decode_material_texture`].
pub(crate) fn decode_material_page(
    data: &[u8],
    asset: &str,
    limits: Limits,
    checkpoint: Option<Checkpoint<'_>>,
) -> Result<crate::MaterialTexture, DecodeError> {
    decode_with(data, asset, limits, DecodeProfile::MaterialPage, checkpoint)
}

/// Image-layer source of an authored effect chain: the TEX is validated as a
/// material page (sampler flags, whole mip chain), but only mip zero is decoded
/// and retained; BC levels stay in blocks. The chain reads explicit LOD0 (directly or
/// through a one-level copy target), so lower levels have no consumer (decision `scene/image-source-mip0-only`);
/// `info.mip_extents` therefore lists the single retained level.
/// # Errors
/// As [`decode_material_texture`], except that lower mip payloads are not decoded.
pub(crate) fn decode_layer_source_page(
    data: &[u8],
    asset: &str,
    limits: Limits,
    checkpoint: Option<Checkpoint<'_>>,
) -> Result<crate::MaterialTexture, DecodeError> {
    decode_with(data, asset, limits, DecodeProfile::LayerSource, checkpoint)
}

fn decode(
    data: &[u8],
    asset: &str,
    limits: Limits,
    all_mips: bool,
) -> Result<crate::MaterialTexture, ContentError> {
    let profile = if all_mips {
        DecodeProfile::FullRgba
    } else {
        DecodeProfile::StaticImage
    };
    decode_with(data, asset, limits, profile, None).map_err(DecodeError::into_content)
}

pub(crate) type Checkpoint<'a> = &'a dyn Fn() -> Result<(), ContentError>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum DecodeError {
    #[error(transparent)]
    Content(#[from] ContentError),
    #[error(transparent)]
    Interrupted(ContentError),
}

impl DecodeError {
    pub(crate) fn with_scene_budget_context(self, used: usize, limits: Limits) -> ContentError {
        match self {
            Self::Content(error) => with_scene_budget_context(error, used, limits),
            Self::Interrupted(error) => error,
        }
    }

    fn into_content(self) -> ContentError {
        match self {
            Self::Content(error) | Self::Interrupted(error) => error,
        }
    }
}

fn decode_with(
    data: &[u8],
    asset: &str,
    limits: Limits,
    profile: DecodeProfile,
    checkpoint: Option<Checkpoint<'_>>,
) -> Result<crate::MaterialTexture, DecodeError> {
    let _trace = load_trace::span(Phase::TextureDecode);
    if data.len() > limits.asset_bytes {
        return Err(invalid(asset, "texture exceeds byte limit").into());
    }
    let mut reader = Reader::new(data, asset);
    let (header, texels) = read_header_with_layout(&mut reader, asset, limits, profile)?;
    let all_mips = !matches!(
        profile,
        DecodeProfile::StaticImage | DecodeProfile::NativeSource | DecodeProfile::ParticleImage
    );
    let retain_all = matches!(
        profile,
        DecodeProfile::FullRgba | DecodeProfile::MaterialPage
    );
    let gif_first_page = matches!(
        profile,
        DecodeProfile::MaterialPage | DecodeProfile::LayerSource
    );
    if header.is_gif() && !gif_first_page {
        return Err(unsupported(asset, "animated texture in a static image slot").into());
    }
    let Header {
        format,
        flags,
        storage: [storage_width, storage_height],
        logical: [width, height],
        version,
        embedded,
        ..
    } = header;
    // Embedded images upload their decoded mip extent, not the padded TEX extent.
    // Raw static textures retain their existing storage-byte admission boundary.
    if !all_mips && embedded == u32::MAX {
        pixel_len(storage_width, storage_height, asset, limits, texels)?;
    }
    if all_mips {
        let resource = if gif_first_page { FLAG_IS_GIF } else { 0 };
        check_sampler_flags(flags, format, resource, asset)?;
    }
    let mip_count = read_mip_count(&mut reader, asset)?;
    let mut mips = Vec::new();
    let mut used = 0usize;
    let mut uploaded = [storage_width, storage_height];
    for level in 0..mip_count {
        let MipEntry {
            extent: [mip_width, mip_height],
            decoded_len,
            compression,
            declared_len,
            payload,
        } = read_mip_with_layout(&mut reader, version, asset, limits, texels)?;
        if level == 0 && (embedded != u32::MAX || header.is_gif()) {
            uploaded = [mip_width, mip_height];
        }
        if all_mips || level == 0 {
            if all_mips && level >= 32 - uploaded[0].max(uploaded[1]).leading_zeros() {
                return Err(invalid(asset, "too many mip levels for storage").into());
            }
            if all_mips
                && [mip_width, mip_height]
                    != [(uploaded[0] >> level).max(1), (uploaded[1] >> level).max(1)]
            {
                return Err(invalid(asset, "mip extent disagrees with storage chain").into());
            }
            if level > 0 && !retain_all {
                // Validated chain level that no consumer samples: never decoded
                // or retained (decision `scene/image-source-mip0-only`).
                continue;
            }
            let projected = used
                .checked_add(decoded_len)
                .ok_or_else(|| invalid(asset, "mip budget overflow"))?;
            if projected > limits.decoded_bytes {
                return Err(invalid(asset, "all decoded mips exceed byte limit").into());
            }
            let pixels = decompress_mip(payload, compression, declared_len, asset)?;
            let mip: MaterialLevel = if texels == TexelLayout::Rgba8 {
                let prefetched = if level == 0 && !header.is_gif() && matches!(embedded, 2 | 13) {
                    prefetch::take(&pixels, embedded, limits, checkpoint)
                        .map_err(DecodeError::Interrupted)?
                } else {
                    None
                };
                let image = if let Some(image) = prefetched {
                    check_embedded_extent(
                        [image.width, image.height],
                        [mip_width, mip_height],
                        asset,
                        limits,
                    )?;
                    image
                } else {
                    decode_level(
                        pixels, mip_width, mip_height, format, flags, embedded, asset, limits,
                    )?
                };
                image.into()
            } else {
                MaterialLevel {
                    width: mip_width,
                    height: mip_height,
                    bytes: pixels,
                }
            };
            // Both paths guarantee the exact level size before retaining pixels.
            used += mip.bytes.len();
            mips.push(mip);
        }
    }
    let mut logical = [width, height];
    if header.is_gif() {
        // Later pages are structurally validated and skipped; the frame table
        // must follow. The first page is bound whole, so its logical extent is
        // the page itself rather than one frame.
        for _ in 1..header.images {
            let count = read_mip_count(&mut reader, asset)?;
            for _ in 0..count {
                read_mip(&mut reader, version, asset, limits)?;
            }
        }
        if !data[reader.pos..].starts_with(b"TEXS000") {
            return Err(invalid(asset, "spritesheet texture lacks a TEXS frame table").into());
        }
        logical = uploaded;
    } else if reader.pos != data.len() {
        return Err(invalid(asset, "unexpected trailing TEX bytes").into());
    }
    if all_mips && (logical[0] > uploaded[0] || logical[1] > uploaded[1]) {
        return Err(invalid(asset, "logical extent exceeds storage").into());
    }
    Ok(crate::MaterialTexture {
        texels,
        info: crate::TextureInfo {
            storage: uploaded,
            logical,
            flags,
            sampling: header.sampling(),
            mip_extents: mips.iter().map(|m| [m.width, m.height]).collect(),
        },
        mips,
    })
}

/// Refuses flag bits beyond the sampler/import options and the `resource`
/// bits (spritesheet, video) that the caller's container profile admits.
pub(crate) fn check_sampler_flags(
    flags: u32,
    format: u32,
    resource: u32,
    asset: &str,
) -> Result<(), ContentError> {
    let allowed = FLAG_NO_INTERPOLATION
        | FLAG_CLAMP_UVS
        | FLAG_ALPHA_PRIORITY
        | if format == 0 { FLAG_COMPONENT_MASK } else { 0 }
        | resource;
    if flags & !allowed != 0 {
        return Err(unsupported(
            asset,
            format!("TEX sampler/resource flags {flags:#x}"),
        ));
    }
    Ok(())
}

fn read_mip_count(reader: &mut Reader<'_>, asset: &str) -> Result<u32, ContentError> {
    let count = reader.u32()?;
    if count == 0 || count > 16 {
        return Err(invalid(asset, "mip count outside 1..16"));
    }
    Ok(count)
}

// One codec boundary serves static and atlas TEX. Range/aggregate admission is
// performed by each container profile before this temporary allocation.
fn decompress_mip(
    payload: &[u8],
    compression: u32,
    declared_len: usize,
    asset: &str,
) -> Result<Vec<u8>, ContentError> {
    if compression == 1 {
        let _trace = load_trace::span(Phase::TextureDecodeLz4);
        let mut bytes = vec![0; declared_len];
        let actual = lz4_flex::block::decompress_into(payload, &mut bytes)
            .map_err(|e| invalid(asset, format!("LZ4: {e}")))?;
        if actual != declared_len {
            return Err(invalid(
                asset,
                "LZ4 output length does not match declaration",
            ));
        }
        Ok(bytes)
    } else {
        Ok(payload.to_vec())
    }
}

struct AtlasMip<'source> {
    extent: [u32; 2],
    compression: u32,
    declared_len: usize,
    payload: &'source [u8],
}

/// Dedicated particle-atlas container domain; ordinary TEX decode keeps refusing
/// animated/video inputs. Global R8/RG88 decoded channels are never recolored.
pub(crate) fn decode_particle_atlas(
    data: &[u8],
    sidecar: Option<&[u8]>,
    asset: &str,
    limits: Limits,
    checkpoint: &mut impl FnMut() -> Result<(), ContentError>,
) -> Result<crate::PreparedAtlas, ContentError> {
    let _trace = load_trace::span(Phase::TextureDecode);
    checkpoint()?;
    if data.len() > limits.asset_bytes {
        return Err(invalid(asset, "texture exceeds byte limit"));
    }
    let mut reader = Reader::new(data, asset);
    reader.magic(b"TEXV0005\0")?;
    reader.magic(b"TEXI0001\0")?;
    let raw_format = reader.u32()?;
    let format = match raw_format {
        9 => crate::ParticleAtlasFormat::R8,
        8 => crate::ParticleAtlasFormat::Rg88,
        0 => crate::ParticleAtlasFormat::Rgba8888,
        _ => {
            return Err(unsupported(
                asset,
                format!("particle atlas format {raw_format}"),
            ));
        }
    };
    let flags = reader.u32()?;
    // The particle shader reads R8 and RG88 by format alone, so the flag that
    // names their alpha channel changes nothing.
    let known = FLAG_NO_INTERPOLATION | FLAG_CLAMP_UVS | FLAG_IS_GIF | FLAG_ALPHA_PRIORITY;
    if flags & FLAG_IS_GIF == 0 || flags & !known != 0 {
        return Err(unsupported(
            asset,
            format!("particle atlas sampler/container flags {flags:#x}"),
        ));
    }
    let storage = [reader.u32()?, reader.u32()?];
    let logical = [reader.u32()?, reader.u32()?];
    check_dimensions(storage[0], storage[1], asset, limits)?;
    rgba_len(logical[0], logical[1], asset, limits)?;
    if logical[0] > storage[0] || logical[1] > storage[1] {
        return Err(invalid(asset, "atlas logical extent exceeds page storage"));
    }
    reader.u32()?;
    let version = match reader.take(9)? {
        b"TEXB0002\0" => 2,
        b"TEXB0003\0" => 3,
        b"TEXB0004\0" => 4,
        _ => {
            return Err(unsupported(
                asset,
                "particle atlas container other than TEXB2/3/4",
            ));
        }
    };
    let count = reader.u32()? as usize;
    if !(1..=4096).contains(&count) {
        return Err(invalid(asset, "particle atlas page count outside1..4096"));
    }
    let embedded = if version >= 3 {
        reader.u32()?
    } else {
        u32::MAX
    };
    // A non-video TEXB0004 is TEXB0003 plus a zero MP4 marker.
    if version == 4 && reader.u32()? != 0 {
        return Err(unsupported(asset, "particle atlas video container"));
    }
    // Embedded PNG (13) / JPEG (2) pages decode to RGBA like ordinary TEX
    // mips; only the RGBA8888 header keeps that channel meaning unambiguous.
    if embedded != u32::MAX && (![13, 2].contains(&embedded) || raw_format != 0) {
        return Err(unsupported(
            asset,
            format!("particle atlas embedded media {embedded} with format {raw_format}"),
        ));
    }
    if count
        .checked_mul(4)
        .is_none_or(|min| data.len().saturating_sub(reader.pos) < min)
    {
        return Err(invalid(asset, "truncated particle atlas page table"));
    }
    let mut encoded = Vec::new();
    encoded
        .try_reserve_exact(count)
        .map_err(|_| invalid(asset, "atlas page table allocation"))?;
    let mut extents = Vec::new();
    extents
        .try_reserve_exact(count)
        .map_err(|_| invalid(asset, "atlas extent table allocation"))?;
    let mut pixels_charge = 0usize;
    let mut mip_count_total = 0usize;
    for _ in 0..count {
        checkpoint()?;
        let mip_count = reader.u32()?;
        if mip_count == 0 || mip_count > 16 {
            return Err(invalid(asset, "mip count outside1..16"));
        }
        let mut mips = Vec::new();
        mips.try_reserve_exact(mip_count as usize)
            .map_err(|_| invalid(asset, "atlas mip table allocation"))?;
        let mut page = [0; 2];
        for level in 0..mip_count {
            checkpoint()?;
            let extent = [reader.u32()?, reader.u32()?];
            let decoded_len = rgba_len(extent[0], extent[1], asset, limits)?;
            if level == 0 {
                page = extent;
            }
            if level >= 32 - page[0].max(page[1]).leading_zeros()
                || extent != [(page[0] >> level).max(1), (page[1] >> level).max(1)]
            {
                return Err(invalid(
                    asset,
                    "atlas mip extent disagrees with page storage chain",
                ));
            }
            // Embedded images are stored unpadded: the page is the logical extent.
            let profile = if embedded == u32::MAX {
                storage
            } else {
                logical
            };
            if level == 0 && page != profile {
                return Err(unsupported(
                    asset,
                    "particle atlas page extent differs from TEX storage profile",
                ));
            }
            let compression = reader.u32()?;
            let declared_len = reader.u32()? as usize;
            let length = reader.u32()? as usize;
            if compression > 1 {
                return Err(unsupported(asset, format!("compression {compression}")));
            }
            if length > limits.asset_bytes || declared_len > limits.decoded_bytes {
                return Err(invalid(asset, "atlas mip bytes exceed limit"));
            }
            // Encoded bytes per pixel: R8 1, RG88 2, RGBA8888 4 (= decoded).
            let raw_bytes = decoded_len
                / match raw_format {
                    9 => 4,
                    8 => 2,
                    _ => 1,
                };
            if embedded == u32::MAX
                && (declared_len != raw_bytes || (compression == 0 && length != raw_bytes))
            {
                return Err(invalid(
                    asset,
                    "atlas encoded channel length disagrees with extent",
                ));
            }
            pixels_charge = pixels_charge
                .checked_add(decoded_len)
                .filter(|n| *n <= limits.decoded_bytes)
                .ok_or_else(|| invalid(asset, "all atlas pages/mips exceed decoded byte limit"))?;
            mip_count_total = mip_count_total
                .checked_add(1)
                .ok_or_else(|| invalid(asset, "atlas mip count overflow"))?;
            mips.push(AtlasMip {
                extent,
                compression,
                declared_len,
                payload: reader.take(length)?,
            });
        }
        extents.push(page);
        encoded.push(mips);
    }
    checkpoint()?;
    let metadata = crate::texture_animation::parse_texs_metadata(
        &data[reader.pos..],
        &extents,
        sidecar,
        asset,
        limits,
        checkpoint,
    )?;
    // Charge retained metadata and page/mip descriptors before any pixel decode.
    // Temporary encoded tables/JSON/LZ4 scratch are separately bounded input work,
    // not an assertion of a hard process RSS limit.
    let descriptors = count
        .checked_mul(std::mem::size_of::<crate::MaterialTexture>())
        .and_then(|n| {
            mip_count_total
                .checked_mul(std::mem::size_of::<MaterialLevel>() + std::mem::size_of::<[u32; 2]>())
                .and_then(|m| n.checked_add(m))
        })
        .and_then(|n| {
            n.checked_add(
                std::mem::size_of::<crate::PreparedAtlas>()
                    - std::mem::size_of::<crate::AtlasMetadata>(),
            )
        })
        .ok_or_else(|| invalid(asset, "atlas retained descriptor charge overflow"))?;
    let decoded_bytes = pixels_charge
        .checked_add(metadata.metadata_charge())
        .and_then(|n| n.checked_add(descriptors))
        .filter(|n| *n <= limits.decoded_bytes && *n <= limits.scene_decoded_bytes)
        .ok_or_else(|| invalid(asset, "atlas pixels plus metadata exceed decoded budget"))?;
    checkpoint()?;
    let filter = if flags & 1 != 0 {
        crate::TextureFilter::Nearest
    } else {
        crate::TextureFilter::Linear
    };
    let sampling = crate::TextureSampling {
        address: if flags & 2 != 0 {
            crate::TextureAddress::ClampToEdge
        } else {
            crate::TextureAddress::Repeat
        },
        mag: filter,
        min: filter,
        mip: filter,
    };
    let mut pages = Vec::new();
    pages
        .try_reserve_exact(count)
        .map_err(|_| invalid(asset, "atlas owned page allocation"))?;
    for page in encoded {
        let mut mips = Vec::new();
        mips.try_reserve_exact(page.len())
            .map_err(|_| invalid(asset, "atlas owned mip allocation"))?;
        for mip in page {
            checkpoint()?;
            let pixels = decompress_mip(mip.payload, mip.compression, mip.declared_len, asset)?;
            let image = decode_level(
                pixels,
                mip.extent[0],
                mip.extent[1],
                raw_format,
                // Raw channels: the particle shader converts them.
                flags & !FLAG_ALPHA_PRIORITY,
                embedded,
                asset,
                limits,
            )?;
            mips.push(MaterialLevel::from(image));
            checkpoint()?;
        }
        let extent = [mips[0].width, mips[0].height];
        pages.push(crate::MaterialTexture {
            texels: TexelLayout::Rgba8,
            info: crate::TextureInfo {
                storage: extent,
                logical,
                flags,
                sampling,
                mip_extents: mips.iter().map(|m| [m.width, m.height]).collect(),
            },
            mips,
        });
    }
    checkpoint()?;
    Ok(crate::PreparedAtlas {
        metadata,
        pages,
        format,
        decoded_bytes,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "one bounded mip decoder shares all TEX header fields"
)]
fn decode_level(
    bytes: Vec<u8>,
    mip_width: u32,
    mip_height: u32,
    format: u32,
    flags: u32,
    embedded: u32,
    asset: &str,
    limits: Limits,
) -> Result<DecodedImage, ContentError> {
    if embedded != u32::MAX {
        let extent = [mip_width, mip_height];
        let _trace = load_trace::span(Phase::TextureDecodeImage);
        let images = decoded_images::active();
        return decode_embedded(
            &Arc::new(bytes),
            embedded,
            extent,
            asset,
            limits,
            images.as_deref(),
        );
    }
    if let Some(format) = bc::Format::from_tex_id(format) {
        return bc::decode(&bytes, mip_width, mip_height, format, asset, limits);
    }
    if format == 8 {
        let expected = rgba_len(mip_width, mip_height, asset, limits)? / 2;
        if bytes.len() != expected {
            return Err(invalid(asset, "RG88 mip length disagrees with dimensions"));
        }
        let rgba = if flags & FLAG_ALPHA_PRIORITY != 0 {
            let mut rgba = Vec::with_capacity(expected * 2);
            rgba.extend(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .flat_map(|&[r, g]| [r, r, r, g]),
            );
            rgba
        } else {
            TexelLayout::Rg8
                .rgba_level([mip_width, mip_height], &bytes)
                .ok_or_else(|| invalid(asset, "RG88 mip expansion overflow"))?
                .into_owned()
        };
        return Ok(DecodedImage {
            width: mip_width,
            height: mip_height,
            rgba,
        });
    }
    if format == 9 {
        if flags & FLAG_ALPHA_PRIORITY != 0 {
            return Err(unsupported(asset, "R8 alpha-priority texture"));
        }
        let expected = rgba_len(mip_width, mip_height, asset, limits)? / 4;
        if bytes.len() != expected {
            return Err(invalid(asset, "R8 mip length disagrees with dimensions"));
        }
        return Ok(DecodedImage {
            width: mip_width,
            height: mip_height,
            rgba: TexelLayout::R8
                .rgba_level([mip_width, mip_height], &bytes)
                .ok_or_else(|| invalid(asset, "R8 mip expansion overflow"))?
                .into_owned(),
        });
    }
    if format != 0 {
        return Err(unsupported(asset, format!("raw TEX format {format}")));
    }
    let expected = rgba_len(mip_width, mip_height, asset, limits)?;
    if bytes.len() != expected {
        return Err(invalid(
            asset,
            format!("RGBA8 mip expected {expected} bytes, found {}", bytes.len()),
        ));
    }
    // Raw TEX stores RGBA bytes despite Wallpaper Engine's legacy ARGB8888 name.
    Ok(DecodedImage {
        width: mip_width,
        height: mip_height,
        rgba: bytes,
    })
}

fn embedded_reader(
    bytes: &[u8],
    embedded: u32,
    limits: Limits,
) -> image::ImageReader<Cursor<&[u8]>> {
    let format = if embedded == 2 {
        image::ImageFormat::Jpeg
    } else {
        image::ImageFormat::Png
    };
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    let mut decode_limits = image::Limits::default();
    decode_limits.max_image_width = Some(limits.texture_side);
    decode_limits.max_image_height = Some(limits.texture_side);
    decode_limits.max_alloc = Some(limits.decoded_bytes as u64);
    reader.limits(decode_limits);
    reader
}

#[cfg(test)]
thread_local! {
    static EMBEDDED_DECODE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Decodes one embedded image, or takes its pixels from the host's `images`.
fn decode_embedded(
    bytes: &Arc<Vec<u8>>,
    embedded: u32,
    extent: [u32; 2],
    asset: &str,
    limits: Limits,
    images: Option<&dyn DecodedImages>,
) -> Result<DecodedImage, ContentError> {
    let [width, height] = extent;
    let image = EncodedImage {
        bytes: Arc::clone(bytes),
        kind: embedded,
        extent,
        limits,
        pixel_bytes: rgba_len(width, height, asset, limits)?,
    };
    Ok(DecodedImage {
        width,
        height,
        rgba: decoded_images::pixels(images, &image, asset)?,
    })
}

pub(crate) fn decode_pixels(
    bytes: &[u8],
    embedded: u32,
    extent: [u32; 2],
    asset: &str,
    limits: Limits,
) -> Result<Vec<u8>, ContentError> {
    #[cfg(test)]
    EMBEDDED_DECODE_CALLS.set(EMBEDDED_DECODE_CALLS.get() + 1);
    let decoded = embedded_reader(bytes, embedded, limits)
        .decode()
        .map_err(|e| invalid(asset, format!("image decode: {e}")))?;
    check_embedded_extent([decoded.width(), decoded.height()], extent, asset, limits)?;
    Ok(decoded.into_rgba8().into_raw())
}

fn check_embedded_extent(
    actual: [u32; 2],
    expected: [u32; 2],
    asset: &str,
    limits: Limits,
) -> Result<(), ContentError> {
    if actual != expected {
        return Err(invalid(
            asset,
            "embedded image dimensions disagree with mip header",
        ));
    }
    rgba_len(actual[0], actual[1], asset, limits)?;
    Ok(())
}

fn check_dimensions(
    width: u32,
    height: u32,
    asset: &str,
    limits: Limits,
) -> Result<(), ContentError> {
    if width == 0 || height == 0 || width > limits.texture_side || height > limits.texture_side {
        return Err(invalid(
            asset,
            format!("texture dimensions {width}x{height} exceed limits"),
        ));
    }
    Ok(())
}

pub(crate) fn with_scene_budget_context(
    error: ContentError,
    used: usize,
    original_limits: Limits,
) -> ContentError {
    match error {
        ContentError::Invalid { asset, reason } => ContentError::Invalid {
            asset,
            reason: format!(
                "{reason} (scene used: {used}, scene cap: {}, original asset cap: {})",
                original_limits.scene_decoded_bytes, original_limits.decoded_bytes
            ),
        },
        other => other,
    }
}

fn rgba_len(width: u32, height: u32, asset: &str, limits: Limits) -> Result<usize, ContentError> {
    pixel_len(width, height, asset, limits, TexelLayout::Rgba8)
}

fn pixel_len(
    width: u32,
    height: u32,
    asset: &str,
    limits: Limits,
    texels: TexelLayout,
) -> Result<usize, ContentError> {
    check_dimensions(width, height, asset, limits)?;
    let size = texels
        .level_bytes([width, height])
        .and_then(|bytes| usize::try_from(bytes).ok())
        .filter(|&bytes| bytes <= isize::MAX as usize)
        .ok_or_else(|| invalid(asset, "pixel size overflow"))?;
    if size > limits.decoded_bytes {
        let layout = match texels {
            TexelLayout::Rgba8 => "RGBA",
            TexelLayout::R8 => "R8",
            TexelLayout::Rg8 => "RG88",
            TexelLayout::Bc1 => "BC1",
            TexelLayout::Bc2 => "BC2",
            TexelLayout::Bc3 => "BC3",
        };
        return Err(invalid(
            asset,
            format!(
                "decoded image exceeds byte limit (requested {layout} bytes: {size}, effective asset cap: {})",
                limits.decoded_bytes
            ),
        ));
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tex(compression: u32, declared: u32, bytes: &[u8]) -> Vec<u8> {
        tex_page(0, [2, 1], compression, declared, bytes)
    }

    fn tex_page(
        format: u32,
        [width, height]: [u32; 2],
        compression: u32,
        declared: u32,
        bytes: &[u8],
    ) -> Vec<u8> {
        let mut out = storage_header(
            b"TEXV0005\0",
            b"TEXI0001\0",
            [format, FLAG_CLAMP_UVS, width, height, width, height, 0],
        );
        out.extend_from_slice(b"TEXB0002\0");
        for n in [
            1,
            1,
            width,
            height,
            compression,
            declared,
            bytes.len() as u32,
        ] {
            out.extend_from_slice(&n.to_le_bytes());
        }
        out.extend_from_slice(bytes);
        out
    }

    fn encoded_png(size: [u32; 2], pixels: &[u8]) -> Vec<u8> {
        let image = image::RgbaImage::from_raw(size[0], size[1], pixels.to_vec()).unwrap();
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        encoded.into_inner()
    }

    fn embedded_tex(format: u32, bytes: &[u8]) -> Vec<u8> {
        let mut data = tex(0, 0, bytes);
        data[46..55].copy_from_slice(b"TEXB0003\0");
        data.splice(59..59, format.to_le_bytes());
        data[26..30].copy_from_slice(&4u32.to_le_bytes());
        data[30..34].copy_from_slice(&4u32.to_le_bytes());
        data
    }

    /// TEXB0004 = TEXB0003 plus a u32 MP4 marker after the FreeImage id.
    fn texb4(embedded: u32, mp4: u32, bytes: &[u8]) -> Vec<u8> {
        let mut data = tex(0, 0, bytes);
        data[46..55].copy_from_slice(b"TEXB0004\0");
        data.splice(59..59, [embedded.to_le_bytes(), mp4.to_le_bytes()].concat());
        data
    }

    fn storage_header(texv: &[u8], texi: &[u8], words: [u32; 7]) -> Vec<u8> {
        let mut header = [texv, texi].concat();
        for word in words {
            header.extend_from_slice(&word.to_le_bytes());
        }
        header
    }

    #[test]
    fn r8_material_page_rejects_wrong_declared_length_before_lz4() {
        let limits = Limits::default();
        let declared = u32::try_from(limits.decoded_bytes).unwrap();
        // The LZ4 token announces a literal byte that the payload lacks.
        let data = tex_page(9, [2, 2], 1, declared, &[0x10]);
        let error = decode_material_page(&data, "mask.tex", limits, None)
            .unwrap_err()
            .into_content();
        let expected =
            format!("declared R8 mip length {declared} disagrees with 2x2 (expected 4 bytes)");
        assert!(
            matches!(&error, ContentError::Invalid { reason, .. } if reason == &expected),
            "{error}"
        );
    }

    #[test]
    fn r8_material_page_rejects_wrong_raw_length() {
        let data = tex_page(9, [2, 2], 0, 0, &[0; 5]);
        let error = decode_material_page(&data, "mask.tex", Limits::default(), None)
            .unwrap_err()
            .into_content();
        assert!(
            matches!(
                &error,
                ContentError::Invalid { reason, .. }
                    if reason == "raw R8 mip length 5 disagrees with 2x2 (expected 4 bytes)"
            ),
            "{error}"
        );
    }

    #[test]
    fn r8_material_page_decodes_exact_raw_and_lz4_lengths() {
        let pixels = [3, 7, 11, 19];
        for data in [
            tex_page(9, [2, 2], 0, 0, &pixels),
            tex_page(9, [2, 2], 1, 4, &lz4_flex::block::compress(&pixels)),
        ] {
            let page = decode_material_page(&data, "mask.tex", Limits::default(), None).unwrap();
            assert_eq!(page.texels, TexelLayout::R8);
            assert_eq!(page.info.mip_extents, [[2, 2]]);
            assert_eq!(page.mips[0].bytes, pixels);
        }
    }

    #[test]
    fn large_r8_storage_header_and_native_material_page_fit() {
        let extent = [8192, 4608];
        let decoded_len = extent[0] * extent[1];
        let compressed = lz4_flex::block::compress(&vec![0; decoded_len as usize]);
        let mut data = tex_page(9, extent, 1, decoded_len, &compressed);
        let limits = Limits::default();

        let storage =
            read_texture_storage(&data[..TEXTURE_STORAGE_HEADER_BYTES], "mask.tex", limits)
                .unwrap();
        assert_eq!(storage.storage, extent);

        let page = decode_material_page(&data, "mask.tex", limits, None).unwrap();
        assert_eq!(page.texels, TexelLayout::R8);
        assert_eq!(page.info.mip_extents, [extent]);
        assert_eq!(page.mips[0].bytes.len(), decoded_len as usize);

        data[18..22].copy_from_slice(&0u32.to_le_bytes());
        let error = decode_material_page(&data, "rgba.tex", limits, None)
            .unwrap_err()
            .into_content();
        assert!(
            matches!(
                &error,
                ContentError::Invalid { reason, .. }
                    if reason.starts_with("decoded image exceeds byte limit (requested RGBA bytes:")
            ),
            "{error}"
        );
    }

    #[test]
    fn storage_reads_only_the_fixed_header_of_every_container() {
        let words = [7, FLAG_CLAMP_UVS, 2048, 1024, 1920, 1000, 0];
        let header = storage_header(b"TEXV0005\0", b"TEXI0001\0", words);
        assert_eq!(header.len(), TEXTURE_STORAGE_HEADER_BYTES);
        let expected = TextureStorage {
            format: 7,
            flags: FLAG_CLAMP_UVS,
            storage: [2048, 1024],
            logical: [1920, 1000],
        };
        let limits = Limits::default();
        assert_eq!(
            read_texture_storage(&header, "a.tex", limits).unwrap(),
            expected
        );
        // Every container version and even a video one: nothing past the
        // fixed header is read.
        for container in [
            &b"TEXB0001\0"[..],
            b"TEXB0002\0",
            b"TEXB0003\0",
            b"TEXB0004\0",
        ] {
            let mut file = header.clone();
            file.extend_from_slice(container);
            file.extend_from_slice(&[0xff; 64]);
            assert_eq!(
                read_texture_storage(&file, "a.tex", limits).unwrap(),
                expected
            );
        }
        // The decoder starts with the same parse.
        let full = tex(0, 0, &[0; 16]);
        let storage = read_texture_storage(&full, "a.tex", limits).unwrap();
        assert_eq!((storage.storage, storage.logical), ([2, 1], [2, 1]));
    }

    #[test]
    fn storage_refuses_unknown_versions_truncation_and_oversize() {
        let limits = Limits::default();
        let words = [0, 0, 64, 64, 64, 64, 0];
        for (texv, texi) in [
            (&b"TEXV0004\0"[..], &b"TEXI0001\0"[..]),
            (b"TEXV0006\0", b"TEXI0001\0"),
            (b"TEXV0005\0", b"TEXI0002\0"),
        ] {
            let header = storage_header(texv, texi, words);
            let error = read_texture_storage(&header, "a.tex", limits).unwrap_err();
            assert!(matches!(error, ContentError::Invalid { .. }), "{error}");
        }
        let header = storage_header(b"TEXV0005\0", b"TEXI0001\0", words);
        let error = read_texture_storage(&header[..header.len() - 1], "a.tex", limits).unwrap_err();
        assert!(matches!(error, ContentError::Invalid { .. }), "{error}");
        let side = limits.texture_side + 1;
        let header = storage_header(b"TEXV0005\0", b"TEXI0001\0", [0, 0, side, 64, 64, 64, 0]);
        let error = read_texture_storage(&header, "a.tex", limits).unwrap_err();
        assert!(matches!(error, ContentError::Invalid { .. }), "{error}");
    }

    #[test]
    fn texb0004_without_video_decodes_with_the_texb0003_mip_layout() {
        let px = [255, 0, 0, 255, 0, 7, 200, 9];
        let raw = texb4(u32::MAX, 0, &px);
        assert_eq!(
            decode_texture(&raw, "b4.tex", Limits::default())
                .unwrap()
                .rgba,
            px
        );
        let material = decode_material_texture(&raw, "b4.tex", Limits::default()).unwrap();
        assert_eq!(material.info.storage, [2, 1]);
        assert_eq!(material.mips[0].bytes, px);
        let lz4 = {
            let mut data = texb4(u32::MAX, 0, &lz4_flex::block::compress(&px));
            // compression=1, declared length 8: offsets follow the 8-byte B4 fields.
            data[79..83].copy_from_slice(&1u32.to_le_bytes());
            data[83..87].copy_from_slice(&8u32.to_le_bytes());
            data
        };
        assert_eq!(
            decode_texture(&lz4, "b4.tex", Limits::default())
                .unwrap()
                .rgba,
            px
        );
        let png = encoded_png([2, 1], &px);
        let mut embedded = texb4(13, 0, &png);
        embedded[26..30].copy_from_slice(&4u32.to_le_bytes());
        let decoded = decode_material_texture(&embedded, "b4.tex", Limits::default()).unwrap();
        assert_eq!(decoded.info.storage, [2, 1]);
        assert_eq!(decoded.mips[0].bytes, px);
        for n in 0..raw.len() {
            assert!(decode_texture(&raw[..n], "b4.tex", Limits::default()).is_err());
        }
    }

    #[test]
    fn texb0004_video_markers_are_refused_before_payload_and_bad_markers_are_invalid() {
        for (embedded, mp4) in [(u32::MAX, 1), (13, 1), (FIF_MP4, 0)] {
            let error = decode_texture(&texb4(embedded, mp4, &[0; 8]), "v.tex", Limits::default())
                .unwrap_err();
            assert!(
                matches!(&error, ContentError::Unsupported { feature, .. } if feature == VIDEO_SLOT_ZERO_ONLY),
                "{error}"
            );
        }
        let error =
            decode_texture(&texb4(u32::MAX, 2, &[0; 8]), "v.tex", Limits::default()).unwrap_err();
        assert!(matches!(error, ContentError::Invalid { .. }));
        let mut video = tex(0, 0, &[0; 8]);
        video[22..26].copy_from_slice(&(FLAG_VIDEO | FLAG_CLAMP_UVS).to_le_bytes());
        assert!(
            decode_texture(&video, "v.tex", Limits::default())
                .unwrap_err()
                .to_string()
                .contains(VIDEO_SLOT_ZERO_ONLY)
        );
    }

    #[test]
    fn embedded_texture_resolution_uses_uploaded_extent_not_padded_header() {
        let image = image::RgbaImage::from_raw(2, 1, vec![17; 8]).unwrap();
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let mut data = tex(0, 0, png.get_ref());
        data[46..55].copy_from_slice(b"TEXB0003\0");
        data.splice(59..59, 13u32.to_le_bytes());
        data[26..30].copy_from_slice(&4u32.to_le_bytes());
        data[30..34].copy_from_slice(&4u32.to_le_bytes());
        let limits = Limits {
            decoded_bytes: 8,
            ..Limits::default()
        };
        let decoded = decode_texture(&data, "original.png.tex", limits).unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(decoded.rgba, vec![17; 8]);
        let texture = decode_material_texture(&data, "original.png.tex", limits).unwrap();
        assert_eq!(texture.info.storage, [2, 1]);
        assert_eq!(texture.info.logical, [2, 1]);
        assert_eq!(texture.mips[0].bytes, vec![17; 8]);
    }

    #[test]
    fn embedded_jpeg_uses_actual_extent_and_exact_black_pixels_with_tiny_budget() {
        let image = image::RgbImage::from_raw(2, 1, vec![0; 6]).unwrap();
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut encoded, image::ImageFormat::Jpeg)
            .unwrap();
        let data = embedded_tex(2, encoded.get_ref());
        let limits = Limits {
            decoded_bytes: 8,
            ..Limits::default()
        };
        let expected = [0, 0, 0, 255, 0, 0, 0, 255];
        let decoded = decode_texture(&data, "authored-black.tex", limits).unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(decoded.rgba, expected);
        let texture = decode_material_texture(&data, "authored-black.tex", limits).unwrap();
        assert_eq!(texture.info.storage, [2, 1]);
        assert_eq!(texture.info.logical, [2, 1]);
        assert_eq!(texture.mips[0].bytes, expected);
    }

    #[test]
    fn embedded_allocation_dimension_and_remaining_budget_guards_still_refuse() {
        let pixels = [255, 0, 0, 255, 0, 0, 255, 128];
        let data = embedded_tex(13, &encoded_png([2, 1], &pixels));
        let limits = Limits {
            decoded_bytes: 8,
            ..Limits::default()
        };
        let mut mismatch = data.clone();
        // Equal byte count, different shape: the decoder must agree with the mip header.
        mismatch[67..71].copy_from_slice(&1u32.to_le_bytes());
        mismatch[71..75].copy_from_slice(&2u32.to_le_bytes());
        let mut understated = data.clone();
        // Both TEX dimensions claim one pixel; the real PNG still requires two.
        understated[34..38].copy_from_slice(&1u32.to_le_bytes());
        understated[67..71].copy_from_slice(&1u32.to_le_bytes());
        for all_mips in [false, true] {
            let error = decode(&mismatch, "mismatch.tex", limits, all_mips).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("embedded image dimensions disagree")
            );
            let error = decode(
                &understated,
                "understated.tex",
                Limits {
                    decoded_bytes: 4,
                    ..limits
                },
                all_mips,
            )
            .unwrap_err();
            assert!(error.to_string().contains("image decode:"));
            // The scene loader passes min(per-image cap, remaining scene budget).
            let error = decode(
                &data,
                "remaining-budget.tex",
                Limits {
                    decoded_bytes: 7,
                    ..limits
                },
                all_mips,
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("decoded image exceeds byte limit")
            );
        }
    }

    #[test]
    fn embedded_padded_header_must_still_be_well_formed_and_dimension_bounded() {
        let data = embedded_tex(13, &encoded_png([2, 1], &[17; 8]));
        let limits = Limits {
            decoded_bytes: 8,
            ..Limits::default()
        };
        let mut zero = data.clone();
        zero[26..30].copy_from_slice(&0u32.to_le_bytes());
        let mut oversized = data.clone();
        oversized[30..34].copy_from_slice(&(limits.texture_side + 1).to_le_bytes());
        let mut bad_block = data.clone();
        bad_block[46..55].copy_from_slice(b"TEXB9999\0");
        let mut bad_format = data.clone();
        bad_format[59..63].copy_from_slice(&999u32.to_le_bytes());
        for all_mips in [false, true] {
            for bytes in [&zero[..], &oversized, &bad_block, &bad_format, &data[..86]] {
                assert!(decode(bytes, "malformed.tex", limits, all_mips).is_err());
            }
        }
    }

    #[test]
    fn embedded_mip_sum_is_reserved_before_decode_and_static_return_stays_level_zero() {
        let first = [255, 0, 0, 255, 0, 0, 255, 128];
        let second = [47, 53, 71, 127];
        let mut data = embedded_tex(13, &encoded_png([2, 1], &first));
        let encoded = encoded_png([1, 1], &second);
        data[63..67].copy_from_slice(&2u32.to_le_bytes());
        for n in [1u32, 1, 0, 0, encoded.len() as u32] {
            data.extend_from_slice(&n.to_le_bytes());
        }
        data.extend_from_slice(&encoded);
        let limits = Limits {
            decoded_bytes: 12,
            ..Limits::default()
        };
        let texture = decode_material_texture(&data, "embedded-mips.tex", limits).unwrap();
        assert_eq!(texture.info.storage, [2, 1]);
        assert_eq!(texture.info.mip_extents, [[2, 1], [1, 1]]);
        assert_eq!(texture.mips[0].bytes, first);
        assert_eq!(texture.mips[1].bytes, second);
        let tight = Limits {
            decoded_bytes: 8,
            ..limits
        };
        assert!(
            decode_material_texture(&data, "embedded-mips.tex", tight)
                .unwrap_err()
                .to_string()
                .contains("all decoded mips exceed byte limit")
        );
        let static_image = decode_texture(&data, "embedded-mips.tex", tight).unwrap();
        assert_eq!((static_image.width, static_image.height), (2, 1));
        assert_eq!(static_image.rgba, first);
        let mut bad_chain = data;
        let second_header = bad_chain.len() - encoded.len() - 20;
        bad_chain[second_header..second_header + 4].copy_from_slice(&2u32.to_le_bytes());
        assert!(
            decode_material_texture(&bad_chain, "bad-chain.tex", limits)
                .unwrap_err()
                .to_string()
                .contains("mip extent disagrees with storage chain")
        );
    }

    #[test]
    fn layer_source_validates_the_whole_chain_but_retains_only_level_zero() {
        let first = [255, 0, 0, 255, 0, 0, 255, 128];
        let mut data = embedded_tex(13, &encoded_png([2, 1], &first));
        // Lower level payload is not a decodable image: it is never decoded.
        let garbage = [0xde, 0xad, 0xbe, 0xef];
        data[63..67].copy_from_slice(&2u32.to_le_bytes());
        for n in [1u32, 1, 0, 0, garbage.len() as u32] {
            data.extend_from_slice(&n.to_le_bytes());
        }
        data.extend_from_slice(&garbage);
        // Budget admits mip zero only (8 bytes), not the whole chain (12).
        let limits = Limits {
            decoded_bytes: 8,
            ..Limits::default()
        };
        let texture = decode_layer_source_page(&data, "layer.tex", limits, None).unwrap();
        assert_eq!(texture.mips.len(), 1);
        assert_eq!(texture.mips[0].bytes, first);
        assert_eq!(texture.info.storage, [2, 1]);
        assert_eq!(texture.info.mip_extents, [[2, 1]]);
        assert!(decode_material_texture(&data, "layer.tex", limits).is_err());
        // The chain is still validated structurally.
        let mut bad_chain = data.clone();
        let second_header = bad_chain.len() - garbage.len() - 20;
        bad_chain[second_header..second_header + 4].copy_from_slice(&2u32.to_le_bytes());
        assert!(
            decode_layer_source_page(&bad_chain, "bad-chain.tex", limits, None)
                .unwrap_err()
                .to_string()
                .contains("mip extent disagrees with storage chain")
        );
        // Sampler/resource flags keep the material admission.
        let mut flagged = data;
        flagged[22..26].copy_from_slice(&(FLAG_CLAMP_UVS | 8).to_le_bytes());
        assert!(
            decode_layer_source_page(&flagged, "flagged.tex", limits, None)
                .unwrap_err()
                .to_string()
                .contains("TEX sampler/resource flags")
        );
    }

    #[test]
    fn raw_storage_budget_and_unknown_format_admission_are_unchanged() {
        let mut padded = tex(0, 0, &[17; 8]);
        padded[26..30].copy_from_slice(&4u32.to_le_bytes());
        padded[30..34].copy_from_slice(&4u32.to_le_bytes());
        let limits = Limits {
            decoded_bytes: 8,
            ..Limits::default()
        };
        assert!(
            decode_texture(&padded, "padded-raw.tex", limits)
                .unwrap_err()
                .to_string()
                .contains("decoded image exceeds byte limit")
        );
        assert!(decode_material_texture(&padded, "padded-raw.tex", limits).is_err());
        // Formats outside the implemented raw/BC set remain explicit refusals.
        let mut data = tex(0, 0, &[0; 8]);
        data[18..22].copy_from_slice(&5u32.to_le_bytes());
        for all_mips in [false, true] {
            let error = decode(&data, "unknown.tex", Limits::default(), all_mips).unwrap_err();
            assert!(matches!(&error, ContentError::Unsupported { .. }));
            assert!(error.to_string().contains("raw TEX format 5"));
        }
    }

    #[test]
    fn full_texture_preserves_mips_and_enforces_sum_before_second_decode() {
        let mut data = b"TEXV0005\0TEXI0001\0".to_vec();
        for n in [0u32, 3, 4, 4, 3, 3, 0] {
            data.extend_from_slice(&n.to_le_bytes());
        }
        data.extend_from_slice(b"TEXB0002\0");
        for n in [1u32, 2] {
            data.extend_from_slice(&n.to_le_bytes());
        }
        for (side, bytes) in [(4u32, vec![31; 64]), (2, vec![47; 16])] {
            for n in [side, side, 0, 0, bytes.len() as u32] {
                data.extend_from_slice(&n.to_le_bytes());
            }
            data.extend_from_slice(&bytes);
        }
        let texture = decode_material_texture(&data, "mips.tex", Limits::default()).unwrap();
        assert_eq!(texture.info.logical, [3, 3]);
        assert_eq!(texture.info.sampling.mag, crate::TextureFilter::Nearest);
        assert_eq!(
            texture.info.sampling.address,
            crate::TextureAddress::ClampToEdge
        );
        assert_eq!(texture.info.mip_extents, [[4, 4], [2, 2]]);
        assert_eq!(texture.mips[1].bytes, vec![47; 16]);
        assert!(
            decode_material_texture(
                &data,
                "mips.tex",
                Limits {
                    decoded_bytes: 64,
                    ..Limits::default()
                }
            )
            .unwrap_err()
            .to_string()
            .contains("all decoded mips")
        );
        // The legacy first-level API still has its original budget/return contract.
        assert_eq!(
            decode_texture(
                &data,
                "mips.tex",
                Limits {
                    decoded_bytes: 64,
                    ..Limits::default()
                }
            )
            .unwrap()
            .rgba
            .len(),
            64
        );
    }

    #[test]
    fn mask_decode_crops_padded_storage_to_logical_extent() {
        // 4x2 storage padding a 3x1 authored mask; each pixel's red is its index.
        let pixels: Vec<u8> = (0..8u8).flat_map(|i| [i, 0, 0, 255]).collect();
        let mut data = Vec::new();
        data.extend_from_slice(b"TEXV0005\0TEXI0001\0");
        for n in [0u32, 2, 4, 2, 3, 1, 0] {
            data.extend_from_slice(&n.to_le_bytes());
        }
        data.extend_from_slice(b"TEXB0002\0");
        for n in [1u32, 1, 4, 2, 0, 0, pixels.len() as u32] {
            data.extend_from_slice(&n.to_le_bytes());
        }
        data.extend_from_slice(&pixels);
        let storage = decode_texture(&data, "mask.tex", Limits::default()).unwrap();
        assert_eq!([storage.width, storage.height], [4, 2]);
        let mask = decode_mask(&data, "mask.tex", Limits::default()).unwrap();
        assert_eq!([mask.width, mask.height], [3, 1]);
        let reds: Vec<u8> = mask.rgba.as_chunks::<4>().0.iter().map(|p| p[0]).collect();
        assert_eq!(reds, [0, 1, 2], "top-left logical rectangle, no padding");
        // An unpadded texture is returned unchanged.
        let plain = tex(0, 0, &[9; 8]);
        let unchanged = decode_mask(&plain, "plain.tex", Limits::default()).unwrap();
        assert_eq!([unchanged.width, unchanged.height], [2, 1]);
    }

    #[test]
    fn decodes_raw_and_lz4_rgba_without_channel_swaps() {
        let px = [255, 0, 0, 255, 0, 7, 200, 9];
        for data in [tex(0, 0, &px), tex(1, 8, &lz4_flex::block::compress(&px))] {
            let image = decode_texture(&data, "fixture.tex", Limits::default()).unwrap();
            assert_eq!((image.width, image.height), (2, 1));
            assert_eq!(image.rgba, px);
            let material =
                decode_material_texture(&data, "fixture.tex", Limits::default()).unwrap();
            assert_eq!(material.info.storage, [2, 1]);
            assert_eq!(material.mips[0].bytes, px);
            for n in 0..data.len() {
                assert!(
                    decode_texture(&data[..n], "fixture.tex", Limits::default()).is_err(),
                    "truncated {n}"
                );
            }
        }
    }
    #[test]
    fn r8_masks_keep_red_and_check_exact_payload_before_expansion() {
        for compressed in [false, true] {
            let mut data = if compressed {
                tex(1, 2, &lz4_flex::block::compress(&[0, 173]))
            } else {
                tex(0, 0, &[0, 173])
            };
            data[18..22].copy_from_slice(&9u32.to_le_bytes());
            let image: crate::DecodedImage =
                crate::decode_texture(&data, "mask.tex", Limits::default()).unwrap();
            assert_eq!([image.width, image.height], [2, 1]);
            assert_eq!(image.rgba.len(), (4 * image.width * image.height) as usize);
            assert_eq!(image.rgba, [0, 0, 0, 255, 173, 0, 0, 255]);
            let material = decode_material_texture(&data, "mask.tex", Limits::default()).unwrap();
            assert_eq!(material.mips[0].bytes, [0, 0, 0, 255, 173, 0, 0, 255]);
            let mut page =
                decode_material_page(&data, "mask.tex", Limits::default(), None).unwrap();
            assert_eq!(page.texels, TexelLayout::R8);
            let mip: &crate::MaterialLevel = &page.mips[0];
            assert_eq!(mip.bytes.len(), 2);
            assert_eq!(mip.bytes, [0, 173]);
            {
                let rgba = page.rgba_level(0).unwrap();
                assert_eq!(rgba.len(), 8);
                assert_eq!(rgba.as_ref(), image.rgba.as_slice());
            }
            assert!(matches!(
                page.take_first_rgba_mip("mask.tex"),
                Err(ContentError::Invalid { .. })
            ));
        }
        let mut bad = tex(0, 0, &[1]);
        bad[18..22].copy_from_slice(&9u32.to_le_bytes());
        assert!(decode_texture(&bad, "mask.tex", Limits::default()).is_err());
        assert!(decode_material_page(&bad, "mask.tex", Limits::default(), None).is_err());
    }
    #[test]
    fn rg88_uses_authored_alpha_priority_and_validates_payload() {
        let raw = [17, 200, 90, 30];
        for (flags, layout, expected) in [
            (
                FLAG_CLAMP_UVS,
                TexelLayout::Rg8,
                [17, 200, 0, 255, 90, 30, 0, 255],
            ),
            (
                FLAG_ALPHA_PRIORITY,
                TexelLayout::Rgba8,
                [17, 17, 17, 200, 90, 90, 90, 30],
            ),
        ] {
            let mut data = tex(0, 0, &raw);
            data[18..22].copy_from_slice(&8u32.to_le_bytes());
            data[22..26].copy_from_slice(&flags.to_le_bytes());
            let image = decode_texture(&data, "rg.tex", Limits::default()).unwrap();
            assert_eq!(image.rgba, expected);
            let material = decode_material_texture(&data, "rg.tex", Limits::default()).unwrap();
            assert_eq!(material.mips[0].bytes, expected);
            let page = decode_material_page(&data, "rg.tex", Limits::default(), None).unwrap();
            let stored = if layout == TexelLayout::Rg8 {
                raw.as_slice()
            } else {
                expected.as_slice()
            };
            assert_eq!(page.texels, layout);
            assert_eq!([page.mips[0].width, page.mips[0].height], [2, 1]);
            assert_eq!(page.mips[0].bytes.len(), stored.len());
            assert_eq!(page.mips[0].bytes, stored);
            let rgba = page.rgba_level(0).unwrap();
            assert_eq!(rgba.len(), 8);
            assert_eq!(rgba.as_ref(), image.rgba.as_slice());
        }
        let mut data = tex(0, 0, &[17, 200, 90]);
        data[18..22].copy_from_slice(&8u32.to_le_bytes());
        assert!(decode_texture(&data, "rg.tex", Limits::default()).is_err());
        assert!(decode_material_page(&data, "rg.tex", Limits::default(), None).is_err());
    }

    #[test]
    fn r8_material_page_admits_exact_native_byte_budget() {
        let mut data = tex(0, 0, &[11, 123]);
        data[18..22].copy_from_slice(&9u32.to_le_bytes());
        let mut limits = Limits {
            decoded_bytes: 2,
            ..Limits::default()
        };
        let page = decode_material_page(&data, "mask.tex", limits, None).unwrap();
        assert_eq!(page.info.storage, [2, 1]);
        assert_eq!(page.mips[0].bytes.len(), 2);
        assert!(decode_layer_source_page(&data, "mask.tex", limits, None).is_err());
        limits.decoded_bytes -= 1;
        let error = decode_material_page(&data, "mask.tex", limits, None)
            .unwrap_err()
            .into_content();
        assert!(
            error.to_string().contains("requested R8 bytes: 2"),
            "{error}"
        );
    }
    #[test]
    fn component_mask_flag_is_inert_on_rgba8888_and_refused_elsewhere() {
        // Decision `scene/tex-editor-flag-rgba8888`: 0x100000 (2311315748 PBR mask, flags 0x100002) decodes
        // exactly like the same RGBA8888 texture without it.
        let pixels = [10, 20, 30, 40, 50, 60, 70, 80];
        let plain = tex(0, 0, &pixels);
        let mut flagged = plain.clone();
        flagged[22..26].copy_from_slice(&(FLAG_CLAMP_UVS | FLAG_COMPONENT_MASK).to_le_bytes());
        let base = decode_material_texture(&plain, "mask.tex", Limits::default()).unwrap();
        let mask = decode_material_texture(&flagged, "mask.tex", Limits::default()).unwrap();
        assert_eq!(mask.mips, base.mips);
        assert_eq!(mask.mips[0].bytes, pixels);
        // Where channels are expanded (RG88, R8) the flag could change them.
        for format in [8u32, 9] {
            let mut data = tex(0, 0, &pixels[..if format == 8 { 4 } else { 2 }]);
            data[18..22].copy_from_slice(&format.to_le_bytes());
            data[22..26].copy_from_slice(&FLAG_COMPONENT_MASK.to_le_bytes());
            assert!(
                decode_material_texture(&data, "mask.tex", Limits::default())
                    .unwrap_err()
                    .to_string()
                    .contains("TEX sampler/resource flags"),
                "format {format}"
            );
        }
    }
    #[test]
    fn rejects_lz4_size_mismatch_unknown_compression_and_bombs() {
        for data in [
            tex(2, 8, &[0; 8]),
            tex(1, 9, &lz4_flex::block::compress(&[0; 8])),
            tex(1, u32::MAX, &[0]),
        ] {
            assert!(decode_texture(&data, "bad.tex", Limits::default()).is_err());
        }
    }

    #[test]
    fn embedded_freeimage_png_id_13_preserves_pixels_and_checks_dimensions() {
        let pixels = [255, 0, 0, 255, 0, 0, 255, 128];
        let image = image::RgbaImage::from_raw(2, 1, pixels.to_vec()).unwrap();
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let mut data = tex(0, 0, encoded.get_ref());
        data[46..55].copy_from_slice(b"TEXB0003\0");
        data.splice(59..59, 13u32.to_le_bytes());
        let decoded = decode_texture(&data, "png.tex", Limits::default()).unwrap();
        assert_eq!(decoded.rgba, pixels, "FreeImage format13 is PNG, not JPEG");
        data[67..71].copy_from_slice(&3u32.to_le_bytes());
        assert!(
            decode_texture(&data, "png.tex", Limits::default())
                .unwrap_err()
                .to_string()
                .contains("dimensions")
        );
    }
}
