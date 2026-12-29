//! The frame table (`TEXS`) at the end of a sprite sheet TEX, as it is stored.
//!
//! What a table may hold depends on who shows it: an image layer
//! (`texture_gif`) and a particle atlas (`texture_animation`) set their own bounds.

use crate::{ContentError, assets::Reader, invalid, unsupported};

/// Bytes of one record: page, time and six numbers of geometry.
pub(crate) const RECORD_BYTES: usize = 32;

/// Head of a table whose records take exactly the rest of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameTable {
    /// `TEXS0001`..`TEXS0003`.
    pub(crate) version: u8,
    pub(crate) count: usize,
    /// Extent of the picture; only version 3 stores it.
    pub(crate) canvas: Option<[u32; 2]>,
}

/// One frame. A point `(u, v)` of the picture, both in 0..1, is the pixel
/// `origin + u * axis_x + v * axis_y` of the page: the sum the engine's vertex
/// shaders make of `g_Texture0Translation` and `g_Texture0Rotation`. A turned
/// frame has its axes along the other sides of the page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct FrameRecord {
    pub(crate) page: u32,
    pub(crate) seconds: f32,
    pub(crate) origin: [f32; 2],
    pub(crate) axis_x: [f32; 2],
    pub(crate) axis_y: [f32; 2],
}

impl FrameTable {
    /// Reads the head of the table that `suffix` is, with at most `most` frames.
    ///
    /// # Errors
    /// Rejects another version, no frames or too many, and records that do not
    /// end with `suffix`.
    pub(crate) fn read<'suffix>(
        suffix: &'suffix [u8],
        asset: &'suffix str,
        most: usize,
    ) -> Result<(Self, Reader<'suffix>), ContentError> {
        let mut reader = Reader::new(suffix, asset);
        let version = match reader.take(9)? {
            b"TEXS0001\0" => 1,
            b"TEXS0002\0" => 2,
            b"TEXS0003\0" => 3,
            _ => return Err(unsupported(asset, "spritesheet table other than TEXS1..3")),
        };
        let count = reader.u32()? as usize;
        if !(1..=most).contains(&count) {
            return Err(unsupported(
                asset,
                format!("spritesheet with {count} frames (supported 1..{most})"),
            ));
        }
        let canvas = if version == 3 {
            Some([reader.u32()?, reader.u32()?])
        } else {
            None
        };
        if count.checked_mul(RECORD_BYTES) != Some(suffix.len() - reader.pos) {
            return Err(invalid(
                asset,
                "spritesheet frame table length or trailing bytes",
            ));
        }
        let table = Self {
            version,
            count,
            canvas,
        };
        Ok((table, reader))
    }

    /// Reads the next record: the origin, axis X (x, y), then axis Y (x, y).
    ///
    /// # Errors
    /// Rejects a truncated record.
    pub(crate) fn record(&self, reader: &mut Reader<'_>) -> Result<FrameRecord, ContentError> {
        let page = reader.u32()?;
        let seconds = f32::from_bits(reader.u32()?);
        let mut geometry = [0.; 6];
        for value in &mut geometry {
            let stored = reader.u32()?;
            // Version 1 stores integers.
            *value = if self.version == 1 {
                stored as f32
            } else {
                f32::from_bits(stored)
            };
        }
        let [x, y, xx, mut xy, mut yx, yy] = geometry;
        if self.version == 1 {
            // What the inner two numbers mean there is unknown.
            [xy, yx] = [0.; 2];
        }
        Ok(FrameRecord {
            page,
            seconds,
            origin: [x, y],
            axis_x: [xx, xy],
            axis_y: [yx, yy],
        })
    }
}
