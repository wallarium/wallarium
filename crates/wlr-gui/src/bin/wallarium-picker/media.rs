//! Background image work for the window: card thumbnails and the two playing previews.
//!
//! Only two previews ever animate: the card under the pointer and the selected
//! wallpaper. Every other card shows a still first frame, so an idle window
//! does not redraw.

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
    },
    thread,
    time::Duration,
};

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use wlr_gui::thumbs::{FrameStream, Rgba, ThumbCache};

/// Converts decoded pixels into a buffer the UI thread can turn into an [`Image`].
pub fn pixel_buffer(rgba: &Rgba) -> SharedPixelBuffer<Rgba8Pixel> {
    SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba.pixels, rgba.width, rgba.height)
}

/// A decoded card thumbnail for catalog entry `entry`.
pub struct ThumbReady {
    pub entry: usize,
    pub pixels: Option<SharedPixelBuffer<Rgba8Pixel>>,
}

/// Pending thumbnail jobs (catalog entry, preview path) and their wake-up signal.
type JobQueue = Arc<(Mutex<VecDeque<(usize, PathBuf)>>, Condvar)>;

/// A small pool decoding card thumbnails in queue order.
pub struct ThumbPool {
    queue: JobQueue,
    stop: Arc<AtomicBool>,
}

impl ThumbPool {
    /// Starts `threads` workers; `deliver` runs on a worker thread for every result.
    pub fn start(
        threads: usize,
        cache: ThumbCache,
        deliver: impl Fn(ThumbReady) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let queue: JobQueue = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let deliver = Arc::new(deliver);
        for index in 0..threads {
            let queue = Arc::clone(&queue);
            let stop = Arc::clone(&stop);
            let deliver = Arc::clone(&deliver);
            let cache = cache.clone();
            thread::Builder::new()
                .name(format!("wlr-gui-thumb-{index}"))
                .spawn(move || {
                    loop {
                        let job = {
                            let (lock, ready) = &*queue;
                            let mut jobs = lock.lock().expect("thumb queue lock poisoned");
                            loop {
                                if stop.load(Ordering::Acquire) {
                                    return;
                                }
                                if let Some(job) = jobs.pop_front() {
                                    break job;
                                }
                                jobs = ready.wait(jobs).expect("thumb queue lock poisoned");
                            }
                        };
                        let (entry, path) = job;
                        let pixels = cache.get(&path).ok().map(|rgba| pixel_buffer(&rgba));
                        deliver(ThumbReady { entry, pixels });
                    }
                })?;
        }
        Ok(Self { queue, stop })
    }

    /// Replaces the queue with `jobs` (in priority order).
    pub fn replace(&self, jobs: Vec<(usize, PathBuf)>) {
        let (lock, ready) = &*self.queue;
        let mut queue = lock.lock().expect("thumb queue lock poisoned");
        queue.clear();
        queue.extend(jobs);
        drop(queue);
        ready.notify_all();
    }
}

impl Drop for ThumbPool {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.queue.1.notify_all();
    }
}

/// One frame for a [`Player`] slot, stamped with the request it belongs to.
pub struct FrameReady {
    pub generation: u64,
    pub pixels: SharedPixelBuffer<Rgba8Pixel>,
}

enum Command {
    Play { path: PathBuf, generation: u64 },
    Stop,
}

/// Plays one animated preview at a time on its own thread.
pub struct Player {
    commands: Sender<Command>,
    generation: AtomicU64,
}

impl Player {
    /// Starts the thread; `deliver` runs on it for every frame.
    pub fn start(
        name: &str,
        max_px: u32,
        deliver: impl Fn(FrameReady) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (commands, receiver) = mpsc::channel::<Command>();
        thread::Builder::new().name(name.into()).spawn(move || {
            let mut current: Option<(FrameStream, u64)> = None;
            loop {
                let wait = match &mut current {
                    None => match receiver.recv() {
                        Ok(command) => Some(command),
                        Err(_) => return,
                    },
                    Some((stream, generation)) => {
                        let delay = match stream.next_frame() {
                            Ok(frame) => {
                                deliver(FrameReady {
                                    generation: *generation,
                                    pixels: pixel_buffer(&frame.image),
                                });
                                frame.delay
                            }
                            Err(_) => {
                                current = None;
                                continue;
                            }
                        };
                        match receiver.recv_timeout(delay) {
                            Ok(command) => Some(command),
                            Err(RecvTimeoutError::Timeout) => None,
                            Err(RecvTimeoutError::Disconnected) => return,
                        }
                    }
                };
                match wait {
                    Some(Command::Play { path, generation }) => {
                        current = FrameStream::open(&path, max_px)
                            .ok()
                            .map(|s| (s, generation));
                    }
                    Some(Command::Stop) => current = None,
                    None => {}
                }
            }
        })?;
        Ok(Self {
            commands,
            generation: AtomicU64::new(0),
        })
    }

    /// Starts playing `path`; returns the generation its frames will carry.
    pub fn play(&self, path: PathBuf) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.commands.send(Command::Play { path, generation });
        generation
    }

    /// Stops playback; frames of earlier generations should be ignored.
    pub fn stop(&self) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.commands.send(Command::Stop);
        generation
    }

    /// The generation of the latest request.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }
}

/// An image from a decoded buffer (UI thread only).
pub fn image(pixels: SharedPixelBuffer<Rgba8Pixel>) -> Image {
    Image::from_rgba8(pixels)
}

/// Pause between frames is bounded by the GIF itself; this is the pointer debounce.
pub const HOVER_DELAY: Duration = Duration::from_millis(160);
