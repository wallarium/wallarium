//! Typed bounded CEF messages, one inflight ticket owned by the UI state machine.
use super::{generated::*, helper::text, refs::Ref};
use crate::{
    WebError,
    cef_personal::WordsStopped,
    cef_properties::MAX_BYTES,
    cef_property_state::{Outcome, Ticket},
};
const NAME: &str = "wlr.properties.v1";
pub(super) struct Message {
    pub ticket: Ticket,
    pub content: Content,
}
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Content {
    /// To the renderer: the values, and whether the words of the page are stopped.
    Values {
        bytes: Vec<u8>,
        words: Option<WordsStopped>,
    },
    /// To the browser: what became of the values.
    Outcome(Outcome),
    /// To the browser: the page listens, and has to get a personal value.
    Listens,
}
/// What to send, as [`Content`] of borrowed values.
pub(super) enum Outgoing<'a> {
    Values {
        bytes: &'a [u8],
        words_stopped: bool,
    },
    Outcome(Outcome),
    Listens,
}
/// # Safety
/// Live API/message on its CEF callback thread; caller owns the incoming message.
pub(super) unsafe fn decode(
    free_string: unsafe extern "C" fn(cef_string_userfree_utf16_t),
    message: *mut cef_process_message_t,
) -> Result<Option<Message>, WebError> {
    // SAFETY: caller retains the callback message; returned names/lists are owned
    // +1 or userfree and are released once on the same native thread.
    unsafe {
        let name =
            (*message)
                .get_name
                .ok_or(WebError::Limit("missing property message name API"))?(message);
        if name.is_null() {
            return Err(WebError::Limit("missing property message name"));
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
            .ok_or(WebError::Limit("missing property argument API"))?(
            message
        ))
        .ok_or(WebError::Limit("missing property arguments"))?;
        let size = list
            .get_size
            .ok_or(WebError::Limit("missing property size API"))?;
        let kind = list
            .get_type
            .ok_or(WebError::Limit("missing property type API"))?;
        if size(list.ptr()) != 8
            || (0..7).any(|i| kind(list.ptr(), i) != cef_value_type_t_VTYPE_INT)
            || kind(list.ptr(), 7) != cef_value_type_t_VTYPE_STRING
        {
            return Err(WebError::Limit("invalid property message types"));
        }
        let int = list
            .get_int
            .ok_or(WebError::Limit("missing property int API"))?;
        let wide = |i| {
            u64::from(int(list.ptr(), i) as u32) | (u64::from(int(list.ptr(), i + 1) as u32) << 32)
        };
        let ticket = Ticket {
            context: int(list.ptr(), 1),
            process: int(list.ptr(), 2),
            document: wide(3),
            revision: wide(5),
        };
        if ticket.context <= 0
            || ticket.process <= 0
            || ticket.document == 0
            || ticket.revision == 0
        {
            return Err(WebError::Limit("invalid property message ticket"));
        }
        let values = |words_stopped| (None, WordsStopped::told(words_stopped));
        let answer = |content| (Some(content), None);
        let (answer, words) = match int(list.ptr(), 0) {
            0 => values(false),
            1 => answer(Content::Outcome(Outcome::Applied)),
            2 => answer(Content::Outcome(Outcome::NoListener)),
            3 => answer(Content::Outcome(Outcome::Threw)),
            4 => answer(Content::Outcome(Outcome::Failed)),
            5 => answer(Content::Listens),
            6 => values(true),
            _ => return Err(WebError::Limit("invalid property message outcome")),
        };
        let string =
            list.get_string
                .ok_or(WebError::Limit("missing property string API"))?(list.ptr(), 7);
        if string.is_null() {
            // Pinned CefString::DetachToUserFree returns NULL for an empty
            // string. Its VTYPE_STRING was checked above; only ACK has an empty
            // payload contract. A request must still supply its JSON data.
            return match answer {
                Some(content) => Ok(Some(Message { ticket, content })),
                None => Err(WebError::Limit("missing property payload")),
            };
        }
        // CEF owns this bounded UTF16 allocation. UTF8 conversion transiently
        // needs at most3MiB, then its exact1MiB event bound is checked again.
        let decoded = if (*string).length > MAX_BYTES
            || ((*string).length != 0 && (*string).str_.is_null())
        {
            Err(WebError::Limit("property UTF16 byte budget"))
        } else if (*string).length == 0 {
            Ok(String::new())
        } else {
            String::from_utf16(std::slice::from_raw_parts((*string).str_, (*string).length))
                .map_err(|_| WebError::Limit("invalid property UTF16"))
        };
        free_string(string);
        let bytes = decoded?.into_bytes();
        if bytes.len() > MAX_BYTES || (answer.is_some() && !bytes.is_empty()) {
            return Err(WebError::Limit("property payload budget/envelope"));
        }
        let content = answer.unwrap_or(Content::Values { bytes, words });
        Ok(Some(Message { ticket, content }))
    }
}

/// # Safety
/// API and frame are live on the appropriate CEF thread, frame is borrowed.
pub(super) unsafe fn send(
    api: &CefApi,
    frame: *mut cef_frame_t,
    ticket: Ticket,
    outgoing: Outgoing<'_>,
) -> Result<(), WebError> {
    let (kind, bytes) = match outgoing {
        Outgoing::Values {
            bytes,
            words_stopped,
        } => (if words_stopped { 6 } else { 0 }, bytes),
        Outgoing::Outcome(Outcome::Applied) => (1, &[][..]),
        Outgoing::Outcome(Outcome::NoListener) => (2, &[][..]),
        Outgoing::Outcome(Outcome::Threw) => (3, &[][..]),
        Outgoing::Outcome(Outcome::Failed) => (4, &[][..]),
        Outgoing::Listens => (5, &[][..]),
    };
    if bytes.len() > MAX_BYTES {
        return Err(WebError::Limit("property payload byte budget"));
    }
    let json = std::str::from_utf8(bytes).map_err(|_| WebError::Limit("property payload UTF8"))?;
    // SAFETY: thread/lifetime supplied by caller. All returned refcounted objects
    // are owned; only the explicit retained message argument transfers to CEF.
    unsafe {
        let (_namebuf, name) = text(NAME);
        let message = Ref::owned((api.cef_process_message_create)(&name))
            .ok_or(WebError::Limit("property message creation failed"))?;
        let list = Ref::owned(message
            .get_argument_list
            .ok_or(WebError::Limit("property argument API"))?(
            message.ptr()
        ))
        .ok_or(WebError::Limit("property message list failed"))?;
        if list
            .set_size
            .ok_or(WebError::Limit("property list size API"))?(list.ptr(), 8)
            == 0
        {
            return Err(WebError::Limit("property list resize failed"));
        }
        let set = list
            .set_int
            .ok_or(WebError::Limit("property list int API"))?;
        for (index, value) in [
            kind,
            ticket.context,
            ticket.process,
            ticket.document as i32,
            (ticket.document >> 32) as i32,
            ticket.revision as i32,
            (ticket.revision >> 32) as i32,
        ]
        .into_iter()
        .enumerate()
        {
            if set(list.ptr(), index, value) == 0 {
                return Err(WebError::Limit("property list int failed"));
            }
        }
        let (_payloadbuf, payload) = text(json);
        if list
            .set_string
            .ok_or(WebError::Limit("property list string API"))?(list.ptr(), 7, &payload)
            == 0
        {
            return Err(WebError::Limit("property list string failed"));
        }
        let send = (*frame)
            .send_process_message
            .ok_or(WebError::Limit("property message send API"))?;
        send(
            frame,
            u32::from(matches!(outgoing, Outgoing::Values { .. })),
            message.transfer(),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static STRINGS_CREATED: Cell<usize> = const { Cell::new(0) };
        static STRINGS_FREED: Cell<usize> = const { Cell::new(0) };
    }

    #[repr(C)]
    struct ForeignList {
        table: cef_list_value_t,
        references: Cell<usize>,
        size: usize,
        values: [i32; 7],
        payload_type: cef_value_type_t,
        payload: Option<&'static str>,
    }
    #[repr(C)]
    struct ForeignMessage {
        table: cef_process_message_t,
        list: *mut ForeignList,
    }

    fn userfree(value: &str) -> cef_string_userfree_utf16_t {
        if value.is_empty() {
            return std::ptr::null_mut();
        }
        let wide: Box<[u16]> = value.encode_utf16().collect();
        let length = wide.len();
        STRINGS_CREATED.set(STRINGS_CREATED.get() + 1);
        Box::into_raw(Box::new(cef_string_utf16_t {
            str_: Box::into_raw(wide).cast::<u16>(),
            length,
            dtor: None,
        }))
    }
    unsafe extern "C" fn free_userfree(value: cef_string_userfree_utf16_t) {
        // SAFETY: only userfree() above produces these allocations. The header
        // retains the exact boxed UTF16 slice length; no CEF library is called.
        unsafe {
            let value = Box::from_raw(value);
            drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                value.str_,
                value.length,
            )));
        }
        STRINGS_FREED.set(STRINGS_FREED.get() + 1);
    }
    unsafe extern "C" fn release(base: *mut cef_base_ref_counted_t) -> i32 {
        // SAFETY: this function is installed only in the offset-zero generated
        // table of a stable repr(C) ForeignList allocation owned by the test.
        let list = unsafe { &*base.cast::<ForeignList>() };
        let remaining = list.references.get() - 1;
        list.references.set(remaining);
        i32::from(remaining == 0)
    }
    unsafe extern "C" fn name(_: *mut cef_process_message_t) -> cef_string_userfree_utf16_t {
        userfree(NAME)
    }
    unsafe extern "C" fn arguments(message: *mut cef_process_message_t) -> *mut cef_list_value_t {
        // SAFETY: the whole ForeignMessage allocation supplied to decode remains
        // alive; its borrowed ForeignList root lives until decoding returns.
        let list = unsafe { &*(*message.cast::<ForeignMessage>()).list };
        list.references.set(list.references.get() + 1);
        // SAFETY: the same live ForeignMessage root retains this list pointer;
        // transfer one logical native +1 to decode's Ref guard, not the Box root.
        unsafe { (*message.cast::<ForeignMessage>()).list.cast() }
    }
    unsafe extern "C" fn size(list: *mut cef_list_value_t) -> usize {
        // SAFETY: installed solely on the stable ForeignList table.
        unsafe { (*list.cast::<ForeignList>()).size }
    }
    unsafe extern "C" fn kind(list: *mut cef_list_value_t, index: usize) -> cef_value_type_t {
        if index == 7 {
            // SAFETY: decode reads only this stable ForeignList's eight slots;
            // index7 is the registered payload type field.
            unsafe { (*list.cast::<ForeignList>()).payload_type }
        } else {
            cef_value_type_t_VTYPE_INT
        }
    }
    unsafe extern "C" fn integer(list: *mut cef_list_value_t, index: usize) -> i32 {
        // SAFETY: the production decoder requests only the seven integer slots.
        unsafe { (*list.cast::<ForeignList>()).values[index] }
    }
    unsafe extern "C" fn string(
        list: *mut cef_list_value_t,
        _: usize,
    ) -> cef_string_userfree_utf16_t {
        // SAFETY: same stable ForeignList; NULL models the actual pinned CEF
        // empty-string conversion, not a NULL incoming refcounted object.
        unsafe { (*list.cast::<ForeignList>()).payload }.map_or(std::ptr::null_mut(), userfree)
    }

    #[test]
    fn native_decode_accepts_typed_null_empty_ack_only_and_releases_argument_owner() {
        // SAFETY: these generated tables contain only integer/POD fields and
        // nullable C function pointers. Only installed callbacks are invoked.
        let mut list_table: cef_list_value_t = unsafe { std::mem::zeroed() };
        list_table.base.size = std::mem::size_of::<cef_list_value_t>();
        list_table.base.release = Some(release);
        list_table.get_size = Some(size);
        list_table.get_type = Some(kind);
        list_table.get_int = Some(integer);
        list_table.get_string = Some(string);
        let mut list = Box::new(ForeignList {
            table: list_table,
            references: Cell::new(1),
            size: 8,
            values: [1, 7, 23, -1, -1, -1, -1],
            payload_type: cef_value_type_t_VTYPE_STRING,
            payload: Some(""),
        });
        // SAFETY: same generated POD initialization as the list above.
        let mut message_table: cef_process_message_t = unsafe { std::mem::zeroed() };
        message_table.get_name = Some(name);
        message_table.get_argument_list = Some(arguments);
        let list_pointer = std::ptr::from_mut(&mut *list);
        let mut message = Box::new(ForeignMessage {
            table: message_table,
            list: list_pointer,
        });
        // Pointer derives from the whole allocation, so native callbacks may
        // access the registered repr(C) tail without field-only provenance.
        let pointer = std::ptr::from_mut(&mut *message).cast::<cef_process_message_t>();
        let decode_native = || {
            // SAFETY: both boxed roots stay alive throughout each actual decode;
            // names/payloads transfer userfree allocations; list getter adds+1.
            let decoded = unsafe { decode(free_userfree, pointer) };
            // SAFETY: root Box still owns the whole foreign allocation, and
            // decode has returned, so no C callback or Ref still borrows it.
            let references = unsafe { (*list_pointer).references.get() };
            assert_eq!(references, 1, "argument Ref released on every path");
            assert_eq!(
                STRINGS_CREATED.get(),
                STRINGS_FREED.get(),
                "every userfree allocation released exactly once"
            );
            decoded
        };
        for (kind, content) in [
            (1, Content::Outcome(Outcome::Applied)),
            (2, Content::Outcome(Outcome::NoListener)),
            (3, Content::Outcome(Outcome::Threw)),
            (4, Content::Outcome(Outcome::Failed)),
            (5, Content::Listens),
        ] {
            list.values[0] = kind;
            let ack = decode_native().unwrap().unwrap();
            assert_eq!(ack.content, content);
            assert_eq!(ack.ticket.document, u64::MAX);
            assert_eq!(ack.ticket.revision, u64::MAX);
        }
        for (kind, stopped) in [(0, false), (6, true)] {
            list.values[0] = kind;
            list.payload = None;
            assert!(decode_native().is_err(), "NULL request is not JSON data");
            list.payload = Some(r#"{"x":{"value":1}}"#);
            let request = decode_native().unwrap().unwrap();
            assert_eq!(
                request.content,
                Content::Values {
                    bytes: br#"{"x":{"value":1}}"#.to_vec(),
                    words: WordsStopped::told(stopped),
                }
            );
        }
        list.values[0] = 1;
        assert!(
            decode_native().is_err(),
            "nonempty ACK payload is malformed"
        );
        list.payload = None;
        list.payload_type = cef_value_type_t_VTYPE_NULL;
        assert!(
            decode_native().is_err(),
            "NULL field kind cannot impersonate an empty string"
        );
        list.payload_type = cef_value_type_t_VTYPE_STRING;
        list.size = 7;
        assert!(
            decode_native().is_err(),
            "missing field cannot impersonate typed empty ACK"
        );
        list.size = 8;
        list.values[0] = 7;
        assert!(
            decode_native().is_err(),
            "unknown outcome cannot authorize empty ACK"
        );
        list.values[0] = 1;
        list.values[1] = 0;
        assert!(decode_native().is_err(), "invalid context remains rejected");
    }
}
