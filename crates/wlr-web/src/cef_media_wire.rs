//! Best-effort media packets on the nonblocking helper control pipe.
use std::{
    io::{ErrorKind, Write},
    time::{Duration, Instant},
};

use crate::{
    CefViewId, WebError,
    cef_media::{CefMediaSnapshot, MAX_BYTES},
};

pub(crate) const MAGIC: &[u8; 4] = b"WLMD";
/// Signature, view, revision, total, offset, size.
const HEADER: usize = 28;
/// A packet written to an empty Linux pipe leaves at least half of PIPE_BUF
/// available for small priority controls, including pause and stop.
const PACKET: usize = 2048;
const DATA: usize = PACKET - HEADER;
const PARTIAL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub(crate) struct Encoded {
    pub revision: u64,
    pub bytes: Vec<u8>,
}

/// Offers replace the current snapshot until its first packet is written.
/// Only the newest offer waits for a started transfer to complete.
#[derive(Debug, Default)]
pub(crate) struct Sender {
    revision: u64,
    active: Option<Transfer>,
    waiting: Option<Encoded>,
}

#[derive(Debug)]
struct Transfer {
    encoded: Encoded,
    offset: usize,
    last_progress: Option<Instant>,
}

impl Transfer {
    fn new(encoded: Encoded) -> Self {
        Self {
            encoded,
            offset: 0,
            last_progress: None,
        }
    }
}

impl Sender {
    pub fn offer(&mut self, snapshot: CefMediaSnapshot) -> Result<(), WebError> {
        let revision = self
            .revision
            .checked_add(1)
            .ok_or(WebError::Limit("media revision exhausted"))?;
        let bytes = snapshot.encode(revision)?;
        self.revision = revision;
        let encoded = Encoded { revision, bytes };
        if self.active.as_ref().is_some_and(|active| active.offset > 0) {
            self.waiting = Some(encoded);
        } else {
            self.active = Some(Transfer::new(encoded));
        }
        Ok(())
    }

    pub fn pending(&self) -> bool {
        self.active.is_some()
    }

    /// Writes at most one atomic packet on an idle turn. WouldBlock and
    /// Interrupted preserve progress. A partial timeout restarts from the
    /// first packet of the newest available snapshot.
    pub fn try_write(
        &mut self,
        view: CefViewId,
        now: Instant,
        idle: bool,
        pipe: &mut impl Write,
    ) -> Result<(), WebError> {
        let Some(active) = self.active.as_mut().filter(|_| idle) else {
            return Ok(());
        };
        if active
            .last_progress
            .is_some_and(|at| now.saturating_duration_since(at) >= PARTIAL_TIMEOUT)
        {
            if let Some(waiting) = self.waiting.take() {
                *active = Transfer::new(waiting);
            } else {
                active.offset = 0;
                active.last_progress = None;
            }
        }
        let encoded = &active.encoded;
        let body = &encoded.bytes[active.offset..];
        let size = body.len().min(DATA);
        let mut packet = [0; PACKET];
        packet[..4].copy_from_slice(MAGIC);
        crate::cef_ipc::put_view(&mut packet, view);
        packet[8..16].copy_from_slice(&encoded.revision.to_le_bytes());
        packet[16..20].copy_from_slice(&(encoded.bytes.len() as u32).to_le_bytes());
        packet[20..24].copy_from_slice(&(active.offset as u32).to_le_bytes());
        packet[24..28].copy_from_slice(&(size as u32).to_le_bytes());
        packet[HEADER..HEADER + size].copy_from_slice(&body[..size]);
        let count = HEADER + size;
        match pipe.write(&packet[..count]) {
            Ok(written) if written == count => {
                active.offset += size;
                active.last_progress = Some(now);
                if active.offset == encoded.bytes.len() {
                    self.active = self.waiting.take().map(Transfer::new);
                }
            }
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(error) => return Err(error.into()),
            _ => return Err(WebError::Limit("partial atomic media packet")),
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Assembly {
    newest: u64,
    completed: u64,
    partial: Option<Partial>,
}

pub(crate) struct Poll<'a> {
    assembly: &'a mut Assembly,
    now: Instant,
}

impl Poll<'_> {
    pub fn push(&mut self, input: &[u8]) -> Result<Option<(usize, Option<Encoded>)>, WebError> {
        self.assembly.push(input, self.now)
    }

    /// Call once the available controls have been processed. A continuation
    /// may already be in the pipe when the helper returns to polling.
    pub fn finish(self) {
        self.assembly.expire(self.now);
    }
}

/// Declared length of the packet at the head of `input`, once its header has arrived.
/// A length that prevents framing is a protocol error.
pub(crate) fn packet_bytes(input: &[u8]) -> Result<Option<usize>, WebError> {
    let Some(header) = input.first_chunk::<HEADER>() else {
        return Ok(None);
    };
    let size = u32::from_le_bytes(header[24..28].try_into().expect("fixed header")) as usize;
    if header[..4] != *MAGIC || !(1..=DATA).contains(&size) {
        return Err(WebError::Limit("invalid media packet framing"));
    }
    Ok(Some(HEADER + size))
}

struct Partial {
    bytes: Vec<u8>,
    total: usize,
    progress: Instant,
}

impl Assembly {
    pub fn poll(&mut self, now: Instant) -> Poll<'_> {
        Poll {
            assembly: self,
            now,
        }
    }

    fn expire(&mut self, now: Instant) {
        if self.partial.as_ref().is_some_and(|partial| {
            now.saturating_duration_since(partial.progress) > PARTIAL_TIMEOUT
        }) {
            self.partial = None;
        }
    }

    /// Consumes one whole packet, even if its revision is stale or incomplete.
    /// A bad length that prevents framing is a protocol error.
    fn push(
        &mut self,
        input: &[u8],
        now: Instant,
    ) -> Result<Option<(usize, Option<Encoded>)>, WebError> {
        let Some(consumed) = packet_bytes(input)? else {
            return Ok(None);
        };
        let revision = u64::from_le_bytes(input[8..16].try_into().expect("checked header"));
        let word = |offset| {
            u32::from_le_bytes(
                input[offset..offset + 4]
                    .try_into()
                    .expect("checked header"),
            ) as usize
        };
        let (total, offset, size) = (word(16), word(20), consumed - HEADER);
        if input.len() < consumed {
            return Ok(None);
        }
        if revision <= self.completed || revision < self.newest {
            return Ok(Some((consumed, None)));
        }
        if revision > self.newest {
            self.newest = revision;
            self.partial = None;
        }
        if total > MAX_BYTES || offset >= total || size != (total - offset).min(DATA) {
            self.partial = None;
            return Ok(Some((consumed, None)));
        }
        if offset == 0 {
            self.partial = Some(Partial {
                bytes: Vec::with_capacity(total),
                total,
                progress: now,
            });
        }
        let Some(partial) = &mut self.partial else {
            return Ok(Some((consumed, None)));
        };
        if partial.total != total || partial.bytes.len() != offset {
            self.partial = None;
            return Ok(Some((consumed, None)));
        }
        partial.bytes.extend_from_slice(&input[HEADER..consumed]);
        partial.progress = now;
        let complete = if partial.bytes.len() == total {
            self.completed = revision;
            self.partial.take().map(|partial| Encoded {
                revision,
                bytes: partial.bytes,
            })
        } else {
            None
        };
        Ok(Some((consumed, complete)))
    }
}

#[cfg(test)]
#[path = "cef_media_wire_tests.rs"]
mod tests;
