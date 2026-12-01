//! Fixed renderer-loop activity witness; not a DevTools submission ACK.
use super::{generated::*, helper::text, refs::Ref};
use crate::WebError;
const NAME: &str = "wlr.browser-activity.v1";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ticket {
    pub context: i32,
    pub process: i32,
    pub document: u64,
    pub serial: u64,
    pub paused: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Proof {
    Matched,
    Pending,
    Invalid,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Message {
    Request(Ticket),
    Reply(Ticket, Proof, u32),
}
fn fields(message: Message) -> [i32; 9] {
    let (kind, ticket, witness) = match message {
        Message::Request(t) => (0, t, 0),
        Message::Reply(t, Proof::Matched, w) => (1, t, w),
        Message::Reply(t, Proof::Pending, w) => (2, t, w),
        Message::Reply(t, Proof::Invalid, w) => (3, t, w),
    };
    [
        kind,
        ticket.context,
        ticket.process,
        ticket.document as i32,
        (ticket.document >> 32) as i32,
        ticket.serial as i32,
        (ticket.serial >> 32) as i32,
        i32::from(ticket.paused),
        witness as i32,
    ]
}
fn parse(values: [i32; 9]) -> Result<Message, WebError> {
    let [
        kind,
        context,
        process,
        lo,
        hi,
        serial_lo,
        serial_hi,
        paused,
        witness,
    ] = values;
    let ticket = Ticket {
        context,
        process,
        document: u64::from(lo as u32) | (u64::from(hi as u32) << 32),
        serial: u64::from(serial_lo as u32) | (u64::from(serial_hi as u32) << 32),
        paused: paused == 1,
    };
    if context <= 0
        || process <= 0
        || ticket.document == 0
        || ticket.serial == 0
        || !matches!(paused, 0 | 1)
        || !(0..=0x0fff_ffff).contains(&witness)
        || (kind == 0 && witness != 0)
    {
        return Err(WebError::Limit("invalid browser activity ticket"));
    }
    match kind {
        0 => Ok(Message::Request(ticket)),
        1 => Ok(Message::Reply(ticket, Proof::Matched, witness as u32)),
        2 => Ok(Message::Reply(ticket, Proof::Pending, witness as u32)),
        3 => Ok(Message::Reply(ticket, Proof::Invalid, witness as u32)),
        _ => Err(WebError::Limit("invalid browser activity message kind")),
    }
}
/// # Safety
/// Callback owns a live message on its CEF thread; free_string is its pinned API.
pub(super) unsafe fn decode(
    free_string: unsafe extern "C" fn(cef_string_userfree_utf16_t),
    message: *mut cef_process_message_t,
) -> Result<Option<Message>, WebError> {
    // SAFETY: callback retains message; names are userfree and lists own +1.
    unsafe {
        let name = (*message)
            .get_name
            .ok_or(WebError::Limit("activity name API"))?(message);
        if name.is_null() {
            return Err(WebError::Limit("missing activity message name"));
        }
        let matches = (*name).length == NAME.len()
            && !(*name).str_.is_null()
            && NAME
                .encode_utf16()
                .eq(std::slice::from_raw_parts((*name).str_, (*name).length)
                    .iter()
                    .copied());
        free_string(name);
        if !matches {
            return Ok(None);
        }
        let list = Ref::owned((*message)
            .get_argument_list
            .ok_or(WebError::Limit("activity arguments API"))?(
            message
        ))
        .ok_or(WebError::Limit("missing activity arguments"))?;
        let size = list.get_size.ok_or(WebError::Limit("activity size API"))?;
        let kind = list.get_type.ok_or(WebError::Limit("activity type API"))?;
        if size(list.ptr()) != 9
            || (0..9).any(|i| kind(list.ptr(), i) != cef_value_type_t_VTYPE_INT)
        {
            return Err(WebError::Limit("invalid activity message types"));
        }
        let get = list.get_int.ok_or(WebError::Limit("activity int API"))?;
        parse(std::array::from_fn(|i| get(list.ptr(), i))).map(Some)
    }
}
/// # Safety
/// API/frame are live on this CEF thread; frame is borrowed, message transfers +1.
pub(super) unsafe fn send(
    api: &CefApi,
    frame: *mut cef_frame_t,
    message: Message,
) -> Result<(), WebError> {
    let values = fields(message);
    parse(values)?;
    // SAFETY: native thread/lifetimes supplied by caller; getters own +1 and only
    // message.transfer() moves ownership into the receiving CEF process.
    unsafe {
        let (_buffer, name) = text(NAME);
        let native = Ref::owned((api.cef_process_message_create)(&name))
            .ok_or(WebError::Limit("activity message allocation"))?;
        let list = Ref::owned(native
            .get_argument_list
            .ok_or(WebError::Limit("activity arguments API"))?(
            native.ptr()
        ))
        .ok_or(WebError::Limit("activity list allocation"))?;
        if list.set_size.ok_or(WebError::Limit("activity size API"))?(list.ptr(), 9) == 0 {
            return Err(WebError::Limit("activity list size"));
        }
        let set = list.set_int.ok_or(WebError::Limit("activity int API"))?;
        for (i, value) in values.into_iter().enumerate() {
            if set(list.ptr(), i, value) == 0 {
                return Err(WebError::Limit("activity list value"));
            }
        }
        (*frame)
            .send_process_message
            .ok_or(WebError::Limit("activity send API"))?(
            frame,
            if matches!(message, Message::Request(_)) {
                1
            } else {
                0
            },
            native.transfer(),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_activity_ticket_types_do_not_turn_pending_or_invalid_into_applied() {
        let t = Ticket {
            context: 1,
            process: 42,
            document: u64::MAX,
            serial: u64::MAX,
            paused: true,
        };
        for m in [
            Message::Request(t),
            Message::Reply(t, Proof::Matched, 8),
            Message::Reply(t, Proof::Pending, 8),
            Message::Reply(t, Proof::Invalid, 8),
        ] {
            assert_eq!(parse(fields(m)).unwrap(), m);
        }
        let good = fields(Message::Request(t));
        for (slot, value) in [
            (0, 4),
            (1, 0),
            (2, -1),
            (7, 2),
            (8, -1),
            (8, 0x1000_0000),
            (8, 1),
        ] {
            let mut invalid = good;
            invalid[slot] = value;
            assert!(parse(invalid).is_err());
        }
        let mut invalid = good;
        invalid[3] = 0;
        invalid[4] = 0;
        assert!(parse(invalid).is_err());
    }
}
