//! Native renderer bindings for the five media callbacks.
use super::{generated::*, helper::text, property_v8::value_to_v8, refs::Ref};
use crate::cef_media::{Kind, Snapshot};
use std::ptr;

/// # Safety
/// The V8 function name is borrowed from CEF for the current callback.
pub(super) unsafe fn registration_kind(name: *const cef_string_t) -> Option<Kind> {
    // SAFETY: CEF retains the name and its UTF16 memory for this callback;
    // only a matching fixed length is read.
    unsafe {
        let name = name.as_ref()?;
        if name.str_.is_null() {
            return None;
        }
        Kind::ALL.into_iter().find(|kind| {
            let expected = kind.name();
            expected.len() == name.length
                && expected
                    .encode_utf16()
                    .eq(std::slice::from_raw_parts(name.str_, name.length)
                        .iter()
                        .copied())
        })
    }
}

/// # Safety
/// The main-frame context is entered on its renderer thread before author code.
pub(super) unsafe fn install_constants(
    context: &Ref<cef_v8_context_t>,
    global: &Ref<cef_v8_value_t>,
) -> Option<()> {
    // SAFETY: caller retains the entered context and global. Only static
    // source runs before author code. Eval out parameters transfer owned refs.
    unsafe {
        let (_codebuf, code) =
            text("Object.freeze({PLAYBACK_STOPPED:0,PLAYBACK_PLAYING:1,PLAYBACK_PAUSED:2})");
        let (_urlbuf, url) = text("wlr-internal:media-integration");
        let mut value = ptr::null_mut();
        let mut exception = ptr::null_mut();
        let status = context.eval?(context.ptr(), &code, &url, 1, &mut value, &mut exception);
        let value = Ref::owned(value);
        let exception = Ref::owned(exception);
        if status == 0 || exception.is_some() {
            return None;
        }
        let (_namebuf, name) = text("wallpaperMediaIntegration");
        let set = global.set_value_bykey?;
        (set(
            global.ptr(),
            &name,
            value?.transfer(),
            cef_v8_propertyattribute_t_V8_PROPERTY_ATTRIBUTE_READONLY
                | cef_v8_propertyattribute_t_V8_PROPERTY_ATTRIBUTE_DONTDELETE,
        ) != 0)
            .then_some(())
    }
}

struct Entered<'a>(&'a Ref<cef_v8_context_t>);
impl Drop for Entered<'_> {
    fn drop(&mut self) {
        // SAFETY: invoke entered exactly this retained renderer context; the
        // guard stays on that thread and exits it once on every path.
        unsafe {
            if let Some(exit) = self.0.exit {
                exit(self.0.ptr());
            }
        }
    }
}

/// # Safety
/// Context and callback are retained on their renderer thread. No registry
/// borrow may cross this call because authored JS can register listeners again.
pub(super) unsafe fn invoke(
    api: &CefApi,
    context: &Ref<cef_v8_context_t>,
    listener: &Ref<cef_v8_value_t>,
    kind: Kind,
    snapshot: &Snapshot,
) -> Option<()> {
    // SAFETY: the caller retained both V8 objects on this renderer thread.
    // Enter the valid context for fresh object allocation, balance with RAII,
    // and transfer the argument and explicit context once to the invocation.
    unsafe {
        if context.is_valid?(context.ptr()) == 0 || context.enter?(context.ptr()) == 0 {
            return None;
        }
        let _entered = Entered(context);
        let argument = value_to_v8(api, snapshot.part(kind)).ok()?;
        let execute = listener.execute_function_with_context?;
        let argument = argument.transfer();
        let _result = Ref::owned(execute(
            listener.ptr(),
            context.retained().transfer(),
            ptr::null_mut(),
            1,
            &argument,
        ));
        if listener
            .has_exception
            .is_some_and(|check| check(listener.ptr()) != 0)
            && let Some(clear) = listener.clear_exception
        {
            clear(listener.ptr());
        }
        Some(())
    }
}
