//! Bounded imported raster decoding and deterministic active-clock animation sampling.
//!
//! Callers supply bytes obtained through an existing asset/import authority. This
//! module never opens a path. GIF disposal uses image's full-canvas compositor;
//! transparent background disposal follows that decoder's web-compatible policy.
//! Zero GIF delays use a local 10 ms floor; positive delays remain exact.

use std::{io::Cursor, num::NonZeroU32, time::Duration};

use image::{AnimationDecoder, ImageDecoder, ImageFormat};

use crate::{ContentError, DecodedImage, Limits, invalid, unsupported};

// The observed imported GIF has 20 frames; bound metadata and retained surfaces.
const MAX_FRAMES: usize = 512;
const MAX_CYCLE: Duration = Duration::from_secs(86_400);
const ZERO_DELAY: Duration = Duration::from_millis(10);
const CHECKPOINT_BYTES: usize = 64 << 10;

/// Number of complete animation playthroughs, followed by the final frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AnimationRepeat {
    /// Restart after every cycle.
    Infinite,
    /// Play this many complete cycles, then retain the final frame.
    Finite(NonZeroU32),
}

#[derive(Debug, PartialEq, Eq)]
struct TimedFrame {
    image: DecodedImage,
    end: Duration,
}

/// Immutable full-canvas RGBA frames and strictly increasing cycle endpoints.
#[derive(Debug, PartialEq, Eq)]
pub struct DecodedAnimation {
    frames: Vec<TimedFrame>,
    repeat: AnimationRepeat,
    cycle: Duration,
    decoded_bytes: usize,
}

impl DecodedAnimation {
    /// Returns the logical canvas extent shared by every frame.
    pub fn extent(&self) -> [u32; 2] {
        [self.frames[0].image.width, self.frames[0].image.height]
    }

    /// Returns the number of retained full-canvas frames.
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// Returns retained RGBA bytes, excluding encoded data and decoder scratch.
    pub fn decoded_bytes(&self) -> usize {
        self.decoded_bytes
    }

    /// Returns the exact duration of one complete cycle.
    pub fn cycle_duration(&self) -> Duration {
        self.cycle
    }

    /// Returns the retained playthrough policy.
    pub fn repeat(&self) -> AnimationRepeat {
        self.repeat
    }

    /// Borrows the retained frames in authored order without copying pixels.
    pub fn frames(&self) -> impl ExactSizeIterator<Item = &DecodedImage> {
        self.frames.iter().map(|frame| &frame.image)
    }

    /// Selects a frame using the host's active, pause-aware clock.
    ///
    /// Exact endpoints select the following frame; an infinite cycle boundary
    /// selects frame zero. Backward samples require no mutable playback state.
    pub fn frame_index(&self, active_time: Duration) -> usize {
        let cycle = self.cycle.as_nanos();
        let time = active_time.as_nanos();
        if let AnimationRepeat::Finite(count) = self.repeat {
            // Both factors are bounded during construction (one day/u32 cycles).
            if time / cycle >= u128::from(count.get()) {
                return self.frames.len() - 1;
            }
        }
        let position = time % cycle;
        self.frames
            .partition_point(|frame| frame.end.as_nanos() <= position)
    }

    /// Borrows the selected full-canvas surface without copying its pixels.
    pub fn frame_at(&self, active_time: Duration) -> &DecodedImage {
        &self.frames[self.frame_index(active_time)].image
    }

    /// Builds an endlessly repeating animation from already decoded canvases.
    ///
    /// Every duration must be positive and every canvas must share the first
    /// frame's extent and exact RGBA length; the cycle is bounded by one day.
    pub(crate) fn repeating(
        frames: Vec<(DecodedImage, Duration)>,
        asset: &str,
    ) -> Result<Self, ContentError> {
        if frames.is_empty() || frames.len() > MAX_FRAMES {
            return Err(invalid(asset, "animation frame count outside 1..512"));
        }
        let extent = [frames[0].0.width, frames[0].0.height];
        let canvas = (extent[0] as usize)
            .checked_mul(extent[1] as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| invalid(asset, "animation canvas overflow"))?;
        let mut end = Duration::ZERO;
        let mut decoded_bytes = 0usize;
        let mut timed = Vec::new();
        timed
            .try_reserve_exact(frames.len())
            .map_err(|_| invalid(asset, "animation frame table allocation"))?;
        for (image, duration) in frames {
            if [image.width, image.height] != extent || image.rgba.len() != canvas {
                return Err(invalid(asset, "animation frame disagrees with canvas"));
            }
            if duration.is_zero() {
                return Err(invalid(asset, "animation frame duration must be positive"));
            }
            end = end
                .checked_add(duration)
                .filter(|end| *end <= MAX_CYCLE)
                .ok_or_else(|| invalid(asset, "animation cycle exceeds one day"))?;
            decoded_bytes = decoded_bytes
                .checked_add(canvas)
                .ok_or_else(|| invalid(asset, "animation byte sum overflow"))?;
            timed.push(TimedFrame { image, end });
        }
        Ok(Self {
            frames: timed,
            repeat: AnimationRepeat::Infinite,
            cycle: end,
            decoded_bytes,
        })
    }
}

/// Imported pixels, retaining animation rather than silently flattening it.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RawImage {
    /// A single decoded surface.
    Static(DecodedImage),
    /// Full-canvas surfaces sampled against active time.
    Animated(DecodedAnimation),
}

impl RawImage {
    /// Returns the logical image extent.
    pub fn extent(&self) -> [u32; 2] {
        match self {
            Self::Static(image) => [image.width, image.height],
            Self::Animated(animation) => animation.extent(),
        }
    }

    /// Returns retained RGBA bytes, excluding encoded input and decoder scratch.
    pub fn decoded_bytes(&self) -> usize {
        match self {
            Self::Static(image) => image.rgba.len(),
            Self::Animated(animation) => animation.decoded_bytes(),
        }
    }

    /// Returns the number of retained surfaces.
    pub fn frame_count(&self) -> usize {
        match self {
            Self::Static(_) => 1,
            Self::Animated(animation) => animation.frame_count(),
        }
    }

    /// Returns zero for static sources or the active animation frame index.
    pub fn frame_index(&self, active_time: Duration) -> usize {
        match self {
            Self::Static(_) => 0,
            Self::Animated(animation) => animation.frame_index(active_time),
        }
    }

    /// Borrows selected pixels without cloning buffers or advancing a decoder.
    pub fn frame_at(&self, active_time: Duration) -> &DecodedImage {
        match self {
            Self::Static(image) => image,
            Self::Animated(animation) => animation.frame_at(active_time),
        }
    }
}

/// Decodes authorized bytes by magic, independently of the diagnostic filename.
///
/// Supports PNG, JPEG, GIF and static WebP. APNG, animated WebP and GIF plain-text
/// graphics return capability errors. GIF repeat extensions count repetitions
/// after the first playthrough; an absent extension means a single playthrough.
///
/// Existing byte/dimension limits bound input and retained RGBA. GIF admission
/// reserves three full canvases for its compositor; still-image admission reserves
/// the output plus three canvases for known pixel conversion buffers. This covers
/// WebP's known VP8L/RGB/RGBA pixel buffers, not its entropy tables or all codec
/// allocations. Decoder limits are advisory; callers retain outer isolation for
/// hard process memory/time limits. GIFs admit at most 512 frames/one day per cycle.
///
/// `checkpoint` must check the caller's existing cancellation/deadline. It runs
/// during container preflight and before/after each decode. Codec internals are
/// synchronous and cannot be interrupted by a checkpoint in the middle of a frame.
///
/// # Errors
/// Reports malformed/over-budget data, unsupported animation and checkpoint errors.
pub fn decode_raw_image(
    data: &[u8],
    asset: &str,
    limits: Limits,
    checkpoint: &mut impl FnMut() -> Result<(), ContentError>,
) -> Result<RawImage, ContentError> {
    let _trace = crate::load_trace::span(crate::load_trace::Phase::TextureDecode);
    checkpoint()?;
    if data.len() > limits.asset_bytes {
        return Err(invalid(asset, "raw image exceeds encoded byte limit"));
    }
    let format = image::guess_format(data)
        .map_err(|_| unsupported(asset, "unrecognized imported image format"))?;
    let _image_trace = crate::load_trace::span(crate::load_trace::Phase::TextureDecodeImage);
    if format == ImageFormat::Gif {
        let metadata = gif_metadata(data, asset, limits, checkpoint)?;
        checkpoint()?;
        return decode_gif(data, asset, limits, metadata, checkpoint).map(RawImage::Animated);
    }
    let extent = match format {
        ImageFormat::Png => png_extent(data, asset, checkpoint)?,
        ImageFormat::Jpeg => jpeg_extent(data, asset, checkpoint)?,
        ImageFormat::WebP => webp_extent(data, asset, checkpoint)?,
        _ => {
            return Err(unsupported(
                asset,
                "imported image format other than PNG/JPEG/GIF/WebP",
            ));
        }
    };
    let canvas = canvas_bytes(extent, asset, limits)?;
    admit_buffers(canvas, 1, asset, limits)?;
    checkpoint()?;
    let mut reader = image::ImageReader::with_format(Cursor::new(data), format);
    // image0.25.10's PNG factory calls PngDecoder::with_limits at construction,
    // before read_info; this is not an unrestricted PNG new+set_limits sequence.
    reader.limits(decoder_limits(limits));
    let decoded = reader
        .decode()
        .map_err(|error| invalid(asset, format!("raw image decode: {error}")))?;
    checkpoint()?;
    if [decoded.width(), decoded.height()] != extent {
        return Err(invalid(
            asset,
            "decoded image disagrees with admitted dimensions",
        ));
    }
    let rgba = decoded.into_rgba8().into_raw();
    if rgba.len() != canvas {
        return Err(invalid(
            asset,
            "decoded image byte count disagrees with dimensions",
        ));
    }
    checkpoint()?;
    Ok(RawImage::Static(DecodedImage {
        width: extent[0],
        height: extent[1],
        rgba,
    }))
}

fn decoder_limits(limits: Limits) -> image::Limits {
    let mut result = image::Limits::default();
    result.max_image_width = Some(limits.texture_side);
    result.max_image_height = Some(limits.texture_side);
    result.max_alloc = Some(limits.decoded_bytes.min(limits.scene_decoded_bytes) as u64);
    result
}

fn canvas_bytes(extent: [u32; 2], asset: &str, limits: Limits) -> Result<usize, ContentError> {
    if extent.contains(&0) || extent.iter().any(|side| *side > limits.texture_side) {
        return Err(invalid(asset, "raw image dimensions outside limits"));
    }
    (extent[0] as usize)
        .checked_mul(extent[1] as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| invalid(asset, "raw image RGBA byte count overflow"))
}

fn admit_buffers(
    canvas: usize,
    frames: usize,
    asset: &str,
    limits: Limits,
) -> Result<usize, ContentError> {
    let retained = canvas
        .checked_mul(frames)
        .ok_or_else(|| invalid(asset, "raw image retained byte count overflow"))?;
    let working = canvas
        .checked_mul(3)
        .and_then(|scratch| retained.checked_add(scratch))
        .ok_or_else(|| invalid(asset, "raw image working byte count overflow"))?;
    if working > limits.decoded_bytes.min(limits.scene_decoded_bytes) {
        return Err(invalid(
            asset,
            "raw image retained and scratch buffers exceed decoded budget",
        ));
    }
    Ok(retained)
}

struct Scan<'data, 'check, F> {
    data: &'data [u8],
    offset: usize,
    last_checkpoint: usize,
    asset: &'data str,
    checkpoint: &'check mut F,
}

impl<'data, 'check, F: FnMut() -> Result<(), ContentError>> Scan<'data, 'check, F> {
    fn new(data: &'data [u8], asset: &'data str, checkpoint: &'check mut F) -> Self {
        Self {
            data,
            offset: 0,
            last_checkpoint: 0,
            asset,
            checkpoint,
        }
    }

    fn take(&mut self, count: usize) -> Result<&'data [u8], ContentError> {
        let end = self
            .offset
            .checked_add(count)
            .ok_or_else(|| invalid(self.asset, "raw image container offset overflow"))?;
        let bytes = self
            .data
            .get(self.offset..end)
            .ok_or_else(|| invalid(self.asset, "truncated raw image container"))?;
        self.offset = end;
        if self.offset - self.last_checkpoint >= CHECKPOINT_BYTES {
            (self.checkpoint)()?;
            self.last_checkpoint = self.offset;
        }
        Ok(bytes)
    }

    fn byte(&mut self) -> Result<u8, ContentError> {
        Ok(self.take(1)?[0])
    }

    fn subblocks(&mut self) -> Result<(), ContentError> {
        loop {
            let count = self.byte()?;
            if count == 0 {
                return Ok(());
            }
            self.take(usize::from(count))?;
        }
    }
}

fn png_extent(
    data: &[u8],
    asset: &str,
    checkpoint: &mut impl FnMut() -> Result<(), ContentError>,
) -> Result<[u32; 2], ContentError> {
    let mut scan = Scan::new(data, asset, checkpoint);
    scan.take(8)?;
    let mut extent = None;
    loop {
        let length = be32(scan.take(4)?) as usize;
        let kind = scan.take(4)?;
        let payload = scan.take(length)?;
        scan.take(4)?; // CRC validation remains the codec's responsibility.
        if extent.is_none() {
            if kind != b"IHDR" || payload.len() != 13 {
                return Err(invalid(asset, "PNG requires a 13-byte initial IHDR"));
            }
            extent = Some([be32(&payload[..4]), be32(&payload[4..8])]);
        } else if kind == b"acTL" {
            return Err(unsupported(asset, "animated PNG import"));
        } else if kind == b"IEND" {
            if length != 0 {
                return Err(invalid(asset, "invalid PNG IEND"));
            }
            return extent.ok_or_else(|| invalid(asset, "PNG dimensions missing"));
        }
    }
}

fn jpeg_extent(
    data: &[u8],
    asset: &str,
    checkpoint: &mut impl FnMut() -> Result<(), ContentError>,
) -> Result<[u32; 2], ContentError> {
    let mut scan = Scan::new(data, asset, checkpoint);
    scan.take(2)?;
    loop {
        if scan.byte()? != 0xff {
            return Err(invalid(asset, "invalid JPEG marker"));
        }
        let mut marker = scan.byte()?;
        while marker == 0xff {
            marker = scan.byte()?;
        }
        if matches!(marker, 0x00 | 0xd9 | 0xda) {
            return Err(invalid(asset, "JPEG dimensions missing before scan/end"));
        }
        if matches!(marker, 0x01 | 0xd0..=0xd8) {
            continue;
        }
        let length = usize::from(be16(scan.take(2)?));
        let payload = scan.take(
            length
                .checked_sub(2)
                .ok_or_else(|| invalid(asset, "invalid JPEG marker length"))?,
        )?;
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            if payload.len() < 6 {
                return Err(invalid(asset, "truncated JPEG dimensions"));
            }
            return Ok([
                u32::from(be16(&payload[3..5])),
                u32::from(be16(&payload[1..3])),
            ]);
        }
    }
}

fn webp_extent(
    data: &[u8],
    asset: &str,
    checkpoint: &mut impl FnMut() -> Result<(), ContentError>,
) -> Result<[u32; 2], ContentError> {
    let mut scan = Scan::new(data, asset, checkpoint);
    scan.take(4)?;
    let riff_length = le32(scan.take(4)?) as usize;
    if riff_length.checked_add(8) != Some(data.len()) {
        return Err(invalid(asset, "WebP RIFF length disagrees with input"));
    }
    scan.take(4)?;
    let mut canvas_extent = None;
    let mut coded_extent = None;
    while scan.offset < data.len() {
        let kind = scan.take(4)?;
        let length = le32(scan.take(4)?) as usize;
        let payload = scan.take(length)?;
        if !length.is_multiple_of(2) {
            scan.take(1)?;
        }
        let candidate = match kind {
            b"ANIM" | b"ANMF" => return Err(unsupported(asset, "animated WebP import")),
            b"VP8X" => {
                if payload.len() != 10 {
                    return Err(invalid(asset, "invalid WebP VP8X header"));
                }
                if payload[0] & 2 != 0 {
                    return Err(unsupported(asset, "animated WebP import"));
                }
                if canvas_extent.is_some() {
                    return Err(invalid(asset, "duplicate WebP canvas header"));
                }
                canvas_extent = Some([le24(&payload[4..7]) + 1, le24(&payload[7..10]) + 1]);
                None
            }
            b"VP8L" => {
                if payload.len() < 5 || payload[0] != 0x2f {
                    return Err(invalid(asset, "invalid WebP VP8L header"));
                }
                let bits = le32(&payload[1..5]);
                if bits >> 29 != 0 {
                    return Err(invalid(asset, "invalid WebP VP8L version"));
                }
                Some([(bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1])
            }
            b"VP8 " => {
                if payload.len() < 10 || payload[3..6] != [0x9d, 0x01, 0x2a] {
                    return Err(invalid(asset, "invalid WebP VP8 key-frame header"));
                }
                Some([
                    u32::from(le16(&payload[6..8]) & 0x3fff),
                    u32::from(le16(&payload[8..10]) & 0x3fff),
                ])
            }
            _ => None,
        };
        if let Some(candidate) = candidate {
            if coded_extent.is_some() {
                return Err(invalid(asset, "duplicate WebP coded image"));
            }
            coded_extent = Some(candidate);
        }
    }
    let coded = coded_extent.ok_or_else(|| invalid(asset, "WebP coded dimensions missing"))?;
    if canvas_extent.is_some_and(|canvas| canvas != coded) {
        return Err(invalid(
            asset,
            "WebP canvas and bitstream dimensions disagree",
        ));
    }
    Ok(coded)
}

struct GifMetadata {
    extent: [u32; 2],
    delays: Vec<Duration>,
    repeat: AnimationRepeat,
    retained: usize,
}

fn gif_metadata(
    data: &[u8],
    asset: &str,
    limits: Limits,
    checkpoint: &mut impl FnMut() -> Result<(), ContentError>,
) -> Result<GifMetadata, ContentError> {
    let mut scan = Scan::new(data, asset, checkpoint);
    scan.take(6)?;
    let header = scan.take(7)?;
    let extent = [
        u32::from(le16(&header[..2])),
        u32::from(le16(&header[2..4])),
    ];
    let canvas = canvas_bytes(extent, asset, limits)?;
    admit_buffers(canvas, 1, asset, limits)?;
    if header[4] & 0x80 != 0 {
        scan.take(3 << ((header[4] & 7) + 1))?;
    }
    let mut delays = Vec::new();
    let mut cycle = Duration::ZERO;
    let mut pending_delay = Duration::ZERO;
    let mut repeat = None;
    loop {
        match scan.byte()? {
            0x3b => break,
            0x21 => match scan.byte()? {
                0xf9 => {
                    if scan.byte()? != 4 {
                        return Err(invalid(asset, "invalid GIF control size"));
                    }
                    let control = scan.take(4)?;
                    if control[0] & 2 != 0 {
                        return Err(unsupported(asset, "GIF user-input frame"));
                    }
                    if (control[0] >> 2) & 7 > 3 {
                        return Err(unsupported(asset, "GIF disposal method"));
                    }
                    pending_delay = Duration::from_millis(u64::from(le16(&control[1..3])) * 10);
                    if scan.byte()? != 0 {
                        return Err(invalid(asset, "invalid GIF control terminator"));
                    }
                }
                0x01 => return Err(unsupported(asset, "GIF plain-text graphics")),
                0xff => {
                    let length = usize::from(scan.byte()?);
                    let app = scan.take(length)?;
                    if matches!(app, b"NETSCAPE2.0" | b"ANIMEXTS1.0") {
                        if scan.byte()? != 3 {
                            return Err(invalid(asset, "invalid GIF repeat block"));
                        }
                        let block = scan.take(3)?;
                        if block[0] != 1 || scan.byte()? != 0 {
                            return Err(invalid(asset, "invalid GIF repeat extension"));
                        }
                        let count = le16(&block[1..3]);
                        let value = if count == 0 {
                            AnimationRepeat::Infinite
                        } else {
                            AnimationRepeat::Finite(
                                NonZeroU32::new(u32::from(count) + 1)
                                    .ok_or_else(|| invalid(asset, "GIF repeat count overflow"))?,
                            )
                        };
                        if repeat.is_some_and(|previous| previous != value) {
                            return Err(invalid(asset, "conflicting GIF repeat extensions"));
                        }
                        repeat = Some(value);
                    } else {
                        scan.subblocks()?;
                    }
                }
                _ => scan.subblocks()?,
            },
            0x2c => {
                if delays.len() >= MAX_FRAMES {
                    return Err(invalid(asset, "GIF frame count exceeds 512"));
                }
                let descriptor = scan.take(9)?;
                let x = u32::from(le16(&descriptor[..2]));
                let y = u32::from(le16(&descriptor[2..4]));
                let width = u32::from(le16(&descriptor[4..6]));
                let height = u32::from(le16(&descriptor[6..8]));
                if width == 0 || height == 0 || x + width > extent[0] || y + height > extent[1] {
                    return Err(invalid(asset, "GIF frame rectangle outside canvas"));
                }
                admit_buffers(canvas, delays.len() + 1, asset, limits)?;
                let delay = if pending_delay.is_zero() {
                    ZERO_DELAY
                } else {
                    pending_delay
                };
                cycle = cycle
                    .checked_add(delay)
                    .filter(|value| *value <= MAX_CYCLE)
                    .ok_or_else(|| invalid(asset, "GIF cycle duration exceeds one day"))?;
                delays.push(delay);
                pending_delay = Duration::ZERO;
                if descriptor[8] & 0x80 != 0 {
                    scan.take(3 << ((descriptor[8] & 7) + 1))?;
                }
                let code_size = scan.byte()?;
                if !(2..=8).contains(&code_size) {
                    return Err(invalid(asset, "GIF LZW minimum code size outside 2..8"));
                }
                scan.subblocks()?;
            }
            _ => return Err(invalid(asset, "unknown GIF container block")),
        }
    }
    if delays.is_empty() {
        return Err(invalid(asset, "GIF contains no image frames"));
    }
    let retained = admit_buffers(canvas, delays.len(), asset, limits)?;
    Ok(GifMetadata {
        extent,
        delays,
        repeat: repeat.unwrap_or(AnimationRepeat::Finite(NonZeroU32::MIN)),
        retained,
    })
}

fn decode_gif(
    data: &[u8],
    asset: &str,
    limits: Limits,
    metadata: GifMetadata,
    checkpoint: &mut impl FnMut() -> Result<(), ContentError>,
) -> Result<DecodedAnimation, ContentError> {
    let canvas = canvas_bytes(metadata.extent, asset, limits)?;
    let scratch = canvas
        .checked_mul(3)
        .ok_or_else(|| invalid(asset, "GIF compositor scratch overflow"))?;
    let mut decoder = image::codecs::gif::GifDecoder::new(Cursor::new(data))
        .map_err(|error| invalid(asset, format!("GIF header decode: {error}")))?;
    let mut gif_limits = decoder_limits(limits);
    gif_limits.max_alloc = Some(scratch as u64);
    decoder
        .set_limits(gif_limits)
        .map_err(|error| invalid(asset, format!("GIF decoder limits: {error}")))?;
    if decoder.dimensions() != (metadata.extent[0], metadata.extent[1]) {
        return Err(invalid(
            asset,
            "GIF decoder dimensions disagree with preflight",
        ));
    }
    let mut iterator = decoder.into_frames();
    let mut frames = Vec::with_capacity(metadata.delays.len());
    let mut end = Duration::ZERO;
    for delay in metadata.delays {
        checkpoint()?;
        admit_buffers(canvas, frames.len(), asset, limits)?;
        let frame = iterator
            .next()
            .ok_or_else(|| invalid(asset, "GIF frame count disagrees with preflight"))?
            .map_err(|error| invalid(asset, format!("GIF frame decode: {error}")))?;
        checkpoint()?;
        let (numerator, denominator) = frame.delay().numer_denom_ms();
        let decoded_delay = if numerator == 0 {
            ZERO_DELAY
        } else {
            Duration::from_millis(u64::from(numerator))
        };
        if denominator != 1 || decoded_delay != delay {
            return Err(invalid(asset, "GIF decoder delay disagrees with preflight"));
        }
        let buffer = frame.into_buffer();
        if [buffer.width(), buffer.height()] != metadata.extent {
            return Err(invalid(
                asset,
                "GIF decoder did not return the complete canvas",
            ));
        }
        end = end
            .checked_add(delay)
            .ok_or_else(|| invalid(asset, "GIF cumulative delay overflow"))?;
        frames.push(TimedFrame {
            image: DecodedImage {
                width: metadata.extent[0],
                height: metadata.extent[1],
                rgba: buffer.into_raw(),
            },
            end,
        });
    }
    checkpoint()?;
    // Even an EOF/overcount probe can allocate a compositor canvas/frame.
    admit_buffers(canvas, frames.len(), asset, limits)?;
    if iterator
        .next()
        .transpose()
        .map_err(|error| invalid(asset, format!("GIF trailer decode: {error}")))?
        .is_some()
    {
        return Err(invalid(
            asset,
            "GIF decoder returned unadmitted additional frame",
        ));
    }
    checkpoint()?;
    Ok(DecodedAnimation {
        frames,
        repeat: metadata.repeat,
        cycle: end,
        decoded_bytes: metadata.retained,
    })
}

fn be16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}
fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}
fn le16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}
fn le24(bytes: &[u8]) -> u32 {
    u32::from(bytes[0]) | (u32::from(bytes[1]) << 8) | (u32::from(bytes[2]) << 16)
}
fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[cfg(test)]
#[path = "raw_image_tests.rs"]
mod tests;
