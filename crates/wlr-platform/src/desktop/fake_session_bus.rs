//! A session bus for tests of the D-Bus adapters: one client and the owners
//! of the names it watches.
use std::{
    io::{Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    sync::{Arc, Mutex},
    thread,
};

use super::{Address, BUS, BUS_PATH, SNAPSHOT};
use crate::dbus::{
    Header, METHOD_CALL, METHOD_RETURN, Message, SIGNAL, Writer, error_from, frame_len,
    message_from, parse, strings,
};

/// Unique names on the fake bus: this client and the feed's owner.
pub(crate) const CLIENT: &str = ":1.7";
pub(crate) const OWNER: &str = ":1.2";

fn header<'a>(
    kind: u8,
    serial: u32,
    path: &'a str,
    interface: &'a str,
    member: &'a str,
) -> Header<'a> {
    Header {
        kind,
        serial,
        path,
        interface,
        member,
        destination: Some(CLIENT),
        reply_serial: None,
    }
}

fn reply(serial: u32, to: u32, sender: &str, signature: &str, body: &[u8]) -> Vec<u8> {
    let mut header = header(METHOD_RETURN, serial, "/", "x.Reply", "Reply");
    header.reply_serial = Some(to);
    message_from(&header, sender, signature, body)
}

/// An error reply to the call `to`.
fn refusal(serial: u32, to: u32, sender: &str) -> Vec<u8> {
    error_from(
        serial,
        to,
        sender,
        "org.freedesktop.DBus.Error.Failed",
        "refused",
    )
}

fn read_line(stream: &mut UnixStream) -> String {
    let mut line = Vec::new();
    let mut byte = [0u8];
    while !line.ends_with(b"\r\n") {
        stream.read_exact(&mut byte).unwrap();
        line.push(byte[0]);
    }
    String::from_utf8(line).unwrap()
}

fn read_frame(stream: &mut UnixStream, buffer: &mut Vec<u8>) -> Option<Message> {
    loop {
        if buffer.len() >= 16 {
            let length = frame_len(&buffer[..16]).unwrap();
            if buffer.len() >= length {
                let message = parse(&buffer[..length]).unwrap();
                buffer.drain(..length);
                return Some(message);
            }
        }
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
}

/// What the fake bus saw from the client.
#[derive(Default)]
pub(crate) struct Seen {
    pub(crate) calls: Vec<String>,
    /// Reply serials of the client's answers to `Snapshot`.
    pub(crate) answered: Vec<u32>,
}

/// What the feed's owner answers to one of its methods.
pub(crate) enum Answer {
    Return(&'static str, Vec<u8>),
    Refuse,
    /// An error reply with this name and text.
    Error(&'static str, &'static str),
}

/// The owner's methods; `None` for a call that wants no reply.
type Methods = Box<dyn FnMut(&Message) -> Option<Answer> + Send>;

/// A session bus with the owner of `address` on it (unless `owned` is
/// false): answers the client's calls and lets the test deliver signals and
/// snapshots.
pub(crate) struct FakeSessionBus {
    address: Address,
    writer: Arc<Mutex<Option<UnixStream>>>,
    seen: Arc<Mutex<Seen>>,
    serial: Mutex<u32>,
    peer: Option<thread::JoinHandle<()>>,
}

impl FakeSessionBus {
    pub(crate) fn start(path: &Path, address: Address, owned: bool, answer: Methods) -> Self {
        Self::with_names(
            path,
            address,
            &[(address.name, owned.then_some(OWNER))],
            answer,
        )
    }

    /// A bus where the client watches `names`, each with its owner now.
    pub(crate) fn with_names(
        path: &Path,
        address: Address,
        names: &[(&'static str, Option<&'static str>)],
        mut answer: Methods,
    ) -> Self {
        let names = names.to_vec();
        let listener = UnixListener::bind(path).unwrap();
        let writer = Arc::new(Mutex::new(None::<UnixStream>));
        let seen = Arc::new(Mutex::new(Seen::default()));
        let peer = {
            let (writer, seen) = (Arc::clone(&writer), Arc::clone(&seen));
            thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                assert!(read_line(&mut stream).starts_with("\0AUTH EXTERNAL "));
                stream
                    .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                    .unwrap();
                assert_eq!(read_line(&mut stream), "BEGIN\r\n");
                *writer.lock().unwrap() = Some(stream.try_clone().unwrap());
                let mut buffer = Vec::new();
                let mut serial = 1000;
                while let Some(call) = read_frame(&mut stream, &mut buffer) {
                    serial += 1;
                    if call.kind == METHOD_RETURN {
                        seen.lock()
                            .unwrap()
                            .answered
                            .push(call.reply_serial.unwrap());
                        continue;
                    }
                    let member = call.member.clone().unwrap_or_default();
                    seen.lock().unwrap().calls.push(member.clone());
                    let arguments: Vec<String> = call
                        .strings()
                        .unwrap_or_default()
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect();
                    let answer = match member.as_str() {
                        "Hello" => {
                            let (signature, body) = strings(&[CLIENT]);
                            Some(reply(serial, call.serial, BUS, &signature, &body))
                        }
                        "AddMatch" => {
                            assert!(
                                names.iter().any(|(name, _)| arguments[0].contains(name)),
                                "{arguments:?}"
                            );
                            Some(reply(serial, call.serial, BUS, "", &[]))
                        }
                        "GetNameOwner" => {
                            let (_, owner) = names
                                .iter()
                                .find(|(name, _)| arguments == [*name])
                                .expect("a watched name");
                            Some(match owner {
                                Some(owner) => {
                                    let (signature, body) = strings(&[owner]);
                                    reply(serial, call.serial, BUS, &signature, &body)
                                }
                                None => refusal(serial, call.serial, BUS),
                            })
                        }
                        "RequestName" => {
                            // DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER
                            let mut body = Writer::default();
                            body.u32(1);
                            Some(reply(serial, call.serial, BUS, "u", &body.bytes))
                        }
                        _ => answer(&call).map(|answer| match answer {
                            Answer::Return(signature, body) => {
                                reply(serial, call.serial, OWNER, signature, &body)
                            }
                            Answer::Refuse => refusal(serial, call.serial, OWNER),
                            Answer::Error(name, text) => {
                                error_from(serial, call.serial, BUS, name, text)
                            }
                        }),
                    };
                    if let Some(answer) = answer {
                        writer
                            .lock()
                            .unwrap()
                            .as_mut()
                            .unwrap()
                            .write_all(&answer)
                            .unwrap();
                    }
                }
            })
        };
        Self {
            address,
            writer,
            seen,
            serial: Mutex::new(1),
            peer: Some(peer),
        }
    }
    /// Whether the client has left the bus.
    pub(crate) fn closed(&self) -> bool {
        self.peer
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
    }
    fn write(&self, bytes: &[u8]) {
        self.writer
            .lock()
            .unwrap()
            .as_mut()
            .expect("client connected")
            .write_all(bytes)
            .unwrap();
    }
    fn next_serial(&self) -> u32 {
        let mut serial = self.serial.lock().unwrap();
        *serial += 1;
        *serial
    }
    /// The owner's `Snapshot(text)` call as `sender` sends it; its serial.
    pub(crate) fn snapshot(&self, sender: &str, text: &str) -> u32 {
        self.deliver(sender, SNAPSHOT, text)
    }
    /// The call `member(text)` on the feed's object as `sender` sends it.
    pub(crate) fn deliver(&self, sender: &str, member: &str, text: &str) -> u32 {
        let serial = self.next_serial();
        let (signature, body) = strings(&[text]);
        self.write(&message_from(
            &header(
                METHOD_CALL,
                serial,
                self.address.path,
                self.address.interface,
                member,
            ),
            sender,
            &signature,
            &body,
        ));
        serial
    }
    /// The answer of `sender` to the client's call `to`, after the fact.
    pub(crate) fn late_reply(&self, sender: &str, to: u32, text: &str) {
        let (signature, body) = strings(&[text]);
        self.write(&reply(self.next_serial(), to, sender, &signature, &body));
    }
    /// A signal without arguments the client reads.
    pub(crate) fn signal(&self, sender: &str, path: &str, interface: &str, member: &str) {
        let mut header = header(SIGNAL, self.next_serial(), path, interface, member);
        header.destination = None;
        self.write(&message_from(&header, sender, "", &[]));
    }
    pub(crate) fn owner_changed(&self, old: &str, new: &str) {
        self.name_changed(self.address.name, old, new);
    }
    pub(crate) fn name_changed(&self, name: &str, old: &str, new: &str) {
        let serial = self.next_serial();
        let (signature, body) = strings(&[name, old, new]);
        let mut header = header(SIGNAL, serial, BUS_PATH, BUS, "NameOwnerChanged");
        header.destination = None;
        self.write(&message_from(&header, BUS, &signature, &body));
    }
    /// Signal `member(id)` of the owner, sent as `sender`.
    pub(crate) fn signal_u32(
        &self,
        sender: &str,
        (path, interface, member): (&str, &str, &str),
        value: u32,
    ) {
        let mut body = Writer::default();
        body.u32(value);
        self.write(&message_from(
            &header(SIGNAL, self.next_serial(), path, interface, member),
            sender,
            "u",
            &body.bytes,
        ));
    }
    pub(crate) fn seen<T>(&self, read: impl FnOnce(&Seen) -> T) -> T {
        read(&self.seen.lock().unwrap())
    }
}

impl Drop for FakeSessionBus {
    fn drop(&mut self) {
        if let Some(peer) = self.peer.take() {
            let _ = peer.join();
        }
    }
}
