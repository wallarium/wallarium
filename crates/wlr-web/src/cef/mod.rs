//! The sole handwritten CEF FFI boundary, versioned against verified API 13500.

mod activation;
mod activity;
mod activity_ipc;
mod activity_v8;
mod browser_process;
pub(crate) mod diagnostic;
mod general_ipc;
#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    clippy::type_complexity,
    clippy::missing_safety_doc,
    clippy::undocumented_unsafe_blocks,
    reason = "bindgen output from exact CEF13500 headers, checked by native layout assertions"
)]
mod generated;
mod graphics_v8;
mod helper;
mod import_image;
mod media_ipc;
mod media_v8;
mod navigation;
mod page_call;
mod page_duty;
mod page_problems;
mod pointer;
mod property_ipc;
mod property_v8;
mod readiness;
mod refs;
mod renderer;
mod trusted_listener;

pub(crate) use helper::run;
