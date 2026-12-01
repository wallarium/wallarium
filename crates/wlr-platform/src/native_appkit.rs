//! The macOS representation of [`NativeTarget`]: one `NSWindow` and its
//! content `NSView` (decision `platform/macos-backend-cfg-modules`). wgpu creates the `CAMetalLayer` itself
//! from the view (`raw-window-metal`'s `Layer::from_ns_view`, on the main
//! thread), so the target carries nothing else.

use raw_window_handle::{
    AppKitWindowHandle, DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle,
    RawWindowHandle, WindowHandle,
};

use crate::appkit::WindowHandleOwner;

/// Reason reported for a surface-local pointer request on macOS.
pub(crate) const APPKIT_POINTER_UNAVAILABLE: &str = "appkit click-through";

/// Opaque owner of the native surface a presenter renders into.
///
/// Its only public capability is [`HasWindowHandle`] + [`HasDisplayHandle`]:
/// pass an `Arc<NativeTarget>` into `wgpu::Instance::create_surface`; the
/// surface retains that owner, which keeps the window and view alive until
/// the GPU surface is dropped. The objects are released on the main thread
/// (a drop on another thread is sent to the main run loop).
#[derive(Debug)]
pub struct NativeTarget {
    window: WindowHandleOwner,
}

impl NativeTarget {
    pub(crate) fn new(window: WindowHandleOwner) -> Self {
        Self { window }
    }

    pub(crate) fn window(&self) -> &WindowHandleOwner {
        &self.window
    }

    /// Whether the platform can confirm a visual withdrawal on this target:
    /// never on macOS (decision `platform/macos-no-visual-withdrawal-confirm`). The window server shows a Metal
    /// drawable at a later refresh than the present call that queued it, and
    /// no AppKit call orders "nothing of ours is on screen any more" after
    /// that; a presenter must not answer `VisualFence::Fenced` here.
    pub fn confirms_visual_withdrawal(&self) -> bool {
        false
    }

    /// Why surface-local pointer input cannot be delivered: the background
    /// window ignores the mouse (click-through, decision `platform/macos-no-visual-withdrawal-confirm`), so a
    /// presenter that asked for `PointerPolicy::SurfaceLocal` gets no pointer
    /// events and should report the degradation.
    pub fn pointer_input_unavailable(&self) -> Option<&'static str> {
        Some(APPKIT_POINTER_UNAVAILABLE)
    }
}

impl HasWindowHandle for NativeTarget {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let raw = RawWindowHandle::AppKit(AppKitWindowHandle::new(self.window.ns_view()));
        // SAFETY: the view is owned by `self.window` and released only when
        // the last owner of this NativeTarget drops, after every borrow of self.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

impl HasDisplayHandle for NativeTarget {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(DisplayHandle::appkit())
    }
}
