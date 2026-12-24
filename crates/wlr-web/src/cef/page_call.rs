//! Calls the functions a page gave to the engine, and carries what the page-side listener
//! tells from the renderer to the browser process.
use super::{generated::*, helper::text, refs::Ref};
use crate::WebError;
use crate::cef_page_problem::CefPageProblemKind as Kind;
use crate::cef_personal::Contents;

/// The native function of the page-side listener; it is never a global.
pub(super) const REPORT: &str = "wlrPageProblem";
/// Renderer to browser: `[code, message, address]`.
const MESSAGE: &str = "wlr.page-problem.v1";
/// The codes of `page_problems.js`.
const EXCEPTION: i32 = 1;
const REFUSAL: i32 = 2;
const REJECTED_TYPE_ERROR: i32 = 3;
const MEDIA: i32 = 4;
/// UTF-16 units of a string that are read at all.
pub(super) const MAX_UNITS: usize = 1024;
/// The same for a line of the console: an address within it, itself cut by the browser at
/// 1024, must not hide what is said of it.
pub(super) const MAX_CONSOLE_UNITS: usize = 4 * MAX_UNITS;

/// Why a function of the page did not return.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum CallError {
    /// It threw. The page has got its value, and the browser tells of the exception as of
    /// any other the page leaves uncaught.
    Threw,
    /// It could not be called.
    Failed,
}

/// What a renderer told of its page.
pub(super) enum Report {
    Problem {
        kind: Kind,
        message: String,
        url: String,
    },
    /// A refusal by the page's policy; the browser process tells which of its two kinds.
    Refusal { directive: String, address: String },
    /// An uncaught rejection that a refused request ends in, and a broken script too.
    RejectedTypeError { message: String },
}

/// Calls `function` of the page with one argument. This is the only way a value gets to a
/// page, so what the argument holds is asked here.
///
/// # Safety
/// The context is entered on its renderer thread, and every value belongs to it. No
/// registry borrow may cross this call: the page may call the engine back.
pub(super) unsafe fn call(
    context: &Ref<cef_v8_context_t>,
    function: &Ref<cef_v8_value_t>,
    receiver: Option<&Ref<cef_v8_value_t>>,
    argument: Ref<cef_v8_value_t>,
    _: Contents,
) -> Result<(), CallError> {
    // SAFETY: caller's entered context; the argument, the receiver and the context are
    // transferred once, the returned value is owned.
    unsafe {
        let execute = function
            .execute_function_with_context
            .ok_or(CallError::Failed)?;
        let argument = argument.transfer();
        let returned = Ref::owned(execute(
            function.ptr(),
            context.retained().transfer(),
            receiver.map_or(std::ptr::null_mut(), |value| value.retained().transfer()),
            1,
            &argument,
        ));
        if threw(function) {
            return Err(CallError::Threw);
        }
        returned.map(drop).ok_or(CallError::Failed)
    }
}

/// Whether the last use of `value` ran into an exception of the page; clears it.
///
/// # Safety
/// As for [`call`].
pub(super) unsafe fn threw(value: &Ref<cef_v8_value_t>) -> bool {
    // SAFETY: a live value of the entered context on its thread.
    unsafe {
        let threw = value
            .has_exception
            .is_some_and(|check| check(value.ptr()) != 0);
        if threw && let Some(clear) = value.clear_exception {
            clear(value.ptr());
        }
        threw
    }
}

/// Serves [`REPORT`], called with `(code, message, address)`.
///
/// # Safety
/// Runs in the entered main context on its renderer thread; the arguments are owned.
pub(super) unsafe fn report(api: &CefApi, arguments: &[Option<Ref<cef_v8_value_t>>]) {
    // SAFETY: as above; getters check the type and return owned values.
    unsafe {
        let [Some(code), Some(message), Some(url)] = arguments else {
            return;
        };
        let read = |value: &Ref<cef_v8_value_t>| {
            value
                .is_string
                .is_some_and(|check| check(value.ptr()) != 0)
                .then(|| value.get_string_value)
                .flatten()
                .map_or_else(String::new, |get| {
                    taken(api.cef_string_userfree_utf16_free, get(value.ptr()))
                })
        };
        let frame = Ref::owned((api.cef_v8_context_get_current_context)()).and_then(|context| {
            context
                .get_frame
                .and_then(|get| Ref::owned(get(context.ptr())))
        });
        if let (Some(frame), Some(get)) = (frame, code.get_int_value) {
            let code = get(code.ptr());
            send(api, &frame, code, &read(message), &read(url));
        }
    }
}

/// # Safety
/// `value` is null or a userfree string this call owns.
pub(super) unsafe fn taken(
    free: unsafe extern "C" fn(cef_string_userfree_utf16_t),
    value: cef_string_userfree_utf16_t,
) -> String {
    // SAFETY: the caller's string is read before its only release.
    unsafe {
        let result = bounded(value, MAX_UNITS);
        if !value.is_null() {
            free(value);
        }
        result
    }
}

/// The start of a string of a page, which may be of any length and not quite UTF-16.
///
/// # Safety
/// `value` is null or a CEF string live for this call.
pub(super) unsafe fn bounded(value: *const cef_string_t, units: usize) -> String {
    // SAFETY: a non-null CEF string holds `length` units at a non-null `str_`.
    unsafe {
        match value.as_ref() {
            Some(value) if !value.str_.is_null() => String::from_utf16_lossy(
                std::slice::from_raw_parts(value.str_, value.length.min(units)),
            ),
            _ => String::new(),
        }
    }
}

/// Best effort: a report that cannot be sent leaves the page as it is.
///
/// # Safety
/// The frame is live on its renderer thread.
unsafe fn send(api: &CefApi, frame: &Ref<cef_frame_t>, code: i32, message: &str, url: &str) {
    // SAFETY: getters return owned references; the message is transferred.
    unsafe {
        let (_name, name) = text(MESSAGE);
        let Some(native) = Ref::owned((api.cef_process_message_create)(&name)) else {
            return;
        };
        let list = native
            .get_argument_list
            .and_then(|get| Ref::owned(get(native.ptr())));
        if let Some(list) = list
            && let (Some(resize), Some(int), Some(string)) =
                (list.set_size, list.set_int, list.set_string)
            && let Some(send) = frame.send_process_message
        {
            let (_message, message) = text(message);
            let (_url, url) = text(url);
            resize(list.ptr(), 3);
            int(list.ptr(), 0, code);
            string(list.ptr(), 1, &message);
            string(list.ptr(), 2, &url);
            send(frame.ptr(), 0, native.transfer());
        }
    }
}

/// Reads a report in the browser process; `None` for any other message. The renderer is
/// not trusted: what it may not say is an error.
///
/// # Safety
/// The callback owns a live message on its CEF thread.
pub(super) unsafe fn decode(
    free: unsafe extern "C" fn(cef_string_userfree_utf16_t),
    message: *mut cef_process_message_t,
) -> Option<Result<Report, WebError>> {
    const INVALID: WebError = WebError::Limit("invalid page problem");
    // SAFETY: the list is owned, each string is userfree and released once.
    unsafe {
        let list = super::renderer::named_message_list(free, message, MESSAGE)?;
        let (Some(size), Some(int), Some(string)) = (list.get_size, list.get_int, list.get_string)
        else {
            return Some(Err(INVALID));
        };
        if size(list.ptr()) != 3 {
            return Some(Err(INVALID));
        }
        let code = int(list.ptr(), 0);
        let message = taken(free, string(list.ptr(), 1));
        let url = taken(free, string(list.ptr(), 2));
        let problem = |kind, message, url| Report::Problem { kind, message, url };
        Some(match code {
            EXCEPTION => Ok(problem(Kind::Exception, message, url)),
            MEDIA => Ok(problem(Kind::Media, message, url)),
            REFUSAL => Ok(Report::Refusal {
                directive: message,
                address: url,
            }),
            REJECTED_TYPE_ERROR => Ok(Report::RejectedTypeError { message }),
            _ => Err(INVALID),
        })
    }
}
