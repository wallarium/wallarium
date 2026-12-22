//! Minimal D-Bus wire client for Unix sockets.

use std::{
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    time::{Duration, Instant},
};

use rustix::event::{PollFd, PollFlags, Timespec};

/// Longest wait for an authentication line, a write poll or a method reply.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest SASL line (`OK <32 hex digits>`).
const MAX_LINE: usize = 512;

// Keep the original size limit for host test fixtures.
#[cfg(any(test, feature = "test-support"))]
const TEST_MAX_MESSAGE: usize = 64 * 1024;

/// Extracts the first nonempty Unix socket path from a D-Bus address.
pub fn bus_path(address: &str) -> Option<PathBuf> {
    address.split(';').find_map(|entry| {
        let options = entry.strip_prefix("unix:")?;
        options
            .split(',')
            .find_map(|option| option.strip_prefix("path="))
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    })
}

/// The session bus socket of the environment `var` reads: the `unix:path=`
/// entry of `DBUS_SESSION_BUS_ADDRESS`, else `$XDG_RUNTIME_DIR/bus`; `None`
/// unless absolute.
pub fn session_bus(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let set = |name: &str| var(name).filter(|value| !value.is_empty());
    set("DBUS_SESSION_BUS_ADDRESS")
        .and_then(|address| bus_path(address.to_str()?))
        .or_else(|| Some(PathBuf::from(set("XDG_RUNTIME_DIR")?).join("bus")))
        .filter(|bus| bus.is_absolute())
}

/// Message kind for a method call.
pub const METHOD_CALL: u8 = 1;
/// Message kind for a successful method reply.
pub const METHOD_RETURN: u8 = 2;
/// Message kind for an error reply.
pub const ERROR: u8 = 3;
/// Message kind for a signal.
pub const SIGNAL: u8 = 4;

/// Header field codes.
const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR_NAME: u8 = 4;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SENDER: u8 = 7;
const FIELD_SIGNATURE: u8 = 8;
/// Header flag: the sender wants no reply.
const NO_REPLY_EXPECTED: u8 = 1;

/// Little-endian marshalling of the few shapes this client sends.
#[derive(Debug, Default)]
pub struct Writer {
    /// Bytes written so far, including alignment padding.
    pub bytes: Vec<u8>,
}

impl Writer {
    fn pad(&mut self, align: usize) {
        while !self.bytes.len().is_multiple_of(align) {
            self.bytes.push(0);
        }
    }
    fn byte(&mut self, value: u8) {
        self.bytes.push(value);
    }
    /// Writes a 4-byte-aligned unsigned integer in little-endian order.
    pub fn u32(&mut self, value: u32) {
        self.pad(4);
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }
    fn length(value: usize) -> u32 {
        u32::try_from(value).expect("messages built here are far below 4 GiB")
    }
    /// Writes an 8-byte-aligned unsigned integer in little-endian order.
    pub fn u64(&mut self, value: u64) {
        self.pad(8);
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }
    /// Writes a D-Bus string with its 32-bit byte length and NUL terminator.
    ///
    /// # Panics
    ///
    /// Panics if the byte length does not fit in a `u32`.
    pub fn string(&mut self, value: &str) {
        self.u32(Self::length(value.len()));
        self.bytes.extend_from_slice(value.as_bytes());
        self.bytes.push(0);
    }
    /// Writes a type signature with its 8-bit byte length and NUL terminator.
    ///
    /// # Panics
    ///
    /// Panics if the byte length exceeds 255.
    pub fn signature(&mut self, value: &str) {
        self.byte(u8::try_from(value.len()).expect("signatures built here are short"));
        self.bytes.extend_from_slice(value.as_bytes());
        self.bytes.push(0);
    }
    fn field(&mut self, code: u8, kind: &str, write: impl FnOnce(&mut Self)) {
        self.pad(8);
        self.byte(code);
        self.signature(kind);
        write(self);
    }
}

/// What a message is addressed to (calls) or comes from (signals).
#[derive(Debug)]
pub struct Header<'a> {
    /// Wire message kind, such as [`METHOD_CALL`] or [`SIGNAL`].
    pub kind: u8,
    /// Serial assigned by the sending connection.
    pub serial: u32,
    /// Object path.
    pub path: &'a str,
    /// Interface name.
    pub interface: &'a str,
    /// Method or signal name.
    pub member: &'a str,
    /// Destination bus name, if supplied.
    pub destination: Option<&'a str>,
    /// Serial of the call this message answers, if any.
    pub reply_serial: Option<u32>,
}

/// Encodes a message from its header, body signature and marshalled body.
pub fn message(header: &Header, signature: &str, body: &[u8]) -> Vec<u8> {
    build(header, None, signature, body)
}

/// [`message`] with the sender field the bus daemon adds, as a fake bus in
/// tests delivers it.
#[cfg(any(test, feature = "test-support"))]
pub fn message_from(header: &Header, sender: &str, signature: &str, body: &[u8]) -> Vec<u8> {
    build(header, Some(sender), signature, body)
}

fn build(header: &Header, sender: Option<&str>, signature: &str, body: &[u8]) -> Vec<u8> {
    let mut out = Writer::default();
    out.bytes.extend_from_slice(&[b'l', header.kind, 0, 1]);
    out.u32(Writer::length(body.len()));
    out.u32(header.serial);
    out.u32(0); // Field array length, patched below.
    out.pad(8);
    let fields = out.bytes.len();
    out.field(FIELD_PATH, "o", |out| out.string(header.path));
    out.field(FIELD_INTERFACE, "s", |out| out.string(header.interface));
    out.field(FIELD_MEMBER, "s", |out| out.string(header.member));
    if let Some(destination) = header.destination {
        out.field(FIELD_DESTINATION, "s", |out| out.string(destination));
    }
    if let Some(reply) = header.reply_serial {
        out.field(FIELD_REPLY_SERIAL, "u", |out| out.u32(reply));
    }
    if let Some(sender) = sender {
        out.field(FIELD_SENDER, "s", |out| out.string(sender));
    }
    if !signature.is_empty() {
        out.field(FIELD_SIGNATURE, "g", |out| out.signature(signature));
    }
    let length = Writer::length(out.bytes.len() - fields).to_le_bytes();
    out.bytes[12..16].copy_from_slice(&length);
    out.pad(8);
    out.bytes.extend_from_slice(body);
    out.bytes
}

/// An empty `METHOD_RETURN` to the call `reply_serial` of `destination`.
fn method_return(serial: u32, reply_serial: u32, destination: &str) -> Vec<u8> {
    let mut out = Writer::default();
    out.bytes.extend_from_slice(&[b'l', METHOD_RETURN, 0, 1]);
    out.u32(0);
    out.u32(serial);
    out.u32(0); // Field array length, patched below.
    out.pad(8);
    let fields = out.bytes.len();
    out.field(FIELD_REPLY_SERIAL, "u", |out| out.u32(reply_serial));
    out.field(FIELD_DESTINATION, "s", |out| out.string(destination));
    let length = Writer::length(out.bytes.len() - fields).to_le_bytes();
    out.bytes[12..16].copy_from_slice(&length);
    out.pad(8);
    out.bytes
}

/// An error reply named `name` with the text `text`, as a bus in tests
/// delivers it from `sender`.
#[cfg(any(test, feature = "test-support"))]
pub fn error_from(serial: u32, reply_serial: u32, sender: &str, name: &str, text: &str) -> Vec<u8> {
    let (signature, body) = strings(&[text]);
    let mut out = Writer::default();
    out.bytes.extend_from_slice(&[b'l', ERROR, 0, 1]);
    out.u32(Writer::length(body.len()));
    out.u32(serial);
    out.u32(0); // Field array length, patched below.
    out.pad(8);
    let fields = out.bytes.len();
    out.field(FIELD_ERROR_NAME, "s", |out| out.string(name));
    out.field(FIELD_REPLY_SERIAL, "u", |out| out.u32(reply_serial));
    out.field(FIELD_SENDER, "s", |out| out.string(sender));
    out.field(FIELD_SIGNATURE, "g", |out| out.signature(&signature));
    let length = Writer::length(out.bytes.len() - fields).to_le_bytes();
    out.bytes[12..16].copy_from_slice(&length);
    out.pad(8);
    out.bytes.extend_from_slice(&body);
    out.bytes
}

/// Encodes individual string arguments and their `s…` body signature.
pub fn strings(values: &[&str]) -> (String, Vec<u8>) {
    let mut body = Writer::default();
    for value in values {
        body.string(value);
    }
    ("s".repeat(values.len()), body.bytes)
}

/// A received message, reduced to what the client looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Wire message kind.
    pub kind: u8,
    /// Serial assigned by the sending connection.
    pub serial: u32,
    /// Serial of the call answered by this message.
    pub reply_serial: Option<u32>,
    /// Object path, if present in the header.
    pub path: Option<String>,
    /// Interface name, if present in the header.
    pub interface: Option<String>,
    /// Method or signal name, if present in the header.
    pub member: Option<String>,
    /// Error name of an error reply.
    pub error_name: Option<String>,
    /// Unique bus name of the sender, set by the bus daemon (not forgeable
    /// by the peer).
    pub sender: Option<String>,
    signature: String,
    big_endian: bool,
    body: Vec<u8>,
}

fn invalid(reason: &str) -> std::io::Error {
    std::io::Error::new(ErrorKind::InvalidData, format!("D-Bus: {reason}"))
}

/// Bounds-checked reader; offsets are relative to an 8-aligned start, so
/// alignment within the header and the body is the protocol's.
struct Reader<'a> {
    data: &'a [u8],
    position: usize,
    big_endian: bool,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8], big_endian: bool) -> Self {
        Self {
            data,
            position: 0,
            big_endian,
        }
    }
    fn take(&mut self, count: usize) -> std::io::Result<&'a [u8]> {
        let end = self
            .position
            .checked_add(count)
            .filter(|end| *end <= self.data.len())
            .ok_or_else(|| invalid("truncated message"))?;
        let bytes = &self.data[self.position..end];
        self.position = end;
        Ok(bytes)
    }
    fn align(&mut self, align: usize) -> std::io::Result<()> {
        let padding = self.position.next_multiple_of(align) - self.position;
        self.take(padding).map(|_| ())
    }
    fn byte(&mut self) -> std::io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> std::io::Result<u32> {
        self.align(4)?;
        let bytes: [u8; 4] = self.take(4)?.try_into().expect("took four bytes");
        Ok(if self.big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }
    fn text(&mut self, length: usize) -> std::io::Result<&'a str> {
        let bytes = self.take(length)?;
        if self.byte()? != 0 {
            return Err(invalid("unterminated string"));
        }
        std::str::from_utf8(bytes).map_err(|_| invalid("string is not UTF-8"))
    }
    fn string(&mut self) -> std::io::Result<&'a str> {
        let length = self.u32()? as usize;
        self.text(length)
    }
    fn signature(&mut self) -> std::io::Result<&'a str> {
        let length = usize::from(self.byte()?);
        self.text(length)
    }
}

/// Returns the message size from its 16-byte fixed header, capped at 64 KiB.
///
/// # Panics
///
/// Panics if `fixed` is too short to read the header.
#[cfg(any(test, feature = "test-support"))]
pub fn frame_len(fixed: &[u8]) -> std::io::Result<usize> {
    frame_len_within(fixed, TEST_MAX_MESSAGE)
}

/// Total size of the message starting with these 16 bytes, at most `max`.
fn frame_len_within(fixed: &[u8], max: usize) -> std::io::Result<usize> {
    let big_endian = match fixed[0] {
        b'l' => false,
        b'B' => true,
        _ => return Err(invalid("unknown byte order")),
    };
    if fixed[3] != 1 {
        return Err(invalid("unknown protocol version"));
    }
    let mut reader = Reader::new(&fixed[4..16], big_endian);
    let body = reader.u32()? as usize;
    let _serial = reader.u32()?;
    let fields = reader.u32()? as usize;
    let length = 16usize
        .checked_add(fields)
        .map(|header| header.next_multiple_of(8))
        .and_then(|header| header.checked_add(body))
        .filter(|length| *length <= max)
        .ok_or_else(|| invalid("message too large"))?;
    Ok(length)
}

/// Parses one complete fixture message of at most 64 KiB.
#[cfg(any(test, feature = "test-support"))]
pub fn parse(frame: &[u8]) -> std::io::Result<Message> {
    parse_within(frame, TEST_MAX_MESSAGE)
}

/// Parses one complete message of at most `max` bytes.
fn parse_within(frame: &[u8], max: usize) -> std::io::Result<Message> {
    let length = frame_len_within(frame.get(..16).ok_or_else(|| invalid("short header"))?, max)?;
    if frame.len() != length {
        return Err(invalid("frame length mismatch"));
    }
    let big_endian = frame[0] == b'B';
    let mut reader = Reader::new(frame, big_endian);
    reader.take(4)?;
    let body_length = reader.u32()? as usize;
    let serial = reader.u32()?;
    let fields_length = reader.u32()? as usize;
    let fields_end = 16 + fields_length;
    let mut message = Message {
        kind: frame[1],
        serial,
        reply_serial: None,
        path: None,
        interface: None,
        member: None,
        error_name: None,
        sender: None,
        signature: String::new(),
        big_endian,
        body: Vec::new(),
    };
    while reader.position < fields_end {
        reader.align(8)?;
        let code = reader.byte()?;
        let kind = reader.signature()?;
        match (code, kind) {
            (FIELD_PATH, "o") => message.path = Some(reader.string()?.to_owned()),
            (FIELD_INTERFACE, "s") => message.interface = Some(reader.string()?.to_owned()),
            (FIELD_MEMBER, "s") => message.member = Some(reader.string()?.to_owned()),
            (FIELD_ERROR_NAME, "s") => message.error_name = Some(reader.string()?.to_owned()),
            (FIELD_SENDER, "s") => message.sender = Some(reader.string()?.to_owned()),
            (FIELD_REPLY_SERIAL, "u") => message.reply_serial = Some(reader.u32()?),
            (FIELD_SIGNATURE, "g") => message.signature = reader.signature()?.to_owned(),
            (_, "s" | "o") => {
                reader.string()?;
            }
            (_, "g") => {
                reader.signature()?;
            }
            (_, "u") => {
                reader.u32()?;
            }
            // A field of another type cannot be skipped without a full
            // marshaller; the rest of the header is not needed.
            _ => break,
        }
    }
    if reader.position > fields_end {
        return Err(invalid("header field overruns the field array"));
    }
    let body = fields_end.next_multiple_of(8);
    message.body = frame[body..body + body_length].to_vec();
    Ok(message)
}

impl Message {
    fn reader(&self) -> Reader<'_> {
        Reader::new(&self.body, self.big_endian)
    }
    /// Reads a body containing one object path (`o`).
    pub fn object_path(&self) -> std::io::Result<String> {
        if self.signature != "o" {
            return Err(invalid("expected an object path"));
        }
        Ok(self.reader().string()?.to_owned())
    }
    /// Every argument of a body made of strings only (`s…`), such as a
    /// `Hello` or `GetNameOwner` reply or a `NameOwnerChanged` signal.
    pub fn strings(&self) -> std::io::Result<Vec<&str>> {
        if !self.signature.bytes().all(|kind| kind == b's') {
            return Err(invalid("expected string arguments"));
        }
        let mut reader = self.reader();
        self.signature.bytes().map(|_| reader.string()).collect()
    }
    /// The single 32-bit signed integer of a reply (`i`).
    pub fn int32(&self) -> std::io::Result<i32> {
        if self.signature != "i" {
            return Err(invalid("expected an int32"));
        }
        Ok(self.reader().u32()?.cast_signed())
    }
    /// The single 32-bit unsigned integer of a reply or signal (`u`).
    pub fn uint32(&self) -> std::io::Result<u32> {
        if self.signature != "u" {
            return Err(invalid("expected a uint32"));
        }
        self.reader().u32()
    }
    /// The single 64-bit unsigned integer of a test's call (`t`).
    #[cfg(any(test, feature = "test-support"))]
    pub fn uint64(&self) -> std::io::Result<u64> {
        if self.signature != "t" || self.big_endian {
            return Err(invalid("expected a little-endian uint64"));
        }
        let bytes = self.reader().take(8)?.try_into().expect("took eight bytes");
        Ok(u64::from_le_bytes(bytes))
    }
    /// Reads a body containing one boolean (`b`).
    pub fn boolean(&self) -> std::io::Result<bool> {
        if self.signature != "b" {
            return Err(invalid("expected a boolean"));
        }
        match self.reader().u32()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(invalid("boolean out of range")),
        }
    }
    /// The boolean of a `Properties.Get` reply (`v` holding `b`).
    pub fn variant_bool(&self) -> std::io::Result<bool> {
        let mut reader = self.reader();
        if self.signature != "v" || reader.signature()? != "b" {
            return Err(invalid("expected a boolean variant"));
        }
        match reader.u32()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(invalid("boolean out of range")),
        }
    }
}

/// Outcomes of waiting for the next message on a connection.
#[derive(Debug)]
pub enum Next {
    /// The stop socket became ready.
    Stop,
    /// The deadline elapsed.
    Timeout,
    /// A complete message was received.
    Message(Message),
}

/// A non-blocking connection to a bus with a receive buffer.
#[derive(Debug)]
pub struct Connection<'a> {
    stream: UnixStream,
    stop: &'a UnixStream,
    buffer: Vec<u8>,
    serial: u32,
    /// Largest message accepted from the bus.
    max_message: usize,
}

impl<'a> Connection<'a> {
    /// Wraps a connected bus socket with a receive limit and a stop socket for reads.
    pub fn new(stream: UnixStream, stop: &'a UnixStream, max_message: usize) -> Self {
        Self {
            stream,
            stop,
            buffer: Vec::new(),
            serial: 0,
            max_message,
        }
    }
    /// SASL EXTERNAL as this process's uid, then `Hello`: this connection's
    /// unique bus name, or `None` on stop.
    pub fn authenticate(&mut self) -> std::io::Result<Option<String>> {
        self.stream.set_nonblocking(true)?;
        let uid = rustix::process::getuid().as_raw();
        self.send(format!("\0AUTH EXTERNAL {}\r\n", external_identity(uid)).as_bytes())?;
        match self.line(Instant::now() + REPLY_TIMEOUT)? {
            None => return Ok(None),
            Some(line) if line.starts_with("OK ") => {}
            Some(_) => return Err(invalid("authentication rejected")),
        }
        self.send(b"BEGIN\r\n")?;
        let bus = "org.freedesktop.DBus";
        let Some(hello) =
            self.call(bus, "/org/freedesktop/DBus", bus, "Hello", &[], &mut |_| {})?
        else {
            return Ok(None);
        };
        if hello.kind != METHOD_RETURN {
            return Err(invalid("Hello refused"));
        }
        let name = hello.strings()?;
        match name.as_slice() {
            [name] => Ok(Some((*name).to_owned())),
            _ => Err(invalid("Hello reply is not one name")),
        }
    }
    /// Sends a method call with string `arguments` that wants no reply.
    pub fn notify(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        arguments: &[&str],
    ) -> std::io::Result<()> {
        self.serial = self.serial.wrapping_add(1).max(1);
        let serial = self.serial;
        let (signature, body) = strings(arguments);
        let mut bytes = message(
            &Header {
                kind: METHOD_CALL,
                serial,
                path,
                interface,
                member,
                destination: Some(destination),
                reply_serial: None,
            },
            &signature,
            &body,
        );
        bytes[2] |= NO_REPLY_EXPECTED;
        self.send(&bytes)
    }
    /// Answers the method call `call` (from `sender`) with an empty return.
    pub fn reply(&mut self, call: u32, sender: &str) -> std::io::Result<()> {
        self.serial = self.serial.wrapping_add(1).max(1);
        let bytes = method_return(self.serial, call, sender);
        self.send(&bytes)
    }
    /// Waits until the socket is readable, the stop pipe fires or `deadline`
    /// passes: `None` on stop, else whether the socket is readable.
    fn readable(&self, deadline: Option<Instant>) -> std::io::Result<Option<bool>> {
        let mut fds = [
            PollFd::new(self.stop, PollFlags::IN),
            PollFd::new(&self.stream, PollFlags::IN),
        ];
        let timeout = deadline
            .map(|deadline| {
                Timespec::try_from(deadline.saturating_duration_since(Instant::now()))
                    .map_err(std::io::Error::other)
            })
            .transpose()?;
        match rustix::event::poll(&mut fds, timeout.as_ref()) {
            Err(rustix::io::Errno::INTR) => return Ok(Some(false)),
            other => other?,
        };
        if !fds[0].revents().is_empty() {
            return Ok(None);
        }
        Ok(Some(!fds[1].revents().is_empty()))
    }
    /// Reads what is available into the buffer; `None` on stop.
    fn fill(&mut self, deadline: Option<Instant>) -> std::io::Result<Option<bool>> {
        match self.readable(deadline)? {
            None => return Ok(None),
            Some(false) => {
                return Ok(Some(
                    deadline.is_none_or(|deadline| Instant::now() < deadline),
                ));
            }
            Some(true) => {}
        }
        let mut chunk = [0u8; 4096];
        match (&self.stream).read(&mut chunk) {
            Ok(0) => Err(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "D-Bus: bus closed the connection",
            )),
            Ok(read) => {
                self.buffer.extend_from_slice(&chunk[..read]);
                Ok(Some(true))
            }
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                Ok(Some(true))
            }
            Err(error) => Err(error),
        }
    }
    fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let mut written = 0;
        while written < bytes.len() {
            match (&self.stream).write(&bytes[written..]) {
                Ok(count) => written += count,
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    let mut fds = [PollFd::new(&self.stream, PollFlags::OUT)];
                    let timeout =
                        Timespec::try_from(REPLY_TIMEOUT).map_err(std::io::Error::other)?;
                    if rustix::event::poll(&mut fds, Some(&timeout))? == 0 {
                        return Err(std::io::Error::new(
                            ErrorKind::TimedOut,
                            "D-Bus: write timed out",
                        ));
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
    /// One SASL line without `\r\n`.
    fn line(&mut self, deadline: Instant) -> std::io::Result<Option<String>> {
        loop {
            if let Some(end) = self.buffer.windows(2).position(|pair| pair == b"\r\n") {
                let line = String::from_utf8_lossy(&self.buffer[..end]).into_owned();
                self.buffer.drain(..end + 2);
                return Ok(Some(line));
            }
            if self.buffer.len() > MAX_LINE {
                return Err(invalid("authentication line too long"));
            }
            match self.fill(Some(deadline))? {
                None => return Ok(None),
                Some(false) => {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "D-Bus: authentication timed out",
                    ));
                }
                Some(true) => {}
            }
        }
    }
    /// The next message, or `Stop`, or `Timeout` once `deadline` passes.
    pub fn next(&mut self, deadline: Option<Instant>) -> std::io::Result<Next> {
        loop {
            if self.buffer.len() >= 16 {
                let length = frame_len_within(&self.buffer[..16], self.max_message)?;
                if self.buffer.len() >= length {
                    let message = parse_within(&self.buffer[..length], self.max_message)?;
                    self.buffer.drain(..length);
                    return Ok(Next::Message(message));
                }
            }
            match self.fill(deadline)? {
                None => return Ok(Next::Stop),
                Some(false) => return Ok(Next::Timeout),
                Some(true) => {}
            }
        }
    }
    /// Sends a method call with string `arguments` and waits for its reply
    /// (`None` on stop); no reply in time is an error. Other messages that
    /// arrive in the meantime go to `other`.
    pub fn call(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        arguments: &[&str],
        other: &mut dyn FnMut(Message),
    ) -> std::io::Result<Option<Message>> {
        let (signature, body) = strings(arguments);
        self.call_with_body(
            (destination, path, interface, member),
            (&signature, &body),
            other,
        )
    }
    /// [`Connection::call`] of `(destination, path, interface, member)` with
    /// a marshalled body and its signature.
    pub fn call_with_body(
        &mut self,
        target: (&str, &str, &str, &str),
        arguments: (&str, &[u8]),
        other: &mut dyn FnMut(Message),
    ) -> std::io::Result<Option<Message>> {
        match self.request(target, arguments, other)? {
            Next::Stop => Ok(None),
            Next::Message(reply) => Ok(Some(reply)),
            Next::Timeout => Err(std::io::Error::new(
                ErrorKind::TimedOut,
                format!("D-Bus: no reply to {}", target.3),
            )),
        }
    }
    /// [`Connection::call_with_body`] for a peer that may hang: no answer in
    /// time is `Timeout`, the connection stays usable, and a late reply
    /// arrives like any message.
    pub fn request(
        &mut self,
        (destination, path, interface, member): (&str, &str, &str, &str),
        (signature, body): (&str, &[u8]),
        other: &mut dyn FnMut(Message),
    ) -> std::io::Result<Next> {
        self.serial = self.serial.wrapping_add(1).max(1);
        let serial = self.serial;
        self.send(&message(
            &Header {
                kind: METHOD_CALL,
                serial,
                path,
                interface,
                member,
                destination: Some(destination),
                reply_serial: None,
            },
            signature,
            body,
        ))?;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            match self.next(Some(deadline))? {
                Next::Message(message) if message.reply_serial != Some(serial) => other(message),
                answer => return Ok(answer),
            }
        }
    }
}

/// `uid` as SASL EXTERNAL wants it: the decimal string, hex-encoded.
fn external_identity(uid: u32) -> String {
    uid.to_string()
        .bytes()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
#[path = "dbus_tests.rs"]
mod tests;
