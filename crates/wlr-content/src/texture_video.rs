//! Locates the bounded MP4 payload of a video TEX without decoding it
//! (decision `text/video-in-tex-out-of-process`).

use super::{
    Container, FLAG_VIDEO, check_sampler_flags, is_video, read_container, read_storage_fields,
    sampling,
};
use crate::assets::Reader;
use crate::{ContentError, Limits, TextureSampling, invalid, unsupported};

/// Where the MP4 stream of a video TEX lies and how its frames are presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VideoPayload {
    /// Byte offset of the MP4 stream inside the TEX file.
    pub(crate) offset: usize,
    /// Byte length of the MP4 stream.
    pub(crate) len: usize,
    /// Original image extent from TEXI: the quad size and the frame size.
    pub(crate) logical: [u32; 2],
    /// Allocated extent from TEXI; equals the single mip's extent.
    pub(crate) storage: [u32; 2],
    /// Sampler policy of the TEX flags, as for an ordinary TEX.
    pub(crate) sampling: TextureSampling,
}

/// Reads the TEX header through the mip table. `None` for a TEX without an MP4
/// payload; such a file is left to the ordinary decoder.
///
/// # Errors
/// A video TEX whose layout is not one uncompressed mip holding exactly one
/// MP4 stream (`ftyp` box first) inside the file and `limits.asset_bytes`.
pub(crate) fn video_payload(
    data: &[u8],
    asset: &str,
    limits: Limits,
) -> Result<Option<VideoPayload>, ContentError> {
    if data.len() > limits.asset_bytes {
        return Err(invalid(asset, "texture exceeds byte limit"));
    }
    let mut reader = Reader::new(data, asset);
    let header = read_storage_fields(&mut reader, asset, limits)?;
    let container = read_container(&mut reader, asset)?;
    if !is_video(header.flags, &container) {
        return Ok(None);
    }
    check_sampler_flags(header.flags, header.format, FLAG_VIDEO, asset)?;
    let Container {
        version, images, ..
    } = container;
    if images != 1 {
        return Err(unsupported(
            asset,
            format!("video texture with {images} images"),
        ));
    }
    let mips = reader.u32()?;
    if mips != 1 {
        return Err(unsupported(
            asset,
            format!("video texture with {mips} mips"),
        ));
    }
    let extent = [reader.u32()?, reader.u32()?];
    let (compression, declared) = if version >= 2 {
        (reader.u32()?, reader.u32()?)
    } else {
        (0, 0)
    };
    let len = reader.u32()? as usize;
    match compression {
        0 => {}
        1 => return Err(unsupported(asset, "LZ4-compressed video texture")),
        other => return Err(unsupported(asset, format!("compression {other}"))),
    }
    if declared != 0 {
        return Err(invalid(
            asset,
            format!("video texture declares {declared} decompressed bytes"),
        ));
    }
    if extent != header.storage {
        let [width, height] = extent;
        let [storage_width, storage_height] = header.storage;
        return Err(invalid(
            asset,
            format!(
                "video mip {width}x{height} disagrees with storage {storage_width}x{storage_height}"
            ),
        ));
    }
    if header.logical[0] > header.storage[0] || header.logical[1] > header.storage[1] {
        return Err(invalid(asset, "logical extent exceeds storage"));
    }
    if len == 0 {
        return Err(invalid(asset, "video texture has an empty MP4 payload"));
    }
    if len > limits.asset_bytes {
        return Err(invalid(asset, "video payload exceeds byte limit"));
    }
    let offset = reader.pos;
    let payload = reader.take(len)?;
    if payload.get(4..8) != Some(b"ftyp") {
        return Err(invalid(
            asset,
            "video payload does not begin with an MP4 ftyp box",
        ));
    }
    if reader.pos != data.len() {
        return Err(invalid(asset, "unexpected trailing TEX bytes"));
    }
    Ok(Some(VideoPayload {
        offset,
        len,
        logical: header.logical,
        storage: header.storage,
        sampling: sampling(header.flags),
    }))
}

#[cfg(test)]
#[path = "texture_video_tests.rs"]
mod tests;
