//! What CEF tells of the processes the browser starts.
use std::sync::atomic::{AtomicU32, Ordering};

use super::{
    generated::*,
    helper::{callback, text},
    refs::Ref,
};

/// GPU processes started so far. CEF has one browser in a process, and it gives the
/// callback nothing of ours to keep the number in.
static GPU_LAUNCHES: AtomicU32 = AtomicU32::new(0);

/// How many GPU processes the browser has started: with the second one the first is gone.
pub(super) fn gpu_launches() -> u32 {
    GPU_LAUNCHES.load(Ordering::Acquire)
}

/// Counts a GPU process, the first one and every one that takes its place.
pub(super) unsafe extern "C" fn before_child_launch(
    this: *mut cef_browser_process_handler_t,
    command_line: *mut cef_command_line_t,
) {
    callback(|| {
        // SAFETY: CEF transfers one reference to the command line of the new process and
        // borrows our handler; the switch value is a userfree string released once.
        unsafe {
            let Some(line) = Ref::owned(command_line) else {
                return;
            };
            let (_name, name) = text("type");
            let Some(value) = line.get_switch_value.map(|get| get(line.ptr(), &name)) else {
                return;
            };
            if super::page_call::taken(super::renderer::free_string(this), value) == "gpu-process" {
                GPU_LAUNCHES.fetch_add(1, Ordering::AcqRel);
            }
        }
    });
}
