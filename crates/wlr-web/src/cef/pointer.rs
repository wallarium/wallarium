//! UI-thread borrowed CEF dispatch; no event task or retained native pointer.
use super::generated::*;
use crate::{WebError, cef_pointer::Action};
// Pinned include/internal/cef_types.h EVENTFLAG_LEFT_MOUSE_BUTTON.
const LEFT: u32 = 1 << 4;
/// # Safety
/// Borrowed live generated host on CEF's UI thread; no ownership transfers.
pub(super) unsafe fn capture_lost(host: *mut cef_browser_host_t) -> Result<(), WebError> {
    // SAFETY: caller keeps the host/library alive on its required native thread.
    unsafe {
        (*host)
            .send_capture_lost_event
            .ok_or(WebError::Limit("CEF capture-lost API"))?(host);
    }
    Ok(())
}
/// # Safety
/// Borrowed live generated host on CEF's UI thread, valid for all synchronous calls.
pub(super) unsafe fn dispatch(
    host: *mut cef_browser_host_t,
    action: Action,
) -> Result<(), WebError> {
    // Explicit POST-edge state. Chromium135 WebMouseEvent's normalizer ORs on
    // Down/clears on Up, so this mapping is idempotent with it enabled and does
    // not rely on its feature default. MBT_LEFT separately names the changed key.
    let modifiers = if action.buttons != 0 { LEFT } else { 0 };
    let event = cef_mouse_event_t {
        x: action.x,
        y: action.y,
        modifiers,
    };
    // SAFETY: caller supplies borrowed live UI-thread generated host; event lives
    // through each synchronous call. No browser focus or synthetic JS is used.
    unsafe {
        if action.capture_lost {
            (*host)
                .send_capture_lost_event
                .ok_or(WebError::Limit("CEF capture-lost API"))?(host);
        }
        match action.kind {
            0 | 3 | 4 => (*host)
                .send_mouse_move_event
                .ok_or(WebError::Limit("CEF mouse-move API"))?(
                host,
                &event,
                i32::from(action.kind != 0),
            ),
            1 | 2 => (*host)
                .send_mouse_click_event
                .ok_or(WebError::Limit("CEF mouse-click API"))?(
                host,
                &event,
                cef_mouse_button_type_t_MBT_LEFT,
                i32::from(action.kind == 2),
                1,
            ),
            _ => return Err(WebError::Limit("invalid native pointer action")),
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    type NativeCall = (u32, i32, i32, u32, i32, i32);
    thread_local! {static CALLS:RefCell<Vec<NativeCall>>=const{RefCell::new(Vec::new())};}
    unsafe extern "C" fn click(
        _: *mut cef_browser_host_t,
        event: *const cef_mouse_event_t,
        button: cef_mouse_button_type_t,
        up: i32,
        count: i32,
    ) {
        // SAFETY: dispatch supplies one readable stack POD for this synchronous spy.
        let event = unsafe { *event };
        CALLS.with_borrow_mut(|calls| {
            calls.push((button, event.x, event.y, event.modifiers, up, count))
        });
    }
    unsafe extern "C" fn movement(
        _: *mut cef_browser_host_t,
        event: *const cef_mouse_event_t,
        leave: i32,
    ) {
        // SAFETY: same exact stack lifetime as the click spy above.
        let event = unsafe { *event };
        CALLS
            .with_borrow_mut(|calls| calls.push((99, event.x, event.y, event.modifiers, leave, 0)));
    }
    unsafe extern "C" fn lost(_: *mut cef_browser_host_t) {
        CALLS.with_borrow_mut(|calls| calls.push((100, 0, 0, 0, 0, 0)));
    }
    #[test]
    fn native_click_modifiers_are_post_edge_and_capture_cancel_never_synthesizes_up() {
        // SAFETY: generated host table is C POD of nullable function pointers/base;
        // dispatch invokes only the three installed synchronous spy functions.
        let mut host: cef_browser_host_t = unsafe { std::mem::zeroed() };
        host.send_mouse_click_event = Some(click);
        host.send_mouse_move_event = Some(movement);
        host.send_capture_lost_event = Some(lost);
        CALLS.with_borrow_mut(Vec::clear);
        for (kind, buttons, capture_lost) in
            [(1, 1, false), (0, 1, false), (2, 0, false), (3, 0, true)]
        {
            // SAFETY: test owns the whole generated table throughout dispatch;
            // spy functions neither retain its pointer nor access uninstalled fields.
            unsafe {
                dispatch(
                    std::ptr::from_mut(&mut host),
                    Action {
                        kind,
                        x: 17,
                        y: 23,
                        buttons,
                        capture_lost,
                    },
                )
            }
            .unwrap();
        }
        CALLS.with_borrow(|calls| {
            assert_eq!(
                &calls[..],
                &[
                    (0, 17, 23, LEFT, 0, 1),
                    (99, 17, 23, LEFT, 0, 0),
                    (0, 17, 23, 0, 1, 1),
                    (100, 0, 0, 0, 0, 0),
                    (99, 17, 23, 0, 1, 0)
                ]
            )
        });
    }
}
