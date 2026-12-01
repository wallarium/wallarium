use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;

use anyhow::{Result, ensure};
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use rustix::fs::{Mode, OFlags, open, openat};

use crate::media::ThumbnailImage;

const THUMBNAIL_SIDE: u32 = 256;
const THUMBNAIL_BYTES: u64 = 1024 * 1024;
const MEDIA_DIR: &str = "media";
const READ_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);

fn thumbnail_name(id: u64) -> String {
    format!("art-{id}.png")
}

fn read_regular(file: File, limit: u64) -> Result<Vec<u8>> {
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "cover input is not a regular file");
    ensure!(metadata.len() <= limit, "cover input exceeds size limit");
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "cover input exceeds size limit"
    );
    Ok(bytes)
}

fn decode(bytes: &[u8], format: ImageFormat, side: u32, alloc: u64) -> Result<DynamicImage> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(side);
    limits.max_image_height = Some(side);
    limits.max_alloc = Some(alloc);
    reader.limits(limits);
    Ok(reader.decode()?)
}

pub(crate) fn read_thumbnail(manager_dir: &Path, id: u64) -> Result<ThumbnailImage> {
    let dir = open(
        manager_dir.join(MEDIA_DIR),
        READ_FLAGS | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    let file = openat(
        dir,
        thumbnail_name(id),
        READ_FLAGS | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    #[cfg(all(test, target_os = "linux"))]
    tests::pause_thumbnail_read(manager_dir);
    let png = read_regular(File::from(file), THUMBNAIL_BYTES)?;
    let rgba = decode(&png, ImageFormat::Png, THUMBNAIL_SIDE, THUMBNAIL_BYTES)?.into_rgba8();
    Ok(ThumbnailImage {
        id,
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
        png,
    })
}

#[cfg(target_os = "linux")]
mod manager {
    use std::fs::{self, DirBuilder, File};
    use std::io::{self, Write};
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::DirBuilderExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use anyhow::{Result, ensure};
    use image::{ExtendedColorType, ImageEncoder, ImageFormat, RgbaImage, codecs::png::PngEncoder};
    use rustix::fd::OwnedFd;
    use rustix::fs::{AtFlags, Mode, OFlags, fchmod, open, openat, renameat, unlinkat};
    use rustix::io::Errno;

    use super::{
        MEDIA_DIR, READ_FLAGS, THUMBNAIL_BYTES, THUMBNAIL_SIDE, decode, read_regular,
        thumbnail_name,
    };
    use crate::media::Thumbnail;

    const COVER_BYTES: u64 = 16 * 1024 * 1024;
    const COVER_SIDE: u32 = 8192;
    const COVER_ALLOC: u64 = 64 * 1024 * 1024;

    pub(crate) fn scheme(url: &str) -> Option<&str> {
        let (scheme, _) = url.split_once(':')?;
        let mut bytes = scheme.bytes();
        if bytes.next()?.is_ascii_alphabetic()
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
        {
            return Some(scheme);
        }
        None
    }

    pub(crate) fn local_path(url: &str) -> Option<PathBuf> {
        let (protocol, location) = url.split_once(':')?;
        if !protocol.eq_ignore_ascii_case("file") {
            return None;
        }
        let location = location.strip_prefix("//")?;
        let (host, path) = location.split_once('/')?;
        if !(host.is_empty() || host.eq_ignore_ascii_case("localhost")) || path.contains(['?', '#'])
        {
            return None;
        }

        let mut path = path.bytes();
        let mut decoded = vec![b'/'];
        while let Some(byte) = path.next() {
            let byte = if byte == b'%' {
                let high = char::from(path.next()?).to_digit(16)? as u8;
                let low = char::from(path.next()?).to_digit(16)? as u8;
                (high << 4) | low
            } else {
                byte
            };
            if byte == 0 {
                return None;
            }
            decoded.push(byte);
        }
        if decoded
            .split(|&byte| byte == b'/')
            .any(|part| part == b"..")
        {
            return None;
        }
        Some(PathBuf::from(std::ffi::OsString::from_vec(decoded)))
    }

    pub(crate) struct Cover {
        pub(crate) colors: [[u8; 3]; 5],
        pub(crate) width: u32,
        pub(crate) height: u32,
        pub(crate) rgba: Vec<u8>,
        pub(crate) png: Vec<u8>,
    }

    pub(crate) fn load(path: &Path) -> Result<Cover> {
        let file = open(path, READ_FLAGS | OFlags::NOFOLLOW, Mode::empty())?;
        let bytes = read_regular(File::from(file), COVER_BYTES)?;
        let format = image::guess_format(&bytes)?;
        ensure!(
            matches!(
                format,
                ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
            ),
            "unsupported cover format"
        );
        if format == ImageFormat::WebP {
            let Some(chunks) = bytes.get(12..) else {
                anyhow::bail!("truncated WebP header");
            };
            check_webp_frame_sizes(chunks, true)?;
        }
        let image = decode(&bytes, format, COVER_SIDE, COVER_ALLOC)?;
        let image = if image.width() > THUMBNAIL_SIDE || image.height() > THUMBNAIL_SIDE {
            image.thumbnail(THUMBNAIL_SIDE, THUMBNAIL_SIDE)
        } else {
            image
        };
        let image = image.into_rgba8();
        let mut cover = Cover {
            colors: palette(&image),
            width: image.width(),
            height: image.height(),
            rgba: image.into_raw(),
            png: Vec::new(),
        };
        PngEncoder::new(&mut cover.png).write_image(
            &cover.rgba,
            cover.width,
            cover.height,
            ExtendedColorType::Rgba8,
        )?;
        ensure!(
            cover.png.len() as u64 <= THUMBNAIL_BYTES,
            "thumbnail exceeds size limit"
        );
        Ok(cover)
    }

    // The WebP decoder checks a lossy frame against the canvas after
    // allocating its planes. Check the embedded VP8 dimensions first.
    fn check_webp_frame_sizes(mut chunks: &[u8], top_level: bool) -> Result<()> {
        while !chunks.is_empty() {
            let Some((header, data)) = chunks.split_at_checked(8) else {
                anyhow::bail!("truncated WebP chunk header");
            };
            let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
            let Some((chunk, rest)) = data.split_at_checked(size) else {
                anyhow::bail!("truncated WebP chunk");
            };
            match &header[..4] {
                b"VP8 " => {
                    ensure!(chunk.len() >= 10, "truncated WebP frame header");
                    let width = u32::from(u16::from_le_bytes([chunk[6], chunk[7]]) & 0x3fff);
                    let height = u32::from(u16::from_le_bytes([chunk[8], chunk[9]]) & 0x3fff);
                    ensure!(
                        width <= COVER_SIDE
                            && height <= COVER_SIDE
                            && u64::from(width) * u64::from(height) * 4 <= COVER_ALLOC,
                        "WebP frame exceeds cover limits"
                    );
                }
                b"ANMF" if top_level => {
                    let Some(frame) = chunk.get(16..) else {
                        anyhow::bail!("truncated animated WebP frame header");
                    };
                    check_webp_frame_sizes(frame, false)?;
                }
                _ => {}
            }
            let Some(rest) = rest.get(size % 2..) else {
                anyhow::bail!("missing WebP chunk padding");
            };
            chunks = rest;
        }
        Ok(())
    }

    #[derive(Clone, Copy, Default)]
    struct Bucket {
        count: u32,
        sums: [u32; 3],
    }

    pub(super) fn palette(image: &RgbaImage) -> [[u8; 3]; 5] {
        let mut buckets = vec![Bucket::default(); 4096];
        for &image::Rgba([r, g, b, a]) in image.pixels() {
            if a < 128 {
                continue;
            }
            let index =
                (usize::from(r >> 4) << 8) | (usize::from(g >> 4) << 4) | usize::from(b >> 4);
            let bucket = &mut buckets[index];
            bucket.count += 1;
            for (sum, channel) in bucket.sums.iter_mut().zip([r, g, b]) {
                *sum += u32::from(channel);
            }
        }
        // Stable sort keeps the RGB bucket order when populations tie.
        let mut populated: Vec<_> = buckets
            .into_iter()
            .filter(|bucket| bucket.count != 0)
            .collect();
        populated.sort_by_key(|bucket| std::cmp::Reverse(bucket.count));
        let mut colors = populated
            .into_iter()
            .map(|bucket| bucket.sums.map(|sum| (sum / bucket.count) as u8));

        let primary = colors.next().unwrap_or([128; 3]);
        let (light, dark) = ([255; 3], [0; 3]);
        let mut accents = [primary, light, dark];
        let mut selected = 1;
        for color in colors {
            if accents[..selected]
                .iter()
                .all(|&other| distant(color, other))
            {
                accents[selected] = color;
                selected += 1;
                if selected == accents.len() {
                    break;
                }
            }
        }
        let lightened = primary.map(|channel| channel.midpoint(255));
        let darkened = primary.map(|channel| channel.midpoint(0));
        for index in selected..accents.len() {
            let chosen = &accents[..index];
            accents[index] = [lightened, darkened]
                .into_iter()
                .filter(|color| !chosen.contains(color))
                .max_by_key(|&color| {
                    chosen
                        .iter()
                        .map(|&other| distance_squared(color, other))
                        .min()
                })
                .unwrap_or_else(|| {
                    if lightened == primary {
                        darkened.map(|channel| channel.midpoint(0))
                    } else {
                        lightened.map(|channel| channel.midpoint(255))
                    }
                });
        }

        let high_contrast = if contrast(primary, dark) >= contrast(primary, light) {
            dark
        } else {
            light
        };
        let text = accents[1..]
            .iter()
            .copied()
            .find(|&accent| contrast(primary, accent) >= 4.5)
            .unwrap_or(high_contrast);
        [primary, accents[1], accents[2], text, high_contrast]
    }

    fn distant(color: [u8; 3], other: [u8; 3]) -> bool {
        distance_squared(color, other) > 64 * 64
    }

    fn distance_squared(color: [u8; 3], other: [u8; 3]) -> i32 {
        color
            .into_iter()
            .zip(other)
            .map(|(a, b)| (i32::from(a) - i32::from(b)).pow(2))
            .sum()
    }

    fn contrast(first: [u8; 3], second: [u8; 3]) -> f64 {
        let a = relative_luminance(first);
        let b = relative_luminance(second);
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    fn relative_luminance(color: [u8; 3]) -> f64 {
        let linear = color.map(|channel| {
            let s = f64::from(channel) / 255.0;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2]
    }

    #[derive(Debug)]
    struct StoreDirectory {
        path: PathBuf,
        fd: OwnedFd,
    }

    impl Drop for StoreDirectory {
        fn drop(&mut self) {
            let _ = remove_media_dir(&self.path);
        }
    }

    /// Keeps a thumbnail on disk while it is installed, published or being read.
    #[derive(Debug)]
    pub(crate) struct ThumbnailFile {
        id: u64,
        directory: Arc<StoreDirectory>,
    }

    impl ThumbnailFile {
        pub(crate) fn id(&self) -> u64 {
            self.id
        }
    }

    impl Drop for ThumbnailFile {
        fn drop(&mut self) {
            if let Err(error) = unlinkat(
                &self.directory.fd,
                thumbnail_name(self.id),
                AtFlags::empty(),
            ) && error != Errno::NOENT
            {
                eprintln!("manager MPRIS: removing thumbnail {}: {error}", self.id);
            }
        }
    }

    struct Entry {
        file: Arc<ThumbnailFile>,
        cover: Cover,
    }

    pub(crate) struct Store {
        directory: Arc<StoreDirectory>,
        current: Option<Entry>,
        previous: Option<Entry>,
    }

    impl Store {
        pub(crate) fn open(manager_dir: &Path) -> Result<Self> {
            let path = manager_dir.join(MEDIA_DIR);
            remove_media_dir(&path)?;
            DirBuilder::new().mode(0o700).create(&path)?;
            let fd = open(
                &path,
                READ_FLAGS | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                Mode::empty(),
            )?;
            fchmod(&fd, Mode::RWXU)?;
            Ok(Self {
                directory: Arc::new(StoreDirectory { path, fd }),
                current: None,
                previous: None,
            })
        }

        pub(crate) fn install(&mut self, cover: Cover) -> Result<Thumbnail> {
            let id = if let Some(current) = &self.current {
                if current.cover.png == cover.png {
                    return Ok(Thumbnail {
                        id: current.file.id(),
                        colors: current.cover.colors,
                    });
                }
                current
                    .file
                    .id()
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("thumbnail ID exhausted"))?
            } else {
                1
            };

            let name = thumbnail_name(id);
            let temp = format!("{name}.tmp");
            let dir = &self.directory.fd;
            let file = openat(
                dir,
                temp.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?;
            let mut file = File::from(file);
            let write = (|| -> Result<()> {
                fchmod(&file, Mode::RUSR | Mode::WUSR)?;
                file.write_all(&cover.png)?;
                renameat(dir, temp.as_str(), dir, name.as_str())?;
                Ok(())
            })();
            if let Err(error) = write {
                let _ = unlinkat(dir, temp.as_str(), AtFlags::empty());
                return Err(error);
            }

            let colors = cover.colors;
            let file = Arc::new(ThumbnailFile {
                id,
                directory: Arc::clone(&self.directory),
            });
            self.previous = self.current.replace(Entry { file, cover });
            Ok(Thumbnail { id, colors })
        }

        pub(crate) fn retained_files(&self) -> [Option<Arc<ThumbnailFile>>; 2] {
            [&self.current, &self.previous]
                .map(|entry| entry.as_ref().map(|entry| Arc::clone(&entry.file)))
        }
    }

    fn remove_media_dir(path: &Path) -> io::Result<()> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
            Ok(_) => fs::remove_file(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use manager::{Cover, Store, ThumbnailFile, load, local_path, scheme};

#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/media/art.rs"]
pub(crate) mod tests;
