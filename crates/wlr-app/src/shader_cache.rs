//! Shader worker answers kept on disk between processes (decision
//! `perf/scene-disk-cache`).
//!
//! [`CachedHost`] stands between the load's memo and the worker: a request
//! the memo has not answered is looked up on disk, a miss runs the worker and
//! its answer is queued for the writer thread. The key is the request exactly
//! as the memo keys it (its JSON) under the identity of the worker binary that
//! answers ([`WorkerIdentity`], hashed once by the manager when it admits the
//! installation). A stored answer is untrusted input: it is decoded by the
//! same [`decode_response`] as a worker answer, and everything after that runs
//! unchanged. Only answers are stored; a failed transaction (timeout, crash,
//! cancellation, unconfirmed cleanup) never is.

use std::{
    fmt,
    fs::File,
    io,
    os::unix::fs::{FileExt, MetadataExt},
    str::FromStr,
    sync::{
        Arc,
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use sha2::{Digest, Sha256};
use wlr_content::{
    load_trace::{self, Phase},
    shader::{
        model::{CompileRequest, CompileResponse},
        worker::{ShaderCompileHost, ShaderHostError, decode_response},
    },
};
use wlr_host_env::scene_cache::{CacheKey, CacheKind, DiskCache, Lookup};

use crate::trusted_worker::Executable;

/// First bytes of the engine identity; the SHA-256 of the worker binary follows.
const ENGINE_TAG: &[u8] = b"shader-results/1\0";
/// Answers waiting for the writer. A full queue drops the answer: a later miss.
const WRITE_QUEUE: usize = 32;
/// Read size while hashing the worker binary.
const HASH_CHUNK: usize = 1 << 20;

/// Where the cache reports what it could not do. Each line is final: the load
/// continues the usual way.
pub(crate) type Journal = Arc<dyn Fn(&str) + Send + Sync>;

/// The journal of a process whose stderr is one.
pub(crate) fn stderr_journal() -> Journal {
    Arc::new(|line| eprintln!("{line}"))
}

/// The user's cache directory of `kind`; `None` when the cache is off or
/// cannot be opened (journaled).
pub(crate) fn open_user(kind: CacheKind, journal: &Journal) -> Option<DiskCache> {
    // `Ok(None)`: no absolute cache root, the cache is off by its rule.
    DiskCache::open_user(kind, &|name| std::env::var_os(name)).unwrap_or_else(|error| {
        journal(&format!(
            "scene cache: {} unavailable: {error}",
            kind.name()
        ));
        None
    })
}

/// The shader worker binary as the manager admitted it: the file it read and
/// the SHA-256 of its bytes. Passed to the process that shows scenes, which
/// uses the cache only while its pinned worker is that same file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkerIdentity {
    sha256: [u8; 32],
    file: FileId,
}

impl WorkerIdentity {
    /// Hashes the pinned `executable` through its descriptor, from offset 0.
    pub(crate) fn of(executable: &Executable) -> io::Result<Self> {
        let file = executable.pinned()?;
        let id = FileId::of(&file)?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0; HASH_CHUNK];
        let mut offset = 0u64;
        loop {
            match file.read_at(&mut buffer, offset) {
                Ok(0) => break,
                Ok(read) => {
                    hash.update(&buffer[..read]);
                    offset += read as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        // A file that changed while it was read is not the file stated.
        if FileId::of(&file)? != id {
            return Err(io::Error::other(
                "the shader worker changed while it was hashed",
            ));
        }
        Ok(Self {
            sha256: hash.finalize().into(),
            file: id,
        })
    }

    /// Whether `executable` is the admitted file, unchanged.
    fn admits(&self, executable: &Executable) -> io::Result<bool> {
        Ok(FileId::of(&executable.pinned()?)? == self.file)
    }

    /// The engine part of every key.
    fn engine(&self) -> Vec<u8> {
        [ENGINE_TAG, &self.sha256].concat()
    }
}

/// `<sha256 hex>:<dev>:<ino>:<size>:<mtime s>.<ns>:<ctime s>.<ns>`, the form
/// of the bootstrap and of `--shader-worker-identity`.
impl fmt::Display for WorkerIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.sha256 {
            write!(f, "{byte:02x}")?;
        }
        let FileId {
            dev,
            ino,
            size,
            mtime,
            ctime,
        } = self.file;
        write!(
            f,
            ":{dev}:{ino}:{size}:{}.{}:{}.{}",
            mtime.0, mtime.1, ctime.0, ctime.1
        )
    }
}

impl FromStr for WorkerIdentity {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        fn field<T: FromStr>(part: &str, text: &str) -> Result<T, String> {
            part.parse().map_err(|_| malformed(text))
        }
        fn time(part: &str, text: &str) -> Result<(i64, i64), String> {
            let (seconds, nanoseconds) = part.split_once('.').ok_or_else(|| malformed(text))?;
            Ok((field(seconds, text)?, field(nanoseconds, text)?))
        }
        let parts: Vec<&str> = text.split(':').collect();
        let [hex, dev, ino, size, mtime, ctime] = parts.as_slice() else {
            return Err(malformed(text));
        };
        if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(malformed(text));
        }
        let mut sha256 = [0; 32];
        for (index, byte) in sha256.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[2 * index..2 * index + 2], 16)
                .map_err(|_| malformed(text))?;
        }
        Ok(Self {
            sha256,
            file: FileId {
                dev: field(dev, text)?,
                ino: field(ino, text)?,
                size: field(size, text)?,
                mtime: time(mtime, text)?,
                ctime: time(ctime, text)?,
            },
        })
    }
}

fn malformed(text: &str) -> String {
    format!("malformed shader worker identity: {text:?}")
}

/// What tells two states of a file apart without reading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl FileId {
    fn of(file: &File) -> io::Result<Self> {
        let info = file.metadata()?;
        Ok(Self {
            dev: info.dev(),
            ino: info.ino(),
            size: info.size(),
            mtime: (info.mtime(), info.mtime_nsec()),
            ctime: (info.ctime(), info.ctime_nsec()),
        })
    }
}

/// The host of one scene preparation: `inner` behind `disk` while the pinned
/// worker is the one `disk` was opened for, otherwise `inner` alone.
pub(crate) fn host<'a, H: ShaderCompileHost + Sync>(
    inner: &'a H,
    executable: &Executable,
    disk: Option<&'a Disk>,
) -> CachedHost<'a, H> {
    CachedHost {
        inner,
        disk: disk.filter(|disk| disk.admits(executable)),
    }
}

/// An opened cache directory and the one thread that writes to it, for the
/// answers of one worker binary. The process that shows scenes opens one.
pub(crate) struct Disk {
    cache: Arc<DiskCache>,
    journal: Journal,
    worker: WorkerIdentity,
    /// [`WorkerIdentity::engine`] of `worker`.
    engine: Vec<u8>,
    /// Taken only by `Drop`, which closes the queue before joining.
    writer: Option<Writer>,
}

/// The queue of answers to store and the thread that stores them.
struct Writer {
    queue: SyncSender<(CacheKey, Vec<u8>)>,
    thread: JoinHandle<()>,
}

impl Disk {
    /// The user's cache directory for the answers of `worker`; `None` when the
    /// cache is off or cannot be opened (journaled to stderr).
    pub(crate) fn open_user(worker: WorkerIdentity) -> Option<Self> {
        let journal = stderr_journal();
        let cache = open_user(CacheKind::ShaderResults, &journal)?;
        Self::open(Arc::new(cache), worker, Arc::clone(&journal))
            .inspect_err(|error| {
                journal(&format!(
                    "scene cache: shader-results unavailable: writer thread: {error}"
                ));
            })
            .ok()
    }

    pub(crate) fn open(
        cache: Arc<DiskCache>,
        worker: WorkerIdentity,
        journal: Journal,
    ) -> io::Result<Self> {
        let (queue, received) = sync_channel::<(CacheKey, Vec<u8>)>(WRITE_QUEUE);
        let thread = thread::Builder::new()
            .name("scene-cache-writer".into())
            .spawn({
                let cache = Arc::clone(&cache);
                let journal = Arc::clone(&journal);
                move || {
                    for (key, body) in received {
                        if let Err(error) = cache.put(&key, &body) {
                            journal(&format!(
                                "scene cache: shader-results write failed: {error}"
                            ));
                        }
                    }
                }
            })?;
        Ok(Self {
            cache,
            journal,
            engine: worker.engine(),
            worker,
            writer: Some(Writer { queue, thread }),
        })
    }

    /// Whether `executable` is the worker this cache answers for; journals why not.
    fn admits(&self, executable: &Executable) -> bool {
        let reason = match self.worker.admits(executable) {
            Ok(true) => return true,
            Ok(false) => "the shader worker is not the file the manager admitted".to_owned(),
            Err(error) => format!("shader worker binary: {error}"),
        };
        (self.journal)(&format!(
            "scene cache: shader-results off for this load: {reason}"
        ));
        false
    }

    /// The stored answer to `request`, decoded and checked as a worker answer.
    fn lookup(&self, request: &CompileRequest, key: &CacheKey) -> Option<CompileResponse> {
        let _trace = load_trace::span(Phase::ShaderCacheRead);
        let reason = match self.cache.get(key) {
            Ok(Lookup::Hit(body)) => match decode_response(request, &body) {
                Ok(response) => {
                    load_trace::count(Phase::ShaderCacheHit);
                    return Some(response);
                }
                // Left in place: the answer the worker gives next replaces it.
                Err(reason) => reason,
            },
            Ok(Lookup::Miss) => {
                load_trace::count(Phase::ShaderCacheMiss);
                return None;
            }
            Ok(Lookup::Rejected(rejection)) => rejection.to_string(),
            Err(error) => {
                load_trace::count(Phase::ShaderCacheMiss);
                (self.journal)(&format!("scene cache: shader-results read failed: {error}"));
                return None;
            }
        };
        load_trace::count(Phase::ShaderCacheReject);
        (self.journal)(&format!(
            "scene cache: shader-results entry rejected: {reason}"
        ));
        None
    }

    /// Queues `response` for the writer, off the loading thread.
    fn store(&self, key: CacheKey, response: &CompileResponse) {
        let body = match serde_json::to_vec(response) {
            Ok(body) => body,
            Err(error) => {
                (self.journal)(&format!(
                    "scene cache: shader-results write failed: {error}"
                ));
                return;
            }
        };
        if let Some(Writer { queue, .. }) = &self.writer {
            // Full or closed: the answer is not stored and a later load misses.
            let _ = queue.try_send((key, body));
        }
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        let Some(Writer { queue, thread }) = self.writer.take() else {
            return;
        };
        drop(queue); // The writer finishes what is queued, then ends.
        if let Err(panic) = thread.join()
            && !thread::panicking()
        {
            std::panic::resume_unwind(panic);
        }
    }
}

/// `inner` behind the disk cache.
pub(crate) struct CachedHost<'a, H> {
    inner: &'a H,
    /// `None`: the cache is off and every request goes to `inner`.
    disk: Option<&'a Disk>,
}

impl<H: ShaderCompileHost> ShaderCompileHost for CachedHost<'_, H> {
    fn transact(
        &self,
        request: &CompileRequest,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        let transact = || self.inner.transact(request, deadline, cancel);
        let Some(disk) = self.disk else {
            return transact();
        };
        // The same bytes the load's memo keys the request by.
        let Ok(input) = serde_json::to_vec(request) else {
            return transact();
        };
        let key = disk.cache.key(&disk.engine, &input);
        if let Some(response) = disk.lookup(request, &key) {
            return Ok(response);
        }
        let response = transact()?;
        disk.store(key, &response);
        Ok(response)
    }
}

#[cfg(test)]
#[path = "../tests/shader_host/cache.rs"]
mod tests;
