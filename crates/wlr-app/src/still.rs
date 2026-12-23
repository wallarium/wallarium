//! The picture a running wallpaper shows now, saved as a file for the manager
//! (decision `manager/pictures-in-the-subscription`). The display process
//! already has the frame on the GPU, so nothing is loaded, decoded or advanced
//! for it: one more composition, and the copy is read and encoded on a thread of
//! its own while the wallpaper keeps running.
//!
//! Requests and running threads belong to the process, not to a surface: a
//! surface that goes away waits for no picture, and the next one of the same
//! output serves what is still owed.
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use image::{GenericImageView, Rgb};
use serde_json::{Value, json};
use wlr_render::{FrameReadback, Gpu};

use crate::manager::WorkerControl;

/// JPEG quality of a saved picture: no visible blocks on a full screen, about
/// a tenth of the PNG.
const QUALITY: u8 = 92;

/// The manager's `save-still`: the picture of `output` into `path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StillRequest {
    /// Names the request in the worker's `still` event.
    pub(crate) id: u64,
    pub(crate) output: String,
    /// A file in the manager's private directory; replaced atomically.
    pub(crate) path: PathBuf,
}

impl StillRequest {
    pub(crate) fn command(&self) -> Value {
        json!({"id":self.id,"output":self.output,"path":self.path})
    }

    pub(crate) fn parse(value: &Value) -> Result<Self> {
        let path = PathBuf::from(value["path"].as_str().context("still path missing")?);
        ensure!(path.is_absolute(), "still path must be absolute");
        Ok(Self {
            id: value["id"].as_u64().context("still id missing")?,
            output: value["output"]
                .as_str()
                .context("still output missing")?
                .to_owned(),
            path,
        })
    }
}

/// The pictures this process owes the manager and the ones being saved.
#[derive(Default)]
pub(crate) struct Stills {
    /// The newest request of each output.
    owed: BTreeMap<String, StillRequest>,
    saving: Vec<Saving>,
}

/// A picture being read, encoded and written on its own thread.
struct Saving {
    thread: std::thread::JoinHandle<()>,
    stop: Arc<AtomicBool>,
}

impl Stills {
    pub(crate) fn ask(&mut self, request: StillRequest) {
        self.owed.insert(request.output.clone(), request);
    }

    /// Whether no request waits for a frame.
    pub(crate) fn owes_nothing(&self) -> bool {
        self.owed.is_empty()
    }

    /// The request for `output`, once; `None`: the process has one surface,
    /// so every request is for it.
    pub(crate) fn take(&mut self, output: Option<&str>) -> Option<StillRequest> {
        match output {
            Some(output) => self.owed.remove(output),
            None => self.owed.pop_first().map(|(_, request)| request),
        }
    }

    /// Puts back a request there is no frame for yet, unless a newer one came.
    pub(crate) fn put_back(&mut self, request: StillRequest) {
        self.owed.entry(request.output.clone()).or_insert(request);
    }

    /// Saves `still` as `request` asks and reports it through `control`.
    pub(crate) fn save(
        &mut self,
        still: Still,
        request: StillRequest,
        gpu: Arc<Gpu>,
        control: WorkerControl,
    ) -> io::Result<()> {
        self.saving.retain(|saving| !saving.thread.is_finished());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("wallpaper-still".into())
            .spawn(move || {
                let saved = still.save(&gpu, &request.path, &stopped);
                if !stopped.load(Ordering::Acquire) {
                    control.still_outcome(request.id, &saved);
                }
            })?;
        self.saving.push(Saving { thread, stop });
        Ok(())
    }

    /// The wallpaper leaves the screen: nobody waits for its picture. Running
    /// threads end on their own, within milliseconds.
    pub(crate) fn abandon(&mut self) {
        self.owed.clear();
        for saving in &self.saving {
            saving.stop.store(true, Ordering::Release);
        }
    }

    /// The process ends: its threads hold the GPU device, so they end first.
    pub(crate) fn finish(&mut self) {
        self.abandon();
        for saving in self.saving.drain(..) {
            if saving.thread.join().is_err() {
                eprintln!("the picture thread panicked");
            }
        }
    }
}

/// Refuses to write once the picture is no longer wanted, which ends the encoder.
struct Stoppable<'a, W> {
    inner: W,
    stop: &'a AtomicBool,
}

impl<W: Write> Write for Stoppable<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Acquire) {
            return Err(io::Error::other("the picture is no longer wanted"));
        }
        self.inner.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A composed picture whose copy is on its way from the GPU.
pub(crate) struct Still {
    pub(crate) readback: FrameReadback,
    pub(crate) size: [u32; 2],
}

impl Still {
    /// Waits for the copy and writes it to `path`, whole or not at all.
    fn save(self, gpu: &Gpu, path: &Path, stop: &AtomicBool) -> Result<()> {
        let started = Instant::now();
        let rgba = self.readback.rgba_unless(gpu, stop)?;
        let read = started.elapsed();
        write_jpeg(path, &rgba, self.size, stop)?;
        let [width, height] = self.size;
        eprintln!(
            "picture saved: {width}x{height}, read {} ms, written {} ms",
            read.as_millis(),
            (started.elapsed() - read).as_millis()
        );
        Ok(())
    }
}

/// The pixels as the encoder reads them, block by block: a wallpaper is opaque.
struct Opaque<'a> {
    rgba: &'a [[u8; 4]],
    size: [u32; 2],
}

impl GenericImageView for Opaque<'_> {
    type Pixel = Rgb<u8>;

    fn dimensions(&self) -> (u32, u32) {
        self.size.into()
    }

    fn get_pixel(&self, x: u32, y: u32) -> Rgb<u8> {
        let [red, green, blue, _] = self.rgba[y as usize * self.size[0] as usize + x as usize];
        Rgb([red, green, blue])
    }
}

/// Encodes opaque RGBA pixels next to `path` and moves the file there.
fn write_jpeg(path: &Path, rgba: &[u8], size: [u32; 2], stop: &AtomicBool) -> Result<()> {
    let part = path.with_extension("part");
    let result = (|| {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&part)
            .context("creating the picture file")?;
        let mut writer = Stoppable {
            inner: BufWriter::new(file),
            stop,
        };
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, QUALITY)
            .encode_image(&Opaque {
                rgba: rgba.as_chunks().0,
                size,
            })
            .context("encoding the picture")?;
        writer.flush().context("writing the picture")?;
        std::fs::rename(&part, path).context("placing the picture")
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_survives_its_wire_form_and_needs_an_absolute_path() {
        let request = StillRequest {
            id: 7,
            output: "DP-1".into(),
            path: "/cache/DP-1.jpg".into(),
        };
        assert_eq!(StillRequest::parse(&request.command()).unwrap(), request);
        let mut relative = request.command();
        relative["path"] = "DP-1.jpg".into();
        assert!(StillRequest::parse(&relative).is_err());
    }

    /// One request per output, the newest; one without a frame yet waits, but
    /// never in front of a newer one.
    #[test]
    fn each_output_owes_its_newest_request() {
        let ask = |id, output: &str| StillRequest {
            id,
            output: output.into(),
            path: "/cache/a.jpg".into(),
        };
        let mut stills = Stills::default();
        for (id, output) in [(1, "DP-1"), (2, "DP-2"), (3, "DP-1")] {
            stills.ask(ask(id, output));
        }
        assert_eq!(stills.take(Some("DP-3")), None);
        let first = stills.take(Some("DP-1")).unwrap();
        assert_eq!((first.id, stills.take(Some("DP-1"))), (3, None));
        stills.put_back(first.clone());
        assert_eq!(stills.take(Some("DP-1")), Some(first.clone()));
        stills.ask(ask(4, "DP-1"));
        stills.put_back(first);
        assert_eq!(
            stills.take(None).unwrap().id,
            4,
            "the only surface takes any"
        );
        stills.abandon();
        assert_eq!(stills.take(None), None);
    }

    /// The file appears whole: the old picture stays until the new one is
    /// complete, and a failure leaves no partial file.
    #[test]
    fn a_picture_replaces_the_previous_one_whole() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("DP-1.jpg");
        std::fs::write(&path, b"old").unwrap();
        let red = [200, 10, 10, 255].repeat(16 * 8);
        let wanted = AtomicBool::new(false);
        write_jpeg(&path, &red, [16, 8], &wanted).unwrap();
        let saved = image::open(&path).unwrap().into_rgb8();
        assert_eq!(saved.dimensions(), (16, 8));
        let [r, g, b] = saved.get_pixel(8, 4).0;
        assert!(r > 190 && g < 25 && b < 25, "{r} {g} {b}");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);

        let missing = directory.path().join("gone/DP-1.jpg");
        assert!(write_jpeg(&missing, &red, [16, 8], &wanted).is_err());

        let blue = [10, 10, 200, 255].repeat(16 * 8);
        let stopped = AtomicBool::new(true);
        assert!(write_jpeg(&path, &blue, [16, 8], &stopped).is_err());
        let kept = image::open(&path).unwrap().into_rgb8();
        assert_eq!(kept, saved, "a stopped picture leaves the previous one");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
