//! Reports a WebGL context the page lost and does not restore itself.
use super::{generated::*, helper::text, refs::Ref};
use crate::WebError;

/// The native function the page-side factory calls; it is never a global.
pub(super) const REPORT: &str = "wlrGraphicsLost";
/// Renderer to browser, without arguments.
pub(super) const MESSAGE: &str = "wlr.graphics-lost.v1";

/// # Safety
/// The main context is entered on its renderer thread; `handler` transfers one
/// reference to a live V8 handler that serves [`REPORT`].
pub(super) unsafe fn install(
    api: &CefApi,
    context: &Ref<cef_v8_context_t>,
    handler: *mut cef_v8_handler_t,
) -> Result<(), WebError> {
    // SAFETY: caller supplies the entered context; every returned object is owned and
    // the only argument is transferred to the call.
    unsafe {
        let (_name, name) = text(REPORT);
        let report = Ref::owned((api.cef_v8_value_create_function)(&name, handler))
            .ok_or(WebError::Limit("graphics report allocation"))?;
        let (_code, code) = text(include_str!("graphics_lost.js"));
        let (_url, url) = text("wlr-internal:graphics-lost-v1");
        let mut factory = std::ptr::null_mut();
        let mut exception = std::ptr::null_mut();
        let evaluated = context.eval.ok_or(WebError::Limit("graphics eval API"))?(
            context.ptr(),
            &code,
            &url,
            1,
            &mut factory,
            &mut exception,
        );
        let factory = Ref::owned(factory);
        let exception = Ref::owned(exception);
        let factory = factory
            .filter(|_| evaluated != 0 && exception.is_none())
            .ok_or(WebError::Limit("graphics listener evaluation"))?;
        let arguments = [report.transfer()];
        let installed = Ref::owned(factory
            .execute_function_with_context
            .ok_or(WebError::Limit("graphics call API"))?(
            factory.ptr(),
            context.retained().transfer(),
            std::ptr::null_mut(),
            arguments.len(),
            arguments.as_ptr(),
        ));
        installed
            .filter(|value| {
                value.is_bool.is_some_and(|call| call(value.ptr()) != 0)
                    && value
                        .get_bool_value
                        .is_some_and(|call| call(value.ptr()) != 0)
            })
            .map(drop)
            .ok_or(WebError::Limit("graphics listener installation"))
    }
}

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
