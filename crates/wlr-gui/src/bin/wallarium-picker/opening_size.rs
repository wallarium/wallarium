//! Opens the window no larger than the screen area it gets.
//!
//! A Wayland compositor tells a new window its bounds (the screen without
//! panels and the title bar), and winit creates the window within them. Slint
//! then puts the preferred size back over that. So the compositor is asked
//! first, and its answer becomes the preferred size. On X11 the window manager
//! fits the window itself.

use std::{cell::OnceCell, rc::Rc};

use slint::{
    ComponentHandle,
    winit_030::{
        CustomApplicationHandler, EventResult,
        winit::{dpi::LogicalSize, event_loop::ActiveEventLoop},
    },
};

use crate::AppWindow;

/// Sets the opening size of its window once the event loop runs, before Slint
/// creates the native window.
#[derive(Clone, Default)]
pub struct OpeningSize(Rc<OnceCell<slint::Weak<AppWindow>>>);

impl OpeningSize {
    /// The window to size; the backend, and this with it, exists before it.
    pub fn watch(&self, window: &AppWindow) {
        let _ = self.0.set(window.as_weak());
    }
}

impl CustomApplicationHandler for OpeningSize {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) -> EventResult {
        if let Some(window) = self.0.get().and_then(slint::Weak::upgrade) {
            let wanted = LogicalSize::new(window.get_opening_width(), window.get_opening_height());
            if let Some(granted) = granted_size(event_loop, wanted) {
                window.set_opening_width(granted.width);
                window.set_opening_height(granted.height);
            }
        }
        EventResult::Propagate
    }
}

/// The size the compositor gives a new window that wants `wanted`: that of a
/// window which is never drawn, so it does not appear.
#[cfg(target_os = "linux")]
fn granted_size(
    event_loop: &ActiveEventLoop,
    wanted: LogicalSize<f32>,
) -> Option<LogicalSize<f32>> {
    use slint::winit_030::winit::{
        platform::wayland::{ActiveEventLoopExtWayland, WindowAttributesExtWayland},
        window::WindowAttributes,
    };

    if !event_loop.is_wayland() {
        return None;
    }
    let attributes = WindowAttributes::default()
        .with_name(wlr_gui::APP_ID, "")
        .with_inner_size(wanted);
    match event_loop.create_window(attributes) {
        Ok(window) => Some(window.inner_size().to_logical(window.scale_factor())),
        Err(error) => {
            eprintln!("wallarium-picker: the compositor's window bounds are unknown: {error}");
            None
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn granted_size(_: &ActiveEventLoop, _: LogicalSize<f32>) -> Option<LogicalSize<f32>> {
    None
}
