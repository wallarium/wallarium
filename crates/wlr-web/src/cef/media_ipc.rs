//! One complete media snapshot per document ticket, with a bounded receipt.
use super::{generated::*, helper::text, refs::Ref, renderer::named_message_list};
use crate::{
    cef_media::{MAX_BYTES, Snapshot},
    cef_media_state::Ticket,
};

const NAME: &str = "wlr.media.v1";

pub(super) enum Message {
    State(Ticket, Snapshot),
    Received(Ticket),
}

/// # Safety
/// The callback retains the message and the CEF library on this native thread.
pub(super) unsafe fn decode(
    free_string: unsafe extern "C" fn(cef_string_userfree_utf16_t),
    message: *mut cef_process_message_t,
    from_browser: bool,
) -> Option<Message> {
    // SAFETY: the live callback message supplies an owned list and a userfree
    // string. Check arity and types before invoking slot accessors.
    unsafe {
        let list = named_message_list(free_string, message, NAME)?;
        let size = list.get_size?(list.ptr());
        let expected_size = if from_browser { 5 } else { 4 };
        let kind = list.get_type?;
        if size != expected_size
            || (0..4).any(|index| kind(list.ptr(), index) != cef_value_type_t_VTYPE_INT)
        {
            return None;
        }
        let int = list.get_int?;
        let ticket = Ticket {
            context: int(list.ptr(), 0),
            process: int(list.ptr(), 1),
            revision: u64::from(int(list.ptr(), 2) as u32)
                | (u64::from(int(list.ptr(), 3) as u32) << 32),
        };
        if ticket.context <= 0 || ticket.process <= 0 || ticket.revision == 0 {
            return None;
        }
        if !from_browser {
            return Some(Message::Received(ticket));
        }
        if ticket.process != std::process::id() as i32
            || kind(list.ptr(), 4) != cef_value_type_t_VTYPE_STRING
        {
            return None;
        }
        let string = list.get_string?(list.ptr(), 4);
        if string.is_null() {
            return None;
        }
        let payload = if (1..=MAX_BYTES).contains(&(*string).length) && !(*string).str_.is_null() {
            String::from_utf16(std::slice::from_raw_parts((*string).str_, (*string).length)).ok()
        } else {
            None
        };
        free_string(string);
        let snapshot = Snapshot::decode(payload?.as_bytes(), ticket.revision).ok()?;
        Some(Message::State(ticket, snapshot))
    }
}

/// # Safety
/// The API and frame are live on the CEF UI or renderer thread, respectively.
pub(super) unsafe fn send(
    api: &CefApi,
    frame: *mut cef_frame_t,
    ticket: Ticket,
    bytes: Option<&[u8]>,
) -> Option<()> {
    // SAFETY: caller retains the live API/frame on its native thread. Message
    // and list getters return owned refs, and only the message transfers to CEF.
    unsafe {
        let (_namebuf, name) = text(NAME);
        let message = Ref::owned((api.cef_process_message_create)(&name))?;
        let list = Ref::owned(message.get_argument_list?(message.ptr()))?;
        if list.set_size?(list.ptr(), if bytes.is_some() { 5 } else { 4 }) == 0 {
            return None;
        }
        let set = list.set_int?;
        for (index, value) in [
            ticket.context,
            ticket.process,
            ticket.revision as i32,
            (ticket.revision >> 32) as i32,
        ]
        .into_iter()
        .enumerate()
        {
            if set(list.ptr(), index, value) == 0 {
                return None;
            }
        }
        if let Some(bytes) = bytes {
            if bytes.len() > MAX_BYTES {
                return None;
            }
            let (_buf, json) = text(std::str::from_utf8(bytes).ok()?);
            if list.set_string?(list.ptr(), 4, &json) == 0 {
                return None;
            }
        }
        let send = (*frame).send_process_message?;
        send(frame, u32::from(bytes.is_some()), message.transfer());
        Some(())
    }
}
