//! Reports a WebGL context the page lost and does not restore itself.
use super::{generated::*, helper::text, refs::Ref};

/// The native function the page-side factory calls; it is never a global.
pub(super) const REPORT: &str = "wlrGraphicsLost";
/// The page-side factory for [`super::trusted_listener::install`].
pub(super) const SOURCE: &str = include_str!("graphics_lost.js");
/// Renderer to browser, without arguments.
pub(super) const MESSAGE: &str = "wlr.graphics-lost.v1";

/// Sends [`MESSAGE`] from the frame of the current context.
///
/// # Safety
/// Runs in the entered main context on its renderer thread.
pub(super) unsafe fn report(api: &CefApi) {
    // SAFETY: getters return owned references; the message is transferred.
    unsafe {
        let Some(frame) =
            Ref::owned((api.cef_v8_context_get_current_context)()).and_then(|context| {
                context
                    .get_frame
                    .and_then(|call| Ref::owned(call(context.ptr())))
            })
        else {
            return;
        };
        let (_name, name) = text(MESSAGE);
        if let Some(message) = Ref::owned((api.cef_process_message_create)(&name))
            && let Some(send) = frame.send_process_message
        {
            send(frame.ptr(), 0, message.transfer());
        }
    }
}
