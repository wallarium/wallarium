//! An X server played by a test: the server end of one client connection,
//! with as much of the core protocol and RandR as the output watch asks for.

use std::{
    io::{Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

use x11rb::{
    protocol::{
        randr::{
            Connection, GetCrtcInfoReply, GetOutputInfoReply, GetScreenResourcesCurrentReply,
            ModeInfo, QueryVersionReply, Rotation, ScreenChangeNotifyEvent, SetConfig,
        },
        xproto::{
            GetInputFocusReply, GetPropertyReply, QueryExtensionReply, Screen, Setup, SetupFailed,
        },
    },
    x11_utils::Serialize,
};

const RANDR: u8 = 140;
const RANDR_EVENT: u8 = 89;
const ROOT: u32 = 1;
const MODE: u32 = 50;
/// Ids of the outputs; the CRTC of an output is 100 higher.
const FIRST_OUTPUT: u32 = 200;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    Accept,
    /// As to a client without the right authorization.
    Refuse,
    /// Every place for a client is taken.
    NoRoom,
}

struct State {
    stream: UnixStream,
    outputs: Vec<String>,
    /// The client has its answer to the introduction.
    introduced: bool,
    /// Number of requests read, which every answer and event carries.
    sequence: u16,
}

/// Closes the connection when dropped.
pub(crate) struct XServer {
    state: Arc<Mutex<State>>,
    thread: Option<JoinHandle<()>>,
}

impl XServer {
    /// Answers the client at the other end of `stream`.
    pub(crate) fn serve(stream: UnixStream, answer: Answer, outputs: &[&str]) -> Self {
        let reader = stream.try_clone().expect("the reading end");
        let state = Arc::new(Mutex::new(State {
            stream,
            outputs: names(outputs),
            introduced: false,
            sequence: 0,
        }));
        let shared = Arc::clone(&state);
        let thread = std::thread::spawn(move || {
            // The client or the test ends the connection.
            let _ = converse(reader, answer, &shared);
        });
        let server = Self {
            state,
            thread: Some(thread),
        };
        while !server.state.lock().unwrap().introduced {
            assert!(
                !server.thread.as_ref().is_some_and(JoinHandle::is_finished),
                "the client does not introduce itself"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        server
    }

    /// Other outputs are connected now.
    pub(crate) fn replug(&self, outputs: &[&str]) {
        let mut state = self.state.lock().unwrap();
        state.outputs = names(outputs);
        let event = ScreenChangeNotifyEvent {
            response_type: RANDR_EVENT,
            rotation: Rotation::ROTATE0,
            sequence: state.sequence,
            root: ROOT,
            ..ScreenChangeNotifyEvent::default()
        };
        state.stream.write_all(&event.serialize()).expect("event");
    }

    /// `MappingNotify`, which every client gets unasked.
    pub(crate) fn stray_event(&self) {
        let mut event = [0; 32];
        event[0] = 34;
        let mut state = self.state.lock().unwrap();
        state.stream.write_all(&event).expect("event");
    }
}

impl Drop for XServer {
    fn drop(&mut self) {
        let state = self.state.lock().unwrap();
        let _ = state.stream.shutdown(Shutdown::Both);
        drop(state);
        if let Some(thread) = self.thread.take() {
            thread.join().expect("the X server");
        }
    }
}

fn names(outputs: &[&str]) -> Vec<String> {
    outputs.iter().map(|name| (*name).to_owned()).collect()
}

/// The bytes of a reply or setup with its length field, in words after the
/// first `fixed` bytes, set.
fn sized(mut bytes: Vec<u8>, fixed: usize) -> Vec<u8> {
    bytes.resize(bytes.len().next_multiple_of(4).max(fixed), 0);
    let words = (bytes.len() - fixed) / 4;
    if fixed == 32 {
        bytes[4..8].copy_from_slice(&u32::try_from(words).unwrap().to_ne_bytes());
    } else {
        bytes[6..8].copy_from_slice(&u16::try_from(words).unwrap().to_ne_bytes());
    }
    bytes
}

fn converse(mut reader: UnixStream, answer: Answer, state: &Mutex<State>) -> std::io::Result<()> {
    let mut hello = [0; 12];
    reader.read_exact(&mut hello)?;
    let length = |at: usize| usize::from(u16::from_ne_bytes([hello[at], hello[at + 1]]));
    let authorization = length(6).next_multiple_of(4) + length(8).next_multiple_of(4);
    reader.read_exact(&mut vec![0; authorization])?;
    let setup = if answer != Answer::Accept {
        let refusal = SetupFailed {
            protocol_major_version: 11,
            reason: if answer == Answer::NoRoom {
                b"Maximum number of clients reached".to_vec()
            } else {
                b"No protocol specified\n".to_vec()
            },
            ..SetupFailed::default()
        };
        refusal.serialize()
    } else {
        let setup = Setup {
            status: 1,
            protocol_major_version: 11,
            resource_id_mask: 0x001f_ffff,
            maximum_request_length: u16::MAX,
            roots: vec![Screen {
                root: ROOT,
                ..Screen::default()
            }],
            ..Setup::default()
        };
        setup.serialize()
    };
    {
        let mut state = state.lock().unwrap();
        state.stream.write_all(&sized(setup, 8))?;
        state.introduced = true;
    }
    if answer != Answer::Accept {
        return Ok(());
    }
    loop {
        let mut head = [0; 4];
        reader.read_exact(&mut head)?;
        let words = usize::from(u16::from_ne_bytes([head[2], head[3]]));
        let mut body = vec![0; words * 4 - 4];
        reader.read_exact(&mut body)?;
        let mut state = state.lock().unwrap();
        state.sequence = state.sequence.wrapping_add(1);
        if let Some(reply) = reply(&state, (head[0], head[1]), &body) {
            state.stream.write_all(&sized(reply, 32))?;
        }
    }
}

fn reply(state: &State, request: (u8, u8), body: &[u8]) -> Option<Vec<u8>> {
    let sequence = state.sequence;
    let id = || u32::from_ne_bytes(body[..4].try_into().unwrap());
    let reply = match request {
        // QueryExtension: the length of the name, then the name.
        (98, _) => {
            let randr = body[4..].starts_with(b"RANDR");
            let reply = QueryExtensionReply {
                sequence,
                present: randr,
                major_opcode: if randr { RANDR } else { 0 },
                first_event: if randr { RANDR_EVENT } else { 0 },
                ..QueryExtensionReply::default()
            };
            reply.serialize().to_vec()
        }
        // GetInputFocus, the round trip behind a checked request.
        (43, _) => {
            let reply = GetInputFocusReply {
                sequence,
                ..GetInputFocusReply::default()
            };
            reply.serialize().to_vec()
        }
        // GetProperty: RESOURCE_MANAGER is not set.
        (20, _) => {
            let reply = GetPropertyReply {
                sequence,
                ..GetPropertyReply::default()
            };
            reply.serialize()
        }
        (RANDR, 0) => {
            let reply = QueryVersionReply {
                sequence,
                major_version: 1,
                minor_version: 5,
                ..QueryVersionReply::default()
            };
            reply.serialize().to_vec()
        }
        (RANDR, 25) => {
            let outputs = (FIRST_OUTPUT..).zip(&state.outputs).map(|(id, _)| id);
            let outputs: Vec<u32> = outputs.collect();
            let reply = GetScreenResourcesCurrentReply {
                sequence,
                crtcs: outputs.iter().map(|output| output + 100).collect(),
                outputs,
                modes: vec![ModeInfo {
                    id: MODE,
                    width: 1920,
                    height: 1080,
                    ..ModeInfo::default()
                }],
                ..GetScreenResourcesCurrentReply::default()
            };
            reply.serialize()
        }
        (RANDR, 9) => {
            let output = id();
            let index = usize::try_from(output - FIRST_OUTPUT).unwrap();
            let reply = GetOutputInfoReply {
                status: SetConfig::SUCCESS,
                sequence,
                crtc: output + 100,
                connection: Connection::CONNECTED,
                // Outputs changed since the client read their list.
                name: state.outputs.get(index)?.clone().into_bytes(),
                ..GetOutputInfoReply::default()
            };
            reply.serialize()
        }
        (RANDR, 20) => {
            let reply = GetCrtcInfoReply {
                status: SetConfig::SUCCESS,
                sequence,
                width: 1920,
                height: 1080,
                mode: MODE,
                rotation: Rotation::ROTATE0,
                ..GetCrtcInfoReply::default()
            };
            reply.serialize()
        }
        _ => return None,
    };
    Some(reply)
}
