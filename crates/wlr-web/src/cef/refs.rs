//! Private owned references to the generated offset-zero CEF refcounted interfaces.
use std::ops::Deref;
use std::ptr::NonNull;

use super::generated::cef_base_ref_counted_t;
#[cfg(any(test, debug_assertions))]
use super::generated::cef_browser_t;

pub(super) struct Ref<T>(NonNull<T>);
impl<T> Ref<T> {
    /// # Safety
    /// A nonnull pointer must transfer one owned live CEF reference, have a generated
    /// offset-zero base, and be used/dropped on its required thread before CEF shutdown.
    pub unsafe fn owned(pointer: *mut T) -> Option<Self> {
        NonNull::new(pointer).map(Self)
    }
    /// # Safety
    /// Same typed/base/thread contract as owned, but the pointer is callback-borrowed.
    pub unsafe fn borrowed(pointer: *mut T) -> Option<Self> {
        let pointer = NonNull::new(pointer)?;
        // SAFETY: caller guarantees the typed live offset-zero generated base and
        // callback lifetime; retain adds the exact reference returned below.
        unsafe {
            let base = pointer.as_ptr().cast::<cef_base_ref_counted_t>();
            ((*base).add_ref?)(base);
        }
        Some(Self(pointer))
    }
    pub fn ptr(&self) -> *mut T {
        self.0.as_ptr()
    }
    /// Transfers this owned reference into a by-value CEF CAPI parameter.
    pub fn transfer(self) -> *mut T {
        let pointer = self.ptr();
        std::mem::forget(self);
        pointer
    }
    pub fn retained(&self) -> Self {
        // SAFETY: this owner keeps its typed live reference across the retain call.
        unsafe { Self::borrowed(self.ptr()) }.unwrap_or_else(|| std::process::abort())
    }
}
impl<T> Deref for Ref<T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: private constructors require a typed live object. Only shared access
        // to the immutable generated C method table is exposed; no exclusive alias.
        unsafe { self.0.as_ref() }
    }
}
impl<T> Drop for Ref<T> {
    fn drop(&mut self) {
        // SAFETY: remove exactly this owned reference; constructors require correct
        // thread/lifetime and an offset-zero generated base. No pointer escapes Drop.
        unsafe {
            let base = self.ptr().cast::<cef_base_ref_counted_t>();
            if let Some(release) = (*base).release {
                release(base);
            }
        }
    }
}

/// Creates the owned +1 argument for a synthetic browser callback. This seam is
/// absent from production release builds; debug fault code and its CPU oracle
/// deliberately use the same function.
///
/// # Safety
/// The caller retains a live generated CEF browser on the required CEF thread,
/// with native offset-zero base functions and a library alive through the callback.
#[cfg(any(test, debug_assertions))]
pub(super) unsafe fn browser_callback_argument(browser: *mut cef_browser_t) -> *mut cef_browser_t {
    // SAFETY: caller supplies the typed live native interface. Dispatch via its
    // actual C base table; its allocation must never be cast to helper::Object<T>.
    unsafe { Ref::borrowed(browser) }
        .unwrap_or_else(|| std::process::abort())
        .transfer()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // This deliberately differs from helper::Object<cef_browser_t>: a foreign
    // interface's private tail cannot be inferred from the public C method table.
    #[repr(C)]
    struct ForeignBrowser {
        table: cef_browser_t,
        canary: AtomicUsize,
        native_references: AtomicUsize,
    }
    unsafe extern "C" fn native_retain(base: *mut cef_base_ref_counted_t) {
        // SAFETY: this table is registered only in the stable ForeignBrowser test
        // allocation; generated browser/base and repr(C) table both start at zero.
        let foreign = unsafe { &*base.cast::<ForeignBrowser>() };
        foreign.native_references.fetch_add(1, Ordering::Relaxed);
    }
    unsafe extern "C" fn native_release(base: *mut cef_base_ref_counted_t) -> i32 {
        // SAFETY: same exact ForeignBrowser table registration as native_retain.
        let foreign = unsafe { &*base.cast::<ForeignBrowser>() };
        i32::from(foreign.native_references.fetch_sub(1, Ordering::Relaxed) == 1)
    }
    #[test]
    fn foreign_browser_callback_transfer_dispatches_native_refcount_not_rust_object_tail() {
        // SAFETY: generated cef_browser_t is a C POD of a base and nullable method
        // pointers. Only base.add_ref/release are used after their installation.
        let mut table: cef_browser_t = unsafe { std::mem::zeroed() };
        table.base.size = std::mem::size_of::<cef_browser_t>();
        table.base.add_ref = Some(native_retain);
        table.base.release = Some(native_release);
        let mut foreign = Box::new(ForeignBrowser {
            table,
            canary: AtomicUsize::new(0x5a5a),
            native_references: AtomicUsize::new(1),
        });
        let pointer = std::ptr::from_mut(&mut *foreign).cast::<cef_browser_t>();
        // SAFETY: the Box/root keeps the exact generated interface alive; the
        // registered foreign base function supplies the extra callback reference.
        let callback_argument = unsafe { browser_callback_argument(pointer) };
        assert_eq!(foreign.native_references.load(Ordering::Relaxed), 2);
        assert_eq!(foreign.canary.load(Ordering::Relaxed), 0x5a5a);
        {
            // SAFETY: callback_argument transfers exactly the +1 retained above.
            let _callback_owner = unsafe { Ref::owned(callback_argument) }.unwrap();
        }
        assert_eq!(foreign.native_references.load(Ordering::Relaxed), 1);
        assert_eq!(foreign.canary.load(Ordering::Relaxed), 0x5a5a);
        // SAFETY: remove the original logical native root only after callback return;
        // no wrapper remains, and the Box storage is destroyed normally afterwards.
        assert_eq!(unsafe { native_release(pointer.cast()) }, 1);
        assert_eq!(foreign.native_references.load(Ordering::Relaxed), 0);
    }
}
