#![allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code
)]
// Bindgen emits C signatures and raw loader methods, not reviewed safe APIs.
#[allow(clippy::type_complexity, clippy::missing_safety_doc)]
mod generated {
    include!("bindings.rs");
}
use generated::*;
fn main() {
    assert_eq!(CEF_API_VERSION, 13500);
    assert_eq!(std::mem::size_of::<cef_settings_t>(), 440);
    assert_eq!(std::mem::size_of::<cef_window_info_t>(), 88);
    assert_eq!(std::mem::size_of::<cef_app_t>(), 80);
    assert_eq!(std::mem::size_of::<cef_client_t>(), 192);
    assert_eq!(std::mem::size_of::<cef_render_handler_t>(), 176);
    assert_eq!(std::mem::offset_of!(cef_render_handler_t, on_paint), 96);
    assert_eq!(std::mem::size_of::<cef_dev_tools_message_observer_t>(), 80);
    assert_eq!(
        std::mem::offset_of!(cef_dev_tools_message_observer_t, base),
        0
    );
    assert_eq!(
        std::mem::offset_of!(cef_dev_tools_message_observer_t, on_dev_tools_method_result),
        48
    );
    assert_eq!(std::mem::size_of::<cef_registration_t>(), 40);
    assert_eq!(std::mem::offset_of!(cef_registration_t, base), 0);
    assert_eq!(std::mem::size_of::<cef_request_handler_t>(), 128);
    assert_eq!(
        std::mem::offset_of!(cef_request_handler_t, on_before_browse),
        40
    );
    println!("Rust/C API13500 layout smoke PASS");
    // SAFETY: this is the fixed trusted installed CEF shared object. The generated
    // function ABI comes from its exact commit/API13500; object remains alive
    // through every call and library-owned string borrow. No CEF init occurs.
    let api = unsafe {
        CefApi::new(
            std::env::args()
                .nth(1)
                .expect("explicit runtime library argument"),
        )
    }
    .expect("installed CEF exports generated required global symbols");
    let _: unsafe extern "C" fn() -> *mut cef_v8_value_t = api.cef_v8_value_create_null;
    let _: unsafe extern "C" fn(i32) -> *mut cef_v8_value_t = api.cef_v8_value_create_bool;
    let _: unsafe extern "C" fn(*const cef_string_t) -> *mut cef_v8_value_t =
        api.cef_v8_value_create_string;
    let _: unsafe extern "C" fn(
        *mut cef_v8_accessor_t,
        *mut cef_v8_interceptor_t,
    ) -> *mut cef_v8_value_t = api.cef_v8_value_create_object;

    // SAFETY: exact declaration takes two C ints; this first call fixes API13500.
    let hash = unsafe { (api.cef_api_hash)(CEF_API_VERSION, 0) };
    assert!(!hash.is_null(), "installed CEF returns API hash");
    // SAFETY: exact contract returns a library-owned NUL-terminated string,
    // valid while api/library remain alive; no ownership transferred or freed.
    let hash = unsafe { std::ffi::CStr::from_ptr(hash) };
    assert_eq!(hash.to_bytes(), b"5b7c2284ed2542cf6212981d62ca9122fb2a4e88");
    // SAFETY: no-pointer C API query after configuring the supported API.
    assert_eq!(unsafe { (api.cef_api_version)() }, CEF_API_VERSION);
    // SAFETY: exact query signature and valid hash entry 2.
    let commit = unsafe { (api.cef_api_hash)(CEF_API_VERSION, 2) };
    assert!(!commit.is_null(), "installed CEF returns commit hash");
    // SAFETY: same library-owned constant string contract as platform hash.
    assert_eq!(
        unsafe { std::ffi::CStr::from_ptr(commit) }.to_bytes(),
        b"cbc1c5b766aec457ec3a565ea4c738bfc6066564"
    );
    println!("generated CefApi dynamic symbols + installed API13500 guard PASS (no init)");
}
