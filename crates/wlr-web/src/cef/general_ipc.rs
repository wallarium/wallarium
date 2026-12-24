//! Fixed integer-only General FPS protocol; no user payload/revision/ACK reuse.
use super::{generated::*, helper::text, refs::Ref};
use crate::{
    WebError,
    cef_general::{Outcome, Ticket},
};
const NAME: &str = "wlr.general-fps.v1";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Message {
    Request(Ticket),
    Reply(Ticket, Outcome),
    Released { context: i32, process: i32 },
}
fn fields(message: Message) -> [i32; 8] {
    let (kind, ticket) = match message {
        Message::Request(ticket) => (0, ticket),
        Message::Reply(ticket, outcome) => (
            match outcome {
                Outcome::Applied => 1,
                Outcome::NoListener => 2,
                Outcome::Threw => 3,
                Outcome::Failed => 4,
            },
            ticket,
        ),
        Message::Released { context, process } => return [5, context, process, 0, 0, 0, 0, 0],
    };
    [
        kind,
        ticket.context,
        ticket.process,
        ticket.document as i32,
        (ticket.document >> 32) as i32,
        ticket.fps as i32,
        ticket.attempt as i32,
        (ticket.attempt >> 32) as i32,
    ]
}
fn parse(values: [i32; 8]) -> Result<Message, WebError> {
    let [kind, context, process, lo, hi, fps, serial_lo, serial_hi] = values;
    if context <= 0 || process <= 0 {
        return Err(WebError::Limit("invalid general context"));
    }
    if kind == 5 {
        if values[3..].iter().any(|v| *v != 0) {
            return Err(WebError::Limit("invalid general release"));
        }
        return Ok(Message::Released { context, process });
    }
    let ticket = Ticket {
        context,
        process,
        document: u64::from(lo as u32) | (u64::from(hi as u32) << 32),
        fps: fps as u32,
        attempt: u64::from(serial_lo as u32) | (u64::from(serial_hi as u32) << 32),
    };
    if ticket.document == 0
        || ticket.attempt == 0
        || crate::cef_session::validate_frame_rate(ticket.fps).is_err()
    {
        return Err(WebError::Limit("invalid general ticket"));
    }
    match kind {
        0 => Ok(Message::Request(ticket)),
        1 => Ok(Message::Reply(ticket, Outcome::Applied)),
        2 => Ok(Message::Reply(ticket, Outcome::NoListener)),
        3 => Ok(Message::Reply(ticket, Outcome::Threw)),
        4 => Ok(Message::Reply(ticket, Outcome::Failed)),
        _ => Err(WebError::Limit("invalid general outcome")),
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
            .ok_or(WebError::Limit("general name API"))?(message);
        if name.is_null() {
            return Err(WebError::Limit("missing general message name"));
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
            .ok_or(WebError::Limit("general arguments API"))?(
            message
        ))
        .ok_or(WebError::Limit("missing general arguments"))?;
        let size = list.get_size.ok_or(WebError::Limit("general size API"))?;
        let kind = list.get_type.ok_or(WebError::Limit("general type API"))?;
        if size(list.ptr()) != 8
            || (0..8).any(|i| kind(list.ptr(), i) != cef_value_type_t_VTYPE_INT)
        {
            return Err(WebError::Limit("invalid general message types"));
        }
        let get = list.get_int.ok_or(WebError::Limit("general int API"))?;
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
            .ok_or(WebError::Limit("general message allocation"))?;
        let list = Ref::owned(native
            .get_argument_list
            .ok_or(WebError::Limit("general arguments API"))?(
            native.ptr()
        ))
        .ok_or(WebError::Limit("general list allocation"))?;
        if list.set_size.ok_or(WebError::Limit("general size API"))?(list.ptr(), 8) == 0 {
            return Err(WebError::Limit("general list size"));
        }
        let set = list.set_int.ok_or(WebError::Limit("general int API"))?;
        for (i, value) in values.into_iter().enumerate() {
            if set(list.ptr(), i, value) == 0 {
                return Err(WebError::Limit("general list value"));
            }
        }
        (*frame)
            .send_process_message
            .ok_or(WebError::Limit("general send API"))?(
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
    fn fixed_envelope_exact_fps_kinds_release_and_full_width_ticket() {
        for fps in [1, 15, 60, 180, 240] {
            let ticket = Ticket {
                context: 1,
                process: 2,
                document: u64::MAX,
                fps,
                attempt: u64::MAX,
            };
            for message in [
                Message::Request(ticket),
                Message::Reply(ticket, Outcome::Applied),
                Message::Reply(ticket, Outcome::NoListener),
                Message::Reply(ticket, Outcome::Threw),
                Message::Reply(ticket, Outcome::Failed),
                Message::Released {
                    context: 1,
                    process: 2,
                },
            ] {
                assert_eq!(parse(fields(message)).unwrap(), message);
            }
            for (index, value) in [(0, 5), (1, 0), (2, -1), (5, 0), (5, 241), (5, -1)] {
                let mut invalid = fields(Message::Request(ticket));
                invalid[index] = value;
                assert!(parse(invalid).is_err());
            }
        }
        let mut release = fields(Message::Released {
            context: 1,
            process: 2,
        });
        release[7] = 1;
        assert!(parse(release).is_err());
    }
}
