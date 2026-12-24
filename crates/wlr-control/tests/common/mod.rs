//! Shared test helpers: private temporary directories and a scripted manager.

#![allow(dead_code, reason = "each integration test binary uses a subset")]

use std::{
    fs,
    os::unix::{fs::DirBuilderExt, net::UnixListener, net::UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use wlr_control::{
    framing::{FrameReader, write_frame},
    protocol::{
        Capability, ClientFrame, Contract, DesktopMode, DesktopPolicyStatus, ServerFrame,
        ServerHello, Status,
    },
};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A private (0700) directory removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-control-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// One accepted connection of the scripted manager.
pub struct Peer {
    pub reader: FrameReader<UnixStream>,
}

impl Peer {
    pub fn read(&mut self) -> Option<ClientFrame> {
        self.reader.read().unwrap()
    }

    pub fn send(&mut self, frame: &ServerFrame) {
        write_frame(self.reader.get_mut(), frame).unwrap();
    }

    /// Reads the client hello and answers with `capabilities`.
    pub fn handshake(&mut self, capabilities: &[Capability]) {
        self.handshake_over(Contract::PROTOCOL, capabilities);
    }

    /// [`Peer::handshake`] with a client that speaks `contract`.
    pub fn handshake_over(&mut self, contract: Contract, capabilities: &[Capability]) {
        match self.read() {
            Some(ClientFrame::Hello(hello)) => assert_eq!(hello.contract, contract),
            other => panic!("expected hello, got {other:?}"),
        }
        self.send(&ServerFrame::Hello(ServerHello {
            contract,
            server: "test-manager/1".into(),
            capabilities: capabilities.to_vec(),
        }));
    }

    /// Reads one request frame and returns its id.
    pub fn request(&mut self) -> (u64, wlr_control::protocol::Request) {
        match self.read() {
            Some(ClientFrame::Request { id, request }) => (id, request),
            other => panic!("expected request, got {other:?}"),
        }
    }
}

/// A manager stand-in that serves connections sequentially with a script.
pub struct TestServer {
    /// Owns the directory of a socket the server chose itself.
    dir: Option<TempDir>,
    pub socket: PathBuf,
    connections: Arc<AtomicUsize>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    /// `script(index, peer)` runs for connection `index` (0-based); the server
    /// stops after `serve` connections.
    pub fn spawn(serve: usize, script: impl Fn(usize, &mut Peer) + Send + 'static) -> Self {
        let dir = TempDir::new();
        let socket = dir.path().join("manager.sock");
        let mut server = Self::spawn_at(&socket, serve, script);
        server.dir = Some(dir);
        server
    }

    /// [`TestServer::spawn`] at a socket path of the caller's.
    pub fn spawn_at(
        socket: &Path,
        serve: usize,
        script: impl Fn(usize, &mut Peer) + Send + 'static,
    ) -> Self {
        let socket = socket.to_owned();
        let listener = UnixListener::bind(&socket).unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&connections);
        listener.set_nonblocking(true).unwrap();
        let handle = thread::spawn(move || {
            for index in 0..serve {
                // Stop serving when no client arrives for a while.
                let idle_until = Instant::now() + Duration::from_secs(2);
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break Some(stream),
                        Err(_) if Instant::now() < idle_until => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break None,
                    }
                };
                let Some(stream) = stream else { break };
                stream.set_nonblocking(false).unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut peer = Peer {
                    reader: FrameReader::new(stream),
                };
                script(index, &mut peer);
            }
            // Report any unexpected extra connection within a short window.
            let until = Instant::now() + Duration::from_millis(300);
            while Instant::now() < until {
                if listener.accept().is_ok() {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                thread::sleep(Duration::from_millis(10));
            }
        });
        Self {
            dir: None,
            socket,
            connections,
            handle: Some(handle),
        }
    }

    /// Waits for the script and returns the number of connections seen.
    pub fn finish(mut self) -> usize {
        self.handle.take().unwrap().join().unwrap();
        self.connections.load(Ordering::SeqCst)
    }
}

pub fn status(revision: u64) -> Status {
    Status {
        revision,
        durability_unknown: false,
        previous_owner_unconfirmed: false,
        last_error: None,
        desktop_policy: DesktopPolicyStatus {
            mode: DesktopMode::Off,
        },
        outputs: Vec::new(),
        wallpapers: Vec::new(),
        settings: wlr_control::protocol::ManagerSettings::default(),
        config: None,
        installation: wlr_control::protocol::InstallationStatus::default(),
        diagnostics: None,
    }
}
