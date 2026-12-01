//! Preview images: bounded decoding, a disk cache of card thumbnails, and a
//! streaming GIF frame source for the few previews that play.
//!
//! Previews are untrusted files from Workshop items, so decoding uses explicit
//! dimension and allocation limits. Card thumbnails are cached as JPEG in the
//! GUI cache directory, keyed by path, file stamp and size, so a restart shows
//! the grid without decoding 1080p sources again.

use std::{
    fs::File,
    io::{BufReader, Cursor},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use image::{
    AnimationDecoder, DynamicImage, ImageReader, Limits, RgbaImage,
    codecs::{gif::GifDecoder, jpeg::JpegEncoder},
};

use crate::catalog::scan::Stamp;

/// Largest preview file decoded (bytes).
pub const MAX_PREVIEW_BYTES: u64 = 64 << 20;
/// Largest source dimension accepted.
const MAX_DIMENSION: u32 = 8192;
/// Decoder allocation limit.
const MAX_ALLOC: u64 = 256 << 20;
/// Shortest frame delay; GIFs asking for less play at 10 fps, as browsers do.
const MIN_FRAME_DELAY: Duration = Duration::from_millis(20);
/// Delay used for frames that declare (almost) none.
const DEFAULT_FRAME_DELAY: Duration = Duration::from_millis(100);
/// JPEG quality of cached thumbnails.
const CACHE_QUALITY: u8 = 88;

/// A decoded image in straight RGBA8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rgba {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width × height × 4` bytes.
    pub pixels: Vec<u8>,
}

impl From<RgbaImage> for Rgba {
    fn from(image: RgbaImage) -> Self {
        Self {
            width: image.width(),
            height: image.height(),
            pixels: image.into_raw(),
        }
    }
}

/// Why a preview could not be decoded.
#[derive(Debug, thiserror::Error)]
pub enum ThumbError {
    /// Reading the file failed.
    #[error("reading preview {path:?}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        #[source]
        source: std::io::Error,
    },
    /// Larger than [`MAX_PREVIEW_BYTES`].
    #[error("preview {0:?} is too large")]
    TooLarge(PathBuf),
    /// Unsupported format, corrupt data or a limit was hit.
    #[error("decoding preview {path:?}")]
    Decode {
        /// The file.
        path: PathBuf,
        /// The cause.
        #[source]
        source: image::ImageError,
    },
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_ALLOC);
    limits
}

fn check_size(path: &Path) -> Result<(), ThumbError> {
    let metadata = std::fs::metadata(path).map_err(|source| ThumbError::Io {
        path: path.to_owned(),
        source,
    })?;
    if metadata.len() > MAX_PREVIEW_BYTES {
        return Err(ThumbError::TooLarge(path.to_owned()));
    }
    Ok(())
}

/// Decodes the first frame of `path`, scaled to fit `max_px × max_px`.
///
/// # Errors
///
/// [`ThumbError`] for unreadable, oversized or undecodable files.
pub fn decode_thumbnail(path: &Path, max_px: u32) -> Result<Rgba, ThumbError> {
    check_size(path)?;
    let decode_error = |source| ThumbError::Decode {
        path: path.to_owned(),
        source,
    };
    let mut reader = ImageReader::open(path)
        .and_then(ImageReader::with_guessed_format)
        .map_err(|source| ThumbError::Io {
            path: path.to_owned(),
            source,
        })?;
    if reader.format() == Some(image::ImageFormat::Gif)
        && let Ok(Some(frame)) = representative_gif_frame(path)
    {
        return Ok(fit(frame, max_px).into());
    }
    reader.limits(limits());
    let image = reader.decode().map_err(decode_error)?;
    Ok(fit(image, max_px).into())
}

/// Frames looked at when the first frame of a GIF is (nearly) black.
const GIF_PROBE_FRAMES: usize = 24;
/// Mean brightness (0–255) below which a frame counts as a fade-in.
const DARK_FRAME_LEVEL: u64 = 14;

/// The first GIF frame that is not a black fade-in (or the first frame).
fn representative_gif_frame(path: &Path) -> Result<Option<DynamicImage>, ThumbError> {
    let mut first: Option<DynamicImage> = None;
    for frame in open_frames(path)?.take(GIF_PROBE_FRAMES) {
        let Ok(frame) = frame else { break };
        let buffer = frame.into_buffer();
        let pixels = u64::from(buffer.width()) * u64::from(buffer.height());
        let sum: u64 = buffer
            .pixels()
            .step_by(7)
            .map(|p| (u64::from(p[0]) + u64::from(p[1]) + u64::from(p[2])) / 3)
            .sum();
        let samples = pixels.div_ceil(7).max(1);
        let image = DynamicImage::ImageRgba8(buffer);
        if sum / samples > DARK_FRAME_LEVEL {
            return Ok(Some(image));
        }
        first.get_or_insert(image);
    }
    Ok(first)
}

fn fit(image: DynamicImage, max_px: u32) -> RgbaImage {
    if image.width() > max_px || image.height() > max_px {
        image.thumbnail(max_px, max_px).to_rgba8()
    } else {
        image.to_rgba8()
    }
}

/// Card thumbnails cached on disk as JPEG.
#[derive(Debug, Clone)]
pub struct ThumbCache {
    dir: Option<PathBuf>,
    max_px: u32,
    /// Failed cache writes, shared by the clones in the worker threads.
    store_failures: Arc<AtomicU64>,
}

impl ThumbCache {
    /// A cache in `dir` (no caching when `None`) for thumbnails of at most `max_px`.
    pub fn new(dir: Option<PathBuf>, max_px: u32) -> Self {
        Self {
            dir,
            max_px,
            store_failures: Arc::default(),
        }
    }

    /// How many thumbnails could not be written to the cache.
    pub fn store_failures(&self) -> u64 {
        self.store_failures.load(Ordering::Relaxed)
    }

    /// The thumbnail of `preview`: from the cache when its stamp matches, else
    /// decoded and stored. A failed store does not fail the thumbnail; the
    /// first one is logged (a cache, decision `gui/write-errors-reported`), later ones only counted so
    /// a read-only cache does not flood the log.
    ///
    /// # Errors
    ///
    /// [`ThumbError`] when the source cannot be decoded.
    pub fn get(&self, preview: &Path) -> Result<Rgba, ThumbError> {
        let cached = self.dir.as_ref().and_then(|dir| {
            let stamp = Stamp::of(preview)?;
            Some(dir.join(format!(
                "{:016x}.jpg",
                cache_key(preview, stamp, self.max_px)
            )))
        });
        if let Some(path) = &cached
            && let Ok(thumb) = decode_thumbnail(path, self.max_px)
        {
            return Ok(thumb);
        }
        let thumb = decode_thumbnail(preview, self.max_px)?;
        if let Some(path) = cached
            && let Err(error) = store_jpeg(&path, &thumb)
            && self.store_failures.fetch_add(1, Ordering::Relaxed) == 0
        {
            eprintln!(
                "wlr-gui: could not write the thumbnail cache {}: {error}",
                path.display()
            );
        }
        Ok(thumb)
    }
}

fn store_jpeg(path: &Path, thumb: &Rgba) -> std::io::Result<()> {
    let rgb: Vec<u8> = thumb
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[r, g, b, _]| [r, g, b])
        .collect();
    let mut bytes = Cursor::new(Vec::new());
    JpegEncoder::new_with_quality(&mut bytes, CACHE_QUALITY)
        .encode(
            &rgb,
            thumb.width,
            thumb.height,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(std::io::Error::other)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&temp, bytes.into_inner())?;
    std::fs::rename(&temp, path)
}

/// FNV-1a over the path bytes, stamp and size: stable across builds, unlike `DefaultHasher`.
fn cache_key(path: &Path, stamp: Stamp, max_px: u32) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = OFFSET;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(PRIME);
        }
    };
    // Bump when thumbnail selection changes so old cached files are not reused.
    feed(b"thumb-v2");
    feed(path.as_os_str().as_encoded_bytes());
    feed(&stamp.mtime_ns.to_le_bytes());
    feed(&stamp.size.to_le_bytes());
    feed(&max_px.to_le_bytes());
    hash
}

/// One frame of an animated preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Pixels.
    pub image: Rgba,
    /// How long to show it.
    pub delay: Duration,
}

/// Frames of an animated GIF, decoded one at a time and looping forever.
///
/// Memory stays at one canvas regardless of the frame count; at the end the
/// file is reopened (it is in the page cache by then).
pub struct FrameStream {
    path: PathBuf,
    max_px: u32,
    frames: image::Frames<'static>,
    yielded_any: bool,
}

impl std::fmt::Debug for FrameStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameStream")
            .field("path", &self.path)
            .field("max_px", &self.max_px)
            .finish_non_exhaustive()
    }
}

impl FrameStream {
    /// Opens `path` (a GIF), scaling frames to fit `max_px`.
    ///
    /// # Errors
    ///
    /// [`ThumbError`] when the file cannot be opened as a GIF within the limits.
    pub fn open(path: &Path, max_px: u32) -> Result<Self, ThumbError> {
        check_size(path)?;
        Ok(Self {
            frames: open_frames(path)?,
            path: path.to_owned(),
            max_px,
            yielded_any: false,
        })
    }

    /// The next frame; after the last one the stream starts over.
    ///
    /// # Errors
    ///
    /// [`ThumbError`] on a decoding error, or when the file has no frames.
    pub fn next_frame(&mut self) -> Result<Frame, ThumbError> {
        let decode_error = |source| ThumbError::Decode {
            path: self.path.clone(),
            source,
        };
        let frame = match self.frames.next() {
            Some(frame) => frame.map_err(decode_error)?,
            None => {
                if !self.yielded_any {
                    return Err(ThumbError::Decode {
                        path: self.path.clone(),
                        source: image::ImageError::IoError(std::io::Error::other("no frames")),
                    });
                }
                self.frames = open_frames(&self.path)?;
                return self.next_frame();
            }
        };
        self.yielded_any = true;
        let delay = Duration::from(frame.delay());
        let delay = if delay < MIN_FRAME_DELAY {
            DEFAULT_FRAME_DELAY
        } else {
            delay
        };
        let image = fit(DynamicImage::ImageRgba8(frame.into_buffer()), self.max_px);
        Ok(Frame {
            image: image.into(),
            delay,
        })
    }
}

fn open_frames(path: &Path) -> Result<image::Frames<'static>, ThumbError> {
    let file = File::open(path).map_err(|source| ThumbError::Io {
        path: path.to_owned(),
        source,
    })?;
    let mut decoder =
        GifDecoder::new(BufReader::new(file)).map_err(|source| ThumbError::Decode {
            path: path.to_owned(),
            source,
        })?;
    image::ImageDecoder::set_limits(&mut decoder, limits()).map_err(|source| {
        ThumbError::Decode {
            path: path.to_owned(),
            source,
        }
    })?;
    Ok(decoder.into_frames())
}

#[cfg(test)]
mod tests {
    use image::{Delay, ImageBuffer, Rgba as Px, codecs::gif::GifEncoder};

    use super::*;
    use crate::test_support::TempDir;

    fn write_gif(path: &Path, frames: u32) {
        let file = File::create(path).expect("create gif");
        let mut encoder = GifEncoder::new(file);
        let frames: Vec<image::Frame> = (0..frames)
            .map(|i| {
                let buffer = ImageBuffer::from_pixel(
                    40,
                    20,
                    Px([u8::try_from(i * 60).unwrap_or(0), 0, 0, 255]),
                );
                image::Frame::from_parts(buffer, 0, 0, Delay::from_numer_denom_ms(50, 1))
            })
            .collect();
        encoder.encode_frames(frames).expect("encode gif");
    }

    #[test]
    fn thumbnail_is_scaled_and_cached() {
        let dir = TempDir::new();
        let source = dir.path().join("preview.png");
        RgbaImage::from_pixel(800, 400, Px([10, 200, 30, 255]))
            .save(&source)
            .expect("write png");
        let cache = ThumbCache::new(Some(dir.path().join("cache")), 200);
        let first = cache.get(&source).expect("decode");
        assert_eq!((first.width, first.height), (200, 100));
        let cached_files = std::fs::read_dir(dir.path().join("cache"))
            .expect("cache dir")
            .count();
        assert_eq!(cached_files, 1);
        let second = cache.get(&source).expect("from cache");
        assert_eq!((second.width, second.height), (200, 100));
        // JPEG round trip keeps the color approximately.
        assert!(second.pixels[1] > 180);
    }

    #[test]
    fn a_failed_cache_write_is_counted_and_the_thumbnail_still_returned() {
        let dir = TempDir::new();
        let source = dir.path().join("preview.png");
        RgbaImage::from_pixel(80, 40, Px([10, 200, 30, 255]))
            .save(&source)
            .expect("write png");
        // A file where the cache directory should be: every store fails.
        let blocker = dir.path().join("cache");
        std::fs::write(&blocker, b"").expect("write");
        let cache = ThumbCache::new(Some(blocker), 200);
        cache.get(&source).expect("decoded despite the cache");
        cache.clone().get(&source).expect("decoded again");
        assert_eq!(cache.store_failures(), 2, "clones share the count");
    }

    #[test]
    fn gif_frames_loop() {
        let dir = TempDir::new();
        let path = dir.path().join("anim.gif");
        write_gif(&path, 3);
        let mut stream = FrameStream::open(&path, 512).expect("open");
        let reds: Vec<u8> = (0..7)
            .map(|_| stream.next_frame().expect("frame").image.pixels[0])
            .collect();
        assert_eq!(reds[0], reds[3]);
        assert_eq!(reds[1], reds[4]);
        assert_ne!(reds[0], reds[1]);
        let first = stream.next_frame().expect("frame");
        assert_eq!(first.delay, Duration::from_millis(50));
        let thumb = decode_thumbnail(&path, 10).expect("first frame");
        assert_eq!((thumb.width, thumb.height), (10, 5));
    }

    #[test]
    fn garbage_is_an_error() {
        let dir = TempDir::new();
        let path = dir.path().join("bad.gif");
        std::fs::write(&path, b"GIF89a garbage").expect("write");
        assert!(decode_thumbnail(&path, 100).is_err());
        assert!(
            FrameStream::open(&path, 100)
                .and_then(|mut s| s.next_frame())
                .is_err()
        );
        assert!(decode_thumbnail(&dir.path().join("missing.png"), 100).is_err());
    }
}
