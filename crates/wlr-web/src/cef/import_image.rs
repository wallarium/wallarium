//! Imports-only main-context HTMLImageElement.src compatibility, not file access.
use super::{generated::*, helper::text, refs::Ref};
use crate::{WebError, cef_imports::Catalogue};

const FACTORY: &str = include_str!("import_image.js");

/// # Safety
/// Live retained main-frame context on its renderer thread. Native library remains
/// loaded through this call and all returned references; no RefCell borrow is held.
pub(super) unsafe fn install(
    api: &CefApi,
    context: &Ref<cef_v8_context_t>,
) -> Result<(), WebError> {
    let Some(spec) = std::env::var_os(crate::cef_imports::ENV) else {
        return Ok(()); // Plain projects do not even look up/replace a DOM descriptor.
    };
    let spec = spec
        .to_str()
        .ok_or(WebError::Limit("invalid import bridge catalogue encoding"))?;
    let catalogue = Catalogue::parse(spec)?;
    // SAFETY: caller owns the exact required-thread context; enter has a paired
    // guard even if eval/factory/exception validation returns early below.
    unsafe {
        if !context
            .is_valid
            .is_some_and(|call| call(context.ptr()) != 0)
            || !context.enter.is_some_and(|call| call(context.ptr()) != 0)
        {
            return Err(WebError::Limit("import bridge context unavailable"));
        }
        struct Entered<'a>(&'a Ref<cef_v8_context_t>);
        impl Drop for Entered<'_> {
            fn drop(&mut self) {
                // SAFETY: exactly the context entered above, retained through this
                // scope on its renderer thread; static factory never navigates.
                unsafe {
                    if let Some(exit) = self.0.exit {
                        exit(self.0.ptr());
                    }
                }
            }
        }
        let _entered = Entered(context);
        let factory = evaluate(context)?;
        let (_namespace_buf, namespace) = text(catalogue.namespace());
        let namespace = Ref::owned((api.cef_v8_value_create_string)(&namespace))
            .ok_or(WebError::Limit("import bridge namespace allocation"))?;
        let count = Ref::owned((api.cef_v8_value_create_double)(catalogue.count() as f64))
            .ok_or(WebError::Limit("import bridge count allocation"))?;
        let execute = factory
            .execute_function_with_context
            .ok_or(WebError::Limit("import bridge invocation API"))?;
        let arguments = [namespace.transfer(), count.transfer()];
        let returned = Ref::owned(execute(
            factory.ptr(),
            context.retained().transfer(),
            std::ptr::null_mut(),
            arguments.len(),
            arguments.as_ptr(),
        ));
        if factory
            .has_exception
            .is_none_or(|call| call(factory.ptr()) != 0)
            || returned.is_none_or(|value| {
                !value.is_bool.is_some_and(|call| call(value.ptr()) != 0)
                    || !value
                        .get_bool_value
                        .is_some_and(|call| call(value.ptr()) != 0)
            })
        {
            return Err(WebError::Browser(
                "imported-image bridge installation exception".into(),
            ));
        }
        Ok(())
    }
}
/// # Safety
/// Context is retained and entered on its renderer thread; CEF is still loaded.
unsafe fn evaluate(context: &Ref<cef_v8_context_t>) -> Result<Ref<cef_v8_value_t>, WebError> {
    // SAFETY: only fixed included trusted code is compiled. Out parameters start
    // null and transfer owned CEF references, all wrapped/dropped on every path.
    unsafe {
        let (_code_buf, code) = text(FACTORY);
        let (_url_buf, url) = text("wlr-internal:imported-image-src-v1");
        let mut returned = std::ptr::null_mut();
        let mut exception = std::ptr::null_mut();
        let eval = context
            .eval
            .ok_or(WebError::Limit("import bridge eval API"))?;
        let status = eval(context.ptr(), &code, &url, 1, &mut returned, &mut exception);
        let returned = Ref::owned(returned);
        let exception = Ref::owned(exception);
        if status == 0 || exception.is_some() {
            return Err(WebError::Browser(
                "imported-image bridge static factory exception".into(),
            ));
        }
        returned
            .filter(|value| value.is_function.is_some_and(|call| call(value.ptr()) != 0))
            .ok_or(WebError::Limit("import bridge factory missing"))
    }
}

#[cfg(test)]
#[path = "import_image_tests.rs"]
mod tests;
