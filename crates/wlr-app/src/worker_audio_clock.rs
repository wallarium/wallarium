//! One owned clock reader per renderer. This channel grants no control authority.
use super::WorkerControl;
use crate::managed_audio::{
    ipc::{Identity, MAX_PACKET, Snapshot},
    sound_ipc::WorkerLink,
};
use anyhow::{Result, ensure};
use std::{
    io,
    os::{fd::AsFd, unix::net::UnixDatagram},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const WAKE: Duration = Duration::from_millis(5);
const DRAIN_LIMIT: usize = 32;

pub(crate) fn duplicate_endpoint(fd: impl AsFd) -> Result<UnixDatagram> {
    Ok(UnixDatagram::from(rustix::io::fcntl_dupfd_cloexec(fd, 3)?))
}

pub(crate) fn attach(
    socket: UnixDatagram,
    identity: Identity,
    control: &WorkerControl,
) -> Result<Option<Reader>> {
    validate_request(identity, control)?;
    // A later audio-none is safe because the reader checks controller_audio on every snapshot.
    if !control.controller_audio() {
        return Ok(None);
    }
    // Script sound control shares the endpoint (decision `audio/control-via-renderer-clock-socket`).
    control.set_sound_link(Arc::new(WorkerLink::new(socket.try_clone()?, identity)?));
    Reader::spawn(socket, identity, control.clone()).map(Some)
}

fn validate_request(identity: Identity, control: &WorkerControl) -> Result<()> {
    ensure!(
        identity.request.get() == control.0.ticket.request,
        "mismatched clock reader request"
    );
    Ok(())
}

pub(crate) struct Reader {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<Result<()>>>,
}

impl Reader {
    pub(crate) fn spawn(
        socket: UnixDatagram,
        identity: Identity,
        control: WorkerControl,
    ) -> Result<Self> {
        validate_request(identity, &control)?;
        socket.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let join = thread::Builder::new()
            .name("renderer-audio-clock".into())
            .spawn(move || {
                let result = read(socket, identity, &control, &thread_stop);
                if result.is_err() {
                    control.request_source_stop();
                }
                result
            })?;
        Ok(Self {
            stop,
            join: Some(join),
        })
    }

    pub(crate) fn finish(mut self) -> Result<()> {
        self.stop.store(true, Ordering::Release);
        self.join
            .take()
            .expect("owned clock reader")
            .join()
            .map_err(|_| anyhow::anyhow!("renderer clock reader panicked"))?
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn read(
    socket: UnixDatagram,
    identity: Identity,
    control: &WorkerControl,
    stop: &AtomicBool,
) -> Result<()> {
    // One extra byte detects a truncated/oversized datagram even when the kernel
    // clips a larger message to the supplied receive buffer.
    let mut bytes = [0; MAX_PACKET + 1];
    let mut latest: Option<Snapshot> = None;
    loop {
        if stop.load(Ordering::Acquire)
            || control.0.stop.is_stopped()
            || control.0.finished.load(Ordering::Acquire)
        {
            return Ok(());
        }
        for _ in 0..DRAIN_LIMIT {
            match socket.recv(&mut bytes) {
                Ok(count) => {
                    if let Some(ended) =
                        crate::managed_audio::sound_ipc::parse_ended(&bytes[..count], identity)?
                    {
                        if let Some(link) = control.sound_link() {
                            link.store_ended(ended);
                        }
                        continue;
                    }
                    let snapshot = Snapshot::parse(&bytes[..count], identity)?;
                    if let Some(old) = latest {
                        if snapshot.ordinal < old.ordinal {
                            continue;
                        }
                        if snapshot.ordinal == old.ordinal {
                            ensure!(snapshot == old, "conflicting clock snapshot replay");
                            continue;
                        }
                    }
                    latest = Some(snapshot);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(snapshot) = latest {
            // The request+private socket+nonce binds the retained renderer source
            // across its own geometry recreations. It never binds another source
            // or grants permission to present a new geometry sequence.
            let _transition = control
                .0
                .transition
                .lock()
                .expect("worker transition lock poisoned");
            if control.controller_audio()
                && control.0.prepared.load(Ordering::Acquire)
                && !control.0.stop.is_stopped()
            {
                control
                    .0
                    .audio_clock
                    .lock()
                    .expect("hosted media clock poisoned")
                    .apply(snapshot)?;
            }
        }
        thread::sleep(WAKE);
    }
}

#[cfg(test)]
#[path = "../tests/managed_audio/ipc_reader.rs"]
mod tests;
