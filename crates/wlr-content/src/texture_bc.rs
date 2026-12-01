//! Static RGBA S3TC blocks, following EXT_texture_compression_s3tc sections3.8.1.
//! RGB565 endpoints use bit replication; integer interpolation rounds down.
//! BC2/BC3 color blocks always use four colors, irrespective of endpoint order.

use crate::{ContentError, DecodedImage, Limits, TexelLayout, invalid};

#[derive(Clone, Copy)]
pub(super) enum Format {
    Bc1,
    Bc2,
    Bc3,
}

impl Format {
    pub(super) fn from_tex_id(id: u32) -> Option<Self> {
        match id {
            7 => Some(Self::Bc1),
            6 => Some(Self::Bc2),
            4 => Some(Self::Bc3),
            _ => None,
        }
    }

    pub(super) fn layout(self) -> TexelLayout {
        match self {
            Self::Bc1 => TexelLayout::Bc1,
            Self::Bc2 => TexelLayout::Bc2,
            Self::Bc3 => TexelLayout::Bc3,
        }
    }

    fn block_bytes(self) -> usize {
        match self {
            Self::Bc1 => 8,
            Self::Bc2 | Self::Bc3 => 16,
        }
    }
}

fn encoded_len(width: u32, height: u32, format: Format) -> Option<usize> {
    usize::try_from(format.layout().level_bytes([width, height])?).ok()
}

pub(super) fn decode(
    bytes: &[u8],
    width: u32,
    height: u32,
    format: Format,
    asset: &str,
    limits: Limits,
) -> Result<DecodedImage, ContentError> {
    // Validate the final allocation and exact encoded length before allocating.
    let output_len = super::rgba_len(width, height, asset, limits)?;
    let expected = encoded_len(width, height, format)
        .ok_or_else(|| invalid(asset, "BC block byte count overflow"))?;
    if bytes.len() != expected {
        return Err(invalid(
            asset,
            format!("BC mip expected {expected} bytes, found {}", bytes.len()),
        ));
    }
    Ok(DecodedImage {
        width,
        height,
        rgba: expand::<4>(bytes, [width, height], format, output_len),
    })
}

/// Expands a stored BC level into red (1 channel) or RGBA (4).
/// The caller has already checked both byte counts.
pub(crate) fn expand_level<const CHANNELS: usize>(
    bytes: &[u8],
    extent: [u32; 2],
    layout: TexelLayout,
    output_len: usize,
) -> Option<Vec<u8>> {
    let format = match layout {
        TexelLayout::Bc1 => Format::Bc1,
        TexelLayout::Bc2 => Format::Bc2,
        TexelLayout::Bc3 => Format::Bc3,
        TexelLayout::Rgba8 | TexelLayout::R8 | TexelLayout::Rg8 => return None,
    };
    Some(expand::<CHANNELS>(bytes, extent, format, output_len))
}

fn expand<const CHANNELS: usize>(
    bytes: &[u8],
    [width, height]: [u32; 2],
    format: Format,
    output_len: usize,
) -> Vec<u8> {
    let _trace = crate::load_trace::span(crate::load_trace::Phase::TextureDecodeBc);
    let width = width as usize;
    let height = height as usize;
    let columns = width.div_ceil(4);
    let mut output = vec![0; output_len];
    let (pixels, _) = output.as_chunks_mut::<CHANNELS>();
    for (index, block) in bytes.chunks_exact(format.block_bytes()).enumerate() {
        let color_offset = match format {
            Format::Bc1 => 0,
            Format::Bc2 | Format::Bc3 => 8,
        };
        let colors = colors(&block[color_offset..], matches!(format, Format::Bc1));
        let color_bits = u32::from_le_bytes([
            block[color_offset + 4],
            block[color_offset + 5],
            block[color_offset + 6],
            block[color_offset + 7],
        ]);
        let (alpha, alpha_bits) = if CHANNELS == 4 && matches!(format, Format::Bc3) {
            (
                alpha_table(block[0], block[1]),
                u64::from_le_bytes([
                    block[2], block[3], block[4], block[5], block[6], block[7], 0, 0,
                ]),
            )
        } else {
            ([0; 8], 0)
        };
        for texel in 0..16 {
            let x = index % columns * 4 + texel % 4;
            let y = index / columns * 4 + texel / 4;
            if x >= width || y >= height {
                continue;
            }
            let mut pixel = colors[((color_bits >> (texel * 2)) & 3) as usize];
            if CHANNELS == 4 {
                match format {
                    Format::Bc1 => {}
                    Format::Bc2 => {
                        pixel[3] = ((block[texel / 2] >> (texel % 2 * 4)) & 15) * 17;
                    }
                    Format::Bc3 => {
                        pixel[3] = alpha[((alpha_bits >> (texel * 3)) & 7) as usize];
                    }
                }
            }
            pixels[y * width + x].copy_from_slice(&pixel[..CHANNELS]);
        }
    }
    output
}

fn rgb565(value: u16) -> [u8; 4] {
    let red = ((value >> 11) & 31) as u8;
    let green = ((value >> 5) & 63) as u8;
    let blue = (value & 31) as u8;
    [
        (red << 3) | (red >> 2),
        (green << 2) | (green >> 4),
        (blue << 3) | (blue >> 2),
        255,
    ]
}

fn colors(block: &[u8], transparent_mode: bool) -> [[u8; 4]; 4] {
    let first = u16::from_le_bytes([block[0], block[1]]);
    let second = u16::from_le_bytes([block[2], block[3]]);
    let mut table = [rgb565(first), rgb565(second), [0, 0, 0, 255], [0; 4]];
    if !transparent_mode || first > second {
        table[3][3] = 255;
        for channel in 0..3 {
            let a = u16::from(table[0][channel]);
            let b = u16::from(table[1][channel]);
            table[2][channel] = ((2 * a + b) / 3) as u8;
            table[3][channel] = ((a + 2 * b) / 3) as u8;
        }
    } else {
        for channel in 0..3 {
            table[2][channel] =
                ((u16::from(table[0][channel]) + u16::from(table[1][channel])) / 2) as u8;
        }
    }
    table
}

fn alpha_table(first: u8, second: u8) -> [u8; 8] {
    let mut table = [first, second, 0, 0, 0, 0, 0, 255];
    let (last, denominator) = if first > second { (7, 7) } else { (5, 5) };
    for (index, alpha) in table.iter_mut().enumerate().take(last + 1).skip(2) {
        let weight = (index - 1) as u16;
        *alpha = (((denominator - weight) * u16::from(first) + weight * u16::from(second))
            / denominator) as u8;
    }
    table
}

#[cfg(test)]
#[path = "texture_bc_tests.rs"]
mod tests;
