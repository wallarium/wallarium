//! One complete media snapshot per document ticket, with a bounded receipt.
use super::{generated::*, helper::text, refs::Ref, renderer::named_message_list};
use crate::{
    cef_media::{MAX_BYTES, Snapshot},
    cef_media_state::Ticket,
    cef_personal::WordsStopped,
};

const NAME: &str = "wlr.media.v1";

pub(super) enum Message {
    State(Ticket, Snapshot, Option<WordsStopped>),
    Received(Ticket),
    /// A listener of the page waits for a personal part.
    Listens(Ticket),
}

/// What to send, as [`Message`] without its ticket.
pub(super) enum Outgoing<'a> {
    State {
        bytes: &'a [u8],
        words_stopped: bool,
    },
    Received,
    Listens,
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
        let expected_size = if from_browser { 6 } else { 5 };
        let kind = list.get_type?;
        if size != expected_size
            || (0..5).any(|index| kind(list.ptr(), index) != cef_value_type_t_VTYPE_INT)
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
        let flag = match int(list.ptr(), 4) {
            0 => false,
            1 => true,
            _ => return None,
        };
        if !from_browser {
            return Some(if flag {
                Message::Listens(ticket)
            } else {
                Message::Received(ticket)
            });
        }
        if ticket.process != std::process::id() as i32
            || kind(list.ptr(), 5) != cef_value_type_t_VTYPE_STRING
        {
            return None;
        }
        let string = list.get_string?(list.ptr(), 5);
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
        Some(Message::State(ticket, snapshot, WordsStopped::told(flag)))
    }
}

/// # Safety
/// The API and frame are live on the CEF UI or renderer thread, respectively.
pub(super) unsafe fn send(
    api: &CefApi,
    frame: *mut cef_frame_t,
    ticket: Ticket,
    outgoing: Outgoing<'_>,
) -> Option<()> {
    let (flag, bytes) = match outgoing {
        Outgoing::State {
            bytes,
            words_stopped,
        } => (words_stopped, Some(bytes)),
        Outgoing::Received => (false, None),
        Outgoing::Listens => (true, None),
    };
    // SAFETY: caller retains the live API/frame on its native thread. Message
    // and list getters return owned refs, and only the message transfers to CEF.
    unsafe {
        let (_namebuf, name) = text(NAME);
        let message = Ref::owned((api.cef_process_message_create)(&name))?;
        let list = Ref::owned(message.get_argument_list?(message.ptr()))?;
        if list.set_size?(list.ptr(), if bytes.is_some() { 6 } else { 5 }) == 0 {
            return None;
        }
        let set = list.set_int?;
        for (index, value) in [
            ticket.context,
            ticket.process,
            ticket.revision as i32,
            (ticket.revision >> 32) as i32,
            i32::from(flag),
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
            if list.set_string?(list.ptr(), 5, &json) == 0 {
                return None;
            }
        }
        let send = (*frame).send_process_message?;
        send(frame, u32::from(bytes.is_some()), message.transfer());
        Some(())
    }
}
