use super::*;
use std::{
    fs,
    io::{Read, Write},
    os::unix::net::UnixListener,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Instant,
};

use wlr_platform::dbus::{
    Header, METHOD_RETURN, Message, SIGNAL, Writer, frame_len, message, parse, strings,
};

static NEXT: AtomicU64 = AtomicU64::new(0);
const ERROR: u8 = 3;
const SESSION: &str = "/org/freedesktop/login1/session/_37";

fn socket_path() -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "wlr-session-lock-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&directory).unwrap();
    directory.join("system_bus_socket")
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

fn read_line(stream: &mut UnixStream) -> String {
    let mut line = Vec::new();
    let mut byte = [0u8];
    while !line.ends_with(b"\r\n") {
        stream.read_exact(&mut byte).unwrap();
        line.push(byte[0]);
    }
    String::from_utf8(line).unwrap()
}

fn reply(serial: u32, to: u32, signature: &str, body: &[u8]) -> Vec<u8> {
    message(
        &Header {
            kind: METHOD_RETURN,
            serial,
            path: "/",
            interface: "x.Reply",
            member: "Reply",
            destination: None,
            reply_serial: Some(to),
        },
        signature,
        body,
    )
}

fn error(serial: u32, to: u32) -> Vec<u8> {
    let mut bytes = reply(serial, to, "", &[]);
    bytes[1] = ERROR;
    bytes
}

fn boolean_variant(value: bool) -> Vec<u8> {
    let mut body = Writer::default();
    body.signature("b");
    body.u32(u32::from(value));
    body.bytes
}

fn properties_changed(serial: u32) -> Vec<u8> {
    // `sa{sv}as` with an empty dictionary and an invalidated `LockedHint`;
    // the client re-reads the property either way.
    let mut body = Writer::default();
    body.string(SESSION_INTERFACE);
    body.u32(0);
    while !body.bytes.len().is_multiple_of(8) {
        body.bytes.push(0);
    }
    let invalidated = body.bytes.len();
    body.u32(0);
    body.string("LockedHint");
    let length = u32::try_from(body.bytes.len() - invalidated - 4).unwrap();
    body.bytes[invalidated..invalidated + 4].copy_from_slice(&length.to_le_bytes());
    message(
        &Header {
            kind: SIGNAL,
            serial,
            path: SESSION,
            interface: PROPERTIES,
            member: "PropertiesChanged",
            destination: None,
            reply_serial: None,
        },
        "sa{sv}as",
        &body.bytes,
    )
}

/// A minimal system bus with logind on it: answers the client's calls and
/// emits `PropertiesChanged` on request.
pub(crate) struct FakeBus {
    pub(crate) path: PathBuf,
    locked: Arc<AtomicBool>,
    writer: Arc<Mutex<Option<UnixStream>>>,
    calls: Arc<Mutex<Vec<String>>>,
    serial: AtomicU64,
}

impl FakeBus {
    pub(crate) fn start(session_exists: bool) -> Self {
        let path = socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        let locked = Arc::new(AtomicBool::new(false));
        let writer = Arc::new(Mutex::new(None));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (state, shared, log) = (Arc::clone(&locked), Arc::clone(&writer), Arc::clone(&calls));
        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let auth = read_line(&mut stream);
            assert!(
                auth.starts_with("\0AUTH EXTERNAL "),
                "unexpected auth {auth:?}"
            );
            stream
                .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                .unwrap();
            assert_eq!(read_line(&mut stream), "BEGIN\r\n");
            *shared.lock().unwrap() = Some(stream.try_clone().unwrap());
            let mut buffer = Vec::new();
            let mut serial = 1000;
            while let Some(call) = read_frame(&mut stream, &mut buffer) {
                serial += 1;
                let member = call.member.clone().unwrap_or_default();
                log.lock().unwrap().push(member.clone());
                let answer = match member.as_str() {
                    "Hello" => {
                        let (signature, body) = strings(&[":1.42"]);
                        reply(serial, call.serial, &signature, &body)
                    }
                    "GetSession" if session_exists => {
                        let (_, body) = strings(&[SESSION]);
                        reply(serial, call.serial, "o", &body)
                    }
                    "Get" => reply(
                        serial,
                        call.serial,
                        "v",
                        &boolean_variant(state.load(Ordering::SeqCst)),
                    ),
                    "AddMatch" => reply(serial, call.serial, "", &[]),
                    _ => error(serial, call.serial),
                };
                let mut writer = shared.lock().unwrap();
                writer.as_mut().unwrap().write_all(&answer).unwrap();
            }
        });
        Self {
            path,
            locked,
            writer,
            calls,
            serial: AtomicU64::new(1),
        }
    }
    pub(crate) fn set_locked(&self, locked: bool) {
        self.locked.store(locked, Ordering::SeqCst);
        let serial = u32::try_from(self.serial.fetch_add(1, Ordering::Relaxed)).unwrap();
        let mut writer = self.writer.lock().unwrap();
        writer
            .as_mut()
            .expect("client connected")
            .write_all(&properties_changed(serial))
            .unwrap();
    }
    fn monitor(&self) -> Monitor {
        Monitor::spawn(self.path.clone(), "37".into(), RETRY, None).unwrap()
    }
}

impl Drop for FakeBus {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.path.parent().unwrap());
    }
}

fn wait_for(monitor: &Monitor, locked: Option<bool>, watch: &str) -> Snapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = monitor.snapshot();
        if snapshot.locked == locked && snapshot.watch == watch {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "{snapshot:?}");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn session_lock_follows_locked_hint_changes() {
    let bus = FakeBus::start(true);
    let monitor = bus.monitor();
    let first = wait_for(&monitor, Some(false), "logind");
    assert_eq!(
        *bus.calls.lock().unwrap(),
        ["Hello", "GetSession", "AddMatch", "Get"],
        "subscribed before the first read"
    );
    bus.set_locked(true);
    let locked = wait_for(&monitor, Some(true), "logind");
    assert!(locked.revision > first.revision);
    bus.set_locked(false);
    wait_for(&monitor, Some(false), "logind");
    bus.set_locked(true);
    wait_for(&monitor, Some(true), "logind");
    drop(monitor);
}

#[test]
fn session_lock_without_bus_or_session_is_unknown() {
    let nowhere = socket_path();
    let missing = Monitor::spawn(nowhere.clone(), "37".into(), RETRY, None).unwrap();
    wait_for(&missing, None, "no-bus");
    let bus = FakeBus::start(false);
    let monitor = bus.monitor();
    wait_for(&monitor, None, "no-session");
    // Stopping does not wait for the retry interval.
    let began = Instant::now();
    drop(monitor);
    drop(missing);
    assert!(began.elapsed() < Duration::from_secs(2));
    fs::remove_dir_all(nowhere.parent().unwrap()).unwrap();
}

#[test]
fn session_lock_wakes_on_every_change() {
    struct Count(AtomicU64);
    impl std::task::Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let count = Arc::new(Count(AtomicU64::new(0)));
    let bus = FakeBus::start(true);
    let monitor = Monitor::spawn(
        bus.path.clone(),
        "37".into(),
        RETRY,
        Some(Waker::from(Arc::clone(&count))),
    )
    .unwrap();
    // A change is published first and wakes after that, so the wake of a
    // snapshot seen here can still be on its way.
    let woken_for = |locked: bool| {
        let revision = wait_for(&monitor, Some(locked), "logind").revision;
        let deadline = Instant::now() + Duration::from_secs(5);
        while count.0.load(Ordering::SeqCst) < revision {
            assert!(Instant::now() < deadline, "no wake for {revision}");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(count.0.load(Ordering::SeqCst), revision, "one wake each");
        revision
    };
    let before = woken_for(false);
    bus.set_locked(true);
    assert_eq!(woken_for(true), before + 1);
}
