//! Recycled frame storage: a published frame returns its bytes to the decoder on drop.
//!
//! A 4K RGBA frame is 33 MB, above glibc's largest mmap threshold, so a fresh
//! `vec![0; size]` per frame meant mmap/munmap plus a page fault per 4 KiB page.
//! Ownership is the read guard: storage re-enters the pool only when the consumer
//! drops its [`FrameBuffer`], never while any reference to the bytes exists.

use std::{
    fmt,
    ops::{Deref, DerefMut},
    sync::{Arc, Mutex, Weak},
};

/// Idle buffers kept for reuse. Allocation happens only when the free list is
/// empty, so live storage never exceeds the in-flight peak that existed before
/// pooling (queue + worker-held + partial + consumer-held). This cap bounds only
/// what stays resident while nothing is consuming: two frames (66 MB at 4K RGBA).
const RETAINED: usize = 2;

/// Free list shared by one [`crate::VideoDecoder`] across restarts and seeks.
/// Frames hold only a `Weak` reference: once the owner and its worker are gone,
/// retained storage is released and late drops simply free their bytes.
#[derive(Debug, Default)]
pub(crate) struct FramePool {
    free: Mutex<Vec<Vec<u8>>>,
}

impl FramePool {
    /// Storage of exactly `len` bytes; reused contents are stale and must be overwritten.
    pub(crate) fn take(&self, len: usize) -> Vec<u8> {
        let reused = {
            let mut free = self.free.lock().expect("video frame pool lock poisoned");
            // Extent is fixed per decoder; a mismatched entry is simply released.
            free.retain(|buffer| buffer.len() == len);
            free.pop()
        };
        reused.unwrap_or_else(|| vec![0; len])
    }

    /// Return storage that no frame references any more; excess beyond the cap is freed.
    pub(crate) fn give(&self, buffer: Vec<u8>) {
        if buffer.is_empty() {
            return;
        }
        // Drop can run while unwinding: a poisoned lock must not escalate to an
        // abort. The pool is only a cache, so skipping it keeps every invariant.
        if let Ok(mut free) = self.free.lock()
            && free.len() < RETAINED
        {
            free.push(buffer);
        }
    }

    #[cfg(test)]
    pub(crate) fn retained(&self) -> usize {
        self.free
            .lock()
            .expect("video frame pool lock poisoned")
            .len()
    }
}

/// Owned frame bytes. Dereferences to `[u8]`; dropping it recycles the storage
/// into its decoder when that decoder still exists.
pub struct FrameBuffer {
    bytes: Vec<u8>,
    pool: Weak<FramePool>,
}

impl FrameBuffer {
    pub(crate) fn pooled(bytes: Vec<u8>, pool: &Arc<FramePool>) -> Self {
        Self {
            bytes,
            pool: Arc::downgrade(pool),
        }
    }

    /// Detach the bytes from recycling and take them as a plain vector.
    #[must_use]
    pub fn into_vec(mut self) -> Vec<u8> {
        self.pool = Weak::new();
        std::mem::take(&mut self.bytes)
    }
}

impl Drop for FrameBuffer {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.give(std::mem::take(&mut self.bytes));
        }
    }
}

/// Unpooled storage, for frames built outside a decoder (tests, adapters).
impl From<Vec<u8>> for FrameBuffer {
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            pool: Weak::new(),
        }
    }
}

impl Deref for FrameBuffer {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl DerefMut for FrameBuffer {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }
}

impl AsRef<[u8]> for FrameBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Frame payloads are megabytes; print the extent, not every byte.
impl fmt::Debug for FrameBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameBuffer")
            .field("len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

impl PartialEq for FrameBuffer {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}
impl Eq for FrameBuffer {}

impl PartialEq<[u8]> for FrameBuffer {
    fn eq(&self, other: &[u8]) -> bool {
        self.bytes == other
    }
}

impl<const N: usize> PartialEq<[u8; N]> for FrameBuffer {
    fn eq(&self, other: &[u8; N]) -> bool {
        self.bytes == other
    }
}

impl PartialEq<Vec<u8>> for FrameBuffer {
    fn eq(&self, other: &Vec<u8>) -> bool {
        &self.bytes == other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_storage_is_never_handed_out_and_dropped_storage_is_reused() {
        let pool = Arc::new(FramePool::default());
        let first = FrameBuffer::pooled(pool.take(8), &pool);
        let first_ptr = first.as_ptr();
        // While `first` is alive the pool has nothing to give: fresh storage only.
        let second = FrameBuffer::pooled(pool.take(8), &pool);
        assert_ne!(second.as_ptr(), first_ptr);
        assert_eq!(pool.retained(), 0);
        drop(first);
        assert_eq!(pool.retained(), 1);
        let reused = pool.take(8);
        assert_eq!(
            reused.as_ptr(),
            first_ptr,
            "dropped frame storage is recycled"
        );
        assert_eq!(pool.retained(), 0);
        drop(second);
        drop(reused);
    }

    #[test]
    fn retention_is_capped_and_mismatched_or_orphaned_storage_is_released() {
        let pool = Arc::new(FramePool::default());
        let frames: Vec<_> = (0..4)
            .map(|_| FrameBuffer::pooled(pool.take(8), &pool))
            .collect();
        drop(frames);
        assert_eq!(pool.retained(), RETAINED);
        // A different extent never receives stale storage of another size.
        assert_eq!(pool.take(16).len(), 16);
        assert_eq!(pool.retained(), 0);

        let orphan = FrameBuffer::pooled(pool.take(8), &pool);
        drop(pool);
        drop(orphan); // Owner gone: drop frees instead of recycling.

        let pool = Arc::new(FramePool::default());
        let detached = FrameBuffer::pooled(pool.take(8), &pool).into_vec();
        assert_eq!(detached.len(), 8);
        assert_eq!(pool.retained(), 0);
        drop(FrameBuffer::from(vec![1, 2, 3]));
        assert_eq!(pool.retained(), 0);
    }

    #[test]
    fn comparisons_and_debug_see_bytes_not_storage() {
        let buffer = FrameBuffer::from(vec![1, 2, 3]);
        assert_eq!(buffer, [1, 2, 3]);
        assert_eq!(buffer, vec![1, 2, 3]);
        assert_eq!(buffer, *[1_u8, 2, 3].as_slice());
        assert_eq!(buffer, FrameBuffer::from(vec![1, 2, 3]));
        assert_eq!(format!("{buffer:?}"), "FrameBuffer { len: 3, .. }");
    }
}
