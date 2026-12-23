//! Runs a factory of the engine in a page before any script of its own.
use super::{generated::*, helper::text, refs::Ref};
use crate::WebError;

/// Evaluates `source`, a function expression named `url` in stacks, and calls it with a
/// native function `report`. The page never sees that function.
///
/// # Safety
/// The main context is entered on its renderer thread before authored code; `handler`
/// transfers one reference to a live V8 handler that serves `report`.
pub(super) unsafe fn install(
    api: &CefApi,
    context: &Ref<cef_v8_context_t>,
    handler: *mut cef_v8_handler_t,
    report: &str,
    source: &str,
    url: &str,
) -> Result<(), WebError> {
    // SAFETY: caller supplies the entered context; every returned object is owned and
    // the only argument is transferred to the call.
    unsafe {
        let (_name, name) = text(report);
        let report = Ref::owned((api.cef_v8_value_create_function)(&name, handler))
            .ok_or(WebError::Limit("page report allocation"))?;
        let (_code, code) = text(source);
        let (_url, url) = text(url);
        let mut factory = std::ptr::null_mut();
        let mut exception = std::ptr::null_mut();
        let evaluated = context
            .eval
            .ok_or(WebError::Limit("page listener eval API"))?(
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
            .ok_or(WebError::Limit("page listener evaluation"))?;
        let arguments = [report.transfer()];
        let installed = Ref::owned(factory
            .execute_function_with_context
            .ok_or(WebError::Limit("page listener call API"))?(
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
            .ok_or(WebError::Limit("page listener installation"))
    }
}
