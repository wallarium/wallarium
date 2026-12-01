use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use image::{ImageError, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
use rustix::fs::{CWD, Mode, mkfifoat};
use rustix::io::Errno;

use super::manager::palette;
use super::{Store, load, local_path, read_thumbnail, scheme};

pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "wallarium-media-art-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("create temporary directory: {error}"),
            }
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn save_png(path: &Path, width: u32, height: u32, color: [u8; 4]) {
    RgbaImage::from_pixel(width, height, Rgba(color))
        .save_with_format(path, ImageFormat::Png)
        .unwrap();
}

struct BlockedThumbnailRead {
    directory: PathBuf,
    started: mpsc::Sender<Instant>,
    release: mpsc::Receiver<()>,
}

static BLOCKED_THUMBNAIL_READ: Mutex<Option<BlockedThumbnailRead>> = Mutex::new(None);
const TEST_LIMIT: Duration = Duration::from_secs(5);

pub(super) fn pause_thumbnail_read(directory: &Path) {
    let read = {
        let mut pending = BLOCKED_THUMBNAIL_READ.lock().unwrap();
        if pending
            .as_ref()
            .is_some_and(|read| read.directory.as_path() == directory)
        {
            pending.take()
        } else {
            None
        }
    };
    if let Some(read) = read {
        let _ = read.started.send(Instant::now());
        let _ = read.release.recv_timeout(TEST_LIMIT);
    }
}

#[test]
fn file_url_decodes_bytes_and_rejects_nonlocal_or_malformed_paths() {
    assert_eq!(
        local_path("file:///tmp/cover%20art%23%C3%A9.png").as_deref(),
        Some(Path::new("/tmp/cover art#é.png"))
    );
    assert_eq!(
        local_path("FILE://LOCALHOST/tmp/%ff.png")
            .unwrap()
            .as_os_str()
            .as_bytes(),
        b"/tmp/\xff.png"
    );
    assert_eq!(
        local_path("file://localhost/").as_deref(),
        Some(Path::new("/"))
    );
    for url in [
        "file:///tmp/../cover.png",
        "file:///tmp%2f%2e.%2fcover.png",
        "file:///tmp/cover%00.png",
        "file:///tmp/cover%.png",
        "file:///tmp/cover%2",
        "file:///tmp/cover%GG.png",
        "file:///tmp/cover.png?query",
        "file:///tmp/cover.png#fragment",
        "file://remote/tmp/cover.png",
        "file://localhost",
        "file://cover.png",
        "file:/tmp/cover.png",
        "cover.png",
        "http://localhost/tmp/cover.png",
        "https://localhost/tmp/cover.png",
        "data:image/png;base64,abc",
    ] {
        assert_eq!(local_path(url), None, "{url}");
    }
    assert_eq!(scheme("https://localhost/art"), Some("https"));
    assert_eq!(scheme("bad/scheme:abc"), None);
    assert_eq!(scheme("/tmp/plain"), None);
}

#[test]
fn art_url_allows_directory_symlinks_and_rejects_final_symlinks() {
    let temp = TempDir::new();
    let real = temp.path().join("real");
    let linked = temp.path().join("linked");
    fs::create_dir(&real).unwrap();
    symlink(&real, &linked).unwrap();

    let png = real.join("cover.png");
    let link = temp.path().join("linked-cover.png");
    let color = [80, 40, 20, 255];
    save_png(&png, 3, 2, color);
    symlink(&png, &link).unwrap();

    let linked_png = linked.join("cover.png");
    let png_path = local_path(&format!("file://{}", linked_png.display())).unwrap();
    let cover = load(&png_path).expect("load cover through a directory symlink");
    assert_eq!((cover.width, cover.height), (3, 2));
    assert_eq!(cover.rgba, color.repeat(6));

    let link_path = local_path(&format!("file://{}", link.display())).unwrap();
    let Err(error) = load(&link_path) else {
        panic!("loaded cover through a final symlink");
    };
    assert_eq!(
        error.downcast_ref::<Errno>(),
        Some(&Errno::LOOP),
        "unexpected error opening cover symlink: {error:#}"
    );
}

#[test]
fn a_two_color_palette_is_deterministic_and_prefers_a_contrasting_accent() {
    let light = [240, 240, 240, 255];
    let dark = [16, 16, 16, 255];
    let image = RgbaImage::from_fn(5, 1, |x, _| Rgba(if x < 3 { light } else { dark }));
    let colors = palette(&image);
    assert_eq!(palette(&image), colors);
    assert_eq!(colors[0], [240; 3]);
    assert_eq!(colors[1], [16; 3]);
    assert_eq!(colors[3], [16; 3]);
    assert_eq!(colors[4], [0; 3]);
}

#[test]
fn loader_rejects_nonregular_oversized_unsupported_and_corrupt_inputs() {
    let temp = TempDir::new();
    assert!(load(temp.path()).is_err());

    let fifo = temp.path().join("fifo");
    mkfifoat(CWD, &fifo, Mode::RUSR | Mode::WUSR).unwrap();
    assert!(load(&fifo).is_err());

    let large = temp.path().join("sparse.png");
    let file = fs::File::create(&large).unwrap();
    file.set_len(16 * 1024 * 1024 + 1).unwrap();
    assert!(load(&large).is_err());

    let wrong = temp.path().join("wrong.png");
    fs::write(&wrong, b"BM\x00\x00").unwrap();
    assert!(load(&wrong).is_err());
    fs::write(&wrong, b"not an image").unwrap();
    assert!(load(&wrong).is_err());
    fs::write(&wrong, b"\x89PNG\r\n\x1a\n").unwrap();
    assert!(load(&wrong).is_err());

    let huge = temp.path().join("huge.png");
    save_png(&huge, 8193, 1, [255; 4]);
    let Err(error) = load(&huge) else {
        panic!("decoded a PNG wider than the cover limit");
    };
    assert!(matches!(
        error.downcast_ref::<ImageError>(),
        Some(ImageError::Limits(_))
    ));
}

#[test]
fn loader_sniffs_the_format_and_scales_to_deterministic_rgba_and_png() {
    let temp = TempDir::new();
    let path = temp.path().join("large-cover.bin");
    let image = RgbImage::from_pixel(1000, 500, Rgb([80, 40, 20]));
    for format in [ImageFormat::Png, ImageFormat::Jpeg] {
        image.save_with_format(&path, format).unwrap();
        let cover = load(&path).unwrap();
        assert_eq!((cover.width, cover.height), (256, 128));
        assert_eq!(cover.rgba.len(), 256 * 128 * 4);
        let png = image::load_from_memory_with_format(&cover.png, ImageFormat::Png)
            .unwrap()
            .into_rgba8();
        assert_eq!(png.dimensions(), (256, 128));
        assert_eq!(png.as_raw(), &cover.rgba);
        assert_eq!(load(&path).unwrap().png, cover.png);
    }

    let portrait = temp.path().join("portrait.bin");
    save_png(&portrait, 3, 1000, [80, 40, 20, 255]);
    let cover = load(&portrait).unwrap();
    assert_eq!((cover.width, cover.height), (1, 256));
}

#[test]
fn loader_sniffs_jpeg_gif_and_webp_without_a_matching_extension() {
    let temp = TempDir::new();
    let path = temp.path().join("cover.bin");
    let source = RgbImage::from_pixel(4, 3, Rgb([90, 20, 40]));
    for format in [ImageFormat::Jpeg, ImageFormat::Gif, ImageFormat::WebP] {
        source.save_with_format(&path, format).unwrap();
        let cover = load(&path).unwrap();
        assert_eq!((cover.width, cover.height), (4, 3));
        assert_eq!(image::guess_format(&cover.png).unwrap(), ImageFormat::Png);
    }
}

#[test]
fn loader_rejects_a_lossy_webp_frame_larger_than_the_cover_limit() {
    let temp = TempDir::new();
    let path = temp.path().join("oversized-frame.webp");
    let mut bytes = b"RIFF\x28\0\0\0WEBPVP8X\x0a\0\0\0".to_vec();
    // A one-pixel canvas wraps a lossy frame whose embedded width is 16,383.
    bytes.extend([0; 10]);
    bytes.extend(b"VP8 \x0a\0\0\0\x00\x00\x00\x9d\x01\x2a\xff\x3f\x01\x00");
    fs::write(&path, bytes).unwrap();
    let Err(error) = load(&path) else {
        panic!("decoded an oversized WebP frame");
    };
    assert_eq!(error.to_string(), "WebP frame exceeds cover limits");
}

#[test]
fn palette_averages_largest_bucket_rejects_nearby_accents_and_uses_wcag_text() {
    let image = RgbaImage::from_fn(8, 1, |x, _| {
        Rgba(
            [
                [32, 16, 0, 255],
                [34, 18, 2, 255],
                [36, 20, 4, 128],
                [49, 16, 0, 255],
                [51, 18, 2, 255],
                [0, 240, 0, 255],
                [0, 242, 0, 255],
                [1, 245, 255, 255],
            ][x as usize],
        )
    });
    assert_eq!(
        palette(&image),
        [
            [34, 18, 2],
            [0, 241, 0],
            [1, 245, 255],
            [0, 241, 0],
            [255; 3]
        ]
    );
    assert_eq!(
        palette(&RgbaImage::from_pixel(2, 2, Rgba([200, 220, 240, 127]))),
        [[128; 3], [64; 3], [191; 3], [0; 3], [0; 3]]
    );
}

#[test]
fn palette_uses_tertiary_text_or_high_contrast_when_secondary_fails_wcag() {
    let primary = [110, 10, 0, 255];
    let secondary = [0, 15, 150, 255];
    let image = RgbaImage::from_fn(6, 1, |x, _| {
        Rgba(
            [
                primary,
                primary,
                primary,
                secondary,
                secondary,
                [0, 240, 0, 255],
            ][x as usize],
        )
    });
    assert_eq!(
        palette(&image),
        [
            [110, 10, 0],
            [0, 15, 150],
            [0, 240, 0],
            [0, 240, 0],
            [255; 3]
        ]
    );
    let mut image = image;
    image.put_pixel(5, 0, Rgba([50, 0, 55, 255]));
    assert_eq!(
        palette(&image),
        [[110, 10, 0], [0, 15, 150], [50, 0, 55], [255; 3], [255; 3]]
    );
}

#[test]
fn store_deduplicates_retains_two_ids_and_cleans_up_private_files() {
    let temp = TempDir::new();
    let media_dir = temp.path().join("media");
    fs::create_dir(&media_dir).unwrap();
    fs::write(media_dir.join("stale"), b"leftover").unwrap();
    let mut store = Store::open(temp.path()).unwrap();
    assert!(!media_dir.join("stale").exists());
    assert_eq!(
        fs::metadata(&media_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let source = temp.path().join("source.png");
    save_png(&source, 4, 2, [32, 20, 80, 255]);
    let first = store.install(load(&source).unwrap()).unwrap();
    assert_eq!(first.id, store.install(load(&source).unwrap()).unwrap().id);
    let first_path = media_dir.join(format!("art-{}.png", first.id));
    assert_eq!(
        fs::metadata(&first_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let thumbnail = read_thumbnail(temp.path(), first.id).unwrap();
    assert_eq!(
        (thumbnail.id, thumbnail.width, thumbnail.height),
        (first.id, 4, 2)
    );
    assert_eq!(thumbnail.rgba, [32, 20, 80, 255].repeat(8));
    assert_eq!(thumbnail.png, fs::read(&first_path).unwrap());

    save_png(&source, 2, 2, [40, 30, 50, 255]);
    let second = store.install(load(&source).unwrap()).unwrap();
    assert!(second.id > first.id);
    assert!(first_path.exists());
    save_png(&source, 2, 2, [120, 80, 30, 255]);
    let third = store.install(load(&source).unwrap()).unwrap();
    assert!(third.id > second.id);
    assert!(!first_path.exists());
    assert!(read_thumbnail(temp.path(), second.id).is_ok());
    assert!(read_thumbnail(temp.path(), third.id).is_ok());
    assert_eq!(fs::read_dir(&media_dir).unwrap().count(), 2);
    drop(store);
    assert!(!media_dir.exists());
}

#[test]
fn store_cleanup_does_not_follow_symlinks() {
    let temp = TempDir::new();
    let external = temp.path().join("unrelated");
    fs::create_dir(&external).unwrap();
    let preserved = external.join("preserved");
    fs::write(&preserved, b"outside store").unwrap();
    let media_dir = temp.path().join("media");
    symlink(&external, &media_dir).unwrap();
    let store = Store::open(temp.path()).unwrap();
    symlink(&external, media_dir.join("nested")).unwrap();
    drop(store);
    assert_eq!(fs::read(preserved).unwrap(), b"outside store");
    assert!(!media_dir.exists());
}

#[test]
fn thumbnail_reader_rejects_symlink_size_format_and_dimension_violations() {
    let temp = TempDir::new();
    let _store = Store::open(temp.path()).unwrap();
    let path = temp.path().join("media/art-1.png");
    let source = temp.path().join("source.png");
    save_png(&source, 4, 4, [255; 4]);
    symlink(&source, &path).unwrap();
    assert!(read_thumbnail(temp.path(), 1).is_err());
    fs::remove_file(&path).unwrap();
    fs::copy(&source, &path).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(1024 * 1024 + 1)
        .unwrap();
    assert!(read_thumbnail(temp.path(), 1).is_err());
    save_png(&path, 1, 257, [255; 4]);
    assert!(read_thumbnail(temp.path(), 1).is_err());
    fs::write(&path, b"not PNG").unwrap();
    assert!(read_thumbnail(temp.path(), 1).is_err());
}

#[test]
fn timely_playing_wins_while_png_read_is_blocked() {
    use std::{io::Write, os::unix::net::UnixStream, thread};

    use crate::{
        manager::{MediaBootstrap, Ticket, WorkerConnection, WorkerControl},
        media::{Delivery, Event, Playback, Snapshot, Thumbnail, Update},
    };
    use serde_json::json;

    let temp = TempDir::new();
    let _store = Store::open(temp.path()).unwrap();
    let pixel = [15, 25, 35, 255];
    save_png(&temp.path().join("media/art-1.png"), 1, 1, pixel);
    let (started, reading) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    *BLOCKED_THUMBNAIL_READ.lock().unwrap() = Some(BlockedThumbnailRead {
        directory: temp.path().to_owned(),
        started,
        release: blocked,
    });

    let (stream, mut peer) = UnixStream::pair().unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    let WorkerConnection {
        control,
        wire,
        bootstrap,
    } = WorkerControl::connect_with_bootstrap(
        stream,
        Ticket {
            request: 1,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
        false,
        false,
        Some(MediaBootstrap {
            directory: temp.path().to_owned(),
            update: None,
            pending_until: Some(deadline),
        }),
        |_| Ok(()),
    )
    .unwrap();
    bootstrap.unwrap();
    let update = Update {
        revision: 1,
        snapshot: Snapshot {
            playback: Playback::Playing,
            ..Snapshot::default()
        },
        thumbnail: Some(Thumbnail {
            id: 1,
            colors: [[15, 25, 35]; 5],
        }),
        previous_thumbnail_id: None,
    };
    writeln!(peer, "{}", json!({"command": "media", "media": update})).unwrap();

    assert!(control.wait_for_media());
    let first = control.media_since(0).expect("snapshot for the first tick");
    let seen = first.update.revision;
    let received_at = first.at;
    let mut delivery = Delivery::default();
    delivery.receive(first);
    let tick = delivery.pending(Instant::now());
    assert!(tick.events().contains(&Event::Playback(Playback::Playing)));
    assert!(
        tick.events()
            .iter()
            .any(|event| matches!(event, Event::Thumbnail { has: false, .. }))
    );
    tick.commit();

    let read_started = reading.recv_timeout(TEST_LIMIT).unwrap();
    assert!(received_at <= read_started && read_started < deadline);
    thread::sleep(deadline.saturating_duration_since(Instant::now()));
    assert!(Instant::now() >= deadline);
    release.send(()).unwrap();
    drop(peer);
    wire.join().unwrap().unwrap();

    let ready = control.media_since(seen).expect("cover on a later tick");
    assert_eq!(ready.at, received_at);
    let image = ready.thumbnail.as_ref().expect("decoded cover");
    assert_eq!(image.rgba.as_slice(), pixel.as_slice());
    delivery.receive(ready);
    let tick = delivery.pending(Instant::now());
    assert!(
        tick.events()
            .iter()
            .any(|event| matches!(event, Event::Thumbnail { has: true, .. }))
    );
}
