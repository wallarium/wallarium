//! Before-authored native handle capture and renderer-loop lifecycle witness.
use super::{generated::*, helper::text, refs::Ref};
use crate::WebError;
/// # Safety
/// Main context is entered/retained on its renderer thread; fixed code only.
pub(super) unsafe fn install(
    context: &Ref<cef_v8_context_t>,
) -> Result<Ref<cef_v8_value_t>, WebError> {
    // SAFETY: callback supplies entered main context, out parameters own +1.
    unsafe {
        let (_code, code) = text(include_str!("activity_handles.js"));
        let (_url, url) = text("wlr-internal:browser-activity-v1");
        let mut result = std::ptr::null_mut();
        let mut exception = std::ptr::null_mut();
        let success = context.eval.ok_or(WebError::Limit("activity eval API"))?(
            context.ptr(),
            &code,
            &url,
            1,
            &mut result,
            &mut exception,
        );
        let result = Ref::owned(result);
        let exception = Ref::owned(exception);
        if success == 0 || exception.is_some() {
            return Err(WebError::Limit("activity trusted handle capture failed"));
        }
        result
            .filter(|result| {
                result
                    .is_function
                    .is_some_and(|call| call(result.ptr()) != 0)
            })
            .ok_or(WebError::Limit("activity lifecycle witness missing"))
    }
}
/// # Safety
/// Context/function retained on renderer thread; no authored callback is invoked.
pub(super) unsafe fn witness(
    context: &Ref<cef_v8_context_t>,
    function: &Ref<cef_v8_value_t>,
) -> Result<u32, WebError> {
    // SAFETY: exact same current context as the captured private function.
    unsafe {
        if !context
            .is_valid
            .is_some_and(|call| call(context.ptr()) != 0)
            || !context.enter.is_some_and(|call| call(context.ptr()) != 0)
        {
            return Err(WebError::Limit("activity context unavailable"));
        }
        struct Entered<'a>(&'a Ref<cef_v8_context_t>);
        impl Drop for Entered<'_> {
            fn drop(&mut self) {
                // SAFETY: retained context entered above, same renderer thread.
                unsafe {
                    if let Some(exit) = self.0.exit {
                        exit(self.0.ptr());
                    }
                }
            }
        }
        let _entered = Entered(context);
        let returned = Ref::owned(function
            .execute_function_with_context
            .ok_or(WebError::Limit("activity witness call API"))?(
            function.ptr(),
            context.retained().transfer(),
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        ));
        if function
            .has_exception
            .is_none_or(|call| call(function.ptr()) != 0)
        {
            return Err(WebError::Limit("activity lifecycle witness exception"));
        }
        let returned = returned.ok_or(WebError::Limit("activity lifecycle witness result"))?;
        if !returned
            .is_int
            .is_some_and(|call| call(returned.ptr()) != 0)
        {
            return Err(WebError::Limit("activity lifecycle witness type"));
        }
        let value =
            returned
                .get_int_value
                .ok_or(WebError::Limit("activity witness integer API"))?(returned.ptr());
        if !(0..=0x0fff_ffff).contains(&value) || value & 8 == 0 {
            return Err(WebError::Limit("invalid activity witness metadata"));
        }
        Ok(value as u32)
    }
}
