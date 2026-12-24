//! Renderer-only literal data construction. No JavaScript source interpolation.
use super::{
    generated::*,
    helper::text,
    page_call::{self, CallError},
    refs::Ref,
};
use crate::{
    WebError,
    cef_general::Outcome,
    cef_personal::{Contents, WordsStopped},
};
use serde_json::Value;
use std::convert::Infallible;

/// The page has a function for the values, but gets none: one of them is personal, and
/// the words of the page are still told.
pub(super) struct Listens;

/// # Safety
/// Context has been retained on its renderer thread and is valid for this call.
pub(super) unsafe fn apply(
    api: &CefApi,
    context: &Ref<cef_v8_context_t>,
    bytes: &[u8],
    words: Option<WordsStopped>,
) -> Result<Outcome, Listens> {
    let Ok(mut event) = crate::cef_properties::decode_event(bytes) else {
        return Ok(Outcome::Failed);
    };
    let personal = crate::cef_properties::take_personal(&mut event);
    let contents = || Contents::of(personal, words).ok_or(Listens);
    // SAFETY: the caller retains this renderer-thread context; event is bounded.
    unsafe { invoke(api, context, "applyUserProperties", &event, contents) }
}
/// # Safety
/// Same retained renderer-thread context contract as `apply`.
pub(super) unsafe fn apply_general(
    api: &CefApi,
    context: &Ref<cef_v8_context_t>,
    fps: u32,
) -> Outcome {
    let Ok(event) = general_event(fps) else {
        return Outcome::Failed;
    };
    // SAFETY: one fixed bounded literal field, no source evaluation or user schema.
    let applied: Result<_, Infallible> = unsafe {
        invoke(api, context, "applyGeneralProperties", &event, || {
            Ok(Contents::Common)
        })
    };
    let Ok(outcome) = applied;
    outcome
}
// This same bounded fixed payload is passed to typed V8 construction below.
// It never goes through the user-property schema/envelope decoder.
fn general_event(fps: u32) -> Result<std::collections::BTreeMap<String, Value>, WebError> {
    crate::cef_session::validate_frame_rate(fps)?;
    Ok(std::collections::BTreeMap::from([(
        "fps".to_owned(),
        Value::from(fps),
    )]))
}
/// `contents` is asked once the page is known to have the function.
///
/// # Safety
/// Retained entered-thread context and bounded literal event, no handles escape.
unsafe fn invoke<E>(
    api: &CefApi,
    context: &Ref<cef_v8_context_t>,
    callback: &str,
    event: &std::collections::BTreeMap<String, Value>,
    contents: impl FnOnce() -> Result<Contents, E>,
) -> Result<Outcome, E> {
    // SAFETY: caller supplies a live renderer context. Enter/exit are paired even
    // on normal early errors; no RefCell borrow is held while authored JS runs.
    unsafe {
        if !context
            .is_valid
            .is_some_and(|call| call(context.ptr()) != 0)
            || !context.enter.is_some_and(|call| call(context.ptr()) != 0)
        {
            return Ok(Outcome::Failed);
        }
        struct Entered<'a>(&'a Ref<cef_v8_context_t>);
        impl Drop for Entered<'_> {
            fn drop(&mut self) {
                // SAFETY: exactly the entered live renderer context above; owner
                // outlives this guard, including reentrant authored callbacks.
                unsafe {
                    if let Some(exit) = self.0.exit {
                        exit(self.0.ptr());
                    }
                }
            }
        }
        let _entered = Entered(context);
        let failed = |_: WebError| CallError::Failed;
        let call = || -> Result<Result<Outcome, E>, CallError> {
            let global = Ref::owned(context.get_global.ok_or(CallError::Failed)?(context.ptr()))
                .ok_or(CallError::Failed)?;
            let Some(listener) = lookup(&global, "wallpaperPropertyListener")? else {
                return Ok(Ok(Outcome::NoListener));
            };
            if !listener
                .is_object
                .is_some_and(|call| call(listener.ptr()) != 0)
            {
                return Ok(Ok(Outcome::NoListener));
            }
            let Some(function) = lookup(&listener, callback)? else {
                return Ok(Ok(Outcome::NoListener));
            };
            if !function
                .is_function
                .is_some_and(|call| call(function.ptr()) != 0)
            {
                return Ok(Ok(Outcome::NoListener));
            }
            let contents = match contents() {
                Ok(contents) => contents,
                Err(refused) => return Ok(Err(refused)),
            };
            let argument = object(api).map_err(failed)?;
            for (key, value) in event {
                let value = value_to_v8(api, value).map_err(failed)?;
                define(&argument, key, value).map_err(failed)?;
            }
            page_call::call(context, &function, Some(&listener), argument, contents)?;
            Ok(Ok(Outcome::Applied))
        };
        call().unwrap_or_else(|error| {
            Ok(match error {
                CallError::Threw => Outcome::Threw,
                CallError::Failed => Outcome::Failed,
            })
        })
    }
}
/// # Safety
/// Every value here is an owned renderer-thread V8 object in the entered context.
unsafe fn exception(value: &Ref<cef_v8_value_t>) -> bool {
    // SAFETY: caller guarantees the exact live V8 value/context/thread.
    unsafe {
        value
            .has_exception
            .is_none_or(|call| call(value.ptr()) != 0)
    }
}
/// A getter of the page may run here, and throw.
///
/// # Safety
/// As for [`page_call::call`].
unsafe fn lookup(
    value: &Ref<cef_v8_value_t>,
    key: &str,
) -> Result<Option<Ref<cef_v8_value_t>>, CallError> {
    // SAFETY: caller's entered renderer context retains value; returned refs own+1.
    unsafe {
        let (_buf, key) = text(key);
        let get = value.get_value_bykey.ok_or(CallError::Failed)?;
        let found = Ref::owned(get(value.ptr(), &key));
        if page_call::threw(value) {
            return Err(CallError::Threw);
        }
        Ok(found)
    }
}
unsafe fn object(api: &CefApi) -> Result<Ref<cef_v8_value_t>, WebError> {
    // SAFETY: entered renderer context; null accessors/interceptors, factory owns+1.
    unsafe {
        Ref::owned((api.cef_v8_value_create_object)(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ))
        .ok_or(WebError::Limit("property object allocation failed"))
    }
}
unsafe fn define(
    object: &Ref<cef_v8_value_t>,
    key: &str,
    value: Ref<cef_v8_value_t>,
) -> Result<(), WebError> {
    // SAFETY: both values in same entered renderer context. Nonzero DONTDELETE
    // selects DefineOwnProperty in pinned CEF, avoiding prototype setters. Value
    // argument transfers+1. Data remains writable/enumerable, nonconfigurable.
    unsafe {
        let (_buf, key) = text(key);
        let set = object
            .set_value_bykey
            .ok_or(WebError::Limit("property define API"))?;
        if set(
            object.ptr(),
            &key,
            value.transfer(),
            cef_v8_propertyattribute_t_V8_PROPERTY_ATTRIBUTE_DONTDELETE,
        ) == 0
            || exception(object)
        {
            return Err(WebError::Limit("literal property definition failed"));
        }
        Ok(())
    }
}
pub(super) unsafe fn value_to_v8(
    api: &CefApi,
    value: &Value,
) -> Result<Ref<cef_v8_value_t>, WebError> {
    // SAFETY: recursively bounded event was validated before entry; all factory
    // results own+1, each object argument is explicitly transferred once.
    unsafe {
        let value = match value {
            Value::Null => Ref::owned((api.cef_v8_value_create_null)()),
            Value::Bool(value) => Ref::owned((api.cef_v8_value_create_bool)(i32::from(*value))),
            Value::Number(value) => Ref::owned((api.cef_v8_value_create_double)(
                value
                    .as_f64()
                    .filter(|v| v.is_finite())
                    .ok_or(WebError::Limit(
                        "property number cannot be a finite JS Number",
                    ))?,
            )),
            Value::String(value) => {
                let (_buf, value) = text(value);
                Ref::owned((api.cef_v8_value_create_string)(&value))
            }
            Value::Object(values) => {
                let result = object(api)?;
                for (key, value) in values {
                    define(&result, key, value_to_v8(api, value)?)?;
                }
                Some(result)
            }
            Value::Array(values) => {
                let result = Ref::owned((api.cef_v8_value_create_array)(values.len() as i32))
                    .ok_or(WebError::Limit("property array allocation failed"))?;
                for (index, value) in values.iter().enumerate() {
                    define(&result, &index.to_string(), value_to_v8(api, value)?)?;
                }
                Some(result)
            }
        };
        value.ok_or(WebError::Limit("property V8 allocation failed"))
    }
}

#[cfg(test)]
mod general_payload_tests {
    use super::general_event;
    #[test]
    fn configured_general_payload_is_exact_numeric_fps_with_shared_bounds() {
        for fps in [1, 15, 60, 180, 240] {
            let event = general_event(fps).unwrap();
            assert_eq!(event.len(), 1);
            assert_eq!(event["fps"].as_u64(), Some(u64::from(fps)));
            assert!(
                event["fps"].is_number(),
                "direct number, not user envelope/string"
            );
        }
        for bad in [0, 241, u32::MAX] {
            assert!(general_event(bad).is_err());
        }
    }
}
