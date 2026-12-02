//! One owned clock reader per renderer. This channel grants no control authority.
use super::WorkerControl;
use crate::managed_audio::{
    ipc::{Identity, MAX_PACKET, Snapshot},
    sound_ipc::WorkerLink,
};
use crate::wake::Waker;
use anyhow::{Result, ensure};
use rustix::{
    event::{PollFd, PollFlags, poll},
    io::Errno,
};
use std::{
    io,
    os::{fd::AsFd, unix::net::UnixDatagram},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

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
    wake: Waker,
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
        let wake = Waker::new()?;
        control.set_audio_clock_wake(wake.clone())?;
        let thread_wake = wake.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let join = thread::Builder::new()
            .name("renderer-audio-clock".into())
            .spawn(move || {
                let result = read(socket, identity, &control, &thread_stop, &thread_wake);
                if result.is_err() {
                    control.request_source_stop();
                }
                result
            })?;
        Ok(Self {
            stop,
            wake,
            join: Some(join),
        })
    }

    fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.wake.wake();
    }

    pub(crate) fn finish(mut self) -> Result<()> {
        self.signal_stop();
        self.join
            .take()
            .expect("owned clock reader")
            .join()
            .map_err(|_| anyhow::anyhow!("renderer clock reader panicked"))?
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            self.signal_stop();
            let _ = join.join();
        }
    }
}

fn read(
    socket: UnixDatagram,
    identity: Identity,
    control: &WorkerControl,
    stop: &AtomicBool,
    wake: &Waker,
) -> Result<()> {
    // One extra byte detects a truncated/oversized datagram even when the kernel
    // clips a larger message to the supplied receive buffer.
    let mut bytes = [0; MAX_PACKET + 1];
    let mut latest: Option<Snapshot> = None;
    let mut fds = [
        PollFd::new(wake, PollFlags::IN),
        PollFd::new(&socket, PollFlags::IN),
    ];
    let mut peer_open = true;
    loop {
        // Drain before inspecting state so a later wake stays pending for poll.
        wake.drain();
        // The owner always calls finish, so control.stop and finished can be
        // checked on wake (decision `audio/poll-sleep-wait-mechanisms`).
        if stop.load(Ordering::Acquire)
            || control.0.stop.is_stopped()
            || control.0.finished.load(Ordering::Acquire)
        {
            return Ok(());
        }
        let drain_limit = if peer_open { DRAIN_LIMIT } else { 0 };
        for _ in 0..drain_limit {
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
        let wait_on = if peer_open {
            &mut fds[..]
        } else {
            &mut fds[..1]
        };
        loop {
            match poll(wait_on, None) {
                Ok(_) => break,
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        if peer_open {
            let events = fds[1].revents();
            if events.contains(PollFlags::NVAL) {
                return Err(Errno::BADF.into());
            }
            if events.contains(PollFlags::HUP) && !events.intersects(PollFlags::IN | PollFlags::ERR)
            {
                // A closed peer leaves HUP set. Wait for lifecycle wakes
                // after the last datagram, since peer closure grants no EOF.
                peer_open = false;
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/managed_audio/ipc_reader.rs"]
mod tests;
