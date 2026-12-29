//! Lifetime ownership for the native handles borrowed by the GPU surface.
//!
//! [`NativeTarget`] is the platform-neutral public type; its representation is
//! private. On Linux it is one of two run-time variants (decision `platform/x11-wayland-one-binary-runtime-choice`): a
//! Wayland `wl_surface` role plus its connection, or an X11 window plus the
//! libxcb connection that owns it. On macOS it is an AppKit window and view
//! (`native_appkit.rs`, decision `platform/macos-backend-cfg-modules`). Without a
//! backend for the OS the type is uninhabited: no value can exist, because the
//! only constructor is the platform loop.

#[cfg(target_os = "linux")]
use std::{num::NonZeroU32, ptr::NonNull, sync::Arc};

#[cfg(target_os = "linux")]
use crate::VisualWithdrawalRequest;
#[cfg(not(target_os = "macos"))]
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle,
};
#[cfg(target_os = "linux")]
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle, XcbDisplayHandle,
    XcbWindowHandle,
};
#[cfg(target_os = "linux")]
use smithay_client_toolkit::shell::{WaylandSurface, wlr_layer::LayerSurface, xdg::window::Window};
#[cfg(target_os = "linux")]
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    protocol::{wl_callback::WlCallback, wl_surface::WlSurface},
};
#[cfg(target_os = "linux")]
use x11rb::{connection::Connection as _, protocol::xproto::ConnectionExt as _};

#[cfg(target_os = "linux")]
pub(crate) enum Role {
    Window(Window),
    Background(LayerSurface),
    /// The background window on GNOME. The extension's permission outlives
    /// the window: fields drop in order.
    Desktop {
        window: Window,
        _claim: crate::gnome::Claim,
    },
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Window(_) => "Window",
            Self::Background(_) => "Background",
            Self::Desktop { .. } => "Desktop",
        })
    }
}

/// An X11 window and the libxcb connection that created it. The connection is
/// a real `xcb_connection_t` (wgpu-hal's Xcb surface needs one); the window is
/// destroyed when the last owner drops, after the GPU surface that borrowed it.
#[cfg(target_os = "linux")]
pub(crate) struct X11Window {
    connection: Arc<x11rb::xcb_ffi::XCBConnection>,
    window: NonZeroU32,
    visual: u32,
    screen: i32,
}

#[cfg(target_os = "linux")]
impl X11Window {
    pub(crate) fn new(
        connection: Arc<x11rb::xcb_ffi::XCBConnection>,
        window: NonZeroU32,
        visual: u32,
        screen: i32,
    ) -> Self {
        Self {
            connection,
            window,
            visual,
            screen,
        }
    }

    pub(crate) fn id(&self) -> u32 {
        self.window.get()
    }
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for X11Window {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("X11Window")
            .field("window", &self.window)
            .field("visual", &self.visual)
            .field("screen", &self.screen)
            .finish_non_exhaustive()
    }
}

#[cfg(target_os = "linux")]
impl Drop for X11Window {
    fn drop(&mut self) {
        // The server may already be gone; nothing else can be done about it.
        let _ = self.connection.destroy_window(self.window.get());
        let _ = self.connection.flush();
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
enum Repr {
    Wayland { role: Role, connection: Connection },
    X11(X11Window),
}

/// Opaque owner of the native surface a presenter renders into.
///
/// Its only public capability is [`HasWindowHandle`] + [`HasDisplayHandle`]:
/// pass an `Arc<NativeTarget>` into `wgpu::Instance::create_surface`; the
/// surface retains that owner, which keeps the native handles valid until the
/// GPU surface is dropped. The platform keeps its own clone for the surface
/// lifecycle (input region, scale, withdrawal).
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct NativeTarget {
    repr: Repr,
}

#[cfg(target_os = "linux")]
impl NativeTarget {
    pub(crate) fn new(role: Role, connection: Connection) -> Self {
        Self {
            repr: Repr::Wayland { role, connection },
        }
    }

    pub(crate) fn x11(window: X11Window) -> Self {
        Self {
            repr: Repr::X11(window),
        }
    }

    /// Whether the platform can confirm a visual withdrawal on this target.
    ///
    /// True only where native presentation finishes inside the GPU present
    /// call and a same-connection round trip orders the withdrawal after it:
    /// Vulkan WSI on Wayland attaches, damages and commits within
    /// `vkQueuePresentKHR`, so after it returns a null-buffer commit plus
    /// `wl_display.sync` is the withdrawal. On X11 the presentation engine may
    /// still submit the frame after the call returns, so nothing is confirmed.
    /// Known once, when the target is created; a presenter reads it there and
    /// must not answer `VisualFence::Fenced` when it is false.
    pub fn confirms_visual_withdrawal(&self) -> bool {
        backend_confirms_withdrawal(match &self.repr {
            Repr::Wayland { .. } => crate::backend::Backend::Wayland,
            Repr::X11(_) => crate::backend::Backend::X11,
        })
    }

    /// Why surface-local pointer input cannot be delivered on this target, if
    /// it cannot: X11 windows are always click-through (decision `platform/x11-pointer-click-through`), so a
    /// presenter that asked for `PointerPolicy::SurfaceLocal` gets no pointer
    /// events and should report the degradation. `None` on Wayland.
    pub fn pointer_input_unavailable(&self) -> Option<&'static str> {
        match &self.repr {
            Repr::Wayland { .. } => None,
            Repr::X11(_) => Some(X11_POINTER_UNAVAILABLE),
        }
    }

    /// Called only after the Vulkan/Wayland synchronous present fence. Retains
    /// both native handles and the GPU surface; no device wait/drop is required.
    pub(crate) fn withdraw<D>(
        &self,
        qh: &QueueHandle<D>,
        request: VisualWithdrawalRequest,
    ) -> WlCallback
    where
        D: Dispatch<WlCallback, VisualWithdrawalRequest> + 'static,
    {
        self.surface().attach(None, 0, 0);
        self.surface().commit();
        self.wayland_connection().display().sync(qh, request)
    }

    /// The `wl_surface` of a Wayland target. Only the Wayland loop calls it,
    /// and it only ever holds targets it created.
    pub(crate) fn surface(&self) -> &WlSurface {
        match &self.repr {
            Repr::Wayland { role, .. } => match role {
                Role::Window(window) | Role::Desktop { window, .. } => window.wl_surface(),
                Role::Background(layer) => layer.wl_surface(),
            },
            Repr::X11(_) => unreachable!("the Wayland loop holds only Wayland targets"),
        }
    }

    /// The layer surface, when the target has that role.
    pub(crate) fn layer(&self) -> Option<&LayerSurface> {
        match &self.repr {
            Repr::Wayland {
                role: Role::Background(layer),
                ..
            } => Some(layer),
            Repr::Wayland { .. } | Repr::X11(_) => None,
        }
    }

    fn wayland_connection(&self) -> &Connection {
        match &self.repr {
            Repr::Wayland { connection, .. } => connection,
            Repr::X11(_) => unreachable!("the Wayland loop holds only Wayland targets"),
        }
    }

    /// The X11 window of an X11 target. Only the X11 loop calls it.
    pub(crate) fn x11_window(&self) -> &X11Window {
        match &self.repr {
            Repr::X11(window) => window,
            Repr::Wayland { .. } => unreachable!("the X11 loop holds only X11 targets"),
        }
    }
}

/// Reason reported for a surface-local pointer request on X11.
#[cfg(target_os = "linux")]
pub(crate) const X11_POINTER_UNAVAILABLE: &str = "x11 click-through";

/// The per-backend answer behind [`NativeTarget::confirms_visual_withdrawal`];
/// a function of the backend alone so it is testable without a display.
#[cfg(target_os = "linux")]
pub(crate) fn backend_confirms_withdrawal(backend: crate::backend::Backend) -> bool {
    match backend {
        crate::backend::Backend::Wayland => true,
        crate::backend::Backend::X11 => false,
    }
}

#[cfg(target_os = "linux")]
impl HasWindowHandle for NativeTarget {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let raw = match &self.repr {
            Repr::Wayland { .. } => {
                if !self.surface().is_alive() {
                    return Err(HandleError::Unavailable);
                }
                let pointer = NonNull::new(self.surface().id().as_ptr().cast())
                    .ok_or(HandleError::Unavailable)?;
                RawWindowHandle::Wayland(WaylandWindowHandle::new(pointer))
            }
            Repr::X11(window) => {
                let mut handle = XcbWindowHandle::new(window.window);
                handle.visual_id = NonZeroU32::new(window.visual);
                RawWindowHandle::Xcb(handle)
            }
        };
        // SAFETY: the private representation owns the native window: the Wayland
        // role owns the wl_surface and has no public destroy operation; the X11
        // window is destroyed only in X11Window::drop, i.e. after the last owner
        // of this NativeTarget. Both stay alive for the entire borrow of self.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

#[cfg(target_os = "linux")]
impl HasDisplayHandle for NativeTarget {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        let raw = match &self.repr {
            Repr::Wayland { connection, .. } => {
                let pointer = NonNull::new(connection.backend().display_ptr().cast())
                    .ok_or(HandleError::Unavailable)?;
                RawDisplayHandle::Wayland(WaylandDisplayHandle::new(pointer))
            }
            Repr::X11(window) => {
                let pointer = NonNull::new(window.connection.get_raw_xcb_connection())
                    .ok_or(HandleError::Unavailable)?;
                RawDisplayHandle::Xcb(XcbDisplayHandle::new(Some(pointer), window.screen))
            }
        };
        // SAFETY: the Wayland Connection retains the libwayland backend, and the
        // Arc<XCBConnection> retains the xcb_connection_t, for this borrow; both
        // are private and cannot be disconnected by callers of this API.
        Ok(unsafe { DisplayHandle::borrow_raw(raw) })
    }
}

#[cfg(target_os = "macos")]
#[path = "native_appkit.rs"]
mod appkit;
#[cfg(target_os = "macos")]
pub use appkit::NativeTarget;

/// No backend for this OS: `run` answers Unsupported, so no target is ever made.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[derive(Debug)]
pub struct NativeTarget {
    never: std::convert::Infallible,
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl NativeTarget {
    /// No target exists on this OS; see the Linux documentation.
    pub fn confirms_visual_withdrawal(&self) -> bool {
        match self.never {}
    }

    /// No target exists on this OS; see the Linux documentation.
    pub fn pointer_input_unavailable(&self) -> Option<&'static str> {
        match self.never {}
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl HasWindowHandle for NativeTarget {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        match self.never {}
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl HasDisplayHandle for NativeTarget {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        match self.never {}
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::backend_confirms_withdrawal;
    use crate::backend::Backend;

    #[test]
    fn only_wayland_targets_confirm_visual_withdrawal() {
        // Vulkan WSI on Wayland commits inside vkQueuePresentKHR; X11 gives no
        // such ordering, so its targets must never yield a Fenced answer.
        assert!(backend_confirms_withdrawal(Backend::Wayland));
        assert!(!backend_confirms_withdrawal(Backend::X11));
    }
}
