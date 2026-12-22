//! One kind of the scene disk cache as the process that shows scenes uses it
//! (decision `perf/scene-disk-cache`): reads that journal what they refuse, and
//! writes on a thread of their own.

use std::{
    ffi::OsString,
    fmt, io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Sender, channel},
    },
    thread::{self, JoinHandle},
};

use wlr_host_env::scene_cache::{CacheKey, CacheKind, DiskCache, Lookup};

/// Memory held by results waiting for the writer. A result beyond it is not
/// stored: a later miss.
const WAITING_BYTES: usize = 128 << 20;

/// Where the cache reports what it could not do. Each line is final: the load
/// continues the usual way.
pub(crate) type Journal = Arc<dyn Fn(&str) + Send + Sync>;

/// What a consumer finds under a key.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Found {
    /// A verified body; still untrusted input to the consumer.
    Hit(Vec<u8>),
    /// Nothing, or nothing that could be read (journaled).
    Miss,
    /// An entry that failed a check (journaled).
    Rejected,
}

/// An opened cache directory of one kind and the thread that writes to it.
pub(crate) struct CacheStore {
    files: Arc<Files>,
    writer: CacheWriter,
}

/// The directory and where its failures go.
struct Files {
    cache: DiskCache,
    journal: Journal,
}

impl Files {
    fn report(&self, what: &str, reason: &dyn fmt::Display) {
        report(&self.journal, self.cache.kind(), what, reason);
    }
}

fn report(journal: &Journal, kind: CacheKind, what: &str, reason: &dyn fmt::Display) {
    journal(&format!("scene cache: {} {what}: {reason}", kind.name()));
}

impl CacheStore {
    /// The user's cache directory of `kind`, journaled to stderr; `None` when
    /// the cache is off or cannot be opened.
    pub(crate) fn open_user(kind: CacheKind) -> Option<Self> {
        let journal: Journal = Arc::new(|line| eprintln!("{line}"));
        let var = |name: &str| -> Option<OsString> { std::env::var_os(name) };
        let opened = match DiskCache::open_user(kind, &var) {
            // No absolute cache root: the cache is off by its rule.
            Ok(None) => return None,
            Ok(Some(cache)) => {
                Self::open(cache, Arc::clone(&journal)).map_err(|error| error.to_string())
            }
            Err(error) => Err(error.to_string()),
        };
        opened
            .inspect_err(|error| report(&journal, kind, "unavailable", error))
            .ok()
    }

    /// # Errors
    /// The writer thread cannot be started.
    pub(crate) fn open(cache: DiskCache, journal: Journal) -> io::Result<Self> {
        let files = Arc::new(Files { cache, journal });
        Ok(Self {
            writer: CacheWriter::start(Arc::clone(&files))?,
            files,
        })
    }

    /// [`DiskCache::key`].
    pub(crate) fn key(&self, engine: &[u8], input: &[u8]) -> CacheKey {
        self.files.cache.key(engine, input)
    }

    /// The verified body under `key`; a refused entry is journaled.
    pub(crate) fn get(&self, key: &CacheKey) -> Found {
        match self.files.cache.get(key) {
            Ok(Lookup::Hit(body)) => Found::Hit(body),
            Ok(Lookup::Miss) => Found::Miss,
            Ok(Lookup::Rejected(rejection)) => {
                self.reject(&rejection);
                Found::Rejected
            }
            Err(error) => {
                self.files.report("read failed", &error);
                Found::Miss
            }
        }
    }

    /// Journals a body its consumer refused. The entry stays: the result
    /// computed next replaces it.
    pub(crate) fn reject(&self, reason: &dyn fmt::Display) {
        self.files.report("entry rejected", reason);
    }

    /// Journals `what` went wrong with this cache and why.
    pub(crate) fn report(&self, what: &str, reason: &dyn fmt::Display) {
        self.files.report(what, reason);
    }

    /// Stores what `body` gives, if anything, under `key`. `body` runs on the
    /// writer thread, one at a time; until then it holds `held` bytes.
    pub(crate) fn put(
        &self,
        key: CacheKey,
        held: usize,
        body: impl FnOnce() -> Option<Vec<u8>> + Send + 'static,
    ) {
        self.writer.offer(Write {
            key,
            held,
            body: Box::new(body),
        });
    }
}

/// A result to store. Its body is made only when its turn comes, so no more
/// than one made body is in memory.
struct Write {
    key: CacheKey,
    held: usize,
    body: Box<dyn FnOnce() -> Option<Vec<u8>> + Send>,
}

/// The one thread that writes to a directory. Without work it sleeps on its
/// queue, and nothing wakes it in a parked process. Dropping the writer waits
/// for what is queued.
struct CacheWriter {
    /// Taken only by `Drop`, which closes the queue before joining.
    running: Option<(Sender<Write>, JoinHandle<()>)>,
    /// Sum of `held` over the queue.
    waiting: Arc<AtomicUsize>,
}

impl CacheWriter {
    fn start(files: Arc<Files>) -> io::Result<Self> {
        let (queue, received) = channel::<Write>();
        let waiting = Arc::new(AtomicUsize::new(0));
        let thread = thread::Builder::new()
            .name("scene-cache-writer".into())
            .spawn({
                let waiting = Arc::clone(&waiting);
                move || {
                    for Write { key, held, body } in received {
                        // A body may run a decoder on content or a driver: its
                        // panic costs this result, not the ones behind it.
                        let made = catch_unwind(AssertUnwindSafe(body));
                        match made {
                            Ok(None) => {}
                            Ok(Some(body)) => {
                                if let Err(error) = files.cache.put(&key, &body) {
                                    files.report("write failed", &error);
                                }
                            }
                            Err(_) => files.report("write failed", &"making the result panicked"),
                        }
                        waiting.fetch_sub(held, Ordering::Relaxed);
                    }
                }
            })?;
        Ok(Self {
            running: Some((queue, thread)),
            waiting,
        })
    }

    fn offer(&self, write: Write) {
        let held = write.held;
        let fits = |waiting: usize| {
            waiting
                .checked_add(held)
                .filter(|total| *total <= WAITING_BYTES)
        };
        if self
            .waiting
            .try_update(Ordering::Relaxed, Ordering::Relaxed, fits)
            .is_err()
        {
            return;
        }
        if let Some((queue, _)) = &self.running
            && queue.send(write).is_err()
        {
            // The journal panicked and ended the thread: nothing is stored.
            self.waiting.fetch_sub(held, Ordering::Relaxed);
        }
    }
}

impl Drop for CacheWriter {
    fn drop(&mut self) {
        let Some((queue, thread)) = self.running.take() else {
            return;
        };
        drop(queue); // The writer finishes what is queued, then ends.
        // Only a panicking journal ends the thread early, reported by the hook. The
        // cache is optional: that is no reason to fail a process that is stopping.
        drop(thread.join());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::{Mutex, mpsc};

    use super::*;

    fn store(root: &std::path::Path) -> (CacheStore, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let journal = Arc::clone(&lines);
        let cache = DiskCache::open_at(root, CacheKind::ShaderResults).unwrap();
        let store = CacheStore::open(
            cache,
            Arc::new(move |line| journal.lock().unwrap().push(line.to_owned())),
        );
        (store.unwrap(), lines)
    }

    #[test]
    fn bodies_are_made_on_the_writer_and_stored_before_the_store_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let (writing, lines) = store(root.path());
        let (kept, none) = (writing.key(b"engine", b"1"), writing.key(b"engine", b"2"));
        let (release, released) = mpsc::channel::<()>();
        writing.put(kept, 4, move || {
            released.recv().unwrap();
            Some(b"body".to_vec())
        });
        writing.put(none, 0, || None);
        assert_eq!(writing.get(&kept), Found::Miss, "the caller did not wait");
        release.send(()).unwrap();
        drop(writing);

        let (reading, _) = store(root.path());
        assert_eq!(reading.get(&kept), Found::Hit(b"body".to_vec()));
        assert_eq!(reading.get(&none), Found::Miss);
        assert!(lines.lock().unwrap().is_empty());
    }

    #[test]
    fn a_result_whose_making_panics_costs_only_itself() {
        let root = tempfile::tempdir().unwrap();
        let (writing, lines) = store(root.path());
        let (first, second) = (writing.key(b"engine", b"1"), writing.key(b"engine", b"2"));
        // It holds all of the waiting memory: the second fits once that is free.
        writing.put(first, WAITING_BYTES, || panic!("a decoder bug"));
        while writing.writer.waiting.load(Ordering::Relaxed) != 0 {
            thread::yield_now();
        }
        writing.put(second, WAITING_BYTES, || Some(b"second".to_vec()));
        drop(writing);

        let (reading, _) = store(root.path());
        assert_eq!(reading.get(&first), Found::Miss);
        assert_eq!(reading.get(&second), Found::Hit(b"second".to_vec()));
        assert_eq!(
            *lines.lock().unwrap(),
            ["scene cache: shader-results write failed: making the result panicked"]
        );
    }

    #[test]
    fn results_beyond_the_waiting_memory_are_not_stored_until_it_is_free() {
        let root = tempfile::tempdir().unwrap();
        let (writing, _) = store(root.path());
        let key = |name: &[u8]| writing.key(b"engine", name);
        let (first, second, third) = (key(b"1"), key(b"2"), key(b"3"));
        let (release, released) = mpsc::channel::<()>();
        writing.put(first, WAITING_BYTES, move || {
            released.recv().unwrap();
            Some(b"first".to_vec())
        });
        writing.put(second, 1, || Some(b"second".to_vec()));
        writing.put(third, 0, || Some(b"third".to_vec()));
        release.send(()).unwrap();
        drop(writing);

        let (reading, _) = store(root.path());
        assert_eq!(reading.get(&first), Found::Hit(b"first".to_vec()));
        assert_eq!(reading.get(&second), Found::Miss);
        assert_eq!(reading.get(&third), Found::Hit(b"third".to_vec()));
    }
}
