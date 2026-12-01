//! Owned per-renderer clock capability; complete datagrams carry no control authority.
use super::{
    CutReceipt,
    rate::{Change, Mapping},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{io, num::NonZeroU64, os::unix::net::UnixDatagram};

pub(crate) const MAX_PACKET: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub request: NonZeroU64,
    token: [u8; 32],
}

impl Identity {
    pub(crate) fn new(request: u64, token: &str) -> Result<Self> {
        ensure!(
            token.len() == 32 && token.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid clock endpoint nonce"
        );
        Ok(Self {
            request: NonZeroU64::new(request).context("zero clock request")?,
            token: token.as_bytes().try_into()?,
        })
    }
    pub(super) fn token(&self) -> &str {
        std::str::from_utf8(&self.token).expect("validated ASCII nonce")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    pub generation: u64,
    pub frame: u64,
    pub accepted: u64,
    pub at: u64,
    pub running: bool,
    /// The audio path is degraded (decision `audio/stall-degradation-wallclock`): `frame` is a wall-clock
    /// position, not native evidence. The renderer runs it on without
    /// holding at stale or unaccepted PCM. Serialized only when set, so a
    /// healthy publication is byte-identical to the one before the flag.
    pub detached: bool,
    /// The output->media map at `frame` while it is not the identity of the
    /// cut at the current playback rate.
    /// Serialized only when present, so a 1x publication is byte-identical
    /// to the one before the playback rate.
    pub mapping: Option<Mapping>,
}
impl Observation {
    pub(crate) fn value(self) -> Value {
        let mut value = json!({"generation":self.generation,"frame":self.frame,"accepted":self.accepted,"at":self.at,"running":self.running});
        if self.detached {
            value["detached"] = Value::Bool(true);
        }
        if let Some(mapping) = self.mapping {
            value["media"] = mapping.media.into();
            value["rate"] = mapping.rate.into();
            if let Some(next) = mapping.next {
                value["next"] = json!({"frame":next.frame,"media":next.media,"rate":next.rate});
            }
        }
        value
    }
}

/// The optional output->media map of a clock observation at `frame`;
/// absent means the identity of the cut.
pub(crate) fn mapping(item: &Value, frame: u64) -> Result<Option<Mapping>> {
    let number = |object: &Value, key: &str| {
        object[key]
            .as_u64()
            .with_context(|| format!("invalid clock mapping {key}"))
    };
    let rate = |object: &Value| -> Result<u16> { Ok(u16::try_from(number(object, "rate")?)?) };
    if item.get("media").is_none() {
        ensure!(
            item.get("rate").is_none() && item.get("next").is_none(),
            "clock rate without its media frame"
        );
        return Ok(None);
    }
    let next = match item.get("next") {
        None => None,
        Some(next) => Some(Change {
            frame: number(next, "frame")?,
            media: number(next, "media")?,
            rate: rate(next)?,
        }),
    };
    Mapping {
        media: number(item, "media")?,
        rate: rate(item)?,
        next,
    }
    .validate(frame)
    .map(Some)
}

/// The optional `detached` flag of a clock observation; absent means native.
pub(crate) fn detached_flag(item: &Value) -> Result<bool> {
    match item.get("detached") {
        None => Ok(false),
        Some(flag) => flag.as_bool().context("invalid clock detached flag"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Boundary {
    pub generation: u64,
    pub frame: u64,
}
impl Boundary {
    pub(crate) fn value(self) -> Value {
        json!({"generation":self.generation,"output_frame":self.frame})
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct End {
    pub boundary: Boundary,
    pub at: u64,
}
impl End {
    pub(crate) fn value(self) -> Value {
        json!({"generation":self.boundary.generation,"output_frame":self.boundary.frame,"at":self.at,"server_tail_drained":true})
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub identity: Identity,
    pub ordinal: u64,
    pub cut: Option<CutReceipt>,
    pub clock: Option<Observation>,
    pub draining: Option<Boundary>,
    pub ended: Option<End>,
}

impl Snapshot {
    pub(crate) fn parse(bytes: &[u8], identity: Identity) -> Result<Self> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_PACKET,
            "invalid clock datagram length/truncation"
        );
        let value: Value = serde_json::from_slice(bytes)?;
        let object = value
            .as_object()
            .context("clock snapshot object required")?;
        ensure!(
            object.len() == 8
                && object.keys().all(|key| [
                    "schema", "request", "endpoint", "ordinal", "cut", "clock", "draining", "ended"
                ]
                .contains(&key.as_str())),
            "invalid clock snapshot fields"
        );
        ensure!(
            value["schema"] == 1
                && value["request"] == identity.request.get()
                && value["endpoint"] == identity.token(),
            "clock endpoint identity mismatch"
        );
        let number = |object: &Value, key: &str| {
            object[key]
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("invalid snapshot {key}"))
        };
        let ordinal = number(&value, "ordinal")?;
        ensure!(ordinal != 0, "zero snapshot ordinal");
        let cut = if value["cut"].is_null() {
            None
        } else {
            Some(CutReceipt::parse(&value["cut"], identity.request.get())?)
        };
        let clock = if value["clock"].is_null() {
            None
        } else {
            let item = &value["clock"];
            let frame = number(item, "frame")?;
            Some(Observation {
                generation: number(item, "generation")?,
                frame,
                accepted: number(item, "accepted")?,
                at: number(item, "at")?,
                running: item["running"]
                    .as_bool()
                    .context("clock running required")?,
                detached: detached_flag(item)?,
                mapping: mapping(item, frame)?,
            })
        };
        let parse_boundary = |item: &Value| -> Result<Boundary> {
            Ok(Boundary {
                generation: number(item, "generation")?,
                frame: number(item, "output_frame")?,
            })
        };
        let draining = if value["draining"].is_null() {
            None
        } else {
            Some(parse_boundary(&value["draining"])?)
        };
        let ended = if value["ended"].is_null() {
            None
        } else {
            ensure!(
                value["ended"]["server_tail_drained"] == true,
                "missing server drain evidence"
            );
            Some(End {
                boundary: parse_boundary(&value["ended"])?,
                at: number(&value["ended"], "at")?,
            })
        };
        let snapshot = Self {
            identity,
            ordinal,
            cut,
            clock,
            draining,
            ended,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }
    fn validate(self) -> Result<()> {
        if let Some(cut) = self.cut {
            ensure!(
                cut.request == self.identity.request,
                "cut belongs to another renderer"
            );
            if let Some(clock) = self.clock {
                ensure!(
                    clock.generation == cut.output_generation.get()
                        && clock.at != 0
                        && clock.frame <= clock.accepted,
                    "invalid complete clock observation"
                );
            }
            if let Some(end) = self.draining {
                ensure!(
                    end.generation == cut.output_generation.get() && end.frame >= cut.output_frame,
                    "invalid drain boundary"
                );
            }
            if let Some(end) = self.ended {
                ensure!(
                    end.at != 0 && self.draining == Some(end.boundary),
                    "invalid final clock boundary"
                );
            }
        } else {
            ensure!(
                self.clock.is_none() && self.draining.is_none() && self.ended.is_none(),
                "uncut renderer must stay at zero"
            );
        }
        Ok(())
    }
}

/// Actor half of the clock and sound-control socketpair.
pub(super) struct ClockSocket(UnixDatagram);

impl ClockSocket {
    pub(super) fn recv(&self, bytes: &mut [u8]) -> io::Result<usize> {
        match self.0.recv(bytes) {
            Err(error) if closed_peer(&error) => Ok(0),
            result => result,
        }
    }
}

impl std::ops::Deref for ClockSocket {
    type Target = UnixDatagram;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub(super) fn closed_peer(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ECONNREFUSED | libc::EPIPE | libc::ENOTCONN)
    )
}

pub(crate) struct Writer {
    socket: ClockSocket,
    identity: Identity,
    ordinal: u64,
    cut: Option<CutReceipt>,
    draining: Option<Boundary>,
    ended: Option<End>,
    clock: Option<Observation>,
    bytes: Vec<u8>,
}
impl Writer {
    pub(crate) fn pair(identity: Identity) -> Result<(Self, UnixDatagram)> {
        let (socket, receiver) = UnixDatagram::pair()?;
        socket.set_nonblocking(true)?;
        Ok((
            Self {
                socket: ClockSocket(socket),
                identity,
                ordinal: 0,
                cut: None,
                draining: None,
                ended: None,
                clock: None,
                bytes: Vec::with_capacity(MAX_PACKET),
            },
            receiver,
        ))
    }
    pub(crate) fn identity(&self) -> Identity {
        self.identity
    }
    /// The endpoint also carries script sound control (`sound_ipc`).
    pub(super) fn socket(&self) -> &ClockSocket {
        &self.socket
    }
    /// The renderer's media cut, once published.
    pub(crate) fn cut_receipt(&self) -> Option<CutReceipt> {
        self.cut
    }
    /// The latest observation handed to [`Writer::send`], sent or retained.
    pub(crate) fn observation(&self) -> Option<Observation> {
        self.clock
    }
    pub(crate) fn cut(&mut self, cut: CutReceipt) -> Result<()> {
        ensure!(
            cut.request == self.identity.request && self.cut.is_none_or(|old| old == cut),
            "renderer clock cut changed"
        );
        self.cut = Some(cut);
        Ok(())
    }
    pub(crate) fn draining(&mut self, boundary: Boundary) -> Result<()> {
        ensure!(
            self.draining.is_none_or(|old| old == boundary),
            "native final boundary changed"
        );
        self.draining = Some(boundary);
        Ok(())
    }
    pub(crate) fn end(&mut self, end: End) -> Result<()> {
        self.draining(end.boundary)?;
        ensure!(
            self.ended.is_none_or(|old| old == end),
            "native end report changed"
        );
        self.ended = Some(end);
        Ok(())
    }
    /// Publish to the active renderer, which may have left during handover.
    /// WouldBlock retains complete sticky state. A later send replaces the latest
    /// snapshot; no unbounded queue or blocking output-thread write is introduced.
    pub(crate) fn send(&mut self, clock: Option<Observation>) -> Result<bool> {
        self.send_snapshot(clock, true)
    }

    /// Probe an incoming renderer or publish its cut. A closed peer fails the handoff.
    pub(super) fn send_handoff(&mut self) -> Result<bool> {
        self.send_snapshot(None, false)
    }

    fn send_snapshot(
        &mut self,
        clock: Option<Observation>,
        allow_closed_peer: bool,
    ) -> Result<bool> {
        self.ordinal = self
            .ordinal
            .checked_add(1)
            .context("clock snapshot ordinal exhausted")?;
        if let Some(clock) = clock {
            self.clock = Some(clock);
        }
        let clock = if self.cut.is_some() && self.ended.is_none() {
            self.clock
        } else {
            None
        };
        let snapshot = Snapshot {
            identity: self.identity,
            ordinal: self.ordinal,
            cut: self.cut,
            clock,
            draining: self.draining,
            ended: self.ended,
        };
        snapshot.validate()?;
        self.bytes.clear();
        serde_json::to_writer(
            &mut self.bytes,
            &json!({"schema":1,"request":self.identity.request.get(),"endpoint":self.identity.token(),"ordinal":self.ordinal,
            "cut":self.cut.map(CutReceipt::value),"clock":clock.map(Observation::value),"draining":self.draining.map(Boundary::value),"ended":self.ended.map(End::value)}),
        )?;
        ensure!(
            self.bytes.len() <= MAX_PACKET,
            "clock snapshot exceeds bound"
        );
        match self.socket.send(&self.bytes) {
            Ok(count) => {
                ensure!(count == self.bytes.len(), "short clock datagram send");
                Ok(true)
            }
            // The leaving renderer may already be gone while the actor
            // continues playback (decision `audio/manager-sound-handover`).
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || (allow_closed_peer && closed_peer(&error)) =>
            {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/managed_audio/ipc.rs"]
mod tests;
